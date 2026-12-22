//! The machine's floppy drive from the player's Floppy menu (Machine >
//! Floppy): the image in A:, the ones used last, Eject, and an image
//! picked here. The model is `launcher_core::floppy`, opened for the bundle the launcher named
//! (`--machine`). Like the Disc menu (`discs.rs`) it follows the bundle
//! as the launcher writes it, and asks the monitor on a thread of its own.

use crate::wake::Wake;
use crate::watch;
use launcher_core::browse;
use launcher_core::floppy::{self, FloppyDrive};
use launcher_core::shelf::Shelf;
use launcher_core::wizard::FLOPPY_FILTER;
use mitsuami::prelude::*;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct Floppy {
    bundle: Signal<PathBuf>,
    model: Signal<FloppyDrive>,
}

impl Floppy {
    /// The drive of the machine at `bundle`, followed for as long as the
    /// window is up.
    pub fn open(bundle: PathBuf) -> Floppy {
        let drive = Floppy { bundle: signal(bundle.clone()), model: signal(FloppyDrive::default()) };
        let changed = Arc::new(Wake::default());
        let watch = watch::watch(&[bundle, floppy::recent_path()], &[], &changed);
        spawn_local(async move {
            let _watch = watch;
            loop {
                drive.reload().await;
                changed.next().await;
            }
        });
        drive
    }

    /// The menu changes only when what it shows does.
    async fn reload(self) {
        let bundle = self.bundle.get_untracked();
        let fresh = spawn_blocking(move || FloppyDrive::open(bundle)).await;
        if self.model.with_untracked(|m| *m != fresh) {
            self.model.set(fresh);
        }
    }

    fn change(self, f: impl FnOnce(&mut FloppyDrive) + Send + 'static) {
        let bundle = self.bundle.get_untracked();
        spawn_local(async move {
            let drive = spawn_blocking(move || {
                let mut drive = FloppyDrive::open(bundle);
                f(&mut drive);
                drive
            })
            .await;
            let error = drive.error().map(str::to_owned);
            self.model.set(drive);
            if let Some(error) = error {
                crate::report("The floppy was not changed", error);
            }
        });
    }

    /// An image picked in the platform's dialog, which opens where the
    /// last one was picked: the next disk of a set is one click away.
    fn pick(self) {
        let mut request = OpenFile::new()
            .title("Insert a floppy image")
            .filter(FileFilter::new(FLOPPY_FILTER.0, browse::extensions(FLOPPY_FILTER)))
            .filter(FileFilter::all("All files"));
        if let Some(start) = browse::browse_start("", None) {
            request = request.start_folder(start);
        }
        spawn_local(async move {
            let Some(path) = open_file(request).await.and_then(|p| p.into_iter().next()) else { return };
            let path = browse::picked(&path);
            browse::remember(&path);
            self.change(move |d| d.insert(&path));
        });
    }

    pub fn menu(self) -> Menu {
        let loaded = move || self.model.with(|d| d.image().is_some());
        let menu = Menu::new("Floppy")
            .visible(move || self.model.with(FloppyDrive::present))
            .children_with(move || {
                let rows = self.model.with(FloppyDrive::menu);
                if rows.is_empty() {
                    return vec![MenuItem::new("No floppy in the drive.").enabled(false)];
                }
                rows.into_iter()
                    .map(|floppy| {
                        let (path, in_drive) = (floppy.path, floppy.in_drive);
                        MenuItem::new(floppy.label).checked(in_drive).on_select(move || {
                            if !in_drive {
                                let path = path.clone();
                                self.change(move |d| d.insert(&path));
                            }
                        })
                    })
                    .collect()
            })
            .separator()
            .item(MenuItem::new("Eject").enabled(loaded).on_select(move || self.change(FloppyDrive::eject)))
            .item(
                MenuItem::new("Clear Recent Floppies")
                    .enabled(move || self.model.with(FloppyDrive::has_recent))
                    .on_select(move || self.change(FloppyDrive::clear_recent)),
            );
        if !Shelf::menu_can_pick() {
            return menu;
        }
        menu.separator().item(MenuItem::new("Insert Floppy Image…").on_select(move || self.pick()))
    }
}
