//! Tauri IPC commands for TruongSync (Import, Geotag, Cloud Sync, External Backup, Activity, Settings).

use chrono::DateTime;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tokio_util::sync::CancellationToken;
use truongsync_db::models::{
    AppSettings, CloudProfile, ExternalProfile, ImportPreset, JobItemRecord, JobRecord,
    StoragePaths,
};
use truongsync_db::DbHandle;
use truongsync_geo::exiftool::{
    check_exiftool, write_geotags_batch_with_hook, GeotagExecutionResult, ToolAvailability,
};
use truongsync_geo::gpx::{
    find_matching_gpx_files_cancellable, load_gpx_files_cancellable, WatchedGpxFindResult,
};
use truongsync_geo::matcher::{build_geotag_plan_cancellable, GeotagPlan, PhotoGpsMatch};
use truongsync_ingest::template::{list_or_init_year_categories, sanitize_segment};
use truongsync_ingest::transfer::{
    build_import_plan_with_options_and_map, build_import_plan_with_options_and_map_cancellable,
    execute_import_plan_with_md5_map, run_preflight_checks_for_plan_cancellable,
    run_preflight_checks_no_probe, scan_media_source_cancellable, CardScanResult,
    ImportExecutionResult, ImportPlanItem, PreflightReport, ShootAssignment,
};
use truongsync_ingest::volumes::{eject_volume, list_mounted_volumes, DetectedVolume};
use truongsync_sync::cloud::{
    check_rclone, connect_cloud_oauth, import_rclone_config, list_rclone_remotes,
    sync_cloud_profile_with_progress, validate_rclone_remote_name,
    verify_cloud_profile_cancellable, CloudSyncResult, CloudVerifyReport, RcloneAvailability,
};
use truongsync_sync::external::{
    resolve_external_target, sync_external_profile, verify_external_profile_cancellable,
    ExternalSyncResult, ExternalVerifyReport,
};

use crate::power::SleepGuard;

static CANCEL_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Default)]
pub struct FollowupSpec {
    pub normal_sync: bool,
    pub restore_mode: bool,
}

impl FollowupSpec {
    pub fn from_sync(do_sync: bool, restore_mode: bool) -> Option<Self> {
        if !do_sync {
            return None;
        }
        Some(Self {
            normal_sync: !restore_mode,
            restore_mode,
        })
    }

    fn merge(&mut self, other: FollowupSpec) {
        self.normal_sync |= other.normal_sync;
        self.restore_mode |= other.restore_mode;
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum LockKind {
    Cloud,
    External,
}

/// Why a detailed cloud lock attempt was refused (decided under the lock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloudLockBlocker {
    /// This profile already has an active run (follow-up queued if asked).
    ProfileActive,
    /// Only the rclone.conf single-flight lock is held (conf op in flight).
    ConfBusy,
}

impl CloudLockBlocker {
    pub fn message(self) -> &'static str {
        match self {
            CloudLockBlocker::ProfileActive => {
                "another cloud operation for this profile is already running"
            }
            CloudLockBlocker::ConfBusy => {
                "another rclone.conf operation is in progress — please retry shortly"
            }
        }
    }
}

#[derive(Default)]
struct ProfileLockTable {
    active: HashSet<String>,
    followup: HashMap<String, FollowupSpec>,
    /// Per-key monotonically increasing sequence assigned to each queued
    /// follow-up merge, and the sequence up to which cancellation suppressed
    /// follow-ups. Entries queued after a suppression carry a higher sequence
    /// and must survive the cancelled guard's drop.
    followup_seq: HashMap<String, u64>,
    entry_seq: HashMap<String, u64>,
    suppressed_seq: HashMap<String, u64>,
}

impl ProfileLockTable {
    fn queue_followup(&mut self, key: &str, spec: FollowupSpec) {
        let seq = self.followup_seq.entry(key.to_string()).or_insert(0);
        *seq += 1;
        let assigned = *seq;
        self.followup
            .entry(key.to_string())
            .and_modify(|cur| cur.merge(spec))
            .or_insert(spec);
        self.entry_seq.insert(key.to_string(), assigned);
    }

    fn remove_followup(&mut self, key: &str) {
        self.followup.remove(key);
        self.entry_seq.remove(key);
    }
}

/// RAII guard that guarantees per-profile locks are NEVER leaked on early error or panic,
/// and automatically triggers coalesced follow-up passes (running Restore and Normal Sync
/// sequentially when both were requested) unless the user explicitly cancelled the run.
pub struct ProfileLockGuard {
    table: Arc<Mutex<ProfileLockTable>>,
    kind: LockKind,
    key: String,
    followup_app: Option<AppHandle>,
    suppress_followup: Arc<AtomicBool>,
}

impl ProfileLockGuard {
    pub fn suppress_followup_on_cancel(&self) {
        // Idempotent per guard: a second call (cancel path + exit path) must
        // not discard follow-ups queued after the first suppression.
        if self.suppress_followup.swap(true, Ordering::SeqCst) {
            return;
        }
        // Synchronize with merges/drop under the table lock: discard entries
        // queued up to now and remember that sequence boundary so the drop
        // path only discards pre-cancellation entries, never requests queued
        // after the user cancelled this run.
        let mut guard = self.table.lock();
        let boundary = guard.followup_seq.get(&self.key).copied().unwrap_or(0);
        guard.suppressed_seq.insert(self.key.clone(), boundary);
        guard.remove_followup(&self.key);
    }

    /// Clears a queued `normal_sync` follow-up flag when the caller is about to run a normal
    /// sync immediately under this handed-off lock (preserving `restore_mode` if queued).
    /// Returns whether a pending normal sync was consumed (for re-queue on failure).
    pub fn clear_pending_normal_sync(&self) -> bool {
        let mut guard = self.table.lock();
        let mut had = false;
        if let Some(spec) = guard.followup.get_mut(&self.key) {
            had = spec.normal_sync;
            spec.normal_sync = false;
            if !spec.restore_mode {
                guard.remove_followup(&self.key);
            }
        }
        had
    }

    /// Clears a queued `restore_mode` follow-up flag when the caller is about
    /// to run a restore immediately under this lock (preserving
    /// `normal_sync` if queued). Returns whether one was consumed.
    pub fn clear_pending_restore_mode(&self) -> bool {
        let mut guard = self.table.lock();
        let mut had = false;
        if let Some(spec) = guard.followup.get_mut(&self.key) {
            had = spec.restore_mode;
            spec.restore_mode = false;
            if !spec.normal_sync {
                guard.remove_followup(&self.key);
            }
        }
        had
    }

    /// Re-queues a restore-mode follow-up (mirror of `requeue_normal_sync`).
    pub fn requeue_restore_mode(&self) {
        self.table.lock().queue_followup(
            &self.key,
            FollowupSpec {
                normal_sync: false,
                restore_mode: true,
            },
        );
    }

    /// Re-queues a normal-sync follow-up (a satisfying run failed/panicked
    /// after consuming the entry; the queued promise must not be lost).
    pub fn requeue_normal_sync(&self) {
        self.table.lock().queue_followup(
            &self.key,
            FollowupSpec {
                normal_sync: true,
                restore_mode: false,
            },
        );
    }
}

/// Outcome of a follow-up execution, preserving the per-leg classifications
/// the scheduler needs for bookkeeping (startup/daily fulfilment, failure
/// cooldowns) instead of collapsing everything to one bool. Legs that were
/// refused pre-start or hit a disconnect are requeued internally before
/// this returns; `not_started`/`disconnected` tell the caller to apply no
/// fulfilment and no cooldown for them.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FollowupOutcome {
    /// Every executed leg completed cleanly.
    pub ok: bool,
    /// A leg was user-cancelled: the obligation counts as fulfilled.
    pub cancelled: bool,
    /// A leg never started (quiesce/pre-job abort); already requeued.
    pub not_started: bool,
    /// External leg: drive absent/remounted; already requeued.
    pub disconnected: bool,
    /// The `normal_sync` leg completed cleanly (startup fulfilment signal;
    /// a restore-only pass must never satisfy a normal-sync obligation).
    pub normal_succeeded: bool,
}

/// A follow-up spec may only be requeued for a profile that still exists
/// and is enabled — requeueing a deleted/disabled profile's spec would
/// resurrect it on every drain tick forever.
fn followup_target_live(app: &AppHandle, pid: &str, kind: LockKind) -> bool {
    let Some(st) = app.try_state::<AppState>() else {
        return false;
    };
    if st.is_shutting_down() {
        return false;
    }
    match kind {
        LockKind::Cloud => st
            .db
            .get_cloud_profile(pid)
            .ok()
            .flatten()
            .is_some_and(|p| p.enabled),
        LockKind::External => st
            .db
            .get_external_profile(pid)
            .ok()
            .flatten()
            .is_some_and(|p| p.enabled),
    }
}

fn requeue_leg(app: &AppHandle, pid: &str, kind: LockKind, spec: FollowupSpec) {
    if followup_target_live(app, pid, kind) {
        if let Some(st) = app.try_state::<AppState>() {
            st.queue_followup_pub(kind, pid, spec);
        }
    }
}

pub(crate) async fn run_followup_spec(
    app: AppHandle,
    pid: String,
    kind: LockKind,
    spec: FollowupSpec,
) -> FollowupOutcome {
    let mut out = FollowupOutcome {
        ok: true,
        ..Default::default()
    };
    match kind {
        LockKind::Cloud => {
            if spec.restore_mode {
                let (restore_ok, cancelled, not_started) =
                    run_locked_cloud_sync_background_inner(&app, &pid, true, true, 24).await;
                out.ok = restore_ok;
                if not_started {
                    // Refused before anything ran: requeue the whole spec
                    // instead of silently dropping it (entry already taken).
                    requeue_leg(&app, &pid, kind, spec);
                    out.not_started = true;
                    out.ok = false;
                    return out;
                }
                if cancelled {
                    out.cancelled = true;
                    out.ok = false;
                    return out;
                }
                if !restore_ok {
                    // Genuine failure/partial/panic: the dispatched entry
                    // is gone from the table — requeue the restore leg so
                    // the promise survives (the drain cooldown bounds the
                    // retry cadence at the watcher level).
                    requeue_leg(
                        &app,
                        &pid,
                        kind,
                        FollowupSpec {
                            normal_sync: false,
                            restore_mode: true,
                        },
                    );
                }
            }
            if spec.normal_sync {
                let (normal_ok, cancelled, not_started) =
                    run_locked_cloud_sync_background_inner(&app, &pid, true, false, 24).await;
                if not_started {
                    requeue_leg(
                        &app,
                        &pid,
                        kind,
                        FollowupSpec {
                            normal_sync: true,
                            restore_mode: false,
                        },
                    );
                    out.not_started = true;
                    out.ok = false;
                    return out;
                }
                if cancelled {
                    out.cancelled = true;
                    out.ok = false;
                    return out;
                }
                if normal_ok {
                    out.normal_succeeded = true;
                } else {
                    requeue_leg(
                        &app,
                        &pid,
                        kind,
                        FollowupSpec {
                            normal_sync: true,
                            restore_mode: false,
                        },
                    );
                }
                out.ok = out.ok && normal_ok;
            }
            out
        }
        LockKind::External => {
            if spec.restore_mode {
                let (restore_ok, cancelled, disconnected, not_started) =
                    run_locked_external_sync_background_inner(&app, &pid, true, true, 24).await;
                out.ok = restore_ok;
                // Cancelled FIRST: a user cancel must never resurrect the
                // spec via the disconnected/not-started requeues below.
                if cancelled {
                    out.cancelled = true;
                    out.ok = false;
                    return out;
                }
                if disconnected {
                    // Drive absent: re-queue the whole spec for the drain
                    // once it reconnects instead of losing the pass.
                    requeue_leg(&app, &pid, kind, spec);
                    out.disconnected = true;
                    out.ok = false;
                    return out;
                }
                if not_started {
                    requeue_leg(&app, &pid, kind, spec);
                    out.not_started = true;
                    out.ok = false;
                    return out;
                }
                if !restore_ok {
                    requeue_leg(
                        &app,
                        &pid,
                        kind,
                        FollowupSpec {
                            normal_sync: false,
                            restore_mode: true,
                        },
                    );
                }
            }
            if spec.normal_sync {
                let (normal_ok, cancelled, disconnected, not_started) =
                    run_locked_external_sync_background_inner(&app, &pid, true, false, 24).await;
                if cancelled {
                    out.cancelled = true;
                    out.ok = false;
                    return out;
                }
                if disconnected {
                    requeue_leg(
                        &app,
                        &pid,
                        kind,
                        FollowupSpec {
                            normal_sync: true,
                            restore_mode: false,
                        },
                    );
                    out.disconnected = true;
                    out.ok = false;
                    return out;
                }
                if not_started {
                    requeue_leg(
                        &app,
                        &pid,
                        kind,
                        FollowupSpec {
                            normal_sync: true,
                            restore_mode: false,
                        },
                    );
                    out.not_started = true;
                    out.ok = false;
                    return out;
                }
                if normal_ok {
                    out.normal_succeeded = true;
                } else {
                    requeue_leg(
                        &app,
                        &pid,
                        kind,
                        FollowupSpec {
                            normal_sync: true,
                            restore_mode: false,
                        },
                    );
                }
                out.ok = out.ok && normal_ok;
            }
            out
        }
    }
}

impl Drop for ProfileLockGuard {
    fn drop(&mut self) {
        let maybe_spec = {
            let mut guard = self.table.lock();
            guard.active.remove(&self.key);
            // Suppression is epoch-based: only entries queued at or before the
            // cancellation boundary are discarded. A request queued after the
            // cancel (higher sequence) belongs to a new run and survives.
            let suppressed_up_to = guard.suppressed_seq.get(&self.key).copied();
            let entry_seq = guard.entry_seq.get(&self.key).copied().unwrap_or(0);
            let pre_cancel_entry = guard.followup.contains_key(&self.key)
                && suppressed_up_to.is_some_and(|b| entry_seq <= b);
            if pre_cancel_entry {
                guard.remove_followup(&self.key);
                None
            } else {
                // Peek (do not remove yet): a quiesce at drop time must not
                // permanently discard a queued follow-up.
                guard.followup.get(&self.key).copied()
            }
        };
        if let (Some(spec), Some(app)) = (maybe_spec, self.followup_app.take()) {
            let table = Arc::clone(&self.table);
            let pid = self.key.clone();
            let kind = self.kind;
            tauri::async_runtime::spawn(async move {
                // Wait out a transient update quiesce; abandon only on
                // permanent shutdown. Never fall through to execution while
                // still quiescing, however long the update takes.
                loop {
                    let state = app.try_state::<AppState>();
                    match state {
                        Some(st) if st.is_shutting_down() => {
                            table.lock().remove_followup(&pid);
                            return;
                        }
                        Some(st) if st.is_quiescing() => {
                            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                            continue;
                        }
                        _ => break,
                    }
                }
                let taken = {
                    let mut guard = table.lock();
                    let entry = guard.followup.get(&pid).copied();
                    // Only run the spec actually removed from the table. A
                    // missing entry means it was cleared (a manual/immediate
                    // sync consumed it), suppressed, or already taken.
                    let entry_seq = guard.entry_seq.get(&pid).copied().unwrap_or(0);
                    let suppressed_up_to = guard.suppressed_seq.get(&pid).copied();
                    if entry.is_some() && suppressed_up_to.is_some_and(|b| entry_seq <= b) {
                        guard.remove_followup(&pid);
                        None
                    } else {
                        guard.remove_followup(&pid);
                        entry
                    }
                };
                if let Some(spec) = taken {
                    run_followup_spec(app, pid, kind, spec).await;
                }
                let _ = spec;
            });
        }
    }
}

pub struct FlagLockGuard {
    flag: Arc<AtomicBool>,
}

impl Drop for FlagLockGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Clears both update phase flags on drop (quiesce + installing), so a
/// failed/aborted install re-allows quit claims and new work.
pub struct QuiesceGuard {
    quiescing: Arc<AtomicBool>,
    installing: Arc<AtomicBool>,
}

impl Drop for QuiesceGuard {
    fn drop(&mut self) {
        self.quiescing.store(false, Ordering::SeqCst);
        self.installing.store(false, Ordering::SeqCst);
    }
}

pub struct WriteRootsGuard {
    list: Arc<Mutex<Vec<(u64, PathBuf)>>>,
    id: u64,
}

impl Drop for WriteRootsGuard {
    fn drop(&mut self) {
        self.list.lock().retain(|(id, _)| *id != self.id);
    }
}

/// RAII guard registering a uniquely-keyed `CancellationToken` in `AppState::active_cancels`.
pub struct CancelRegistration {
    map: Arc<Mutex<HashMap<String, CancellationToken>>>,
    id: String,
    pub token: CancellationToken,
}

impl Drop for CancelRegistration {
    fn drop(&mut self) {
        self.map.lock().remove(&self.id);
    }
}

pub struct AppState {
    pub db: DbHandle,
    pub paths: StoragePaths,
    pub initial_import_volume: Mutex<Option<String>>,
    /// Overflow queue for simultaneous second-instance volumes (two-card
    /// bursts): delivered via bootstrap after the frontend is listening,
    /// instead of overwriting the single initial slot or emitting into the
    /// void before the webview registers its listener.
    pub pending_import_volumes: Mutex<std::collections::VecDeque<String>>,
    bootstrapped: AtomicBool,
    shutting_down: AtomicBool,
    update_quiescing: Arc<AtomicBool>,
    import_running: Arc<AtomicBool>,
    geotag_running: Arc<AtomicBool>,
    update_running: Arc<AtomicBool>,
    /// Set only once an update enters the quiesce/install phase. Quit
    /// claims are refused from that point on (bundle swap in flight) but
    /// NOT during the preceding check/download, where aborting is safe.
    update_installing: Arc<AtomicBool>,
    conf_busy: Arc<AtomicBool>,
    active_write_roots: Arc<Mutex<Vec<(u64, PathBuf)>>>,
    pub deferred_on_connect: Mutex<HashSet<String>>,
    active_cancels: Arc<Mutex<HashMap<String, CancellationToken>>>,
    cloud_locks: Arc<Mutex<ProfileLockTable>>,
    external_locks: Arc<Mutex<ProfileLockTable>>,
    /// Serializes whole-document settings writes (Save Settings vs the
    /// OS-auto-launch toggle's load-modify-save) so neither can clobber
    /// the other's fields with a stale snapshot.
    settings_write_lock: Arc<Mutex<()>>,
    /// Mutual-exclusion lock between quit-claim and update-claim: held
    /// briefly while checking/setting the cross flags so the two CAS
    /// operations can never both win.
    shutdown_lock: Arc<Mutex<()>>,
}

impl AppState {
    pub fn new(db: DbHandle, paths: StoragePaths, initial_import_volume: Option<String>) -> Self {
        Self {
            db,
            paths,
            initial_import_volume: Mutex::new(initial_import_volume),
            pending_import_volumes: Mutex::new(std::collections::VecDeque::new()),
            bootstrapped: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            update_quiescing: Arc::new(AtomicBool::new(false)),
            import_running: Arc::new(AtomicBool::new(false)),
            geotag_running: Arc::new(AtomicBool::new(false)),
            update_running: Arc::new(AtomicBool::new(false)),
            update_installing: Arc::new(AtomicBool::new(false)),
            conf_busy: Arc::new(AtomicBool::new(false)),
            active_write_roots: Arc::new(Mutex::new(Vec::new())),
            deferred_on_connect: Mutex::new(HashSet::new()),
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            cloud_locks: Arc::new(Mutex::new(ProfileLockTable::default())),
            external_locks: Arc::new(Mutex::new(ProfileLockTable::default())),
            settings_write_lock: Arc::new(Mutex::new(())),
            shutdown_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn is_quiescing(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst) || self.update_quiescing.load(Ordering::SeqCst)
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst)
    }

    pub fn is_update_running(&self) -> bool {
        self.update_running.load(Ordering::SeqCst)
    }

    /// True only during an update's quiesce/install phase (bundle swap).
    pub fn is_update_installing(&self) -> bool {
        self.update_installing.load(Ordering::SeqCst)
    }

    /// Single-flight guard for managed `rclone.conf` mutation (import + OAuth).
    /// Exclusion vs cloud syncs is symmetric and atomic under `cloud_locks`:
    /// either a cloud lock is already active (conf mutation refused) or
    /// `conf_busy` is set while holding the table lock so a concurrent
    /// `try_lock_cloud` observes it and refuses. A snapshot check outside the
    /// table lock would leave a window where a sync starts and later reads
    /// the conf mid-replacement.
    pub fn try_lock_conf(&self) -> Option<FlagLockGuard> {
        let guard = self.cloud_locks.lock();
        if !guard.active.is_empty() {
            return None;
        }
        if self
            .conf_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            drop(guard);
            Some(FlagLockGuard {
                flag: Arc::clone(&self.conf_busy),
            })
        } else {
            None
        }
    }

    pub fn any_cloud_locked(&self) -> bool {
        !self.cloud_locks.lock().active.is_empty()
    }

    /// Advisory blocker reason for error messages after a failed
    /// `try_lock_conf` (the lock attempt itself stays atomic).
    pub fn conf_block_reason(&self) -> &'static str {
        if !self.cloud_locks.lock().active.is_empty() {
            "a cloud operation (sync, verify, or edit) is running"
        } else if self.conf_busy.load(Ordering::SeqCst) {
            "another rclone.conf operation is in progress"
        } else {
            "another operation was just using the rclone config — please retry"
        }
    }

    /// Permanently marks the app as shutting down so no new background jobs/follow-ups start.
    /// Monotonic: cannot be cleared by `enter_quiesce_guard()` dropping on an update error.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    /// Atomically claims shutdown against a concurrent update claim.
    /// Returns false only once an update has entered its quiesce/install
    /// phase (`update_installing`): during check/download a quit is safe
    /// to honor (process exit kills the in-flight future; no marker or
    /// bundle work has started), and refusing it would strand the user
    /// unquittable for the whole download.
    pub fn claim_shutdown(&self) -> bool {
        let _lk = self.shutdown_lock.lock();
        if self.update_installing.load(Ordering::SeqCst) {
            return false;
        }
        self.begin_shutdown();
        true
    }

    /// Temporarily quiesces new job/follow-up launches (e.g., while swapping the app bundle
    /// during an in-app update), automatically clearing only the update quiesce flag on Drop
    /// if installation fails (never undoing a permanent `begin_shutdown()`).
    /// Entering quiesce also marks the update as installing — atomically
    /// under `shutdown_lock`, so a quit claim either wins first (and this
    /// returns `None`, caller must abort) or loses from here on. This
    /// closes the window where a claim winning after the installer's
    /// pre-quiesce shutdown poll would otherwise slip through.
    pub fn enter_quiesce_guard(&self) -> Option<QuiesceGuard> {
        let _lk = self.shutdown_lock.lock();
        if self.shutting_down.load(Ordering::SeqCst) {
            return None;
        }
        self.update_installing.store(true, Ordering::SeqCst);
        self.update_quiescing.store(true, Ordering::SeqCst);
        Some(QuiesceGuard {
            quiescing: Arc::clone(&self.update_quiescing),
            installing: Arc::clone(&self.update_installing),
        })
    }

    pub fn register_write_roots(&self, roots: &[PathBuf]) -> WriteRootsGuard {
        let id = CANCEL_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.active_write_roots.lock();
        for r in roots {
            if !r.as_os_str().is_empty() {
                guard.push((id, r.clone()));
            }
        }
        WriteRootsGuard {
            list: Arc::clone(&self.active_write_roots),
            id,
        }
    }

    /// Atomically checks for overlap against currently registered write roots
    /// and registers these roots only when there is none. Returns `None` on
    /// overlap (another writer — import, geotag, or a distinct profile with
    /// an overlapping/nested local root — owns the tree).
    pub fn try_register_write_roots(&self, roots: &[PathBuf]) -> Option<WriteRootsGuard> {
        let id = CANCEL_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidates: Vec<PathBuf> = roots
            .iter()
            .filter(|r| !r.as_os_str().is_empty())
            .cloned()
            .collect();
        // paths_overlap canonicalizes (filesystem IO): doing that while
        // holding active_write_roots would stall every registration/drop
        // behind hung removable/network paths. Snapshot, check unlocked,
        // then insert only if the table is unchanged; retry on change.
        let cand_canons: Vec<PathBuf> = candidates.iter().map(|c| canonical_or_norm(c)).collect();
        for attempt in 0..64 {
            let snapshot: Vec<(u64, PathBuf)> = self.active_write_roots.lock().clone();
            let overlap = snapshot.iter().any(|(_, active)| {
                let ca = canonical_or_norm(active);
                cand_canons.iter().any(|cb| paths_overlap_canon(&ca, cb))
            });
            if overlap {
                return None;
            }
            let mut guard = self.active_write_roots.lock();
            if *guard == snapshot {
                for r in &candidates {
                    guard.push((id, r.clone()));
                }
                return Some(WriteRootsGuard {
                    list: Arc::clone(&self.active_write_roots),
                    id,
                });
            }
            // Table churned under us: brief backoff, then retry on a fresh
            // snapshot (attempt budget is generous; exhaustion is logged so
            // it is distinguishable from a real overlap refusal).
            drop(guard);
            let _ = attempt;
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        tracing::warn!("try_register_write_roots: snapshot retry budget exhausted under churn");
        None
    }

    pub fn overlaps_active_write_root(&self, root: &Path) -> bool {
        if root.as_os_str().is_empty() {
            return false;
        }
        let roots: Vec<PathBuf> = self
            .active_write_roots
            .lock()
            .iter()
            .map(|(_, p)| p.clone())
            .collect();
        roots.iter().any(|active| paths_overlap(active, root))
    }

    pub fn set_initial_import_volume_if_unbootstrapped(&self, vol: String) {
        let mut slot = self.initial_import_volume.lock();
        if !self.bootstrapped.load(Ordering::SeqCst) {
            if slot.is_none() {
                *slot = Some(vol);
                return;
            }
            // Slot occupied (primary CLI volume): queue instead of
            // overwriting it — simultaneous cards must not lose all but one.
            let mut q = self.pending_import_volumes.lock();
            if q.len() >= 8 {
                q.pop_front();
            }
            q.push_back(vol);
        }
    }

    /// Queues a volume for bootstrap delivery (pre-frontend arrivals).
    pub fn queue_pending_import_volume(&self, vol: String) {
        let mut q = self.pending_import_volumes.lock();
        if q.len() >= 8 {
            q.pop_front();
        }
        q.push_back(vol);
    }

    pub fn try_lock_import(&self) -> Option<FlagLockGuard> {
        if self
            .import_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Some(FlagLockGuard {
                flag: Arc::clone(&self.import_running),
            })
        } else {
            None
        }
    }

    pub fn is_import_running(&self) -> bool {
        self.import_running.load(Ordering::SeqCst)
    }

    pub fn try_lock_geotag(&self) -> Option<FlagLockGuard> {
        if self
            .geotag_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Some(FlagLockGuard {
                flag: Arc::clone(&self.geotag_running),
            })
        } else {
            None
        }
    }

    pub fn is_geotag_running(&self) -> bool {
        self.geotag_running.load(Ordering::SeqCst)
    }

    pub fn try_lock_update(&self) -> Option<FlagLockGuard> {
        // CAS UNDER shutdown_lock: a quit claim (claim_shutdown, same lock)
        // and an update claim can never both win, and no phantom transient
        // `update_running=true` is ever observable by a concurrent quit.
        let _lk = self.shutdown_lock.lock();
        if self.shutting_down.load(Ordering::SeqCst) {
            return None;
        }
        if self
            .update_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Some(FlagLockGuard {
                flag: Arc::clone(&self.update_running),
            })
        } else {
            None
        }
    }

    pub fn is_cloud_locked(&self, profile_id: &str) -> bool {
        self.cloud_locks.lock().active.contains(profile_id)
    }

    pub fn is_external_locked(&self, profile_id: &str) -> bool {
        self.external_locks.lock().active.contains(profile_id)
    }

    /// Cancels all active jobs and waits up to `timeout` for child processes (`rclone`/`exiftool`)
    /// and blocking workers to observe cancellation and release file locks before exit/update.
    pub fn cancel_all_and_wait(&self, timeout: std::time::Duration) -> bool {
        if !self.cancel_all_active() {
            return true;
        }
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if self.active_cancels.lock().is_empty() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        self.active_cancels.lock().is_empty()
    }

    /// Atomically checks `is_quiescing()` while holding `active_cancels` so a concurrent
    /// `begin_shutdown()` / `enter_quiesce_guard()` + `cancel_all_and_wait()` can never miss
    /// a newly registering job. Returns `None` if the app is updating or shutting down.
    pub fn try_register_cancel(&self, prefix: &str) -> Option<CancelRegistration> {
        let mut guard = self.active_cancels.lock();
        if self.is_quiescing() {
            return None;
        }
        let seq = CANCEL_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("{prefix}#{seq}");
        let token = CancellationToken::new();
        guard.insert(id.clone(), token.clone());
        drop(guard);
        Some(CancelRegistration {
            map: Arc::clone(&self.active_cancels),
            id,
            token,
        })
    }

    pub fn register_cancel_exact(
        &self,
        job_id: String,
        token: CancellationToken,
    ) -> CancelRegistration {
        let mut guard = self.active_cancels.lock();
        if self.is_quiescing() {
            token.cancel();
        }
        guard.insert(job_id.clone(), token.clone());
        drop(guard);
        CancelRegistration {
            map: Arc::clone(&self.active_cancels),
            id: job_id,
            token,
        }
    }

    pub fn cancel_by_id(&self, job_id: &str) -> bool {
        let guard = self.active_cancels.lock();
        if let Some(tok) = guard.get(job_id) {
            tok.cancel();
            return true;
        }
        false
    }

    pub fn cancel_by_prefix(&self, prefix: &str) -> bool {
        let guard = self.active_cancels.lock();
        let mut matched = false;
        for (id, tok) in guard.iter() {
            if id.starts_with(prefix) {
                tok.cancel();
                matched = true;
            }
        }
        matched
    }

    pub fn cancel_all_active(&self) -> bool {
        let guard = self.active_cancels.lock();
        if guard.is_empty() {
            return false;
        }
        for tok in guard.values() {
            tok.cancel();
        }
        true
    }

    pub fn is_conf_busy(&self) -> bool {
        self.conf_busy.load(Ordering::SeqCst)
    }

    pub(crate) fn queue_followup_pub(&self, kind: LockKind, pid: &str, spec: FollowupSpec) {
        match kind {
            LockKind::Cloud => self.cloud_locks.lock().queue_followup(pid, spec),
            LockKind::External => self.external_locks.lock().queue_followup(pid, spec),
        }
    }

    /// Drains queued follow-ups that are runnable NOW (profile not active,
    /// no conf operation in flight, not cancellation-suppressed). Used by
    /// the scheduler tick so conf-blocked queued passes are not stranded
    /// when the conf lock releases without any profile guard dropping.
    pub(crate) fn drain_queued_followups(&self, kind: LockKind) -> Vec<(String, FollowupSpec)> {
        let table = match kind {
            LockKind::Cloud => &self.cloud_locks,
            LockKind::External => &self.external_locks,
        };
        let mut guard = table.lock();
        if matches!(kind, LockKind::Cloud) && self.is_conf_busy() {
            return Vec::new();
        }
        let mut out: Vec<(String, FollowupSpec)> = Vec::new();
        let keys: Vec<String> = guard.followup.keys().cloned().collect();
        for key in keys {
            if guard.active.contains(&key) {
                continue;
            }
            let entry_seq = guard.entry_seq.get(&key).copied().unwrap_or(0);
            let suppressed_up_to = guard.suppressed_seq.get(&key).copied();
            let spec = guard.followup.get(&key).copied();
            guard.remove_followup(&key);
            if suppressed_up_to.is_some_and(|b| entry_seq <= b) {
                continue;
            }
            if let Some(spec) = spec {
                out.push((key, spec));
            }
        }
        out
    }

    pub fn try_lock_cloud(
        &self,
        profile_id: &str,
        app_for_followup: Option<AppHandle>,
        followup_if_busy: Option<FollowupSpec>,
    ) -> Option<ProfileLockGuard> {
        self.try_lock_cloud_detailed(profile_id, app_for_followup, followup_if_busy)
            .ok()
    }

    /// Like `try_lock_cloud` but reports WHICH blocker refused, decided
    /// atomically under the table lock — callers must not re-sample lock
    /// state after the attempt (the original blocker may have released
    /// and an unrelated one taken its place).
    pub fn try_lock_cloud_detailed(
        &self,
        profile_id: &str,
        app_for_followup: Option<AppHandle>,
        followup_if_busy: Option<FollowupSpec>,
    ) -> Result<ProfileLockGuard, CloudLockBlocker> {
        let mut guard = self.cloud_locks.lock();
        if guard.active.contains(profile_id) {
            if let Some(spec) = followup_if_busy {
                guard.queue_followup(profile_id, spec);
            }
            return Err(CloudLockBlocker::ProfileActive);
        }
        if self.conf_busy.load(Ordering::SeqCst) {
            // Blocker is ONLY the conf lock. Queue the follow-up anyway:
            // the scheduler's periodic drain (watcher tick) runs it once
            // the conf operation releases, so the "queued" promise holds.
            if let Some(spec) = followup_if_busy {
                guard.queue_followup(profile_id, spec);
            }
            return Err(CloudLockBlocker::ConfBusy);
        }
        guard.active.insert(profile_id.to_string());
        guard.suppressed_seq.remove(profile_id);
        Ok(ProfileLockGuard {
            table: Arc::clone(&self.cloud_locks),
            kind: LockKind::Cloud,
            key: profile_id.to_string(),
            followup_app: app_for_followup,
            suppress_followup: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn try_lock_external(
        &self,
        profile_id: &str,
        app_for_followup: Option<AppHandle>,
        followup_if_busy: Option<FollowupSpec>,
    ) -> Option<ProfileLockGuard> {
        let mut guard = self.external_locks.lock();
        if guard.active.contains(profile_id) {
            if let Some(spec) = followup_if_busy {
                guard.queue_followup(profile_id, spec);
            }
            return None;
        }
        guard.active.insert(profile_id.to_string());
        guard.suppressed_seq.remove(profile_id);
        Some(ProfileLockGuard {
            table: Arc::clone(&self.external_locks),
            kind: LockKind::External,
            key: profile_id.to_string(),
            followup_app: app_for_followup,
            suppress_followup: Arc::new(AtomicBool::new(false)),
        })
    }
}

/// `finish_job` with bounded retries: a single transient failure (DB busy
/// beyond the connection timeout) must not strand the row `running`
/// forever — heartbeat refreshes would keep it un-prunable indefinitely.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finish_job_bounded(
    db: &DbHandle,
    job_id: &str,
    status: &str,
    done: i64,
    skipped: i64,
    failed: i64,
    bytes_done: i64,
    summary: Option<&str>,
    error: Option<&str>,
) -> bool {
    for attempt in 0..3 {
        match db.finish_job(
            job_id, status, done, skipped, failed, bytes_done, summary, error,
        ) {
            Ok(()) => return true,
            Err(e) => {
                tracing::error!(error = %e, attempt, "finish_job failed, retrying");
                if attempt < 2 {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
        }
    }
    false
}

/// True when an update quiesce (NOT permanent shutdown) is the reason a
/// token reads cancelled: the run never truly started for the user, so
/// callers must classify it not-started (requeue / no cooldown), never as
/// a user cancel (which would suppress follow-ups and drop deferred
/// on-connect obligations).
pub(crate) fn quiesce_abort(state: &AppState) -> bool {
    state.is_quiescing() && !state.is_shutting_down()
}

/// Shared background Cloud sync/verify runner used by scheduler, tray, and follow-up queue.
/// Records real SQLite job history, emits live progress, and returns `true` on clean success.
pub async fn run_locked_cloud_sync_background(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
) -> bool {
    run_locked_cloud_sync_background_inner(app, profile_id, do_sync, restore_mode, 24)
        .await
        .0
}

pub(crate) async fn run_locked_cloud_sync_background_inner(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
    overlap_retry_budget: u32,
) -> (bool, bool, bool) {
    // (ok, cancelled, not_started_quiesce): the third distinguishes
    // "never started because an update quiesce/shutdown refused token
    // registration (or began during claim backoff)" from a genuine user
    // cancel — drained follow-up specs must be REQUEUED for the former,
    // not silently dropped (R4-89#3/R4-91#2).
    let Some(state) = app.try_state::<AppState>() else {
        return (false, false, false);
    };
    let Some(cancel_reg) = state.try_register_cancel(&format!("bg-cloud:{profile_id}")) else {
        return (false, true, true);
    };
    let followup = FollowupSpec::from_sync(do_sync, restore_mode);
    // Claim: profile lock acquired ONCE and held across the whole write-root
    // backoff (releasing it mid-claim admitted duplicate loopers and let the
    // guard Drop spawn follow-ups prematurely). Only the write-roots
    // registration retries; the queued follow-up entry is consumed only once
    // a job actually starts (inside the worker).
    let Some(lock_guard) = state.try_lock_cloud(profile_id, Some(app.clone()), followup) else {
        return (false, false, false);
    };
    let lock_guard = Arc::new(lock_guard);
    let mut retry_budget = overlap_retry_budget;
    // Last-seen pending counts from the claim loop: the panic arm's
    // freshness fallback when its re-read misses (deleted row, DB error).
    // Assigned on every claim-loop iteration before any break/return.
    #[allow(unused_assignments)]
    let mut pending_snap: Option<(i64, i64, i64)> = None;
    let _write_roots_guard = loop {
        match state.db.get_cloud_profile(profile_id) {
            Ok(Some(profile)) => {
                pending_snap = Some((
                    profile.pending_upload_count,
                    profile.pending_download_count,
                    profile.pending_bytes,
                ));
                if !profile.enabled {
                    // Disabled while waiting (or before start): abort without
                    // a job. Bg runner serves scheduler/tray/follow-up only.
                    return (false, cancel_reg.token.is_cancelled(), false);
                }
                match state.try_register_write_roots(&[PathBuf::from(profile.local_root.trim())]) {
                    Some(g) => break g,
                    None => {
                        // Quiesce BEFORE token: an update drain cancels the
                        // token orderly — that is not a user cancel and must
                        // not suppress follow-ups or drop deferred state.
                        if quiesce_abort(&state) {
                            return (false, true, true);
                        }
                        if cancel_reg.token.is_cancelled() {
                            lock_guard.suppress_followup_on_cancel();
                            return (false, true, false);
                        }
                        if !do_sync || retry_budget == 0 {
                            if do_sync {
                                if let Some(spec) = followup {
                                    state.queue_followup_pub(LockKind::Cloud, profile_id, spec);
                                }
                            }
                            return (false, false, false);
                        }
                        retry_budget -= 1;
                        {
                            // Interruptible backoff: poll the token so quit/
                            // update drains (2-3s) are never defeated by a
                            // 15s uninterruptible sleep.
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(15);
                            while std::time::Instant::now() < deadline {
                                if cancel_reg.token.is_cancelled() {
                                    break;
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            }
                        }
                        if quiesce_abort(&state) {
                            return (false, true, true);
                        }
                        if cancel_reg.token.is_cancelled() {
                            lock_guard.suppress_followup_on_cancel();
                            return (false, true, false);
                        }
                    }
                }
            }
            _ => {
                if cancel_reg.token.is_cancelled() && !quiesce_abort(&state) {
                    lock_guard.suppress_followup_on_cancel();
                }
                return (false, cancel_reg.token.is_cancelled(), false);
            }
        }
    };
    let cancel = cancel_reg.token.clone();
    let db = state.db.clone();
    let paths = state.paths.clone();
    let pid = profile_id.to_string();
    let app_clone = app.clone();
    let shared_job_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let shared_had_pending = Arc::new(AtomicBool::new(false));
    // Set on every worker exit BEFORE a job starts (profile/settings/job
    // creation failure): the caller classifies it not-started so a
    // drained follow-up spec is requeued instead of silently lost.
    let shared_prejob = Arc::new(AtomicBool::new(false));
    let join_result = {
        let shared_job_id = Arc::clone(&shared_job_id);
        let shared_had_pending_inner = Arc::clone(&shared_had_pending);
        let shared_prejob_inner = Arc::clone(&shared_prejob);
        let lock_guard_inner = Arc::clone(&lock_guard);
        tokio::task::spawn_blocking(move || -> bool {
        let shared_had_pending = shared_had_pending_inner;
        let shared_prejob = shared_prejob_inner;
        let Ok(Some(profile)) = db.get_cloud_profile(&pid) else {
            shared_prejob.store(true, Ordering::SeqCst);
            return false;
        };
        // Write-root overlap was atomically claimed at runner entry; a
        // snapshot re-check here would only see our own registration.
        let settings = match db.load_settings() {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "background cloud sync: settings load failed; aborting run");
                shared_prejob.store(true, Ordering::SeqCst);
                return false;
            }
        };
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        if do_sync {
            let kind = if restore_mode {
                "cloud_restore"
            } else {
                "cloud_sync"
            };
            let title = if restore_mode {
                format!("Restore from Drive: {}", profile.name)
            } else {
                format!("Scheduled Drive Sync: {}", profile.name)
            };
            let job_id = match db.create_job(kind, &title, 0, 0) {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!(error = %e, "background cloud sync: job creation failed; aborting run");
                    shared_prejob.store(true, Ordering::SeqCst);
                    return false;
                }
            };
            *shared_job_id.lock() = Some(job_id.clone());
            if do_sync && !restore_mode {
                // Consume the queued normal-sync follow-up only NOW that this
                // run actually started (claim + job creation succeeded);
                // earlier failure exits must leave the entry queued. Snapshot
                // consumption so a failed/panicked run re-queues the promise.
                if lock_guard_inner.clear_pending_normal_sync() {
                    shared_had_pending.store(true, Ordering::SeqCst);
                }
            }
            let _exact_cancel = app_clone
                .try_state::<AppState>()
                .map(|st| st.register_cancel_exact(job_id.clone(), cancel.clone()));
            let app_p = app_clone.clone();
            let jid_p = job_id.clone();
            let res = sync_cloud_profile_with_progress(
                &profile,
                &db,
                &settings,
                &paths.rclone_config_path,
                restore_mode,
                &cancel,
                move |u| {
                    let _ = app_p.emit(
                        "job-progress",
                        JobProgressEvent {
                            job_id: jid_p.clone(),
                            job_kind: "cloud".into(),
                            stage: "cloud".into(),
                            message: u.message,
                            files_done: u.files_done,
                            files_total: u.files_total,
                            bytes_done: u.bytes_done,
                            bytes_total: u.bytes_total,
                            speed_bps: u.speed_bps,
                        },
                    );
                },
            );
            let succeeded = match res {
                Ok(s) => {
                    let finish_ok = finish_job_bounded(
                        &db,
                        &job_id,
                        if s.failed_count > 0 || s.conflicts_count > 0 {
                            "partial"
                        } else {
                            "succeeded"
                        },
                        (s.uploaded_count + s.downloaded_count + s.backfill_replaced_count) as i64,
                        (s.skipped_tombstones + s.skipped_duplicates) as i64,
                        (s.failed_count + s.conflicts_count) as i64,
                        s.bytes_transferred as i64,
                        serde_json::to_string(&s).ok().as_deref(),
                        None,
                    );
                    // Clean = no failures AND nothing needs review: conflicts,
                    // cross-path duplicates, or a missing remote root must
                    // NOT read as success (the scheduler would clear its
                    // cooldown and re-run a full sync every tick).
                    s.failed_count == 0
                        && s.conflicts_count == 0
                        && s.skipped_duplicates == 0
                        && s.remote_root_exists
                        && finish_ok
                }
                Err(e) => {
                    if !cancel.is_cancelled() {
                        let (pu, pd, pb) = db
                            .get_cloud_profile(&pid)
                            .ok()
                            .flatten()
                            .map(|p| {
                                (
                                    p.pending_upload_count,
                                    p.pending_download_count,
                                    p.pending_bytes,
                                )
                            })
                            .unwrap_or((
                                profile.pending_upload_count,
                                profile.pending_download_count,
                                profile.pending_bytes,
                            ));
                        if let Err(fe) = db.update_cloud_freshness(
                            &pid,
                            false,
                            false,
                            "failed",
                            Some(&e.to_string()),
                            pu,
                            pd,
                            pb,
                        ) {
                            tracing::error!(error = %fe, "background cloud sync: freshness write failed");
                        }
                    }
                    let st = if cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    let _ = finish_job_bounded(
                        &db,
                        &job_id,
                        st,
                        0,
                        0,
                        1,
                        0,
                        None,
                        Some(&e.to_string()),
                    );
                    if !cancel.is_cancelled() && shared_had_pending.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_normal_sync();
                    }
                    false
                }
            };
            let _ = app_clone.emit("profiles-updated", ());
            let _ = app_clone.emit("jobs-updated", Some(job_id));
            succeeded
        } else {
            match verify_cloud_profile_cancellable(
                &profile,
                &db,
                settings.rclone_path_override.as_deref(),
                &paths.rclone_config_path,
                false,
                &cancel,
            ) {
                Ok(report) => {
                    let _ = app_clone.emit("profiles-updated", ());
                    // A missing remote root is not a clean verification
                    // (verify deliberately does not advance last_verify_at):
                    // reporting success would re-verify every tick.
                    report.remote_root_exists
                }
                Err(e) => {
                    if !cancel.is_cancelled() {
                        let (pu, pd, pb) = db
                            .get_cloud_profile(&pid)
                            .ok()
                            .flatten()
                            .map(|p| {
                                (
                                    p.pending_upload_count,
                                    p.pending_download_count,
                                    p.pending_bytes,
                                )
                            })
                            .unwrap_or((
                                profile.pending_upload_count,
                                profile.pending_download_count,
                                profile.pending_bytes,
                            ));
                        if let Err(fe) = db.update_cloud_freshness(
                            &pid,
                            false,
                            false,
                            "failed",
                            Some(&e.to_string()),
                            pu,
                            pd,
                            pb,
                        ) {
                            tracing::error!(error = %fe, "background cloud verify: freshness write failed");
                        }
                        let _ = app_clone.emit("profiles-updated", ());
                    }
                    false
                }
            }
        }
        })
    }
    .await;
    let ok = match join_result {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "background cloud sync worker panicked");
            // Always finish the job (status by token) — a cancelled run's
            // job must not leak as running either.
            {
                if let Some(jid) = shared_job_id.lock().clone() {
                    let st = if cancel_reg.token.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    let _ = finish_job_bounded(
                        &state.db,
                        &jid,
                        st,
                        0,
                        0,
                        1,
                        0,
                        None,
                        Some(&e.to_string()),
                    );
                    let _ = app.emit("jobs-updated", Some(jid));
                }
            }
            if !cancel_reg.token.is_cancelled() && !quiesce_abort(&state) {
                if shared_had_pending.load(Ordering::SeqCst) {
                    lock_guard.requeue_normal_sync();
                }
                let snap = state
                    .db
                    .get_cloud_profile(profile_id)
                    .ok()
                    .flatten()
                    .map(|p| {
                        (
                            p.pending_upload_count,
                            p.pending_download_count,
                            p.pending_bytes,
                        )
                    })
                    .or(pending_snap);
                if let Some((pu, pd, pb)) = snap {
                    let _ = state.db.update_cloud_freshness(
                        profile_id,
                        false,
                        false,
                        "failed",
                        Some("background worker panicked"),
                        pu,
                        pd,
                        pb,
                    );
                }
            }
            let _ = app.emit("profiles-updated", ());
            false
        }
    };

    // Classification, quiesce-first: a clean completion stands even if a
    // cancel landed after the worker finished (reporting cancelled then
    // would suppress follow-ups queued DURING the successful run); an
    // update-quiesce abort is not-started, never a user cancel.
    let token_cancelled = cancel_reg.token.is_cancelled();
    let quiesce = quiesce_abort(&state);
    let not_started = !ok && (quiesce || shared_prejob.load(Ordering::SeqCst));
    let cancelled = token_cancelled && !ok && !quiesce;
    if (!restore_mode && ok) || cancelled {
        state.deferred_on_connect.lock().remove(profile_id);
    }
    if cancelled {
        lock_guard.suppress_followup_on_cancel();
    }
    (ok, cancelled, not_started)
}

/// Shared background External Drive sync/verify runner with RAII per-profile locking & job history.
pub async fn run_locked_external_sync_background(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
) -> bool {
    run_locked_external_sync_background_inner(app, profile_id, do_sync, restore_mode, 24)
        .await
        .0
}

pub(crate) async fn run_locked_external_sync_background_inner(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
    overlap_retry_budget: u32,
) -> (bool, bool, bool, bool) {
    // (ok, cancelled, disconnected_at_entry, not_started_quiesce) — see the
    // cloud runner for the not-started semantics (requeue, don't drop).
    let Some(state) = app.try_state::<AppState>() else {
        return (false, false, false, false);
    };
    let Some(cancel_reg) = state.try_register_cancel(&format!("bg-ext:{profile_id}")) else {
        return (false, true, false, true);
    };
    let followup = FollowupSpec::from_sync(do_sync, restore_mode);
    // Claim (see cloud runner): profile lock held across the whole backoff;
    // only write-roots registration retries. Third return value =
    // disconnected-at-entry (callers re-queue/re-defer instead of losing
    // the promised pass to the guard-Drop spawn).
    let Some(lock_guard) = state.try_lock_external(profile_id, Some(app.clone()), followup) else {
        return (false, false, false, false);
    };
    let lock_guard = Arc::new(lock_guard);
    let mut retry_budget = overlap_retry_budget;
    // Last-seen pending counts: panic-arm freshness fallback (see cloud).
    #[allow(unused_assignments)]
    let mut pending_snap: Option<(i64, i64, i64)> = None;
    let (claimed_ext_roots, _write_roots_guard) = loop {
        match state.db.get_external_profile(profile_id) {
            Ok(Some(profile)) => {
                pending_snap = Some((
                    profile.pending_push_count,
                    profile.pending_pull_count,
                    profile.pending_bytes,
                ));
                if !profile.enabled {
                    return (false, cancel_reg.token.is_cancelled(), false, false);
                }
                let mut roots = vec![PathBuf::from(profile.local_root.trim())];
                // Snapshot the canonical claimed root NOW (registration
                // time): the worker compares against this snapshot, so a
                // junction repoint between claim and execution is detected.
                let mut claimed: Vec<PathBuf> = Vec::new();
                match truongsync_sync::external::resolve_external_target(&profile) {
                    Some((_, ext_root)) => {
                        claimed.push(canonical_or_norm(&ext_root));
                        roots.push(ext_root);
                    }
                    None => {
                        // Disconnected at entry: no job/freshness churn. The
                        // watcher re-fires on connect; disconnected=true lets
                        // follow-up callers re-queue instead of losing the pass.
                        if cancel_reg.token.is_cancelled() && !quiesce_abort(&state) {
                            lock_guard.suppress_followup_on_cancel();
                        }
                        return (false, cancel_reg.token.is_cancelled(), true, false);
                    }
                }
                match state.try_register_write_roots(&roots) {
                    Some(g) => break (claimed, g),
                    None => {
                        // Quiesce first: never drop the deferred
                        // on-connect obligation for an update drain.
                        if quiesce_abort(&state) {
                            return (false, true, false, true);
                        }
                        if cancel_reg.token.is_cancelled() {
                            lock_guard.suppress_followup_on_cancel();
                            state.deferred_on_connect.lock().remove(profile_id);
                            return (false, true, false, false);
                        }
                        if !do_sync || retry_budget == 0 {
                            if do_sync {
                                if let Some(spec) = followup {
                                    state.queue_followup_pub(LockKind::External, profile_id, spec);
                                }
                            }
                            return (false, false, false, false);
                        }
                        retry_budget -= 1;
                        {
                            // Interruptible backoff: poll the token so quit/
                            // update drains (2-3s) are never defeated by a
                            // 15s uninterruptible sleep.
                            let deadline =
                                std::time::Instant::now() + std::time::Duration::from_secs(15);
                            while std::time::Instant::now() < deadline {
                                if cancel_reg.token.is_cancelled() {
                                    break;
                                }
                                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                            }
                        }
                        if quiesce_abort(&state) {
                            return (false, true, false, true);
                        }
                        if cancel_reg.token.is_cancelled() {
                            lock_guard.suppress_followup_on_cancel();
                            state.deferred_on_connect.lock().remove(profile_id);
                            return (false, true, false, false);
                        }
                    }
                }
            }
            _ => {
                if cancel_reg.token.is_cancelled() && !quiesce_abort(&state) {
                    lock_guard.suppress_followup_on_cancel();
                }
                return (false, cancel_reg.token.is_cancelled(), false, false);
            }
        }
    };
    let cancel = cancel_reg.token.clone();
    let db = state.db.clone();
    let pid = profile_id.to_string();
    let app_clone = app.clone();
    let shared_job_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let shared_had_pending = Arc::new(AtomicBool::new(false));
    // Pre-job abort (profile/settings/job-create/re-resolve mismatch):
    // classified not-started by the caller so drained specs requeue.
    let shared_prejob = Arc::new(AtomicBool::new(false));
    // Drive vanished/remounted mid-run (verify disconnected, claimed-root
    // mismatch, or resolved_now None): callers requeue for reconnect
    // instead of losing the spec to a cooldown.
    let shared_disconnected = Arc::new(AtomicBool::new(false));
    let join_result = {
        let shared_job_id = Arc::clone(&shared_job_id);
        let shared_had_pending_inner = Arc::clone(&shared_had_pending);
        let shared_prejob_inner = Arc::clone(&shared_prejob);
        let shared_disconnected_inner = Arc::clone(&shared_disconnected);
        let lock_guard_inner = Arc::clone(&lock_guard);
        tokio::task::spawn_blocking(move || -> bool {
        let shared_had_pending = shared_had_pending_inner;
        let shared_prejob = shared_prejob_inner;
        let shared_disconnected = shared_disconnected_inner;
        let Ok(Some(profile)) = db.get_external_profile(&pid) else {
            shared_prejob.store(true, Ordering::SeqCst);
            return false;
        };
        // Re-resolution must land on the root claimed at entry (snapshot
        // canonicalized at registration time); a remount/swap/repoint in
        // between must not redirect writes to an unclaimed tree. Folded
        // equality avoids casing-only false aborts on not-yet-created tails.
        {
            let resolved_now =
                truongsync_sync::external::resolve_external_target(&profile)
                    .map(|(_, d)| canonical_or_norm(&d));
            match resolved_now {
                Some(now)
                    if claimed_ext_roots
                        .iter()
                        .any(|c| paths_equal_folded(c, &now)) => {}
                other => {
                    // Disconnect/remount between claim and worker: NOT a
                    // generic failure — signal disconnected so drained
                    // specs requeue for reconnect instead of being lost
                    // to a failure cooldown.
                    tracing::warn!(
                        resolved = ?other,
                        "background external sync: claimed root no longer resolves; aborting as disconnected"
                    );
                    shared_disconnected.store(true, Ordering::SeqCst);
                    shared_prejob.store(true, Ordering::SeqCst);
                    return false;
                }
            }
        }
        // Write-root overlap was atomically claimed at runner entry.
        let settings = match db.load_settings() {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(error = %e, "background external sync: settings load failed; aborting run");
                shared_prejob.store(true, Ordering::SeqCst);
                return false;
            }
        };
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        if do_sync {
            let kind = if restore_mode {
                "external_restore"
            } else {
                "external_sync"
            };
            let title = if restore_mode {
                format!("Restore from External: {}", profile.name)
            } else {
                format!("Scheduled Drive Backup: {}", profile.name)
            };
            let job_id = match db.create_job(kind, &title, 0, 0) {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!(error = %e, "background external sync: job creation failed; aborting run");
                    shared_prejob.store(true, Ordering::SeqCst);
                    return false;
                }
            };
            *shared_job_id.lock() = Some(job_id.clone());
            if do_sync && !restore_mode {
                // Consume queued normal-sync follow-up only at real job start.
                if lock_guard_inner.clear_pending_normal_sync() {
                    shared_had_pending.store(true, Ordering::SeqCst);
                }
            }
            let _exact_cancel = app_clone
                .try_state::<AppState>()
                .map(|st| st.register_cancel_exact(job_id.clone(), cancel.clone()));
            let app_p = app_clone.clone();
            let jid_p = job_id.clone();
            let _ = app_clone.emit(
                "job-progress",
                JobProgressEvent {
                    job_id: jid_p.clone(),
                    job_kind: "external".into(),
                    stage: "external".into(),
                    message: format!("Scanning {}…", profile.name),
                    files_done: 0,
                    files_total: 0,
                    bytes_done: 0,
                    bytes_total: 0,
                    speed_bps: 0,
                },
            );
            let res = sync_external_profile(
                &profile,
                &db,
                &settings,
                restore_mode,
                &cancel,
                move |msg, done, total, bytes| {
                    let _ = app_p.emit(
                        "job-progress",
                        JobProgressEvent {
                            job_id: jid_p.clone(),
                            job_kind: "external".into(),
                            stage: "external".into(),
                            message: msg.to_string(),
                            files_done: done,
                            files_total: total,
                            bytes_done: bytes,
                            bytes_total: 0,
                            speed_bps: 0,
                        },
                    );
                },
            );
            let succeeded = match res {
                Ok(s) => {
                    let conflicts = s.conflicts_count;
                    for (p, msg) in &s.failures {
                        let _ = db.add_job_item(&job_id, "external", p, None, "failed", 0, Some(msg));
                    }
                    let finish_ok = finish_job_bounded(
                        &db,
                        &job_id,
                        if s.failed_count > 0 || conflicts > 0 {
                            "partial"
                        } else {
                            "succeeded"
                        },
                        (s.pushed_count + s.pulled_count + s.backfill_replaced_count) as i64,
                        0,
                        (s.failed_count + conflicts) as i64,
                        s.bytes_transferred as i64,
                        serde_json::to_string(&s).ok().as_deref(),
                        None,
                    );
                    s.failed_count == 0 && conflicts == 0 && finish_ok
                }
                Err(e) => {
                    if !cancel.is_cancelled() {
                        let (pp, pu, pb) = db
                            .get_external_profile(&pid)
                            .ok()
                            .flatten()
                            .map(|p| (p.pending_push_count, p.pending_pull_count, p.pending_bytes))
                            .unwrap_or((
                                profile.pending_push_count,
                                profile.pending_pull_count,
                                profile.pending_bytes,
                            ));
                        if let Err(fe) = db.update_external_freshness(
                            &pid,
                            false,
                            false,
                            "failed",
                            Some(&e.to_string()),
                            pp,
                            pu,
                            pb,
                        ) {
                            tracing::error!(error = %fe, "background external sync: freshness write failed");
                        }
                    }
                    let st = if cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    let _ = finish_job_bounded(&db, &job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                    if !cancel.is_cancelled() && shared_had_pending.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_normal_sync();
                    }
                    false
                }
            };
            let _ = app_clone.emit("profiles-updated", ());
            let _ = app_clone.emit("jobs-updated", Some(job_id));
            succeeded
        } else {
            match verify_external_profile_cancellable(&profile, &db, false, &cancel) {
                Ok(r) => {
                    let _ = app_clone.emit("profiles-updated", ());
                    if !r.volume_connected {
                        shared_disconnected.store(true, Ordering::SeqCst);
                    }
                    r.volume_connected
                }
                Err(e) => {
                    let _ = app_clone.emit("profiles-updated", ());
                    if !cancel.is_cancelled() {
                        let (pp, pu, pb) = db
                            .get_external_profile(&pid)
                            .ok()
                            .flatten()
                            .map(|p| (p.pending_push_count, p.pending_pull_count, p.pending_bytes))
                            .unwrap_or((
                                profile.pending_push_count,
                                profile.pending_pull_count,
                                profile.pending_bytes,
                            ));
                        if let Err(fe) = db.update_external_freshness(
                            &pid,
                            false,
                            false,
                            "failed",
                            Some(&e.to_string()),
                            pp,
                            pu,
                            pb,
                        ) {
                            tracing::error!(error = %fe, "background external verify: freshness write failed");
                        }
                    }
                    false
                }
            }
        }
        })
    }
    .await;
    let ok = match join_result {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(error = %e, "background external sync worker panicked");
            {
                if let Some(jid) = shared_job_id.lock().clone() {
                    let st = if cancel_reg.token.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    let _ = finish_job_bounded(
                        &state.db,
                        &jid,
                        st,
                        0,
                        0,
                        1,
                        0,
                        None,
                        Some(&e.to_string()),
                    );
                    let _ = app.emit("jobs-updated", Some(jid));
                }
            }
            if !cancel_reg.token.is_cancelled() && !quiesce_abort(&state) {
                if shared_had_pending.load(Ordering::SeqCst) {
                    lock_guard.requeue_normal_sync();
                }
                let snap = state
                    .db
                    .get_external_profile(profile_id)
                    .ok()
                    .flatten()
                    .map(|p| (p.pending_push_count, p.pending_pull_count, p.pending_bytes))
                    .or(pending_snap);
                if let Some((pp, pu, pb)) = snap {
                    let _ = state.db.update_external_freshness(
                        profile_id,
                        false,
                        false,
                        "failed",
                        Some("background worker panicked"),
                        pp,
                        pu,
                        pb,
                    );
                }
            }
            let _ = app.emit("profiles-updated", ());
            false
        }
    };

    // Classification (see cloud runner): quiesce-first, clean completion
    // stands over a late cancel, disconnects propagate instead of
    // collapsing to generic failure, pre-job aborts read not-started.
    let token_cancelled = cancel_reg.token.is_cancelled();
    let quiesce = quiesce_abort(&state);
    let mut disconnected = shared_disconnected.load(Ordering::SeqCst);
    if !ok && !token_cancelled && !disconnected && !shared_prejob.load(Ordering::SeqCst) {
        // Sync/verify errored mid-run: it may have been a disconnect
        // (mount identity errors) rather than a genuine failure.
        // Re-resolve off the async runtime; only a still-existing,
        // enabled profile whose drive no longer resolves counts.
        let db = state.db.clone();
        let pid = profile_id.to_string();
        let still_disconnected = tokio::task::spawn_blocking(move || {
            db.get_external_profile(&pid)
                .ok()
                .flatten()
                .is_some_and(|p| p.enabled && resolve_external_target(&p).is_none())
        })
        .await
        .unwrap_or(false);
        disconnected = still_disconnected;
    }
    let not_started = !ok && (quiesce || (shared_prejob.load(Ordering::SeqCst) && !disconnected));
    let cancelled = token_cancelled && !ok && !quiesce && !disconnected;
    if (!restore_mode && ok) || cancelled {
        state.deferred_on_connect.lock().remove(profile_id);
    }
    if cancelled {
        lock_guard.suppress_followup_on_cancel();
    }
    (ok, cancelled, disconnected, not_started)
}

/// Rejects relative roots, `..` segments, and bare filesystem roots as sync roots.
fn validate_local_root_str(root: &str) -> Result<(), String> {
    let p = Path::new(root.trim());
    if !p.is_absolute() {
        return Err("Local folder root must be an absolute path.".into());
    }
    use std::path::Component;
    let mut normals = 0usize;
    for comp in p.components() {
        match comp {
            Component::ParentDir => {
                return Err("Local folder root must not contain '..' segments.".into())
            }
            Component::Normal(seg) => {
                // On Windows a segment of only dots/spaces ("...", ". .")
                // strips to nothing (current dir) and ".. " strips to a
                // parent — both would disguise the drive root. On Unix
                // "..." is a literal folder name and stays legal.
                #[cfg(windows)]
                {
                    let s = seg.to_string_lossy();
                    if s.trim_end_matches(['.', ' ']).is_empty() {
                        return Err(
                            "Local folder root must be a folder inside the drive, not the drive root itself."
                                .into(),
                        );
                    }
                }
                normals += 1;
            }
            _ => {}
        }
    }
    if normals == 0 {
        return Err(
            "Local folder root must be a folder inside the drive, not the drive root itself."
                .into(),
        );
    }
    // Symlink/junction/mount-point roots that resolve to a volume root must
    // be rejected too: the same check on the resolved path.
    let resolved = canonical_or_norm(p);
    let resolved_normals = resolved
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .count();
    if resolved_normals == 0 {
        return Err(
            "Local folder root must be a folder inside the drive, not the drive root itself."
                .into(),
        );
    }
    // A mount point itself has normals==1..2 yet IS a filesystem root.
    // macOS: different device than parent (no bind mounts there). Linux:
    // dev inequality would reject legitimate bind-mounted SUBFOLDERS, so use
    // /proc/self/mountinfo instead — reject only when resolved is a
    // mountpoint whose mount root field is "/" (catches same-dev root binds).
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(m), Some(parent)) = (std::fs::metadata(&resolved), resolved.parent()) {
            if let Ok(pm) = std::fs::metadata(parent) {
                if m.dev() != pm.dev() {
                    return Err(
                        "Local folder root must be a folder inside the drive, not the drive root itself."
                            .into(),
                    );
                }
            }
        }
        {
            let segs: Vec<String> = resolved
                .components()
                .filter_map(|c| match c {
                    Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                    _ => None,
                })
                .collect();
            if segs.len() == 2 && segs[0] == "Volumes" {
                return Err(
                    "Local folder root must be a folder inside the drive, not the drive root itself."
                        .into(),
                );
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(mountinfo) = std::fs::read_to_string("/proc/self/mountinfo") {
            let resolved_str = resolved.to_string_lossy();
            for line in mountinfo.lines() {
                let mut fields = line.split_whitespace();
                let _mount_id = fields.next();
                let _parent_id = fields.next();
                let _dev = fields.next();
                let mount_root = fields.next();
                let mount_point = fields.next();
                if mount_point == Some(resolved_str.as_ref()) && mount_root == Some("/") {
                    return Err(
                        "Local folder root must be a folder inside the drive, not the drive root itself."
                            .into(),
                    );
                }
            }
        }
    }
    Ok(())
}

fn validate_schedule_for_kind(kind: &str, mode: &str, value: &str) -> Result<(), String> {
    match mode {
        "manual" => Ok(()),
        "startup" if kind == "external" => {
            Err("External profiles do not support startup schedules; use manual, on_connect, interval, or daily.".into())
        }
        "on_connect" if kind == "cloud" => {
            Err("Cloud profiles do not support on_connect schedules; use manual, startup, interval, or daily.".into())
        }
        "startup" | "on_connect" => Ok(()),
        "interval" => {
            let hrs: u32 = value.trim().parse().map_err(|_| {
                "Interval schedule must be a whole number of hours (1–168).".to_string()
            })?;
            if !(1..=168).contains(&hrs) {
                return Err("Interval schedule must be between 1 and 168 hours.".into());
            }
            Ok(())
        }
        "daily" => {
            let parts: Vec<&str> = value.trim().split(':').collect();
            if parts.len() != 2 {
                return Err(
                    "Daily schedule time must use 24-hour HH:MM format (e.g., 20:00).".into(),
                );
            }
            let h: u32 = parts[0]
                .parse()
                .map_err(|_| "Invalid hour in daily schedule.".to_string())?;
            let m: u32 = parts[1]
                .parse()
                .map_err(|_| "Invalid minute in daily schedule.".to_string())?;
            if h > 23 || m > 59 {
                return Err("Daily schedule time must be between 00:00 and 23:59.".into());
            }
            Ok(())
        }
        other => Err(format!("Unsupported schedule mode '{other}'.")),
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BootstrapInfo {
    pub version: String,
    pub platform: String,
    pub data_dir: String,
    /// None = battery state unknown (detection failed/unsupported); the UI
    /// must not render that as "on AC".
    pub on_battery: Option<bool>,
    pub initial_import_volume: Option<String>,
    pub pending_import_volumes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolsStatus {
    pub exiftool: ToolAvailability,
    pub rclone: RcloneAvailability,
    pub rclone_config_exists: bool,
    pub rclone_remotes: Vec<String>,
    /// Set when remote listing failed (probes still valid); listing errors
    /// must not discard the availability results.
    pub remotes_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobProgressEvent {
    pub job_id: String,
    pub job_kind: String,
    pub stage: String,
    pub message: String,
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub speed_bps: u64,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct ImportPipelineRequest {
    pub source_root: String,
    pub dest_root: String,
    pub folder_template: String,
    pub date_format: String,
    pub raw_folder: String,
    pub jpeg_folder: String,
    pub video_folder: String,
    pub assignments: Vec<ShootAssignment>,
    pub is_move: bool,
    pub eject_after: bool,
    pub geotag_enabled: bool,
    pub gpx_files: Vec<String>,
    pub clock_offset_secs: i64,
    pub max_gap_secs: i64,
    pub overwrite_existing_gps: bool,
    pub cloud_profile_ids: Vec<String>,
    pub external_profile_ids: Vec<String>,
    #[serde(default = "default_true")]
    pub convert_coolpix_raw_to_dng: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PipelineSummary {
    pub job_id: String,
    pub import: ImportExecutionResult,
    pub geotag: Option<GeotagExecutionResult>,
    pub cloud_synced_profiles: usize,
    pub external_synced_profiles: usize,
    pub ejected: bool,
    pub cancelled: bool,
    pub stage_errors: usize,
    pub notes: Vec<String>,
}

/// Lexically resolves `.`/`..` left-to-right, following symlinks (incl.
/// dangling ones) at `..` steps so junction/link targets determine the
/// real parent. Link chains: up to 40 hops (OS limit) with a visited set.
fn resolve_lexical_links(abs: &Path) -> PathBuf {
    use std::path::Component;
    let mut lex = PathBuf::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    for comp in abs.components() {
        enum Act {
            Push(PathBuf),
            Parent,
            Skip,
        }
        let act = match comp {
            Component::CurDir => Act::Skip,
            Component::ParentDir => Act::Parent,
            other => {
                #[cfg(windows)]
                {
                    // Single-pass Win32 semantics: trim trailing SPACES only,
                    // then ".." is a parent; otherwise strip trailing
                    // dots/spaces together (".. ." → "" = current-dir, "..."
                    // skip, "Photos." → "Photos"). Re-checking ".." after a
                    // dot-trim misclassifies ".. ." as a parent.
                    let raw = other.as_os_str().to_string_lossy().into_owned();
                    let t = raw.trim_end_matches(' ');
                    if t == ".." {
                        Act::Parent
                    } else {
                        let v = raw.trim_end_matches(['.', ' ']);
                        if v.is_empty() {
                            Act::Skip
                        } else {
                            Act::Push(PathBuf::from(v.to_string()))
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    Act::Push(PathBuf::from(other.as_os_str()))
                }
            }
        };
        match act {
            Act::Skip => {}
            Act::Push(seg) => lex.push(seg),
            Act::Parent => {
                let mut hops = 0;
                while hops < 40 {
                    let Ok(md) = lex.symlink_metadata() else {
                        break;
                    };
                    if !md.file_type().is_symlink() || !visited.insert(lex.clone()) {
                        break;
                    }
                    let Ok(target) = std::fs::read_link(&lex) else {
                        break;
                    };
                    lex = if target.is_absolute() {
                        target
                    } else {
                        lex.parent().map(|p| p.join(&target)).unwrap_or(target)
                    };
                    hops += 1;
                }
                if lex.exists() {
                    if let Ok(canon) = std::fs::canonicalize(&lex) {
                        lex = canon;
                    }
                }
                lex.pop();
            }
        }
    }
    lex
}

/// Resolves symlinks on the longest existing ancestor and re-appends any non-existent tail
/// components so overlap checks catch not-yet-created subdirectories beneath symlinked roots.
fn canonical_or_norm(p: &Path) -> PathBuf {
    if p.as_os_str().is_empty() {
        return PathBuf::new();
    }
    // Absolutize + lexically resolve `.`/`..` first so `/Photos/New/../2026`
    // (New absent) compares equal to `/Photos/2026` instead of terminating
    // the ancestor walk at a `..` component.
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(p)
    };
    let lex = resolve_lexical_links(&abs);
    if let Ok(canon) = std::fs::canonicalize(&lex) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = lex.clone();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    while !cur.exists() {
        // Dangling symlink in the tail: follow the link target (lexically
        // resolved, so `missing/../photos` targets normalize) instead of
        // keeping the link name as a literal segment.
        if cur
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
            && visited.insert(cur.clone())
        {
            if let Ok(target) = std::fs::read_link(&cur) {
                let joined = if target.is_absolute() {
                    target
                } else {
                    cur.parent().map(|par| par.join(&target)).unwrap_or(target)
                };
                cur = resolve_lexical_links(&joined);
                continue;
            }
        }
        let Some(name) = cur.file_name() else {
            // Trailing `..` (from a link target): normalize and retry once.
            let resolved = resolve_lexical_links(&cur);
            if resolved == cur {
                break;
            }
            cur = resolved;
            continue;
        };
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if parent != cur && !parent.as_os_str().is_empty() => {
                cur = parent.to_path_buf();
            }
            _ => return lex,
        }
    }
    let mut base = std::fs::canonicalize(&cur).unwrap_or(cur);
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    base
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    if a.as_os_str().is_empty() || b.as_os_str().is_empty() {
        return false;
    }
    let ca = canonical_or_norm(a);
    let cb = canonical_or_norm(b);
    paths_overlap_canon(&ca, &cb)
}

fn folded_components(p: &Path) -> Vec<String> {
    p.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

/// Equality on canonicalized paths with the same case-folding rules as
/// `paths_overlap_canon` (exact on Linux, folded elsewhere).
fn paths_equal_folded(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if cfg!(target_os = "linux") {
        return false;
    }
    folded_components(a) == folded_components(b)
}

/// Overlap test on already-canonicalized paths (avoids re-canonicalizing
/// per pair in profile/target loops).
fn paths_overlap_canon(ca: &Path, cb: &Path) -> bool {
    if ca.as_os_str().is_empty() || cb.as_os_str().is_empty() {
        return false;
    }
    if ca == cb || ca.starts_with(cb) || cb.starts_with(ca) {
        return true;
    }
    // Unicode case-folded prefix fallback for not-yet-created paths whose
    // casing differs beyond ASCII (exact `starts_with` is case-sensitive).
    // Skipped on Linux, where case-distinct directories are genuinely
    // different trees.
    if !cfg!(target_os = "linux") {
        fn is_folded_prefix(short: &[String], long: &[String]) -> bool {
            short.len() <= long.len() && short.iter().zip(long.iter()).all(|(a, b)| a == b)
        }
        let fa = folded_components(ca);
        let fb = folded_components(cb);
        if is_folded_prefix(&fa, &fb) || is_folded_prefix(&fb, &fa) {
            return true;
        }
    }
    truongsync_db::models::relative_normalized(ca, cb).is_some()
        || truongsync_db::models::relative_normalized(cb, ca).is_some()
}

fn same_volume_mount(source_root: &Path, dest_root: &Path) -> bool {
    truongsync_ingest::volumes::same_physical_disk_or_volume(source_root, dest_root)
}

type OverlappingProfileLocks = (
    HashMap<String, ProfileLockGuard>,
    HashMap<String, ProfileLockGuard>,
);

/// Acquires per-profile RAII locks for all Cloud and External profiles whose `local_root`
/// overlaps any target path being mutated by Import or Geotag, preventing concurrent syncs
/// from uploading un-geotagged files, reading `_exiftool_tmp`, or racing `intentional_updates`.
fn lock_overlapping_profiles(
    state: &AppState,
    app: &AppHandle,
    targets: &[PathBuf],
    action_label: &str,
    cancel: Option<&CancellationToken>,
) -> Result<OverlappingProfileLocks, String> {
    let mut cloud_profiles = state.db.list_cloud_profiles().map_err(map_err)?;
    cloud_profiles.sort_by(|a, b| a.id.cmp(&b.id));
    let mut ext_profiles = state.db.list_external_profiles().map_err(map_err)?;
    ext_profiles.sort_by(|a, b| a.id.cmp(&b.id));

    // Canonicalize each target ONCE (paths_overlap would re-canonicalize
    // per profile pair, stalling on slow volumes).
    let target_canons: Vec<PathBuf> = targets
        .iter()
        .filter(|t| !t.as_os_str().is_empty())
        .map(|t| canonical_or_norm(t))
        .collect();
    let overlaps_any = |root_canon: &Path| -> bool {
        target_canons
            .iter()
            .any(|tc| paths_overlap_canon(root_canon, tc))
    };

    // On any failure return, guards already taken drop at fn exit — if the
    // caller was cancelled, suppress their follow-ups first so the drops
    // cannot spawn passes the user just cancelled.
    let suppress_partials = |cloud: &HashMap<String, ProfileLockGuard>,
                             ext: &HashMap<String, ProfileLockGuard>| {
        if cancel.is_some_and(|t| t.is_cancelled()) {
            for g in cloud.values() {
                g.suppress_followup_on_cancel();
            }
            for g in ext.values() {
                g.suppress_followup_on_cancel();
            }
        }
    };

    let mut cloud_guards = HashMap::new();
    for p in cloud_profiles {
        let p_root = Path::new(p.local_root.trim());
        if !p.local_root.trim().is_empty() && overlaps_any(&canonical_or_norm(p_root)) {
            match state.try_lock_cloud_detailed(&p.id, Some(app.clone()), None) {
                Ok(g) => {
                    cloud_guards.insert(p.id, g);
                }
                Err(CloudLockBlocker::ProfileActive) => {
                    suppress_partials(&cloud_guards, &HashMap::new());
                    return Err(format!(
                        "Cannot {action_label} while Google Drive profile '{}' is actively syncing or verifying this folder.",
                        p.name
                    ));
                }
                Err(CloudLockBlocker::ConfBusy) => {
                    // Conf-only refusal: say so (no profile is syncing this
                    // folder; an rclone.conf operation is in flight).
                    suppress_partials(&cloud_guards, &HashMap::new());
                    return Err(format!(
                        "Cannot {action_label} while {} (Google Drive profile '{}').",
                        state.conf_block_reason(),
                        p.name
                    ));
                }
            }
        }
    }

    let mut ext_guards = HashMap::new();
    for p in ext_profiles {
        let p_root = Path::new(p.local_root.trim());
        // Lock when EITHER side overlaps: the local root being written, or
        // the resolved backup destination on the external drive (an import
        // into that tree must not race a running sync writing there).
        let local_hit = !p.local_root.trim().is_empty() && overlaps_any(&canonical_or_norm(p_root));
        let dest_hit = resolve_external_target(&p)
            .is_some_and(|(_, dest)| overlaps_any(&canonical_or_norm(&dest)));
        if local_hit || dest_hit {
            let Some(g) = state.try_lock_external(&p.id, Some(app.clone()), None) else {
                suppress_partials(&cloud_guards, &ext_guards);
                return Err(format!(
                    "Cannot {action_label} while external backup profile '{}' is actively syncing or verifying this folder.",
                    p.name
                ));
            };
            ext_guards.insert(p.id, g);
        }
    }

    Ok((cloud_guards, ext_guards))
}

fn map_err(err: anyhow::Error) -> String {
    format!("{err:#}")
}

/// Post-tag → pre-tag MD5 map for recognizing already-geotagged landings.
/// Load failures PROPAGATE (an empty map would silently disable
/// recognition and displace geotagged files into `_1` duplicates);
/// legacy spaced hashes are trimmed so they can match computed ones.
fn load_md5_post_to_pre(db: &DbHandle) -> Result<HashMap<String, String>, String> {
    let rows = db.list_intentional_updates().map_err(map_err)?;
    Ok(rows
        .into_iter()
        .map(|u| {
            (
                u.post_md5.trim().to_ascii_lowercase(),
                u.pre_md5.trim().to_ascii_lowercase(),
            )
        })
        .collect())
}

/// Planners/executors treat `None` and `Some(empty)` differently in places;
/// pass `None` for a genuinely empty map (executor parity).
fn md5_map_arg(map: &HashMap<String, String>) -> Option<&HashMap<String, String>> {
    if map.is_empty() {
        None
    } else {
        Some(map)
    }
}

#[tauri::command]
pub async fn get_bootstrap_info(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<BootstrapInfo, String> {
    // Hold the volume lock across the flag flip so a concurrent
    // single-instance setter cannot interleave (flag check + take are atomic).
    let initial_vol = {
        let mut slot = state.initial_import_volume.lock();
        state.bootstrapped.store(true, Ordering::SeqCst);
        slot.take()
    };
    let pending_vols: Vec<String> = state.pending_import_volumes.lock().drain(..).collect();
    let version = app.package_info().version.to_string();
    let data_dir = state.paths.data_dir.to_string_lossy().to_string();
    let on_battery = tokio::task::spawn_blocking(crate::power::on_battery)
        .await
        .unwrap_or_default();
    Ok(BootstrapInfo {
        version,
        platform: std::env::consts::OS.to_string(),
        data_dir,
        on_battery,
        initial_import_volume: initial_vol,
        pending_import_volumes: pending_vols,
    })
}

#[tauri::command]
pub async fn check_tools(state: State<'_, AppState>) -> Result<ToolsStatus, String> {
    let settings = state.db.load_settings().map_err(map_err)?;
    let rclone_conf = state.paths.rclone_config_path.clone();
    tokio::task::spawn_blocking(move || {
        let (exiftool, rclone) = std::thread::scope(|s| {
            let et_handle = s.spawn(|| check_exiftool(settings.exiftool_path_override.as_deref()));
            let rclone = check_rclone(settings.rclone_path_override.as_deref());
            let exiftool = et_handle.join().unwrap_or(ToolAvailability {
                available: false,
                bundled: false,
                path: None,
                version: None,
            });
            (exiftool, rclone)
        });
        let rclone_config_exists = rclone_conf.is_file();
        // A listing failure must not discard the probe results above.
        let (rclone_remotes, remotes_error) = match list_rclone_remotes(&rclone_conf) {
            Ok(v) => (v, None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };
        Ok(ToolsStatus {
            exiftool,
            rclone,
            rclone_config_exists,
            rclone_remotes,
            remotes_error,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Result<AppSettings, String> {
    state.db.load_settings().map_err(map_err)
}

/// Template is functionally blank when every `/`-separated segment is
/// whitespace-only (separators alone would land files in the root).
fn folder_template_is_blank(template: &str) -> bool {
    template.split(['/', '\\']).all(|s| s.trim().is_empty())
}

/// Date format is blank iff EVERYTHING it renders is whitespace, mirroring
/// the renderer (`format_date_pattern`): single-quoted spans emit their
/// content verbatim, so `'abc'` renders `abc` (not blank) and an unmatched
/// `'` renders a literal quote. Only quoted-empty/whitespace spans plus
/// whitespace outside quotes render blank.
fn date_format_renders_blank(format: &str) -> bool {
    let mut in_quote = false;
    let mut any_non_ws = false;
    for c in format.chars() {
        if c == '\'' {
            in_quote = !in_quote;
            continue;
        }
        if !c.is_whitespace() {
            any_non_ws = true;
        }
    }
    if in_quote {
        // Unterminated quote: the renderer emits the quote literally.
        any_non_ws = true;
    }
    !any_non_ws
}

/// Type-folder name is bad when empty, containing a separator, or made up
/// solely of dots/slashes/backslashes/whitespace (Unicode whitespace
/// included — interior tabs/NBSP must not slip past to a sanitizer that
/// maps them all to the same folder).
fn type_folder_is_bad(v: &str) -> bool {
    v.trim().is_empty()
        || v.contains('/')
        || v.contains('\\')
        || v.chars()
            .all(|c| c == '.' || c == '/' || c == '\\' || c.is_whitespace())
}

#[tauri::command]
pub fn save_settings(state: State<'_, AppState>, mut settings: AppSettings) -> Result<(), String> {
    if let Some(bw) = settings.bandwidth_limit_mbps {
        if !bw.is_finite() || !(0.0..=10_000.0).contains(&bw) {
            return Err("Bandwidth limit must be between 0 and 10000 Mbps.".into());
        }
        if bw == 0.0 {
            settings.bandwidth_limit_mbps = None;
        }
    }
    // Functional-blank checks (mirroring sanitized()): a template of only
    // separators, a date format that renders blank, or type folder names
    // of only dots/slashes/whitespace would land/co-mingle imports.
    if folder_template_is_blank(&settings.folder_template) {
        return Err("Folder template cannot be empty.".into());
    }
    if date_format_renders_blank(&settings.date_format) {
        return Err("Date format cannot be empty.".into());
    }
    if type_folder_is_bad(&settings.raw_folder_name)
        || type_folder_is_bad(&settings.jpeg_folder_name)
        || type_folder_is_bad(&settings.video_folder_name)
    {
        return Err(
            "RAW, JPEG, and Video subfolder names cannot be empty, dots-only, or contain path separators."
                .into(),
        );
    }
    if !(1..=16).contains(&settings.import_threads) {
        return Err("Parallel import threads must be between 1 and 16.".into());
    }
    if !(1..=3650).contains(&settings.stale_warning_days) {
        return Err("Freshness stale warning days must be between 1 and 3650.".into());
    }
    settings.watched_gpx_folder = settings
        .watched_gpx_folder
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    // Unquote Explorer-style quoted overrides BEFORE validation/storage:
    // resolvers already tolerate surrounding quotes, so save must too or a
    // pasted quoted path is rejected as a literal (nonexistent) file.
    fn unquote_override(s: String) -> String {
        let t = s.trim();
        if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
            t[1..t.len() - 1].trim().to_string()
        } else {
            t.to_string()
        }
    }
    settings.rclone_path_override = settings
        .rclone_path_override
        .map(unquote_override)
        .filter(|s| !s.is_empty());
    settings.exiftool_path_override = settings
        .exiftool_path_override
        .map(unquote_override)
        .filter(|s| !s.is_empty());
    settings.default_import_root = settings.default_import_root.trim().to_string();
    if !settings.default_import_root.is_empty()
        && !Path::new(&settings.default_import_root).is_absolute()
    {
        return Err("Default import root must be an absolute path (or empty for unset).".into());
    }
    // Reject invalid overrides at save time instead of silently falling back
    // to a different binary/folder than the user configured.
    for (label, val) in [
        ("Rclone path override", &settings.rclone_path_override),
        ("ExifTool path override", &settings.exiftool_path_override),
    ] {
        if let Some(v) = val {
            let p = Path::new(v);
            // The ExifTool resolver always rejects a `-k` file name (that
            // is ExifTool's own keep-open flag, never a binary): reject at
            // save time instead of accepting a config that can never run.
            if label.starts_with("ExifTool") && p.file_name().is_some_and(|n| n == "-k") {
                return Err("ExifTool path override must be the ExifTool binary, not '-k'.".into());
            }
            if !p.is_absolute() || !p.is_file() {
                return Err(format!(
                    "{label} must be an absolute path to an existing file: {v}"
                ));
            }
        }
    }
    if let Some(v) = &settings.watched_gpx_folder {
        let p = Path::new(v);
        if !p.is_absolute() || !p.is_dir() {
            return Err(format!(
                "GPS folder must be an absolute path to an existing folder: {v}"
            ));
        }
    }

    let _write_lock = state.settings_write_lock.lock();
    // The OS-auto-launch toggle owns its flag: restore it from the DB under
    // the lock so a whole-doc snapshot formed before a toggle cannot revert
    // it (the lock alone arrives too late for a stale client snapshot).
    // Propagate (never swallow): silently keeping the stale flag would
    // persist it over a corrupt blob this very save is meant to replace.
    let current = state.db.load_settings().map_err(map_err)?;
    settings.os_native_auto_launch = current.os_native_auto_launch;
    state.db.save_settings(&settings).map_err(map_err)
}

#[tauri::command]
pub fn set_os_native_auto_launch(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<String, String> {
    // Serialize against Save Settings: load-modify-save whole-document
    // under the same lock so a concurrent Save cannot clobber this flag
    // (or vice versa) with a stale snapshot.
    let _write_lock = state.settings_write_lock.lock();
    // Load first so a corrupt settings blob fails BEFORE the OS is mutated.
    let mut settings = state.db.load_settings().map_err(map_err)?;
    let previous = settings.os_native_auto_launch;
    let msg = match crate::auto_launch::set_os_native_auto_launch(enabled) {
        Ok(m) => m,
        Err(e) => {
            // The OS setter may have partially mutated state (e.g. Windows
            // registry writes before the failing step): attempt to restore
            // the previous OS state and surface a combined error if that
            // also fails, instead of diverging silently.
            match crate::auto_launch::set_os_native_auto_launch(previous) {
                Ok(_) => return Err(map_err(e)),
                Err(rb) => {
                    tracing::error!(error = %rb, "auto-launch rollback after OS setter failure also failed");
                    return Err(format!(
                        "OS auto-launch change failed ({e}); rollback also failed ({rb})."
                    ));
                }
            }
        }
    };
    settings.os_native_auto_launch = enabled;
    if let Err(e) = state.db.save_settings(&settings) {
        // Roll back the OS change so state does not diverge; surface a
        // rollback failure instead of discarding it.
        match crate::auto_launch::set_os_native_auto_launch(previous) {
            Ok(_) => return Err(map_err(e)),
            Err(rb) => {
                tracing::error!(error = %rb, "auto-launch rollback after settings save failure also failed");
                return Err(format!(
                    "Failed to save settings ({e}); OS auto-launch rollback also failed ({rb})."
                ));
            }
        }
    }
    Ok(msg)
}

#[tauri::command]
pub async fn list_volumes() -> Result<Vec<DetectedVolume>, String> {
    tokio::task::spawn_blocking(list_mounted_volumes)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn eject_volume_cmd(
    state: State<'_, AppState>,
    mount_path: String,
) -> Result<(), String> {
    let mount = PathBuf::from(mount_path.trim());
    if state.is_quiescing()
        || state.is_import_running()
        || state.is_geotag_running()
        || state.overlaps_active_write_root(&mount)
    {
        return Err("Cannot eject while an import, geotag, or sync job is modifying files.".into());
    }
    // Refuse while any locked profile uses this mount — local root OR
    // resolved external backup destination. List failures propagate:
    // swallowing them would eject blind.
    let mut locked_roots: Vec<PathBuf> = state
        .db
        .list_cloud_profiles()
        .map_err(map_err)?
        .into_iter()
        .filter(|p| state.is_cloud_locked(&p.id))
        .map(|p| PathBuf::from(p.local_root.trim()))
        .collect();
    for p in state.db.list_external_profiles().map_err(map_err)? {
        if state.is_external_locked(&p.id) {
            locked_roots.push(PathBuf::from(p.local_root.trim()));
            if let Some((_, dest)) = resolve_external_target(&p) {
                locked_roots.push(dest);
            }
        }
    }
    if locked_roots.iter().any(|r| paths_overlap(r, &mount)) {
        return Err("Cannot eject while a backup sync is using this volume.".into());
    }
    // Atomically claim the mount across the eject: a sync/import/geotag
    // starting between the checks above and the OS eject call must fail
    // its own write-root registration instead of racing the unmount.
    let Some(_mount_claim) = state.try_register_write_roots(std::slice::from_ref(&mount)) else {
        return Err("Cannot eject while a job is modifying files on this volume.".into());
    };
    tokio::task::spawn_blocking(move || eject_volume(&mount))
        .await
        .map_err(|e| e.to_string())?
        .map_err(map_err)
}

#[tauri::command]
pub fn list_year_categories(
    state: State<'_, AppState>,
    base_root: String,
    year: i32,
    create_if_missing: bool,
) -> Result<Vec<String>, String> {
    let root_trim = base_root.trim();
    if root_trim.is_empty() || !Path::new(root_trim).is_absolute() {
        return Err("Base library root must be an absolute directory path.".into());
    }
    if !(1970..=2100).contains(&year) {
        return Err("Year must be between 1970 and 2100.".into());
    }
    if create_if_missing {
        truongsync_ingest::volumes::disk_free_bytes(Path::new(root_trim)).map_err(map_err)?;
    }
    // Containment: a symlink/junction at {root}/{year} (incl. a broken one)
    // must not redirect listing/creation outside the supplied root.
    {
        let canon_root = canonical_or_norm(Path::new(root_trim));
        let year_dir = Path::new(root_trim).join(format!("{year:04}"));
        if !canonical_or_norm(&year_dir).starts_with(&canon_root) {
            return Err("Year folder would be accessed outside the library root.".into());
        }
    }
    let settings = state.db.load_settings().map_err(map_err)?;
    list_or_init_year_categories(
        Path::new(root_trim),
        year,
        &settings.default_categories,
        create_if_missing,
    )
    .map_err(map_err)
}

#[tauri::command]
pub fn create_category_folder(
    base_root: String,
    year: i32,
    category: String,
) -> Result<String, String> {
    let root_trim = base_root.trim();
    if root_trim.is_empty() || !Path::new(root_trim).is_absolute() {
        return Err("Base library root must be an absolute directory path.".into());
    }
    if !(1970..=2100).contains(&year) {
        return Err("Year must be between 1970 and 2100.".into());
    }
    truongsync_ingest::volumes::disk_free_bytes(Path::new(root_trim)).map_err(map_err)?;
    let clean = sanitize_segment(&category);
    let target = Path::new(root_trim).join(format!("{year:04}")).join(&clean);
    // Containment: a planted symlink at year/category level must not redirect
    // creation outside the supplied root.
    let canon_root = canonical_or_norm(Path::new(root_trim));
    let canon_target = canonical_or_norm(&target);
    if !canon_target.starts_with(&canon_root) {
        return Err("Category folder would be created outside the library root.".into());
    }
    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
    Ok(clean)
}

#[tauri::command]
pub fn list_import_presets(state: State<'_, AppState>) -> Result<Vec<ImportPreset>, String> {
    state.db.list_import_presets().map_err(map_err)
}

#[tauri::command]
pub fn save_import_preset(
    state: State<'_, AppState>,
    mut preset: ImportPreset,
) -> Result<String, String> {
    preset.id = preset.id.trim().to_string();
    preset.name = preset.name.trim().to_string();
    preset.root_path = preset.root_path.trim().to_string();
    preset.folder_template = preset.folder_template.trim().to_string();
    preset.date_format = preset.date_format.trim().to_string();
    preset.raw_folder = preset.raw_folder.trim().to_string();
    preset.jpeg_folder = preset.jpeg_folder.trim().to_string();
    preset.video_folder = preset.video_folder.trim().to_string();
    // Normalize categories: trim, drop empties, dedupe (order-preserving) —
    // verbatim storage surfaced blank/duplicate category entries in the UI.
    {
        let mut seen = std::collections::HashSet::new();
        preset.default_categories.retain(|c| {
            let t = c.trim();
            !t.is_empty() && seen.insert(t.to_string())
        });
        for c in preset.default_categories.iter_mut() {
            *c = c.trim().to_string();
        }
    }
    if preset.name.is_empty() {
        return Err("Preset name cannot be empty.".into());
    }
    // save_settings parity (R5-06): functionally-blank naming and relative
    // roots were accepted here and only failed later (root landing /
    // co-mingled types / every import rejected) — reject at save time.
    if !preset.root_path.is_empty() && !Path::new(&preset.root_path).is_absolute() {
        return Err("Preset root path must be an absolute path (or empty for unset).".into());
    }
    if folder_template_is_blank(&preset.folder_template) {
        return Err("Preset folder template cannot be empty.".into());
    }
    if date_format_renders_blank(&preset.date_format) {
        return Err("Preset date format cannot be empty.".into());
    }
    if type_folder_is_bad(&preset.raw_folder)
        || type_folder_is_bad(&preset.jpeg_folder)
        || type_folder_is_bad(&preset.video_folder)
    {
        return Err(
            "Preset RAW, JPEG, and Video subfolder names cannot be empty, dots-only, or contain path separators."
                .into(),
        );
    }
    // Return the effective id: an empty id generates a fresh UUID in the DB,
    // and the caller must learn it or a re-save duplicates the preset.
    state.db.upsert_import_preset(&preset).map_err(map_err)
}

#[tauri::command]
pub fn delete_import_preset(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("Preset id is required.".into());
    }
    state.db.delete_import_preset(id).map_err(map_err)
}

#[tauri::command]
pub async fn scan_card(
    state: State<'_, AppState>,
    source_root: String,
) -> Result<CardScanResult, String> {
    // Cancel any previous in-flight card scan and register this one under a
    // SINGLE lock hold: separate cancel-then-register steps let two
    // concurrent scans both pass the cancel step before either registers.
    let cancel_reg = {
        let mut guard = state.active_cancels.lock();
        if state.is_quiescing() {
            return Err("TruongSync is updating or shutting down.".into());
        }
        for (id, tok) in guard.iter() {
            if id.starts_with("card-scan#") {
                tok.cancel();
            }
        }
        let seq = CANCEL_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("card-scan#{seq}");
        let token = CancellationToken::new();
        guard.insert(id.clone(), token.clone());
        CancelRegistration {
            map: Arc::clone(&state.active_cancels),
            id,
            token,
        }
    };
    let cancel = cancel_reg.token.clone();
    let db = state.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let settings = db.load_settings()?;
        let _sleep_guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        scan_media_source_cancellable(Path::new(&source_root), &settings, &cancel)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err);
    // A successor scan cancels this token; if the cancel landed after the
    // scan's last internal check, still report cancelled (never stale Ok).
    if cancel_reg.token.is_cancelled() {
        return Err("Card scan cancelled.".into());
    }
    drop(cancel_reg);
    res
}

#[tauri::command]
pub async fn preflight_import(
    scan: CardScanResult,
    dest_root: String,
    is_move: bool,
) -> Result<PreflightReport, String> {
    // Standalone preview must never write probe files into a frontend-supplied
    // directory; the real pipeline uses the probing variant internally.
    tokio::task::spawn_blocking(move || {
        run_preflight_checks_no_probe(&scan, Path::new(&dest_root), is_move)
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn preview_import_plan(
    state: State<'_, AppState>,
    scan: CardScanResult,
    dest_root: String,
    folder_template: String,
    date_format: String,
    raw_folder: String,
    jpeg_folder: String,
    video_folder: String,
    assignments: Vec<ShootAssignment>,
    convert_coolpix_raw_to_dng: Option<bool>,
) -> Result<Vec<ImportPlanItem>, String> {
    // Load the same MD5 map the pipeline passes, so preview destinations
    // match the actual run for already-geotagged landings.
    let md5_post_to_pre = load_md5_post_to_pre(&state.db)?;
    tokio::task::spawn_blocking(move || {
        build_import_plan_with_options_and_map(
            &scan,
            Path::new(&dest_root),
            &folder_template,
            &date_format,
            &raw_folder,
            &jpeg_folder,
            &video_folder,
            &assignments,
            convert_coolpix_raw_to_dng.unwrap_or(true),
            md5_map_arg(&md5_post_to_pre),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err)
}

#[tauri::command]
pub fn cancel_active_job(state: State<'_, AppState>, job_id: Option<String>) -> bool {
    // When a specific `job_id` is targeted, ONLY cancel that exact job (never fall through to
    // `cancel_all_active()`, which could abort unrelated concurrent jobs if `job_id` just finished).
    if let Some(id) = job_id {
        let id = id.trim().to_string();
        if id.is_empty() {
            return false;
        }
        if id == "card-scan" {
            return state.cancel_by_prefix("card-scan#");
        }
        // Fall back to prefix matching so fallback ids like `bg-cloud:{pid}`
        // (registered as `bg-cloud:{pid}#{seq}`) still cancel their job.
        return state.cancel_by_id(&id) || state.cancel_by_prefix(&format!("{id}#"));
    }
    state.cancel_all_active()
}

#[tauri::command]
pub fn cancel_oauth(state: State<'_, AppState>) -> bool {
    state.cancel_by_prefix("oauth#")
}

/// (matched, already_tagged, out_of_range, skipped_video, no_timestamp)
type GeotagPlanCounts = (usize, usize, usize, usize, usize);

#[tauri::command]
pub async fn run_import_pipeline(
    app: AppHandle,
    state: State<'_, AppState>,
    req: ImportPipelineRequest,
) -> Result<PipelineSummary, String> {
    let Some(cancel_reg) = state.try_register_cancel("import-pipeline") else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let Some(_import_guard) = state.try_lock_import() else {
        return Err("An SD card import pipeline is already running.".into());
    };
    if state.is_geotag_running() {
        return Err(
            "Cannot start an SD card import while an EXIF GPS geotag batch is running.".into(),
        );
    }
    // Claim phase on a blocking thread: settings load, write-root
    // registration (canonicalizes candidate + active roots, with sleep
    // retries), and per-profile locking (canonicalization + volume
    // enumeration) are all filesystem IO that must never stall a Tokio
    // worker on a hung USB/NAS path. The already-registered cancel token
    // is checked on both sides of the hop.
    let claim_app = app.clone();
    let claim_cancel = cancel_reg.token.clone();
    let claim_dest = req.dest_root.trim().to_string();
    let claim_source = req.source_root.trim().to_string();
    let claim = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let claim_state = claim_app.state::<AppState>();
        let settings = claim_state.db.load_settings().map_err(map_err)?;
        let dest_target = PathBuf::from(claim_dest);
        // Register the SOURCE root too: eject claims its mount via
        // try_register_write_roots, which must fail while we read the card.
        let source_target = PathBuf::from(claim_source);
        // Atomic claim: an eject winning the mount first must refuse the import
        // (advisory check-then-register left a TOCTOU window).
        let Some(write_roots_guard) =
            claim_state.try_register_write_roots(&[dest_target.clone(), source_target])
        else {
            return Err(
                "Cannot import while another job is modifying the source or destination folder (or the card is being ejected)."
                    .into(),
            );
        };
        let (cloud_locks, ext_locks) = lock_overlapping_profiles(
            &claim_state,
            &claim_app,
            &[dest_target],
            "start SD card import",
            Some(&claim_cancel),
        )?;
        Ok((settings, write_roots_guard, cloud_locks, ext_locks))
    })
    .await
    .map_err(|e| e.to_string())??;
    if cancel_reg.token.is_cancelled() {
        return Err("Import cancelled.".into());
    }
    let (settings, _write_roots_guard, held_cloud_locks, held_ext_locks) = claim;

    let db = state.db.clone();
    let paths = state.paths.clone();
    let cancel = cancel_reg.token.clone();

    let shared_job_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let shared_job_id_inner = Arc::clone(&shared_job_id);
    // Pipeline accounting snapshot for the panic arm: counts + stage_errors
    // + active sync profile, updated as stages complete (the unwound stack
    // would otherwise lose finished-stage accounting entirely).
    #[derive(Default)]
    struct PipeAcct {
        moved: i64,
        skipped: i64,
        failed: i64,
        bytes: i64,
        stage_errors: usize,
        active: Option<(LockKind, String)>,
        /// Whether the active stage consumed a queued normal-sync
        /// follow-up (panic arm requeues it; the entry is already gone).
        active_had_pending: bool,
        /// Pending counts captured at stage start: panic-arm freshness
        /// fallback when the re-read misses.
        active_pending_snap: Option<(i64, i64, i64)>,
    }
    let pipe_acct: Arc<Mutex<PipeAcct>> = Arc::new(Mutex::new(PipeAcct::default()));
    let pipe_acct_inner = Arc::clone(&pipe_acct);
    let res = tokio::task::spawn_blocking(move || {
        let shared_job_id = shared_job_id_inner;
        let pipe_acct = pipe_acct_inner;
        // Declared BEFORE retained_locks so it drops AFTER them (reverse
        // declaration order): the eject claim must outlive guard drops.
        let mut eject_claim: Option<WriteRootsGuard> = None;
        // Shadow the held locks into BODY locals (declared after eject_claim,
        // before retained_locks): closure-env captures would drop AFTER
        // eject_claim, defeating the outlive guarantee. Reverse-order drop:
        // retained → held → eject_claim.
        let mut held_cloud_locks = held_cloud_locks;
        let mut held_ext_locks = held_ext_locks;
        let mut retained_locks: Vec<ProfileLockGuard> = Vec::new();
        // catch_unwind around the whole body: a panic after create_job must
        // finish the job row and suppress held follow-ups BEFORE their
        // guards drop (drop would otherwise spawn follow-ups on a partial
        // tree and strand the job as running).
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> anyhow::Result<PipelineSummary> {
        let _write_roots_guard = Some(_write_roots_guard);
        let _sleep_guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);

        // Create the job + exact-cancel registration + indeterminate progress
        // BEFORE scanning so prep is visible, cancellable by id, and recorded.
        if cancel.is_cancelled() {
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
            anyhow::bail!("Import cancelled.");
        }
        let shoot_title = req
            .assignments
            .iter()
            .map(|a| a.shoot_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let job_id = db.create_job("pipeline", &format!("Import: {shoot_title}"), 0, 0)?;
        *shared_job_id.lock() = Some(job_id.clone());
        let _exact_cancel = app
            .try_state::<AppState>()
            .map(|st| st.register_cancel_exact(job_id.clone(), cancel.clone()));
        let _ = app.emit(
            "job-progress",
            JobProgressEvent {
                job_id: job_id.clone(),
                job_kind: "pipeline".into(),
                stage: "import".into(),
                message: "Scanning card…".into(),
                files_done: 0,
                files_total: 0,
                bytes_done: 0,
                bytes_total: 0,
                speed_bps: 0,
            },
        );

        // Post-tag → pre-tag MD5 map loaded BEFORE planning so the planner's
        // seeding recognizes already-geotagged landings as identical instead
        // of displacing them with suffixes (executor reuses the same map).
        let md5_post_to_pre: HashMap<String, String> =
            load_md5_post_to_pre(&db).map_err(anyhow::Error::msg)?;
        let prep: anyhow::Result<Vec<ImportPlanItem>> = (|| {
            let scan = scan_media_source_cancellable(Path::new(&req.source_root), &settings, &cancel)?;
            if cancel.is_cancelled() {
                anyhow::bail!("Import cancelled.");
            }
            // Real pipeline token (not a fresh dummy): plan seeding hashes
            // and Coolpix conversions poll it, so Cancel stays responsive
            // during multi-minute prep on slow cards.
            let plan = build_import_plan_with_options_and_map_cancellable(
                &scan,
                Path::new(&req.dest_root),
                &req.folder_template,
                &req.date_format,
                &req.raw_folder,
                &req.jpeg_folder,
                &req.video_folder,
                &req.assignments,
                req.convert_coolpix_raw_to_dng,
                md5_map_arg(&md5_post_to_pre),
                &cancel,
            )?;
            if cancel.is_cancelled() {
                anyhow::bail!("Import cancelled.");
            }
            // Plan-based space accounting (selected dates only, conversion-aware).
            let preflight = run_preflight_checks_for_plan_cancellable(
                &scan,
                &plan,
                Path::new(&req.dest_root),
                req.is_move,
                &cancel,
            );
            if !preflight.blockers.is_empty() {
                anyhow::bail!("Pre-flight blocked: {}", preflight.blockers.join(" | "));
            }
            Ok(plan)
        })();
        let plan = match prep {
            Ok(p) => p,
            Err(e) => {
                // Suppress follow-ups only on cancellation: a prep failure
                // (read-only scan/plan) leaves the destination untouched, so
                // queued syncs remain safe to run.
                if cancel.is_cancelled() {
                    for g in held_cloud_locks.values() {
                        g.suppress_followup_on_cancel();
                    }
                    for g in held_ext_locks.values() {
                        g.suppress_followup_on_cancel();
                    }
                }
                let st = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                // Cancelled prep attempted zero files: files_failed=0,
                // matching the post-preflight cancel arms (timing must not
                // change the recorded counts for the same pre-execution state).
                let failed = if st == "cancelled" { 0 } else { 1 };
                finish_job_bounded(&db, &job_id, st, 0, 0, failed, 0, None, Some(&e.to_string()));
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                return Err(e);
            }
        };
        // Re-check cancellation after preflight (it can take a while on
        // slow volumes): never create destination dirs for a cancelled run.
        if cancel.is_cancelled() {
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
            if let Err(fe) = db.finish_job(
                &job_id,
                "cancelled",
                0,
                0,
                0,
                0,
                None,
                Some("Import cancelled."),
            ) {
                tracing::error!(error = %fe, "pipeline: finish_job after preflight cancel failed");
            }
            let _ = app.emit("jobs-updated", Some(job_id.clone()));
            anyhow::bail!("Import cancelled.");
        }
        let bytes_total: u64 = plan
            .iter()
            .fold(0u64, |acc, p| acc.saturating_add(p.size_bytes));
        if let Err(e) = db.update_job_totals(&job_id, plan.len() as i64, bytes_total as i64) {
            tracing::error!(error = %e, "pipeline: update_job_totals failed");
        }
        let _ = app.emit(
            "job-progress",
            JobProgressEvent {
                job_id: job_id.clone(),
                job_kind: "pipeline".into(),
                stage: "import".into(),
                message: format!("Importing 0 / {} files…", plan.len()),
                files_done: 0,
                files_total: plan.len(),
                bytes_done: 0,
                bytes_total,
                speed_bps: 0,
            },
        );

        // (md5_post_to_pre loaded before planning above; executor reuses it
        // so Copy-mode re-imports recognize geotagged destinations.)
        if cancel.is_cancelled() {
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
            if let Err(fe) = db.finish_job(
                &job_id,
                "cancelled",
                0,
                0,
                0,
                0,
                None,
                Some("Import cancelled."),
            ) {
                tracing::error!(error = %fe, "pipeline: finish_job after MD5-load cancel failed");
            }
            let _ = app.emit("jobs-updated", Some(job_id.clone()));
            anyhow::bail!("Import cancelled.");
        }
        let app_prog = app.clone();
        let jid_prog = job_id.clone();
        // Snapshot live transfer progress into the panic accounting on
        // every callback: a mid-execute worker panic unwinds `execute`
        // and would otherwise rewrite partial progress as 0/0/1/0.
        let pipe_acct_prog = Arc::clone(&pipe_acct);
        let import_res = match execute_import_plan_with_md5_map(
            &plan,
            req.is_move,
            settings.import_threads,
            settings.deep_verify_move,
            &cancel,
            move |p| {
                {
                    let mut acct = pipe_acct_prog.lock();
                    acct.moved = p.files_done as i64;
                    acct.bytes = p.bytes_done as i64;
                }
                let _ = app_prog.emit(
                    "job-progress",
                    JobProgressEvent {
                        job_id: jid_prog.clone(),
                        job_kind: "pipeline".into(),
                        stage: "import".into(),
                        message: format!("Importing {} / {} files…", p.files_done, p.files_total),
                        files_done: p.files_done,
                        files_total: p.files_total,
                        bytes_done: p.bytes_done,
                        bytes_total: p.bytes_total,
                        speed_bps: p.speed_bps,
                    },
                );
            },
            if md5_post_to_pre.is_empty() {
                None
            } else {
                Some(&md5_post_to_pre)
            },
        ) {
            Ok(r) => r,
            Err(e) => {
                if cancel.is_cancelled() {
                    for g in held_cloud_locks.values() {
                        g.suppress_followup_on_cancel();
                    }
                    for g in held_ext_locks.values() {
                        g.suppress_followup_on_cancel();
                    }
                }
                let st = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                finish_job_bounded(&db, &job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                return Err(e);
            }
        };

        {
            let mut acct = pipe_acct.lock();
            acct.moved = import_res.files_moved as i64;
            acct.skipped = import_res.files_skipped as i64;
            acct.failed = import_res.files_failed as i64;
            acct.bytes = import_res.bytes_transferred as i64;
        }
        for (src, msg) in &import_res.failures {
            let _ = db.add_job_item(&job_id, "import", src, None, "failed", 0, Some(msg));
        }
        for (src, msg) in &import_res.warnings {
            let _ = db.add_job_item(&job_id, "import", src, None, "warning", 0, Some(msg));
        }

        // Notify the UI immediately once SD card transfer finishes if post-import stages will run,
        // so the user knows the SD card transfer is complete before Cloud/External sync starts.
        let has_post_stages = !cancel.is_cancelled()
            && import_res.files_failed == 0
            && ((req.geotag_enabled
                && !req.gpx_files.is_empty()
                && !import_res.dest_photo_paths.is_empty())
                || !req.cloud_profile_ids.is_empty()
                || !req.external_profile_ids.is_empty());
        if has_post_stages {
            let next_stage = if req.geotag_enabled
                && !req.gpx_files.is_empty()
                && !import_res.dest_photo_paths.is_empty()
            {
                "GPS tagging"
            } else if !req.cloud_profile_ids.is_empty() {
                "Cloud Backup"
            } else {
                "External Drive Backup"
            };
            let _ = app.emit(
                "import-stage-complete",
                serde_json::json!({
                    "files_transferred": import_res.files_moved,
                    "files_skipped": import_res.files_skipped,
                    "is_move": req.is_move,
                    "next_stage": next_stage,
                }),
            );
        }

        let mut notes = Vec::new();
        if !import_res.warnings.is_empty() {
            notes.push(format!(
                "{} file(s) imported with warnings (e.g. degraded Coolpix conversion).",
                import_res.warnings.len()
            ));
        }
        let mut stage_errors = 0usize;
        let mut geotag_res: Option<GeotagExecutionResult> = None;

        // Stage 2: Inline EXIF GPS Geotagging (Photos only, BEFORE Google Drive / External sync!)
        let mut geotag_failed = false;
        if req.geotag_enabled
            && !req.gpx_files.is_empty()
            && !import_res.dest_photo_paths.is_empty()
            && import_res.files_failed == 0
            && !cancel.is_cancelled()
        {
            let _ = app.emit(
                "job-progress",
                JobProgressEvent {
                    job_id: job_id.clone(),
                    job_kind: "pipeline".into(),
                    stage: "geotag".into(),
                    message: "Matching photos to GPX track…".into(),
                    files_done: 0,
                    files_total: 0,
                    bytes_done: bytes_total,
                    bytes_total,
                    speed_bps: 0,
                },
            );
            let db_hook = db.clone();
            let hook_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let hook_failures_inner = Arc::clone(&hook_failures);
            let hook_error: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
            let hook_error_inner = Arc::clone(&hook_error);
            let plan_counts: Arc<Mutex<Option<GeotagPlanCounts>>> = Arc::new(Mutex::new(None));
            let plan_counts_inner = Arc::clone(&plan_counts);
            let plan_warnings: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let plan_warnings_inner = Arc::clone(&plan_warnings);
            let geotag_cancel = cancel.clone();
            match load_gpx_files_cancellable(&req.gpx_files, &geotag_cancel).and_then(|gpx| {
                let gt_plan = build_geotag_plan_cancellable(
                    &import_res.dest_photo_paths,
                    &gpx,
                    req.clock_offset_secs,
                    req.max_gap_secs,
                    req.overwrite_existing_gps,
                    &settings,
                    &geotag_cancel,
                )?;
                *plan_counts_inner.lock() = Some((
                    gt_plan.matched_count,
                    gt_plan.already_tagged_count,
                    gt_plan.out_of_range_count,
                    gt_plan.skipped_video_count,
                    gt_plan.no_timestamp_count,
                ));
                *plan_warnings_inner.lock() = gt_plan.warnings.clone();
                // Denominator = matched count (worker only writes matched
                // items), not every destination photo path.
                let _ = app.emit(
                    "job-progress",
                    JobProgressEvent {
                        job_id: job_id.clone(),
                        job_kind: "pipeline".into(),
                        stage: "geotag".into(),
                        message: format!("Geotagging {} photo(s)…", gt_plan.matched_count),
                        files_done: 0,
                        files_total: gt_plan.matched_count,
                        bytes_done: bytes_total,
                        bytes_total,
                        speed_bps: 0,
                    },
                );
                let app_g = app.clone();
                let jid_g = job_id.clone();
                write_geotags_batch_with_hook(
                    &gt_plan.items,
                    settings.exiftool_path_override.as_deref(),
                    settings.bump_mtime_on_backfill,
                    &cancel,
                    // EVERY tagged file needs a pre-MD5 so the hook records
                    // its intentional update — restricting to pre-existing
                    // duplicates left fresh landings unrecognized on
                    // Copy-mode re-import (unbounded `_1` duplicates).
                    move |_| true,
                    move |done, total, name| {
                        let _ = app_g.emit(
                            "job-progress",
                            JobProgressEvent {
                                job_id: jid_g.clone(),
                                job_kind: "pipeline".into(),
                                stage: "geotag".into(),
                                message: format!("Geotagging {name} ({done}/{total})…"),
                                files_done: done,
                                files_total: total,
                                bytes_done: bytes_total,
                                bytes_total,
                                speed_bps: 0,
                            },
                        );
                    },
                    move |rec| {
                        // Record intentional updates for EVERY tagged file (not
                        // just pre-existing duplicates): Copy-mode re-imports
                        // recognize tagged destinations via this post→pre map
                        // instead of duplicating them untagged every run.
                        if let Err(e) = db_hook.record_intentional_update(
                            &rec.path,
                            &rec.pre_md5,
                            &rec.post_md5,
                            "gps_backfill",
                        ) {
                            hook_failures_inner.fetch_add(1, Ordering::Relaxed);
                            hook_error_inner
                                .lock()
                                .push((rec.path.clone(), e.to_string()));
                        }
                    },
                )
            }) {
                Ok(mut g) => {
                    let hook_errs = hook_failures.load(Ordering::Relaxed);
                    // Fold hook (intentional-update recording) failures into
                    // the headline failed count so summary/store agree.
                    g.failed_count += hook_errs;
                    if !g.cancelled && g.failed_count > 0 {
                        geotag_failed = true;
                        stage_errors += g.failed_count;
                    }
                    let counts = *plan_counts.lock();
                    let breakdown = match counts {
                        Some((m, a, o, v, n)) => format!(
                            " matched={m} already-tagged={a} outside-track={o} videos={v} no-timestamp={n};"
                        ),
                        None => String::new(),
                    };
                    let warns = plan_warnings.lock().clone();
                    let warn_suffix = if warns.is_empty() {
                        String::new()
                    } else {
                        format!(" Warnings: {}", warns.join("; "))
                    };
                    if g.cancelled || cancel.is_cancelled() {
                        notes.push(format!(
                            "Geotagging cancelled after {} photo(s) ({} skipped, {} failed).{breakdown}{warn_suffix}",
                            g.tagged_count, g.skipped_count, g.failed_count
                        ));
                    } else {
                        notes.push(format!(
                            "Geotagged {} photo(s) ({} skipped, {} failed).{breakdown}{warn_suffix}",
                            g.tagged_count, g.skipped_count, g.failed_count
                        ));
                    }
                    if hook_errs > 0 {
                        // Per-file job items (not just count+last error) so
                        // Run Details failed rows match the failed count.
                        let hook_list = hook_error.lock().clone();
                        for (p, msg) in &hook_list {
                            let _ = db.add_job_item(
                                &job_id,
                                "geotag",
                                p,
                                None,
                                "failed",
                                0,
                                Some(&format!("GPS backfill record failed: {msg}")),
                            );
                        }
                        if let Some((_, he)) = hook_list.last() {
                            notes.push(format!(
                                "Failed to record {hook_errs} GPS backfill update(s): {he}"
                            ));
                        }
                    }
                    for (p, msg) in &g.failures {
                        let _ = db.add_job_item(
                            &job_id,
                            "geotag",
                            p,
                            None,
                            "failed",
                            0,
                            Some(msg),
                        );
                    }
                    geotag_res = Some(g);
                }
                Err(e) => {
                    if cancel.is_cancelled() {
                        notes.push(format!("Geotagging cancelled: {e}"));
                    } else {
                        geotag_failed = true;
                        stage_errors += 1;
                        notes.push(format!("Geotag stage failed: {e}"));
                    }
                }
            }
        } else if req.geotag_enabled && cancel.is_cancelled() {
            notes.push("Geotagging skipped: import cancelled.".into());
        } else if req.geotag_enabled
            && req.gpx_files.is_empty()
            && !cancel.is_cancelled()
        {
            notes.push("Geotag skipped: no GPX track attached.".into());
        } else if req.geotag_enabled
            && !req.gpx_files.is_empty()
            && import_res.dest_photo_paths.is_empty()
            && !cancel.is_cancelled()
        {
            notes.push("Geotag skipped: no photos were imported.".into());
        } else if req.geotag_enabled
            && import_res.files_failed > 0
            && !cancel.is_cancelled()
        {
            notes.push(
                "Geotag skipped because one or more SD transfers failed; tagging would mutate destinations whose sources were not safely copied."
                    .into(),
            );
        }

        pipe_acct.lock().stage_errors = stage_errors;

        // Stages 1 & 2 (local file writes & in-place ExifTool geotagging) are finished:
        // release the active write-roots registration before Stage 3/4 syncs begin.
        drop(_write_roots_guard);

        // Keep ALL held overlapping-profile guards until after Stage 3/4 finish:
        // releasing non-selected guards here would let a queued sync for a
        // non-selected overlapping profile race the selected profiles' syncs
        // on the same tree. Suppression on failure/cancel happens at the end.
        if cancel.is_cancelled() {
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
            held_cloud_locks.clear();
            held_ext_locks.clear();
        }

        // Locks actually used by Stage 3/4 iterations are retained here and
        // dropped with the rest at pipeline end, so a queued follow-up for a
        // selected profile cannot start mid-pipeline and race later stages.
        // retained_locks is declared in the outer closure frame (panic path).
        let mut followup_queued = false;

        // Stage 3: Google Drive Sync (reuses held overlapping lock or acquires per-profile RAII lock!)
        let mut cloud_synced = 0usize;
        // Not-clean cloud outcomes (missing remote root / cross-path
        // duplicates with zero failures): feeds job status + the eject
        // gate without inflating files_failed.
        let mut needs_review = false;
        if import_res.files_failed == 0 && !geotag_failed && !cancel.is_cancelled() {
            if let Some(st) = app.try_state::<AppState>() {
                for pid in &req.cloud_profile_ids {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let lock = match held_cloud_locks.remove(pid) {
                        Some(existing) => existing,
                        None => match st.try_lock_cloud(
                            pid,
                            Some(app.clone()),
                            FollowupSpec::from_sync(true, false),
                        ) {
                            Some(g) => g,
                            None => {
                                followup_queued = true;
                                notes.push(
                                    "Google Drive sync for profile already running; queued automatic follow-up pass."
                                        .to_string(),
                                );
                                continue;
                            }
                        },
                    };
                    // Retain IMMEDIATELY: a panic in load/sync below must not
                    // drop this loop-local guard (its Drop would spawn a
                    // follow-up racing the panic arm's suppression).
                    retained_locks.push(lock);
                    let lock = retained_locks.last_mut().unwrap();
                    let profile_res = db.get_cloud_profile(pid);
                    if let Ok(Some(profile)) = &profile_res {
                        let had_pending = lock.clear_pending_normal_sync();
                        // Write-root claim for the inline stage (the import
                        // roots were dropped above): a distinct overlapping
                        // profile must not sync the same tree concurrently.
                        let _stage_roots =
                            match st.try_register_write_roots(&[PathBuf::from(
                                profile.local_root.trim(),
                            )]) {
                                Some(g) => g,
                                None => {
                                    // Unconditional requeue (bg parity): the
                                    // note promises a queued follow-up pass;
                                    // gating on had_pending lost it in the
                                    // common fresh-lock case while the job
                                    // still reported succeeded.
                                    if !cancel.is_cancelled() {
                                        lock.requeue_normal_sync();
                                    }
                                    followup_queued = true;
                                    notes.push(format!(
                                        "Google Drive '{}' sync deferred: another job is modifying the same folder; queued automatic follow-up pass.",
                                        profile.name
                                    ));
                                    {
                                        let mut acct = pipe_acct.lock();
                                        acct.active = None;
                                        acct.active_had_pending = false;
                                        acct.active_pending_snap = None;
                                    }
                                    continue;
                                }
                            };
                        {
                            let mut acct = pipe_acct.lock();
                            acct.active = Some((LockKind::Cloud, profile.id.clone()));
                            acct.active_had_pending = had_pending;
                            acct.active_pending_snap = Some((
                                profile.pending_upload_count,
                                profile.pending_download_count,
                                profile.pending_bytes,
                            ));
                        }
                        let _ = app.emit(
                            "job-progress",
                            JobProgressEvent {
                                job_id: job_id.clone(),
                                job_kind: "pipeline".into(),
                                stage: "cloud".into(),
                                message: format!("Syncing Google Drive '{}'…", profile.name),
                                files_done: 0,
                                files_total: 0,
                                bytes_done: 0,
                                bytes_total: 0,
                                speed_bps: 0,
                            },
                        );
                        let app_c = app.clone();
                        let jid_c = job_id.clone();
                        match sync_cloud_profile_with_progress(
                            profile,
                            &db,
                            &settings,
                            &paths.rclone_config_path,
                            false,
                            &cancel,
                            move |u| {
                                let _ = app_c.emit(
                                    "job-progress",
                                    JobProgressEvent {
                                        job_id: jid_c.clone(),
                                        job_kind: "pipeline".into(),
                                        stage: "cloud".into(),
                                        message: u.message,
                                        files_done: u.files_done,
                                        files_total: u.files_total,
                                        bytes_done: u.bytes_done,
                                        bytes_total: u.bytes_total,
                                        speed_bps: u.speed_bps,
                                    },
                                );
                            },
                        ) {
                            Ok(c) => {
                                // Background-parity clean predicate: missing
                                // remote root / skipped duplicates are
                                // needs-review, never synced.
                                let clean = c.failed_count == 0
                                    && c.conflicts_count == 0
                                    && c.skipped_duplicates == 0
                                    && c.remote_root_exists;
                                if clean {
                                    cloud_synced += 1;
                                } else {
                                    stage_errors += c.failed_count + c.conflicts_count;
                                    if c.failed_count == 0 && c.conflicts_count == 0 {
                                        needs_review = true;
                                    }
                                    if had_pending && !cancel.is_cancelled() {
                                        lock.requeue_normal_sync();
                                    }
                                }
                                // Surface result notes (e.g. missing-root
                                // explanation) instead of dropping them;
                                // persist per-note job items on failure.
                                for note in &c.notes {
                                    if c.failed_count > 0 || c.conflicts_count > 0 {
                                        let _ = db.add_job_item(
                                            &job_id,
                                            "cloud",
                                            &profile.local_root,
                                            None,
                                            "failed",
                                            0,
                                            Some(note),
                                        );
                                    }
                                    notes.push(note.clone());
                                }
                                let mut suffix = String::new();
                                if c.failed_count > 0 {
                                    suffix.push_str(&format!(", {} failed", c.failed_count));
                                }
                                if c.conflicts_count > 0 {
                                    suffix.push_str(&format!(
                                        ", {} conflict(s) skipped",
                                        c.conflicts_count
                                    ));
                                }
                                if c.skipped_duplicates > 0 {
                                    suffix.push_str(&format!(
                                        ", {} duplicate(s) already on Drive skipped",
                                        c.skipped_duplicates
                                    ));
                                }
                                if c.backfill_replaced_count > 0 {
                                    suffix.push_str(&format!(
                                        ", {} GPS backfill(s) replaced on Drive",
                                        c.backfill_replaced_count
                                    ));
                                }
                                notes.push(format!(
                                    "Google Drive '{}': ↑{} uploaded, ↓{} downloaded{suffix}.",
                                    profile.name, c.uploaded_count, c.downloaded_count
                                ));
                            }
                            Err(e) => {
                                if !cancel.is_cancelled() {
                                    if had_pending {
                                        lock.requeue_normal_sync();
                                    }
                                    // Re-read pending counts: the failed sync may
                                    // already have persisted fresher ones.
                                    let (pu, pd, pb) = db
                                        .get_cloud_profile(&profile.id)
                                        .ok()
                                        .flatten()
                                        .map(|p| {
                                            (
                                                p.pending_upload_count,
                                                p.pending_download_count,
                                                p.pending_bytes,
                                            )
                                        })
                                        .unwrap_or((
                                            profile.pending_upload_count,
                                            profile.pending_download_count,
                                            profile.pending_bytes,
                                        ));
                                    let _ = db.update_cloud_freshness(
                                        &profile.id,
                                        false,
                                        false,
                                        "failed",
                                        Some(&e.to_string()),
                                        pu,
                                        pd,
                                        pb,
                                    );
                                    stage_errors += 1;
                                    notes.push(format!(
                                        "Google Drive '{}' error: {e}",
                                        profile.name
                                    ));
                                } else {
                                    notes.push(format!(
                                        "Google Drive '{}' sync cancelled.",
                                        profile.name
                                    ));
                                }
                            }
                        }
                        {
                            let mut acct = pipe_acct.lock();
                            acct.active = None;
                            acct.active_had_pending = false;
                            acct.active_pending_snap = None;
                            acct.stage_errors = stage_errors;
                        }
                    } else {
                        stage_errors += 1;
                        pipe_acct.lock().stage_errors = stage_errors;
                        notes.push(format!(
                            "Google Drive profile {pid} could not be loaded; sync skipped"
                        ));
                    }
                    if cancel.is_cancelled() {
                        lock.suppress_followup_on_cancel();
                        break;
                    }
                }
            }
        } else if cancel.is_cancelled() && !req.cloud_profile_ids.is_empty() {
            notes.push("Skipped Google Drive sync: import cancelled.".into());
        } else if import_res.files_failed > 0 && !req.cloud_profile_ids.is_empty() {
            notes.push(
                "Skipped Google Drive sync because one or more SD transfers failed. Failed files remain on the SD card."
                    .into(),
            );
        } else if geotag_failed && !cancel.is_cancelled() && !req.cloud_profile_ids.is_empty() {
            notes.push(
                "Skipped Google Drive sync because GPS tagging failed; photos would upload without the new locations."
                    .into(),
            );
        }

        // Stage 4: External Drive Sync (reuses held overlapping lock or acquires per-profile RAII external lock!)
        let mut external_synced = 0usize;
        if import_res.files_failed == 0 && !geotag_failed && !cancel.is_cancelled() {
            if let Some(st) = app.try_state::<AppState>() {
                for pid in &req.external_profile_ids {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let lock = match held_ext_locks.remove(pid) {
                        Some(existing) => existing,
                        None => match st.try_lock_external(
                            pid,
                            Some(app.clone()),
                            FollowupSpec::from_sync(true, false),
                        ) {
                            Some(g) => g,
                            None => {
                                followup_queued = true;
                                notes.push(
                                    "External drive sync already running; queued automatic follow-up pass."
                                        .to_string(),
                                );
                                continue;
                            }
                        },
                    };
                    // Retain immediately (panic-safe suppression, see Stage 3).
                    retained_locks.push(lock);
                    let lock = retained_locks.last_mut().unwrap();
                    let profile_res = db.get_external_profile(pid);
                    if let Ok(Some(profile)) = &profile_res {
                        let resolved = truongsync_sync::external::resolve_external_target(profile);
                        if resolved.is_none() {
                            stage_errors += 1;
                            pipe_acct.lock().stage_errors = stage_errors;
                            // Do NOT clear pending: no sync ran — the queued
                            // pass must survive until the drive reconnects
                            // (guard drop / scheduler drain re-fires it).
                            notes.push(format!(
                                "External drive '{}' not connected; skipped.",
                                profile.name
                            ));
                            continue;
                        }
                        let ext_root = resolved.unwrap().1;
                        // Claimed-root snapshot (bg/manual parity): the
                        // stage re-resolves against this before writing so
                        // a remount/repoint in between cannot redirect
                        // writes to an unclaimed tree.
                        let claimed_root = canonical_or_norm(&ext_root);
                        let had_pending = lock.clear_pending_normal_sync();
                        // Write-root claim across BOTH roots (mirror manual/bg):
                        // distinct-profile overlap and the eject backstop both
                        // depend on it.
                        let _stage_roots = match st.try_register_write_roots(&[
                            PathBuf::from(profile.local_root.trim()),
                            ext_root,
                        ]) {
                            Some(g) => g,
                            None => {
                                if !cancel.is_cancelled() {
                                    lock.requeue_normal_sync();
                                }
                                followup_queued = true;
                                notes.push(format!(
                                    "External '{}' sync deferred: another job is modifying the same folder; queued automatic follow-up pass.",
                                    profile.name
                                ));
                                continue;
                            }
                        };
                        {
                            let resolved_now =
                                truongsync_sync::external::resolve_external_target(profile)
                                    .map(|(_, d)| canonical_or_norm(&d));
                            let intact = resolved_now
                                .as_ref()
                                .is_some_and(|now| paths_equal_folded(&claimed_root, now));
                            if !intact {
                                stage_errors += 1;
                                pipe_acct.lock().stage_errors = stage_errors;
                                if had_pending && !cancel.is_cancelled() {
                                    lock.requeue_normal_sync();
                                }
                                notes.push(format!(
                                    "External drive '{}' disconnected or remounted; sync skipped.",
                                    profile.name
                                ));
                                continue;
                            }
                        }
                        {
                            let mut acct = pipe_acct.lock();
                            acct.active = Some((LockKind::External, profile.id.clone()));
                            acct.active_had_pending = had_pending;
                            acct.active_pending_snap = Some((
                                profile.pending_push_count,
                                profile.pending_pull_count,
                                profile.pending_bytes,
                            ));
                        }
                        let _ = app.emit(
                            "job-progress",
                            JobProgressEvent {
                                job_id: job_id.clone(),
                                job_kind: "pipeline".into(),
                                stage: "external".into(),
                                message: format!("Scanning external drive '{}'…", profile.name),
                                files_done: 0,
                                files_total: 0,
                                bytes_done: 0,
                                bytes_total: 0,
                                speed_bps: 0,
                            },
                        );
                        let app_e = app.clone();
                        let jid_e = job_id.clone();
                        match sync_external_profile(
                            profile,
                            &db,
                            &settings,
                            false,
                            &cancel,
                            move |msg, done, total, bytes| {
                                let _ = app_e.emit(
                                    "job-progress",
                                    JobProgressEvent {
                                        job_id: jid_e.clone(),
                                        job_kind: "pipeline".into(),
                                        stage: "external".into(),
                                        message: msg.to_string(),
                                        files_done: done,
                                        files_total: total,
                                        bytes_done: bytes,
                                        bytes_total: 0,
                                        speed_bps: 0,
                                    },
                                );
                            },
                        ) {
                            Ok(e) => {
                                if e.failed_count == 0 && e.conflicts_count == 0 {
                                    external_synced += 1;
                                    st.deferred_on_connect.lock().remove(pid);
                                } else {
                                    stage_errors += e.failed_count + e.conflicts_count;
                                    if had_pending && !cancel.is_cancelled() {
                                        lock.requeue_normal_sync();
                                    }
                                }
                                for (rel, msg) in &e.failures {
                                    let _ = db.add_job_item(
                                        &job_id,
                                        "external",
                                        rel,
                                        None,
                                        "failed",
                                        0,
                                        Some(msg),
                                    );
                                }
                                let mut suffix = String::new();
                                if e.failed_count > 0 {
                                    suffix.push_str(&format!(", {} failed", e.failed_count));
                                }
                                if e.conflicts_count > 0 {
                                    suffix.push_str(&format!(
                                        ", {} conflict(s) skipped",
                                        e.conflicts_count
                                    ));
                                }
                                if e.backfill_replaced_count > 0 {
                                    suffix.push_str(&format!(
                                        ", {} GPS backfill(s) replaced",
                                        e.backfill_replaced_count
                                    ));
                                }
                                notes.push(format!(
                                    "External '{}': ↑{} copied, ↓{} pulled{}.",
                                    profile.name, e.pushed_count, e.pulled_count, suffix
                                ));
                            }
                            Err(e) => {
                                if !cancel.is_cancelled() {
                                    if had_pending {
                                        lock.requeue_normal_sync();
                                    }
                                    let (pp, pu, pb) = db
                                        .get_external_profile(&profile.id)
                                        .ok()
                                        .flatten()
                                        .map(|p| {
                                            (
                                                p.pending_push_count,
                                                p.pending_pull_count,
                                                p.pending_bytes,
                                            )
                                        })
                                        .unwrap_or((
                                            profile.pending_push_count,
                                            profile.pending_pull_count,
                                            profile.pending_bytes,
                                        ));
                                    let _ = db.update_external_freshness(
                                        &profile.id,
                                        false,
                                        false,
                                        "failed",
                                        Some(&e.to_string()),
                                        pp,
                                        pu,
                                        pb,
                                    );
                                    stage_errors += 1;
                                    notes.push(format!("External '{}' error: {e}", profile.name));
                                } else {
                                    notes.push(format!(
                                        "External '{}' sync cancelled.",
                                        profile.name
                                    ));
                                }
                            }
                        }
                        {
                            let mut acct = pipe_acct.lock();
                            acct.active = None;
                            acct.active_had_pending = false;
                            acct.active_pending_snap = None;
                            acct.stage_errors = stage_errors;
                        }
                    } else {
                        stage_errors += 1;
                        pipe_acct.lock().stage_errors = stage_errors;
                        notes.push(format!(
                            "External profile {pid} could not be loaded; sync skipped"
                        ));
                    }
                    if cancel.is_cancelled() {
                        lock.suppress_followup_on_cancel();
                        break;
                    }
                }
            }
        } else if !req.external_profile_ids.is_empty() {
            if cancel.is_cancelled() {
                notes.push("Skipped external drive sync: import cancelled.".into());
            } else if import_res.files_failed > 0 {
                notes.push(
                    "Skipped external drive sync because one or more SD transfers failed. Failed files remain on the SD card."
                        .into(),
                );
            } else if geotag_failed {
                notes.push(
                    "Skipped external drive sync because GPS tagging failed; photos would back up without the new locations."
                        .into(),
                );
            }
        }

        // Optional safe eject AFTER geotag/backup stages: only when the plan
        // was non-empty, zero import failures, geotagging succeeded, no
        // backup follow-up is queued, and dest_root is on a different volume.
        // Ejecting earlier could leave untagged dest copies as the only copy
        // (copy mode) or race a queued follow-up still reading the card tree.
        let mut ejected = false;
        let mut eject_attempted = false;
        let same_mount =
            same_volume_mount(Path::new(req.source_root.trim()), Path::new(req.dest_root.trim()));
        // Rescan lock tables right before ejecting: followup_queued is a
        // stale in-pipeline snapshot (entries queued for retained/held
        // profiles during stages don't set it), and retained guards drop
        // right after this block — their follow-ups would run post-eject.
        let pending_followup = app.try_state::<AppState>().is_some_and(|st| {
            let cl = st.cloud_locks.lock();
            let el = st.external_locks.lock();
            req.cloud_profile_ids
                .iter()
                .any(|id| cl.followup.contains_key(id.as_str()))
                || req
                    .external_profile_ids
                    .iter()
                    .any(|id| el.followup.contains_key(id.as_str()))
        });
        let mut followup_queued = followup_queued || pending_followup;
        let mut eject_claim_failed = false;
        if req.eject_after
            && !plan.is_empty()
            && !same_mount
            && import_res.files_failed == 0
            && !geotag_failed
            && stage_errors == 0
            && !needs_review
            && !followup_queued
            && !cancel.is_cancelled()
        {
            // Claim the source mount until AFTER held/retained guards drop
            // (eject_claim declared before them): a follow-up queued during
            // the eject window then fails its claim-loop registration and
            // backs off instead of running against the ejected card.
            let claim = app.try_state::<AppState>().and_then(|st| {
                st.try_register_write_roots(std::slice::from_ref(&PathBuf::from(
                    req.source_root.trim(),
                )))
            });
            match claim {
                Some(g) => eject_claim = Some(g),
                None => {
                    // Distinct from a queued follow-up: another writer
                    // claimed the card folder (or an eject is in flight).
                    eject_claim_failed = true;
                    followup_queued = true;
                }
            }
            if !followup_queued {
                eject_attempted = true;
                match eject_volume(Path::new(&req.source_root)) {
                    Ok(()) => {
                        ejected = true;
                        notes.push("SD card safely ejected.".into());
                    }
                    Err(e) => {
                        stage_errors += 1;
                        notes.push(format!("Safe eject skipped: {e}"));
                    }
                }
            }
        }
        if req.eject_after && !eject_attempted && !cancel.is_cancelled() {
            let reason = if plan.is_empty() {
                "the import plan was empty"
            } else if same_mount {
                "the destination is on the same card/volume"
            } else if import_res.files_failed > 0 {
                "one or more transfers failed (files remain on the card)"
            } else if geotag_failed {
                "GPS tagging failed"
            } else if eject_claim_failed {
                "another job claimed the card folder"
            } else if followup_queued {
                "a backup follow-up pass is queued"
            } else if needs_review {
                "a cloud backup stage needs review (see notes)"
            } else if stage_errors > 0 {
                "one or more backup/tagging stages reported errors"
            } else {
                "conditions were not met"
            };
            notes.push(format!(
                "SD card was not ejected automatically: {reason}."
            ));
        }

        if cancel.is_cancelled() || import_res.files_failed > 0 || geotag_failed {
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
            // Retained stage locks escape late-cancel suppression otherwise:
            // cancelling during eject (after the per-iteration checks) would
            // let their drop spawn follow-ups despite the cancel.
            for g in &retained_locks {
                g.suppress_followup_on_cancel();
            }
        }
        // Held/retained guards drop at the outer closure frame end (after
        // the panic handler had its chance to suppress follow-ups).

        let was_cancelled = cancel.is_cancelled();
        let summary = PipelineSummary {
            job_id: job_id.clone(),
            import: import_res.clone(),
            geotag: geotag_res,
            cloud_synced_profiles: cloud_synced,
            external_synced_profiles: external_synced,
            ejected,
            cancelled: was_cancelled,
            stage_errors,
            notes,
        };

        pipe_acct.lock().stage_errors = stage_errors;
        let status = if was_cancelled {
            "cancelled"
        } else if import_res.files_failed > 0 || stage_errors > 0 || needs_review {
            "partial"
        } else {
            "succeeded"
        };
        // The import/geotag/backups completed; a bookkeeping failure must
        // not discard the summary or report a generic import failure.
        finish_job_bounded(
            &db,
            &job_id,
            status,
            import_res.files_moved as i64,
            import_res.files_skipped as i64,
            (import_res.files_failed + stage_errors) as i64,
            import_res.bytes_transferred as i64,
            serde_json::to_string(&summary).ok().as_deref(),
            None,
        );
        let _ = app.emit("profiles-updated", ());
        let _ = app.emit("jobs-updated", Some(job_id.clone()));
        Ok(summary)
            }),
        );
        match outcome {
            Ok(r) => r,
            Err(payload) => {
                for g in held_cloud_locks.values() {
                    g.suppress_followup_on_cancel();
                }
                for g in held_ext_locks.values() {
                    g.suppress_followup_on_cancel();
                }
                for g in &retained_locks {
                    g.suppress_followup_on_cancel();
                }
                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                    s.to_string()
                } else if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "unknown panic".to_string()
                };
                if let Some(jid) = shared_job_id.lock().clone() {
                    // Finished-stage accounting survives via the snapshot:
                    // a panic after a successful transfer must not rewrite
                    // history as 0/0/1/0, and a panicking sync stage must
                    // mark its profile freshness failed (like bg runners).
                    let acct = pipe_acct.lock();
                    let completed_work = acct.moved > 0 || acct.skipped > 0;
                    let st = if cancel.is_cancelled() {
                        "cancelled"
                    } else if completed_work {
                        "partial"
                    } else {
                        "failed"
                    };
                    let failed_total = (acct.failed + acct.stage_errors as i64 + 1).max(1);
                    finish_job_bounded(
                        &db,
                        &jid,
                        st,
                        acct.moved,
                        acct.skipped,
                        failed_total,
                        acct.bytes,
                        None,
                        Some(&msg),
                    );
                    let mut freshness_written = false;
                    if let Some((kind, pid)) = &acct.active {
                        if !cancel.is_cancelled() {
                            // The consumed follow-up entry is already gone
                            // from the table: requeue it on the retained
                            // guard (after the suppression above, so its
                            // sequence survives the drop) instead of losing
                            // the queued pass to the panic.
                            if acct.active_had_pending {
                                for g in &retained_locks {
                                    if g.key == *pid
                                        && matches!(
                                            (g.kind, kind),
                                            (LockKind::Cloud, LockKind::Cloud)
                                                | (LockKind::External, LockKind::External)
                                        )
                                    {
                                        g.requeue_normal_sync();
                                    }
                                }
                            }
                            match kind {
                                LockKind::Cloud => {
                                    let counts = db
                                        .get_cloud_profile(pid)
                                        .ok()
                                        .flatten()
                                        .map(|p| {
                                            (
                                                p.pending_upload_count,
                                                p.pending_download_count,
                                                p.pending_bytes,
                                            )
                                        })
                                        .or(acct.active_pending_snap);
                                    if let Some((pu, pd, pb)) = counts {
                                        let _ = db.update_cloud_freshness(
                                            pid,
                                            false,
                                            false,
                                            "failed",
                                            Some("background worker panicked"),
                                            pu,
                                            pd,
                                            pb,
                                        );
                                        freshness_written = true;
                                    }
                                }
                                LockKind::External => {
                                    let counts = db
                                        .get_external_profile(pid)
                                        .ok()
                                        .flatten()
                                        .map(|p| {
                                            (
                                                p.pending_push_count,
                                                p.pending_pull_count,
                                                p.pending_bytes,
                                            )
                                        })
                                        .or(acct.active_pending_snap);
                                    if let Some((pp, pu, pb)) = counts {
                                        let _ = db.update_external_freshness(
                                            pid,
                                            false,
                                            false,
                                            "failed",
                                            Some("background worker panicked"),
                                            pp,
                                            pu,
                                            pb,
                                        );
                                        freshness_written = true;
                                    }
                                }
                            }
                        }
                    }
                    drop(acct);
                    if freshness_written {
                        let _ = app.emit("profiles-updated", ());
                    }
                    let _ = app.emit("jobs-updated", Some(jid));
                }
                Err(anyhow::anyhow!("Import worker panicked: {msg}"))
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    res.map_err(map_err)
}

// ── Geotag Commands ──────────────────────────────────────────────────────────

#[tauri::command]
pub async fn find_matching_gpx(
    state: State<'_, AppState>,
    earliest_utc: String,
    latest_utc: String,
    folder_override: Option<String>,
) -> Result<WatchedGpxFindResult, String> {
    let Some(cancel_reg) = state.try_register_cancel("geotag-find") else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let _cancel_reg = cancel_reg;
    let find_token = _cancel_reg.token.clone();
    let settings = state.db.load_settings().map_err(map_err)?;
    let folder = folder_override
        .filter(|s| !s.trim().is_empty())
        .or(settings.watched_gpx_folder);
    let Some(folder) = folder else {
        return Ok(WatchedGpxFindResult {
            matches: Vec::new(),
            warnings: Vec::new(),
        });
    };
    let e = DateTime::parse_from_rfc3339(&earliest_utc)
        .map_err(|err| err.to_string())?
        .with_timezone(&chrono::Utc);
    let l = DateTime::parse_from_rfc3339(&latest_utc)
        .map_err(|err| err.to_string())?
        .with_timezone(&chrono::Utc);
    let result = tokio::task::spawn_blocking(move || {
        find_matching_gpx_files_cancellable(Path::new(&folder), e, l, &find_token)
    })
    .await;
    if _cancel_reg.token.is_cancelled() {
        return Err("GPS track lookup cancelled.".into());
    }
    result.map_err(|err| err.to_string())
}

/// Earliest/latest capture instants in a folder, for GPX suggestion
/// chips. Deliberately NOT `scan_card`: that command cancels every
/// in-flight `card-scan#` token, so a GeotagView suggestion lookup used
/// to silently kill an in-progress Import scan. This command scans
/// under its own `geotag-suggest#` namespace (superseding only its own
/// previous lookup) and returns just the timestamps.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GeotagSuggest {
    pub earliest_utc: Option<String>,
    pub latest_utc: Option<String>,
}

#[tauri::command]
pub async fn geotag_suggest_cmd(
    state: State<'_, AppState>,
    folder_path: String,
) -> Result<GeotagSuggest, String> {
    let cancel_reg = {
        let mut guard = state.active_cancels.lock();
        if state.is_quiescing() {
            return Err("TruongSync is updating or shutting down.".into());
        }
        for (id, tok) in guard.iter() {
            if id.starts_with("geotag-suggest#") {
                tok.cancel();
            }
        }
        let seq = CANCEL_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("geotag-suggest#{seq}");
        let token = CancellationToken::new();
        guard.insert(id.clone(), token.clone());
        CancelRegistration {
            map: Arc::clone(&state.active_cancels),
            id,
            token,
        }
    };
    let cancel = cancel_reg.token.clone();
    let db = state.db.clone();
    let res = tokio::task::spawn_blocking(move || {
        let settings = db.load_settings()?;
        let scan = scan_media_source_cancellable(Path::new(&folder_path), &settings, &cancel)?;
        Ok::<GeotagSuggest, anyhow::Error>(GeotagSuggest {
            earliest_utc: scan.earliest_utc,
            latest_utc: scan.latest_utc,
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err);
    if cancel_reg.token.is_cancelled() {
        return Err("GPX suggestion lookup cancelled.".into());
    }
    res
}

#[tauri::command]
pub async fn preview_geotag(
    state: State<'_, AppState>,
    target_paths: Vec<String>,
    gpx_files: Vec<String>,
    clock_offset_secs: i64,
    max_gap_secs: i64,
    overwrite_existing: bool,
) -> Result<GeotagPlan, String> {
    let Some(cancel_reg) = state.try_register_cancel("geotag-preview") else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let preview_token = cancel_reg.token.clone();
    let settings = state.db.load_settings().map_err(map_err)?;
    let joined = tokio::task::spawn_blocking(move || {
        let gpx = load_gpx_files_cancellable(&gpx_files, &preview_token)?;
        build_geotag_plan_cancellable(
            &target_paths,
            &gpx,
            clock_offset_secs,
            max_gap_secs,
            overwrite_existing,
            &settings,
            &preview_token,
        )
    })
    .await;
    if cancel_reg.token.is_cancelled() {
        return Err("Geotag preview cancelled.".into());
    }
    joined.map_err(|e| e.to_string())?.map_err(map_err)
}

#[tauri::command]
pub async fn run_geotag(
    app: AppHandle,
    state: State<'_, AppState>,
    items: Vec<PhotoGpsMatch>,
    record_backfill_updates: bool,
) -> Result<GeotagExecutionResult, String> {
    let Some(cancel_reg) = state.try_register_cancel("geotag") else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let Some(_geotag_guard) = state.try_lock_geotag() else {
        return Err("An EXIF GPS geotag batch is already running.".into());
    };
    if state.is_import_running() {
        return Err(
            "Cannot run standalone geotagging while an SD card import pipeline is running.".into(),
        );
    }
    // Claim phase on a blocking thread (canonicalization, settings load,
    // write-root registration retries, profile-lock enumeration are all
    // filesystem IO — see the pipeline claim). Claim dirs derive from
    // the CANONICAL FILE path: a file symlink's parent is the link's
    // folder, but writes land in the target's folder, so only the
    // target dir claimed (and profile-locked) actually covers the write.
    let claim_app = app.clone();
    let claim_cancel = cancel_reg.token.clone();
    let claim_items: Vec<String> = items.iter().map(|i| i.path.clone()).collect();
    let (settings, _write_roots_guard, held_cloud_locks, held_ext_locks) =
        tokio::task::spawn_blocking(move || -> Result<_, String> {
            let claim_state = claim_app.state::<AppState>();
            let mut set = HashSet::new();
            for raw in &claim_items {
                let p = Path::new(raw);
                let dir = match std::fs::canonicalize(p) {
                    Ok(canon_file) => canon_file
                        .parent()
                        .map(|d| d.to_path_buf())
                        .unwrap_or_else(|| p.to_path_buf()),
                    Err(_) => {
                        let d = p
                            .parent()
                            .filter(|d| !d.as_os_str().is_empty())
                            .unwrap_or(p);
                        std::fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf())
                    }
                };
                if !dir.as_os_str().is_empty() {
                    set.insert(dir);
                }
            }
            let unique_dirs: Vec<PathBuf> = set.into_iter().collect();
            let settings = claim_state.db.load_settings().map_err(map_err)?;
            // Atomically claim the target dirs FIRST (an eject claim
            // winning the race refuses us; check-then-register left a
            // TOCTOU window), before profile locks so a refusal never
            // holds/drops them.
            let Some(write_roots_guard) = claim_state.try_register_write_roots(&unique_dirs) else {
                if claim_cancel.is_cancelled() {
                    return Err("Geotagging cancelled.".into());
                }
                return Err(
                    "Cannot geotag while this volume is being ejected or modified by another job."
                        .into(),
                );
            };
            let (cloud_locks, ext_locks) = lock_overlapping_profiles(
                &claim_state,
                &claim_app,
                &unique_dirs,
                "write GPS EXIF",
                Some(&claim_cancel),
            )?;
            Ok((settings, write_roots_guard, cloud_locks, ext_locks))
        })
        .await
        .map_err(|e| e.to_string())??;
    // No cancel check existed between lock acquisition and job creation:
    // a cancel landing in the claim window must stop here, not spawn.
    if cancel_reg.token.is_cancelled() {
        for g in held_cloud_locks.values() {
            g.suppress_followup_on_cancel();
        }
        for g in held_ext_locks.values() {
            g.suppress_followup_on_cancel();
        }
        return Err("Geotagging cancelled.".into());
    }
    let db = state.db.clone();
    let cancel = cancel_reg.token.clone();
    let shared_job_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let shared_job_id_inner = Arc::clone(&shared_job_id);
    let app_join = app.clone();

    let join_result =
        tokio::task::spawn_blocking(move || -> anyhow::Result<GeotagExecutionResult> {
            let shared_job_id = shared_job_id_inner;
            let _write_roots_guard = _write_roots_guard;
            let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
            let job_id = db.create_job("geotag", "EXIF GPS Geotag", items.len() as i64, 0)?;
            *shared_job_id.lock() = Some(job_id.clone());
            let _exact_cancel = app
                .try_state::<AppState>()
                .map(|st| st.register_cancel_exact(job_id.clone(), cancel.clone()));
            let _ = app.emit(
                "job-progress",
                JobProgressEvent {
                    job_id: job_id.clone(),
                    job_kind: "geotag".into(),
                    stage: "geotag".into(),
                    message: format!("Writing GPS EXIF (0/{})…", items.len()),
                    files_done: 0,
                    files_total: items.len(),
                    bytes_done: 0,
                    bytes_total: 0,
                    speed_bps: 0,
                },
            );
            let app_p = app.clone();
            let jid_p = job_id.clone();
            let db_hook = db.clone();
            let hook_failures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let hook_failures_inner = Arc::clone(&hook_failures);
            // Every hook failure (path + error), not just the first —
            // pipeline parity so job items match the failed count.
            let hook_errors: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
            let hook_errors_inner = Arc::clone(&hook_errors);

            let res = match write_geotags_batch_with_hook(
                &items,
                settings.exiftool_path_override.as_deref(),
                settings.bump_mtime_on_backfill,
                &cancel,
                move |_| record_backfill_updates,
                move |done, total, name| {
                    let _ = app_p.emit(
                        "job-progress",
                        JobProgressEvent {
                            job_id: jid_p.clone(),
                            job_kind: "geotag".into(),
                            stage: "geotag".into(),
                            message: format!("Writing GPS EXIF to {name} ({done}/{total})…"),
                            files_done: done,
                            files_total: total,
                            bytes_done: 0,
                            bytes_total: 0,
                            speed_bps: 0,
                        },
                    );
                },
                move |rec| {
                    // Persist each `intentional_updates` row immediately after ExifTool updates
                    // the photo on disk so crash/power-loss/cancel never loses backfill hashes.
                    if record_backfill_updates {
                        if let Err(e) = db_hook.record_intentional_update(
                            &rec.path,
                            &rec.pre_md5,
                            &rec.post_md5,
                            "gps_backfill",
                        ) {
                            hook_failures_inner.fetch_add(1, Ordering::Relaxed);
                            hook_errors_inner
                                .lock()
                                .push((rec.path.clone(), e.to_string()));
                        }
                    }
                },
            ) {
                Ok(mut r) => {
                    let hook_errs = hook_failures.load(Ordering::Relaxed);
                    if hook_errs > 0 {
                        r.failed_count += hook_errs;
                        for (p, m) in hook_errors.lock().clone() {
                            r.failures
                                .push((p, format!("failed to record GPS backfill update: {m}")));
                        }
                    }
                    r
                }
                Err(e) => {
                    let st = if cancel.is_cancelled() {
                        "cancelled"
                    } else {
                        "failed"
                    };
                    finish_job_bounded(&db, &job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                    let _ = app.emit("jobs-updated", Some(job_id.clone()));
                    return Err(e);
                }
            };

            for (p, msg) in &res.failures {
                let _ = db.add_job_item(&job_id, "geotag", p, None, "failed", 0, Some(msg));
            }
            let status = if res.cancelled || cancel.is_cancelled() {
                "cancelled"
            } else if res.failed_count > 0 {
                "partial"
            } else {
                "succeeded"
            };
            // Bookkeeping failure must not discard completed writes: log,
            // emit, and return the result (row is reconciled at next startup).
            if !finish_job_bounded(
                &db,
                &job_id,
                status,
                res.tagged_count as i64,
                res.skipped_count as i64,
                res.failed_count as i64,
                0,
                serde_json::to_string(&res).ok().as_deref(),
                None,
            ) {
                tracing::error!("run_geotag: finish_job failed after retries");
            }
            let _ = app.emit("jobs-updated", Some(job_id.clone()));
            Ok(res)
        })
        .await;

    // `_write_roots_guard` was already dropped inside `spawn_blocking` before awaiting, so
    // any queued follow-up sync spawned when `held_*_locks` drop never races a live write root.
    // Suppress BEFORE propagating a JoinError so a panic cannot resurrect a cancelled run.
    if cancel_reg.token.is_cancelled() {
        for g in held_cloud_locks.values() {
            g.suppress_followup_on_cancel();
        }
        for g in held_ext_locks.values() {
            g.suppress_followup_on_cancel();
        }
    }
    match join_result {
        Ok(r) => {
            if cancel_reg.token.is_cancelled() {
                match r {
                    // Worker finished as cancelled WITH counts: return the
                    // result so the UI renders the cancelled banner with
                    // partial counts instead of a discarding error.
                    Ok(res) => return Ok(res),
                    // Operational error racing the cancel: report cancel.
                    Err(_) => return Err("Geotagging cancelled.".into()),
                }
            }
            r.map_err(map_err)
        }
        Err(e) => {
            // Suppress BEFORE the held guards drop at function end: a panic
            // mid-write must not spawn follow-up syncs over partial tags.
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
            // Worker panicked: finish the job row (status by token) and emit
            // before propagating, so it never strands as running.
            let cancelled = cancel_reg.token.is_cancelled();
            if let Some(jid) = shared_job_id.lock().clone() {
                let st = if cancelled { "cancelled" } else { "failed" };
                if let Err(fe) =
                    state
                        .db
                        .finish_job(&jid, st, 0, 0, 1, 0, None, Some(&e.to_string()))
                {
                    tracing::error!(error = %fe, "run_geotag: finish_job after panic failed");
                }
                let _ = app_join.emit("jobs-updated", Some(jid));
            }
            if cancelled {
                Err("Geotagging cancelled.".into())
            } else {
                Err(e.to_string())
            }
        }
    }
}

// ── Cloud Sync Commands ──────────────────────────────────────────────────────

#[tauri::command]
pub fn list_cloud_profiles(state: State<'_, AppState>) -> Result<Vec<CloudProfile>, String> {
    state.db.list_cloud_profiles().map_err(map_err)
}

#[tauri::command]
pub fn save_cloud_profile(
    app: AppHandle,
    state: State<'_, AppState>,
    mut profile: CloudProfile,
) -> Result<String, String> {
    // Trim-store id+name BEFORE locking: a padded id must lock/store under
    // the same key the DB row uses, never fork a duplicate row.
    profile.id = profile.id.trim().to_string();
    profile.name = profile.name.trim().to_string();
    // Hold the per-profile lock across the DB write (preserving queued follow-ups if enabled).
    let edit_lock = if !profile.id.is_empty() {
        // Blocker kind decided atomically under the lock (never re-sample
        // is_conf_busy after release — an unrelated op may have taken over).
        match state.try_lock_cloud_detailed(&profile.id, Some(app), None) {
            Ok(g) => Some(g),
            Err(blocker) => {
                return Err(format!(
                    "Cannot edit a Google Drive profile while {}.",
                    blocker.message()
                ))
            }
        }
    } else {
        None
    };
    profile.local_root = profile.local_root.trim().to_string();
    if profile.name.is_empty() || profile.local_root.is_empty() {
        return Err("Profile name and local folder root are required.".into());
    }
    validate_local_root_str(&profile.local_root)?;
    profile.remote_name = validate_rclone_remote_name(&profile.remote_name).map_err(map_err)?;
    profile.remote_path = profile.remote_path.trim().to_string();
    truongsync_sync::cloud::validate_relative_segments(&profile.remote_path, "Remote path")
        .map_err(map_err)?;
    profile.direction = match profile.direction.trim().to_ascii_lowercase().as_str() {
        "" | "two_way_additive" => "two_way_additive".into(),
        "push_only" => "push_only".into(),
        other => {
            return Err(format!(
                "Invalid sync direction '{other}'; expected 'two_way_additive' or 'push_only'."
            ))
        }
    };
    // Store the TRIMMED schedule fields: the scheduler exact-matches them,
    // so ' sync ' must not validate here but silently never match later.
    profile.schedule_mode = profile.schedule_mode.trim().to_string();
    profile.schedule_value = profile.schedule_value.trim().to_string();
    profile.schedule_action = profile.schedule_action.trim().to_string();
    validate_schedule_for_kind("cloud", &profile.schedule_mode, &profile.schedule_value)?;
    if !matches!(profile.schedule_action.as_str(), "check" | "sync") {
        return Err("Schedule action must be 'check' or 'sync'.".into());
    }
    profile.stale_after_days = profile.stale_after_days.max(1);
    let saved = state.db.upsert_cloud_profile(&profile).map_err(map_err)?;
    if !profile.enabled {
        if let Some(ref g) = edit_lock {
            g.suppress_followup_on_cancel();
        }
    }
    Ok(saved)
}

#[tauri::command]
pub fn delete_cloud_profile(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let id = id.trim();
    let del_lock = match state.try_lock_cloud_detailed(id, None, None) {
        Ok(g) => g,
        Err(blocker) => {
            return Err(format!(
                "Cannot delete a Google Drive profile while {}.",
                blocker.message()
            ))
        }
    };
    state.db.delete_cloud_profile(id).map_err(map_err)?;
    // The profile is gone: suppress any queued follow-up so it cannot
    // strand (guard was taken without an AppHandle, so Drop cannot run it).
    del_lock.suppress_followup_on_cancel();
    Ok(())
}

#[tauri::command]
pub fn import_rclone_conf(
    state: State<'_, AppState>,
    source_path: String,
) -> Result<Vec<String>, String> {
    let Some(_conf_guard) = state.try_lock_conf() else {
        return Err(format!(
            "Cannot import rclone.conf while {} (it would swap credentials mid-sync).",
            state.conf_block_reason()
        ));
    };
    import_rclone_config(Path::new(&source_path), &state.paths.rclone_config_path).map_err(map_err)
}

#[tauri::command]
pub fn list_rclone_remotes_cmd(state: State<'_, AppState>) -> Result<Vec<String>, String> {
    list_rclone_remotes(&state.paths.rclone_config_path).map_err(map_err)
}

#[tauri::command]
pub async fn connect_google_drive(
    state: State<'_, AppState>,
    remote_name: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    provider: Option<String>,
) -> Result<Vec<String>, String> {
    let Some(cancel_reg) = state.try_register_cancel("oauth") else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let Some(_conf_guard) = state.try_lock_conf() else {
        return Err(format!(
            "Cannot sign in while {} (it would modify rclone.conf mid-sync).",
            state.conf_block_reason()
        ));
    };
    let settings = state.db.load_settings().map_err(map_err)?;
    let conf = state.paths.rclone_config_path.clone();
    let cancel = cancel_reg.token.clone();
    let prov = provider.unwrap_or_else(|| "drive".into());
    tokio::task::spawn_blocking(move || {
        connect_cloud_oauth(
            settings.rclone_path_override.as_deref(),
            &conf,
            &prov,
            &remote_name,
            client_id.as_deref(),
            client_secret.as_deref(),
            &cancel,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err)
}

#[tauri::command]
pub async fn verify_cloud_cmd(
    app: AppHandle,
    state: State<'_, AppState>,
    profile_id: String,
    deep_md5: bool,
) -> Result<CloudVerifyReport, String> {
    let Some(cancel_reg) = state.try_register_cancel(&format!("verify-cloud:{profile_id}")) else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    // Acquire lock WITH app handle so any sync queued during Verify runs automatically on drop,
    // UNLESS the user cancels (or app exits/updates).
    let Some(lock_guard) = state.try_lock_cloud(&profile_id, Some(app.clone()), None) else {
        return Err("A Google Drive sync or verify is already running for this profile.".into());
    };
    // Load failures after cancellation must run suppression first (bare `?`
    // would let the guard drop resurrect a queued sync despite the cancel).
    let cancel_suppress = |lk: &ProfileLockGuard| {
        if cancel_reg.token.is_cancelled() {
            lk.suppress_followup_on_cancel();
        }
    };
    let settings = match state.db.load_settings() {
        Ok(s) => s,
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    let profile = match state.db.get_cloud_profile(&profile_id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            cancel_suppress(&lock_guard);
            return Err("Cloud profile not found".into());
        }
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    let Some(_write_roots_guard) =
        state.try_register_write_roots(&[PathBuf::from(profile.local_root.trim())])
    else {
        if cancel_reg.token.is_cancelled() {
            lock_guard.suppress_followup_on_cancel();
        }
        return Err(
            "Cannot verify this Google Drive profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    };
    let db = state.db.clone();
    let conf = state.paths.rclone_config_path.clone();
    let cancel = cancel_reg.token.clone();
    let pending_snap = (
        profile.pending_upload_count,
        profile.pending_download_count,
        profile.pending_bytes,
    );

    let join_result = tokio::task::spawn_blocking(move || {
        let _write_roots_guard = _write_roots_guard;
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        verify_cloud_profile_cancellable(
            &profile,
            &db,
            settings.rclone_path_override.as_deref(),
            &conf,
            deep_md5,
            &cancel,
        )
    })
    .await;

    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
    }
    match join_result {
        Ok(Ok(report)) => {
            let _ = app.emit("profiles-updated", ());
            Ok(report)
        }
        Ok(Err(e)) => {
            if !cancel_reg.token.is_cancelled() {
                let (pu, pd, pb) = state
                    .db
                    .get_cloud_profile(&profile_id)
                    .ok()
                    .flatten()
                    .map(|p| {
                        (
                            p.pending_upload_count,
                            p.pending_download_count,
                            p.pending_bytes,
                        )
                    })
                    .unwrap_or(pending_snap);
                let _ = state.db.update_cloud_freshness(
                    &profile_id,
                    false,
                    false,
                    "failed",
                    Some(&e.to_string()),
                    pu,
                    pd,
                    pb,
                );
                let _ = app.emit("profiles-updated", ());
            }
            Err(map_err(e))
        }
        Err(e) => {
            if !cancel_reg.token.is_cancelled() {
                // Re-read pending counts (verify may have persisted fresher
                // ones before panicking); snapshot only as fallback.
                let (pu, pd, pb) = state
                    .db
                    .get_cloud_profile(&profile_id)
                    .ok()
                    .flatten()
                    .map(|p| {
                        (
                            p.pending_upload_count,
                            p.pending_download_count,
                            p.pending_bytes,
                        )
                    })
                    .unwrap_or(pending_snap);
                let _ = state.db.update_cloud_freshness(
                    &profile_id,
                    false,
                    false,
                    "failed",
                    Some("verify worker panicked"),
                    pu,
                    pd,
                    pb,
                );
                let _ = app.emit("profiles-updated", ());
            }
            Err(e.to_string())
        }
    }
}

#[tauri::command]
pub async fn sync_cloud_cmd(
    app: AppHandle,
    state: State<'_, AppState>,
    profile_id: String,
    restore_mode: bool,
) -> Result<CloudSyncResult, String> {
    let Some(cancel_reg) = state.try_register_cancel(&format!("cloud:{profile_id}")) else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let Some(lock_guard) = state.try_lock_cloud(
        &profile_id,
        Some(app.clone()),
        FollowupSpec::from_sync(true, restore_mode),
    ) else {
        return Err(
            "A Google Drive sync is already running for this profile. A follow-up pass has been queued."
                .into(),
        );
    };
    let lock_guard = Arc::new(lock_guard);

    let cancel_suppress = |lk: &ProfileLockGuard| {
        if cancel_reg.token.is_cancelled() {
            lk.suppress_followup_on_cancel();
        }
    };
    let settings = match state.db.load_settings() {
        Ok(s) => s,
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    let profile = match state.db.get_cloud_profile(&profile_id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            cancel_suppress(&lock_guard);
            return Err("Cloud profile not found".into());
        }
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    let Some(_write_roots_guard) =
        state.try_register_write_roots(&[PathBuf::from(profile.local_root.trim())])
    else {
        if cancel_reg.token.is_cancelled() {
            lock_guard.suppress_followup_on_cancel();
        }
        return Err(
            "Cannot sync this Google Drive profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    };
    let db = state.db.clone();
    let conf = state.paths.rclone_config_path.clone();
    let cancel = cancel_reg.token.clone();
    let shared_job_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let shared_job_id_inner = Arc::clone(&shared_job_id);
    let shared_had_pending = Arc::new(AtomicBool::new(false));
    let shared_had_pending_inner = Arc::clone(&shared_had_pending);
    let shared_had_restore = Arc::new(AtomicBool::new(false));
    let shared_had_restore_inner = Arc::clone(&shared_had_restore);
    let pending_snap = (
        profile.pending_upload_count,
        profile.pending_download_count,
        profile.pending_bytes,
    );
    let lock_guard_inner = Arc::clone(&lock_guard);
    let app_join = app.clone();

    let join_result = tokio::task::spawn_blocking(move || -> anyhow::Result<CloudSyncResult> {
        let shared_job_id = shared_job_id_inner;
        let shared_had_pending = shared_had_pending_inner;
        let shared_had_restore = shared_had_restore_inner;
        let _write_roots_guard = _write_roots_guard;
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        let kind = if restore_mode {
            "cloud_restore"
        } else {
            "cloud_sync"
        };
        let title = if restore_mode {
            format!("Restore from Drive: {}", profile.name)
        } else {
            format!("Google Drive Sync: {}", profile.name)
        };
        let job_id = db.create_job(kind, &title, 0, 0)?;
        *shared_job_id.lock() = Some(job_id.clone());
        if !restore_mode {
            // This run satisfies any queued normal-sync follow-up; snapshot
            // it so a failure/panic can requeue the promise (bg parity).
            let had = lock_guard_inner.clear_pending_normal_sync();
            shared_had_pending.store(had, Ordering::SeqCst);
        } else {
            // Consume a queued RESTORE follow-up too: this manual restore
            // IS that pass — leaving the entry queued ran it twice.
            let had = lock_guard_inner.clear_pending_restore_mode();
            shared_had_restore.store(had, Ordering::SeqCst);
        }
        let _exact_cancel = app
            .try_state::<AppState>()
            .map(|st| st.register_cancel_exact(job_id.clone(), cancel.clone()));
        let app_p = app.clone();
        let jid_p = job_id.clone();

        let out = sync_cloud_profile_with_progress(
            &profile,
            &db,
            &settings,
            &conf,
            restore_mode,
            &cancel,
            move |u| {
                let _ = app_p.emit(
                    "job-progress",
                    JobProgressEvent {
                        job_id: jid_p.clone(),
                        job_kind: "cloud".into(),
                        stage: "cloud".into(),
                        message: u.message,
                        files_done: u.files_done,
                        files_total: u.files_total,
                        bytes_done: u.bytes_done,
                        bytes_total: u.bytes_total,
                        speed_bps: u.speed_bps,
                    },
                );
            },
        );
        match out {
            Ok(s) => {
                finish_job_bounded(
                    &db,
                    &job_id,
                    if s.failed_count > 0 || s.conflicts_count > 0 {
                        "partial"
                    } else {
                        "succeeded"
                    },
                    (s.uploaded_count + s.downloaded_count + s.backfill_replaced_count) as i64,
                    (s.skipped_tombstones + s.skipped_duplicates) as i64,
                    (s.failed_count + s.conflicts_count) as i64,
                    s.bytes_transferred as i64,
                    serde_json::to_string(&s).ok().as_deref(),
                    None,
                );
                // Not-clean outcome with a consumed follow-up: requeue so
                // the promise survives for a later retry (bg parity).
                let clean = s.failed_count == 0
                    && s.conflicts_count == 0
                    && s.skipped_duplicates == 0
                    && s.remote_root_exists;
                if !clean && !cancel.is_cancelled() {
                    if shared_had_pending.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_normal_sync();
                    }
                    if shared_had_restore.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_restore_mode();
                    }
                }
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Ok(s)
            }
            Err(e) => {
                if !cancel.is_cancelled() {
                    if shared_had_pending.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_normal_sync();
                    }
                    if shared_had_restore.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_restore_mode();
                    }
                    let (pu, pd, pb) = db
                        .get_cloud_profile(&profile.id)
                        .ok()
                        .flatten()
                        .map(|p| {
                            (
                                p.pending_upload_count,
                                p.pending_download_count,
                                p.pending_bytes,
                            )
                        })
                        .unwrap_or((
                            profile.pending_upload_count,
                            profile.pending_download_count,
                            profile.pending_bytes,
                        ));
                    let _ = db.update_cloud_freshness(
                        &profile.id,
                        false,
                        false,
                        "failed",
                        Some(&e.to_string()),
                        pu,
                        pd,
                        pb,
                    );
                }
                let st = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                finish_job_bounded(&db, &job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Err(e)
            }
        }
    })
    .await;

    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
    }
    match join_result {
        Ok(r) => r.map_err(map_err),
        Err(e) => {
            if let Some(jid) = shared_job_id.lock().clone() {
                let st = if cancel_reg.token.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                let _ =
                    finish_job_bounded(&state.db, &jid, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app_join.emit("jobs-updated", Some(jid));
            }
            // Freshness OUTSIDE the job gate (a panic before create_job must
            // still mark failed) with the pre-run pending snapshot as
            // fallback — never zero real counts on a transient re-read miss.
            if !cancel_reg.token.is_cancelled() {
                if shared_had_pending.load(Ordering::SeqCst) {
                    lock_guard.requeue_normal_sync();
                }
                if shared_had_restore.load(Ordering::SeqCst) {
                    lock_guard.requeue_restore_mode();
                }
                let (pu, pd, pb) = state
                    .db
                    .get_cloud_profile(&profile_id)
                    .ok()
                    .flatten()
                    .map(|p| {
                        (
                            p.pending_upload_count,
                            p.pending_download_count,
                            p.pending_bytes,
                        )
                    })
                    .unwrap_or(pending_snap);
                let _ = state.db.update_cloud_freshness(
                    &profile_id,
                    false,
                    false,
                    "failed",
                    Some("sync worker panicked"),
                    pu,
                    pd,
                    pb,
                );
            }
            // Re-check AFTER the requeues above: a cancel landing between
            // the gate check and queueing must still suppress (bg parity) —
            // otherwise the just-requeued follow-up spawns on guard drop.
            if cancel_reg.token.is_cancelled() {
                lock_guard.suppress_followup_on_cancel();
            }
            let _ = app_join.emit("profiles-updated", ());
            Err(e.to_string())
        }
    }
}

// ── External Drive Backup Commands ───────────────────────────────────────────

#[tauri::command]
pub fn list_external_profiles(state: State<'_, AppState>) -> Result<Vec<ExternalProfile>, String> {
    state.db.list_external_profiles().map_err(map_err)
}

#[tauri::command]
pub fn save_external_profile(
    app: AppHandle,
    state: State<'_, AppState>,
    mut profile: ExternalProfile,
) -> Result<String, String> {
    profile.id = profile.id.trim().to_string();
    profile.name = profile.name.trim().to_string();
    let edit_lock = if !profile.id.is_empty() {
        let Some(g) = state.try_lock_external(&profile.id, Some(app), None) else {
            return Err(
                "Cannot edit an external drive profile while it is actively syncing or verifying."
                    .into(),
            );
        };
        Some(g)
    } else {
        None
    };
    profile.local_root = profile.local_root.trim().to_string();
    if profile.name.is_empty()
        || profile.local_root.is_empty()
        || profile.volume_label.trim().is_empty()
    {
        return Err("Profile name, local folder root, and drive label are required.".into());
    }
    validate_local_root_str(&profile.local_root)?;
    if profile.volume_uuid.trim().is_empty() {
        return Err(
            "Choose the exact drive from the connected drives list before saving (label-only matching can pick the wrong drive)."
                .into(),
        );
    }
    if profile.relative_dest_path.trim().is_empty() {
        return Err("Backup folder path on the drive is required.".into());
    }
    truongsync_sync::cloud::validate_relative_segments(
        &profile.relative_dest_path,
        "Backup folder path",
    )
    .map_err(map_err)?;
    if profile.relative_dest_path.trim().starts_with(['/', '\\']) {
        return Err("Backup folder path must be relative to the drive root.".into());
    }
    // '.' (or './') would flatten onto the whole drive root at resolve time.
    let dest_trimmed = profile.relative_dest_path.trim().to_string();
    let has_real_segment = dest_trimmed
        .split(['/', '\\'])
        .any(|s| !s.is_empty() && s != ".");
    if !has_real_segment {
        return Err(
            "Backup folder path must name a folder inside the drive, not the drive root itself."
                .into(),
        );
    }
    profile.relative_dest_path = dest_trimmed;
    profile.direction = match profile.direction.trim().to_ascii_lowercase().as_str() {
        "" | "two_way_additive" => "two_way_additive".into(),
        "push_only" => "push_only".into(),
        other => {
            return Err(format!(
                "Invalid sync direction '{other}'; expected 'two_way_additive' or 'push_only'."
            ))
        }
    };
    profile.schedule_mode = profile.schedule_mode.trim().to_string();
    profile.schedule_value = profile.schedule_value.trim().to_string();
    profile.schedule_action = profile.schedule_action.trim().to_string();
    validate_schedule_for_kind("external", &profile.schedule_mode, &profile.schedule_value)?;
    if !matches!(profile.schedule_action.as_str(), "check" | "sync") {
        return Err("Schedule action must be 'check' or 'sync'.".into());
    }
    profile.stale_after_days = profile.stale_after_days.clamp(1, 3650);
    let saved = state
        .db
        .upsert_external_profile(&profile)
        .map_err(map_err)?;
    if !profile.enabled || profile.schedule_mode != "on_connect" {
        state.deferred_on_connect.lock().remove(&saved);
    } else if truongsync_sync::external::resolve_external_target(&profile).is_some() {
        // Enabled on_connect with the drive already plugged in: seed the
        // deferred run (no arrival event will ever fire for this connection).
        state.deferred_on_connect.lock().insert(saved.clone());
    }
    if !profile.enabled {
        if let Some(ref g) = edit_lock {
            g.suppress_followup_on_cancel();
        }
    }
    Ok(saved)
}

#[tauri::command]
pub fn delete_external_profile(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let id = id.trim();
    let Some(del_lock) = state.try_lock_external(id, None, None) else {
        return Err(
            "Cannot delete an external drive profile while it is actively syncing or verifying."
                .into(),
        );
    };
    state.db.delete_external_profile(id).map_err(map_err)?;
    // Suppress any queued follow-up: the profile is gone and this guard has
    // no AppHandle to drain it on drop (mirrors delete_cloud_profile).
    del_lock.suppress_followup_on_cancel();
    state.deferred_on_connect.lock().remove(id);
    Ok(())
}

#[tauri::command]
pub async fn verify_external_cmd(
    app: AppHandle,
    state: State<'_, AppState>,
    profile_id: String,
    deep_md5: bool,
) -> Result<ExternalVerifyReport, String> {
    let Some(cancel_reg) = state.try_register_cancel(&format!("verify-ext:{profile_id}")) else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let Some(lock_guard) = state.try_lock_external(&profile_id, Some(app.clone()), None) else {
        return Err("An external drive sync or verify is already running for this profile.".into());
    };
    let cancel_suppress = |lk: &ProfileLockGuard| {
        if cancel_reg.token.is_cancelled() {
            lk.suppress_followup_on_cancel();
        }
    };
    let profile = match state.db.get_external_profile(&profile_id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            cancel_suppress(&lock_guard);
            return Err("External drive profile not found".into());
        }
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    let settings = match state.db.load_settings() {
        Ok(s) => s,
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    let mut write_roots = vec![PathBuf::from(profile.local_root.trim())];
    // Snapshot the canonical claimed root at registration (when connected);
    // the worker re-resolves and bails on mismatch instead of scanning an
    // unclaimed remount. Claimed=None (disconnected) falls through to the
    // verify call's own disconnected report.
    let mut claimed_ext_root: Option<PathBuf> = None;
    if let Some((_, ext_root)) = truongsync_sync::external::resolve_external_target(&profile) {
        claimed_ext_root = Some(canonical_or_norm(&ext_root));
        write_roots.push(ext_root);
    }
    let Some(_write_roots_guard) = state.try_register_write_roots(&write_roots) else {
        if cancel_reg.token.is_cancelled() {
            lock_guard.suppress_followup_on_cancel();
        }
        return Err(
            "Cannot access this external backup profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    };
    let db = state.db.clone();
    let cancel = cancel_reg.token.clone();
    let pending_snap = (
        profile.pending_push_count,
        profile.pending_pull_count,
        profile.pending_bytes,
    );
    let join_result = tokio::task::spawn_blocking(move || -> anyhow::Result<ExternalVerifyReport> {
        let _write_roots_guard = _write_roots_guard;
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        {
            let now = truongsync_sync::external::resolve_external_target(&profile)
                .map(|(_, d)| canonical_or_norm(&d));
            match (&claimed_ext_root, &now) {
                (Some(claimed), Some(n)) if paths_equal_folded(claimed, n) => {}
                (None, None) => {
                    // Disconnected at both points: synthesize the
                    // disconnected report HERE. Falling through to the
                    // callee would re-resolve a third time and could scan
                    // a newly-mounted drive whose root was never claimed.
                    return Ok(ExternalVerifyReport {
                        profile_id: profile.id.clone(),
                        checked_at: chrono::Utc::now().to_rfc3339(),
                        volume_connected: false,
                        mounted_path: None,
                        local_file_count: 0,
                        external_file_count: 0,
                        up_to_date_count: 0,
                        to_push: Vec::new(),
                        to_pull: Vec::new(),
                        tombstoned_local: Vec::new(),
                        backfill_updates: Vec::new(),
                        conflicts: Vec::new(),
                        ignored_mac_metadata_count: 0,
                        pending_bytes: 0,
                    });
                }
                // Claimed↔now mismatch (including disconnected-at-registration
                // but connected now): the root was never write-roots claimed —
                // verify mutates the manifest, so refuse to scan unclaimed.
                _ => {
                    anyhow::bail!(
                        "External drive '{}' changed between registration and verify start; refusing to scan an unclaimed volume.",
                        profile.volume_label
                    );
                }
            }
        }
        verify_external_profile_cancellable(&profile, &db, deep_md5, &cancel)
    })
    .await;
    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
    }
    match join_result {
        Ok(Ok(report)) => {
            let _ = app.emit("profiles-updated", ());
            Ok(report)
        }
        Ok(Err(e)) => {
            if !cancel_reg.token.is_cancelled() {
                let (pp, pu, pb) = state
                    .db
                    .get_external_profile(&profile_id)
                    .ok()
                    .flatten()
                    .map(|p| (p.pending_push_count, p.pending_pull_count, p.pending_bytes))
                    .unwrap_or(pending_snap);
                let _ = state.db.update_external_freshness(
                    &profile_id,
                    false,
                    false,
                    "failed",
                    Some(&e.to_string()),
                    pp,
                    pu,
                    pb,
                );
                let _ = app.emit("profiles-updated", ());
            }
            Err(map_err(e))
        }
        Err(e) => {
            if !cancel_reg.token.is_cancelled() {
                // Re-read first (verify may have persisted fresher counts
                // before panicking); registration snapshot only as fallback
                // — never overwrite newer state with the stale snapshot.
                let (pp, pu, pb) = state
                    .db
                    .get_external_profile(&profile_id)
                    .ok()
                    .flatten()
                    .map(|p| (p.pending_push_count, p.pending_pull_count, p.pending_bytes))
                    .unwrap_or(pending_snap);
                let _ = state.db.update_external_freshness(
                    &profile_id,
                    false,
                    false,
                    "failed",
                    Some("verify worker panicked"),
                    pp,
                    pu,
                    pb,
                );
                let _ = app.emit("profiles-updated", ());
            }
            Err(e.to_string())
        }
    }
}

#[tauri::command]
pub async fn sync_external_cmd(
    app: AppHandle,
    state: State<'_, AppState>,
    profile_id: String,
    restore_mode: bool,
) -> Result<ExternalSyncResult, String> {
    let Some(cancel_reg) = state.try_register_cancel(&format!("ext:{profile_id}")) else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let Some(lock_guard) = state.try_lock_external(
        &profile_id,
        Some(app.clone()),
        FollowupSpec::from_sync(true, restore_mode),
    ) else {
        return Err(
            "An external drive sync is already running for this profile. A follow-up pass has been queued."
                .into(),
        );
    };
    let lock_guard = Arc::new(lock_guard);

    let cancel_suppress = |lk: &ProfileLockGuard| {
        if cancel_reg.token.is_cancelled() {
            lk.suppress_followup_on_cancel();
        }
    };
    let settings = match state.db.load_settings() {
        Ok(s) => s,
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    let profile = match state.db.get_external_profile(&profile_id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            cancel_suppress(&lock_guard);
            return Err("External drive profile not found".into());
        }
        Err(e) => {
            cancel_suppress(&lock_guard);
            return Err(map_err(e));
        }
    };
    // Single resolve shared by the connected check, write-roots, and the
    // claimed snapshot (a second resolve reopened the disconnect window).
    let resolved_target = truongsync_sync::external::resolve_external_target(&profile);
    let Some((_, ext_root)) = resolved_target else {
        if cancel_reg.token.is_cancelled() {
            lock_guard.suppress_followup_on_cancel();
        }
        return Err(format!(
            "External drive '{}' is not connected. Plug it in and try again.",
            profile.volume_label
        ));
    };
    let claimed_ext_root = canonical_or_norm(&ext_root);
    let write_roots = vec![PathBuf::from(profile.local_root.trim()), ext_root];
    let Some(_write_roots_guard) = state.try_register_write_roots(&write_roots) else {
        if cancel_reg.token.is_cancelled() {
            lock_guard.suppress_followup_on_cancel();
        }
        return Err(
            "Cannot access this external backup profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    };
    let db = state.db.clone();
    let cancel = cancel_reg.token.clone();
    let pending_snap = (
        profile.pending_push_count,
        profile.pending_pull_count,
        profile.pending_bytes,
    );
    let shared_job_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let shared_job_id_inner = Arc::clone(&shared_job_id);
    let shared_had_pending = Arc::new(AtomicBool::new(false));
    let shared_had_pending_inner = Arc::clone(&shared_had_pending);
    let shared_had_restore = Arc::new(AtomicBool::new(false));
    let shared_had_restore_inner = Arc::clone(&shared_had_restore);
    let lock_guard_inner = Arc::clone(&lock_guard);
    let app_join = app.clone();

    let join_result = tokio::task::spawn_blocking(move || -> anyhow::Result<ExternalSyncResult> {
        let shared_job_id = shared_job_id_inner;
        let shared_had_pending = shared_had_pending_inner;
        let shared_had_restore = shared_had_restore_inner;
        let _write_roots_guard = _write_roots_guard;
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        {
            // claimed_ext_root was canonicalized at REGISTRATION time, so a
            // junction repoint in between is detected (both-sides-lazy
            // canonicalization would follow the repoint and pass).
            let now = truongsync_sync::external::resolve_external_target(&profile)
                .map(|(_, d)| canonical_or_norm(&d));
            match &now {
                Some(n) if paths_equal_folded(&claimed_ext_root, n) => {}
                _ => {
                    anyhow::bail!(
                        "External drive '{}' changed between registration and sync start; refusing to write to an unclaimed volume.",
                        profile.volume_label
                    );
                }
            }
        }
        let kind = if restore_mode {
            "external_restore"
        } else {
            "external_sync"
        };
        let title = if restore_mode {
            format!("Restore from External: {}", profile.name)
        } else {
            format!("External Drive Sync: {}", profile.name)
        };
        let job_id = db.create_job(kind, &title, 0, 0)?;
        *shared_job_id.lock() = Some(job_id.clone());
        if !restore_mode && lock_guard_inner.clear_pending_normal_sync() {
            shared_had_pending.store(true, Ordering::SeqCst);
        }
        if restore_mode && lock_guard_inner.clear_pending_restore_mode() {
            shared_had_restore.store(true, Ordering::SeqCst);
        }
        let _exact_cancel = app
            .try_state::<AppState>()
            .map(|st| st.register_cancel_exact(job_id.clone(), cancel.clone()));
        let _ = app.emit(
            "job-progress",
            JobProgressEvent {
                job_id: job_id.clone(),
                job_kind: "external".into(),
                stage: "external".into(),
                message: format!("Scanning {}…", profile.name),
                files_done: 0,
                files_total: 0,
                bytes_done: 0,
                bytes_total: 0,
                speed_bps: 0,
            },
        );
        let app_p = app.clone();
        let jid_p = job_id.clone();

        // Second claimed-root recheck immediately before the callee (the
        // first ran before job creation): a remount in the gap must not
        // redirect writes to an unclaimed tree, and the bail must finish
        // the just-created job row failed rather than stranding it.
        {
            let now = truongsync_sync::external::resolve_external_target(&profile)
                .map(|(_, d)| canonical_or_norm(&d));
            let intact = now
                .as_ref()
                .is_some_and(|n| paths_equal_folded(&claimed_ext_root, n));
            if !intact {
                finish_job_bounded(
                    &db,
                    &job_id,
                    "failed",
                    0,
                    0,
                    1,
                    0,
                    None,
                    Some("External drive changed before sync start"),
                );
                anyhow::bail!(
                    "External drive '{}' changed between registration and sync start; refusing to write to an unclaimed volume.",
                    profile.volume_label
                );
            }
        }

        let out = sync_external_profile(
            &profile,
            &db,
            &settings,
            restore_mode,
            &cancel,
            move |msg, done, total, bytes| {
                let _ = app_p.emit(
                    "job-progress",
                    JobProgressEvent {
                        job_id: jid_p.clone(),
                        job_kind: "external".into(),
                        stage: "external".into(),
                        message: msg.to_string(),
                        files_done: done,
                        files_total: total,
                        bytes_done: bytes,
                        bytes_total: 0,
                        speed_bps: 0,
                    },
                );
            },
        );
        match out {
            Ok(s) => {
                for (rel, msg) in &s.failures {
                    let _ = db.add_job_item(&job_id, "external", rel, None, "failed", 0, Some(msg));
                }
                finish_job_bounded(
                    &db,
                    &job_id,
                    if s.failed_count > 0 || s.conflicts_count > 0 {
                        "partial"
                    } else {
                        "succeeded"
                    },
                    (s.pushed_count + s.pulled_count + s.backfill_replaced_count) as i64,
                    0,
                    (s.failed_count + s.conflicts_count) as i64,
                    s.bytes_transferred as i64,
                    serde_json::to_string(&s).ok().as_deref(),
                    None,
                );
                if (s.failed_count > 0 || s.conflicts_count > 0) && !cancel.is_cancelled() {
                    if shared_had_pending.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_normal_sync();
                    }
                    if shared_had_restore.load(Ordering::SeqCst) {
                        lock_guard_inner.requeue_restore_mode();
                    }
                }
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Ok(s)
            }
            Err(e) => {
                if !cancel.is_cancelled() {
                    let (pp, pu, pb) = db
                        .get_external_profile(&profile.id)
                        .ok()
                        .flatten()
                        .map(|p| {
                            (
                                p.pending_push_count,
                                p.pending_pull_count,
                                p.pending_bytes,
                            )
                        })
                        .unwrap_or((
                            profile.pending_push_count,
                            profile.pending_pull_count,
                            profile.pending_bytes,
                        ));
                    let _ = db.update_external_freshness(
                        &profile.id,
                        false,
                        false,
                        "failed",
                        Some(&e.to_string()),
                        pp,
                        pu,
                        pb,
                    );
                }
                let st = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                finish_job_bounded(&db, &job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                if !cancel.is_cancelled() && shared_had_pending.load(Ordering::SeqCst) {
                    lock_guard_inner.requeue_normal_sync();
                }
                if !cancel.is_cancelled() && shared_had_restore.load(Ordering::SeqCst) {
                    lock_guard_inner.requeue_restore_mode();
                }
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Err(e)
            }
        }
    })
    .await;

    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
    }
    let res = match join_result {
        Ok(r) => r,
        Err(e) => {
            if let Some(jid) = shared_job_id.lock().clone() {
                let st = if cancel_reg.token.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                let _ =
                    finish_job_bounded(&state.db, &jid, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app_join.emit("jobs-updated", Some(jid));
            }
            // Freshness write is NOT gated on a job id existing (a panic
            // before create_job must still mark the profile failed), and
            // pending counts fall back to the pre-run snapshot, never zeros.
            if !cancel_reg.token.is_cancelled() {
                if shared_had_pending.load(Ordering::SeqCst) {
                    lock_guard.requeue_normal_sync();
                }
                if shared_had_restore.load(Ordering::SeqCst) {
                    lock_guard.requeue_restore_mode();
                }
                let (pp, pu, pb) = state
                    .db
                    .get_external_profile(&profile_id)
                    .ok()
                    .flatten()
                    .map(|p| (p.pending_push_count, p.pending_pull_count, p.pending_bytes))
                    .unwrap_or(pending_snap);
                let _ = state.db.update_external_freshness(
                    &profile_id,
                    false,
                    false,
                    "failed",
                    Some("sync worker panicked"),
                    pp,
                    pu,
                    pb,
                );
            } else {
                // Mirror the success-path deferred cleanup: a cancelled
                // panic must not leave a seeded deferred entry behind.
                state.deferred_on_connect.lock().remove(&profile_id);
            }
            let _ = app_join.emit("profiles-updated", ());
            return Err(e.to_string());
        }
    };
    if (!restore_mode
        && res
            .as_ref()
            .is_ok_and(|s| s.failed_count == 0 && s.conflicts_count == 0))
        || cancel_reg.token.is_cancelled()
    {
        state.deferred_on_connect.lock().remove(&profile_id);
    }
    res.map_err(map_err)
}

// ── Jobs & Window Controls ───────────────────────────────────────────────────

#[tauri::command]
pub fn list_jobs(state: State<'_, AppState>, limit: Option<i64>) -> Result<Vec<JobRecord>, String> {
    state.db.list_jobs(limit.unwrap_or(100)).map_err(map_err)
}

#[tauri::command]
pub fn list_job_items(
    state: State<'_, AppState>,
    job_id: String,
    limit: Option<i64>,
) -> Result<Vec<JobItemRecord>, String> {
    state
        .db
        .list_job_items(&job_id, limit.unwrap_or(500))
        .map_err(map_err)
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateFeedStatus {
    pub available: bool,
    pub version: Option<String>,
    pub notes: Option<String>,
}

/// Checks the configured GitHub Releases Tauri updater feed and returns update availability metadata.
#[tauri::command]
pub async fn check_update_feed(app: AppHandle) -> Result<UpdateFeedStatus, String> {
    use tauri_plugin_updater::UpdaterExt;

    let updater = match app
        .updater_builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
    {
        Ok(updater) => updater,
        Err(err) => {
            tracing::debug!("updater unavailable: {err}");
            return Ok(UpdateFeedStatus {
                available: false,
                version: None,
                notes: Some(format!("Updater unavailable: {err}")),
            });
        }
    };

    match updater.check().await {
        Ok(Some(update)) => Ok(UpdateFeedStatus {
            available: true,
            version: Some(update.version),
            notes: update.body,
        }),
        Ok(None) => Ok(UpdateFeedStatus {
            available: false,
            version: None,
            notes: None,
        }),
        Err(err) => {
            tracing::debug!("update feed check failed: {err}");
            Ok(UpdateFeedStatus {
                available: false,
                version: None,
                notes: Some(format!("Update feed unavailable: {err}")),
            })
        }
    }
}

/// RAII guard for the post-update relaunch marker: removes the marker on
/// drop unless disarmed (disarmed only after a successful install, when
/// the marker must survive into the relaunched instance). Covers panic/
/// early-return paths between marker write and install completion; the
/// marker also carries the target version so a stranded marker from an
/// aborted install is discarded at next startup.
struct PostUpdateMarkerGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for PostUpdateMarkerGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Downloads and installs a signed desktop update while guarding against concurrent installs,
/// cancelling active background jobs cleanly, and marking a clean post-update relaunch.
#[tauri::command]
pub async fn install_native_update(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;

    let Some(_update_guard) = state.try_lock_update() else {
        return Err("An update installation is already in progress.".into());
    };

    let exit_handle = app.clone();
    let updater = app
        .updater_builder()
        // Generous TOTAL timeout (plugin timeout includes body streaming):
        // a stalled feed must not hold the update lock (and quit hostage)
        // forever, while slow-but-healthy downloads still complete.
        .timeout(std::time::Duration::from_secs(600))
        .on_before_exit(move || {
            // Drain ONLY: begin_shutdown/cleanup_before_exit here were
            // irreversible — on Windows this hook runs BEFORE ShellExecute,
            // so an installer-launch failure left the app hidden, tray-less,
            // and permanently quiescing. The pre-install drain + quiesce
            // guard below provide the protection on every platform.
            if let Some(st) = exit_handle.try_state::<AppState>() {
                st.cancel_all_and_wait(std::time::Duration::from_secs(3));
            }
        })
        .build()
        .map_err(|e| format!("Updater unavailable: {e}"))?;

    // Check with a short cap + quit responsiveness (the builder timeout is
    // sized for downloads): poll in slices, abort on a quit claim.
    let mut check_fut = Box::pin(updater.check());
    let check_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let checked = loop {
        match tokio::time::timeout(std::time::Duration::from_millis(200), &mut check_fut).await {
            Ok(r) => break r,
            Err(_) => {
                if state.is_shutting_down() {
                    return Err("Update check aborted: quit in progress.".into());
                }
                if std::time::Instant::now() >= check_deadline {
                    return Err("Failed to check for updates: timed out after 30s.".into());
                }
            }
        }
    };
    let Some(update) = checked.map_err(|e| format!("Failed to check for updates: {e}"))? else {
        return Err("No update available.".to_string());
    };

    let marker_path = state.paths.data_dir.join("post_update_relaunch");

    let downloaded = Arc::new(AtomicU64::new(0));
    let last_emitted = Arc::new(AtomicU64::new(0));
    let progress_app = app.clone();
    let finish_app = app.clone();
    let dl_counter = Arc::clone(&downloaded);
    let emit_counter = Arc::clone(&last_emitted);

    let mut dl_fut = Box::pin(update.download(
        move |chunk_len, content_length| {
            let total_dl =
                dl_counter.fetch_add(chunk_len as u64, Ordering::Relaxed) + chunk_len as u64;
            let prev = emit_counter.load(Ordering::Relaxed);
            let should_emit = total_dl.saturating_sub(prev) >= 256 * 1024
                || content_length.is_some_and(|total| total_dl >= total);
            if should_emit {
                emit_counter.store(total_dl, Ordering::Relaxed);
                let _ = progress_app.emit(
                    "desktop-update-progress",
                    serde_json::json!({
                        "downloaded": total_dl,
                        "total": content_length,
                        "finished": false,
                    }),
                );
            }
        },
        move || {
            // Marker is written later, immediately before install (after
            // drain): on_download_finish fires BEFORE signature verify,
            // so a crash/Cmd+Q there would strand a stale marker that
            // suppresses the next launch's import/autostart-hide.
            let _ = finish_app.emit(
                "desktop-update-progress",
                serde_json::json!({
                    "downloaded": downloaded.load(Ordering::Relaxed),
                    "total": serde_json::Value::Null,
                    "finished": true,
                }),
            );
        },
    ));
    // Poll the download in slices so a quit claim aborts it promptly (no
    // marker/drain has happened yet, so aborting here is clean).
    let dl_result = loop {
        match tokio::time::timeout(std::time::Duration::from_millis(250), &mut dl_fut).await {
            Ok(r) => break r,
            Err(_) => {
                if state.is_shutting_down() {
                    return Err("Update download aborted: quit in progress.".into());
                }
            }
        }
    };
    let bytes = match dl_result {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_file(&marker_path);
            return Err(format!("Failed to download update: {e}"));
        }
    };

    // Quiesce new background launches & stop active sidecar jobs (rclone / exiftool) BEFORE
    // replacing the app bundle on disk so macOS bundle swaps never race running sidecars.
    // The RAII guard automatically clears quiescing if `update.install(bytes)` returns `Err`.
    // Entering quiesce atomically marks the installing phase under
    // shutdown_lock: a quit claim that wins first (None here) aborts the
    // update cleanly; from here on quit claims are refused.
    let Some(_quiesce_guard) = state.enter_quiesce_guard() else {
        return Err("Quit in progress; update aborted before install.".into());
    };
    let cancel_app = app.clone();
    let drained = tokio::task::spawn_blocking(move || {
        if let Some(st) = cancel_app.try_state::<AppState>() {
            // Grace first: let in-flight jobs finish naturally for up to 2s
            // WITHOUT cancelling — an aborted update must not destroy work
            // that was about to complete anyway. Escalate only after that.
            let grace_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while std::time::Instant::now() < grace_deadline && !st.active_cancels.lock().is_empty()
            {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            st.cancel_all_and_wait(std::time::Duration::from_secs(3))
        } else {
            false
        }
    })
    .await
    .unwrap_or(false);
    if !drained {
        let _ = std::fs::remove_file(&marker_path);
        return Err(
            "Background jobs did not stop in time; running jobs were stopped. Update aborted before install."
                .into(),
        );
    }

    // A quit claimed during download/drain wins: abort before install.
    if state.is_shutting_down() {
        let _ = std::fs::remove_file(&marker_path);
        return Err("Quit in progress; update aborted before install.".into());
    }

    // Write the one-shot relaunch marker only now (verified bytes in hand,
    // jobs drained, immediately before install), version-stamped so a
    // stranded marker from an aborted install is discarded at next start.
    // The RAII guard removes it on every failure/panic exit below.
    if let Err(e) = std::fs::write(&marker_path, &update.version) {
        let _ = std::fs::remove_file(&marker_path);
        return Err(format!(
            "Failed to write the post-update relaunch marker ({e}); running jobs were stopped. Update aborted before install."
        ));
    }
    let mut marker_guard = PostUpdateMarkerGuard {
        path: marker_path.clone(),
        armed: true,
    };

    if let Err(e) = update.install(bytes) {
        return Err(format!(
            "Failed to install update: {e}; running jobs were stopped."
        ));
    }
    marker_guard.armed = false;

    state.begin_shutdown();
    // Release the update/quiesce flags BEFORE relaunch: app.restart() (the
    // fallback path) requests exit, which the ExitRequested guard would
    // otherwise block while update_running is still set — deadlocking the
    // restart on a worker thread forever.
    drop(_update_guard);
    drop(_quiesce_guard);
    relaunch_after_update(&app);
}

/// Restarts the app after installing an update without spawning a duplicate macOS Dock icon.
///
/// Tauri's built-in `app.restart()` runs `/usr/bin/open -n <bundle>` *before* the old process
/// exits, causing macOS Dock to create a second tile while the pinned tile is still held by the
/// exiting PID. On macOS we wait for this PID to exit first, refresh LaunchServices, and open
/// the `.app` bundle with plain `/usr/bin/open` (no `-n`) so the pinned Dock tile is reused.
fn relaunch_after_update(app: &AppHandle) -> ! {
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = tauri::process::current_binary(&app.env()) {
            if let Some(bundle_root) = macos_app_bundle_root(&exe) {
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                let pid = std::process::id().to_string();
                // Wait generously for THIS pid to die (the old 10s budget
                // fell into the alive branch, where `open -n` forwards to
                // the still-living single-instance host and is discarded).
                // Only once dead: plain open with retries, then -n once.
                let script = "pid=\"$1\"; app=\"$2\"; i=0; \
                              while [ \"$i\" -lt 600 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                sleep 0.05; i=$((i + 1)); \
                              done; \
                              /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f \"$app\" >/dev/null 2>&1 || true; \
                              if kill -0 \"$pid\" 2>/dev/null; then \
                                /usr/bin/open -n \"$app\" >/dev/null 2>&1 || true; \
                              else \
                                ok=0; j=0; \
                                while [ \"$j\" -lt 20 ]; do \
                                  if /usr/bin/open \"$app\" >/dev/null 2>&1; then ok=1; break; fi; \
                                  sleep 0.25; j=$((j + 1)); \
                                done; \
                                if [ \"$ok\" = \"0\" ]; then /usr/bin/open -n \"$app\" >/dev/null 2>&1 || true; fi; \
                              fi";
                let spawned = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("--")
                    .arg(&pid)
                    .arg(&bundle_root)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn();
                if spawned.is_ok() {
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
            }
        }
    }

    app.restart();
}

#[cfg(target_os = "macos")]
fn macos_app_bundle_root(exe: &Path) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::path::Component;

    let macos_dir = exe.parent()?;
    if macos_dir.components().next_back() != Some(Component::Normal(OsStr::new("MacOS"))) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.components().next_back() != Some(Component::Normal(OsStr::new("Contents"))) {
        return None;
    }
    let bundle_root = contents_dir.parent()?;
    if bundle_root.extension() != Some(OsStr::new("app")) {
        return None;
    }
    // AppTranslocation paths are deleted when this process exits — the
    // relaunch script would open a vanished bundle. Resolve the real
    // on-disk bundle via Spotlight in that case.
    if bundle_root.to_string_lossy().contains("AppTranslocation") {
        if let Ok(out) = std::process::Command::new("/usr/bin/mdfind")
            .args(["-name", "TruongSync.app"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let cand = line.trim();
                if cand.ends_with(".app") && Path::new(cand).is_dir() {
                    return Some(PathBuf::from(cand));
                }
            }
        }
    }
    Some(bundle_root.to_path_buf())
}
