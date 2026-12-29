import { useEffect, useRef, useState } from 'react';
import { api } from '../lib/tauri';
import { formatDuration } from '../lib/format';
import type { DetectedVolume, ImportPipelineRequest, PipelineSummary } from '../types/api';
import { notifyError, notifyInfo, notifySuccess } from './feedback';
import { useSyncStore } from './useSyncStore';

export interface CardImport {
  request: ImportPipelineRequest;
  title: string;
  label: string;
  volumeUuid: string | null;
  fileCount: number;
  onLocalComplete: (ejected: boolean) => void;
  onSummary: (summary: PipelineSummary) => void;
}

function mounted(item: CardImport, volumes: DetectedVolume[]) {
  return (
    !item.volumeUuid ||
    volumes.some(
      (v) => v.mount_path === item.request.source_root && v.volume_uuid === item.volumeUuid,
    )
  );
}

function release(item: CardImport) {
  void api
    .releaseImportScan(item.request.scan_id)
    .catch((err) => notifyError(err, `Could not release the scan for ${item.title}`));
}

// The Import view stays mounted across tabs. Keep only the request here, with
// the original scan and its file identities pinned in the native process.
export function useImportQueue() {
  const volumes = useSyncStore((s) => s.volumes);
  const [items, setItems] = useState<CardImport[]>([]);
  const [pinning, setPinning] = useState(false);
  const started = useRef<CardImport | null>(null);
  const active = items[0];

  const submit = async (item: CardImport) => {
    setPinning(true);
    try {
      await api.pinImportScan(item.request.scan_id);
      setItems((previous) => [...previous, item]);
    } catch (err) {
      notifyError(err, `Could not prepare ${item.title}`);
    } finally {
      setPinning(false);
    }
  };

  const remove = (item: CardImport) => {
    if (item === active) return;
    release(item);
    setItems((previous) => previous.filter((entry) => entry !== item));
  };

  useEffect(() => {
    const missing = items.slice(1).filter((item) => !mounted(item, volumes));
    if (!missing.length) return;
    for (const item of missing) {
      release(item);
      notifyError(`${item.title} removed from the queue. The card was disconnected or replaced.`);
    }
    setItems((previous) => previous.filter((item) => !missing.includes(item)));
  }, [items, volumes]);

  useEffect(() => {
    if (!active || started.current === active) return;
    started.current = active;
    const { title, request } = active;
    let localFinished = false;
    const advance = () => {
      if (localFinished) return;
      localFinished = true;
      release(active);
      started.current = null;
      setItems((previous) => previous.filter((entry) => entry !== active));
    };
    const run = async () => {
      try {
        if (!mounted(active, useSyncStore.getState().volumes)) {
          notifyError(`${title} skipped. The card was disconnected or replaced.`);
          return;
        }
        const summary = await api.runImportPipeline(request, (stage) => {
          if (localFinished) return;
          // Stop showing the previous card's Cancel button before the next
          // transfer starts, even if its first backup event hasn't arrived.
          const store = useSyncStore.getState();
          const progress = store.activeJobs[stage.job_id];
          if (progress && (progress.stage === 'import' || progress.stage === 'geotag')) {
            store.setActiveProgress({
              ...progress,
              stage: request.cloud_profile_ids.length ? 'cloud' : 'external',
              message: `Preparing backups for ${title}…`,
              files_done: 0,
              files_total: 0,
              bytes_done: 0,
              bytes_total: 0,
              speed_bps: 0,
            });
          }
          advance();
          active.onLocalComplete(stage.ejected);
          if (stage.files_failed) {
            notifyError(
              `${title} — ${stage.files_failed} files failed. Check the card before removing it.`,
            );
          } else {
            notifySuccess(
              `${title} — ${stage.files_transferred} files imported. Backups continue in Activity.`,
            );
          }
        });
        const background = localFinished;
        if (!localFinished) {
          advance();
          active.onLocalComplete(summary.ejected);
        }
        active.onSummary(summary);
        const stageErrs = summary.stage_errors ?? 0;
        if (summary.cancelled) {
          notifyInfo(
            background
              ? `${title} — backup cancelled. Imported files are still in the library.`
              : `${title} — import cancelled (${summary.import.files_moved} transferred before cancellation).`,
          );
        } else if (summary.import.files_failed > 0) {
          notifyError(
            `${title} — ${summary.import.files_failed} file(s) failed and remain on the card.`,
          );
        } else if (stageErrs) {
          notifyError(
            `${title} — ${stageErrs} post-import issue(s) need attention. See Activity for details.`,
          );
        } else {
          notifySuccess(
            background
              ? `${title} — backups finished.`
              : `${title} — imported ${summary.import.files_moved} files in ${formatDuration(summary.import.duration_ms)}`,
          );
        }
        void useSyncStore.getState().refreshJobs();
      } catch (err) {
        if (String(err) === 'Import cancelled.') notifyInfo(`${title} — import cancelled.`);
        else
          notifyError(err, localFinished ? `${title} — backup failed` : `${title} — import failed`);
      } finally {
        // Native preflight failures and cancellations must not stall the queue.
        advance();
      }
    };
    void run();
  }, [active]);

  return { items, active, submit, remove, pinning };
}
