//! Tauri IPC commands for TruongSync (Import, Geotag, Cloud Sync, External Backup, Activity, Settings).

use chrono::DateTime;
use parking_lot::{Condvar, Mutex};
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
    check_exiftool, is_tagged_copy, write_geotags_batch_with_hook, GeotagExecutionResult,
    ToolAvailability,
};
use truongsync_geo::gpx::{find_matching_gpx_files, load_gpx_files, WatchedGpxMatch};
use truongsync_geo::matcher::{build_geotag_plan, GeotagPlan, PhotoGpsMatch};
use truongsync_ingest::template::{list_or_init_year_categories, sanitize_segment};
use truongsync_ingest::transfer::{
    build_import_plan_with_options, execute_import_with_history, run_selected_preflight,
    scan_media_source_cancellable, CardScanResult, ImportExecutionResult, ImportPlanItem,
    PreflightReport, ShootAssignment,
};
use truongsync_ingest::volumes::{eject_volume, list_mounted_volumes, DetectedVolume};
use truongsync_sync::cloud::{
    check_rclone, connect_cloud_oauth, import_rclone_config, list_rclone_remotes,
    sync_cloud_profile_with_progress, validate_rclone_remote_name,
    verify_cloud_profile_cancellable, CloudSyncResult, CloudVerifyReport,
};
use truongsync_sync::external::{
    sync_external_profile, verify_external_profile_cancellable, ExternalSyncResult,
    ExternalVerifyReport,
};
use truongsync_sync::paths_overlap;

use crate::main_window::show as show_main_window;
use crate::power::{is_on_battery, SleepGuard};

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
enum LockKind {
    Cloud,
    External,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfilePhase {
    Exclusive,
    CloudScan,
    Uploading,
    DriveBackup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileRole {
    Running,
    Importing,
    Queued,
}

// A profile stays pinned from import preflight through its requested backup.
// Only an upload with a fixed file list may overlap additive local writes.
#[derive(Default)]
struct ProfileUse {
    running: Option<ProfilePhase>,
    importing: bool,
    queued: usize,
    changed_during_upload: bool,
    followup: Option<FollowupSpec>,
}

#[derive(Default)]
struct ProfileLockTable {
    active: Mutex<HashMap<String, ProfileUse>>,
    changed: Condvar,
}

/// RAII guard that guarantees per-profile locks are NEVER leaked on early error or panic,
/// and automatically triggers coalesced follow-up passes (running Restore and Normal Sync
/// sequentially when both were requested) unless the user explicitly cancelled the run.
pub struct ProfileLockGuard {
    table: Arc<ProfileLockTable>,
    kind: LockKind,
    key: String,
    role: ProfileRole,
    followup_app: Option<AppHandle>,
    suppress_followup: AtomicBool,
}

impl ProfileLockGuard {
    fn acquire(
        table: &Arc<ProfileLockTable>,
        kind: LockKind,
        key: &str,
        app: Option<AppHandle>,
        followup: Option<FollowupSpec>,
        role: ProfileRole,
    ) -> Option<Self> {
        let mut active = table.active.lock();
        if let Some(usage) = active.get_mut(key) {
            if role != ProfileRole::Importing
                || usage.importing
                || usage.running == Some(ProfilePhase::Exclusive)
            {
                if let Some(spec) = followup {
                    usage
                        .followup
                        .get_or_insert_with(Default::default)
                        .merge(spec);
                }
                return None;
            }
            usage.importing = true;
        } else {
            let mut usage = ProfileUse::default();
            if role == ProfileRole::Importing {
                usage.importing = true;
            } else {
                usage.running = Some(
                    if matches!(kind, LockKind::Cloud) && followup.is_some_and(|s| s.normal_sync) {
                        ProfilePhase::CloudScan
                    } else {
                        ProfilePhase::Exclusive
                    },
                );
            }
            active.insert(key.into(), usage);
        }
        Some(Self {
            table: Arc::clone(table),
            kind,
            key: key.into(),
            role,
            followup_app: app,
            suppress_followup: AtomicBool::new(false),
        })
    }

    fn mark_uploading(&self) {
        let mut active = self.table.active.lock();
        if let Some(usage) = active.get_mut(&self.key) {
            if usage.running == Some(ProfilePhase::CloudScan) {
                usage.running = Some(ProfilePhase::Uploading);
                self.table.changed.notify_all();
            }
        }
    }

    // Either the import or the old upload can finish first. Invalidate the
    // old snapshot on both paths, until the next backup takes a fresh scan.
    fn invalidate_cloud_snapshot(&self, db: &DbHandle) {
        {
            let mut active = self.table.active.lock();
            let usage = active.get_mut(&self.key).expect("profile guard is live");
            if self.role == ProfileRole::Importing {
                usage.changed_during_upload = usage.running == Some(ProfilePhase::Uploading);
            } else if !usage.changed_during_upload {
                return;
            }
        }
        if let Err(e) = db.mark_cloud_changes_pending(&self.key) {
            tracing::warn!("Could not mark the new import pending: {e}");
        }
    }

    // Called only on blocking workers. Wake on handoff, with a bounded wait to
    // observe cancellation even if the other job is stuck on the network.
    fn wait_until(
        &self,
        cancel: &CancellationToken,
        ready: impl Fn(&mut ProfileUse) -> bool,
        on_wait: impl FnOnce(),
    ) -> bool {
        let mut notify = Some(on_wait);
        let mut active = self.table.active.lock();
        while !cancel.is_cancelled() {
            let usage = active.get_mut(&self.key).expect("profile guard is live");
            if ready(usage) {
                return true;
            }
            if let Some(notify) = notify.take() {
                drop(active);
                notify();
                active = self.table.active.lock();
            } else {
                self.table
                    .changed
                    .wait_for(&mut active, std::time::Duration::from_millis(250));
            }
        }
        false
    }

    fn wait_for_import(
        &self,
        additive: bool,
        cancel: &CancellationToken,
        on_wait: impl FnOnce(),
    ) -> bool {
        debug_assert_eq!(self.role, ProfileRole::Importing);
        self.wait_until(
            cancel,
            |usage| {
                usage.running.is_none()
                    || (additive && usage.running == Some(ProfilePhase::Uploading))
            },
            on_wait,
        )
    }

    fn queue_backup(&mut self) {
        debug_assert_eq!(self.role, ProfileRole::Importing);
        let mut active = self.table.active.lock();
        let usage = active.get_mut(&self.key).expect("profile guard is live");
        usage.importing = false;
        usage.queued += 1;
        self.role = ProfileRole::Queued;
        self.table.changed.notify_all();
    }

    fn start_backup(&mut self, cancel: &CancellationToken, on_wait: impl FnOnce()) -> bool {
        debug_assert_eq!(self.role, ProfileRole::Queued);
        let ready = self.wait_until(
            cancel,
            |usage| {
                if usage.importing || usage.running.is_some() {
                    return false;
                }
                usage.queued -= 1;
                usage.changed_during_upload = false;
                // This pass covers queued normal syncs, but never replaces a restore.
                if let Some(spec) = &mut usage.followup {
                    spec.normal_sync = false;
                    if !spec.restore_mode {
                        usage.followup = None;
                    }
                }
                usage.running = Some(match self.kind {
                    LockKind::Cloud => ProfilePhase::CloudScan,
                    LockKind::External => ProfilePhase::DriveBackup,
                });
                true
            },
            on_wait,
        );
        if ready {
            self.role = ProfileRole::Running;
        }
        ready
    }

    pub fn suppress_followup_on_cancel(&self) {
        self.suppress_followup.store(true, Ordering::SeqCst);
    }
}

impl Drop for ProfileLockGuard {
    fn drop(&mut self) {
        let maybe_spec = {
            let mut active = self.table.active.lock();
            let usage = active.get_mut(&self.key).expect("profile guard is live");
            match self.role {
                ProfileRole::Running => usage.running = None,
                ProfileRole::Importing => usage.importing = false,
                ProfileRole::Queued => usage.queued -= 1,
            }
            // A cancelled sync must not resurrect its automatic follow-up when
            // a later card releases the last guard. Card backups have their own guards.
            if self.role == ProfileRole::Running && self.suppress_followup.load(Ordering::SeqCst) {
                usage.followup = None;
            }
            self.table.changed.notify_all();
            if usage.running.is_some() || usage.importing || usage.queued > 0 {
                return;
            }
            active.remove(&self.key).and_then(|usage| usage.followup)
        };
        if self.suppress_followup.load(Ordering::SeqCst) {
            return;
        }
        if let (Some(spec), Some(app)) = (maybe_spec, self.followup_app.take()) {
            if app
                .try_state::<AppState>()
                .is_some_and(|st| st.is_quiescing())
            {
                return;
            }
            let pid = self.key.clone();
            let kind = self.kind;
            tauri::async_runtime::spawn(async move {
                match kind {
                    LockKind::Cloud => {
                        if spec.restore_mode {
                            let (_, cancelled) =
                                run_locked_cloud_sync_background_inner(&app, &pid, true, true)
                                    .await;
                            if cancelled {
                                return;
                            }
                        }
                        if spec.normal_sync {
                            let _ = run_locked_cloud_sync_background_inner(&app, &pid, true, false)
                                .await;
                        }
                    }
                    LockKind::External => {
                        if spec.restore_mode {
                            let (_, cancelled) =
                                run_locked_external_sync_background_inner(&app, &pid, true, true)
                                    .await;
                            if cancelled {
                                return;
                            }
                        }
                        if spec.normal_sync {
                            let _ =
                                run_locked_external_sync_background_inner(&app, &pid, true, false)
                                    .await;
                        }
                    }
                }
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

/// Scanning another card replaces the draft. Only queued imports retain older
/// scans, and a running worker owns its own reference until local work ends.
#[derive(Default)]
struct ImportScans {
    latest: Option<Arc<CardScanResult>>,
    pinned: HashMap<String, Arc<CardScanResult>>,
}

impl ImportScans {
    fn current(&self, id: &str) -> Result<Arc<CardScanResult>, String> {
        self.latest
            .as_ref()
            .filter(|s| s.scan_id == id)
            .cloned()
            .ok_or_else(|| "The card scan expired. Scan the card again.".into())
    }
}

pub struct AppState {
    pub db: DbHandle,
    pub paths: StoragePaths,
    /// The TruongSync folder (`data_home.rs`), where the update relaunch marker goes.
    home_root: PathBuf,
    pub initial_import_volume: Mutex<Option<String>>,
    import_scans: Mutex<ImportScans>,
    bootstrapped: AtomicBool,
    shutting_down: AtomicBool,
    update_quiescing: Arc<AtomicBool>,
    import_running: Arc<AtomicBool>,
    geotag_running: Arc<AtomicBool>,
    update_running: Arc<AtomicBool>,
    active_write_roots: Arc<Mutex<Vec<(u64, PathBuf)>>>,
    pub deferred_on_connect: Mutex<HashSet<String>>,
    active_cancels: Arc<Mutex<HashMap<String, CancellationToken>>>,
    cloud_locks: Arc<ProfileLockTable>,
    external_locks: Arc<ProfileLockTable>,
}

impl AppState {
    pub fn new(
        db: DbHandle,
        paths: StoragePaths,
        home_root: PathBuf,
        initial_import_volume: Option<String>,
    ) -> Self {
        Self {
            db,
            paths,
            home_root,
            initial_import_volume: Mutex::new(initial_import_volume),
            import_scans: Mutex::default(),
            bootstrapped: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            update_quiescing: Arc::new(AtomicBool::new(false)),
            import_running: Arc::new(AtomicBool::new(false)),
            geotag_running: Arc::new(AtomicBool::new(false)),
            update_running: Arc::new(AtomicBool::new(false)),
            active_write_roots: Arc::new(Mutex::new(Vec::new())),
            deferred_on_connect: Mutex::new(HashSet::new()),
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            cloud_locks: Arc::default(),
            external_locks: Arc::default(),
        }
    }

    fn import_scan(&self, id: &str) -> Result<Arc<CardScanResult>, String> {
        let scans = self.import_scans.lock();
        if let Some(scan) = scans.pinned.get(id) {
            return Ok(Arc::clone(scan));
        }
        scans.current(id)
    }

    fn pin_import_scan(&self, id: String) -> Result<(), String> {
        let mut scans = self.import_scans.lock();
        if self.is_quiescing() {
            return Err("TruongSync is updating or shutting down.".into());
        }
        let scan = scans.current(&id)?;
        scans.pinned.insert(id, scan);
        Ok(())
    }

    fn release_import_scan(&self, id: &str) {
        self.import_scans.lock().pinned.remove(id);
    }

    fn bootstrap_imports(&self) -> Option<String> {
        if self.bootstrapped.swap(true, Ordering::SeqCst) {
            // The reloaded window has lost its queue. Invalidate the previous
            // window's requests without cancelling any running import.
            self.cancel_by_prefix("card-scan#");
            *self.import_scans.lock() = ImportScans::default();
        }
        self.initial_import_volume.lock().take()
    }

    pub fn is_quiescing(&self) -> bool {
        self.shutting_down.load(Ordering::SeqCst) || self.update_quiescing.load(Ordering::SeqCst)
    }

    /// Permanently marks the app as shutting down so no new background jobs/follow-ups start.
    /// Monotonic: cannot be cleared by `enter_quiesce_guard()` dropping on an update error.
    pub fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    /// Temporarily quiesces new job/follow-up launches (e.g., while swapping the app bundle
    /// during an in-app update), automatically clearing only the update quiesce flag on Drop
    /// if installation fails (never undoing a permanent `begin_shutdown()`).
    pub fn enter_quiesce_guard(&self) -> FlagLockGuard {
        self.update_quiescing.store(true, Ordering::SeqCst);
        FlagLockGuard {
            flag: Arc::clone(&self.update_quiescing),
        }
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
        if !self.bootstrapped.load(Ordering::SeqCst) {
            *self.initial_import_volume.lock() = Some(vol);
        }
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

    pub fn is_updating(&self) -> bool {
        self.update_running.load(Ordering::SeqCst)
    }

    /// Return the work an update must not cut short, or `None` when idle.
    pub fn busy_reason(&self) -> Option<String> {
        if self.is_import_running() {
            return Some("Photos are being imported".into());
        }
        if !self.import_scans.lock().pinned.is_empty() {
            return Some("A card import is queued".into());
        }
        if self.is_geotag_running() {
            return Some("Photos are being geotagged".into());
        }
        if !self.cloud_locks.active.lock().is_empty() {
            return Some("A cloud sync is running".into());
        }
        if !self.external_locks.active.lock().is_empty() {
            return Some("A drive backup is running".into());
        }
        if !self.active_cancels.lock().is_empty() || !self.active_write_roots.lock().is_empty() {
            return Some("A job is running".into());
        }
        None
    }

    fn check_update_idle(&self, auto: bool) -> Result<(), String> {
        if let Some(reason) = self.busy_reason() {
            return Err(if auto {
                format!("{}{reason}", crate::auto_update::BUSY_ERROR_PREFIX)
            } else {
                format!("{reason}. Try again when it's done.")
            });
        }
        Ok(())
    }

    pub fn is_cloud_locked(&self, profile_id: &str) -> bool {
        self.cloud_locks.active.lock().contains_key(profile_id)
    }

    pub fn is_external_locked(&self, profile_id: &str) -> bool {
        self.external_locks.active.lock().contains_key(profile_id)
    }

    /// Cancels all active jobs and waits up to `timeout` for child processes (`rclone`/`exiftool`)
    /// and blocking workers to observe cancellation and release file locks before exit/update.
    pub fn cancel_all_and_wait(&self, timeout: std::time::Duration) {
        if !self.cancel_all_active() {
            return;
        }
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if self.active_cancels.lock().is_empty() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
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
        if job_id == "card-scan" || job_id.starts_with("verify-cloud:") {
            return self.cancel_by_prefix(&format!("{job_id}#"));
        }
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

    pub fn try_lock_cloud(
        &self,
        profile_id: &str,
        app_for_followup: Option<AppHandle>,
        followup_if_busy: Option<FollowupSpec>,
    ) -> Option<ProfileLockGuard> {
        ProfileLockGuard::acquire(
            &self.cloud_locks,
            LockKind::Cloud,
            profile_id,
            app_for_followup,
            followup_if_busy,
            ProfileRole::Running,
        )
    }

    pub fn try_lock_external(
        &self,
        profile_id: &str,
        app_for_followup: Option<AppHandle>,
        followup_if_busy: Option<FollowupSpec>,
    ) -> Option<ProfileLockGuard> {
        ProfileLockGuard::acquire(
            &self.external_locks,
            LockKind::External,
            profile_id,
            app_for_followup,
            followup_if_busy,
            ProfileRole::Running,
        )
    }
}

fn log_failures(db: &DbHandle, id: &str, stage: &str, failures: &[(String, String)]) {
    for (path, message) in failures {
        let _ = db.add_job_item(id, stage, path, None, "failed", 0, Some(message));
    }
}

fn log_conflicts(db: &DbHandle, id: &str, stage: &str, profile: &str, count: usize) {
    if count > 0 {
        let msg =
            format!("{count} conflict(s) skipped. Run Check on this profile to review the files.");
        let _ = db.add_job_item(id, stage, profile, None, "review", 0, Some(&msg));
    }
}

fn log_cloud_issues(db: &DbHandle, id: &str, profile: &str, result: &CloudSyncResult) {
    let status = if result.failed_count > 0 {
        "failed"
    } else {
        "review"
    };
    for note in &result.notes {
        let _ = db.add_job_item(id, "cloud", profile, None, status, 0, Some(note));
    }
    log_conflicts(db, id, "cloud", profile, result.conflicts_count);
}

fn log_external_issues(db: &DbHandle, id: &str, profile: &str, result: &ExternalSyncResult) {
    log_failures(db, id, "external", &result.failures);
    log_conflicts(db, id, "external", profile, result.conflicts_count);
}

/// Shared background Cloud sync/verify runner used by scheduler, tray, and follow-up queue.
/// Records real SQLite job history, emits live progress, and returns `true` on clean success.
pub async fn run_locked_cloud_sync_background(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
) -> bool {
    run_locked_cloud_sync_background_inner(app, profile_id, do_sync, restore_mode)
        .await
        .0
}

async fn run_locked_cloud_sync_background_inner(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
) -> (bool, bool) {
    let Some(state) = app.try_state::<AppState>() else {
        return (false, false);
    };
    let Some(cancel_reg) = state.try_register_cancel(&format!("bg-cloud:{profile_id}")) else {
        return (false, true);
    };
    let followup = FollowupSpec::from_sync(do_sync, restore_mode);
    let Some(lock_guard) = state.try_lock_cloud(profile_id, Some(app.clone()), followup) else {
        return (false, false);
    };
    let lock_guard = Arc::new(lock_guard);
    let progress_lock = Arc::clone(&lock_guard);
    let cancel = cancel_reg.token.clone();
    let db = state.db.clone();
    let paths = state.paths.clone();
    let pid = profile_id.to_string();
    let app_clone = app.clone();

    let ok = tokio::task::spawn_blocking(move || -> bool {
        let Ok(Some(profile)) = db.get_cloud_profile(&pid) else {
            return false;
        };
        if app_clone
            .try_state::<AppState>()
            .is_some_and(|st| st.overlaps_active_write_root(Path::new(profile.local_root.trim())))
        {
            return false;
        }
        let settings = db.load_settings().unwrap_or_default();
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
            let job_id = db.create_job(kind, &title, 0, 0).ok();
            let _exact_cancel = job_id.as_ref().and_then(|jid| {
                app_clone
                    .try_state::<AppState>()
                    .map(|st| st.register_cancel_exact(jid.clone(), cancel.clone()))
            });
            let app_p = app_clone.clone();
            let jid_p = job_id.clone().unwrap_or_else(|| format!("bg-cloud:{pid}"));
            let res = sync_cloud_profile_with_progress(
                &profile,
                &db,
                &settings,
                &paths.rclone_config_path,
                restore_mode,
                &cancel,
                |u| {
                    if u.uploading {
                        progress_lock.mark_uploading();
                    }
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
            progress_lock.invalidate_cloud_snapshot(&db);
            let succeeded = match res {
                Ok(s) => {
                    if let Some(ref jid) = job_id {
                        log_cloud_issues(&db, jid, &profile.name, &s);
                        let _ = db.finish_job(
                            jid,
                            if s.failed_count > 0 || s.conflicts_count > 0 || s.unverified_count > 0
                            {
                                "partial"
                            } else {
                                "succeeded"
                            },
                            (s.uploaded_count + s.downloaded_count + s.backfill_replaced_count)
                                as i64,
                            (s.skipped_tombstones + s.skipped_duplicates) as i64,
                            (s.failed_count + s.conflicts_count) as i64,
                            0,
                            serde_json::to_string(&s).ok().as_deref(),
                            None,
                        );
                    }
                    s.failed_count == 0
                }
                Err(e) => {
                    if !cancel.is_cancelled() {
                        let _ = db.update_cloud_freshness(
                            &pid,
                            false,
                            false,
                            "failed",
                            Some(&e.to_string()),
                            profile.pending_upload_count,
                            profile.pending_download_count,
                            profile.pending_bytes,
                        );
                    }
                    if let Some(ref jid) = job_id {
                        let st = if cancel.is_cancelled() {
                            "cancelled"
                        } else {
                            "failed"
                        };
                        let _ = db.finish_job(jid, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                    }
                    false
                }
            };
            let _ = app_clone.emit("profiles-updated", ());
            let _ = app_clone.emit(
                "jobs-updated",
                job_id.unwrap_or_else(|| format!("bg-cloud:{pid}")),
            );
            succeeded
        } else {
            let ok = verify_cloud_profile_cancellable(
                &profile,
                &db,
                settings.rclone_path_override.as_deref(),
                &paths.rclone_config_path,
                false,
                &cancel,
            )
            .is_ok();
            if !ok && !cancel.is_cancelled() {
                let _ = app_clone.emit("jobs-updated", format!("bg-cloud:{pid}"));
            }
            let _ = app_clone.emit("profiles-updated", ());
            ok
        }
    })
    .await
    .unwrap_or(false);

    let cancelled = cancel_reg.token.is_cancelled();
    if cancelled {
        lock_guard.suppress_followup_on_cancel();
    }
    (ok, cancelled)
}

/// Shared background External Drive sync/verify runner with RAII per-profile locking & job history.
pub async fn run_locked_external_sync_background(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
) -> bool {
    run_locked_external_sync_background_inner(app, profile_id, do_sync, restore_mode)
        .await
        .0
}

async fn run_locked_external_sync_background_inner(
    app: &AppHandle,
    profile_id: &str,
    do_sync: bool,
    restore_mode: bool,
) -> (bool, bool) {
    let Some(state) = app.try_state::<AppState>() else {
        return (false, false);
    };
    let Some(cancel_reg) = state.try_register_cancel(&format!("bg-ext:{profile_id}")) else {
        return (false, true);
    };
    let followup = FollowupSpec::from_sync(do_sync, restore_mode);
    let Some(lock_guard) = state.try_lock_external(profile_id, Some(app.clone()), followup) else {
        return (false, false);
    };
    let cancel = cancel_reg.token.clone();
    let db = state.db.clone();
    let pid = profile_id.to_string();
    let app_clone = app.clone();

    let ok = tokio::task::spawn_blocking(move || -> bool {
        let Ok(Some(profile)) = db.get_external_profile(&pid) else {
            return false;
        };
        if app_clone
            .try_state::<AppState>()
            .is_some_and(|st| st.overlaps_active_write_root(Path::new(profile.local_root.trim())))
        {
            return false;
        }
        let settings = db.load_settings().unwrap_or_default();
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
            let job_id = db.create_job(kind, &title, 0, 0).ok();
            let _exact_cancel = job_id.as_ref().and_then(|jid| {
                app_clone
                    .try_state::<AppState>()
                    .map(|st| st.register_cancel_exact(jid.clone(), cancel.clone()))
            });
            let app_p = app_clone.clone();
            let jid_p = job_id.clone().unwrap_or_else(|| format!("bg-ext:{pid}"));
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
                    if let Some(ref jid) = job_id {
                        log_external_issues(&db, jid, &profile.name, &s);
                        let _ = db.finish_job(
                            jid,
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
                    }
                    s.failed_count == 0
                }
                Err(e) => {
                    if !cancel.is_cancelled() {
                        let _ = db.update_external_freshness(
                            &pid,
                            false,
                            false,
                            "failed",
                            Some(&e.to_string()),
                            profile.pending_push_count,
                            profile.pending_pull_count,
                            profile.pending_bytes,
                        );
                    }
                    if let Some(ref jid) = job_id {
                        let st = if cancel.is_cancelled() {
                            "cancelled"
                        } else {
                            "failed"
                        };
                        let _ = db.finish_job(jid, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                    }
                    false
                }
            };
            let _ = app_clone.emit("profiles-updated", ());
            let _ = app_clone.emit(
                "jobs-updated",
                job_id.unwrap_or_else(|| format!("bg-ext:{pid}")),
            );
            succeeded
        } else {
            let result = verify_external_profile_cancellable(&profile, &db, false, &cancel);
            if result.is_err() && !cancel.is_cancelled() {
                let _ = app_clone.emit("jobs-updated", format!("bg-ext:{pid}"));
            }
            let _ = app_clone.emit("profiles-updated", ());
            result.is_ok_and(|r| r.volume_connected)
        }
    })
    .await
    .unwrap_or(false);

    let cancelled = cancel_reg.token.is_cancelled();
    if (!restore_mode && ok) || cancelled {
        state.deferred_on_connect.lock().remove(profile_id);
    }
    if cancelled {
        lock_guard.suppress_followup_on_cancel();
    }
    (ok, cancelled)
}

fn validate_schedule(mode: &str, value: &str) -> Result<(), String> {
    match mode {
        "manual" | "startup" | "on_connect" => Ok(()),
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
    pub on_battery: bool,
    pub initial_import_volume: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolsStatus {
    pub exiftool: ToolAvailability,
    pub rclone: ToolAvailability,
    pub rclone_config_exists: bool,
    pub rclone_remotes: Vec<String>,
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
    pub scan_id: String,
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

fn same_volume_mount(source_root: &Path, dest_root: &Path) -> bool {
    truongsync_ingest::volumes::same_physical_disk_or_volume(source_root, dest_root)
}

type OverlappingProfileLocks = (
    HashMap<String, ProfileLockGuard>,
    HashMap<String, ProfileLockGuard>,
);

/// Pin every overlapping profile, even when the user didn't select it for backup.
/// An import must also wait for any existing cloud scan before touching the library.
fn lock_overlapping_profiles(
    state: &AppState,
    app: &AppHandle,
    targets: &[PathBuf],
    role: ProfileRole,
) -> Result<OverlappingProfileLocks, String> {
    let action_label = if role == ProfileRole::Importing {
        "start SD card import"
    } else {
        "write GPS EXIF"
    };
    let mut cloud_profiles = state.db.list_cloud_profiles().map_err(map_err)?;
    cloud_profiles.sort_by(|a, b| a.id.cmp(&b.id));
    let mut ext_profiles = state.db.list_external_profiles().map_err(map_err)?;
    ext_profiles.sort_by(|a, b| a.id.cmp(&b.id));

    let mut cloud_guards = HashMap::new();
    for p in cloud_profiles {
        let p_root = Path::new(p.local_root.trim());
        if !p.local_root.trim().is_empty() && targets.iter().any(|t| paths_overlap(p_root, t)) {
            let Some(g) = ProfileLockGuard::acquire(
                &state.cloud_locks,
                LockKind::Cloud,
                &p.id,
                Some(app.clone()),
                None,
                role,
            ) else {
                return Err(format!(
                    "Cannot {action_label} while cloud profile '{}' is actively syncing or verifying this folder.",
                    p.name
                ));
            };
            cloud_guards.insert(p.id, g);
        }
    }

    let mut ext_guards = HashMap::new();
    for p in ext_profiles {
        let p_root = Path::new(p.local_root.trim());
        if !p.local_root.trim().is_empty() && targets.iter().any(|t| paths_overlap(p_root, t)) {
            let Some(g) = ProfileLockGuard::acquire(
                &state.external_locks,
                LockKind::External,
                &p.id,
                Some(app.clone()),
                None,
                role,
            ) else {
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

#[tauri::command]
pub async fn get_bootstrap_info(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<BootstrapInfo, String> {
    let initial_vol = state.bootstrap_imports();
    let version = app.package_info().version.to_string();
    let data_dir = state.paths.data_dir.to_string_lossy().to_string();
    let on_battery = tokio::task::spawn_blocking(is_on_battery)
        .await
        .unwrap_or(false);
    Ok(BootstrapInfo {
        version,
        platform: std::env::consts::OS.to_string(),
        data_dir,
        on_battery,
        initial_import_volume: initial_vol,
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
        let rclone_remotes = list_rclone_remotes(&rclone_conf);
        ToolsStatus {
            exiftool,
            rclone,
            rclone_config_exists,
            rclone_remotes,
        }
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Result<AppSettings, String> {
    state.db.load_settings().map_err(map_err)
}

#[tauri::command]
pub fn save_settings(state: State<'_, AppState>, mut settings: AppSettings) -> Result<(), String> {
    if let Some(bw) = settings.bandwidth_limit_mbps {
        if !bw.is_finite() || bw < 0.0 {
            return Err("Bandwidth limit must be a non-negative number.".into());
        }
        if bw == 0.0 {
            settings.bandwidth_limit_mbps = None;
        }
    }
    if settings.folder_template.trim().is_empty() {
        return Err("Folder template cannot be empty.".into());
    }
    if settings.date_format.trim().is_empty() {
        return Err("Date format cannot be empty.".into());
    }
    if settings.raw_folder_name.trim().is_empty()
        || settings.jpeg_folder_name.trim().is_empty()
        || settings.video_folder_name.trim().is_empty()
    {
        return Err("RAW, JPEG, and Video subfolder names cannot be empty.".into());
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
    settings.rclone_path_override = settings
        .rclone_path_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    settings.exiftool_path_override = settings
        .exiftool_path_override
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    state.db.save_settings(&settings).map_err(map_err)
}

#[tauri::command]
pub fn set_os_native_auto_launch(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<String, String> {
    let msg = crate::auto_launch::set_os_native_auto_launch(enabled).map_err(map_err)?;
    let mut settings = state.db.load_settings().map_err(map_err)?;
    settings.os_native_auto_launch = enabled;
    state.db.save_settings(&settings).map_err(map_err)?;
    Ok(msg)
}

#[tauri::command]
pub async fn list_volumes() -> Result<Vec<DetectedVolume>, String> {
    tokio::task::spawn_blocking(list_mounted_volumes)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn eject_volume_cmd(mount_path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || eject_volume(Path::new(&mount_path)))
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
) -> Result<(), String> {
    preset.name = preset.name.trim().to_string();
    preset.root_path = preset.root_path.trim().to_string();
    preset.folder_template = preset.folder_template.trim().to_string();
    preset.date_format = preset.date_format.trim().to_string();
    preset.raw_folder = preset.raw_folder.trim().to_string();
    preset.jpeg_folder = preset.jpeg_folder.trim().to_string();
    preset.video_folder = preset.video_folder.trim().to_string();
    if preset.name.is_empty() {
        return Err("Preset name cannot be empty.".into());
    }
    if preset.folder_template.is_empty() || preset.date_format.is_empty() {
        return Err("Preset folder template and date format cannot be empty.".into());
    }
    if preset.raw_folder.is_empty()
        || preset.jpeg_folder.is_empty()
        || preset.video_folder.is_empty()
    {
        return Err("Preset RAW, JPEG, and Video subfolder names cannot be empty.".into());
    }
    state.db.upsert_import_preset(&preset).map_err(map_err)
}

#[tauri::command]
pub fn delete_import_preset(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.db.delete_import_preset(&id).map_err(map_err)
}

fn source_volume(source: &str) -> Option<String> {
    let path = Path::new(source);
    if path.parent().is_some_and(|p| p != Path::new("/Volumes")) {
        return None;
    }
    list_mounted_volumes()
        .into_iter()
        .find(|v| Path::new(&v.mount_path) == path)
        .map(|v| v.volume_uuid)
}

#[tauri::command]
pub async fn scan_card(
    state: State<'_, AppState>,
    source_root: String,
    for_import: Option<bool>,
) -> Result<CardScanResult, String> {
    let for_import = for_import.unwrap_or(false);
    let prefix = if for_import {
        "card-scan"
    } else {
        "geotag-scan"
    };
    state.cancel_by_prefix(&format!("{prefix}#"));
    let Some(cancel_reg) = state.try_register_cancel(prefix) else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let cancel = cancel_reg.token.clone();
    let settings = state.db.load_settings().map_err(map_err)?;
    let mut scan = tokio::task::spawn_blocking(move || {
        let volume_uuid = if for_import {
            source_volume(&source_root)
        } else {
            None
        };
        let mut scan = scan_media_source_cancellable(Path::new(&source_root), &settings, &cancel)?;
        scan.volume_uuid = volume_uuid;
        Ok::<_, anyhow::Error>(scan)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err)?;
    if for_import {
        let mut cache = state.import_scans.lock();
        if cancel_reg.token.is_cancelled() {
            return Err("Card scan cancelled.".into());
        }
        scan.scan_id = cancel_reg.id.clone();
        cache.latest = Some(Arc::new(scan.clone()));
    }
    Ok(scan)
}

#[tauri::command]
pub fn pin_import_scan(state: State<'_, AppState>, scan_id: String) -> Result<(), String> {
    state.pin_import_scan(scan_id)
}

#[tauri::command]
pub fn release_import_scan(state: State<'_, AppState>, scan_id: String) {
    state.release_import_scan(&scan_id);
}

#[tauri::command]
pub async fn preflight_import(
    state: State<'_, AppState>,
    scan_id: String,
    dest_root: String,
    is_move: bool,
    dates: Option<HashSet<String>>,
    convert_coolpix_raw_to_dng: bool,
) -> Result<PreflightReport, String> {
    let scan = state.import_scan(&scan_id)?;
    tokio::task::spawn_blocking(move || {
        run_selected_preflight(
            &scan,
            Path::new(&dest_root),
            is_move,
            dates.as_ref(),
            convert_coolpix_raw_to_dng,
        )
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn preview_import_plan(
    state: State<'_, AppState>,
    scan_id: String,
    dest_root: String,
    folder_template: String,
    date_format: String,
    raw_folder: String,
    jpeg_folder: String,
    video_folder: String,
    assignments: Vec<ShootAssignment>,
    convert_coolpix_raw_to_dng: Option<bool>,
) -> Result<Vec<ImportPlanItem>, String> {
    let scan = state.import_scan(&scan_id)?;
    build_import_plan_with_options(
        &scan,
        Path::new(&dest_root),
        &folder_template,
        &date_format,
        &raw_folder,
        &jpeg_folder,
        &video_folder,
        &assignments,
        convert_coolpix_raw_to_dng.unwrap_or(true),
    )
    .map_err(map_err)
}

#[tauri::command]
pub fn cancel_active_job(state: State<'_, AppState>, job_id: Option<String>) -> bool {
    // When a specific `job_id` is targeted, ONLY cancel that exact job (never fall through to
    // `cancel_all_active()`, which could abort unrelated concurrent jobs if `job_id` just finished).
    if let Some(id) = job_id.filter(|s| !s.trim().is_empty()) {
        return state.cancel_by_id(&id);
    }
    state.cancel_all_active()
}

#[tauri::command]
pub fn cancel_oauth(state: State<'_, AppState>) -> bool {
    state.cancel_by_prefix("oauth#")
}

fn require_move_backup(name: &str, writable: Option<bool>) -> anyhow::Result<()> {
    let issue = match writable {
        Some(true) => return Ok(()),
        Some(false) => "read-only",
        None => "disconnected",
    };
    anyhow::bail!("Backup drive '{name}' is {issue}. Connect a writable drive, deselect this backup, or choose Copy before moving files.");
}

#[tauri::command]
pub async fn run_import_pipeline(
    app: AppHandle,
    state: State<'_, AppState>,
    req: ImportPipelineRequest,
) -> Result<PipelineSummary, String> {
    let Some(cancel_reg) = state.try_register_cancel("import-pipeline") else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let Some(import_guard) = state.try_lock_import() else {
        return Err(
            "Another card is being imported. Wait for its local transfer to finish.".into(),
        );
    };
    if state.is_geotag_running() {
        return Err(
            "Cannot start an SD card import while an EXIF GPS geotag batch is running.".into(),
        );
    }
    let settings = state.db.load_settings().map_err(map_err)?;
    let dest_target = PathBuf::from(req.dest_root.trim());
    let scan = state.import_scan(&req.scan_id)?;
    if scan.source_root != req.source_root {
        return Err("The import source changed. Scan the card again.".into());
    }
    let mut targets = vec![dest_target];
    if req.is_move || req.eject_after {
        targets.push(PathBuf::from(&req.source_root));
    }
    let write_roots_guard = state.register_write_roots(&targets);
    let (mut held_cloud_locks, mut held_ext_locks) =
        lock_overlapping_profiles(&state, &app, &targets, ProfileRole::Importing)?;

    let db = state.db.clone();
    let paths = state.paths.clone();
    let cancel = cancel_reg.token.clone();

    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<PipelineSummary> {
        let _sleep_guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);

        // Validate and pin the selected profiles before moving any originals.
        let dest = truongsync_sync::canonical_or_norm(Path::new(req.dest_root.trim()));
        let check_profile = |name: &str, root: &str, locked: bool| -> anyhow::Result<()> {
            let root = truongsync_sync::canonical_or_norm(Path::new(root.trim()));
            if !locked || truongsync_db::models::relative_normalized(&root, &dest).is_none() {
                anyhow::bail!("Backup profile '{name}' does not cover the import destination. Check the selected profiles.");
            }
            Ok(())
        };
        let mut cloud_targets = Vec::new();
        for id in &req.cloud_profile_ids {
            let p = db.get_cloud_profile(id)?.ok_or_else(|| anyhow::anyhow!("The selected cloud profile no longer exists."))?;
            check_profile(&p.name, &p.local_root, held_cloud_locks.contains_key(id))?;
            cloud_targets.push(p);
        }
        let mut drive_targets = Vec::new();
        for id in &req.external_profile_ids {
            let p = db.get_external_profile(id)?.ok_or_else(|| anyhow::anyhow!("The selected drive profile no longer exists."))?;
            check_profile(&p.name, &p.local_root, held_ext_locks.contains_key(id))?;
            drive_targets.push(p);
        }
        let plan = build_import_plan_with_options(
            &scan,
            Path::new(&req.dest_root),
            &req.folder_template,
            &req.date_format,
            &req.raw_folder,
            &req.jpeg_folder,
            &req.video_folder,
            &req.assignments,
            req.convert_coolpix_raw_to_dng,
        )?;
        let bytes_total: u64 = plan.iter().map(|p| p.size_bytes).sum();
        let shoot_title = req
            .assignments
            .iter()
            .map(|a| a.shoot_name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let job_id = db.create_job(
            "pipeline",
            &format!("Import: {shoot_title}"),
            plan.len() as i64,
            bytes_total as i64,
        )?;
        let _exact_cancel = app
            .try_state::<AppState>()
            .map(|st| st.register_cancel_exact(job_id.clone(), cancel.clone()));
        let stage_message = |stage: &str, message: String| {
            let _ = app.emit("job-progress", JobProgressEvent {
                job_id: job_id.clone(),
                job_kind: "pipeline".into(),
                stage: stage.into(),
                message,
                files_done: 0,
                files_total: 0,
                bytes_done: 0,
                bytes_total: 0,
                speed_bps: 0,
            });
        };

        let prepare = || -> anyhow::Result<()> {
            for (id, lock) in &held_cloud_locks {
                // A Move or eject affecting the upload source is never additive.
                let additive = !(req.is_move || req.eject_after) || db.get_cloud_profile(id)?
                    .is_some_and(|p| !paths_overlap(Path::new(p.local_root.trim()), Path::new(&req.source_root)));
                if !lock.wait_for_import(additive, &cancel, || {
                    stage_message("import", if additive {
                        "Waiting for the cloud scan and downloads to finish…".into()
                    } else {
                        "Waiting for cloud sync to finish using the source…".into()
                    });
                }) {
                    anyhow::bail!("Import cancelled.");
                }
            }

            for lock in held_ext_locks.values() {
                if !lock.wait_for_import(false, &cancel, || {
                    stage_message("import", "Waiting for the drive backup to finish…".into());
                }) {
                    anyhow::bail!("Import cancelled.");
                }
            }

            // The user may have swapped cards or disconnected a backup while waiting.
            if scan.volume_uuid != source_volume(&req.source_root) {
                anyhow::bail!("The card changed or was removed. Scan the card again.");
            }
            if req.is_move {
                for p in &drive_targets {
                    let target = truongsync_sync::external::resolve_external_target(p);
                    require_move_backup(&p.name, target.map(|(vol, _)| vol.writable))?;
                }
            }
            let dates = req.assignments.iter().all(|a| !a.dates.is_empty())
                .then(|| req.assignments.iter().flat_map(|a| a.dates.iter().cloned()).collect());
            let preflight = run_selected_preflight(&scan, Path::new(&req.dest_root), req.is_move, dates.as_ref(), req.convert_coolpix_raw_to_dng);
            if !preflight.blockers.is_empty() {
                anyhow::bail!("Pre-flight blocked: {}", preflight.blockers.join(" | "));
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

            Ok(())
        };

        let app_prog = app.clone();
        let jid_prog = job_id.clone();
        let import_res = match prepare().and_then(|_| execute_import_with_history(
            &plan,
            req.is_move,
            settings.import_threads,
            // Move mode deletes the SD original, so always re-read and byte-check the copy first.
            req.is_move || settings.deep_verify_move,
            &cancel,
            &|original, existing| is_tagged_copy(&db, original, existing),
            move |p| {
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
        )) {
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
                let _ = db.finish_job(&job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                return Err(e);
            }
        };

        log_failures(&db, &job_id, "import", &import_res.failures);

        let mut notes = Vec::new();
        if plan.iter().any(|item| item.convert_coolpix_to_dng && item.companion_source_path.is_none()) {
            notes.push("COOLPIX RAWs without a companion JPEG were kept at the source. Their DNGs use estimated white balance and lack capture time for GPS.".into());
        }
        let mut stage_errors = 0usize;
        let mut geotag_res: Option<GeotagExecutionResult> = None;

        // Stage 2: Inline EXIF GPS Geotagging (Photos only, BEFORE Google Drive / External sync!)
        let should_geotag = req.geotag_enabled
            && !req.gpx_files.is_empty()
            && !import_res.dest_photo_paths.is_empty();
        // Freshly created files cannot be in an earlier upload manifest. A
        // duplicate can be, so wait before letting ExifTool change it in place.
        if should_geotag && !import_res.skipped_duplicate_photo_paths.is_empty() {
            for lock in held_cloud_locks.values() {
                if !lock.wait_for_import(false, &cancel, || {
                    stage_message("geotag", "Waiting for the upload before tagging existing photos…".into());
                }) {
                    break;
                }
            }
        }
        if should_geotag && !cancel.is_cancelled() {
            let _ = app.emit(
                "job-progress",
                JobProgressEvent {
                    job_id: job_id.clone(),
                    job_kind: "pipeline".into(),
                    stage: "geotag".into(),
                    message: "Matching photos to GPX track…".into(),
                    files_done: 0,
                    files_total: import_res.dest_photo_paths.len(),
                    bytes_done: bytes_total,
                    bytes_total,
                    speed_bps: 0,
                },
            );
            let db_hook = db.clone();
            match load_gpx_files(&req.gpx_files).and_then(|gpx| {
                let gt_plan = build_geotag_plan(
                    &import_res.dest_photo_paths,
                    &gpx,
                    req.clock_offset_secs,
                    req.max_gap_secs,
                    req.overwrite_existing_gps,
                    &settings,
                )?;
                let app_g = app.clone();
                let jid_g = job_id.clone();
                write_geotags_batch_with_hook(
                    &gt_plan.items,
                    settings.exiftool_path_override.as_deref(),
                    settings.bump_mtime_on_backfill,
                    &cancel,
                    |_| true,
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
                        // A freshly reimported photo can already exist on a backup.
                        if let Err(e) = rec.remember_edit(&db_hook, true) {
                            tracing::warn!("Could not record GPS edit: {e}");
                        }
                    },
                )
            }) {
                Ok(g) => {
                    log_failures(&db, &job_id, "geotag", &g.failures);
                    if g.failed_count > 0 {
                        stage_errors += g.failed_count;
                    }
                    notes.push(format!(
                        "Geotagged {} photo(s) ({} skipped, {} failed).",
                        g.tagged_count, g.skipped_count, g.failed_count
                    ));
                    geotag_res = Some(g);
                }
                Err(e) => {
                    stage_errors += 1;
                    let _ = db.add_job_item(&job_id, "geotag", &req.dest_root, None, "failed", 0, Some(&e.to_string()));
                    notes.push(format!("Geotag stage failed: {e}"));
                }
            }
        }

        // Optional safe eject only if plan was non-empty, zero import failures, and dest_root is on a different volume
        let mut ejected = false;
        let same_mount =
            same_volume_mount(Path::new(req.source_root.trim()), Path::new(req.dest_root.trim()));
        if req.eject_after
            && !plan.is_empty()
            && !same_mount
            && import_res.files_failed == 0
            && !cancel.is_cancelled()
            && scan.volume_uuid.is_some()
            && scan.volume_uuid == source_volume(&req.source_root)
        {
            match eject_volume(Path::new(&req.source_root)) {
                Ok(()) => {
                    ejected = true;
                    notes.push("SD card safely ejected.".into());
                }
                Err(e) => notes.push(format!("Safe eject skipped: {e}")),
            }
        }

        // Don't keep earlier cards' scans and plans alive throughout long uploads.
        drop(plan);
        drop(scan);
        if import_res.files_moved > 0 || geotag_res.as_ref().is_some_and(|g| g.tagged_count > 0) {
            for lock in held_cloud_locks.values() {
                lock.invalidate_cloud_snapshot(&db);
            }
            let _ = app.emit("profiles-updated", ());
        }
        drop(write_roots_guard);

        // Release overlapping locks for profiles NOT explicitly selected for Stage 3/4 so any
        // queued scheduled syncs on other profiles can now proceed safely after Stage 2 finishes.
        let selected_cloud: HashSet<&str> =
            req.cloud_profile_ids.iter().map(String::as_str).collect();
        let selected_ext: HashSet<&str> = req
            .external_profile_ids
            .iter()
            .map(String::as_str)
            .collect();
        if cancel.is_cancelled() {
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
            held_cloud_locks.clear();
            held_ext_locks.clear();
        } else {
            held_cloud_locks.retain(|id, _| selected_cloud.contains(id.as_str()));
            held_ext_locks.retain(|id, _| selected_ext.contains(id.as_str()));
        }

        // Release *all* local reservations before waiting on any backup.
        // Another card may need these same profiles while this job uploads.
        for lock in held_cloud_locks.values_mut().chain(held_ext_locks.values_mut()) {
            lock.queue_backup();
        }
        drop(import_guard);
        let run_backups = import_res.should_run_backups();
        if run_backups && !cancel.is_cancelled() && (!cloud_targets.is_empty() || !drive_targets.is_empty()) {
            let _ = app.emit("import-stage-complete", serde_json::json!({
                "scan_id": req.scan_id,
                "job_id": job_id,
                "files_transferred": import_res.files_moved,
                "files_failed": import_res.files_failed,
                "ejected": ejected,
            }));
        }

        // Stage 3: Sync the selected cloud profiles using the reservations from preflight.
        if !cancel.is_cancelled() && import_res.files_failed > 0
            && (!cloud_targets.is_empty() || !drive_targets.is_empty()) {
            notes.push(if run_backups {
                "Partial import. Backup stages cover the files that made it into the library."
            } else {
                "Backups skipped because no new files were imported. Check the card and retry."
            }.into());
        }
        let mut cloud_synced = 0usize;
        if run_backups && !cancel.is_cancelled() {
            for profile in cloud_targets {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(mut lock) = held_cloud_locks.remove(&profile.id) else { continue };
                if !lock.start_backup(&cancel, || {
                    stage_message("cloud", format!("Cloud backup queued for '{}'…", profile.name));
                }) {
                    lock.suppress_followup_on_cancel();
                    break;
                }
                stage_message("cloud", format!("Syncing cloud profile '{}'…", profile.name));
                let app_c = app.clone();
                let jid_c = job_id.clone();
                match sync_cloud_profile_with_progress(
                    &profile,
                    &db,
                    &settings,
                    &paths.rclone_config_path,
                    false,
                    &cancel,
                    |u| {
                        if u.uploading {
                            lock.mark_uploading();
                        }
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
                        cloud_synced += 1;
                        log_cloud_issues(&db, &job_id, &profile.name, &c);
                        stage_errors +=
                            c.failed_count + c.conflicts_count + usize::from(c.unverified_count > 0);
                        let mut suffix = String::new();
                        if c.unverified_count > 0 {
                            suffix.push_str(&format!(
                                ", {} unverified. Run Full Check",
                                c.unverified_count
                            ));
                        }
                        if c.failed_count > 0 {
                            suffix.push_str(&format!(", {} failed", c.failed_count));
                        }
                        if c.conflicts_count > 0 {
                            suffix.push_str(&format!(", {} conflict(s) skipped", c.conflicts_count));
                        }
                        if c.skipped_duplicates > 0 {
                            suffix.push_str(&format!(
                                ", {} duplicate(s) already backed up",
                                c.skipped_duplicates
                            ));
                        }
                        notes.push(format!(
                            "Cloud '{}': ↑{} uploaded, ↓{} downloaded{suffix}.",
                            profile.name, c.uploaded_count, c.downloaded_count
                        ));
                    }
                    Err(e) => {
                        if !cancel.is_cancelled() {
                            let _ = db.update_cloud_freshness(
                                &profile.id,
                                false,
                                false,
                                "failed",
                                Some(&e.to_string()),
                                profile.pending_upload_count,
                                profile.pending_download_count,
                                profile.pending_bytes,
                            );
                            stage_errors += 1;
                            let _ = db.add_job_item(
                                &job_id,
                                "cloud",
                                &profile.name,
                                None,
                                "failed",
                                0,
                                Some(&e.to_string()),
                            );
                            notes.push(format!("Cloud '{}' error: {e}", profile.name));
                        }
                    }
                }
                lock.invalidate_cloud_snapshot(&db);
                if cancel.is_cancelled() {
                    lock.suppress_followup_on_cancel();
                    break;
                }
            }
        }

        // Stage 4: Sync the selected external drives.
        let mut external_synced = 0usize;
        if run_backups && !cancel.is_cancelled() {
            for profile in drive_targets {
                if cancel.is_cancelled() {
                    break;
                }
                let pid = &profile.id;
                let Some(mut lock) = held_ext_locks.remove(pid) else { continue };
                if !lock.start_backup(&cancel, || {
                    stage_message("external", format!("Drive backup queued for '{}'…", profile.name));
                }) {
                    lock.suppress_followup_on_cancel();
                    break;
                }
                if truongsync_sync::external::resolve_external_target(&profile).is_none() {
                    stage_errors += 1;
                    let msg = "Drive disconnected. Backup skipped.";
                    let _ = db.update_external_freshness(pid, false, false, "failed", Some(msg),
                        profile.pending_push_count, profile.pending_pull_count, profile.pending_bytes);
                    let _ = db.add_job_item(&job_id, "external", &profile.name, None, "failed", 0, Some(msg));
                    notes.push(format!("External '{}': {msg}", profile.name));
                    continue;
                }
                stage_message("external", format!("Scanning external drive '{}'…", profile.name));
                let app_e = app.clone();
                let jid_e = job_id.clone();
                match sync_external_profile(
                    &profile,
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
                        external_synced += 1;
                        log_external_issues(&db, &job_id, &profile.name, &e);
                        if e.failed_count == 0 {
                            if let Some(st) = app.try_state::<AppState>() {
                                st.deferred_on_connect.lock().remove(pid);
                            }
                        }
                        stage_errors += e.failed_count + e.conflicts_count;
                        let mut suffix = String::new();
                        if e.failed_count > 0 {
                            suffix.push_str(&format!(", {} failed", e.failed_count));
                        }
                        if e.conflicts_count > 0 {
                            suffix.push_str(&format!(", {} conflict(s) skipped", e.conflicts_count));
                        }
                        notes.push(format!(
                            "External '{}': ↑{} copied, ↓{} pulled{suffix}.",
                            profile.name, e.pushed_count, e.pulled_count
                        ));
                    }
                    Err(e) => {
                        if !cancel.is_cancelled() {
                            let _ = db.update_external_freshness(
                                &profile.id,
                                false,
                                false,
                                "failed",
                                Some(&e.to_string()),
                                profile.pending_push_count,
                                profile.pending_pull_count,
                                profile.pending_bytes,
                            );
                            stage_errors += 1;
                            let _ = db.add_job_item(
                                &job_id,
                                "external",
                                &profile.name,
                                None,
                                "failed",
                                0,
                                Some(&e.to_string()),
                            );
                            notes.push(format!("External '{}' error: {e}", profile.name));
                        }
                    }
                }
                if cancel.is_cancelled() {
                    lock.suppress_followup_on_cancel();
                    break;
                }
            }
        }
        if cancel.is_cancelled() {
            for g in held_cloud_locks.values() {
                g.suppress_followup_on_cancel();
            }
            for g in held_ext_locks.values() {
                g.suppress_followup_on_cancel();
            }
        }
        drop(held_cloud_locks);
        drop(held_ext_locks);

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

        let status = if was_cancelled {
            "cancelled"
        } else if import_res.files_failed > 0 || stage_errors > 0 {
            "partial"
        } else {
            "succeeded"
        };
        let _ = db.finish_job(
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
) -> Result<Vec<WatchedGpxMatch>, String> {
    let settings = state.db.load_settings().map_err(map_err)?;
    let folder = folder_override
        .filter(|s| !s.trim().is_empty())
        .or(settings.watched_gpx_folder);
    let Some(folder) = folder else {
        return Ok(Vec::new());
    };
    let e = DateTime::parse_from_rfc3339(&earliest_utc)
        .map_err(|err| err.to_string())?
        .with_timezone(&chrono::Utc);
    let l = DateTime::parse_from_rfc3339(&latest_utc)
        .map_err(|err| err.to_string())?
        .with_timezone(&chrono::Utc);
    tokio::task::spawn_blocking(move || find_matching_gpx_files(Path::new(&folder), e, l))
        .await
        .map_err(|err| err.to_string())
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
    let settings = state.db.load_settings().map_err(map_err)?;
    tokio::task::spawn_blocking(move || {
        let gpx = load_gpx_files(&gpx_files)?;
        build_geotag_plan(
            &target_paths,
            &gpx,
            clock_offset_secs,
            max_gap_secs,
            overwrite_existing,
            &settings,
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err)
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
    let unique_dirs: Vec<PathBuf> = {
        let mut set = HashSet::new();
        for item in &items {
            let p = Path::new(&item.path);
            let dir = p
                .parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or(p);
            if !dir.as_os_str().is_empty() {
                set.insert(dir.to_path_buf());
            }
        }
        set.into_iter().collect()
    };
    let settings = state.db.load_settings().map_err(map_err)?;
    let _write_roots_guard = state.register_write_roots(&unique_dirs);
    let (held_cloud_locks, held_ext_locks) =
        lock_overlapping_profiles(&state, &app, &unique_dirs, ProfileRole::Running)?;

    let db = state.db.clone();
    let cancel = cancel_reg.token.clone();

    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<GeotagExecutionResult> {
        let _write_roots_guard = _write_roots_guard;
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        let job_id = db.create_job("geotag", "EXIF GPS Geotag", items.len() as i64, 0)?;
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

        let res = match write_geotags_batch_with_hook(
            &items,
            settings.exiftool_path_override.as_deref(),
            settings.bump_mtime_on_backfill,
            &cancel,
            |_| true,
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
                if let Err(e) = rec.remember_edit(&db_hook, record_backfill_updates) {
                    tracing::warn!("Could not record GPS edit: {e}");
                }
            },
        ) {
            Ok(r) => r,
            Err(e) => {
                let st = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                let _ = db.finish_job(&job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                return Err(e);
            }
        };

        log_failures(&db, &job_id, "geotag", &res.failures);
        let status = if res.cancelled || cancel.is_cancelled() {
            "cancelled"
        } else if res.failed_count > 0 {
            "partial"
        } else {
            "succeeded"
        };
        let _ = db.finish_job(
            &job_id,
            status,
            res.tagged_count as i64,
            res.skipped_count as i64,
            res.failed_count as i64,
            0,
            serde_json::to_string(&res).ok().as_deref(),
            None,
        );
        let _ = app.emit("jobs-updated", Some(job_id.clone()));
        Ok(res)
    })
    .await
    .map_err(|e| e.to_string())?;

    // `_write_roots_guard` was already dropped inside `spawn_blocking` before awaiting, so
    // any queued follow-up sync spawned when `held_*_locks` drop never races a live write root.
    if cancel_reg.token.is_cancelled() {
        for g in held_cloud_locks.values() {
            g.suppress_followup_on_cancel();
        }
        for g in held_ext_locks.values() {
            g.suppress_followup_on_cancel();
        }
    }
    drop(held_cloud_locks);
    drop(held_ext_locks);

    res.map_err(map_err)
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
    // Hold the per-profile lock across the DB write (preserving queued follow-ups if enabled).
    let edit_lock = if !profile.id.trim().is_empty() {
        let Some(g) = state.try_lock_cloud(&profile.id, Some(app), None) else {
            return Err(
                "Cannot edit a cloud profile while it is actively syncing or verifying.".into(),
            );
        };
        Some(g)
    } else {
        None
    };
    profile.local_root = profile.local_root.trim().to_string();
    if profile.name.trim().is_empty() || profile.local_root.is_empty() {
        return Err("Profile name and local folder root are required.".into());
    }
    if !Path::new(&profile.local_root).is_absolute() {
        return Err("Local folder root must be an absolute path.".into());
    }
    profile.remote_name = validate_rclone_remote_name(&profile.remote_name).map_err(map_err)?;
    profile.direction = if profile.direction == "push_only" {
        "push_only".into()
    } else {
        "two_way_additive".into()
    };
    validate_schedule(&profile.schedule_mode, &profile.schedule_value)?;
    profile.stale_after_days = profile.stale_after_days.max(1);
    let saved = truongsync_sync::cloud::save_cloud_profile(
        &state.db,
        &mut profile,
        &state.paths.rclone_config_path,
    )
    .map_err(map_err)?;
    if !profile.enabled {
        if let Some(ref g) = edit_lock {
            g.suppress_followup_on_cancel();
        }
    }
    Ok(saved)
}

#[tauri::command]
pub fn delete_cloud_profile(state: State<'_, AppState>, id: String) -> Result<(), String> {
    let Some(_del_lock) = state.try_lock_cloud(&id, None, None) else {
        return Err(
            "Cannot delete a cloud profile while it is actively syncing or verifying.".into(),
        );
    };
    state.db.delete_cloud_profile(&id).map_err(map_err)
}

#[tauri::command]
pub fn import_rclone_conf(
    state: State<'_, AppState>,
    source_path: String,
) -> Result<Vec<String>, String> {
    let cloud_jobs = state.cloud_locks.active.lock();
    if !cloud_jobs.is_empty() || state.is_quiescing() {
        return Err("Wait for cloud operations to finish before importing accounts.".into());
    }
    import_rclone_config(Path::new(&source_path), &state.paths.rclone_config_path).map_err(map_err)
}

#[tauri::command]
pub fn list_rclone_remotes_cmd(state: State<'_, AppState>) -> Vec<String> {
    list_rclone_remotes(&state.paths.rclone_config_path)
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
    let _config_lock = state
        .try_lock_cloud(":config", None, None)
        .ok_or("Finish the current account connection first.")?;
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
        return Err("A cloud sync or verify is already running for this profile.".into());
    };
    let settings = state.db.load_settings().map_err(map_err)?;
    let profile = state
        .db
        .get_cloud_profile(&profile_id)
        .map_err(map_err)?
        .ok_or_else(|| "Cloud profile not found".to_string())?;
    if state.overlaps_active_write_root(Path::new(profile.local_root.trim())) {
        return Err(
            "Cannot verify this cloud profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    }
    let db = state.db.clone();
    let conf = state.paths.rclone_config_path.clone();
    let cancel = cancel_reg.token.clone();

    let res = tokio::task::spawn_blocking(move || {
        verify_cloud_profile_cancellable(
            &profile,
            &db,
            settings.rclone_path_override.as_deref(),
            &conf,
            deep_md5,
            &cancel,
        )
    })
    .await
    .map_err(|e| e.to_string())?;

    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
    }
    let _ = app.emit("profiles-updated", ());
    if res.is_err() && !cancel_reg.token.is_cancelled() {
        let _ = app.emit("jobs-updated", format!("verify-cloud:{profile_id}"));
    }
    Ok(res.map_err(map_err)?.for_window())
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
            "A cloud sync is already running for this profile. A follow-up pass has been queued."
                .into(),
        );
    };

    let settings = state.db.load_settings().map_err(map_err)?;
    let profile = state
        .db
        .get_cloud_profile(&profile_id)
        .map_err(map_err)?
        .ok_or_else(|| "Cloud profile not found".to_string())?;
    if state.overlaps_active_write_root(Path::new(profile.local_root.trim())) {
        return Err(
            "Cannot sync this cloud profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    }
    let db = state.db.clone();
    let conf = state.paths.rclone_config_path.clone();
    let lock_guard = Arc::new(lock_guard);
    let progress_lock = Arc::clone(&lock_guard);
    let cancel = cancel_reg.token.clone();

    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<CloudSyncResult> {
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
        let kind = if restore_mode {
            "cloud_restore"
        } else {
            "cloud_sync"
        };
        let title = if restore_mode {
            format!("Restore from Drive: {}", profile.name)
        } else {
            format!("Cloud Sync: {}", profile.name)
        };
        let job_id = db.create_job(kind, &title, 0, 0)?;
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
            |u| {
                if u.uploading {
                    progress_lock.mark_uploading();
                }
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
        progress_lock.invalidate_cloud_snapshot(&db);
        match out {
            Ok(s) => {
                log_cloud_issues(&db, &job_id, &profile.name, &s);
                let _ = db.finish_job(
                    &job_id,
                    if s.failed_count > 0 || s.conflicts_count > 0 || s.unverified_count > 0 {
                        "partial"
                    } else {
                        "succeeded"
                    },
                    (s.uploaded_count + s.downloaded_count + s.backfill_replaced_count) as i64,
                    (s.skipped_tombstones + s.skipped_duplicates) as i64,
                    (s.failed_count + s.conflicts_count) as i64,
                    0,
                    serde_json::to_string(&s).ok().as_deref(),
                    None,
                );
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Ok(s)
            }
            Err(e) => {
                if !cancel.is_cancelled() {
                    let _ = db.update_cloud_freshness(
                        &profile.id,
                        false,
                        false,
                        "failed",
                        Some(&e.to_string()),
                        profile.pending_upload_count,
                        profile.pending_download_count,
                        profile.pending_bytes,
                    );
                }
                let st = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                let _ = db.finish_job(&job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Err(e)
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
    }
    res.map_err(map_err)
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
    let edit_lock = if !profile.id.trim().is_empty() {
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
    if profile.name.trim().is_empty()
        || profile.local_root.is_empty()
        || profile.volume_label.trim().is_empty()
    {
        return Err("Profile name, local folder root, and drive label are required.".into());
    }
    if !Path::new(&profile.local_root).is_absolute() {
        return Err("Local folder root must be an absolute path.".into());
    }
    validate_schedule(&profile.schedule_mode, &profile.schedule_value)?;
    profile.stale_after_days = profile.stale_after_days.max(1);
    let saved = state
        .db
        .upsert_external_profile(&profile)
        .map_err(map_err)?;
    if !profile.enabled || profile.schedule_mode != "on_connect" {
        state.deferred_on_connect.lock().remove(&saved);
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
    let Some(_del_lock) = state.try_lock_external(&id, None, None) else {
        return Err(
            "Cannot delete an external drive profile while it is actively syncing or verifying."
                .into(),
        );
    };
    state.deferred_on_connect.lock().remove(&id);
    state.db.delete_external_profile(&id).map_err(map_err)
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
    let profile = state
        .db
        .get_external_profile(&profile_id)
        .map_err(map_err)?
        .ok_or_else(|| "External drive profile not found".to_string())?;
    if state.overlaps_active_write_root(Path::new(profile.local_root.trim())) {
        return Err(
            "Cannot access this external backup profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    }
    let db = state.db.clone();
    let cancel = cancel_reg.token.clone();
    let res = tokio::task::spawn_blocking(move || {
        verify_external_profile_cancellable(&profile, &db, deep_md5, &cancel)
    })
    .await
    .map_err(|e| e.to_string())?;
    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
    }
    let _ = app.emit("profiles-updated", ());
    if res.is_err() && !cancel_reg.token.is_cancelled() {
        let _ = app.emit("jobs-updated", format!("verify-ext:{profile_id}"));
    }
    Ok(res.map_err(map_err)?.for_window())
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

    let settings = state.db.load_settings().map_err(map_err)?;
    let profile = state
        .db
        .get_external_profile(&profile_id)
        .map_err(map_err)?
        .ok_or_else(|| "External drive profile not found".to_string())?;
    if state.overlaps_active_write_root(Path::new(profile.local_root.trim())) {
        return Err(
            "Cannot access this external backup profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    }
    let db = state.db.clone();
    let cancel = cancel_reg.token.clone();

    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<ExternalSyncResult> {
        let _guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);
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
                log_external_issues(&db, &job_id, &profile.name, &s);
                let _ = db.finish_job(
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
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Ok(s)
            }
            Err(e) => {
                if !cancel.is_cancelled() {
                    let _ = db.update_external_freshness(
                        &profile.id,
                        false,
                        false,
                        "failed",
                        Some(&e.to_string()),
                        profile.pending_push_count,
                        profile.pending_pull_count,
                        profile.pending_bytes,
                    );
                }
                let st = if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    "failed"
                };
                let _ = db.finish_job(&job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app.emit("profiles-updated", ());
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                Err(e)
            }
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    if (!restore_mode && res.as_ref().is_ok_and(|s| s.failed_count == 0))
        || cancel_reg.token.is_cancelled()
    {
        state.deferred_on_connect.lock().remove(&profile_id);
    }
    if cancel_reg.token.is_cancelled() {
        lock_guard.suppress_followup_on_cancel();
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

#[tauri::command]
pub fn show_main_window_cmd(app: AppHandle) {
    show_main_window(&app);
}

/// Opens the main window on one of its pages (the tray mini view's Import SD Card button).
#[tauri::command]
pub fn open_main_tab(app: AppHandle, tab: String) -> Result<(), String> {
    if !matches!(
        tab.as_str(),
        "import" | "geotag" | "cloud" | "backup" | "activity" | "settings"
    ) {
        return Err(format!("Unknown page: {tab}"));
    }
    show_main_window(&app);
    let _ = app.emit("navigate-tab", tab);
    Ok(())
}

/// Starts a sync of every enabled cloud profile in the background (the tray mini view's Sync Now).
#[tauri::command]
pub fn sync_all_cloud_now(app: AppHandle) {
    tauri::async_runtime::spawn(crate::watcher::trigger_all_enabled_cloud_syncs(app));
}

#[tauri::command]
pub fn quit_app_cmd(app: AppHandle) {
    crate::quit::ask_to_quit(&app);
}

/// Stops running jobs (rclone, exiftool) cleanly and exits. The quit warning (`quit.rs`) calls
/// this once the user agreed or nothing was running.
pub fn quit_now(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        if let Some(state) = app.try_state::<AppState>() {
            state.begin_shutdown();
            state.cancel_all_and_wait(std::time::Duration::from_secs(2));
        }
        app.exit(0);
    });
}

/// Settings' Install button. The automatic updater calls `install_update` with `auto` true.
#[tauri::command]
pub async fn install_native_update(app: AppHandle) -> Result<(), String> {
    install_update(app, false).await
}

/// Installs through the template's `updater.rs`, after checking that no import, sync or backup
/// would be cut short.
pub(crate) async fn install_update(app: AppHandle, auto: bool) -> Result<(), String> {
    app.state::<AppState>().check_update_idle(auto)?;
    crate::updater::install_update::<AppState>(app, auto).await
}

impl crate::updater::UpdaterAppState for AppState {
    fn try_lock_update(&self) -> Option<crate::updater::UpdateLockGuard> {
        crate::updater::UpdateLockGuard::try_acquire(&self.update_running)
    }
    fn try_enter_update_quiesce(
        &self,
        auto: bool,
    ) -> Result<crate::updater::UpdateLockGuard, String> {
        // Block new registrations first, then recheck jobs that started during download.
        let guard = crate::updater::UpdateLockGuard::set_scoped(&self.update_quiescing);
        self.check_update_idle(auto)?;
        Ok(guard)
    }
    fn begin_shutdown(&self) {
        AppState::begin_shutdown(self);
    }
    fn cancel_all_and_wait(&self, timeout: std::time::Duration) {
        AppState::cancel_all_and_wait(self, timeout);
    }
    fn data_dir(&self) -> &Path {
        &self.home_root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updater::UpdaterAppState;

    fn test_state(dir: &Path) -> AppState {
        let paths = StoragePaths::from_data_dir(dir.join("data"));
        paths.ensure_dirs().unwrap();
        let db = DbHandle::open(&paths.db_path).unwrap();
        AppState::new(db, paths, dir.to_path_buf(), None)
    }

    fn scan_test_card(state: &AppState, root: &Path, id: &str) {
        let source = root.join(id);
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("clip.mp4"), id).unwrap();
        let mut scan =
            truongsync_ingest::transfer::scan_media_source(&source, &AppSettings::default())
                .unwrap();
        scan.scan_id = id.into();
        scan.volume_uuid = Some(format!("volume-{id}"));
        state.import_scans.lock().latest = Some(Arc::new(scan));
    }

    #[test]
    fn queued_scans_survive_new_cards_and_release_independently() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        scan_test_card(&state, tmp.path(), "discarded");
        for id in ["first", "second"] {
            scan_test_card(&state, tmp.path(), id);
            state.pin_import_scan(id.into()).unwrap();
        }
        scan_test_card(&state, tmp.path(), "draft");
        assert!(state.pin_import_scan("discarded".into()).is_err());
        assert!(state.import_scan("discarded").is_err());
        let running = state.import_scan("first").unwrap();
        state.release_import_scan("first");
        state.release_import_scan("first");
        assert!(state.import_scan("first").is_err());
        assert_eq!(running.volume_uuid.as_deref(), Some("volume-first"));
        assert_eq!(running.files.len(), 1);
        let next = state.import_scan("second").unwrap();
        assert_eq!(next.volume_uuid.as_deref(), Some("volume-second"));
        assert!(state.busy_reason().unwrap().contains("queued"));
        assert!(state.try_enter_update_quiesce(true).is_err());
        state.release_import_scan("second");
        assert!(state.busy_reason().is_none());
        assert!(state.import_scan("draft").is_ok());
        let _install = state.try_enter_update_quiesce(false).unwrap();
        assert!(state.pin_import_scan("draft".into()).is_err());
    }

    #[test]
    fn reloading_clears_queued_scans_without_interrupting_a_running_import() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        state.bootstrap_imports();
        scan_test_card(&state, tmp.path(), "first");
        state.pin_import_scan("first".into()).unwrap();
        let running = state.import_scan("first").unwrap();
        let import = state.try_register_cancel("import-pipeline").unwrap();
        scan_test_card(&state, tmp.path(), "second");
        state.pin_import_scan("second".into()).unwrap();
        let scanning = state.try_register_cancel("card-scan").unwrap();
        state.bootstrap_imports();
        assert!(scanning.token.is_cancelled());
        assert!(!import.token.is_cancelled());
        assert_eq!(running.scan_id, "first");
        assert!(state.import_scan("first").is_err());
        assert!(state.import_scan("second").is_err());
        drop(scanning);
        drop(import);
        assert!(state.busy_reason().is_none());
    }

    fn reserve_for_card(state: &AppState, kind: LockKind) -> Option<ProfileLockGuard> {
        let table = match kind {
            LockKind::Cloud => &state.cloud_locks,
            LockKind::External => &state.external_locks,
        };
        ProfileLockGuard::acquire(table, kind, "photos", None, None, ProfileRole::Importing)
    }

    #[test]
    fn card_can_copy_during_upload_but_its_own_backup_waits_for_a_fresh_pass() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let first = state.try_lock_import().unwrap();
        let mut upload = reserve_for_card(&state, LockKind::Cloud).unwrap();
        let mut drive = reserve_for_card(&state, LockKind::External).unwrap();
        assert!(state.try_lock_import().is_none());
        upload.queue_backup();
        drive.queue_backup();
        drop(first);
        let cancel = CancellationToken::new();
        assert!(upload.start_backup(&cancel, || panic!("first pass should start")));
        let second = state.try_lock_import().unwrap();
        let mut next = reserve_for_card(&state, LockKind::Cloud).unwrap();
        let next_drive = reserve_for_card(&state, LockKind::External).unwrap();
        let mut waited = false;
        assert!(next.wait_for_import(true, &cancel, || {
            waited = true;
            upload.mark_uploading();
        }));
        assert!(waited, "do not copy into a scan or download");
        next.invalidate_cloud_snapshot(&state.db);
        assert!(state.cloud_locks.active.lock()["photos"].changed_during_upload);
        assert!(state.try_lock_cloud("photos", None, None).is_none());
        assert!(reserve_for_card(&state, LockKind::Cloud).is_none());
        // The first card's future drive backup cannot read half-written files.
        let mut drive_waited = false;
        assert!(drive.start_backup(&cancel, || {
            drive_waited = true;
            drop(next_drive);
        }));
        assert!(drive_waited);
        let waiting = reserve_for_card(&state, LockKind::External).unwrap();
        let cancel_wait = CancellationToken::new();
        assert!(!waiting.wait_for_import(false, &cancel_wait, || cancel_wait.cancel()));
        drop(waiting);
        assert!(state.is_external_locked("photos"));
        let retry = reserve_for_card(&state, LockKind::External).unwrap();
        assert!(retry.wait_for_import(false, &cancel, || drop(drive)));
        drop(retry);
        next.queue_backup();
        drop(second);
        assert!(state.try_lock_import().is_some());
        assert!(state.check_update_idle(false).is_err());
        let mut queued = false;
        assert!(next.start_backup(&cancel, || {
            queued = true;
            drop(upload);
        }));
        assert!(queued, "never run two passes on a single profile");
        assert!(!state.cloud_locks.active.lock()["photos"].changed_during_upload);
        drop(next);
        assert!(state.busy_reason().is_none());
    }

    #[test]
    fn cancelling_an_upload_preserves_a_new_cards_backup_but_not_an_old_followup() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let upload = state
            .try_lock_cloud("photos", None, FollowupSpec::from_sync(true, false))
            .unwrap();
        upload.mark_uploading();
        assert!(state
            .try_lock_cloud("photos", None, FollowupSpec::from_sync(true, true))
            .is_none());
        let mut card = reserve_for_card(&state, LockKind::Cloud).unwrap();
        let cancel = CancellationToken::new();
        assert!(card.wait_for_import(true, &cancel, || panic!("safe to add new photos")));
        let mut waited = false;
        assert!(card.wait_for_import(false, &cancel, || {
            waited = true;
            upload.suppress_followup_on_cancel();
            drop(upload);
        }));
        assert!(waited, "in-place edits must wait for the upload");
        assert!(state.cloud_locks.active.lock()["photos"].followup.is_none());
        card.queue_backup();
        assert!(card.start_backup(&cancel, || panic!("upload already exited")));
        drop(card);
        assert!(!state.is_cloud_locked("photos"));
    }

    #[test]
    fn cancelling_a_waiting_backup_does_not_release_or_cancel_the_uploader() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let upload = state
            .try_lock_cloud("photos", None, FollowupSpec::from_sync(true, false))
            .unwrap();
        upload.mark_uploading();
        let first = state.register_cancel_exact("one".into(), CancellationToken::new());
        let second = state.register_cancel_exact("two".into(), CancellationToken::new());
        let mut card = reserve_for_card(&state, LockKind::Cloud).unwrap();
        card.queue_backup();
        assert!(!card.start_backup(&second.token, || assert!(state.cancel_by_id("two"))));
        drop(card);
        assert!(!first.token.is_cancelled());
        assert!(state.is_cloud_locked("photos"));
        drop(upload);
        assert!(!state.is_cloud_locked("photos"));
        for request in [None, FollowupSpec::from_sync(true, true)] {
            let _verify_or_restore = state.try_lock_cloud("photos", None, request).unwrap();
            assert!(reserve_for_card(&state, LockKind::Cloud).is_none());
        }
        for request in [
            None,
            FollowupSpec::from_sync(true, true),
            FollowupSpec::from_sync(true, false),
        ] {
            let _standalone = state.try_lock_external("photos", None, request).unwrap();
            assert!(reserve_for_card(&state, LockKind::External).is_none());
        }
    }

    #[test]
    fn move_requires_a_connected_writable_backup_when_selected() {
        for writable in [None, Some(false)] {
            let err = require_move_backup("Archive", writable)
                .unwrap_err()
                .to_string();
            assert!(err.contains("Archive") && err.contains("Copy"));
        }
        require_move_backup("Archive", Some(true)).unwrap();
    }

    #[test]
    fn cancelling_a_cloud_check_only_stops_that_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        let check = state.try_register_cancel("verify-cloud:1").unwrap();
        let other = state.try_register_cancel("verify-cloud:10").unwrap();
        let import = state.try_register_cancel("import-pipeline").unwrap();
        assert!(state.cancel_by_id("verify-cloud:1"));
        assert!(check.token.is_cancelled());
        drop(check);
        assert!(!state.cancel_by_id("verify-cloud:1"));
        assert!(!other.token.is_cancelled() && !import.token.is_cancelled());
    }

    #[test]
    fn activity_keeps_the_stage_file_and_reason_after_a_partial_import() {
        let tmp = tempfile::tempdir().unwrap();
        let db = test_state(tmp.path()).db;
        let id = db.create_job("pipeline", "Photos", 1, 0).unwrap();
        log_failures(
            &db,
            &id,
            "geotag",
            &[("DSCN0020.DNG".into(), "Read-only".into())],
        );
        log_failures(
            &db,
            &id,
            "external",
            &[("Trip/a.xmp".into(), "Drive full".into())],
        );
        log_conflicts(&db, &id, "cloud", "Backup", 2);
        db.finish_job(&id, "partial", 1, 0, 2, 0, None, None)
            .unwrap();
        let items = db.list_job_items(&id, 300).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].stage, "geotag");
        assert_eq!(items[0].source_path, "DSCN0020.DNG");
        assert_eq!(items[0].message.as_deref(), Some("Read-only"));
        assert_eq!(items[1].stage, "external");
        assert_eq!(items[1].source_path, "Trip/a.xmp");
        assert_eq!(items[1].message.as_deref(), Some("Drive full"));
        assert_eq!(items[2].status, "review");
    }

    #[test]
    fn update_defers_when_an_import_starts_during_download() {
        let tmp = tempfile::tempdir().unwrap();
        let state = test_state(tmp.path());
        for auto in [false, true] {
            state.check_update_idle(auto).unwrap();
            let _download = state.try_lock_update().unwrap();
            let job = state.try_register_cancel("import-pipeline").unwrap();
            let import = state.try_lock_import().unwrap();
            let err = state.try_enter_update_quiesce(auto).err().unwrap();
            assert!(err.contains("imported"));
            assert_eq!(err.starts_with(crate::auto_update::BUSY_ERROR_PREFIX), auto);
            assert!(!job.token.is_cancelled());
            assert!(!state.is_quiescing());
            drop(import);
            drop(job);

            let install = state.try_enter_update_quiesce(auto).unwrap();
            assert!(state.try_register_cancel("bg-cloud:test").is_none());
            drop(install);
            assert!(state.try_register_cancel("bg-cloud:test").is_some());
        }
    }
}
