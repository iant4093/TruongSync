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
use truongsync_geo::gpx::{find_matching_gpx_files, load_gpx_files, WatchedGpxMatch};
use truongsync_geo::matcher::{build_geotag_plan, GeotagPlan, PhotoGpsMatch};
use truongsync_ingest::template::{list_or_init_year_categories, sanitize_segment};
use truongsync_ingest::transfer::{
    build_import_plan_with_options, execute_import_plan, run_preflight_checks, scan_media_source,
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

use crate::power::{is_on_battery, SleepGuard};
use crate::tray::show_main_window;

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

#[derive(Default)]
struct ProfileLockTable {
    active: HashSet<String>,
    followup: HashMap<String, FollowupSpec>,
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
        self.suppress_followup.store(true, Ordering::SeqCst);
    }

    /// Clears a queued `normal_sync` follow-up flag when the caller is about to run a normal
    /// sync immediately under this handed-off lock (preserving `restore_mode` if queued).
    pub fn clear_pending_normal_sync(&self) {
        let mut guard = self.table.lock();
        if let Some(spec) = guard.followup.get_mut(&self.key) {
            spec.normal_sync = false;
            if !spec.restore_mode {
                guard.followup.remove(&self.key);
            }
        }
    }
}

impl Drop for ProfileLockGuard {
    fn drop(&mut self) {
        let maybe_spec = {
            let mut guard = self.table.lock();
            guard.active.remove(&self.key);
            guard.followup.remove(&self.key)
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

pub struct AppState {
    pub db: DbHandle,
    pub paths: StoragePaths,
    pub initial_import_volume: Mutex<Option<String>>,
    bootstrapped: AtomicBool,
    shutting_down: AtomicBool,
    update_quiescing: Arc<AtomicBool>,
    import_running: Arc<AtomicBool>,
    geotag_running: Arc<AtomicBool>,
    update_running: Arc<AtomicBool>,
    active_write_roots: Arc<Mutex<Vec<(u64, PathBuf)>>>,
    pub deferred_on_connect: Mutex<HashSet<String>>,
    active_cancels: Arc<Mutex<HashMap<String, CancellationToken>>>,
    cloud_locks: Arc<Mutex<ProfileLockTable>>,
    external_locks: Arc<Mutex<ProfileLockTable>>,
}

impl AppState {
    pub fn new(db: DbHandle, paths: StoragePaths, initial_import_volume: Option<String>) -> Self {
        Self {
            db,
            paths,
            initial_import_volume: Mutex::new(initial_import_volume),
            bootstrapped: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            update_quiescing: Arc::new(AtomicBool::new(false)),
            import_running: Arc::new(AtomicBool::new(false)),
            geotag_running: Arc::new(AtomicBool::new(false)),
            update_running: Arc::new(AtomicBool::new(false)),
            active_write_roots: Arc::new(Mutex::new(Vec::new())),
            deferred_on_connect: Mutex::new(HashSet::new()),
            active_cancels: Arc::new(Mutex::new(HashMap::new())),
            cloud_locks: Arc::new(Mutex::new(ProfileLockTable::default())),
            external_locks: Arc::new(Mutex::new(ProfileLockTable::default())),
        }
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

    pub fn try_lock_update(&self) -> Option<FlagLockGuard> {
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

    /// What an automatic update must not cut short, in plain words, or `None` when idle.
    pub fn busy_reason(&self) -> Option<String> {
        if self.is_import_running() {
            return Some("Photos are being imported".into());
        }
        if self.is_geotag_running() {
            return Some("Photos are being geotagged".into());
        }
        if !self.cloud_locks.lock().active.is_empty() {
            return Some("A cloud sync is running".into());
        }
        if !self.external_locks.lock().active.is_empty() {
            return Some("A drive backup is running".into());
        }
        if !self.active_cancels.lock().is_empty() || !self.active_write_roots.lock().is_empty() {
            return Some("A job is running".into());
        }
        None
    }

    pub fn is_cloud_locked(&self, profile_id: &str) -> bool {
        self.cloud_locks.lock().active.contains(profile_id)
    }

    pub fn is_external_locked(&self, profile_id: &str) -> bool {
        self.external_locks.lock().active.contains(profile_id)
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
        let mut guard = self.cloud_locks.lock();
        if guard.active.contains(profile_id) {
            if let Some(spec) = followup_if_busy {
                guard
                    .followup
                    .entry(profile_id.to_string())
                    .and_modify(|cur| cur.merge(spec))
                    .or_insert(spec);
            }
            return None;
        }
        guard.active.insert(profile_id.to_string());
        Some(ProfileLockGuard {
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
                guard
                    .followup
                    .entry(profile_id.to_string())
                    .and_modify(|cur| cur.merge(spec))
                    .or_insert(spec);
            }
            return None;
        }
        guard.active.insert(profile_id.to_string());
        Some(ProfileLockGuard {
            table: Arc::clone(&self.external_locks),
            kind: LockKind::External,
            key: profile_id.to_string(),
            followup_app: app_for_followup,
            suppress_followup: Arc::new(AtomicBool::new(false)),
        })
    }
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
                    if let Some(ref jid) = job_id {
                        let _ = db.finish_job(
                            jid,
                            if s.failed_count > 0 || s.conflicts_count > 0 {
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
            let _ = app_clone.emit("jobs-updated", job_id);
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
            let _ = app_clone.emit("profiles-updated", ());
            ok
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
                        let _ = db.finish_job(
                            jid,
                            if s.failed_count > 0 {
                                "partial"
                            } else {
                                "succeeded"
                            },
                            (s.pushed_count + s.pulled_count + s.backfill_replaced_count) as i64,
                            0,
                            s.failed_count as i64,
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
            let _ = app_clone.emit("jobs-updated", job_id);
            succeeded
        } else {
            let ok = verify_external_profile_cancellable(&profile, &db, false, &cancel)
                .map(|r| r.volume_connected)
                .unwrap_or(false);
            let _ = app_clone.emit("profiles-updated", ());
            ok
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

/// Resolves symlinks on the longest existing ancestor and re-appends any non-existent tail
/// components so overlap checks catch not-yet-created subdirectories beneath symlinked roots.
fn canonical_or_norm(p: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(p) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    while !cur.exists() {
        let Some(name) = cur.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        match cur.parent() {
            Some(parent) if parent != cur && !parent.as_os_str().is_empty() => {
                cur = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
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
    if ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca) {
        return true;
    }
    truongsync_db::models::relative_normalized(&ca, &cb).is_some()
        || truongsync_db::models::relative_normalized(&cb, &ca).is_some()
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
) -> Result<OverlappingProfileLocks, String> {
    let mut cloud_profiles = state.db.list_cloud_profiles().map_err(map_err)?;
    cloud_profiles.sort_by(|a, b| a.id.cmp(&b.id));
    let mut ext_profiles = state.db.list_external_profiles().map_err(map_err)?;
    ext_profiles.sort_by(|a, b| a.id.cmp(&b.id));

    let mut cloud_guards = HashMap::new();
    for p in cloud_profiles {
        let p_root = Path::new(p.local_root.trim());
        if !p.local_root.trim().is_empty() && targets.iter().any(|t| paths_overlap(p_root, t)) {
            let Some(g) = state.try_lock_cloud(&p.id, Some(app.clone()), None) else {
                return Err(format!(
                    "Cannot {action_label} while Google Drive profile '{}' is actively syncing or verifying this folder.",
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
            let Some(g) = state.try_lock_external(&p.id, Some(app.clone()), None) else {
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
    state.bootstrapped.store(true, Ordering::SeqCst);
    // Take once so React StrictMode / reload never re-triggers initial auto-import forever
    let initial_vol = state.initial_import_volume.lock().take();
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

#[tauri::command]
pub async fn scan_card(
    state: State<'_, AppState>,
    source_root: String,
) -> Result<CardScanResult, String> {
    // Cancel any previous in-flight card scan before starting a new one.
    state.cancel_by_prefix("card-scan#");
    let Some(cancel_reg) = state.try_register_cancel("card-scan") else {
        return Err("TruongSync is updating or shutting down.".into());
    };
    let cancel = cancel_reg.token.clone();
    let settings = state.db.load_settings().map_err(map_err)?;
    let res = tokio::task::spawn_blocking(move || {
        scan_media_source_cancellable(Path::new(&source_root), &settings, &cancel)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(map_err);
    drop(cancel_reg);
    res
}

#[tauri::command]
pub async fn preflight_import(
    scan: CardScanResult,
    dest_root: String,
    is_move: bool,
) -> Result<PreflightReport, String> {
    tokio::task::spawn_blocking(move || run_preflight_checks(&scan, Path::new(&dest_root), is_move))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub fn preview_import_plan(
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
        if id == "card-scan" {
            return state.cancel_by_prefix("card-scan#");
        }
        return state.cancel_by_id(&id);
    }
    state.cancel_all_active()
}

#[tauri::command]
pub fn cancel_oauth(state: State<'_, AppState>) -> bool {
    state.cancel_by_prefix("oauth#")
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
    let Some(_import_guard) = state.try_lock_import() else {
        return Err("An SD card import pipeline is already running.".into());
    };
    if state.is_geotag_running() {
        return Err(
            "Cannot start an SD card import while an EXIF GPS geotag batch is running.".into(),
        );
    }
    let settings = state.db.load_settings().map_err(map_err)?;
    let dest_target = PathBuf::from(req.dest_root.trim());
    let _write_roots_guard = state.register_write_roots(std::slice::from_ref(&dest_target));
    let (mut held_cloud_locks, mut held_ext_locks) =
        lock_overlapping_profiles(&state, &app, &[dest_target], "start SD card import")?;

    let db = state.db.clone();
    let paths = state.paths.clone();
    let cancel = cancel_reg.token.clone();

    let res = tokio::task::spawn_blocking(move || -> anyhow::Result<PipelineSummary> {
        let _write_roots_guard = Some(_write_roots_guard);
        let _sleep_guard = SleepGuard::acquire(settings.prevent_sleep_during_transfers);

        let scan = scan_media_source(Path::new(&req.source_root), &settings)?;
        let preflight = run_preflight_checks(&scan, Path::new(&req.dest_root), req.is_move);
        if !preflight.blockers.is_empty() {
            anyhow::bail!("Pre-flight blocked: {}", preflight.blockers.join(" | "));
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

        let app_prog = app.clone();
        let jid_prog = job_id.clone();
        let import_res = match execute_import_plan(
            &plan,
            req.is_move,
            settings.import_threads,
            // Move mode deletes the SD original, so always re-read and byte-check the copy first.
            req.is_move || settings.deep_verify_move,
            &cancel,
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
                let _ = db.finish_job(&job_id, st, 0, 0, 1, 0, None, Some(&e.to_string()));
                let _ = app.emit("jobs-updated", Some(job_id.clone()));
                return Err(e);
            }
        };

        for (src, msg) in &import_res.failures {
            let _ = db.add_job_item(&job_id, "import", src, None, "failed", 0, Some(msg));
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
        let mut stage_errors = 0usize;
        let mut geotag_res: Option<GeotagExecutionResult> = None;

        // Stage 2: Inline EXIF GPS Geotagging (Photos only, BEFORE Google Drive / External sync!)
        if req.geotag_enabled
            && !req.gpx_files.is_empty()
            && !import_res.dest_photo_paths.is_empty()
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
                    files_total: import_res.dest_photo_paths.len(),
                    bytes_done: bytes_total,
                    bytes_total,
                    speed_bps: 0,
                },
            );
            let dup_set: Arc<HashSet<String>> = Arc::new(
                import_res
                    .skipped_duplicate_photo_paths
                    .iter()
                    .cloned()
                    .collect(),
            );
            let dup_set_md5 = Arc::clone(&dup_set);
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
                    move |path| dup_set_md5.contains(path),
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
                        // Persist backfill hashes immediately per file for already-existing duplicates
                        if dup_set.contains(&rec.path) {
                            let _ = db_hook.record_intentional_update(
                                &rec.path,
                                &rec.pre_md5,
                                &rec.post_md5,
                                "gps_backfill",
                            );
                        }
                    },
                )
            }) {
                Ok(g) => {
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
                    notes.push(format!("Geotag stage failed: {e}"));
                }
            }
        }

        // Stages 1 & 2 (local file writes & in-place ExifTool geotagging) are finished:
        // release the active write-roots registration before Stage 3/4 syncs begin.
        drop(_write_roots_guard);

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

        // Optional safe eject only if plan was non-empty, zero import failures, and dest_root is on a different volume
        let mut ejected = false;
        let same_mount =
            same_volume_mount(Path::new(req.source_root.trim()), Path::new(req.dest_root.trim()));
        if req.eject_after
            && !plan.is_empty()
            && !same_mount
            && import_res.files_failed == 0
            && !cancel.is_cancelled()
        {
            match eject_volume(Path::new(&req.source_root)) {
                Ok(()) => {
                    ejected = true;
                    notes.push("SD card safely ejected.".into());
                }
                Err(e) => notes.push(format!("Safe eject skipped: {e}")),
            }
        }

        // Stage 3: Google Drive Sync (reuses held overlapping lock or acquires per-profile RAII lock!)
        let mut cloud_synced = 0usize;
        if import_res.files_failed == 0 && !cancel.is_cancelled() {
            if let Some(st) = app.try_state::<AppState>() {
                for pid in &req.cloud_profile_ids {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let lock = match held_cloud_locks.remove(pid) {
                        Some(existing) => {
                            existing.clear_pending_normal_sync();
                            existing
                        }
                        None => match st.try_lock_cloud(
                            pid,
                            Some(app.clone()),
                            FollowupSpec::from_sync(true, false),
                        ) {
                            Some(g) => g,
                            None => {
                                notes.push(
                                    "Google Drive sync for profile already running; queued automatic follow-up pass."
                                        .to_string(),
                                );
                                continue;
                            }
                        },
                    };
                    if let Ok(Some(profile)) = db.get_cloud_profile(pid) {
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
                            &profile,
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
                                cloud_synced += 1;
                                if c.failed_count > 0 || c.conflicts_count > 0 {
                                    stage_errors += c.failed_count + c.conflicts_count;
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
                                notes.push(format!(
                                    "Google Drive '{}': ↑{} uploaded, ↓{} downloaded{suffix}.",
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
                                    notes.push(format!(
                                        "Google Drive '{}' error: {e}",
                                        profile.name
                                    ));
                                }
                            }
                        }
                    }
                    if cancel.is_cancelled() {
                        lock.suppress_followup_on_cancel();
                        break;
                    }
                }
            }
        } else if import_res.files_failed > 0 && !req.cloud_profile_ids.is_empty() {
            notes.push(
                "Skipped Google Drive sync because one or more SD transfers failed. Failed files remain on the SD card."
                    .into(),
            );
        }

        // Stage 4: External Drive Sync (reuses held overlapping lock or acquires per-profile RAII external lock!)
        let mut external_synced = 0usize;
        if import_res.files_failed == 0 && !cancel.is_cancelled() {
            if let Some(st) = app.try_state::<AppState>() {
                for pid in &req.external_profile_ids {
                    if cancel.is_cancelled() {
                        break;
                    }
                    let lock = match held_ext_locks.remove(pid) {
                        Some(existing) => {
                            existing.clear_pending_normal_sync();
                            existing
                        }
                        None => match st.try_lock_external(
                            pid,
                            Some(app.clone()),
                            FollowupSpec::from_sync(true, false),
                        ) {
                            Some(g) => g,
                            None => {
                                notes.push(
                                    "External drive sync already running; queued automatic follow-up pass."
                                        .to_string(),
                                );
                                continue;
                            }
                        },
                    };
                    if let Ok(Some(profile)) = db.get_external_profile(pid) {
                        if truongsync_sync::external::resolve_external_target(&profile).is_none() {
                            notes.push(format!(
                                "External drive '{}' not connected; skipped.",
                                profile.name
                            ));
                            continue;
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
                                if e.failed_count == 0 {
                                    st.deferred_on_connect.lock().remove(pid);
                                } else {
                                    stage_errors += e.failed_count;
                                }
                                notes.push(format!(
                                    "External '{}': ↑{} copied, ↓{} pulled{}.",
                                    profile.name,
                                    e.pushed_count,
                                    e.pulled_count,
                                    if e.failed_count > 0 {
                                        format!(", {} failed", e.failed_count)
                                    } else {
                                        String::new()
                                    }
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
                                    notes.push(format!("External '{}' error: {e}", profile.name));
                                }
                            }
                        }
                    }
                    if cancel.is_cancelled() {
                        lock.suppress_followup_on_cancel();
                        break;
                    }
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
        lock_overlapping_profiles(&state, &app, &unique_dirs, "write GPS EXIF")?;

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
                    let _ = db_hook.record_intentional_update(
                        &rec.path,
                        &rec.pre_md5,
                        &rec.post_md5,
                        "gps_backfill",
                    );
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
                "Cannot edit a Google Drive profile while it is actively syncing or verifying."
                    .into(),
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
    let Some(_del_lock) = state.try_lock_cloud(&id, None, None) else {
        return Err(
            "Cannot delete a Google Drive profile while it is actively syncing or verifying."
                .into(),
        );
    };
    state.db.delete_cloud_profile(&id).map_err(map_err)
}

#[tauri::command]
pub fn import_rclone_conf(
    state: State<'_, AppState>,
    source_path: String,
) -> Result<Vec<String>, String> {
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
    let settings = state.db.load_settings().map_err(map_err)?;
    let profile = state
        .db
        .get_cloud_profile(&profile_id)
        .map_err(map_err)?
        .ok_or_else(|| "Cloud profile not found".to_string())?;
    if state.overlaps_active_write_root(Path::new(profile.local_root.trim())) {
        return Err(
            "Cannot verify this Google Drive profile while an active Import or Geotag job is modifying its folder."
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
    let report = res.map_err(map_err)?;
    let _ = app.emit("profiles-updated", ());
    Ok(report.for_window())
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

    let settings = state.db.load_settings().map_err(map_err)?;
    let profile = state
        .db
        .get_cloud_profile(&profile_id)
        .map_err(map_err)?
        .ok_or_else(|| "Cloud profile not found".to_string())?;
    if state.overlaps_active_write_root(Path::new(profile.local_root.trim())) {
        return Err(
            "Cannot sync this Google Drive profile while an active Import or Geotag job is modifying its folder."
                .into(),
        );
    }
    let db = state.db.clone();
    let conf = state.paths.rclone_config_path.clone();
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
            format!("Google Drive Sync: {}", profile.name)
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
                let _ = db.finish_job(
                    &job_id,
                    if s.failed_count > 0 || s.conflicts_count > 0 {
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
    let report = res.map_err(map_err)?;
    let _ = app.emit("profiles-updated", ());
    Ok(report.for_window())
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
                for (rel, msg) in &s.failures {
                    let _ = db.add_job_item(&job_id, "external", rel, None, "failed", 0, Some(msg));
                }
                let _ = db.finish_job(
                    &job_id,
                    if s.failed_count > 0 {
                        "partial"
                    } else {
                        "succeeded"
                    },
                    (s.pushed_count + s.pulled_count + s.backfill_replaced_count) as i64,
                    0,
                    s.failed_count as i64,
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

    let updater = match app.updater() {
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

/// Downloads and installs a signed desktop update while guarding against concurrent installs,
/// cancelling active background jobs cleanly, and marking a clean post-update relaunch.
#[tauri::command]
pub async fn install_native_update(app: AppHandle) -> Result<(), String> {
    install_update(app, false).await
}

/// The install behind the Settings button (`auto` false) and automatic updates (`auto` true).
/// An automatic update checks that it can finish on its own before downloading, checks again
/// that no job started meanwhile before stopping anything, and reopens the app as it was.
pub(crate) async fn install_update(app: AppHandle, auto: bool) -> Result<(), String> {
    use tauri_plugin_updater::UpdaterExt;

    let state = app.state::<AppState>();
    let Some(_update_guard) = state.try_lock_update() else {
        return Err("An update installation is already in progress.".into());
    };
    if auto {
        crate::auto_update::can_install_unattended(&app)?;
    }

    let exit_handle = app.clone();
    let updater = app
        .updater_builder()
        .on_before_exit(move || {
            if let Some(st) = exit_handle.try_state::<AppState>() {
                st.begin_shutdown();
                st.cancel_all_and_wait(std::time::Duration::from_secs(3));
            }
            exit_handle.cleanup_before_exit();
        })
        .build()
        .map_err(|e| format!("Updater unavailable: {e}"))?;

    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("Failed to check for updates: {e}"))?
    else {
        return Err("No update available.".to_string());
    };

    let downloaded = Arc::new(AtomicU64::new(0));
    let last_emitted = Arc::new(AtomicU64::new(0));
    let progress_app = app.clone();
    let finish_app = app.clone();
    let dl_counter = Arc::clone(&downloaded);
    let emit_counter = Arc::clone(&last_emitted);

    let bytes = match update
        .download(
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
                let _ = finish_app.emit(
                    "desktop-update-progress",
                    serde_json::json!({
                        "downloaded": downloaded.load(Ordering::Relaxed),
                        "total": serde_json::Value::Null,
                        "finished": true,
                    }),
                );
            },
        )
        .await
    {
        Ok(b) => b,
        Err(e) => return Err(format!("Failed to download update: {e}")),
    };

    let hidden = if auto {
        // A job may have started during the download.
        let blocker = match app.try_state::<std::sync::Arc<crate::auto_update::AutoUpdater>>() {
            Some(au) => au.blocker(&app).await,
            None => None,
        };
        if let Some(reason) = blocker {
            return Err(format!("{}{reason}", crate::auto_update::BUSY_ERROR_PREFIX));
        }
        Some(crate::auto_update::AutoUpdater::relaunch_hidden(&app))
    } else {
        None
    };
    // Written only once the download is done, so quitting mid-download leaves no marker. The
    // copy that starts after the install opens the way this update asks.
    crate::post_update::mark(&state.paths.data_dir, hidden);

    // Quiesce new background launches & stop active sidecar jobs (rclone / exiftool) BEFORE
    // replacing the app bundle on disk so macOS bundle swaps never race running sidecars.
    // The RAII guard automatically clears quiescing if `update.install(bytes)` returns `Err`.
    let _quiesce_guard = state.enter_quiesce_guard();
    let cancel_app = app.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(st) = cancel_app.try_state::<AppState>() {
            st.cancel_all_and_wait(std::time::Duration::from_secs(3));
        }
    })
    .await;

    if let Err(e) = update.install(bytes) {
        crate::post_update::clear(&state.paths.data_dir);
        return Err(format!("Failed to install update: {e}"));
    }

    state.begin_shutdown();
    relaunch_after_update(&app, auto);
}

/// Restarts the app after installing an update without spawning a duplicate macOS Dock icon.
///
/// Tauri's built-in `app.restart()` runs `/usr/bin/open -n <bundle>` *before* the old process
/// exits, causing macOS Dock to create a second tile while the pinned tile is still held by the
/// exiting PID. On macOS we wait for this PID to exit first, refresh LaunchServices, and open
/// the `.app` bundle with plain `/usr/bin/open` (no `-n`) so the pinned Dock tile is reused.
/// `background` keeps the new copy from coming to the front (an automatic update).
fn relaunch_after_update(app: &AppHandle, background: bool) -> ! {
    #[cfg(not(target_os = "macos"))]
    let _ = background;
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = tauri::process::current_binary(&app.env()) {
            if let Some(bundle_root) = macos_app_bundle_root(&exe) {
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                let pid = std::process::id().to_string();
                let script = "pid=\"$1\"; app=\"$2\"; i=0; \
                              while [ \"$i\" -lt 200 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                sleep 0.05; i=$((i + 1)); \
                              done; \
                              /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f \"$app\" >/dev/null 2>&1 || true; \
                              if [ \"$3\" = 1 ]; then /usr/bin/open -g \"$app\"; else /usr/bin/open \"$app\"; fi";
                let spawned = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("--")
                    .arg(&pid)
                    .arg(&bundle_root)
                    .arg(if background { "1" } else { "0" })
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
    Some(bundle_root.to_path_buf())
}
