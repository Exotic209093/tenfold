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
    /// The task, to finish a sentence ("Couldn't finish the download").
    fn task(self) -> &'static str {
        match self {
            Activity::Pack => "preparing the game",
            Activity::Clean => "making the new copy",
            Activity::Share => "sharing",
            Activity::CheckLink => "checking the link",
            Activity::Download => "the download",
            Activity::Install => "the installation",
            Activity::Verify => "the check",
            Activity::Delete => "deleting the download",
        }
    }

    /// What a stop means for this task: a heading and what to do. Only tasks that pick
    /// up where they stopped promise to.
    fn stopped(self) -> (&'static str, &'static str) {
        match self {
            Activity::Pack => (
                "Preparation stopped",
                "The unfinished copy was removed. Start again when you're ready.",
            ),
            Activity::Clean => (
                "Making the new copy stopped",
                "The unfinished copy was removed. Start again when you're ready.",
            ),
            Activity::Share => ("Sharing stopped", "Start sharing again to make a new link."),
            Activity::CheckLink => (
                "Link check stopped",
                "Check the link again when you're ready.",
            ),
            Activity::Download => (
                "Download paused",
                "Resume when you're ready. The files already downloaded are kept.",
            ),
            Activity::Install => (
                "Installation stopped",
                "Files already installed are still there. Continue to finish the installation.",
            ),
            Activity::Verify => (
                "Check stopped",
                "Run the check again to get a complete result.",
            ),
            Activity::Delete => (
                "Deleting stopped",
                "Some downloaded files may remain. Try again to finish.",
            ),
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

/// Explain an error of [`crate::ops::update_copy`] (updating a prepared copy after a
/// game patch). A refusal ([`crate::ops::UpdateRefused`]) says why this copy cannot be
/// updated; a stop says the copy was left as it was; anything else is explained as
/// for preparing a copy.
pub fn explain_update(err: &anyhow::Error) -> Explained {
    let detail = format!("{err:#}");
    if is_cancelled(err) {
        return Explained {
            kind: Kind::Cancelled,
            summary: "Update stopped".into(),
            next: "The copy was left as it was before the update. Update it again when you're \
                   ready."
                .into(),
            detail,
        };
    }
    // As the error itself, as context added to another (anyhow finds both), or deeper.
    let refused = err.downcast_ref::<crate::ops::UpdateRefused>().or_else(|| {
        err.chain()
            .find_map(|c| c.downcast_ref::<crate::ops::UpdateRefused>())
    });
    if let Some(r) = refused {
        let mut next = r.0.clone();
        if let Some(first) = next.get(..1) {
            next = first.to_uppercase() + &next[1..];
        }
        next.push('.');
        return Explained {
            kind: Kind::Other,
            summary: "This copy can't be updated".into(),
            next,
            detail,
        };
    }
    let mut e = explain(err, Activity::Pack);
    if e.kind == Kind::Other {
        e.summary = "Couldn't update the copy".into();
    }
    e
}

fn classify(err: &anyhow::Error, during: Activity, detail: &str) -> (Kind, String, &'static str) {
    let task = during.task();
    if is_cancelled(err) {
        let (summary, next) = during.stopped();
        return (Kind::Cancelled, summary.to_string(), next);
    }
    if err.downcast_ref::<Panicked>().is_some() {
        return (
            Kind::Internal,
            format!("tenfold couldn't finish {task}"),
            "Try again. If it happens again, copy the technical details and send them to the person who gave you tenfold.",
        );
    }
    if let Some(e) = io_error(err) {
        match (e.kind(), e.raw_os_error()) {
            // ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL; ENOSPC.
            (io::ErrorKind::StorageFull, _) | (_, Some(39 | 112)) => {
                return (
                    Kind::DiskFull,
                    "The drive ran out of space".to_string(),
                    "Free up space or choose another drive, then try again.",
                );
            }
            // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
            (_, Some(32 | 33)) => {
                return (
                    Kind::InUse,
                    "Another program is using a file".to_string(),
                    "Close the game and its launcher, then try again.",
                );
            }
            (io::ErrorKind::PermissionDenied, _) => {
                return (
                    Kind::AccessDenied,
                    "Windows blocked access to this folder".to_string(),
                    "Close the game and its launcher. Check that you can access the folder, or choose another one.",
                );
            }
            _ => {}
        }
    }
    if tenfold_share::gave_up(err) {
        return (
            Kind::Network,
            "Connection interrupted".to_string(),
            match during {
                Activity::Download => {
                    "tenfold will try again automatically. Check your internet connection if this continues."
                }
                _ => "Check your internet connection, then try again.",
            },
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
                "This link is no longer working".to_string(),
                "Ask your friend to start sharing and send a new link. Paste it here and keep the same download folder.",
            );
        }
        if lower.contains("manifest at") {
            return (
                Kind::LinkGone,
                "This isn't a tenfold game link".to_string(),
                "Copy the entire link your friend sent you and try again.",
            );
        }
    }
    if err.downcast_ref::<NotAStore>().is_some() {
        return (
            Kind::NotAStore,
            "This folder doesn't contain a complete game copy".to_string(),
            "Choose the folder you downloaded or prepared. If the download isn't finished, continue it first.",
        );
    }
    if during == Activity::Share && lower.contains("manifest") {
        return (
            Kind::StaleManifest,
            "The file list needs updating".to_string(),
            "Choose Update file list, then start sharing again.",
        );
    }
    if lower.contains("blake3") || lower.contains("corrupt") || lower.contains("checksum") {
        let (summary, next) = match during {
            Activity::Install => (
                "Some downloaded files are damaged",
                "Download again using the same folder. tenfold can reuse the good files. Then install again.",
            ),
            Activity::Verify => (
                "Some files are damaged",
                "If you downloaded this copy, download it again. If you made it, prepare a new copy.",
            ),
            _ => (
                "Some files couldn't be read correctly",
                "Try again. If the problem continues, check the original files and drive.",
            ),
        };
        return (Kind::Damaged, summary.to_string(), next);
    }
    (
        Kind::Other,
        format!("Couldn't finish {task}"),
        "Try again. If the problem continues, copy the technical details for help.",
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
    fn update_errors() {
        let e = explain_update(&anyhow!(tenfold_store::Cancelled).context("update"));
        assert_eq!(e.kind, Kind::Cancelled);
        assert!(e.next.contains("left as it was"));
        let e = explain_update(
            &anyhow!("slim").context(crate::ops::UpdateRefused("this copy is slim".into())),
        );
        assert_eq!(
            (e.summary.as_str(), e.next.as_str()),
            ("This copy can't be updated", "This copy is slim.")
        );
        assert_eq!(
            explain_update(&anyhow!("boom")).summary,
            "Couldn't update the copy"
        );
        let full = anyhow!(io::Error::new(io::ErrorKind::StorageFull, "no space"));
        assert_eq!(explain_update(&full).kind, Kind::DiskFull);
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
