//! The machine's A: drive, as the player's Floppy menu shows it (Machine
//! > Floppy, beside the Disc menu): the image in it, another one put in,
//! Eject.
//!
//! It is the shelf's one drive (`shelf.rs`) without a shelf: an insert or
//! an eject writes the machine's bundle (`Machine::floppy`, the wizard's
//! Floppy field), so the machine also starts with it, and on a running
//! machine swaps the disk now through its monitor. The guest cannot eject
//! a floppy by itself, so nothing here follows QEMU's events.

use crate::bundle::Machine;
use crate::control;
use crate::disc_library;
use std::path::{Path, PathBuf};

/// The biggest floppy there is (2.88 MB). The drive writes to its image,
/// so a file that cannot be one (a disc, a hard disk) is refused rather
/// than handed to the guest.
const MAX_IMAGE: u64 = 2_949_120;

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
        if drive.present {
            // A machine that does not answer is a stopped one, or busy:
            // the bundle's image is then the best answer there is.
            if let Ok(image) = drive.monitor().and_then(|mut c| c.floppy_medium()) {
                drive.image = image;
                drive.running = true;
            }
        }
        drive
    }

    fn monitor(&self) -> Result<control::Control, String> {
        let dir = self.bundle_path.parent().ok_or("no machine open")?;
        control::Control::connect(&control::socket_path(dir))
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

    /// The menu's first row: the image's name, or that there is none.
    pub fn label(&self) -> String {
        self.image().map(disc_library::default_label).unwrap_or_else(|| "No floppy in the drive.".into())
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
                self.image = image;
                self.error = None;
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
        let mut monitor = self.monitor()?;
        match image {
            Some(image) => monitor.insert_floppy(image),
            None => monitor.eject_floppy(),
        }
    }
}
