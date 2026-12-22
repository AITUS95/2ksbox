//! The machine's A: drive, as the player's Floppy menu shows it (Machine
//! > Floppy, beside the Disc menu): the image in it, another one put in,
//! Eject.
//!
//! It is the shelf's one drive (`shelf.rs`) without a shelf: an insert or
//! an eject writes the machine's bundle (`Machine::floppy`, the wizard's
//! Floppy field), so the machine also starts with it, and on a running
//! machine swaps the disk now through its monitor. The guest cannot eject
//! a floppy by itself, so nothing here follows QEMU's events.
//!
//! The floppies used last are kept in `floppies.toml` beside the disc
//! shelf, for every machine, so the next disk of a set is one click away.

use crate::bundle::Machine;
use crate::control;
use crate::disc_library::{self, DiscLibrary};
use crate::shelf::MenuDisc;
use std::path::{Path, PathBuf};

/// The biggest floppy there is (2.88 MB). The drive writes to its image,
/// so a file that cannot be one (a disc, a hard disk) is refused rather
/// than handed to the guest.
const MAX_IMAGE: u64 = 2_949_120;

/// How many floppies are remembered: a big set of install disks.
const MAX_RECENT: usize = 30;

/// `floppies.toml`, the floppies used last: the shelf's own format.
pub fn recent_path() -> PathBuf {
    disc_library::default_path().with_file_name("floppies.toml")
}

/// Whether the guest may write to `image`: a file the host cannot write
/// goes in write-protected, where QEMU would refuse to open it otherwise.
pub fn writable(image: &Path) -> bool {
    std::fs::OpenOptions::new().write(true).open(image).is_ok()
}

#[derive(Clone, Default, PartialEq)]
pub struct FloppyDrive {
    bundle_path: PathBuf,
    /// The machine has an A: drive (Windows 11's has none).
    present: bool,
    image: Option<PathBuf>,
    /// The floppies used last, the latest first.
    recent: Vec<PathBuf>,
    running: bool,
    error: Option<String>,
}

impl FloppyDrive {
    /// The drive of the machine at `bundle_path`: what the running machine
    /// holds, or what a stopped one starts with.
    pub fn open(bundle_path: PathBuf) -> FloppyDrive {
        let machine = match Machine::load(&bundle_path) {
            Ok(m) => m,
            Err(e) => {
                let error = Some(format!("{}: {e}", bundle_path.display()));
                return FloppyDrive { bundle_path, error, ..Default::default() };
            }
        };
        let mut drive = FloppyDrive {
            bundle_path,
            present: machine.has_floppy_drive(),
            image: machine.floppy,
            ..Default::default()
        };
        match DiscLibrary::load(&recent_path()) {
            Ok(library) => drive.recent = library.recent().iter().map(|d| d.path.clone()).collect(),
            Err(e) => eprintln!("[floppy] {}: {e}", recent_path().display()),
        }
        if drive.present {
            match control::Control::connect_poll(&drive.socket()).and_then(|mut c| c.floppy_medium()) {
                Ok(image) => {
                    drive.image = image;
                    drive.running = true;
                }
                // Nobody there is a stopped machine. One that is there
                // and does not answer is busy: still running, so a change
                // reaches it or fails, and is never only the bundle's.
                Err(e) => drive.running = e == control::TIMED_OUT,
            }
        }
        drive
    }

    fn socket(&self) -> PathBuf {
        control::socket_path(self.bundle_path.parent().unwrap_or(Path::new("")))
    }

    pub fn present(&self) -> bool {
        self.present
    }

    pub fn running(&self) -> bool {
        self.running
    }

    pub fn image(&self) -> Option<&Path> {
        self.image.as_deref()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// The menu's rows: the floppy in the drive, then the ones used last.
    pub fn menu(&self) -> Vec<MenuDisc> {
        let others = self.recent.iter().map(PathBuf::as_path).filter(|p| Some(*p) != self.image());
        let row = |path: &Path, in_drive| MenuDisc {
            label: disc_library::default_label(path),
            path: path.to_path_buf(),
            in_drive,
        };
        self.image().map(|p| row(p, true)).into_iter().chain(others.map(|p| row(p, false))).collect()
    }

    /// Whether Clear Recent Floppies has anything to take away.
    pub fn can_clear(&self) -> bool {
        self.menu().iter().any(|f| !f.in_drive)
    }

    /// Clear Recent Floppies: the menu lists only the one in the drive.
    pub fn clear_recent(&mut self) {
        self.error = self.save_recent(Vec::new()).err();
    }

    /// Write the floppies used last, given the latest first.
    fn save_recent(&mut self, recent: Vec<PathBuf>) -> Result<(), String> {
        let mut library = DiscLibrary::default();
        for path in recent.iter().rev() {
            library.add(path.clone());
            library.mark_used(path);
        }
        let file = recent_path();
        library.save(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        self.recent = recent;
        Ok(())
    }

    pub fn insert(&mut self, image: &Path) {
        self.error = match std::fs::metadata(image) {
            Ok(m) if m.is_file() && (1..=MAX_IMAGE).contains(&m.len()) => None,
            Ok(_) => Some(format!("{} is not a floppy image (2.88 MB at most).", image.display())),
            Err(e) => Some(format!("{}: {e}", image.display())),
        };
        if self.error.is_none() {
            self.change(Some(image.to_path_buf()));
        }
    }

    pub fn eject(&mut self) {
        self.change(None);
    }

    /// The running machine first: an image QEMU refuses must not be what
    /// the machine starts with.
    fn change(&mut self, image: Option<PathBuf>) {
        let result = self.change_live(image.as_deref()).and_then(|()| {
            // Read again: the wizard may have saved the bundle meanwhile.
            let mut machine = Machine::load(&self.bundle_path).map_err(|e| e.to_string())?;
            machine.floppy = image.clone();
            machine.save(&self.bundle_path).map_err(|e| e.to_string())
        });
        match result {
            Ok(()) => {
                // The new one, then the one it replaces, then the others.
                let before = std::mem::replace(&mut self.image, image.clone());
                let mut recent: Vec<PathBuf> = Vec::new();
                for path in image.into_iter().chain(before).chain(self.recent.clone()) {
                    if !recent.contains(&path) {
                        recent.push(path);
                    }
                }
                recent.truncate(MAX_RECENT);
                self.error = self.save_recent(recent).err();
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn change_live(&self, image: Option<&Path>) -> Result<(), String> {
        if !self.present {
            return Err("This machine has no floppy drive.".into());
        }
        if !self.running {
            return Ok(());
        }
        let mut monitor = control::Control::connect(&self.socket())?;
        match image {
            Some(image) => monitor.insert_floppy(image),
            None => monitor.eject_floppy(),
        }
    }
}
