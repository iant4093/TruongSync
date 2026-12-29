import React, { useEffect, useState } from 'react';
import { Activity, RefreshCw, X } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../../lib/escapeStack';
import { formatBytes, formatDateTime } from '../../lib/format';
import { api, formatRelativeAge } from '../../lib/tauri';
import { useLeaving } from '../../lib/motion';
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
      return 'Drive Restore';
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
    default:
      return status;
  }
}

export const ActivityView: React.FC = () => {
  const jobs = useSyncStore((s) => s.jobs);
  const activeJobs = useSyncStore((s) => s.activeJobs);
  const activeJobList = Object.values(activeJobs);
  const shownJobs = useLeaving(activeJobList, (j) => j.job_id);
  const refreshJobs = useSyncStore((s) => s.refreshJobs);
  const inspectorJobId = useSyncStore((s) => s.inspectorJobId);
  const setInspectorJobId = useSyncStore((s) => s.setInspectorJobId);

  const [filter, setFilter] = useState<'all' | 'pipeline' | 'geotag' | 'cloud' | 'external'>('all');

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
        actions={
          <button type="button" className="button" onClick={() => void refreshJobs()}>
            <RefreshCw size={14} /> Refresh
          </button>
        }
      />

      {shownJobs.map(({ item: prog, leaving }) => {
        const title = jobs.find((job) => job.id === prog.job_id)?.title;
        const isIndeterminate = prog.files_total === 0 && prog.bytes_total === 0;
        const pct =
          prog.bytes_total > 0
            ? Math.min(100, (prog.bytes_done / prog.bytes_total) * 100)
            : prog.files_total > 0
              ? Math.min(100, (prog.files_done / prog.files_total) * 100)
              : 0;
        const sdDoneInPipeline = prog.job_kind === 'pipeline' && prog.stage !== 'import';
        return (
          <div
            key={prog.job_id}
            className={`card row-enter${leaving ? ' is-leaving' : ''}`}
            style={{ marginBottom: 16 }}
          >
            <div className="card-body stack">
              {title && shownJobs.length > 1 && <strong>{title}</strong>}
              <div className="row-between">
                <div className="row-wrap">
                  {sdDoneInPipeline && <Badge>✓ Imported</Badge>}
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
                    ? 'In progress…'
                    : `${prog.files_done} / ${prog.files_total} files${
                        prog.bytes_total > 0
                          ? ` · ${formatBytes(prog.bytes_done)} / ${formatBytes(prog.bytes_total)}`
                          : ''
                      }`}
                </span>
                <button
                  type="button"
                  className="button button-danger"
                  aria-label={title ? `Cancel ${title}` : undefined}
                  onClick={() => void api.cancelActiveJob(prog.job_id)}
                >
                  Cancel Job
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
        <span className="muted tabular">{filtered.length} run(s)</span>
      </div>

      {filtered.length === 0 ? (
        <EmptyState icon={<Activity size={26} strokeWidth={1.4} />} title="No activity yet" />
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
                role="button"
                tabIndex={0}
                data-context-job-id={j.id}
                data-context-job-title={j.title}
                className="folder-row"
                style={{
                  cursor: 'pointer',
                  background: inspectorJobId === j.id ? '#2b2b2b' : undefined,
                }}
                onClick={() => setInspectorJobId(j.id)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault();
                    setInspectorJobId(j.id);
                  }
                }}
              >
                <div className="stack" style={{ gap: 3 }}>
                  <div className="row-wrap">
                    <strong>{j.title}</strong>
                    <Badge tone={tone}>{jobStatusLabel(j.status)}</Badge>
                    <Badge>{jobKindLabel(j.kind)}</Badge>
                  </div>
                  <div className="muted tabular">
                    {formatRelativeAge(j.started_at).label} · {j.files_done} done
                    {j.files_skipped > 0 ? ` · ${j.files_skipped} skipped` : ''}
                    {j.files_failed > 0 ? ` · ${j.files_failed} failed` : ''}
                    {j.bytes_done > 0 ? ` · ${formatBytes(j.bytes_done)}` : ''}
                  </div>
                </div>
                <span className="muted">Details →</span>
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
  return formatDateTime(ms);
}

export const JobInspectorDrawer: React.FC = () => {
  const activeNav = useSyncStore((s) => s.activeNav);
  const jobs = useSyncStore((s) => s.jobs);
  const inspectorJobId = useSyncStore((s) => s.inspectorJobId);
  const setInspectorJobId = useSyncStore((s) => s.setInspectorJobId);
  const [items, setItems] = useState<JobItemRecord[]>([]);

  const selectedJob =
    activeNav === 'activity' ? (jobs.find((j) => j.id === inspectorJobId) ?? null) : null;
  const isOpen = Boolean(selectedJob);

  useEffect(() => {
    setItems([]);
  }, [inspectorJobId]);

  useEffect(() => {
    if (!inspectorJobId) {
      setItems([]);
      return;
    }
    let cancelled = false;
    void api
      .listJobItems(inspectorJobId, 300)
      .then((res) => {
        if (!cancelled) setItems(res);
      })
      .catch(() => {
        if (!cancelled) setItems([]);
      });
    return () => {
      cancelled = true;
    };
  }, [inspectorJobId, selectedJob?.status, selectedJob?.files_done, selectedJob?.files_failed]);

  useEffect(() => {
    if (!isOpen) return;
    const layer = pushEscapeLayer();
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        setInspectorJobId(null);
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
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
        className="panel run-details-modal"
        role="dialog"
        aria-modal="true"
        aria-label="Run Details"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="run-details-header">
          <span>Run Details</span>
          <button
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
            <div>
              Files: {selectedJob.files_done} done / {selectedJob.files_skipped} skipped /{' '}
              {selectedJob.files_failed} failed
            </div>
            {selectedJob.bytes_done > 0 && (
              <div>Transferred: {formatBytes(selectedJob.bytes_done)}</div>
            )}
          </div>
          {selectedJob.error_message && (
            <div className="error-banner" style={{ marginBottom: 0 }}>
              {selectedJob.error_message}
            </div>
          )}
          {items.length > 0 && (
            <div>
              <SectionTitle>File Log ({items.length})</SectionTitle>
              <div className="stack">
                {items.map((it) => (
                  <div key={it.id} className="panel" style={{ padding: 8, fontSize: 11 }}>
                    <div className="row-between">
                      <Badge
                        tone={
                          it.status === 'failed' ? 'danger' : it.status === 'review' ? 'warn' : 'ok'
                        }
                      >
                        {it.status}
                      </Badge>
                      <span className="muted">{it.stage}</span>
                    </div>
                    <div className="mono" style={{ marginTop: 4, wordBreak: 'break-all' }}>
                      {it.source_path}
                    </div>
                    {it.message && (
                      <div
                        style={{
                          color: it.status === 'review' ? 'var(--warn-text)' : 'var(--danger-text)',
                          marginTop: 3,
                        }}
                      >
                        {it.message}
                      </div>
                    )}
                  </div>
                ))}
              </div>
            </div>
          )}
        </div>
      </div>
    </div>
  );
};
