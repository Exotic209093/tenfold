//! Share: serve a store from this PC, with a public https link through a Cloudflare
//! quick tunnel when `cloudflared` is installed, and show transfers as they happen.
//! Once sharing, the link and its Copy button are the screen.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, TextEdit, Ui};
use tenfold_share::serve::ServeStats;

use super::limit::{self, Direction, LimitEditor};
use super::path_of;
use super::theme::{palette, semibold, size};
use super::widgets::{self, Field, Look, Picker, Steps, Tone};
use super::Env;
use crate::errors::{Activity, Explained, Kind};
use crate::eta::Eta;
use crate::format;
use crate::icons::Icon;
use crate::job::Op;
use crate::ops::{self, Public, ShareOptions, Sharing};

/// The command that installs cloudflared.
const INSTALL_CLOUDFLARED: &str = "winget install Cloudflare.cloudflared";

pub struct ShareScreen {
    pub store: String,
    /// Make a public link (only offered with cloudflared installed).
    pub tunnel: bool,
    start: Op<Sharing>,
    pub update: Op<tenfold_share::Manifest>,
    /// The server stopped by itself.
    server_error: Option<Explained>,
    show_detail: bool,
    rate: Eta,
    started: Instant,
    copied: Option<Instant>,
    /// The install command was copied (when).
    copied_command: Option<Instant>,
    /// Sharing was stopped by the user: the old link no longer works.
    stopped: bool,
    /// The prepared copy's folder field is open for changing.
    edit_store: bool,
    /// The public link's state and the server's counters, read once per frame.
    seen: Option<(Public, ServeStats)>,
    /// Upload limit (one handle, shared with the running server) and keep-awake.
    pub options: ShareOptions,
    /// The upload speed limit (the app keeps it in step with Settings).
    pub limit: LimitEditor,
    /// A copy being updated (set by the app every frame): it can't be shared until the
    /// update has finished.
    pub held: Option<PathBuf>,
}

impl ShareScreen {
    pub fn new(tunnel: bool) -> Self {
        Self {
            store: String::new(),
            tunnel,
            start: Op::Idle,
            update: Op::Idle,
            server_error: None,
            show_detail: false,
            rate: Eta::new(Duration::from_secs(5)),
            started: Instant::now(),
            copied: None,
            copied_command: None,
            stopped: false,
            edit_store: false,
            seen: None,
            options: ShareOptions::default(),
            limit: LimitEditor::new(Direction::Upload, "share", None),
            held: None,
        }
    }

    /// Sharing is on.
    pub fn active(&self) -> bool {
        matches!(self.start, Op::Done(_))
    }

    pub fn working(&self) -> bool {
        self.start.running() || self.update.running() || self.active()
    }

    pub fn stop(&mut self) {
        if let Op::Done(s) = &mut self.start {
            s.stop();
        }
        self.start = Op::Idle;
        self.seen = None;
    }

    /// A number for the state (the window scrolls to the top when it changes).
    pub fn state(&self) -> u8 {
        match &self.start {
            Op::Done(_) => 3,
            Op::Running(_) => 2,
            Op::Failed(_) => 5,
            _ if self.server_error.is_some() => 7,
            _ if self.stopped => 6,
            _ => 0,
        }
    }

    /// What sharing is doing, for the navigation.
    pub fn status(&self) -> Option<String> {
        if self.start.running() {
            return Some("Starting…".into());
        }
        if self.update.running() {
            return Some("Updating file list…".into());
        }
        let (public, stats) = self.seen.as_ref()?;
        Some(match public {
            Public::Starting => "Creating link…".into(),
            Public::Failed(_) => "No internet link".into(),
            _ if stats.connections > 0 => "Sending files".into(),
            _ => "Link active".into(),
        })
    }

    pub fn tick(&mut self) {
        self.start.tick(Activity::Share);
        if self.update.tick(Activity::Share) && self.update.done().is_some() {
            // The list is fresh: forget the old error.
            self.start = Op::Idle;
        }
        if let Op::Done(s) = &mut self.start {
            if let Some(e) = s.server_error() {
                self.server_error = Some(crate::errors::explain(&e, Activity::Share));
                self.stop();
            }
        }
        self.seen = match &mut self.start {
            Op::Done(s) => Some((s.public(), s.stats())),
            _ => None,
        };
    }

    /// Draw. `here`: the copy was prepared in this app (the owner's first step is done).
    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker, env: &Env, here: bool) {
        widgets::steps(
            ui,
            &Steps {
                labels: widgets::OWNER,
                current: 1,
                current_done: false,
                earlier_done: here,
            },
        );
        ui.add_space(20.0);
        widgets::header(
            ui,
            "Share a game",
            "Let your friend download the copy from this PC.",
        );
        widgets::card(ui, |ui| {
            if self.active() {
                self.sharing_ui(ui);
            } else if self.start.running() {
                widgets::working(ui, "Starting to share…");
            } else {
                self.setup_ui(ui, picker, env);
            }
        });
    }

    fn setup_ui(&mut self, ui: &mut Ui, picker: &mut Picker, env: &Env) {
        let pal = palette(ui);
        if let Some(e) = &self.server_error {
            let e = e.clone();
            widgets::error_as(
                ui,
                Tone::Danger,
                "Sharing stopped unexpectedly",
                &e,
                &mut self.show_detail,
                |_| {},
            );
            ui.add_space(widgets::SMALL_GAP);
        } else if self.stopped {
            widgets::status(ui, Tone::Info, "Sharing stopped", |ui| {
                widgets::body2(ui, "The old link no longer works.");
            });
            ui.add_space(widgets::SMALL_GAP);
        }
        if let Op::Failed(e) = &self.start {
            let e = e.clone();
            if e.kind == Kind::StaleManifest {
                self.update_ui(ui, &e);
                return;
            }
            widgets::error(ui, &e, &mut self.show_detail);
            ui.add_space(widgets::SMALL_GAP);
        }

        if !self.store.trim().is_empty() && !self.edit_store {
            if widgets::folder_summary(ui, "Prepared copy", self.store.trim(), true) {
                self.edit_store = true;
            }
        } else if widgets::folder_row(
            ui,
            picker,
            Field::ShareStore,
            "Prepared copy",
            "Choose the copy you prepared",
            &mut self.store,
            true,
        ) {
            self.start = Op::Idle;
            self.server_error = None;
        }
        ui.add_space(widgets::GAP);

        if env.cloudflared.is_some() {
            ui.checkbox(
                &mut self.tunnel,
                RichText::new("Create an internet link").color(pal.text),
            );
            if !self.tunnel {
                ui.horizontal(|ui| {
                    ui.add_space(26.0);
                    widgets::helper(ui, "Without it, the link works on this PC only.");
                });
            }
        } else {
            widgets::status(
                ui,
                Tone::Warning,
                "Internet sharing needs cloudflared",
                |ui| {
                    widgets::body2(
                        ui,
                        "To send a link to a friend, install cloudflared on this PC first.",
                    );
                    widgets::disclosure_open(
                        ui,
                        "share-cloudflared",
                        "How to get cloudflared",
                        |ui| {
                            widgets::body2(
                                ui,
                                "Choose Copy command. Open Windows PowerShell from Start, paste \
                                 the command and press Enter. When installation finishes, close \
                                 and reopen tenfold.",
                            );
                            ui.label(
                                RichText::new(INSTALL_CLOUDFLARED)
                                    .monospace()
                                    .color(pal.text),
                            );
                            ui.horizontal(|ui| {
                                if widgets::action(
                                    ui,
                                    Look::Secondary,
                                    "Copy command",
                                    Some(Icon::Copy),
                                    None,
                                    true,
                                )
                                .clicked()
                                {
                                    ui.ctx().copy_text(INSTALL_CLOUDFLARED.to_string());
                                    self.copied_command = Some(Instant::now());
                                }
                                if self
                                    .copied_command
                                    .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
                                {
                                    ui.label(RichText::new("Command copied").color(pal.success));
                                }
                            });
                        },
                    );
                },
            );
        }
        ui.add_space(widgets::SMALL_GAP);
        // A link for this PC only can't reach a friend: it gets a plain warning, not the
        // public one, and an outlined button, so it never looks like the way to share.
        let internet = env.cloudflared.is_some() && self.tunnel;
        if internet {
            widgets::status(
                ui,
                Tone::Info,
                "Anyone with this link can download the game",
                |ui| {
                    widgets::body2(ui, "Only send it to someone you trust.");
                },
            );
            ui.add_space(8.0);
        } else {
            widgets::body2(ui, "Only share links with people you trust.");
        }
        widgets::body2(ui, "Keep tenfold open and this PC on while sharing.");
        ui.add_space(widgets::SMALL_GAP);
        let held = path_of(&self.store).is_some_and(|s| {
            self.held
                .as_deref()
                .is_some_and(|h| crate::library::same_path(h, &s))
        });
        if held {
            widgets::message(
                ui,
                Tone::Info,
                "This copy is being updated. Share it when the update has finished.",
            );
            ui.add_space(8.0);
        }
        let label = match (internet, self.stopped || self.server_error.is_some()) {
            (true, false) => "Start sharing",
            (true, true) => "Start sharing again",
            (false, _) => "Start sharing on this PC only",
        };
        let look = if internet {
            Look::Primary
        } else {
            // Item spacing puts it 8 points above the button.
            widgets::body2(ui, "Your friend can't use this link on another PC.");
            Look::Secondary
        };
        let ready = path_of(&self.store).is_some() && !held;
        if widgets::action(ui, look, label, None, None, ready).clicked() {
            if let Some(store) = path_of(&self.store) {
                let exe = env.cloudflared.clone().filter(|_| self.tunnel);
                self.server_error = None;
                self.stopped = false;
                self.show_detail = false;
                self.edit_store = false;
                self.rate.reset();
                self.started = Instant::now();
                let opts = self.options.clone();
                self.start.start("share", move |_| {
                    Sharing::start_with(&store, exe.as_deref(), &opts)
                });
            }
        }
        if env.cloudflared.is_some() {
            ui.add_space(8.0);
            widgets::disclosure(ui, "share-how", "How internet sharing works", None, |ui| {
                widgets::body2(
                    ui,
                    "Cloudflare creates a temporary link. A new link is created each time you \
                     share. The game copy is sent from this PC; Cloudflare passes it on.",
                );
            });
        }
    }

    /// The file list is out of date: update it, then start again.
    fn update_ui(&mut self, ui: &mut Ui, e: &Explained) {
        widgets::status(ui, Tone::Warning, &e.summary, |ui| {
            widgets::body2(ui, &e.next);
        });
        ui.add_space(widgets::SMALL_GAP);
        if let Op::Failed(ue) = &self.update {
            let ue = ue.clone();
            widgets::error_as(
                ui,
                Tone::Danger,
                "Couldn't update the file list",
                &ue,
                &mut self.show_detail,
                |_| {},
            );
            ui.add_space(widgets::SMALL_GAP);
        }
        if self.update.running() {
            widgets::working(ui, "Updating the file list…");
        } else if widgets::primary(ui, "Update file list", true) {
            if let Some(store) = path_of(&self.store) {
                self.update
                    .start("manifest", move |s| ops::update_manifest(&store, &*s));
            }
        }
    }

    /// The link, the keep-awake notice and the transfers of a running share.
    fn sharing_ui(&mut self, ui: &mut Ui) {
        let pal = palette(ui);
        let Op::Done(sharing) = &mut self.start else {
            return;
        };
        let (public, stats) = self
            .seen
            .clone()
            .unwrap_or_else(|| (sharing.public(), sharing.stats()));
        let local = sharing.local_url.clone();
        let awake = sharing.awake.load(std::sync::atomic::Ordering::Relaxed);
        let log = sharing.log.snapshot();
        let (copy_bytes, copy_files) = (sharing.bytes, sharing.files);
        let tunnel_log = sharing.tunnel_log();
        self.rate.update(self.started.elapsed(), stats.bytes_sent);

        match &public {
            Public::Starting => {
                widgets::working(ui, "Creating an internet link…");
                widgets::helper(ui, "This usually takes a few seconds.");
            }
            Public::Ready(url) => {
                widgets::result_heading(ui, Icon::CircleCheck, pal.success, "Your link is ready");
                ui.add_space(8.0);
                self.link_row(ui, "Send this link to your friend", url, "Copy link");
                widgets::body2(ui, "Ask them to open tenfold and choose Download a game.");
            }
            Public::Off => {
                widgets::status(ui, Tone::Info, "This link works on this PC only", |ui| {
                    widgets::body2(
                        ui,
                        "Another computer can't use it. To share over the internet, stop \
                         sharing, install cloudflared and start again.",
                    );
                });
                ui.add_space(8.0);
                self.link_row(ui, "Local link", &local, "Copy local link");
            }
            Public::Failed(why) => {
                let detail = format!("{why}\n{}", tunnel_log.join("\n"));
                widgets::status(ui, Tone::Danger, "Couldn't create an internet link", |ui| {
                    widgets::body2(ui, "Stop sharing and try again.");
                    widgets::technical(ui, &detail, &mut self.show_detail);
                });
            }
        }
        ui.add_space(widgets::SMALL_GAP);
        if awake {
            widgets::body2(
                ui,
                "Keep tenfold open and this PC on. Your screen can turn off while sharing.",
            );
        } else {
            widgets::status(
                ui,
                Tone::Warning,
                "tenfold couldn't keep your PC awake",
                |ui| {
                    widgets::body2(ui, "Prevent it from sleeping until the download finishes.");
                },
            );
        }
        ui.add_space(widgets::GAP);

        let activity = if stats.connections > 0 {
            "Sending files"
        } else if stats.bytes_sent > 0 || !log.transfers.is_empty() {
            "No active transfers"
        } else {
            "Waiting for your friend to connect"
        };
        widgets::section(ui, activity);
        ui.add_space(4.0);
        let speed = self
            .rate
            .speed()
            .filter(|s| *s > 0.0)
            .map_or_else(|| "—".to_string(), format::rate);
        ui.columns(3, |cols| {
            for (col, (k, v)) in cols.iter_mut().zip([
                ("Sent", format::bytes(stats.bytes_sent)),
                ("Speed", speed),
                ("Connections", stats.connections.to_string()),
            ]) {
                widgets::helper(col, k);
                col.label(
                    RichText::new(v)
                        .font(semibold(size::SECTION))
                        .color(pal.text),
                );
            }
        });
        ui.add_space(8.0);
        widgets::disclosure(ui, "share-transfers", "Transfer details", None, |ui| {
            widgets::facts(
                ui,
                &[
                    (
                        "Prepared copy",
                        format!(
                            "{} · {}",
                            format::bytes(copy_bytes),
                            format::files(copy_files)
                        ),
                    ),
                    (
                        "Completed file transfers",
                        format::count(log.completed_files),
                    ),
                ],
            );
            if log.transfers.is_empty() {
                return;
            }
            ui.add_space(4.0);
            egui::Grid::new("transfers")
                .num_columns(4)
                .spacing([18.0, 4.0])
                .show(ui, |ui| {
                    for h in ["File", "Sent", "Speed", ""] {
                        widgets::helper(ui, h);
                    }
                    ui.end_row();
                    for t in log.transfers.iter().rev().take(12) {
                        ui.label(RichText::new(&t.path).monospace());
                        ui.label(format::bytes(t.sent));
                        let speed = if t.seconds > 0.0 {
                            t.sent as f64 / t.seconds
                        } else {
                            0.0
                        };
                        ui.label(format::rate(speed));
                        ui.label(if t.complete {
                            "Complete"
                        } else {
                            "Interrupted · can resume"
                        });
                        ui.end_row();
                    }
                });
        });
        ui.add_space(widgets::GAP);
        if widgets::secondary(ui, "Stop sharing", true) {
            self.stop();
            self.stopped = true;
            return;
        }
        ui.add_space(widgets::SMALL_GAP);
        limit::disclosure(ui, "share-limit", &mut self.limit);
    }

    /// A read-only link with its Copy button and, for three seconds after copying, a
    /// note that takes no room from anything else.
    fn link_row(&mut self, ui: &mut Ui, label: &str, link: &str, copy: &str) {
        let pal = palette(ui);
        let l = widgets::field_label(ui, label);
        let fresh = self
            .copied
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
        // Room for the button (at least 168 wide) and the note beside it.
        let words = ui
            .painter()
            .layout_no_wrap(copy.to_string(), semibold(size::BODY), pal.text)
            .size()
            .x;
        let button_w = (words + 18.0 + 8.0 + 2.0 * 16.0 + 4.0).max(168.0);
        let note_w = 116.0;
        let beside = ui.available_width() - button_w - note_w - 3.0 * 8.0;
        // When narrow the link gets a line of its own and the button goes under it.
        let stacked = beside < 280.0;
        let field = |ui: &mut Ui, w: f32| {
            let mut text = link;
            ui.add(
                TextEdit::singleline(&mut text)
                    .desired_width(w)
                    .margin(egui::Margin::symmetric(10, 12))
                    .font(egui::TextStyle::Monospace),
            )
            .labelled_by(l.id);
        };
        if stacked {
            field(ui, ui.available_width());
        }
        let mut clicked = false;
        ui.horizontal(|ui| {
            ui.set_min_height(44.0);
            if !stacked {
                field(ui, beside);
            }
            clicked =
                widgets::action(ui, Look::Primary, copy, Some(Icon::Copy), None, true).clicked();
            if fresh {
                widgets::icon(ui, Icon::CircleCheck, 16.0, pal.success);
                ui.label(RichText::new("Link copied").color(pal.success));
            }
        });
        ui.add_space(4.0);
        if clicked {
            ui.ctx().copy_text(link.to_string());
            self.copied = Some(Instant::now());
        }
    }
}
