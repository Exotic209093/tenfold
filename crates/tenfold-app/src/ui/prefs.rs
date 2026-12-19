//! The Settings screen's choices put to work: appearance, the live speed limits (one
//! value, shown by the editors on Settings, Download and Share), download options, the
//! sharing helper, and the taskbar button (progress and the finish flash).

use std::path::PathBuf;
use std::time::Instant;

use eframe::egui::{self, Ui};

use super::settings::Context;
use super::App;
use crate::attention::{JobKind, JobState};
use crate::download::Stage;
use crate::job::Op;
use crate::settings::{Appearance, Preferences};
use crate::taskbar::{self, TaskbarState};

impl App {
    /// Draw the Settings screen.
    pub(super) fn settings_ui(&mut self, ui: &mut Ui) {
        let standard = self.env.download_base.clone();
        let found = self.found_helper.clone();
        let cx = Context {
            standard_folder: &standard,
            found_helper: found.as_deref(),
            dialogs: self.env.dialogs,
        };
        self.settings_screen.show(ui, &mut self.settings.prefs, &cx);
    }

    /// Changes asked for in the Download and Share screens' limit editors.
    pub(super) fn take_limit_changes(&mut self) {
        if let Some(c) = self.download.limit.take_change() {
            // The editor only gives values in range.
            let _ = self.settings.prefs.set_download_limit_kib(c);
        }
        if let Some(c) = self.share.limit.take_change() {
            let _ = self.settings.prefs.set_upload_limit_kib(c);
        }
    }

    /// Put changed preferences to work (and the first frame's, at start). A limit
    /// changes the running transfer in place: nothing reconnects and no progress is
    /// lost; the download's time-left estimate starts over.
    pub(super) fn apply_prefs(&mut self, ctx: &egui::Context) {
        let new = self.settings.prefs.clone();
        let old = std::mem::replace(&mut self.applied, new.clone());
        if new.appearance != old.appearance {
            ctx.set_theme(match new.appearance {
                Appearance::System => egui::ThemePreference::System,
                Appearance::Light => egui::ThemePreference::Light,
                Appearance::Dark => egui::ThemePreference::Dark,
            });
        }
        if new.download_limit_kib != old.download_limit_kib {
            self.download.flow.set_download_limit(new.download_limit());
        }
        if new.connections != old.connections
            || new.keep_awake_downloading != old.keep_awake_downloading
        {
            self.download.flow.set_options(&new.download_options());
        }
        if new.download_folder != old.download_folder {
            self.download.flow.base_dir = new.download_base(self.env.download_base.clone());
        }
        if new.upload_limit_kib != old.upload_limit_kib {
            self.share.options.upload_limit.set(new.upload_limit());
        }
        self.share.options.keep_awake = new.keep_awake_sharing;
        if new.cloudflared != old.cloudflared {
            let had = self.env.cloudflared.is_some();
            self.env.cloudflared = helper_in_use(&new, self.found_helper.clone());
            if had != self.env.cloudflared.is_some() {
                self.share.tunnel = self.env.cloudflared.is_some();
            }
        }
        // Every view shows the limit in use.
        self.download.limit.sync(new.download_limit_kib);
        self.share.limit.sync(new.upload_limit_kib);
        self.settings_screen
            .download_limit
            .sync(new.download_limit_kib);
        self.settings_screen.upload_limit.sync(new.upload_limit_kib);
    }

    /// The taskbar button's state from every job: a failure first, then running work
    /// added up, then a pause or a retry wait, then work of unknown size. Sharing has
    /// no amount and shows nothing.
    pub fn taskbar_state(&self) -> TaskbarState {
        taskbar::combine(&[
            self.download.taskbar(),
            taskbar::for_op(&self.install.run, self.install.progress()),
            taskbar::for_op(&self.pack.run, self.pack.progress()),
            taskbar::for_op(&self.verify.run, self.verify.progress()),
            taskbar::for_op(&self.update.run, self.update.progress()),
        ])
    }

    /// Each job's state for the finish flash.
    fn job_states(&self) -> [(JobKind, JobState); 5] {
        fn op<T>(o: &Op<T>) -> JobState {
            match o {
                Op::Running(_) => JobState::Running,
                Op::Done(_) => JobState::Succeeded,
                _ => JobState::Other,
            }
        }
        let download = match &self.download.flow.stage {
            Stage::Running { .. } | Stage::Waiting { .. } | Stage::Checking(_) => JobState::Running,
            Stage::Done { .. } => JobState::Succeeded,
            _ => JobState::Other,
        };
        [
            (JobKind::Prepare, op(&self.pack.run)),
            (JobKind::Download, download),
            (JobKind::Install, op(&self.install.run)),
            (JobKind::Check, op(&self.verify.run)),
            (JobKind::Update, op(&self.update.run)),
        ]
    }

    /// Whether the taskbar should start or stop flashing this frame (`focused`: the
    /// window is in front).
    pub fn attention(&mut self, now: Instant, focused: bool) -> crate::attention::Attention {
        let jobs = self.job_states();
        self.watch
            .update(now, &jobs, self.settings.prefs.notify_when_done, focused)
    }

    /// Show progress on the real window's taskbar button and flash it when a long job
    /// finished while the window was in the background.
    pub(super) fn update_taskbar(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        use eframe::wgpu::rwh::{HasWindowHandle, RawWindowHandle};
        let hwnd = match frame.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => return,
        };
        if self.taskbar.is_none() && !self.taskbar_tried {
            self.taskbar_tried = true;
            self.taskbar = crate::win_taskbar::Taskbar::new(hwnd);
        }
        let state = self.taskbar_state();
        if let Some(t) = &mut self.taskbar {
            t.show(state);
        }
        // Unknown focus counts as in front: never flash by mistake.
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        let a = self.attention(Instant::now(), focused);
        if a.flash {
            crate::win_taskbar::flash(hwnd);
        }
        if a.stop {
            crate::win_taskbar::stop_flash(hwnd);
        }
    }
}

/// The `cloudflared` to use: the chosen one while it exists, else the one found at
/// start (as before there was a setting).
pub(super) fn helper_in_use(prefs: &Preferences, found: Option<PathBuf>) -> Option<PathBuf> {
    match &prefs.cloudflared {
        Some(p) if p.is_file() => Some(p.clone()),
        _ => found,
    }
}
