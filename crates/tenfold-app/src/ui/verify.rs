//! Verify: decode every file of a store and check it, and check the store's own files
//! against its manifest.

use eframe::egui::{RichText, Ui};

use super::path_of;
use super::widgets::{self, Field, Picker};
use crate::errors::Activity;
use crate::format;
use crate::job::Op;
use crate::ops::{self, Verified};

#[derive(Default)]
pub struct VerifyScreen {
    pub store: String,
    pub run: Op<Verified>,
    show_detail: bool,
}

impl VerifyScreen {
    pub fn running(&self) -> bool {
        self.run.running()
    }

    pub fn cancel(&self) {
        self.run.cancel();
    }

    pub fn tick(&mut self) {
        self.run.tick(Activity::Verify);
    }

    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker) {
        widgets::header(
            ui,
            "Check a store",
            "Read every file in a store and check it against its fingerprint. Use it if \
             something seems wrong, or before deleting the original game folder.",
        );
        if widgets::folder_row(
            ui,
            picker,
            Field::VerifyStore,
            "Store",
            "the store folder (packed or downloaded)",
            &mut self.store,
            !self.run.running(),
        ) && !self.run.running()
        {
            self.run = Op::Idle;
        }
        ui.add_space(widgets::GAP);
        match &mut self.run {
            Op::Running(job) => {
                let p = job.progress();
                let cancelling = job.cancelling();
                widgets::progress(ui, p.as_ref(), "Starting…");
                ui.add_space(widgets::GAP);
                if cancelling {
                    widgets::progress(ui, None, "Stopping…");
                } else if widgets::secondary(ui, "Stop", true) {
                    self.run.cancel();
                }
                return;
            }
            Op::Done(v) => {
                let v = v.clone();
                let manifest_ok = v.manifest.as_ref().is_none_or(|m| m.is_ok());
                if manifest_ok {
                    widgets::success(ui, "Everything is correct", |ui| {
                        ui.label(format!(
                            "All {} ({}) read back exactly as they were packed.",
                            format::files(v.files),
                            format::bytes(v.bytes)
                        ));
                        match &v.manifest {
                            Some(m) => ui.label(format!(
                                "The store's {} match its file list.",
                                format::files(m.files)
                            )),
                            None => ui.label(
                                RichText::new("The store has no file list (manifest.json); it was not checked.")
                                    .weak(),
                            ),
                        };
                    });
                } else if let Some(m) = &v.manifest {
                    widgets::notice(
                        ui,
                        &format!(
                            "Every game file reads back correctly, but the store's files do not \
                             match its file list: {} missing, {} incomplete, {} different. If you \
                             changed the store after packing, update the list from the Share \
                             screen; if it was downloaded, download it again to repair it.",
                            m.missing.len(),
                            m.incomplete.len(),
                            m.corrupt.len()
                        ),
                    );
                }
                ui.add_space(widgets::GAP);
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                ui.add_space(widgets::GAP);
            }
            Op::Cancelled => {
                ui.label("Stopped.");
                ui.add_space(widgets::GAP);
            }
            Op::Idle => {}
        }
        if widgets::primary(ui, "Check store", path_of(&self.store).is_some()) {
            if let Some(store) = path_of(&self.store) {
                self.show_detail = false;
                self.run.start("verify", move |s| ops::verify(&store, &*s));
            }
        }
    }
}
