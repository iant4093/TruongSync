//! Background volume arrival watcher (SD card auto-open + external backup drive connect)
//! and non-blocking user-scheduled background sync/verify runner with battery awareness,
//! per-profile RAII locks, and failure cooldowns.

use chrono::{DateTime, Local, NaiveTime, Utc};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use truongsync_ingest::volumes::{list_mounted_volumes, DetectedVolume};

use crate::commands::{
    run_followup_spec, run_locked_cloud_sync_background, run_locked_external_sync_background_inner,
    AppState, LockKind,
};
use crate::power::on_battery;
use crate::tray::show_main_window;

#[derive(Debug, Clone, Serialize)]
pub struct BackupDriveEvent {
    pub profile_id: String,
    pub profile_name: String,
    pub mount_path: String,
    pub volume_label: String,
}

fn volume_key(v: &DetectedVolume) -> (String, String) {
    (v.mount_path.clone(), v.volume_uuid.clone())
}

/// Mirrors `volumes::find_mounted_volume` strictness over a polled snapshot:
/// exactly-one candidate; synthetic `label:`/`serial:` UUIDs additionally
/// require the expected label match. Any-match UUID alone would let a
/// cloned serial/label impostor prompt and seed deferred syncs.
/// All volumes matching a profile's identity (0 = absent, 1 = unique,
/// more = ambiguous/cloned). Kept separate from the exactly-one matcher so
/// purge logic can distinguish ABSENT (purge deferred) from AMBIGUOUS
/// (retain deferred — the ambiguity may resolve when a clone is removed).
fn external_profile_candidates<'a>(
    p: &truongsync_db::models::ExternalProfile,
    vols: &'a [DetectedVolume],
) -> Vec<&'a DetectedVolume> {
    let uuid = p.volume_uuid.trim();
    if !uuid.is_empty() {
        let synthetic = uuid.to_ascii_lowercase().starts_with("label:")
            || uuid.to_ascii_lowercase().starts_with("serial:");
        let expected_label: Option<String> = if uuid.len() > 6
            && uuid
                .get(..6)
                .is_some_and(|pfx| pfx.eq_ignore_ascii_case("label:"))
        {
            let expected = uuid[6..].trim().to_string();
            (!expected.is_empty()).then_some(expected)
        } else if synthetic {
            let expected = p.volume_label.trim().to_string();
            (!expected.is_empty()).then_some(expected)
        } else {
            None
        };
        return vols
            .iter()
            .filter(|v| {
                v.volume_uuid.eq_ignore_ascii_case(uuid)
                    && (!synthetic
                        || expected_label
                            .as_ref()
                            .is_some_and(|e| v.label.eq_ignore_ascii_case(e)))
            })
            .collect();
    }
    let label = p.volume_label.trim();
    if !label.is_empty() {
        return vols
            .iter()
            .filter(|v| v.label.eq_ignore_ascii_case(label))
            .collect();
    }
    Vec::new()
}

fn external_profile_match<'a>(
    p: &truongsync_db::models::ExternalProfile,
    vols: &'a [DetectedVolume],
) -> Option<&'a DetectedVolume> {
    let mut matches = external_profile_candidates(p, vols);
    if matches.len() == 1 {
        matches.pop()
    } else {
        None
    }
}

fn external_profile_matches_volume(
    p: &truongsync_db::models::ExternalProfile,
    vol: &DetectedVolume,
    vols: &[DetectedVolume],
) -> bool {
    external_profile_match(p, vols)
        .is_some_and(|m| volume_key(m) == volume_key(vol) && m.label == vol.label)
}

#[cfg(target_os = "macos")]
fn fast_volumes_dir_snapshot() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir("/Volumes")
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

/// Cheap Windows poll snapshot: logical-drive letters from the mount
/// manager cache (no media I/O, never wakes sleeping drives). A same-letter
/// card swap is invisible here but caught by the 30s periodic full poll.
#[cfg(windows)]
fn fast_drive_letters_snapshot() -> Vec<String> {
    use std::os::windows::ffi::OsStringExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetLogicalDriveStringsW;
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) } as usize;
    if len == 0 || len > buf.len() {
        return Vec::new();
    }
    let mut out: Vec<String> = buf[..len]
        .split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(|s| {
            std::ffi::OsString::from_wide(s)
                .to_string_lossy()
                .to_string()
        })
        .collect();
    out.sort();
    let _ = PCWSTR::null;
    out
}

/// Seeds `deferred_on_connect` for enabled on-connect external profiles whose
/// drive is already mounted (startup baseline / reseed after a failed first
/// enumeration), so their scheduled check/sync runs without needing a replug.
/// Returns true when seeding succeeded (an empty volume list is trivially
/// successful); false means the caller must retry on a later poll instead of
/// baselining/committing as if seeding happened.
async fn seed_on_connect_deferred(app: &AppHandle, vols: &[DetectedVolume]) -> bool {
    if vols.is_empty() {
        return true;
    }
    let app_snap = app.clone();
    let vols_owned: Vec<DetectedVolume> = vols.to_vec();
    tokio::task::spawn_blocking(move || {
        let Some(state) = app_snap.try_state::<AppState>() else {
            return false;
        };
        let Ok(profiles) = state.db.list_external_profiles() else {
            return false;
        };
        let mut def = state.deferred_on_connect.lock();
        for p in profiles
            .iter()
            .filter(|p| p.enabled && p.schedule_mode == "on_connect")
        {
            // Candidates NON-EMPTY (not exactly-one): an ambiguous arrival
            // (≥2 candidates, e.g. real drive + clone stick) must still
            // seed the deferral — the exactly-one check happens at run
            // time, and removing the clone later must not lose the run.
            if !external_profile_candidates(p, &vols_owned).is_empty() {
                def.insert(p.id.clone());
            }
        }
        true
    })
    .await
    .unwrap_or_default()
}

/// Starts the background volume watcher that detects newly inserted SD cards (`DCIM/`)
/// and known external backup drives across macOS and Windows.
/// On macOS, fast-checks `/Volumes` directory entries before invoking `diskutil info -plist`
/// so idle polling never wakes sleeping external HDDs or burns CPU.
pub fn start_volume_watcher(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let initial_res = tokio::task::spawn_blocking(list_mounted_volumes).await;
        let mut reseed_pending = false;
        let initial_vols: Vec<DetectedVolume> = match initial_res {
            Ok(v) => v,
            Err(_) => {
                reseed_pending = true;
                Vec::new()
            }
        };
        // Seen fingerprint per volume key: (has_dcim, label, total_bytes).
        // Label+size make a same-mount/same-label card swap (synthetic
        // label:/serial: UUIDs) break map equality so the swap is detected.
        type SeenMap = HashMap<(String, String), (bool, String, u64)>;
        let fingerprint = |v: &DetectedVolume| (v.has_dcim, v.label.clone(), v.total_bytes);
        let mut seen: SeenMap = initial_vols
            .iter()
            .map(|v| (volume_key(v), fingerprint(v)))
            .collect();
        if !reseed_pending && !seed_on_connect_deferred(&app, &initial_vols).await {
            // Seeding failed (DB/panic): retry at the next successful poll
            // instead of baselining as if already-mounted drives were seeded.
            reseed_pending = true;
        }
        #[cfg(target_os = "macos")]
        let mut last_dir_snap = fast_volumes_dir_snapshot();
        #[cfg(target_os = "macos")]
        let mut last_full_poll = Instant::now();
        #[cfg(windows)]
        let mut last_letter_snap = fast_drive_letters_snapshot();
        #[cfg(windows)]
        let mut last_full_poll_win = Instant::now();
        // Candidate diff awaiting a second consecutive confirming poll.
        let mut pending_map: Option<SeenMap> = None;
        #[cfg(target_os = "macos")]
        let mut unconfirmed_since: HashMap<(String, String), Instant> = HashMap::new();

        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;

            // During shutdown (and update quiesce) never fire arrival
            // actions; pending diffs are re-derived after quiesce clears.
            // Clear any stale pending diff: retaining it would let a later
            // identical poll confirm a non-consecutive diff as two-poll.
            if app
                .try_state::<AppState>()
                .is_some_and(|st| st.is_quiescing())
            {
                pending_map = None;
                continue;
            }

            #[cfg(target_os = "macos")]
            let mut pending_snap: Option<Vec<String>> = None;
            #[cfg(target_os = "macos")]
            {
                let cur_snap = tokio::task::spawn_blocking(fast_volumes_dir_snapshot)
                    .await
                    .unwrap_or_default();
                // Time-boxed unconfirmed-DCIM: a permanently non-DCIM volume
                // (backup SSD) must not defeat the fast path forever. Only
                // RECENTLY first-seen non-DCIM volumes force full polls.
                unconfirmed_since.retain(|k, _| seen.get(k).is_some_and(|(dcim, _, _)| !*dcim));
                let now_inst = Instant::now();
                for (k, (dcim, _, _)) in seen.iter() {
                    if !*dcim {
                        unconfirmed_since.entry(k.clone()).or_insert(now_inst);
                    }
                }
                let has_recent_unconfirmed = unconfirmed_since
                    .values()
                    .any(|t| t.elapsed() < Duration::from_secs(60));
                if cur_snap == last_dir_snap
                    && last_full_poll.elapsed() < Duration::from_secs(30)
                    && pending_map.is_none()
                    && !reseed_pending
                    && !has_recent_unconfirmed
                {
                    continue;
                }
                // Stamp only AFTER a successful poll + commit below; a meta
                // failure must retry next poll, not at the 30s boundary.
                pending_snap = Some(cur_snap);
            }

            // Windows fast path (mirror of macOS): unchanged drive-letter
            // set + no pending confirmation + <30s since full poll → skip
            // the full enumeration (which queries every drive's storage
            // descriptor and would wake sleeping USB disks every 2s).
            #[cfg(windows)]
            let mut pending_snap_win: Option<Vec<String>>;
            #[cfg(windows)]
            {
                let cur_snap = tokio::task::spawn_blocking(fast_drive_letters_snapshot)
                    .await
                    .unwrap_or_default();
                if cur_snap == last_letter_snap
                    && last_full_poll_win.elapsed() < Duration::from_secs(30)
                    && pending_map.is_none()
                    && !reseed_pending
                {
                    continue;
                }
                pending_snap_win = Some(cur_snap);
            }

            let current = match tokio::task::spawn_blocking(list_mounted_volumes).await {
                Ok(v) => v,
                Err(_) => {
                    // Enumeration failed: the next successful identical poll
                    // must not pair with a pre-failure pending diff.
                    pending_map = None;
                    continue;
                }
            };
            let current_map: SeenMap = current
                .iter()
                .map(|v| (volume_key(v), fingerprint(v)))
                .collect();
            if current_map == seen {
                // Back to baseline: any pending diff is stale.
                pending_map = None;
            }

            macro_rules! stamp_macos {
                () => {
                    #[cfg(target_os = "macos")]
                    if let Some(snap) = pending_snap.take() {
                        last_dir_snap = snap;
                        last_full_poll = Instant::now();
                    }
                    #[cfg(windows)]
                    if let Some(snap) = pending_snap_win.take() {
                        last_letter_snap = snap;
                        last_full_poll_win = Instant::now();
                    }
                };
            }

            if reseed_pending {
                // First successful enumeration after a failed startup poll:
                // baseline only (seed deferred, no arrival actions).
                let seeded = seed_on_connect_deferred(&app, &current).await;
                seen = current_map;
                if seeded {
                    reseed_pending = false;
                    stamp_macos!();
                }
                pending_map = None;
                let _ = app.emit("volumes-changed", &current);
                continue;
            }

            if current_map != seen {
                // Require two consecutive differing polls before committing:
                // a single transient omission/DCIM read error must not purge
                // deferred entries or re-fire arrivals as a fresh insert.
                if pending_map.as_ref() != Some(&current_map) {
                    pending_map = Some(current_map.clone());
                    continue;
                }
                pending_map = None;
                let newly_arrived: Vec<DetectedVolume> = current
                    .iter()
                    .filter(|v| match seen.get(&volume_key(v)) {
                        None => true,
                        Some((_, prev_label, prev_size)) => {
                            *prev_label != v.label || *prev_size != v.total_bytes
                        }
                    })
                    .cloned()
                    .collect();
                let mut dcim_newly: Vec<DetectedVolume> = current
                    .iter()
                    .filter(|v| {
                        // Same physical card (label+size unchanged) whose
                        // DCIM just became visible — fingerprint changes are
                        // already covered by newly_arrived above.
                        v.has_dcim
                            && seen.get(&volume_key(v)).is_some_and(|(dcim, label, size)| {
                                !*dcim && *label == v.label && *size == v.total_bytes
                            })
                    })
                    .cloned()
                    .collect();

                let _ = app.emit("volumes-changed", &current);

                let app_snap = app.clone();
                let meta = tokio::task::spawn_blocking(move || {
                    let state = app_snap.try_state::<AppState>()?;
                    let settings = state.db.load_settings().ok()?;
                    let ext_profiles = state.db.list_external_profiles().ok()?;
                    let on_batt = on_battery();
                    Some((settings, ext_profiles, on_batt))
                })
                .await
                .ok()
                .flatten();

                let Some((settings, ext_profiles, on_batt)) = meta else {
                    // Do not commit `seen` (and do not stamp the macOS
                    // snapshot): next poll re-derives these arrivals.
                    pending_map = None;
                    continue;
                };
                if app
                    .try_state::<AppState>()
                    .is_some_and(|st| st.is_quiescing())
                {
                    // Quiesce began during the multi-second polls: leave
                    // `seen` uncommitted so arrivals re-derive after it.
                    pending_map = None;
                    continue;
                }
                seen = current_map;
                stamp_macos!();
                let battery_blocked = !settings.sync_on_battery && on_batt != Some(false);

                // Purge deferred only when the drive is ABSENT (zero
                // candidates). Ambiguous (≥2 candidates, e.g. a clone stick
                // plugged in beside the real drive) retains the deferral:
                // removing the clone must not lose the promised on-connect run.
                let disconnected_profiles: Vec<String> = ext_profiles
                    .iter()
                    .filter(|p| external_profile_candidates(p, &current).is_empty())
                    .map(|p| p.id.clone())
                    .collect();
                if !disconnected_profiles.is_empty() {
                    if let Some(st) = app.try_state::<AppState>() {
                        let mut def = st.deferred_on_connect.lock();
                        for pid in disconnected_profiles {
                            def.remove(&pid);
                        }
                    }
                }

                // Ambiguous arrival (≥2 candidates incl. an arrived volume):
                // seed the deferral even though no spawn is safe yet —
                // removing the clone later must still fire the promised run.
                for vol in &newly_arrived {
                    let vk = volume_key(vol);
                    for profile in ext_profiles.iter().filter(|p| {
                        p.enabled
                            && p.schedule_mode == "on_connect"
                            && external_profile_candidates(p, &current).len() >= 2
                            && external_profile_candidates(p, &current)
                                .iter()
                                .any(|c| volume_key(c) == vk)
                    }) {
                        if let Some(st) = app.try_state::<AppState>() {
                            st.deferred_on_connect.lock().insert(profile.id.clone());
                        }
                    }
                }

                for vol in newly_arrived {
                    // Quiesce recheck PER ARRIVAL (not only at commit): an
                    // update drain beginning mid-loop must suppress SD
                    // auto-open/prompt actions for remaining volumes, while
                    // still seeding deferred on-connect entries.
                    if app
                        .try_state::<AppState>()
                        .is_some_and(|st| st.is_quiescing())
                    {
                        if let Some(st) = app.try_state::<AppState>() {
                            let mut def = st.deferred_on_connect.lock();
                            for profile in ext_profiles.iter().filter(|p| {
                                p.enabled
                                    && p.schedule_mode == "on_connect"
                                    && external_profile_matches_volume(p, &vol, &current)
                            }) {
                                def.insert(profile.id.clone());
                            }
                        }
                        continue;
                    }
                    // 1. Camera SD card arrived -> auto-open Import tab!
                    if vol.has_dcim && settings.auto_open_on_sd_insert {
                        show_main_window(&app);
                        let _ = app.emit("navigate-tab", "import");
                        let _ = app.emit("auto-import-volume", &vol);
                    }

                    // 2. Match ALL registered external backup profiles on this drive (UUID-strict;
                    //    never skipped even if the backup SSD also happens to contain a DCIM folder)
                    for profile in ext_profiles
                        .iter()
                        .filter(|p| p.enabled && external_profile_matches_volume(p, &vol, &current))
                    {
                        if settings.prompt_on_backup_drive {
                            let _ = app.emit(
                                "backup-drive-connected",
                                BackupDriveEvent {
                                    profile_id: profile.id.clone(),
                                    profile_name: profile.name.clone(),
                                    mount_path: vol.mount_path.clone(),
                                    volume_label: vol.label.clone(),
                                },
                            );
                        }
                        if profile.schedule_mode == "on_connect" {
                            if app
                                .try_state::<AppState>()
                                .is_some_and(|st| st.is_quiescing())
                            {
                                if let Some(st) = app.try_state::<AppState>() {
                                    st.deferred_on_connect.lock().insert(profile.id.clone());
                                }
                                continue;
                            }
                            if battery_blocked {
                                if let Some(st) = app.try_state::<AppState>() {
                                    st.deferred_on_connect.lock().insert(profile.id.clone());
                                }
                            } else {
                                let app_clone = app.clone();
                                let pid = profile.id.clone();
                                // Insert the deferred entry BEFORE spawning:
                                // the runner's success path removes it, and
                                // a post-hoc insert after a busy outcome
                                // could resurrect it after a satisfying run
                                // already completed and cleared it.
                                if let Some(st) = app.try_state::<AppState>() {
                                    st.deferred_on_connect.lock().insert(pid.clone());
                                }
                                let do_sync = profile.schedule_action == "sync";
                                tauri::async_runtime::spawn(async move {
                                    let (ok, cancelled, disconnected, not_started) =
                                        run_locked_external_sync_background_inner(
                                            &app_clone, &pid, do_sync, false, 24,
                                        )
                                        .await;
                                    // Only genuine failures re-defer; a
                                    // user-cancelled run must stay cancelled.
                                    // A quiesce/system cancel (update) is NOT
                                    // a user cancel: re-defer so the run
                                    // re-fires after the quiesce clears. A
                                    // disconnected outcome also re-defers.
                                    let quiescing_now = app_clone
                                        .try_state::<AppState>()
                                        .is_some_and(|st| st.is_quiescing());
                                    if !ok
                                        && (!cancelled
                                            || quiescing_now
                                            || disconnected
                                            || not_started)
                                    {
                                        // Re-verify connectivity NOW: the drive
                                        // may have been ejected mid-sync (the
                                        // watcher already purged/committed that
                                        // disconnect). Re-deferring a gone drive
                                        // resurrects an entry nothing reconciles
                                        // (perpetual due polls). A later arrival
                                        // event covers the reconnect.
                                        // Fresh, blocking-thread recheck: still
                                        // enabled + still on_connect + drive
                                        // resolves now (enumeration/DB on the
                                        // async runtime would stall it).
                                        let pid_check = pid.clone();
                                        let app_check = app_clone.clone();
                                        let still_connected =
                                            tokio::task::spawn_blocking(move || {
                                                app_check
                                                    .try_state::<AppState>()
                                                    .and_then(|st| {
                                                        st.db.get_external_profile(&pid_check).ok().flatten()
                                                    })
                                                    .is_some_and(|p| {
                                                        p.enabled
                                                            && p.schedule_mode == "on_connect"
                                                            && truongsync_sync::external::resolve_external_target(&p).is_some()
                                                    })
                                            })
                                            .await
                                            .unwrap_or(false);
                                        if still_connected {
                                            if let Some(st) = app_clone.try_state::<AppState>() {
                                                st.deferred_on_connect.lock().insert(pid);
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    }
                }

                // DCIM appeared on an already-seen volume (mount-in-progress race
                // at first enumeration): auto-open only, no backup re-trigger.
                // Quiesce recheck: never auto-open during an update drain.
                if app
                    .try_state::<AppState>()
                    .is_some_and(|st| st.is_quiescing())
                {
                    dcim_newly.clear();
                }
                for vol in dcim_newly {
                    if settings.auto_open_on_sd_insert {
                        show_main_window(&app);
                        let _ = app.emit("navigate-tab", "import");
                        let _ = app.emit("auto-import-volume", &vol);
                    }
                }
            }
            // Successful poll with no uncommitted diff: stamp the macOS
            // snapshot/timer now (no-op if already stamped at commit).
            stamp_macos!();
        }
    });
}

/// Triggers sync across all enabled cloud profiles (used by the system tray menu).
pub async fn trigger_all_enabled_cloud_syncs(app: AppHandle) {
    if app
        .try_state::<AppState>()
        .is_some_and(|st| st.is_quiescing() || st.is_update_running())
    {
        return;
    }
    let app_snap = app.clone();
    let profiles = tokio::task::spawn_blocking(move || {
        let Some(state) = app_snap.try_state::<AppState>() else {
            return Vec::new();
        };
        if state.is_quiescing() || state.is_update_running() {
            return Vec::new();
        }
        state.db.list_cloud_profiles().unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    for p in profiles.into_iter().filter(|p| p.enabled) {
        if app
            .try_state::<AppState>()
            .is_some_and(|st| st.is_quiescing())
        {
            break;
        }
        let app_c = app.clone();
        let pid = p.id.clone();
        tauri::async_runtime::spawn(async move {
            let _ = run_locked_cloud_sync_background(&app_c, &pid, true, false).await;
        });
    }
}

/// Non-blocking background scheduler ticking every 60 seconds for user-configured Cloud &
/// External schedules. Runs all blocking syscalls/SQLite/diskutil checks on `spawn_blocking`,
/// respects battery policy, and only marks daily/startup complete after success (with a 15-min
/// cooldown on failures so transient offline errors retry cleanly).
pub fn start_background_scheduler(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let startup_done: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let last_daily_key: Arc<Mutex<HashMap<String, String>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let last_failure: Arc<Mutex<HashMap<String, Instant>>> =
            Arc::new(Mutex::new(HashMap::new()));
        // Scheduler start instant: a startup obligation is ALSO fulfilled
        // when the persisted relevant timestamp advanced past this point
        // by ANY path (manual/tray/guard-Drop follow-up) — the in-memory
        // set alone missed those and re-ran a duplicate startup pass.
        let scheduler_start: DateTime<Utc> = Utc::now();
        // User-cancelled interval attempts, keyed by profile key -> the
        // latest_ref observed at cancel time (None = no timestamp yet).
        // While the persisted latest_ref is unchanged the interval is
        // NOT due again (a cancel must not relaunch every tick).
        let cancelled_attempts: Arc<Mutex<HashMap<String, Option<String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut last_battery: Option<bool> = None;
        let mut battery_unknown_surfaced = false;

        loop {
            let app_tick = app.clone();
            let tick = tokio::task::spawn_blocking(move || {
                let on_batt = on_battery();
                let Some(state) = app_tick.try_state::<AppState>() else {
                    return (on_batt, None);
                };
                let settings = state.db.load_settings().unwrap_or_default();
                let cloud = state.db.list_cloud_profiles().unwrap_or_default();
                let ext = state.db.list_external_profiles().unwrap_or_default();
                (on_batt, Some((settings, cloud, ext)))
            })
            .await
            .unwrap_or((None, None));

            let (on_batt, maybe_data) = tick;
            if let Some(b) = on_batt {
                battery_unknown_surfaced = false;
                if last_battery != Some(b) {
                    last_battery = Some(b);
                    let _ = app.emit("battery-changed", b);
                }
            } else if !battery_unknown_surfaced {
                // Persistent unknown (Win 255/pmset fail/unsupported): the
                // fail-closed scheduler would otherwise silently never run
                // scheduled syncs. Surface once per unknown stretch.
                battery_unknown_surfaced = true;
                let _ = app.emit("battery-state-unknown", ());
            }

            if let Some((settings, cloud_profiles, ext_profiles)) = maybe_data {
                let quiescing = app
                    .try_state::<AppState>()
                    .is_some_and(|st| st.is_quiescing());
                let battery_blocked = !settings.sync_on_battery && on_batt != Some(false);

                if !battery_blocked && !quiescing {
                    // Drain queued follow-ups stranded by transient refusals
                    // (conf lock, quiesce-at-drop): runnable entries run now
                    // instead of waiting for a guard drop that may never come.
                    // Drained pids are EXCLUDED from this tick's due-spawns
                    // (double-launch duplicate pass) and cloud drained success
                    // records startup completion.
                    let mut drained_cloud: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut drained_ext: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    // One enumeration shared by the external drain gate and
                    // the candidate poll below (no per-profile diskutil).
                    let mut shared_mounts: Option<Vec<DetectedVolume>> = None;
                    if let Some(st) = app.try_state::<AppState>() {
                        for (pid, spec) in st.drain_queued_followups(LockKind::Cloud) {
                            let key_d = format!("cloud:{pid}");
                            if recently_attempted(&last_failure.lock(), &key_d, 15) {
                                // Drain cooldown gating: a spec whose last
                                // drained attempt failed recently waits —
                                // requeue it instead of retrying every tick.
                                st.queue_followup_pub(LockKind::Cloud, &pid, spec);
                                continue;
                            }
                            drained_cloud.insert(pid.clone());
                            let app_d = app.clone();
                            let s_done = Arc::clone(&startup_done);
                            let fail_map_d = Arc::clone(&last_failure);
                            tauri::async_runtime::spawn(async move {
                                let outcome = run_followup_spec(
                                    app_d.clone(),
                                    pid.clone(),
                                    LockKind::Cloud,
                                    spec,
                                )
                                .await;
                                let quiescing_now = app_d
                                    .try_state::<AppState>()
                                    .is_some_and(|st| st.is_quiescing());
                                if outcome.normal_succeeded {
                                    // Only a clean NORMAL leg fulfills the
                                    // startup obligation — a restore-only
                                    // spec must never mark it (restore does
                                    // not advance last_sync_at).
                                    s_done.lock().insert(key_d.clone());
                                    fail_map_d.lock().remove(&key_d);
                                } else if outcome.cancelled && spec.normal_sync && !quiescing_now {
                                    // User said no: obligation fulfilled
                                    // (mirrors the due-spawn convention).
                                    s_done.lock().insert(key_d.clone());
                                    fail_map_d.lock().remove(&key_d);
                                } else if !outcome.not_started && !outcome.disconnected {
                                    fail_map_d.lock().insert(key_d.clone(), Instant::now());
                                }
                                let _ = app_d;
                            });
                        }
                        let ext_drained = st.drain_queued_followups(LockKind::External);
                        if !ext_drained.is_empty() {
                            let mounts_res =
                                tokio::task::spawn_blocking(list_mounted_volumes).await;
                            if let Ok(mounts) = mounts_res {
                                shared_mounts = Some(mounts);
                            }
                        }
                        for (pid, spec) in ext_drained {
                            // Fresh re-read: a profile deleted/disabled during
                            // the gate must drop its spec, never resurrect it.
                            let fresh = st.db.get_external_profile(&pid).ok().flatten();
                            let connected = fresh.as_ref().is_some_and(|p| {
                                p.enabled
                                    && shared_mounts.as_ref().is_some_and(|mounts| {
                                        external_profile_candidates(p, mounts).len() == 1
                                    })
                            });
                            if connected
                                && recently_attempted(
                                    &last_failure.lock(),
                                    &format!("external:{pid}"),
                                    15,
                                )
                            {
                                // Drain cooldown gating (cloud parity).
                                st.queue_followup_pub(LockKind::External, &pid, spec);
                            } else if connected {
                                drained_ext.insert(pid.clone());
                                let app_d = app.clone();
                                let fail_map_d = Arc::clone(&last_failure);
                                let d_done_d = Arc::clone(&last_daily_key);
                                tauri::async_runtime::spawn(async move {
                                    let key_d = format!("external:{pid}");
                                    let outcome = run_followup_spec(
                                        app_d.clone(),
                                        pid.clone(),
                                        LockKind::External,
                                        spec,
                                    )
                                    .await;
                                    let quiescing_now = app_d
                                        .try_state::<AppState>()
                                        .is_some_and(|st| st.is_quiescing());
                                    let fulfilled = outcome.normal_succeeded
                                        || (outcome.cancelled
                                            && spec.normal_sync
                                            && !quiescing_now);
                                    if fulfilled {
                                        fail_map_d.lock().remove(&key_d);
                                        // Daily fulfilment mirrors the due
                                        // closure (fresh mode read).
                                        let fresh_mode = app_d
                                            .try_state::<AppState>()
                                            .and_then(|st| {
                                                st.db.get_external_profile(&pid).ok().flatten()
                                            })
                                            .map(|p| p.schedule_mode);
                                        if fresh_mode.as_deref() == Some("daily") {
                                            let today = Local::now().format("%Y-%m-%d").to_string();
                                            d_done_d.lock().insert(key_d.clone(), today);
                                        }
                                    } else if !outcome.not_started && !outcome.disconnected {
                                        fail_map_d.lock().insert(key_d.clone(), Instant::now());
                                    }
                                });
                            } else if fresh.as_ref().is_some_and(|p| p.enabled) {
                                // Still exists+enabled but disconnected:
                                // re-queue for the drain on reconnect.
                                st.queue_followup_pub(LockKind::External, &pid, spec);
                            }
                        }
                    }
                    let now_utc = Utc::now();
                    let now_local = Local::now();
                    let today_str = now_local.format("%Y-%m-%d").to_string();

                    // FRESH re-read before the cloud due loop (parity with
                    // the external path below): the drain enumeration above
                    // can take seconds, during which a manual run may
                    // finish (stale last_sync_at -> duplicate pass), the
                    // user may flip schedule_action sync->check (stale
                    // do_sync would sync anyway), or battery may flip.
                    let fresh_cloud: std::collections::HashMap<
                        String,
                        truongsync_db::models::CloudProfile,
                    > = app
                        .try_state::<AppState>()
                        .map(|st| {
                            st.db
                                .list_cloud_profiles()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|p| (p.id.clone(), p))
                                .collect()
                        })
                        .unwrap_or_default();
                    let batt_now_cloud = tokio::task::spawn_blocking(on_battery)
                        .await
                        .unwrap_or(None);
                    let cloud_fresh_blocked = (!settings.sync_on_battery
                        && batt_now_cloud != Some(false))
                        || app
                            .try_state::<AppState>()
                            .is_some_and(|st| st.is_quiescing());

                    for p_snap in cloud_profiles.into_iter() {
                        if cloud_fresh_blocked {
                            break;
                        }
                        let Some(p) = fresh_cloud.get(&p_snap.id) else {
                            continue;
                        };
                        if !p.enabled {
                            continue;
                        }
                        // Drained this tick: its follow-up runner owns the pass.
                        if drained_cloud.contains(&p.id) {
                            continue;
                        }
                        let key = format!("cloud:{}", p.id);
                        if app
                            .try_state::<AppState>()
                            .is_some_and(|st| st.is_cloud_locked(&p.id))
                        {
                            continue;
                        }
                        if recently_attempted(&last_failure.lock(), &key, 15) {
                            continue;
                        }
                        let latest_ref = latest_timestamp(
                            p.last_sync_at.as_deref(),
                            p.last_verify_at.as_deref(),
                            p.schedule_action == "check",
                        );
                        let daily_mem = last_daily_key.lock().get(&key).cloned();
                        let due = match p.schedule_mode.as_str() {
                            // Startup due = not fulfilled in-memory AND the
                            // persisted relevant timestamp predates scheduler
                            // start (any path may have fulfilled it: due
                            // spawn, drain, guard-Drop follow-up, manual).
                            "startup" => {
                                !startup_done.lock().contains(&key)
                                    && match latest_ref
                                        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                                    {
                                        Some(ts) => ts.with_timezone(&Utc) < scheduler_start,
                                        None => true,
                                    }
                            }
                            "interval" => {
                                let hours: i64 = p
                                    .schedule_value
                                    .trim()
                                    .parse::<i64>()
                                    .unwrap_or(6)
                                    .clamp(1, 168);
                                // A user-cancelled attempt at this exact
                                // latest_ref fulfils until the ref advances.
                                let cancelled_here = cancelled_attempts
                                    .lock()
                                    .get(&key)
                                    .is_some_and(|v| v.as_deref() == latest_ref);
                                !cancelled_here && is_interval_due(latest_ref, now_utc, hours)
                            }
                            "daily" => is_daily_due(
                                &p.schedule_value,
                                now_local,
                                daily_mem.as_deref(),
                                latest_ref,
                                &today_str,
                            ),
                            _ => false,
                        };
                        if due {
                            let app_c = app.clone();
                            let pid = p.id.clone();
                            let do_sync = p.schedule_action == "sync";
                            let mode = p.schedule_mode.clone();
                            let s_done = Arc::clone(&startup_done);
                            let d_done = Arc::clone(&last_daily_key);
                            let fail_map = Arc::clone(&last_failure);
                            let c_attempts = Arc::clone(&cancelled_attempts);
                            let latest_owned: Option<String> = latest_ref.map(|s| s.to_string());
                            let today_c = today_str.clone();
                            tauri::async_runtime::spawn(async move {
                                // Inner runner distinguishes user-cancel (obligation
                                // fulfilled — the user just said no) and quiesce
                                // not-started (retry next tick, no cooldown).
                                let (ok, cancelled, not_started) =
                                    crate::commands::run_locked_cloud_sync_background_inner(
                                        &app_c, &pid, do_sync, false, 24,
                                    )
                                    .await;
                                let quiescing_now = app_c
                                    .try_state::<AppState>()
                                    .is_some_and(|st| st.is_quiescing());
                                if ok || (cancelled && !quiescing_now && !not_started) {
                                    fail_map.lock().remove(&key);
                                    if cancelled && mode == "interval" {
                                        c_attempts.lock().insert(key.clone(), latest_owned);
                                    }
                                    if mode == "startup" {
                                        s_done.lock().insert(key);
                                    } else if mode == "daily" {
                                        d_done.lock().insert(key, today_c);
                                    }
                                } else if !not_started {
                                    fail_map.lock().insert(key, Instant::now());
                                }
                            });
                        }
                    }

                    // Determine which enabled external profiles are actually due or deferred BEFORE
                    // polling OS volumes so idle 60-second scheduler ticks never spawn `diskutil`.
                    let ext_candidates: Vec<_> = ext_profiles
                        .into_iter()
                        .filter(|p| p.enabled && !drained_ext.contains(&p.id))
                        .filter_map(|p| {
                            let key = format!("external:{}", p.id);
                            // Compute-only here: the stale-mode deferred
                            // cleanup must NOT mutate the set from this
                            // tick-start snapshot (an edit landing during
                            // the poll window would lose its seed). The
                            // fresh loop below owns the cleanup.
                            let was_deferred = app
                                .try_state::<AppState>()
                                .is_some_and(|st| st.deferred_on_connect.lock().contains(&p.id));
                            let locked = app
                                .try_state::<AppState>()
                                .is_some_and(|st| st.is_external_locked(&p.id));
                            let cooled = recently_attempted(&last_failure.lock(), &key, 15);
                            let latest_ref = latest_timestamp(
                                p.last_sync_at.as_deref(),
                                p.last_verify_at.as_deref(),
                                p.schedule_action == "check",
                            );
                            let daily_mem = last_daily_key.lock().get(&key).cloned();
                            let due = !locked
                                && !cooled
                                && match p.schedule_mode.as_str() {
                                    "on_connect" => was_deferred,
                                    "interval" => {
                                        let hours: i64 = p
                                            .schedule_value
                                            .trim()
                                            .parse::<i64>()
                                            .unwrap_or(12)
                                            .clamp(1, 168);
                                        let cancelled_here = cancelled_attempts
                                            .lock()
                                            .get(&key)
                                            .is_some_and(|v| v.as_deref() == latest_ref);
                                        !cancelled_here
                                            && is_interval_due(latest_ref, now_utc, hours)
                                    }
                                    "daily" => is_daily_due(
                                        &p.schedule_value,
                                        now_local,
                                        daily_mem.as_deref(),
                                        latest_ref,
                                        &today_str,
                                    ),
                                    _ => false,
                                };
                            // Admit only DUE candidates (on_connect due already
                            // encodes was_deferred && !locked && !cooled):
                            // admitting locked/cooled deferred entries polled
                            // volumes every tick for nothing.
                            if due {
                                Some((p, key, was_deferred, due))
                            } else {
                                None
                            }
                        })
                        .collect();

                    if !ext_candidates.is_empty() {
                        // Reuse the drain-gate enumeration when one happened.
                        let (mounted_vols, poll_failed) = match shared_mounts.take() {
                            Some(m) => (m, false),
                            None => {
                                let mounted_res =
                                    tokio::task::spawn_blocking(list_mounted_volumes).await;
                                let failed = mounted_res.is_err();
                                (mounted_res.unwrap_or_default(), failed)
                            }
                        };

                        if app
                            .try_state::<AppState>()
                            .is_some_and(|st| st.is_quiescing())
                        {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                        if poll_failed {
                            // Skip this tick's external spawns; never purge
                            // deferred state on a failed enumeration.
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            continue;
                        }
                        // Battery may have changed during the (slow) volume poll.
                        let batt_now = tokio::task::spawn_blocking(on_battery)
                            .await
                            .unwrap_or(None);
                        if !settings.sync_on_battery && batt_now != Some(false) {
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            continue;
                        }

                        // FRESH re-read after the poll window: edits/disables/
                        // manual runs during the poll must not execute the
                        // stale tick-start decision against the new profile.
                        let fresh_ext: std::collections::HashMap<
                            String,
                            truongsync_db::models::ExternalProfile,
                        > = app
                            .try_state::<AppState>()
                            .map(|st| {
                                st.db
                                    .list_external_profiles()
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|p| (p.id.clone(), p))
                                    .collect()
                            })
                            .unwrap_or_default();

                        for (stale_p, key, _was_deferred0, _due0) in ext_candidates {
                            let Some(p) = fresh_ext.get(&stale_p.id) else {
                                continue;
                            };
                            if !p.enabled {
                                continue;
                            }
                            if app
                                .try_state::<AppState>()
                                .is_some_and(|st| st.is_external_locked(&p.id))
                            {
                                continue;
                            }
                            if recently_attempted(&last_failure.lock(), &key, 15) {
                                continue;
                            }
                            // Fresh-mode deferred cleanup: only now (fresh
                            // re-read) may a stale on_connect deferral be
                            // dropped; an edit during the poll window that
                            // KEPT on_connect retains its seed.
                            let was_deferred = {
                                let raw = app.try_state::<AppState>().is_some_and(|st| {
                                    st.deferred_on_connect.lock().contains(&p.id)
                                });
                                if raw && p.schedule_mode != "on_connect" {
                                    if let Some(st) = app.try_state::<AppState>() {
                                        st.deferred_on_connect.lock().remove(&p.id);
                                    }
                                    false
                                } else {
                                    raw
                                }
                            };
                            let due = match p.schedule_mode.as_str() {
                                "on_connect" => was_deferred,
                                "interval" => {
                                    let hours: i64 = p
                                        .schedule_value
                                        .trim()
                                        .parse::<i64>()
                                        .unwrap_or(12)
                                        .clamp(1, 168);
                                    let latest_ref = latest_timestamp(
                                        p.last_sync_at.as_deref(),
                                        p.last_verify_at.as_deref(),
                                        p.schedule_action == "check",
                                    );
                                    let cancelled_here = cancelled_attempts
                                        .lock()
                                        .get(&key)
                                        .is_some_and(|v| v.as_deref() == latest_ref);
                                    !cancelled_here && is_interval_due(latest_ref, now_utc, hours)
                                }
                                "daily" => {
                                    let daily_mem = last_daily_key.lock().get(&key).cloned();
                                    let latest_ref = latest_timestamp(
                                        p.last_sync_at.as_deref(),
                                        p.last_verify_at.as_deref(),
                                        p.schedule_action == "check",
                                    );
                                    is_daily_due(
                                        &p.schedule_value,
                                        now_local,
                                        daily_mem.as_deref(),
                                        latest_ref,
                                        &today_str,
                                    )
                                }
                                _ => false,
                            };
                            if !due {
                                continue;
                            }
                            let connected = external_profile_match(p, &mounted_vols).is_some();
                            if was_deferred && !connected {
                                // The volume watcher owns disconnect purging
                                // (transition-based); a single scheduler miss
                                // may be transient enumeration failure.
                                continue;
                            }
                            if connected {
                                let app_c = app.clone();
                                let pid = p.id.clone();
                                let do_sync = p.schedule_action == "sync";
                                let mode = p.schedule_mode.clone();
                                let d_done = Arc::clone(&last_daily_key);
                                let fail_map = Arc::clone(&last_failure);
                                let c_attempts = Arc::clone(&cancelled_attempts);
                                let latest_owned: Option<String> = latest_timestamp(
                                    p.last_sync_at.as_deref(),
                                    p.last_verify_at.as_deref(),
                                    p.schedule_action == "check",
                                )
                                .map(|s| s.to_string());
                                let today_c = today_str.clone();
                                tauri::async_runtime::spawn(async move {
                                    let (ok, cancelled, disconnected, not_started) =
                                        run_locked_external_sync_background_inner(
                                            &app_c, &pid, do_sync, false, 24,
                                        )
                                        .await;
                                    let quiescing_now = app_c
                                        .try_state::<AppState>()
                                        .is_some_and(|st| st.is_quiescing());
                                    if ok || (cancelled && !quiescing_now && !not_started) {
                                        fail_map.lock().remove(&key);
                                        if cancelled && mode == "interval" {
                                            c_attempts.lock().insert(key.clone(), latest_owned);
                                        }
                                        if was_deferred {
                                            if let Some(st) = app_c.try_state::<AppState>() {
                                                st.deferred_on_connect.lock().remove(&pid);
                                            }
                                        }
                                        if mode == "daily" {
                                            d_done.lock().insert(key, today_c);
                                        }
                                    } else if cancelled && quiescing_now && was_deferred {
                                        // Update-quiesce abort of an on-connect
                                        // run: restore the deferral (no
                                        // cooldown) so it re-fires after the
                                        // quiesce clears instead of being lost.
                                        if let Some(st) = app_c.try_state::<AppState>() {
                                            st.deferred_on_connect.lock().insert(pid);
                                        }
                                    } else if !not_started && !disconnected {
                                        fail_map.lock().insert(key, Instant::now());
                                    }
                                });
                            }
                        }
                    }
                }
            }

            tokio::time::sleep(Duration::from_secs(60)).await;
        }
    });
}

fn recently_attempted(map: &HashMap<String, Instant>, key: &str, cooldown_mins: u64) -> bool {
    map.get(key)
        .is_some_and(|t| t.elapsed() < Duration::from_secs(cooldown_mins * 60))
}

fn latest_timestamp<'a>(
    last_sync: Option<&'a str>,
    last_verify: Option<&'a str>,
    check_only: bool,
) -> Option<&'a str> {
    if !check_only {
        return last_sync;
    }
    match (last_sync, last_verify) {
        (Some(s), Some(v)) => {
            if v >= s {
                Some(v)
            } else {
                Some(s)
            }
        }
        (Some(s), None) => Some(s),
        (None, Some(v)) => Some(v),
        (None, None) => None,
    }
}

fn is_interval_due(last_iso: Option<&str>, now: DateTime<Utc>, hours: i64) -> bool {
    let Some(raw) = last_iso else {
        return true;
    };
    let Ok(last) = DateTime::parse_from_rfc3339(raw) else {
        return true;
    };
    (now - last.with_timezone(&Utc)).num_minutes() >= hours * 60
}

fn is_daily_due(
    hhmm: &str,
    now_local: DateTime<Local>,
    last_mem_day: Option<&str>,
    last_persisted_iso: Option<&str>,
    today: &str,
) -> bool {
    let parts: Vec<&str> = hhmm.trim().split(':').collect();
    if parts.len() != 2 {
        return false;
    }
    let (Ok(h), Ok(m)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) else {
        return false;
    };
    let Some(target) = NaiveTime::from_hms_opt(h, m, 0) else {
        return false;
    };
    if now_local.time() < target {
        return false;
    }
    if last_mem_day == Some(today) {
        return false;
    }
    if let Some(raw) = last_persisted_iso {
        if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
            let local_dt = dt.with_timezone(&Local);
            // Only skip today's daily run if a persisted sync/verify ran AT OR AFTER today's scheduled target time
            if local_dt.date_naive() == now_local.date_naive() && local_dt.time() >= target {
                return false;
            }
        }
    }
    true
}
