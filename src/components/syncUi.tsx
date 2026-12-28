// TruongSync's own building blocks, beside the shared ones in ui.tsx.
import React from 'react';
import { formatRelativeAge } from '../lib/tauri';
import { formatBytes } from '../lib/format';
import type {
  DetectedVolume,
  ExternalProfile,
  CloudVerifyReport,
  ExternalVerifyReport,
} from '../types/api';
import { Badge } from './ui';

export function backupVolume(profile: ExternalProfile, volumes: DetectedVolume[]) {
  const id = profile.volume_uuid?.trim().toLowerCase();
  const label = profile.volume_label?.trim().toLowerCase();
  return volumes.find((v) =>
    id ? v.volume_uuid.toLowerCase() === id : label && v.label.toLowerCase() === label,
  );
}

const actionNames: Record<string, string> = {
  push: 'Copy to Drive',
  pull: 'Copy from Drive',
  upload: 'Upload',
  download: 'Download',
  backfill_replace: 'Update',
  duplicate_elsewhere: 'Duplicate',
  tombstone_restore: 'Restore',
  conflict: 'Conflict',
};

export function DifferenceTable({ report }: { report: CloudVerifyReport | ExternalVerifyReport }) {
  const [limit, setLimit] = React.useState(150);
  const transfers =
    'to_push' in report
      ? [...report.to_pull, ...report.to_push]
      : [
          ...(report.cross_path_duplicates ?? []),
          ...report.missing_on_local,
          ...report.missing_on_remote,
        ];
  const rows = [...report.conflicts, ...report.backfill_updates, ...transfers];
  if (!rows.length) return null;
  const total = Object.entries(report.list_totals ?? {}).reduce(
    (count, [key, n]) =>
      key === 'tombstoned_local' || key === 'duplicate_remote_paths' ? count : count + n,
    0,
  );
  return (
    <>
      <div className="data-table-wrap">
        <table className="data-table">
          <thead>
            <tr>
              <th>Action</th>
              <th>Path</th>
              <th>Size</th>
              <th>Notes</th>
            </tr>
          </thead>
          <tbody>
            {rows.slice(0, limit).map((d) => (
              <tr key={d.direction + ':' + d.rel_path}>
                <td>
                  <Badge
                    tone={
                      d.direction === 'conflict'
                        ? 'danger'
                        : d.direction === 'duplicate_elsewhere'
                          ? 'warn'
                          : 'info'
                    }
                  >
                    {actionNames[d.direction] ?? d.direction.replace(/_/g, ' ')}
                  </Badge>
                </td>
                <td className="mono">{d.rel_path}</td>
                <td className="mono tabular">{formatBytes(d.local_bytes ?? d.remote_bytes)}</td>
                <td className="muted">{d.note ?? '—'}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      {limit < rows.length && (
        <button type="button" className="button" onClick={() => setLimit((n) => n + 150)}>
          Show more
        </button>
      )}
      {total > rows.length && (
        <div className="muted">
          Showing {Math.min(limit, rows.length).toLocaleString()} of {total.toLocaleString()}{' '}
          differences. Large lists are limited per action. Run Check again after resolving them.
        </div>
      )}
    </>
  );
}

export const FreshnessBadge: React.FC<{
  lastSyncAt: string | null | undefined;
  lastStatus: string;
  staleAfterDays: number;
}> = ({ lastSyncAt, lastStatus, staleAfterDays }) => {
  const age = formatRelativeAge(lastSyncAt);
  if (lastStatus === 'failed') {
    return <Badge tone="danger">Failed · {age.label}</Badge>;
  }
  if (lastStatus === 'partial') {
    return <Badge tone="warn">Incomplete · {age.label}</Badge>;
  }
  if (lastStatus === 'needs_review') {
    return <Badge tone="warn">Review needed · {age.label}</Badge>;
  }
  if (age.days === null) {
    return <Badge tone="warn">Never synced</Badge>;
  }
  if (age.days >= staleAfterDays) {
    return <Badge tone="warn">Stale · {age.label}</Badge>;
  }
  if (lastStatus === 'behind') {
    return <Badge>Changes pending · {age.label}</Badge>;
  }
  return lastStatus === 'up_to_date' ? (
    <Badge>Up to date · {age.label}</Badge>
  ) : (
    <Badge>Last synced · {age.label}</Badge>
  );
};

export const EjectIcon: React.FC<{ size?: number }> = ({ size = 14 }) => (
  <svg
    width={size}
    height={size}
    viewBox="0 0 24 24"
    fill="none"
    stroke="currentColor"
    strokeWidth="2"
    strokeLinecap="round"
    strokeLinejoin="round"
    aria-hidden="true"
  >
    <path d="M5 14l7-8 7 8H5z" />
    <line x1="5" y1="19" x2="19" y2="19" />
  </svg>
);
