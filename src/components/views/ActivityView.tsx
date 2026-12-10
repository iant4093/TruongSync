import React, { useEffect, useState } from 'react';
import { Activity, RefreshCw, X } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { api, formatBytes, formatRelativeAge } from '../../lib/tauri';
import { notifyError } from '../../store/feedback';
import { useSyncStore } from '../../store/useSyncStore';
import type { JobItemRecord } from '../../types/api';
import { Badge, EmptyState, SectionTitle, SegmentedControl, ViewHeader } from '../ui';

function jobKindLabel(kind: string): string {
  switch (kind) {
    case 'pipeline':
      return 'SD Import';
    case 'geotag':
      return 'GPS Tagging';
    case 'cloud':
    case 'cloud_sync':
      return 'Google Drive';
    case 'cloud_restore':
      return 'Drive Restore';
    case 'external':
    case 'external_sync':
      return 'External Drive';
    case 'external_restore':
      return 'External Restore';
    default:
      return kind.replace(/_/g, ' ');
  }
}

function jobStatusLabel(status: string): string {
  switch (status) {
    case 'succeeded':
      return 'Completed';
    case 'partial':
      return 'Completed with issues';
    case 'failed':
      return 'Failed';
    case 'cancelled':
      return 'Cancelled';
    case 'running':
      return 'Running';
    case 'interrupted':
      return 'Interrupted';
    default:
      return status;
  }
}

export const ActivityView: React.FC = () => {
  const jobs = useSyncStore((s) => s.jobs);
  const activeJobs = useSyncStore((s) => s.activeJobs);
  const activeJobList = Object.values(activeJobs);
  const refreshJobs = useSyncStore((s) => s.refreshJobs);
  const inspectorJobId = useSyncStore((s) => s.inspectorJobId);
  const setInspectorJobId = useSyncStore((s) => s.setInspectorJobId);

  const [filter, setFilter] = useState<'all' | 'pipeline' | 'geotag' | 'cloud' | 'external'>('all');
  const [refreshing, setRefreshing] = useState(false);
  // 60s tick so relative ages ("5m ago") advance in a long-lived session.
  const [, setAgeTick] = useState(0);
  useEffect(() => {
    const t = window.setInterval(() => {
      if (!document.hidden) setAgeTick((n) => n + 1);
    }, 60_000);
    return () => window.clearInterval(t);
  }, []);
  const [cancellingIds, setCancellingIds] = useState<ReadonlySet<string>>(new Set());

  const handleRefresh = async () => {
    if (refreshing) return;
    setRefreshing(true);
    try {
      await refreshJobs();
    } finally {
      setRefreshing(false);
    }
  };

  const handleCancel = async (jobId: string) => {
    if (cancellingIds.has(jobId)) return;
    setCancellingIds((prev) => new Set(prev).add(jobId));
    try {
      const ok = await api.cancelActiveJob(jobId);
      if (!ok) {
        // No live token for this id (zombie row from a previous session, or
        // it just finished): refresh so a phantom "running" row clears
        // instead of persisting misleadingly for the whole session.
        await refreshJobs();
        notifyError(
          new Error('No matching running job could be cancelled (it may have just finished).'),
          'Cancel failed',
        );
      }
    } catch (err) {
      notifyError(err, 'Cancel failed');
    } finally {
      setCancellingIds((prev) => {
        const next = new Set(prev);
        next.delete(jobId);
        return next;
      });
    }
  };

  const filtered = jobs.filter((j) => {
    if (filter === 'all') return true;
    if (filter === 'cloud') return j.kind.startsWith('cloud');
    if (filter === 'external') return j.kind.startsWith('external');
    return j.kind === filter;
  });

  return (
    <div className="view-content">
      <ViewHeader
        title="Activity & History"
        subtitle="Live transfer progress and history of all your imports, GPS tagging runs, Google Drive syncs, and external drive backups."
        actions={
          <button type="button" className="button" disabled={refreshing} onClick={() => void handleRefresh()}>
            <RefreshCw size={14} /> {refreshing ? 'Refreshing…' : 'Refresh'}
          </button>
        }
      />

      {activeJobList.map((prog) => {
        const isIndeterminate = prog.files_total === 0 && prog.bytes_total === 0;
        const pct =
          prog.bytes_total > 0
            ? Math.min(100, (prog.bytes_done / prog.bytes_total) * 100)
            : prog.files_total > 0
              ? Math.min(100, (prog.files_done / prog.files_total) * 100)
              : 0;
        const sdDoneInPipeline = prog.job_kind === 'pipeline' && prog.stage !== 'import';
        return (
          <div key={prog.job_id} className="card" style={{ marginBottom: 16 }}>
            <div className="card-body stack">
              <div className="row-between">
                <div className="row-wrap">
                  {sdDoneInPipeline && <Badge tone="ok">✓ SD Import Complete</Badge>}
                  <Badge tone="info">{prog.stage.toUpperCase()}</Badge>
                  <strong>{prog.message}</strong>
                </div>
                <span className="mono muted tabular">
                  {prog.speed_bps > 0 ? `${formatBytes(prog.speed_bps)}/s` : ''}
                </span>
              </div>
              <div className={`upload-progress-bar ${isIndeterminate ? 'is-indeterminate' : ''}`}>
                <div style={{ width: isIndeterminate ? undefined : `${pct}%` }} />
              </div>
              <div className="row-between">
                <span className="muted tabular">
                  {isIndeterminate
                    ? 'Working…'
                    : `${prog.files_done} / ${prog.files_total} files${
                        prog.bytes_total > 0
                          ? ` · ${formatBytes(prog.bytes_done)} / ${formatBytes(prog.bytes_total)}`
                          : ''
                      }`}
                </span>
                <button
                  type="button"
                  className="button button-danger"
                  disabled={cancellingIds.has(prog.job_id)}
                  onClick={() => void handleCancel(prog.job_id)}
                >
                  {cancellingIds.has(prog.job_id) ? 'Cancelling…' : 'Cancel Job'}
                </button>
              </div>
            </div>
          </div>
        );
      })}

      <div className="row-between" style={{ marginBottom: 12 }}>
        <SegmentedControl
          value={filter}
          options={[
            ['all', 'All'],
            ['pipeline', 'Imports'],
            ['geotag', 'Geotag'],
            ['cloud', 'Cloud Sync'],
            ['external', 'External Backup'],
          ]}
          onChange={setFilter}
        />
        <span className="muted tabular">
          {filtered.length} run(s)
          {jobs.length >= 100 ? ' · showing newest 100' : ''}
        </span>
      </div>

      {filtered.length === 0 ? (
        <EmptyState
          icon={<Activity size={26} strokeWidth={1.4} />}
          title="No activity yet"
          description="Your completed imports, GPS tagging runs, Google Drive syncs, and external drive backups will show up here."
        />
      ) : (
        <div className="card">
          {filtered.map((j) => {
            const tone =
              j.status === 'succeeded'
                ? 'ok'
                : j.status === 'failed'
                  ? 'danger'
                  : j.status === 'running'
                    ? 'info'
                    : 'warn';
            return (
              <div
                key={j.id}
                data-context-job-id={j.id}
                data-context-job-title={j.title}
                className="folder-row"
                style={{
                  cursor: 'pointer',
                  background: inspectorJobId === j.id ? '#2b2b2b' : undefined,
                }}
                onClick={() => setInspectorJobId(j.id)}
              >
                <div className="stack" style={{ gap: 3 }}>
                  <div className="row-wrap">
                    <strong>{j.title}</strong>
                    <Badge tone={tone}>{jobStatusLabel(j.status)}</Badge>
                    <Badge>{jobKindLabel(j.kind)}</Badge>
                    {j.status === 'running' && !activeJobs[j.id] && (
                      <Badge tone="warn">No live progress</Badge>
                    )}
                  </div>
                  <div className="muted tabular">
                    {formatRelativeAge(j.started_at).label} ·{' '}
                    {j.status === 'running' && activeJobs[j.id]
                      ? activeJobs[j.id].files_done
                      : j.files_done}{' '}
                    done
                    {j.files_skipped > 0 ? ` · ${j.files_skipped} skipped` : ''}
                    {j.files_failed > 0 ? ` · ${j.files_failed} failed` : ''}
                    {j.bytes_done > 0 ? ` · ${formatBytes(j.bytes_done)}` : ''}
                  </div>
                </div>
                {j.status === 'running' && !activeJobs[j.id] && (
                  <button
                    type="button"
                    className="button button-danger"
                    disabled={cancellingIds.has(j.id)}
                    onClick={(e) => {
                      e.stopPropagation();
                      void handleCancel(j.id);
                    }}
                  >
                    {cancellingIds.has(j.id) ? 'Cancelling…' : 'Cancel'}
                  </button>
                )}
                <button
                  type="button"
                  className="button button-quiet"
                  onClick={(e) => {
                    e.stopPropagation();
                    setInspectorJobId(j.id);
                  }}
                >
                  Details →
                </button>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
};

function formatTimestamp(iso: string): string {
  const ms = Date.parse(iso);
  if (!Number.isFinite(ms)) return iso;
  return new Date(ms).toLocaleString();
}

export const JobInspectorDrawer: React.FC = () => {
  const activeNav = useSyncStore((s) => s.activeNav);
  const jobs = useSyncStore((s) => s.jobs);
  const activeJobs = useSyncStore((s) => s.activeJobs);
  const inspectorJobId = useSyncStore((s) => s.inspectorJobId);
  const setInspectorJobId = useSyncStore((s) => s.setInspectorJobId);
  const [items, setItems] = useState<JobItemRecord[]>([]);
  const [itemsFor, setItemsFor] = useState<string | null>(null);
  const itemsForRef = React.useRef<string | null>(null);
  React.useEffect(() => {
    itemsForRef.current = itemsFor;
  }, [itemsFor]);
  const closeRef = React.useRef<HTMLButtonElement>(null);
  const panelRef = React.useRef<HTMLDivElement>(null);
  const [itemsError, setItemsError] = useState<string | null>(null);
  const [itemsRetry, setItemsRetry] = useState(0);
  // Snapshot the job record when the inspector opens: the store keeps only
  // the newest 100 jobs, and falling out of that window must not make the
  // open drawer vanish (merge fresher list data when present).
  const [jobSnapshot, setJobSnapshot] = useState<
    (typeof jobs)[number] | null
  >(null);
  useEffect(() => {
    if (!inspectorJobId) {
      setJobSnapshot(null);
      return;
    }
    const found = jobs.find((j) => j.id === inspectorJobId);
    if (found) setJobSnapshot(found);
  }, [inspectorJobId, jobs]);

  const liveJob = jobs.find((j) => j.id === inspectorJobId) ?? null;
  const selectedJob =
    activeNav === 'activity'
      ? (liveJob ?? (jobSnapshot && jobSnapshot.id === inspectorJobId ? jobSnapshot : null))
      : null;
  const isOpen = Boolean(selectedJob);

  useEffect(() => {
    setItems([]);
    setItemsFor(null);
    setItemsError(null);
  }, [inspectorJobId]);

  useEffect(() => {
    if (!inspectorJobId) {
      setItems([]);
      setItemsFor(null);
      return;
    }
    let cancelled = false;
    let seq = 0;
    let pending = false;
    const forId = inspectorJobId;
    const load = () => {
      // Skip ticks while a previous poll is still in flight (overlapping
      // loads could resolve out of order and resurrect stale rows).
      if (pending) return;
      pending = true;
      const mySeq = ++seq;
      void api
        .listJobItems(forId, 300)
        .then((res) => {
          pending = false;
          if (!cancelled && mySeq === seq) {
            setItems(res);
            setItemsFor(forId);
            setItemsError(null);
          }
        })
        .catch((err) => {
          pending = false;
          if (cancelled || mySeq !== seq) return;
          if (itemsForRef.current === forId) {
            // Retain last-good rows on a transient poll error (the log is
            // still on screen); an error banner replaces them only when
            // nothing ever loaded for this job.
            setItemsError(null);
          } else {
            setItems([]);
            setItemsFor(forId);
            setItemsError(err instanceof Error ? err.message : String(err));
          }
        });
    };
    void load();
    // While running, intermediate stage-boundary failure items appear in the
    // DB before finish_job populates counts: poll-refresh the log.
    let interval: number | undefined;
    if (selectedJob?.status === 'running') {
      interval = window.setInterval(() => void load(), 3000);
    }
    return () => {
      cancelled = true;
      seq += 1;
      if (interval !== undefined) window.clearInterval(interval);
    };
  }, [inspectorJobId, itemsRetry, selectedJob?.status, selectedJob?.files_done, selectedJob?.files_failed]);

  const summaryNotes: string[] = React.useMemo(() => {
    if (!selectedJob?.summary_json) return [];
    try {
      const parsed = JSON.parse(selectedJob.summary_json) as { notes?: unknown };
      return Array.isArray(parsed.notes)
        ? parsed.notes.filter((n): n is string => typeof n === 'string')
        : [];
    } catch {
      return [];
    }
  }, [selectedJob?.summary_json]);

  // Focus management mirroring ConfirmDialog: save the previously focused
  // element, focus Close on open, trap Tab inside the drawer, restore on
  // cleanup — aria-modal must never let focus escape behind the drawer.
  useEffect(() => {
    if (!isOpen) return;
    const prevFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const layer = pushEscapeLayer();
    closeRef.current?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        setInspectorJobId(null);
      } else if (event.key === 'Tab') {
        const panel = panelRef.current;
        if (!panel) return;
        const focusables = Array.from(
          panel.querySelectorAll<HTMLElement>(
            'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])',
          ),
        );
        if (focusables.length === 0) return;
        event.preventDefault();
        const idx = focusables.indexOf(document.activeElement as HTMLElement);
        const nextIdx = event.shiftKey
          ? idx <= 0
            ? focusables.length - 1
            : idx - 1
          : (idx + 1) % focusables.length;
        focusables[nextIdx]?.focus();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
      prevFocused?.focus();
    };
  }, [isOpen, setInspectorJobId]);

  if (!selectedJob) return null;

  return (
    <div
      className="modal-backdrop"
      data-testid="run-details-backdrop"
      onClick={() => setInspectorJobId(null)}
    >
      <div
        ref={panelRef}
        className="panel run-details-modal"
        role="dialog"
        aria-modal="true"
        aria-label="Run Details"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="run-details-header">
          <span>Run Details</span>
          <button
            ref={closeRef}
            type="button"
            className="icon-button"
            aria-label="Close run details"
            onClick={() => setInspectorJobId(null)}
          >
            <X size={14} />
          </button>
        </div>
        <div className="run-details-body stack-md">
          <div>
            <h3 style={{ margin: '0 0 8px', fontSize: 16 }}>{selectedJob.title}</h3>
            <div className="row-wrap">
              <Badge
                tone={
                  selectedJob.status === 'succeeded'
                    ? 'ok'
                    : selectedJob.status === 'failed'
                      ? 'danger'
                      : 'warn'
                }
              >
                {jobStatusLabel(selectedJob.status)}
              </Badge>
              <Badge>{jobKindLabel(selectedJob.kind)}</Badge>
            </div>
          </div>
          <div className="stack muted tabular">
            <div>Started: {formatTimestamp(selectedJob.started_at)}</div>
            {selectedJob.finished_at && (
              <div>Finished: {formatTimestamp(selectedJob.finished_at)}</div>
            )}
            {(() => {
              // While running, DB counts are finish-time only (zeros): merge
              // live progress and suppress DB skipped/failed (not yet final).
              const liveProg =
                selectedJob.status === 'running' ? activeJobs[selectedJob.id] : undefined;
              const dispDone = liveProg?.files_done ?? selectedJob.files_done;
              const dispBytes = liveProg?.bytes_done ?? selectedJob.bytes_done;
              return (
                <>
                  <div>
                    {selectedJob.status === 'running'
                      ? `Files: ${dispDone} done (in progress)`
                      : `Files: ${selectedJob.files_done} done / ${selectedJob.files_skipped} skipped / ${selectedJob.files_failed} failed`}
                  </div>
                  {dispBytes > 0 && <div>Transferred: {formatBytes(dispBytes)}</div>}
                </>
              );
            })()}
          </div>
          {selectedJob.error_message && (
            <div className="error-banner" style={{ marginBottom: 0 }}>
              {selectedJob.error_message}
            </div>
          )}
          {summaryNotes.length > 0 && (
            <div className="stack muted" style={{ fontSize: 12 }}>
              {summaryNotes.map((n, i) => (
                <div key={i}>• {n}</div>
              ))}
            </div>
          )}
          {itemsFor !== selectedJob.id ? (
            <div className="muted">Loading file log…</div>
          ) : itemsError ? (
            <div className="error-banner" style={{ marginBottom: 0 }}>
              Failed to load file log: {itemsError}{' '}
              <button type="button" className="button" onClick={() => setItemsRetry((n) => n + 1)}>
                Retry
              </button>
            </div>
          ) : items.length > 0 ? (
            <div>
              <SectionTitle>
                File Log ({items.length}
                {items.length >= 300 ? ' — showing first 300 records' : ''}
                )
              </SectionTitle>
              <div className="stack">
                {items.map((it) => (
                  <div key={it.id} className="panel" style={{ padding: 8, fontSize: 11 }}>
                    <div className="row-between">
                      <Badge tone={it.status === 'failed' ? 'danger' : 'ok'}>{it.status}</Badge>
                      <span className="muted">{it.stage}</span>
                    </div>
                    <div className="mono" style={{ marginTop: 4, wordBreak: 'break-all' }}>
                      {it.source_path}
                    </div>
                    {it.message && (
                      <div style={{ color: 'var(--danger-text)', marginTop: 3 }}>{it.message}</div>
                    )}
                  </div>
                ))}
              </div>
            </div>
          ) : selectedJob.files_failed > 0 ? (
            <div className="muted">
              No per-file log was recorded for this run’s {selectedJob.files_failed} failure(s)
              (see the error above / Activity history).
            </div>
          ) : null}
        </div>
      </div>
    </div>
  );
};
