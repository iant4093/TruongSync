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
  pendingAutoImportPath: string | null;
  inspectorJobId: string | null;
  checkingUpdates: boolean;
  updateStatus: UpdateFeedStatus | null;
  installingUpdate: boolean;
  updateProgress: UpdateDownloadProgress | null;

  setActiveNav: (tab: NavTab) => void;
  setActiveProgress: (p: JobProgressEvent | null) => void;
  setPendingAutoImportPath: (path: string | null) => void;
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

let listenersAttached = false;
let liveAutoImportSeen = false;
let initInFlight: Promise<void> | null = null;
let volumesSeq = 0;
let toolsSeq = 0;
let profilesSeq = 0;
let jobsSeq = 0;
let settingsSeq = 0;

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
  pendingAutoImportPath: null,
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
  setPendingAutoImportPath: (path) => set({ pendingAutoImportPath: path }),
  setInspectorJobId: (id) => set({ inspectorJobId: id }),

  init: async () => {
    if (!isTauri()) {
      set({ bootstrapped: true, toolsChecked: true });
      return;
    }
    if (get().bootstrapped) return;
    if (initInFlight) return initInFlight;

    initInFlight = (async () => {
      // Attach and await event listeners FIRST so bootstrap IPC never races or drops live SD/update events
      if (!listenersAttached) {
        const listenResults = await Promise.allSettled([
          listen<JobProgressEvent>('job-progress', (ev) => {
            set((state) => {
              const next = { ...state.activeJobs };
              delete next[ev.payload.job_id];
              next[ev.payload.job_id] = ev.payload;
              return { activeJobs: next, activeProgress: ev.payload };
            });
          }),
          listen<DetectedVolume[]>('volumes-changed', (ev) => {
            volumesSeq += 1;
            set({ volumes: ev.payload });
          }),
          listen<NavTab>('navigate-tab', (ev) => {
            get().setActiveNav(ev.payload);
          }),
          listen<DetectedVolume>('auto-import-volume', (ev) => {
            liveAutoImportSeen = true;
            get().setActiveNav('import');
            set({ pendingAutoImportPath: ev.payload.mount_path });
            notifyInfo(`SD card detected: ${ev.payload.label}`);
          }),
          listen<string>('auto-import-volume-path', (ev) => {
            liveAutoImportSeen = true;
            get().setActiveNav('import');
            set({ pendingAutoImportPath: ev.payload });
          }),
          listen<{ profile_name: string; volume_label: string }>('backup-drive-connected', (ev) => {
            notifyInfo(`Backup drive connected: ${ev.payload.volume_label} (${ev.payload.profile_name})`);
          }),
          listen<{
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
          listen('profiles-updated', () => {
            void get().refreshProfiles();
          }),
          listen<string | null>('jobs-updated', (ev) => {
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
          listen<boolean>('battery-changed', (ev) => {
            set((state) =>
              state.bootstrap
                ? { bootstrap: { ...state.bootstrap, on_battery: ev.payload } }
                : state,
            );
          }),
          listen<UpdateDownloadProgress>('desktop-update-progress', (ev) => {
            set({ updateProgress: ev.payload });
          }),
        ]);
        const failedListeners = listenResults.filter(
          (r) => r.status === 'rejected',
        ).length;
        if (failedListeners === 0) {
          listenersAttached = true;
        } else {
          listenersAttached = false;
          notifyError(
            new Error(`${failedListeners} background listener(s) failed to start; live updates may be missing`),
            'Startup listeners failed',
          );
        }
      }

      // Fire slow OS probes (exiftool/rclone subprocesses & diskutil volume scan) concurrently
      // WITHOUT blocking first paint on fast SQLite queries, guarded by monotonic sequence IDs
      // so stale startup responses never overwrite newer live events or manual refreshes.
      const initToolsSeq = ++toolsSeq;
      const toolsPromise = api
        .checkTools()
        .then((tools) => {
          if (initToolsSeq === toolsSeq) {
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
      const volumesPromise = api
        .listVolumes()
        .then((volumes) => {
          if (initVolumesSeq === volumesSeq) {
            set({ volumes });
          }
        })
        .catch((err) => {
          if (initVolumesSeq === volumesSeq) {
            volumesSeq = initVolumesSeq - 1;
          }
          notifyError(err, 'Failed to list drives');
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
      if (fastResults[0].status === 'fulfilled') patch.bootstrap = fastResults[0].value;
      if (fastResults[1].status === 'fulfilled' && initSettingsSeq === settingsSeq) {
        patch.settings = fastResults[1].value;
      }
      if (initProfilesSeq === profilesSeq) {
        if (fastResults[2].status === 'fulfilled') patch.presets = fastResults[2].value;
        if (fastResults[3].status === 'fulfilled') patch.cloudProfiles = fastResults[3].value;
        if (fastResults[4].status === 'fulfilled') patch.externalProfiles = fastResults[4].value;
      }
      if (fastResults[5].status === 'fulfilled' && initJobsSeq === jobsSeq) {
        patch.jobs = fastResults[5].value;
      }

      set((state) => ({
        ...patch,
        pendingAutoImportPath:
          state.pendingAutoImportPath ?? (liveAutoImportSeen ? null : initialVol),
      }));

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
        set({ volumes });
        return true;
      }
      return false;
    } catch {
      if (seq === volumesSeq) volumesSeq = seq - 1;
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
    const allFailed =
      cloudRes.status === 'rejected' &&
      extRes.status === 'rejected' &&
      presetRes.status === 'rejected';
    if (allFailed) {
      profilesSeq = seq - 1;
      notifyError(new Error('Failed to load profiles'), 'Refresh failed');
      return null;
    }
    const patch: Partial<SyncStore> = {};
    if (cloudRes.status === 'fulfilled') patch.cloudProfiles = cloudRes.value;
    if (extRes.status === 'fulfilled') patch.externalProfiles = extRes.value;
    if (presetRes.status === 'fulfilled') patch.presets = presetRes.value;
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
    try {
      const jobs = await api.listJobs(100);
      if (seq !== jobsSeq) return false;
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
            jobs.length < 100 && !runningIds.has(id) && !id.startsWith('bg-');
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
      if (seq === jobsSeq) jobsSeq = seq - 1;
      notifyError(err, 'Failed to refresh job history');
      return false;
    }
  },

  refreshTools: async () => {
    if (!isTauri()) return false;
    const seq = ++toolsSeq;
    try {
      const tools = await api.checkTools();
      if (seq === toolsSeq) {
        set({ tools, toolsChecked: true, toolsError: null });
        return true;
      }
      return false;
    } catch (err) {
      if (seq === toolsSeq) {
        toolsSeq = seq - 1;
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
        const current = get().settings;
        if (!current || JSON.stringify(current) !== JSON.stringify(settings)) {
          set({ settings });
        }
        return true;
      }
      return false;
    } catch (err) {
      if (seq === settingsSeq) settingsSeq = seq - 1;
      notifyError(err, 'Failed to reload settings');
      return false;
    }
  },

  checkForUpdates: async () => {
    if (!isTauri()) {
      notifyInfo('Updates are checked inside the TruongSync desktop app.');
      return;
    }
    if (get().checkingUpdates || get().installingUpdate) return;
    set({ checkingUpdates: true });
    try {
      const status = await api.checkUpdateFeed();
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
    if (!st.updateStatus?.available || st.installingUpdate) return;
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
