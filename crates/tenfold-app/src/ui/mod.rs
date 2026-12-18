//! The window (egui through eframe, drawn with wgpu on Direct3D 12).
//!
//! [`App::show`] draws one frame into a [`egui::Ui`]: the real window calls it from
//! eframe, the headless tests from `egui_kittest`. Every long operation runs in a
//! [`crate::job::Job`]; a frame only reads progress and polls for results, and asks to
//! be drawn again shortly while anything runs.

mod download;
mod install;
mod pack;
mod share;
mod verify;
pub mod widgets;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use eframe::egui::{self, RichText, Ui, ViewportCommand};

use crate::settings::Settings;

pub use download::DownloadScreen;
pub use install::InstallScreen;
pub use pack::PackScreen;
pub use share::ShareScreen;
pub use verify::VerifyScreen;
use widgets::Picker;

/// Where the app finds things, so tests can point it at temporary folders.
#[derive(Clone, Debug)]
pub struct Env {
    /// Settings file; None to keep settings in memory only.
    pub settings_path: Option<PathBuf>,
    /// Steam's folder; None if Steam is not installed.
    pub steam_root: Option<PathBuf>,
    /// The `cloudflared` program; None if not installed.
    pub cloudflared: Option<PathBuf>,
    /// Where downloads go by default.
    pub download_base: PathBuf,
    /// Native folder dialogs (off in tests).
    pub dialogs: bool,
}

impl Env {
    /// The real environment of this PC and user. For trying the app out without
    /// touching the user's own settings or Steam library, `TENFOLD_APP_SETTINGS` (a
    /// settings file), `TENFOLD_APP_STEAM` (a Steam folder, or `none`) and
    /// `TENFOLD_APP_DOWNLOADS` (the default download folder) override what is found.
    pub fn detect() -> Self {
        let var = |name| std::env::var_os(name).filter(|v| !v.is_empty());
        let steam_root = match var("TENFOLD_APP_STEAM") {
            Some(v) if v == "none" => None,
            Some(v) => Some(PathBuf::from(v)),
            None => crate::steam::steam_root(),
        };
        Self {
            settings_path: var("TENFOLD_APP_SETTINGS")
                .map(PathBuf::from)
                .or_else(crate::settings::default_path),
            steam_root,
            cloudflared: crate::tunnel::find_cloudflared(),
            download_base: var("TENFOLD_APP_DOWNLOADS")
                .map(PathBuf::from)
                .unwrap_or_else(crate::download::default_base_dir),
            dialogs: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Download,
    Install,
    Pack,
    Share,
    Verify,
}

impl Screen {
    fn label(self) -> &'static str {
        match self {
            Screen::Download => "Download",
            Screen::Install => "Install",
            Screen::Pack => "Pack",
            Screen::Share => "Share",
            Screen::Verify => "Verify",
        }
    }
}

/// The whole app.
pub struct App {
    pub screen: Screen,
    pub env: Env,
    pub settings: Settings,
    pub picker: Picker,
    pub download: DownloadScreen,
    pub install: InstallScreen,
    pub pack: PackScreen,
    pub share: ShareScreen,
    pub verify: VerifyScreen,
    /// Settings as last saved, to save only on change.
    saved: Settings,
    /// The finished download last seen (to record it once, not every frame).
    seen_download: Option<PathBuf>,
    styled: bool,
    /// The user asked to close while something runs: asking whether to.
    confirm_close: bool,
    /// Closing was confirmed.
    closing: bool,
}

impl App {
    pub fn new(env: Env) -> Self {
        let settings = env
            .settings_path
            .as_deref()
            .map(Settings::load)
            .unwrap_or_default();
        let mut download = DownloadScreen::new(env.download_base.clone());
        if let Some(p) = &settings.download {
            download.flow.resume(p);
        }
        let mut install = InstallScreen::default();
        if let Some(s) = &settings.downloaded_store {
            install.set_store(s);
        }
        let mut share = ShareScreen::new(env.cloudflared.is_some());
        if let Some(s) = &settings.packed_store {
            share.store = s.display().to_string();
        }
        let pack = PackScreen::new(settings.preset);
        let picker = Picker::new(env.dialogs);
        // An unfinished download first; else a finished one waiting to be installed.
        let screen = if settings.download.is_none() && settings.downloaded_store.is_some() {
            Screen::Install
        } else {
            Screen::Download
        };
        Self {
            screen,
            saved: settings.clone(),
            seen_download: None,
            settings,
            env,
            picker,
            download,
            install,
            pack,
            share,
            verify: VerifyScreen::default(),
            styled: false,
            confirm_close: false,
            closing: false,
        }
    }

    /// What closing now would interrupt, in a sentence; None if nothing.
    pub fn busy(&self) -> Option<&'static str> {
        if self.download.active() {
            Some("A download is in progress. Closing pauses it; it continues when you open the app again.")
        } else if self.share.active() {
            Some("You are sharing a game. Closing stops sharing, and the link stops working.")
        } else if self.install.running() {
            Some("Installing is in progress. Closing stops it; installing again later continues where it stopped.")
        } else if self.pack.running() {
            Some("Packing is in progress. Closing stops it, and what was packed so far is removed.")
        } else if self.verify.running() {
            Some("A store is being checked. Closing stops the check.")
        } else {
            None
        }
    }

    /// Draw one frame.
    pub fn show(&mut self, ui: &mut Ui) {
        if !self.styled {
            style(ui.ctx());
            self.styled = true;
        }
        self.tick();

        egui::Panel::left("nav")
            .resizable(false)
            .exact_size(176.0)
            .show(ui, |ui| self.nav(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink(false)
                .show(ui, |ui| {
                    ui.set_max_width(760.0);
                    ui.add_space(8.0);
                    match self.screen {
                        Screen::Download => self.download_ui(ui),
                        Screen::Install => self.install_ui(ui),
                        Screen::Pack => self.pack_ui(ui),
                        Screen::Share => self.share.show(ui, &mut self.picker, &self.env),
                        Screen::Verify => self.verify.show(ui, &mut self.picker),
                    }
                    ui.add_space(24.0);
                });
        });

        if self.confirm_close {
            self.close_dialog(ui.ctx());
        }
        self.save_settings();
        // Keep drawing while anything moves (progress, retry countdowns, dialogs).
        if self.busy().is_some() || self.working() || self.picker.busy() {
            ui.ctx().request_repaint_after(Duration::from_millis(150));
        }
    }

    /// Any background work at all (including short checks).
    pub fn working(&self) -> bool {
        self.download.active()
            || self.install.working()
            || self.pack.working()
            || self.share.working()
            || self.verify.running()
    }

    fn tick(&mut self) {
        self.download.flow.tick();
        let finished = self.download.flow.finished().map(PathBuf::from);
        if finished != self.seen_download {
            if finished.is_some() {
                self.settings.downloaded_store = finished.clone();
            }
            self.seen_download = finished;
        }
        self.settings.download = self.download.flow.pending();
        self.install.tick(&self.env);
        self.pack.tick();
        if let Some(store) = self.pack.finished_store() {
            self.settings.packed_store = Some(store);
        }
        self.settings.preset = self.pack.preset;
        self.share.tick();
        self.verify.tick();
    }

    fn save_settings(&mut self) {
        if self.settings == self.saved {
            return;
        }
        if let Some(p) = &self.env.settings_path {
            // Best effort: a failure only loses the resume hint.
            let _ = self.settings.save(p);
        }
        self.saved = self.settings.clone();
    }

    fn nav(&mut self, ui: &mut Ui) {
        ui.add_space(12.0);
        ui.label(RichText::new("tenfold").size(22.0).strong());
        ui.add_space(16.0);
        let groups: [(&str, &[Screen]); 3] = [
            ("GET A GAME", &[Screen::Download, Screen::Install]),
            ("SHARE A GAME", &[Screen::Pack, Screen::Share]),
            ("CHECK", &[Screen::Verify]),
        ];
        for (title, screens) in groups {
            ui.label(RichText::new(title).weak().small());
            for &s in screens {
                let busy = match s {
                    Screen::Download => self.download.active(),
                    Screen::Install => self.install.running(),
                    Screen::Pack => self.pack.running(),
                    Screen::Share => self.share.active(),
                    Screen::Verify => self.verify.running(),
                };
                let text = if busy {
                    format!("{}  •", s.label())
                } else {
                    s.label().to_string()
                };
                let r = ui.add_sized(
                    [ui.available_width(), 32.0],
                    egui::Button::selectable(self.screen == s, RichText::new(text).size(16.0)),
                );
                if r.clicked() {
                    self.screen = s;
                }
            }
            ui.add_space(14.0);
        }
    }

    fn download_ui(&mut self, ui: &mut Ui) {
        if self.download.show(ui, &mut self.picker) {
            // "Next: Install" with the downloaded store.
            if let Some(dir) = self.download.flow.finished() {
                self.install.set_store(dir);
            }
            self.screen = Screen::Install;
        }
    }

    fn install_ui(&mut self, ui: &mut Ui) {
        self.install.show(ui, &mut self.picker, &self.env);
        if let Some(gone) = self.install.take_deleted() {
            if self.settings.downloaded_store.as_ref() == Some(&gone) {
                self.settings.downloaded_store = None;
            }
            // The Download screen no longer offers a store that is gone.
            if self.download.flow.finished() == Some(gone.as_path()) {
                self.download.flow.reset();
            }
        }
    }

    fn pack_ui(&mut self, ui: &mut Ui) {
        if let Some(store) = self.pack.show(ui, &mut self.picker) {
            self.share.store = store.display().to_string();
            self.screen = Screen::Share;
        }
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        let why = self.busy().unwrap_or("Nothing is running any more.");
        let r = egui::Modal::new(egui::Id::unique("confirm-close")).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(RichText::new("Close tenfold?").strong().size(18.0));
            ui.add_space(8.0);
            ui.label(why);
            ui.add_space(12.0);
            let mut choice = None;
            ui.horizontal(|ui| {
                if widgets::primary(ui, "Keep it open", true) {
                    choice = Some(false);
                }
                if widgets::secondary(ui, "Close", true) {
                    choice = Some(true);
                }
            });
            choice
        });
        match r.inner {
            Some(true) => {
                self.confirm_close = false;
                self.closing = true;
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            Some(false) => self.confirm_close = false,
            None if r.should_close() => self.confirm_close = false,
            None => {}
        }
    }

    /// Stop everything because the window is closing: pause the download (it resumes
    /// next time), stop sharing and the tunnel, stop other work.
    pub fn shut_down(&mut self) {
        let resume = self.download.flow.pending().filter(|p| !p.paused);
        self.download.flow.pause();
        self.share.stop();
        self.install.cancel();
        self.pack.cancel();
        self.verify.cancel();
        // A download running at close resumes by itself next time.
        if resume.is_some() {
            self.settings.download = resume;
        }
        self.save_settings();
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if ui.ctx().input(|i| i.viewport().close_requested())
            && !self.closing
            && self.busy().is_some()
        {
            ui.ctx().send_viewport_cmd(ViewportCommand::CancelClose);
            self.confirm_close = true;
        }
        self.show(ui);
    }

    fn on_exit(&mut self) {
        self.shut_down();
    }
}

/// Text sizes and spacing for the whole app.
fn style(ctx: &egui::Context) {
    ctx.all_styles_mut(|s| {
        use egui::{FontId, TextStyle};
        s.text_styles
            .insert(TextStyle::Body, FontId::proportional(15.0));
        s.text_styles
            .insert(TextStyle::Button, FontId::proportional(15.0));
        s.text_styles
            .insert(TextStyle::Small, FontId::proportional(12.5));
        s.text_styles
            .insert(TextStyle::Monospace, FontId::monospace(13.0));
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.interact_size.y = 28.0;
    });
}

/// Open the window and run until it is closed.
pub fn run() -> ExitCode {
    // A panic on the window's own thread ends the app: say so in a box, as there is no
    // console. Worker panics are caught and shown as errors on their screen instead.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() == Some("main") {
            crate::win::error_box(
                "tenfold stopped",
                &format!("Something went wrong inside tenfold and it has to close.\n\n{info}"),
            );
        }
        default_hook(info);
    }));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("tenfold")
            .with_inner_size([980.0, 720.0])
            .with_min_inner_size([760.0, 520.0]),
        ..eframe::NativeOptions::default()
    };
    let env = Env::detect();
    let result = eframe::run_native(
        "tenfold",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(env)))),
    );
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            crate::win::error_box(
                "tenfold could not start",
                &format!(
                    "The window could not be opened. Updating the graphics driver usually fixes this.\n\n{e}"
                ),
            );
            ExitCode::FAILURE
        }
    }
}

/// The text of a path field as a path, if it names something.
pub fn path_of(text: &str) -> Option<PathBuf> {
    let t = text.trim().trim_matches('"');
    (!t.is_empty()).then(|| PathBuf::from(t))
}
