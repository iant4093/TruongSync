//! The one-time move of state.db and rclone.conf into the shared folder layout
//! (`truongsync_db::layout`), done at start before the database opens.
//!
//! The copies are checked first. Sync then switches to them only once Drive (every cloud remote
//! the profiles use) answers with the moved sign-in. If it can't tell, for example offline, the
//! app keeps running from the old files this time and the next start tries again. The old files
//! stay as the backup for 30 days.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use truongsync_db::layout::{self, Layout, Staged};
use truongsync_db::DbHandle;

/// Longest wait for one remote to answer.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);

/// What the check of the moved sign-in found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    Switch,
    Stay,
}

/// `answers_new[i]` is whether remote i answered with the moved sign-in; `answers_old` is only
/// asked for the remotes that did not. Switch once at least one remote answers with the moved
/// sign-in and none answers with the old one alone. Nothing answering at all reads as offline.
pub(crate) fn verdict(answers_new: &[bool], answers_old: impl Fn(usize) -> bool) -> Verdict {
    if answers_new.is_empty() {
        return Verdict::Switch;
    }
    if !answers_new.iter().any(|ok| *ok) {
        return Verdict::Stay;
    }
    let old_only = answers_new
        .iter()
        .enumerate()
        .any(|(i, ok)| !*ok && answers_old(i));
    if old_only {
        Verdict::Stay
    } else {
        Verdict::Switch
    }
}

fn remotes_and_rclone(staged: &Staged) -> (Vec<String>, Option<String>) {
    let Ok(db) = DbHandle::open_readonly(&staged.db_path()) else {
        return (Vec::new(), None);
    };
    let remotes: BTreeSet<String> = db
        .list_cloud_profiles()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.remote_name.trim().trim_end_matches(':').to_string())
        .filter(|name| !name.is_empty())
        .collect();
    let rclone_override = db.load_settings().ok().and_then(|s| s.rclone_path_override);
    (remotes.into_iter().collect(), rclone_override)
}

fn all_answer(bin: &Path, conf: &Path, remotes: &[String]) -> Vec<bool> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = remotes
            .iter()
            .map(|remote| {
                scope.spawn(move || {
                    truongsync_sync::cloud::remote_answers(bin, conf, remote, ANSWER_TIMEOUT)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(false))
            .collect()
    })
}

fn decide(staged: &Staged) -> Verdict {
    let Some(new_conf) = staged.rclone_conf_path() else {
        return Verdict::Switch;
    };
    let (remotes, rclone_override) = remotes_and_rclone(staged);
    if remotes.is_empty() {
        return Verdict::Switch;
    }
    let Some(bin) = truongsync_sync::cloud::resolve_rclone_binary(rclone_override.as_deref())
    else {
        // Without rclone no sync runs from either copy, and the copy is byte for byte the same.
        return Verdict::Switch;
    };
    let answers_new = all_answer(&bin, &new_conf, &remotes);
    let old_conf = staged.from().join("rclone.conf");
    verdict(&answers_new, |i| {
        truongsync_sync::cloud::remote_answers(&bin, &old_conf, &remotes[i], ANSWER_TIMEOUT)
    })
}

/// Moves the files if they are still in the old folder and Drive accepts the moved sign-in,
/// removes the old copies once they have been kept 30 days, and returns the folder that holds
/// state.db and rclone.conf for this run.
pub fn prepare() -> PathBuf {
    let layout = Layout::standard();
    let old = layout::old_dir();
    match layout::stage_move(&layout, &old) {
        Ok(Some(staged)) => match decide(&staged) {
            Verdict::Switch => match staged.commit() {
                Ok(_) => tracing::info!("moved data to {}", layout.data_dir.display()),
                Err(err) => {
                    tracing::error!("data move not finished, using the old folder: {err:#}")
                }
            },
            Verdict::Stay => {
                tracing::warn!(
                    "Drive did not answer with the moved sign-in; trying again next start"
                );
                staged.abandon();
            }
        },
        Ok(None) => {}
        Err(err) => tracing::error!("data move not started, using the old folder: {err:#}"),
    }
    if let Err(err) = layout::remove_old_files_when_due(&layout) {
        tracing::warn!("could not remove the old data folder: {err:#}");
    }
    layout::active_data_dir(&layout, &old)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_only_when_the_moved_sign_in_answers() {
        // No cloud profiles: nothing to check.
        assert_eq!(verdict(&[], |_| true), Verdict::Switch);
        // Every remote answers with the moved sign-in.
        assert_eq!(verdict(&[true, true], |_| true), Verdict::Switch);
        // Nothing answers: offline, try again next start.
        assert_eq!(verdict(&[false], |_| false), Verdict::Stay);
        // One remote works only with the old sign-in: the copy is wrong somehow.
        assert_eq!(verdict(&[true, false], |_| true), Verdict::Stay);
        // A remote broken with both copies doesn't hold the move back.
        assert_eq!(verdict(&[true, false], |_| false), Verdict::Switch);
    }
}
