import React, { useCallback, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { CloudUpload, HardDriveDownload, X } from 'lucide-react';
import {
  MiniActions,
  MiniRow,
  MiniView,
  showCutText,
  useMiniViewVisibility,
  type MiniTone,
} from './MiniView';
import { api, formatRelativeAge, isTauri } from '../lib/tauri';
import type { CloudProfile, DetectedVolume, JobProgressEvent, JobRecord } from '../types/api';

const message = (err: unknown) => (err instanceof Error ? err.message : String(err));

const stageLabels: Record<string, string> = {
  cloud: 'Cloud sync',
  import: 'SD import',
  geotag: 'GPS tagging',
  external: 'Drive backup',
};

function percent(done: number, total: number): number {
  return total > 0 ? Math.min(100, Math.round((done / total) * 100)) : 0;
}

function jobStatusLabel(job: JobRecord): string {
  switch (job.status) {
    case 'succeeded':
      return 'Done';
    case 'partial':
      return 'Done with issues';
    case 'failed':
      return 'Failed';
    case 'cancelled':
      return 'Cancelled';
    default:
      return job.status;
  }
}

export const TrayApp: React.FC = () => {
  const [running, setRunning] = useState<JobRecord[]>([]);
  const [lastFinished, setLastFinished] = useState<JobRecord | undefined>();
  const [profiles, setProfiles] = useState<CloudProfile[]>([]);
  const [cards, setCards] = useState<DetectedVolume[]>([]);
  const [progress, setProgress] = useState<Record<string, JobProgressEvent>>({});
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const unlistens = useRef<UnlistenFn[]>([]);
  const runningIds = useRef(new Set<string>());
  const jobRequest = useRef(0);

  const refreshJobs = useCallback(async () => {
    const request = ++jobRequest.current;
    try {
      // A long upload can still be running after several newer imports have finished.
      const next = await api.listJobs(100);
      if (request !== jobRequest.current) return;
      const active = next.filter((j) => j.status === 'running');
      const ids = new Set(active.map((j) => j.id));
      runningIds.current = ids;
      setRunning(active);
      // Jobs are listed by start time, but concurrent jobs may finish out of order.
      setLastFinished(
        next
          .filter((j) => j.status !== 'running')
          .sort(
            (a, b) =>
              Date.parse(b.finished_at ?? b.started_at) - Date.parse(a.finished_at ?? a.started_at),
          )[0],
      );
      setProgress((current) =>
        Object.fromEntries(Object.entries(current).filter(([id]) => ids.has(id))),
      );
    } catch (err) {
      if (request === jobRequest.current) {
        runningIds.current.clear();
        setError(message(err));
      }
    }
  }, []);

  const refresh = useCallback(async () => {
    if (!isTauri()) return;
    void refreshJobs();
    try {
      const [nextProfiles, nextVolumes] = await Promise.all([
        api.listCloudProfiles(),
        api.listVolumes(),
      ]);
      setProfiles(nextProfiles);
      setCards(nextVolumes.filter((v) => v.is_removable && v.has_dcim));
      setError(null);
    } catch (err) {
      setError(message(err));
    }
  }, [refreshJobs]);

  const visible = useRef(false);
  const stopListening = useCallback(() => {
    visible.current = false;
    for (const unlisten of unlistens.current) unlisten();
    unlistens.current = [];
  }, []);

  // Live updates only while the mini view is on screen.
  useMiniViewVisibility(() => {
    void refresh();
    if (!isTauri() || visible.current) return;
    visible.current = true;
    const pending = [
      listen('jobs-updated', () => void refreshJobs()),
      listen('profiles-updated', () => void refresh()),
      listen<DetectedVolume[]>('volumes-changed', (ev) =>
        setCards(ev.payload.filter((v) => v.is_removable && v.has_dcim)),
      ),
      listen<JobProgressEvent>('job-progress', ({ payload }) => {
        setProgress((current) => ({ ...current, [payload.job_id]: payload }));
        if (!runningIds.current.has(payload.job_id)) {
          runningIds.current.add(payload.job_id);
          void refreshJobs();
        }
      }),
    ];
    void Promise.all(pending).then((fns) => {
      // Hidden again before the listeners were ready: drop them.
      if (visible.current) unlistens.current.push(...fns);
      else for (const fn of fns) fn();
    });
  }, stopListening);

  // Several jobs fill the view by themselves; what isn't happening now makes room for them.
  const quiet = running.length < 2;
  const enabledProfiles = profiles.filter((p) => p.enabled);

  let status: { label: string; tone: MiniTone } = { label: 'Idle', tone: 'ok' };
  if (running.length > 1) status = { label: `${running.length} jobs running`, tone: 'info' };
  else if (running.length) status = { label: 'Working', tone: 'info' };
  else if (lastFinished?.status === 'failed') status = { label: 'Last job failed', tone: 'danger' };

  const run = async (action: () => Promise<unknown>) => {
    setBusy(true);
    try {
      await action();
      setError(null);
    } catch (err) {
      setError(message(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <MiniView
      name="TruongSync"
      icon="/app-icon.png"
      status={status}
      error={error}
      onOpen={() => invoke('show_main_window_cmd')}
      onQuit={() => invoke('request_quit')}
      actions={
        <MiniActions>
          <button
            type="button"
            className="button"
            onClick={() => void run(() => invoke('open_main_tab', { tab: 'import' }))}
          >
            <HardDriveDownload size={13} />
            <span>Import SD Card</span>
          </button>
          <button
            type="button"
            className="button"
            disabled={busy || running.length > 0 || enabledProfiles.length === 0}
            title={
              enabledProfiles.length === 0
                ? 'No cloud sync is set up'
                : 'Sync all enabled cloud folders'
            }
            onClick={() => void run(() => invoke('sync_all_cloud_now'))}
          >
            <CloudUpload size={13} />
            <span>Sync Now</span>
          </button>
        </MiniActions>
      }
    >
      {running.map((job) => {
        const live = progress[job.id];
        const filesDone = live?.files_done ?? job.files_done;
        const filesTotal = live?.files_total ?? job.files_total;
        return (
          <div className="stack" key={job.id} style={{ flexShrink: 0, gap: 4 }}>
            <div className="mini-view-row">
              <span className="mini-view-value" onMouseEnter={showCutText}>
                {job.title}
              </span>
              <button
                type="button"
                className="button button-quiet button-danger-quiet"
                style={{ flexShrink: 0, padding: '2px 6px', minHeight: 24, marginRight: -6 }}
                aria-label={`Cancel ${job.title}`}
                disabled={busy}
                onClick={() => void run(() => api.cancelActiveJob(job.id))}
              >
                <X size={13} /> Cancel
              </button>
            </div>
            <div className="upload-progress-bar" aria-hidden="true">
              <div style={{ width: `${percent(filesDone, filesTotal)}%` }} />
            </div>
            <MiniRow label={stageLabels[live?.stage] ?? 'Files'}>
              {filesTotal > 0
                ? `${filesDone.toLocaleString()} of ${filesTotal.toLocaleString()}`
                : live?.message || 'Starting'}
            </MiniRow>
          </div>
        );
      })}
      {quiet && lastFinished && (
        <MiniRow
          label="Last job"
          tail={` · ${jobStatusLabel(lastFinished)} · ${formatRelativeAge(lastFinished.finished_at ?? lastFinished.started_at).label}`}
        >
          {lastFinished.title}
        </MiniRow>
      )}
      <MiniRow label="SD card">
        {cards.length === 0 ? 'None inserted' : cards.map((c) => c.label).join(', ')}
      </MiniRow>
      {!quiet ? null : enabledProfiles.length === 0 ? (
        <MiniRow label="Cloud">Not set up</MiniRow>
      ) : (
        enabledProfiles.slice(0, 3).map((p) => {
          const waiting = p.pending_upload_count + p.pending_download_count;
          return (
            <MiniRow key={p.id} label={p.name} longLabel>
              {waiting > 0
                ? `${waiting.toLocaleString()} waiting`
                : formatRelativeAge(p.last_sync_at).label}
            </MiniRow>
          );
        })
      )}
    </MiniView>
  );
};
