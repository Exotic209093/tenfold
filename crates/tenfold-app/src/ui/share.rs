//! Share: serve a store from this PC, with a public https link through a Cloudflare
//! quick tunnel when `cloudflared` is installed, and show transfers as they happen.

use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, TextEdit, Ui};

use super::path_of;
use super::widgets::{self, Field, Picker};
use super::Env;
use crate::errors::Activity;
use crate::eta::Eta;
use crate::format;
use crate::job::Op;
use crate::ops::{self, Public, Sharing};

pub struct ShareScreen {
    pub store: String,
    /// Make a public link (only offered with cloudflared installed).
    pub tunnel: bool,
    start: Op<Sharing>,
    update: Op<tenfold_share::Manifest>,
    /// The server stopped by itself.
    server_error: Option<crate::errors::Explained>,
    show_detail: bool,
    rate: Eta,
    started: Instant,
    copied: Option<Instant>,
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
    }

    pub fn show(&mut self, ui: &mut Ui, picker: &mut Picker, env: &Env) {
        widgets::header(
            ui,
            "Share a game",
            "Let a friend download a store from this PC. They paste the link into the \
             Download screen of this app.",
        );
        let idle = matches!(self.start, Op::Idle | Op::Failed(_) | Op::Cancelled);
        if widgets::folder_row(
            ui,
            picker,
            Field::ShareStore,
            "Store to share",
            "the store folder you packed",
            &mut self.store,
            idle,
        ) {
            self.start = Op::Idle;
            self.server_error = None;
        }
        ui.add_space(widgets::GAP);

        match &mut self.start {
            Op::Done(sharing) => {
                sharing_view(ui, sharing, &mut self.rate, self.started, &mut self.copied);
                ui.add_space(widgets::GAP);
                if widgets::primary(ui, "Stop sharing", true) {
                    self.stop();
                }
                return;
            }
            Op::Running(_) => {
                widgets::progress(ui, None, "Starting…");
                return;
            }
            Op::Failed(e) => {
                let e = e.clone();
                widgets::error(ui, &e, &mut self.show_detail);
                if e.kind == crate::errors::Kind::StaleManifest {
                    ui.add_space(6.0);
                    match &self.update {
                        Op::Running(_) => widgets::progress(ui, None, "Updating the file list…"),
                        _ => {
                            if widgets::secondary(ui, "Update file list", true) {
                                if let Some(store) = path_of(&self.store) {
                                    self.update.start("manifest", move |s| {
                                        ops::update_manifest(&store, &*s)
                                    });
                                }
                            }
                        }
                    }
                }
                ui.add_space(widgets::GAP);
            }
            _ => {}
        }
        if let Some(e) = &self.server_error {
            let e = e.clone();
            widgets::error(ui, &e, &mut self.show_detail);
            ui.add_space(widgets::GAP);
        }

        if env.cloudflared.is_some() {
            ui.checkbox(
                &mut self.tunnel,
                "Make a link that works over the internet (Cloudflare quick tunnel)",
            );
            ui.label(
                RichText::new(
                    "Uses Cloudflare's free quick tunnel: a temporary https link, new each time \
                     you start sharing. Anyone with the link can download this store.",
                )
                .weak(),
            );
        } else {
            widgets::info(ui, |ui| {
                ui.label(
                    "cloudflared is not installed, so the link will only work on this PC. To \
                     share over the internet, install it (in a terminal: winget install \
                     Cloudflare.cloudflared) and open this app again.",
                );
            });
        }
        ui.add_space(widgets::GAP);
        let ready = path_of(&self.store).is_some();
        if widgets::primary(ui, "Start sharing", ready) {
            if let Some(store) = path_of(&self.store) {
                let exe = env.cloudflared.clone().filter(|_| self.tunnel);
                self.server_error = None;
                self.show_detail = false;
                self.rate.reset();
                self.started = Instant::now();
                self.start
                    .start("share", move |_| Sharing::start(&store, exe.as_deref()));
            }
        }
    }
}

/// The link, the keep-awake notice and the transfers of a running share.
fn sharing_view(
    ui: &mut Ui,
    sharing: &mut Sharing,
    rate: &mut Eta,
    started: Instant,
    copied: &mut Option<Instant>,
) {
    let public = sharing.public();
    let link = match &public {
        Public::Ready(url) => Some(url.clone()),
        Public::Off => Some(sharing.local_url.clone()),
        Public::Starting | Public::Failed(_) => None,
    };
    widgets::info(ui, |ui| {
        match &public {
            Public::Starting => {
                widgets::progress(ui, None, "Getting a public link from Cloudflare…");
            }
            Public::Failed(why) => {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "Cloudflare did not give a public link, so only this PC can download.",
                );
                let mut detail = format!("{why}\n{}", sharing.tunnel_log().join("\n"));
                ui.collapsing("Details", |ui| {
                    ui.add(
                        TextEdit::multiline(&mut detail.as_str())
                            .code_editor()
                            .desired_width(ui.available_width()),
                    );
                });
                if ui.button("Copy details").clicked() {
                    ui.ctx().copy_text(std::mem::take(&mut detail));
                }
            }
            Public::Ready(_) => {
                ui.label(RichText::new("Send this link to your friend:").strong());
            }
            Public::Off => {
                ui.label(RichText::new("Link (works on this PC only):").strong());
            }
        }
        if let Some(link) = &link {
            ui.horizontal(|ui| {
                let mut text = link.as_str();
                let w = ui.available_width() - 90.0;
                ui.add(
                    TextEdit::singleline(&mut text)
                        .desired_width(w.max(200.0))
                        .font(egui::TextStyle::Monospace),
                );
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(link.clone());
                    *copied = Some(Instant::now());
                }
            });
            if copied.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
                ui.label(RichText::new("Copied.").weak());
            }
        }
    });
    ui.add_space(widgets::GAP);
    let awake = sharing.awake.load(std::sync::atomic::Ordering::Relaxed);
    widgets::notice(
        ui,
        if awake {
            "The link works only while this window is open and this PC is on. Sleep is \
                 blocked while sharing (the screen may still turn off). Closing the app or \
                 stopping sharing ends the link; a new one is made next time."
        } else {
            "The link works only while this window is open and this PC is awake. Sleep \
                 could not be blocked: keep the PC from sleeping while your friend downloads."
        },
    );
    ui.add_space(widgets::GAP);

    let stats = sharing.stats();
    rate.update(started.elapsed(), stats.bytes_sent);
    let log = sharing.log.snapshot();
    widgets::section(ui, "Transfers");
    widgets::facts(
        ui,
        "share-stats",
        &[
            (
                "Store",
                format!(
                    "{} ({})",
                    format::bytes(sharing.bytes),
                    format::files(sharing.files)
                ),
            ),
            ("Sent so far", format::bytes(stats.bytes_sent)),
            (
                "Sending now",
                format!(
                    "{} · {} open connections",
                    format::rate(rate.speed().unwrap_or(0.0)),
                    stats.connections
                ),
            ),
            ("Files sent completely", format::count(log.completed_files)),
        ],
    );
    if log.transfers.is_empty() {
        ui.label(RichText::new("Nothing downloaded yet.").weak());
        return;
    }
    egui::Grid::new("transfers")
        .num_columns(4)
        .striped(true)
        .spacing([18.0, 4.0])
        .show(ui, |ui| {
            for h in ["File", "Sent", "Speed", ""] {
                ui.label(RichText::new(h).weak());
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
                    "done"
                } else {
                    "interrupted (resumes)"
                });
                ui.end_row();
            }
        });
}
