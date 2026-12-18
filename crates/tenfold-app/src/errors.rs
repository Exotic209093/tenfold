//! Errors in plain language: what happened, and what to do next. The full error chain
//! stays available as `detail` for anyone who wants it (or is asked to send it on).

use std::io;

use tenfold_store::is_cancelled;

/// What was being done when the error happened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Activity {
    Pack,
    Clean,
    Share,
    CheckLink,
    Download,
    Install,
    Verify,
    Delete,
}

impl Activity {
    fn doing(self) -> &'static str {
        match self {
            Activity::Pack => "Packing",
            Activity::Clean => "Cleaning the store",
            Activity::Share => "Sharing",
            Activity::CheckLink => "Checking the link",
            Activity::Download => "The download",
            Activity::Install => "Installing",
            Activity::Verify => "Checking the store",
            Activity::Delete => "Deleting the download",
        }
    }
}

/// The kind of failure, for the screens that act on it (the download retries
/// `Network` on its own).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Cancelled,
    Network,
    LinkGone,
    NotAStore,
    StaleManifest,
    DiskFull,
    AccessDenied,
    InUse,
    Damaged,
    Internal,
    Other,
}

/// An error, explained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Explained {
    pub kind: Kind,
    /// What went wrong, in a sentence.
    pub summary: String,
    /// What to do about it.
    pub next: String,
    /// The full error chain.
    pub detail: String,
}

/// Context marking an error as "this folder is not a usable store" (see [`explain`]).
#[derive(Debug)]
pub struct NotAStore(pub String);

impl std::fmt::Display for NotAStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is not a complete tenfold store", self.0)
    }
}

/// A worker that panicked: a bug, reported as an error rather than a crash.
#[derive(Debug)]
pub struct Panicked(pub String);

impl std::fmt::Display for Panicked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "internal error (panic): {}", self.0)
    }
}

impl std::error::Error for Panicked {}

/// Explain `err`, which happened during `during`.
pub fn explain(err: &anyhow::Error, during: Activity) -> Explained {
    let detail = format!("{err:#}");
    let (kind, summary, next) = classify(err, during, &detail);
    Explained {
        kind,
        summary,
        next: next.to_string(),
        detail,
    }
}

fn classify(err: &anyhow::Error, during: Activity, detail: &str) -> (Kind, String, &'static str) {
    let doing = during.doing();
    if is_cancelled(err) {
        return (
            Kind::Cancelled,
            format!("{doing} was stopped."),
            "Start it again when you are ready; it continues where it left off.",
        );
    }
    if err.downcast_ref::<Panicked>().is_some() {
        return (
            Kind::Internal,
            format!("{doing} stopped because of a problem inside this app."),
            "Try again. If it happens again, copy the details below and send them to whoever gave you the app.",
        );
    }
    if let Some(e) = io_error(err) {
        match (e.kind(), e.raw_os_error()) {
            // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL; ENOSPC.
            (io::ErrorKind::StorageFull, _) | (_, Some(39 | 112)) => {
                return (
                    Kind::DiskFull,
                    "The drive is full.".to_string(),
                    "Free up space on that drive (or pick a folder on another drive), then start again. What is done so far is kept.",
                );
            }
            // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
            (_, Some(32 | 33)) => {
                return (
                    Kind::InUse,
                    "A file is in use by another program.".to_string(),
                    "Close the game, its launcher (Steam) and any program using these files, then start again.",
                );
            }
            (io::ErrorKind::PermissionDenied, _) => {
                return (
                    Kind::AccessDenied,
                    "Windows did not allow access to a file or folder.".to_string(),
                    "Close the game and its launcher, or choose a folder in your own user folder (for example Documents), then start again.",
                );
            }
            _ => {}
        }
    }
    if tenfold_share::gave_up(err) {
        return (
            Kind::Network,
            "The connection keeps failing.".to_string(),
            "Check your internet connection. The download picks up where it stopped; nothing is lost.",
        );
    }
    let lower = detail.to_ascii_lowercase();
    if during == Activity::CheckLink || during == Activity::Download {
        if ["status 404", "status 410", "status 403", "status 401"]
            .iter()
            .any(|s| lower.contains(s))
        {
            return (
                Kind::LinkGone,
                "The link does not work any more.".to_string(),
                "Links only work while the sender's app is sharing, and each sharing session has a new link. Ask for a fresh link and paste it here; what you downloaded so far is kept.",
            );
        }
        if lower.contains("manifest at") {
            return (
                Kind::LinkGone,
                "The link does not lead to a game shared with tenfold.".to_string(),
                "Copy the whole link again from the message you were sent and paste it here.",
            );
        }
    }
    if err.downcast_ref::<NotAStore>().is_some() {
        return (
            Kind::NotAStore,
            "That folder is not a complete tenfold store.".to_string(),
            "Choose the folder you downloaded into (it holds manifest.json and a packs folder). If the download did not finish, finish it on the Download screen first.",
        );
    }
    if during == Activity::Share && lower.contains("manifest") {
        return (
            Kind::StaleManifest,
            "The store's file list (manifest.json) is missing or out of date.".to_string(),
            "Use \"Update file list\" below, then start sharing again.",
        );
    }
    if lower.contains("blake3") || lower.contains("corrupt") || lower.contains("checksum") {
        return (
            Kind::Damaged,
            "Some data is damaged.".to_string(),
            match during {
                Activity::Install => "Download the game again (the Download screen keeps the good parts and fetches only what is needed), then try again.",
                Activity::Verify => "If you downloaded this store, download it again: the Download screen keeps the good parts and fetches only what is needed. If you packed it, pack the game again.",
                _ => "Start again. If it keeps happening, the drive may be failing.",
            },
        );
    }
    (
        Kind::Other,
        format!("{doing} stopped because of an error."),
        "Try again. If it happens again, copy the details below and send them to whoever gave you the app.",
    )
}

/// The first I/O error in the chain.
fn io_error(err: &anyhow::Error) -> Option<&io::Error> {
    err.chain().find_map(|c| c.downcast_ref::<io::Error>())
}

/// The message of a panic payload.
pub fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, Context};

    fn kind(err: anyhow::Error, during: Activity) -> Kind {
        let e = explain(&err, during);
        assert!(!e.summary.is_empty() && !e.next.is_empty());
        assert_eq!(e.detail, format!("{err:#}"));
        e.kind
    }

    #[test]
    fn kinds() {
        use Activity::*;
        assert_eq!(
            kind(anyhow!(tenfold_store::Cancelled), Download),
            Kind::Cancelled
        );
        assert_eq!(
            kind(anyhow!(Panicked("boom".into())), Install),
            Kind::Internal
        );
        let full = io::Error::from_raw_os_error(112);
        let full = anyhow!(full).context("write x");
        // ERROR_DISK_FULL on Windows; on unix 112 is another error, so use the kind.
        let full_kind = io::Error::new(io::ErrorKind::StorageFull, "no space");
        assert_eq!(
            kind(anyhow!(full_kind).context("write"), Install),
            Kind::DiskFull
        );
        if cfg!(windows) {
            assert_eq!(kind(full, Install), Kind::DiskFull);
            let in_use = anyhow!(io::Error::from_raw_os_error(32)).context("open");
            assert_eq!(kind(in_use, Install), Kind::InUse);
        }
        let denied = anyhow!(io::Error::from(io::ErrorKind::PermissionDenied)).context("create");
        assert_eq!(kind(denied, Install), Kind::AccessDenied);
        let gone = anyhow!("GET https://x/t/manifest.json: status 404");
        assert_eq!(kind(gone, CheckLink), Kind::LinkGone);
        let net =
            anyhow!("connection reset").context(tenfold_share::GaveUp("packs/00000.pack".into()));
        assert_eq!(kind(net, Download), Kind::Network);
        let not_store = anyhow!("open index").context(NotAStore("D:\\x".into()));
        assert_eq!(kind(not_store, Install), Kind::NotAStore);
        let stale = anyhow!("manifest.json is stale: run tenfold manifest");
        assert_eq!(kind(stale, Share), Kind::StaleManifest);
        let bad = anyhow!("a.pak: BLAKE3 mismatch");
        assert_eq!(kind(bad, Verify), Kind::Damaged);
        assert_eq!(kind(anyhow!("something else"), Pack), Kind::Other);
    }

    #[test]
    fn wrapped_cancel_is_still_cancel() {
        let e = Err::<(), _>(anyhow!(tenfold_store::Cancelled))
            .context("restore")
            .unwrap_err();
        assert_eq!(explain(&e, Activity::Install).kind, Kind::Cancelled);
    }

    #[test]
    fn panic_payloads() {
        let p = std::panic::catch_unwind(|| panic!("static")).unwrap_err();
        assert_eq!(panic_message(&*p), "static");
        let p = std::panic::catch_unwind(|| panic!("{}", 7)).unwrap_err();
        assert_eq!(panic_message(&*p), "7");
        let p = std::panic::catch_unwind(|| std::panic::panic_any(5u8)).unwrap_err();
        assert_eq!(panic_message(&*p), "unknown panic");
    }
}
