import React, { useCallback, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { CloudUpload, HardDriveDownload, X } from 'lucide-react';
import { MiniActions, MiniRow, MiniView, useMiniViewVisibility, type MiniTone } from './MiniView';
import { api, formatRelativeAge, isTauri } from '../lib/tauri';
import type { CloudProfile, DetectedVolume, JobProgressEvent, JobRecord } from '../types/api';

const message = (err: unknown) => (err instanceof Error ? err.message : String(err));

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
  const [jobs, setJobs] = useState<JobRecord[]>([]);
  const [profiles, setProfiles] = useState<CloudProfile[]>([]);
  const [cards, setCards] = useState<DetectedVolume[]>([]);
  const [progress, setProgress] = useState<JobProgressEvent | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const unlistens = useRef<UnlistenFn[]>([]);

  const refresh = useCallback(async () => {
    if (!isTauri()) return;
    try {
      const [nextJobs, nextProfiles, nextVolumes] = await Promise.all([
        api.listJobs(5),
        api.listCloudProfiles(),
        api.listVolumes(),
      ]);
      setJobs(nextJobs);
      setProfiles(nextProfiles);
      setCards(nextVolumes.filter((v) => v.is_removable && v.has_dcim));
      if (!nextJobs.some((j) => j.status === 'running')) setProgress(null);
      setError(null);
    } catch (err) {
      setError(message(err));
    }
  }, []);

  const visible = useRef(false);
  const stopListening = useCallback(() => {
    visible.current = false;
    for (const unlisten of unlistens.current) unlisten();
    unlistens.current = [];
  }, []);

  // Live updates only while the mini view is on screen.
  useMiniViewVisibility(
    () => {
      void refresh();
      if (!isTauri() || visible.current) return;
      visible.current = true;
      const pending = [
        listen('jobs-updated', () => void refresh()),
        listen('profiles-updated', () => void refresh()),
        listen<DetectedVolume[]>('volumes-changed', (ev) =>
          setCards(ev.payload.filter((v) => v.is_removable && v.has_dcim)),
        ),
        listen<JobProgressEvent>('job-progress', (ev) => setProgress(ev.payload)),
      ];
      void Promise.all(pending).then((fns) => {
        // Hidden again before the listeners were ready: drop them.
        if (visible.current) unlistens.current.push(...fns);
        else for (const fn of fns) fn();
      });
    },
    stopListening,
  );

  const running = jobs.find((j) => j.status === 'running') ?? null;
  const lastFinished = jobs.find((j) => j.status !== 'running') ?? null;
  const enabledProfiles = profiles.filter((p) => p.enabled);
  const live = running && progress?.job_id === running.id ? progress : null;
  const filesDone = live?.files_done ?? running?.files_done ?? 0;
  const filesTotal = live?.files_total ?? running?.files_total ?? 0;

  let status: { label: string; tone: MiniTone } = { label: 'Idle', tone: 'ok' };
  if (running) status = { label: 'Working', tone: 'info' };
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
      onQuit={() => invoke('quit_app_cmd')}
      actions={
        <>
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
              disabled={busy || enabledProfiles.length === 0}
              title={enabledProfiles.length === 0 ? 'No cloud sync is set up' : undefined}
              onClick={() => void run(() => invoke('sync_all_cloud_now'))}
            >
              <CloudUpload size={13} />
              <span>Sync Now</span>
            </button>
          </MiniActions>
          {running && (
            <MiniActions>
              <button
                type="button"
                className="button button-danger-quiet"
                disabled={busy}
                onClick={() => void run(() => api.cancelActiveJob(running.id))}
              >
                <X size={13} />
                <span>Cancel {running.title}</span>
              </button>
            </MiniActions>
          )}
        </>
      }
    >
      {running ? (
        <>
          <MiniRow label="Now">{running.title}</MiniRow>
          <div className="upload-progress-bar" aria-hidden="true">
            <div style={{ width: `${percent(filesDone, filesTotal)}%` }} />
          </div>
          <MiniRow label="Files">
            {filesTotal > 0
              ? `${filesDone.toLocaleString()} of ${filesTotal.toLocaleString()}`
              : live?.message || 'Starting'}
          </MiniRow>
        </>
      ) : (
        <MiniRow label="Now">Nothing running</MiniRow>
      )}
      {lastFinished && (
        <MiniRow label="Last job">
          {lastFinished.title} · {jobStatusLabel(lastFinished)} ·{' '}
          {formatRelativeAge(lastFinished.finished_at ?? lastFinished.started_at).label}
        </MiniRow>
      )}
      <MiniRow label="SD card">
        {cards.length === 0 ? 'None inserted' : cards.map((c) => c.label).join(', ')}
      </MiniRow>
      {enabledProfiles.length === 0 ? (
        <MiniRow label="Cloud">Not set up</MiniRow>
      ) : (
        enabledProfiles.slice(0, 3).map((p) => {
          const waiting = p.pending_upload_count + p.pending_download_count;
          return (
            <MiniRow key={p.id} label={p.name}>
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
