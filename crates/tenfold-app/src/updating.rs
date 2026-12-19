//! Reviewing an update of a prepared copy after a game patch, without the window: what
//! the patched game folder holds with the copy's own rules, the fresh suggestions, the
//! room the update needs, and whether the Library can offer it at all.
//!
//! The update itself is [`crate::ops::update_copy`]; the window ([`crate::ui`]) runs
//! [`review`] and the update on jobs.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tenfold_store::Exclude;

use crate::library::PreparedRecord;
use crate::ops::{self, Refusal, UpdatePlan};
use crate::space::{self, Need};
use crate::suggest::{self, Suggestion};

/// What the patched game folder holds, with the copy's own rules.
#[derive(Clone, Debug)]
pub struct Review {
    /// The game folder looked at, and the copy.
    pub src: PathBuf,
    pub store: PathBuf,
    /// Files and bytes the copy will hold (the rules applied).
    pub kept_files: u64,
    pub kept_bytes: u64,
    /// Files and bytes the rules leave out.
    pub left_files: u64,
    pub left_bytes: u64,
    /// Files that couldn't be read while listing.
    pub skipped: u64,
    /// Personal-looking files that the copy would hold: suggestions over the kept files,
    /// largest first. Leaving any out needs a new copy ([`Refusal::NewExclusions`]).
    pub suggestions: Vec<Suggestion>,
    /// Room the update needs on the copy's drive, and what is free there.
    pub need: Need,
    pub free: Option<u64>,
}

impl Review {
    /// Why the update can't start for lack of room, in plain words.
    pub fn space_blocker(&self) -> Option<String> {
        ops::update_space_blocker(&self.need, self.free)
    }
}

/// Look at the patched game folder for `plan`: list it (reads no file), apply the
/// copy's rules, suggest what else looks personal, and measure the room needed.
pub fn review(plan: &UpdatePlan) -> Result<Review> {
    let info = ops::scan_source(&plan.src)?;
    let exclude = Exclude::new(&plan.exclude).context("the copy's leave-out rules")?;
    let (mut kept, mut left) = (Vec::new(), (0u64, 0u64));
    for (path, size) in &info.files {
        if exclude.is_excluded(path) {
            left = (left.0 + 1, left.1.saturating_add(*size));
        } else {
            kept.push((path.clone(), *size));
        }
    }
    let kept_bytes = kept.iter().fold(0u64, |a, (_, s)| a.saturating_add(*s));
    let suggestions = suggest::suggest(&kept, &plan.exclude);
    let need = ops::update_need(plan)?;
    let free = space::free_space(&plan.store).ok();
    Ok(Review {
        src: plan.src.clone(),
        store: plan.store.clone(),
        kept_files: kept.len() as u64,
        kept_bytes,
        left_files: left.0,
        left_bytes: left.1,
        skipped: info.skipped,
        suggestions,
        need,
        free,
    })
}

/// Everything the review screen needs for `record`, or why the copy can't be updated:
/// the plan ([`UpdatePlan::from_record`], which hashes the copy's index), the copy's
/// format (slim index, dictionaries), the game folder (there, and every file listed),
/// then [`review`]. Other errors (a copy that won't open) are `Err`.
pub fn prepare(r: &PreparedRecord) -> Result<Result<(UpdatePlan, Review), Refusal>> {
    let plan = match UpdatePlan::from_record(r) {
        Ok(p) => p,
        Err(e) => return Ok(Err(e.0)),
    };
    let store = ops::open_store(&plan.store)?;
    if store.index().slim {
        return Ok(Err(Refusal::SlimIndex));
    }
    if !store.index().dicts.is_empty() {
        return Ok(Err(Refusal::Dictionaries));
    }
    drop(store);
    if !plan.src.is_dir() {
        return Ok(Err(Refusal::GameFolderMissing(plan.src.clone())));
    }
    let review = review(&plan)?;
    if review.skipped > 0 {
        return Ok(Err(Refusal::GameFolderUnreadable));
    }
    Ok(Ok((plan, review)))
}

/// Why the Library can't offer to update this copy, from its record alone (cheap, no
/// file read): no game folder recorded, or not every rule it was made with is known.
/// Everything else is checked by [`UpdatePlan::from_record`] on the review screen.
pub fn record_refusal(r: &PreparedRecord) -> Option<Refusal> {
    if r.source.is_none() {
        return Some(Refusal::NoGameFolder);
    }
    if !r.exclusions_complete || r.copy_id.is_empty() {
        return Some(Refusal::HistoryUnknown);
    }
    None
}

/// The rules for a new copy that leaves out `more` as well: the copy's own, then the
/// new ones (each once), one per line as the Prepare screen's editor holds them.
pub fn combined_rules(own: &[String], more: &[String]) -> String {
    let mut out = String::new();
    for p in own.iter().chain(more) {
        if !suggest::patterns(&out).contains(p) {
            suggest::add_pattern(&mut out, p);
        }
    }
    out
}

/// A folder beside `store` for a new copy: `<name> (new)`, or `<name> (new 2)` and so
/// on when that is taken. Never `store` itself, never an existing folder.
pub fn new_copy_folder(store: &Path) -> PathBuf {
    let name = store
        .file_name()
        .map_or_else(|| "copy".into(), |n| n.to_string_lossy().into_owned());
    let parent = store.parent().unwrap_or(Path::new(""));
    (1..)
        .map(|i| {
            parent.join(if i == 1 {
                format!("{name} (new)")
            } else {
                format!("{name} (new {i})")
            })
        })
        .find(|p| !p.exists())
        .unwrap_or_else(|| parent.join(format!("{name} (new)")))
}

/// Whether the update may be stopped in this progress phase: not once the copy's file
/// list is being written (the index is committed by then).
pub fn can_stop(phase: Option<&str>) -> bool {
    phase != Some("manifest")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::presets::Preset;
    use crate::settings::Unknown;

    fn record(source: Option<&str>, complete: bool, id: &str) -> PreparedRecord {
        PreparedRecord {
            store: PathBuf::from("copy"),
            source: source.map(PathBuf::from),
            exclude: vec!["Game/Saved".into()],
            preset: Preset::Fast,
            unreal: false,
            created: 1,
            updated: None,
            copy_id: id.into(),
            exclusions_complete: complete,
            unknown: Unknown::default(),
        }
    }

    #[test]
    fn the_library_gate_uses_the_record_only() {
        assert_eq!(record_refusal(&record(Some("g"), true, "ab")), None);
        assert_eq!(
            record_refusal(&record(None, true, "ab")),
            Some(Refusal::NoGameFolder)
        );
        assert_eq!(
            record_refusal(&record(Some("g"), false, "ab")),
            Some(Refusal::HistoryUnknown)
        );
        assert_eq!(
            record_refusal(&record(Some("g"), true, "")),
            Some(Refusal::HistoryUnknown)
        );
    }

    #[test]
    fn combined_rules_keep_the_old_ones_first_and_each_once() {
        let own = vec!["Game/Saved".to_string(), "**/*.log".to_string()];
        let more = vec!["Profiles/SaveGames".to_string(), "**/*.log".to_string()];
        assert_eq!(
            combined_rules(&own, &more),
            "Game/Saved\n**/*.log\nProfiles/SaveGames\n"
        );
    }

    #[test]
    fn a_new_copy_goes_beside_the_old_one_in_a_new_folder() {
        let t = tempfile::tempdir().unwrap();
        let store = t.path().join("Example");
        fs::create_dir_all(&store).unwrap();
        assert_eq!(new_copy_folder(&store), t.path().join("Example (new)"));
        fs::create_dir_all(t.path().join("Example (new)")).unwrap();
        assert_eq!(new_copy_folder(&store), t.path().join("Example (new 2)"));
    }

    #[test]
    fn the_file_list_phase_cannot_be_stopped() {
        assert!(can_stop(None));
        assert!(can_stop(Some("update")));
        assert!(can_stop(Some("verify")));
        assert!(!can_stop(Some("manifest")));
    }

    #[test]
    fn a_review_counts_with_the_copys_rules_and_suggests_only_kept_files() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("game");
        for (p, n) in [
            ("Game/Content/a.pak", 4000usize),
            ("Game/Saved/Logs/old.log", 100),
            ("Profiles/SaveGames/slot1.sav", 300),
        ] {
            let path = src.join(p);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![7u8; n]).unwrap();
        }
        let store = t.path().join("copy");
        let plan = crate::ops::PackPlan {
            src: src.clone(),
            store: store.clone(),
            preset: Preset::Fast,
            exclude: vec!["Game/Saved".into()],
            unreal: false,
        };
        crate::ops::pack(&plan, std::sync::Arc::new(tenfold_store::NoProgress)).unwrap();
        let up = UpdatePlan {
            store: store.clone(),
            src,
            exclude: plan.exclude.clone(),
            preset: Preset::Fast,
            provenance: None,
        };
        let r = review(&up).unwrap();
        assert_eq!((r.kept_files, r.kept_bytes), (2, 4300));
        assert_eq!((r.left_files, r.left_bytes), (1, 100));
        // The log under Saved is already left out: not suggested again.
        let patterns: Vec<_> = r.suggestions.iter().map(|s| s.pattern.as_str()).collect();
        assert_eq!(patterns, ["Profiles/SaveGames"]);
        assert!(r.free.is_some());
        assert_eq!(r.space_blocker(), None);
    }
}
