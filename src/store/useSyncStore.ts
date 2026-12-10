import { create } from 'zustand';
import { listen } from '@tauri-apps/api/event';
import { api, isTauri } from '../lib/tauri';
import type {
  AppSettings,
  BootstrapInfo,
  CloudProfile,
  DetectedVolume,
  ExternalProfile,
  ImportPreset,
  JobProgressEvent,
  JobRecord,
  NavTab,
  ToolsStatus,
  UpdateDownloadProgress,
  UpdateFeedStatus,
} from '../types/api';
import { notifyError, notifyInfo, notifySuccess } from './feedback';

interface SyncStore {
  activeNav: NavTab;
  bootstrapped: boolean;
  toolsChecked: boolean;
  toolsError: string | null;
  bootstrap: BootstrapInfo | null;
  tools: ToolsStatus | null;
  settings: AppSettings | null;
  volumes: DetectedVolume[];
  presets: ImportPreset[];
  cloudProfiles: CloudProfile[];
  externalProfiles: ExternalProfile[];
  jobs: JobRecord[];
  activeJobs: Record<string, JobProgressEvent>;
  activeProgress: JobProgressEvent | null;
  pendingAutoImportPaths: string[];
  profilesLoadedFlag: boolean;
  cloudLoadedFlag: boolean;
  volumesLoadedFlag: boolean;
  cardScanning: boolean;
  inspectorJobId: string | null;
  checkingUpdates: boolean;
  updateStatus: UpdateFeedStatus | null;
  installingUpdate: boolean;
  updateProgress: UpdateDownloadProgress | null;

  setActiveNav: (tab: NavTab) => void;
  setActiveProgress: (p: JobProgressEvent | null) => void;
  enqueuePendingAutoImportPath: (path: string) => void;
  removePendingAutoImportPath: (path: string) => void;
  setCardScanning: (v: boolean) => void;
  setInspectorJobId: (id: string | null) => void;

  init: () => Promise<void>;
  refreshVolumes: () => Promise<boolean>;
  refreshProfiles: () => Promise<{
    cloudProfiles: CloudProfile[];
    externalProfiles: ExternalProfile[];
    presets: ImportPreset[];
  } | null>;
  refreshJobs: () => Promise<boolean>;
  refreshTools: () => Promise<boolean>;
  refreshSettings: () => Promise<boolean>;
  checkForUpdates: () => Promise<void>;
  installUpdate: () => Promise<void>;
}

// Per-path live-seen set: a live auto-import event suppresses only ITS
// bootstrap path; distinct bootstrap volumes still merge (blanket boolean
// dropped whole simultaneous arrivals when any one arrived live).
const liveAutoImportSeenPaths = new Set<string>();
let initInFlight: Promise<void> | null = null;
let volumesSeq = 0;
let toolsSeq = 0;
let profilesSeq = 0;
let jobsSeq = 0;
let settingsSeq = 0;
// Per-listener attach slots (unlisten fns retained): a partially failed
// attach retries ONLY the rejected listeners on the next init() instead of
// discarding fulfilled ones or duplicating everything.
let listenerSlots: Array<(() => void) | null> = [];
// Per-slice load completion: init() retries only slices that never loaded
// instead of latching `bootstrapped` on settings alone.
let settingsLoaded = false;
let profilesLoaded = false;
let jobsLoaded = false;
let toolsLoaded = false;
let volumesLoaded = false;
// Battery events arriving before bootstrap info merges over the snapshot.
let pendingBattery: boolean | null = null;
let pendingBatteryUnknown = false;
// Monotonic token invalidating an in-flight update check once install starts.
let updateCheckSeq = 0;

function latestProgress(map: Record<string, JobProgressEvent>): JobProgressEvent | null {
  const vals = Object.values(map);
  return vals.length > 0 ? vals[vals.length - 1] : null;
}

export const useSyncStore = create<SyncStore>((set, get) => ({
  activeNav: 'import',
  bootstrapped: false,
  toolsChecked: false,
  toolsError: null,
  bootstrap: null,
  tools: null,
  settings: null,
  volumes: [],
  presets: [],
  cloudProfiles: [],
  externalProfiles: [],
  jobs: [],
  activeJobs: {},
  activeProgress: null,
  pendingAutoImportPaths: [],
  profilesLoadedFlag: false,
  cloudLoadedFlag: false,
  volumesLoadedFlag: false,
  cardScanning: false,
  inspectorJobId: null,
  checkingUpdates: false,
  updateStatus: null,
  installingUpdate: false,
  updateProgress: null,

  setActiveNav: (tab) =>
    set((state) => ({
      activeNav: tab,
      inspectorJobId: tab === 'activity' ? state.inspectorJobId : null,
    })),
  setActiveProgress: (p) =>
    set((state) => {
      if (!p) {
        // No per-job removal API: clearing here previously wiped ALL jobs.
        return state;
      }
      const next = { ...state.activeJobs };
      delete next[p.job_id];
      next[p.job_id] = p;
      return { activeJobs: next, activeProgress: p };
    }),
  enqueuePendingAutoImportPath: (path) =>
    set((state) =>
      state.pendingAutoImportPaths.includes(path)
        ? state
        : { pendingAutoImportPaths: [...state.pendingAutoImportPaths, path] },
    ),
  removePendingAutoImportPath: (path) =>
    set((state) => ({
      pendingAutoImportPaths: state.pendingAutoImportPaths.filter((p) => p !== path),
    })),
  setCardScanning: (v) => set({ cardScanning: v }),
  setInspectorJobId: (id) => set({ inspectorJobId: id }),

  init: async () => {
    if (!isTauri()) {
      set({
        bootstrapped: true,
        toolsChecked: true,
        cloudLoadedFlag: true,
        profilesLoadedFlag: true,
      });
      return;
    }
    if (initInFlight) return initInFlight;
    const listenersComplete =
      listenerSlots.length > 0 && listenerSlots.every(Boolean);
    if (
      get().bootstrapped &&
      listenersComplete &&
      settingsLoaded &&
      profilesLoaded &&
      jobsLoaded &&
      toolsLoaded &&
      volumesLoaded
    ) {
      return;
    }

    initInFlight = (async () => {
      // Attach and await event listeners FIRST so bootstrap IPC never races or drops live SD/update events.
      // Per-slot tracking: fulfilled listeners are retained, only rejected
      // ones retry on a later init().
      {
        const listenerDefs: Array<() => Promise<() => void>> = [
          () => listen<JobProgressEvent>('job-progress', (ev) => {
            set((state) => {
              const next = { ...state.activeJobs };
              delete next[ev.payload.job_id];
              next[ev.payload.job_id] = ev.payload;
              return { activeJobs: next, activeProgress: ev.payload };
            });
          }),
          () => listen<DetectedVolume[]>('volumes-changed', (ev) => {
            volumesSeq += 1;
            volumesLoaded = true;
            set({ volumes: ev.payload, volumesLoadedFlag: true });
          }),
          () => listen<NavTab>('navigate-tab', (ev) => {
            get().setActiveNav(ev.payload);
          }),
          () => listen<DetectedVolume>('auto-import-volume', (ev) => {
            liveAutoImportSeenPaths.add(ev.payload.mount_path);
            get().setActiveNav('import');
            get().enqueuePendingAutoImportPath(ev.payload.mount_path);
            notifyInfo(`SD card detected: ${ev.payload.label}`);
          }),
          () => listen<string>('auto-import-volume-path', (ev) => {
            liveAutoImportSeenPaths.add(ev.payload);
            get().setActiveNav('import');
            get().enqueuePendingAutoImportPath(ev.payload);
          }),
          () => listen<{ profile_name: string; volume_label: string }>('backup-drive-connected', (ev) => {
            notifyInfo(`Backup drive connected: ${ev.payload.volume_label} (${ev.payload.profile_name})`);
          }),
          () => listen<{
            files_transferred: number;
            files_skipped: number;
            is_move: boolean;
            next_stage: string;
          }>('import-stage-complete', (ev) => {
            const { files_transferred, is_move, next_stage } = ev.payload;
            const verb = is_move ? 'moved' : 'copied';
            notifySuccess(
              `SD card import complete (${files_transferred} file${files_transferred === 1 ? '' : 's'} ${verb}). Starting ${next_stage}…`,
            );
          }),
          () => listen('profiles-updated', () => {
            void get().refreshProfiles();
          }),
          () => listen<string | null>('jobs-updated', (ev) => {
            set((state) => {
              const finishedId = ev.payload;
              if (finishedId && state.activeJobs[finishedId]) {
                const next = { ...state.activeJobs };
                delete next[finishedId];
                return { activeJobs: next, activeProgress: latestProgress(next) };
              }
              if (!finishedId) {
                // Null payload = unknown/fallback job finished: refresh-only,
                // never wipe unrelated running jobs' progress.
                return state;
              }
              return state;
            });
            void get().refreshJobs();
          }),
          () => listen<boolean>('battery-changed', (ev) => {
            // Capture as pending ONLY before any bootstrap exists: once a
            // bootstrap is in state this handler patches it directly, and a
            // retained pending value would override fresher bootstrap data
            // on an init retry merge.
            if (!get().bootstrap) {
              pendingBattery = ev.payload;
              pendingBatteryUnknown = false;
            }
            set((state) =>
              state.bootstrap
                ? { bootstrap: { ...state.bootstrap, on_battery: ev.payload } }
                : state,
            );
          }),
          () => listen('battery-state-unknown', () => {
            if (!get().bootstrap) {
              pendingBatteryUnknown = true;
              pendingBattery = null;
            }
            set((state) =>
              state.bootstrap
                ? { bootstrap: { ...state.bootstrap, on_battery: null } }
                : state,
            );
          }),
          () => listen<UpdateDownloadProgress>('desktop-update-progress', (ev) => {
            set({ updateProgress: ev.payload });
          }),
        ];
        if (listenerSlots.length !== listenerDefs.length) {
          listenerSlots = listenerDefs.map((_, i) => listenerSlots[i] ?? null);
        }
        // Bounded in-init retries for still-missing slots: a transient
        // attach failure must not strand listeners forever when every data
        // slice loads (no later init() would be needed to retry them).
        for (let attempt = 0; attempt < 3; attempt += 1) {
          const missingIdx = listenerDefs.map((_, i) => i).filter((i) => !listenerSlots[i]);
          if (missingIdx.length === 0) break;
          const results = await Promise.allSettled(missingIdx.map((i) => listenerDefs[i]()));
          let failed = 0;
          results.forEach((r, k) => {
            if (r.status === 'fulfilled') listenerSlots[missingIdx[k]] = r.value;
            else failed += 1;
          });
          if (failed === 0) break;
          if (attempt >= 2) {
            notifyError(
              new Error(`${failed} background listener(s) failed to start; live updates may be missing`),
              'Startup listeners failed',
            );
          } else {
            await new Promise((resolve) => setTimeout(resolve, 250));
          }
        }
      }

      // Fire slow OS probes (exiftool/rclone subprocesses & diskutil volume scan) concurrently
      // WITHOUT blocking first paint on fast SQLite queries, guarded by monotonic sequence IDs
      // so stale startup responses never overwrite newer live events or manual refreshes.
      const initToolsSeq = ++toolsSeq;
      const toolsPromise = toolsLoaded
        ? Promise.resolve()
        : api
        .checkTools()
        .then((tools) => {
          if (initToolsSeq === toolsSeq) {
            toolsLoaded = true;
            set({ tools, toolsChecked: true, toolsError: null });
          }
        })
        .catch((err) => {
          if (initToolsSeq === toolsSeq) {
            set({
              toolsChecked: true,
              toolsError: err instanceof Error ? err.message : String(err),
            });
          }
        });
      const initVolumesSeq = ++volumesSeq;
      const volumesPromise = volumesLoaded
        ? Promise.resolve()
        : api
        .listVolumes()
        .then((volumes) => {
          if (initVolumesSeq === volumesSeq) {
            volumesLoaded = true;
            set({ volumes, volumesLoadedFlag: true });
          }
        })
        .catch((err) => {
          // Never roll the seq back: a predecessor response must not become
          // "latest" again and overwrite newer state. Suppressed entirely
          // when a newer call already superseded this one.
          if (initVolumesSeq === volumesSeq) {
            notifyError(err, 'Failed to list drives');
          }
        });

      const initSettingsSeq = ++settingsSeq;
      const initProfilesSeq = ++profilesSeq;
      const initJobsSeq = ++jobsSeq;

      const fastResults = await Promise.allSettled([
        api.getBootstrapInfo(),
        api.getSettings(),
        api.listImportPresets(),
        api.listCloudProfiles(),
        api.listExternalProfiles(),
        api.listJobs(100),
      ]);

      const initialVol =
        fastResults[0].status === 'fulfilled' ? fastResults[0].value.initial_import_volume : null;
      // Only latch bootstrapped when settings loaded; otherwise a later
      // init() call retries the failed slices instead of locking in emptiness.
      const patch: Partial<SyncStore> = {
        bootstrapped: fastResults[1].status === 'fulfilled',
      };
      if (fastResults[0].status === 'fulfilled') {
        patch.bootstrap = fastResults[0].value;
        // Merge any battery event that arrived before bootstrap landed.
        // On a retry (a bootstrap already in state), preserve the CURRENT
        // on_battery (live events patch it directly) over the snapshot.
        if (pendingBatteryUnknown) {
          patch.bootstrap = { ...patch.bootstrap, on_battery: null };
        } else if (pendingBattery !== null) {
          patch.bootstrap = { ...patch.bootstrap, on_battery: pendingBattery };
        } else if (get().bootstrap) {
          patch.bootstrap = { ...patch.bootstrap, on_battery: get().bootstrap?.on_battery ?? null };
        }
        pendingBattery = null;
        pendingBatteryUnknown = false;
      }
      if (fastResults[1].status === 'fulfilled' && initSettingsSeq === settingsSeq) {
        patch.settings = fastResults[1].value;
        settingsLoaded = true;
      }
      if (initProfilesSeq === profilesSeq) {
        if (fastResults[2].status === 'fulfilled') patch.presets = fastResults[2].value;
        if (fastResults[3].status === 'fulfilled') {
          patch.cloudProfiles = fastResults[3].value;
          patch.cloudLoadedFlag = true;
        }
        if (fastResults[4].status === 'fulfilled') patch.externalProfiles = fastResults[4].value;
        if (
          fastResults[2].status === 'fulfilled' &&
          fastResults[3].status === 'fulfilled' &&
          fastResults[4].status === 'fulfilled'
        ) {
          profilesLoaded = true;
        }
      }
      if (fastResults[5].status === 'fulfilled' && initJobsSeq === jobsSeq) {
        patch.jobs = fastResults[5].value;
        jobsLoaded = true;
      }

      if (profilesLoaded) {
        patch.profilesLoadedFlag = true;
      }
      // Bootstrap-delivered volumes: primary initial slot (unless a live
      // event already queued) + overflow queue from simultaneous arrivals.
      const bootstrapPending =
        fastResults[0].status === 'fulfilled'
          ? (fastResults[0].value.pending_import_volumes ?? [])
          : [];
      set((state) => {
        const merged = [...state.pendingAutoImportPaths];
        const add = (p: string | null | undefined) => {
          // Per-path merge: skip only paths already seen live (they were
          // enqueued by the live handler); distinct bootstrap volumes
          // arriving during frontend init must not be discarded wholesale.
          if (p && !liveAutoImportSeenPaths.has(p) && !merged.includes(p)) merged.push(p);
        };
        add(initialVol);
        for (const p of bootstrapPending) add(p);
        return { ...patch, pendingAutoImportPaths: merged };
      });

      const firstFailure = fastResults.find((r) => r.status === 'rejected');
      if (firstFailure && firstFailure.status === 'rejected') {
        notifyError(firstFailure.reason, 'Some startup data failed to load');
      }

      await Promise.allSettled([toolsPromise, volumesPromise]);
    })().finally(() => {
      initInFlight = null;
    });

    return initInFlight;
  },

  refreshVolumes: async () => {
    if (!isTauri()) return false;
    const seq = ++volumesSeq;
    try {
      const volumes = await api.listVolumes();
      if (seq === volumesSeq) {
        volumesLoaded = true;
        set({ volumes, volumesLoadedFlag: true });
        return true;
      }
      return false;
    } catch (err) {
      if (seq === volumesSeq) {
        notifyError(err, 'Failed to list drives');
      }
      return false;
    }
  },

  refreshProfiles: async () => {
    if (!isTauri()) return null;
    const seq = ++profilesSeq;
    const [cloudRes, extRes, presetRes] = await Promise.allSettled([
      api.listCloudProfiles(),
      api.listExternalProfiles(),
      api.listImportPresets(),
    ]);
    if (seq !== profilesSeq) return null;
    // Per-slice failures must surface distinctly (with their real reasons):
    // a stale list after a save/delete (success already toasted) otherwise
    // never self-heals, and the all-failed path must not discard them
    // behind one synthetic message.
    const sliceNames: Array<[string, PromiseSettledResult<unknown>]> = [
      ['cloud profiles', cloudRes],
      ['external profiles', extRes],
      ['presets', presetRes],
    ];
    const allFailed =
      cloudRes.status === 'rejected' &&
      extRes.status === 'rejected' &&
      presetRes.status === 'rejected';
    if (allFailed) {
      for (const [name, res] of sliceNames) {
        if (res.status === 'rejected') {
          notifyError(res.reason, `Failed to load ${name}`);
        }
      }
      return null;
    }
    for (const [name, res] of sliceNames) {
      if (res.status === 'rejected') {
        notifyError(res.reason, `Failed to load ${name}`);
      }
    }
    const patch: Partial<SyncStore> = {};
    if (cloudRes.status === 'fulfilled') {
      patch.cloudProfiles = cloudRes.value;
      patch.cloudLoadedFlag = true;
    }
    if (extRes.status === 'fulfilled') patch.externalProfiles = extRes.value;
    if (presetRes.status === 'fulfilled') patch.presets = presetRes.value;
    if (
      cloudRes.status === 'fulfilled' &&
      extRes.status === 'fulfilled' &&
      presetRes.status === 'fulfilled'
    ) {
      profilesLoaded = true;
      patch.profilesLoadedFlag = true;
    }
    set(patch);
    const st = get();
    return {
      cloudProfiles: patch.cloudProfiles ?? st.cloudProfiles,
      externalProfiles: patch.externalProfiles ?? st.externalProfiles,
      presets: patch.presets ?? st.presets,
    };
  },

  refreshJobs: async () => {
    if (!isTauri()) return false;
    const seq = ++jobsSeq;
    // Snapshot keys BEFORE the await: progress for jobs created after this
    // snapshot must never be pruned as "orphans" by this stale response.
    const snapshotKeys = new Set(Object.keys(get().activeJobs));
    try {
      const jobs = await api.listJobs(100);
      if (seq !== jobsSeq) return false;
      // At the 100 cap the newest-window cannot prove orphanhood (a missed
      // finish event would wedge busy state forever): confirm with a wider
      // fetch (used only for the orphan decision, not stored as the list).
      let orphanWindowComplete = jobs.length < 100;
      let orphanRunningIds: Set<string> | null = null;
      if (jobs.length === 100) {
        try {
          const wide = await api.listJobs(500);
          if (seq !== jobsSeq) return false;
          orphanRunningIds = new Set(
            wide.filter((j) => j.status === 'running').map((j) => j.id),
          );
          // A 500-row wide window may itself be truncated: only a short
          // window proves orphanhood.
          orphanWindowComplete = wide.length < 500;
        } catch {
          // A superseding refresh may have started while the wide fetch
          // failed: never apply this stale response's effects.
          if (seq !== jobsSeq) return false;
          // Keep the 100-row window; orphan pruning stays disabled this round.
        }
      }
      jobsLoaded = true;
      set((state) => {
        const finishedIds = new Set(
          jobs.filter((j) => j.status !== 'running').map((j) => j.id),
        );
        const runningIds = new Set(
          jobs.filter((j) => j.status === 'running').map((j) => j.id),
        );
        let pruned = false;
        const nextActive = { ...state.activeJobs };
        for (const id of Object.keys(nextActive)) {
          const orphaned =
            snapshotKeys.has(id) &&
            orphanWindowComplete &&
            !(orphanRunningIds ?? runningIds).has(id) &&
            !id.startsWith('bg-');
          if (finishedIds.has(id) || orphaned) {
            delete nextActive[id];
            pruned = true;
          }
        }
        if (pruned) {
          return { jobs, activeJobs: nextActive, activeProgress: latestProgress(nextActive) };
        }
        return { jobs };
      });
      return true;
    } catch (err) {
      if (seq === jobsSeq) {
        notifyError(err, 'Failed to refresh job history');
      }
      return false;
    }
  },

  refreshTools: async () => {
    if (!isTauri()) return false;
    const seq = ++toolsSeq;
    try {
      const tools = await api.checkTools();
      if (seq === toolsSeq) {
        toolsLoaded = true;
        set({ tools, toolsChecked: true, toolsError: null });
        return true;
      }
      return false;
    } catch (err) {
      if (seq === toolsSeq) {
        set({
          toolsChecked: true,
          toolsError: err instanceof Error ? err.message : String(err),
        });
        notifyError(err, 'Tool check failed');
      }
      return false;
    }
  },

  refreshSettings: async () => {
    if (!isTauri()) return false;
    const seq = ++settingsSeq;
    try {
      const settings = await api.getSettings();
      if (seq === settingsSeq) {
        settingsLoaded = true;
        const current = get().settings;
        if (!current || JSON.stringify(current) !== JSON.stringify(settings)) {
          set({ settings });
        }
        return true;
      }
      return false;
    } catch (err) {
      if (seq === settingsSeq) {
        notifyError(err, 'Failed to reload settings');
      }
      return false;
    }
  },

  checkForUpdates: async () => {
    if (!isTauri()) {
      notifyInfo('Updates are checked inside the TruongSync desktop app.');
      return;
    }
    if (get().checkingUpdates || get().installingUpdate) return;
    const token = ++updateCheckSeq;
    set({ checkingUpdates: true });
    try {
      const status = await api.checkUpdateFeed();
      // Discard if an install started while the check was in flight.
      if (token !== updateCheckSeq || get().installingUpdate) return;
      set({ updateStatus: status });
      if (status.available && status.version) {
        notifySuccess(`Signed update v${status.version} is ready to install.`);
      } else if (status.notes) {
        notifyInfo(status.notes);
      } else {
        notifyInfo(`TruongSync v${get().bootstrap?.version ?? '0.1.0'} is up to date.`);
      }
    } catch (err) {
      notifyError(err, 'Update check failed');
    } finally {
      set({ checkingUpdates: false });
    }
  },

  installUpdate: async () => {
    const st = get();
    if (!st.updateStatus?.available || st.installingUpdate || st.checkingUpdates) return;
    updateCheckSeq += 1; // invalidate any in-flight check result
    set({
      installingUpdate: true,
      updateProgress: { downloaded: 0, total: null, finished: false },
    });
    try {
      await api.installNativeUpdate();
    } catch (err) {
      notifyError(err, 'Could not install update');
      set({ installingUpdate: false, updateProgress: null });
    }
  },
}));
