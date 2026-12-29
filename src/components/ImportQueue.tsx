import { useEffect, useRef } from 'react';
import { X } from 'lucide-react';
import { formatBytes } from '../lib/format';
import { api } from '../lib/tauri';
import type { CardImport } from '../store/useImportQueue';
import { useSyncStore } from '../store/useSyncStore';
import { Badge, SectionTitle } from './ui';

interface Props {
  items: CardImport[];
  onRemove: (item: CardImport) => void;
}

export function ImportQueue({ items, onRemove }: Props) {
  const panel = useRef<HTMLElement>(null);
  const latest = items.at(-1);
  useEffect(() => {
    if (latest) panel.current?.scrollIntoView?.({ block: 'nearest' });
  }, [latest]);
  const progress = useSyncStore((s) =>
    Object.values(s.activeJobs).find(
      (j) => j.stage === 'import' || (j.job_kind === 'pipeline' && j.stage === 'geotag'),
    ),
  );
  if (!items.length) return null;
  const gps = progress?.stage === 'geotag';
  const byBytes = !gps && progress && progress.bytes_total > 0;
  const done = byBytes ? progress.bytes_done : (progress?.files_done ?? 0);
  const total = byBytes ? progress.bytes_total : (progress?.files_total ?? 0);
  return (
    <section ref={panel} aria-label="Import queue">
      <SectionTitle>
        Import Queue{items.length > 1 && ` · ${items.length - 1} waiting`}
      </SectionTitle>
      <div className="card">
        {items.map((item, index) => (
          <div key={item.request.scan_id} className="folder-row">
            <div className="stack" style={{ gap: 6 }}>
              <div className="row-wrap">
                <Badge>{index ? `Waiting · ${index}` : gps ? 'GPS Tagging' : 'Importing'}</Badge>
                <strong style={{ overflowWrap: 'anywhere' }}>{item.title}</strong>
                <span className="muted">
                  {item.label} · {item.request.is_move ? 'Move' : 'Copy'} · {item.fileCount} files
                </span>
              </div>
              {index === 0 && (
                <>
                  <div className={`upload-progress-bar ${total ? '' : 'is-indeterminate'}`}>
                    <div
                      style={{
                        width: total ? `${Math.min(100, (100 * done) / total)}%` : undefined,
                      }}
                    />
                  </div>
                  <div className="row-between muted tabular">
                    <span>{progress?.message ?? 'Checking the card…'}</span>
                    {byBytes && (
                      <span>
                        {formatBytes(done)} / {formatBytes(total)}
                        {progress.speed_bps > 0 && ` · ${formatBytes(progress.speed_bps)}/s`}
                      </span>
                    )}
                  </div>
                </>
              )}
            </div>
            {index > 0 ? (
              <button
                type="button"
                className="button"
                aria-label={`Remove ${item.title} from queue`}
                onClick={() => onRemove(item)}
              >
                <X size={13} /> Remove
              </button>
            ) : (
              progress && (
                <button
                  type="button"
                  className="button button-danger"
                  onClick={() => void api.cancelActiveJob(progress.job_id)}
                >
                  Cancel
                </button>
              )
            )}
          </div>
        ))}
      </div>
      <div className="muted" style={{ marginTop: 8 }}>
        {items.length > 1
          ? 'Keep queued cards connected. The next import starts automatically after local work finishes.'
          : 'Select another card below to prepare its import.'}
      </div>
    </section>
  );
}
