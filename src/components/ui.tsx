import React from 'react';
import { formatRelativeAge } from '../lib/tauri';

export const ViewHeader: React.FC<{
  title: string;
  subtitle?: string;
  actions?: React.ReactNode;
}> = ({ title, subtitle, actions }) => (
  <div className="view-header">
    <div>
      <h2>{title}</h2>
      {subtitle && <div className="view-subtitle">{subtitle}</div>}
    </div>
    {actions && <div className="view-actions">{actions}</div>}
  </div>
);

export const SectionTitle: React.FC<{ children: React.ReactNode }> = ({ children }) => (
  <div className="section-title">{children}</div>
);

export type BadgeTone = 'muted' | 'warn' | 'ok' | 'danger' | 'info';

export const Badge: React.FC<{ children: React.ReactNode; tone?: BadgeTone; title?: string }> = ({
  children,
  tone = 'muted',
  title,
}) => {
  const toneClass =
    tone === 'warn'
      ? 'badge-warn'
      : tone === 'ok'
        ? 'badge-ok'
        : tone === 'danger'
          ? 'badge-danger'
          : tone === 'info'
            ? 'badge-info'
            : '';
  return (
    <span className={`badge ${toneClass}`.trim()} title={title}>
      {children}
    </span>
  );
};

export const FreshnessBadge: React.FC<{
  lastSyncAt: string | null | undefined;
  lastVerifyAt?: string | null;
  lastStatus: string;
  staleAfterDays: number;
}> = ({ lastSyncAt, lastVerifyAt, lastStatus, staleAfterDays }) => {
  // Views are memo keep-mounted (display:none): without a tick, relative-age
  // labels computed from Date.now() freeze forever in a long-lived tray
  // session. Recompute every minute (skipped while the document is hidden).
  const [, setTick] = React.useState(0);
  React.useEffect(() => {
    const t = window.setInterval(() => {
      if (!document.hidden) setTick((n) => n + 1);
    }, 60_000);
    return () => window.clearInterval(t);
  }, []);
  // Age/staleness base = the NEWER of sync/verify: a just-run Check on a
  // never-synced profile must not read "Never synced"/"Stale" forever.
  // Finite candidates only (like Sidebar): an unparseable timestamp must
  // not poison the comparison via NaN, and when NEITHER parses the profile
  // reads plain "Never synced" without echoing the raw string.
  const syncMs = lastSyncAt ? Date.parse(lastSyncAt) : Number.NaN;
  const verifyMs = lastVerifyAt ? Date.parse(lastVerifyAt) : Number.NaN;
  const verifyNewer =
    Number.isFinite(verifyMs) && (!Number.isFinite(syncMs) || verifyMs > syncMs);
  const baseIso = verifyNewer
    ? lastVerifyAt
    : Number.isFinite(syncMs)
      ? lastSyncAt
      : Number.isFinite(verifyMs)
        ? lastVerifyAt
        : null;
  const age = formatRelativeAge(baseIso);
  const ageLabel = verifyNewer ? `Checked ${age.label}` : age.label;
  if (lastStatus === 'failed') {
    return <Badge tone="danger">Failed · {ageLabel}</Badge>;
  }
  if (lastStatus === 'needs_review') {
    return <Badge tone="warn">Review needed · {ageLabel}</Badge>;
  }
  if (lastStatus === 'partial') {
    return <Badge tone="warn">Partial · {ageLabel}</Badge>;
  }
  if (age.days === null) {
    return <Badge tone="warn">Never synced</Badge>;
  }
  if (age.days >= staleAfterDays) {
    return <Badge tone="warn">Stale · {ageLabel}</Badge>;
  }
  if (lastStatus === 'behind') {
    return <Badge tone="info">Changes pending · {ageLabel}</Badge>;
  }
  return <Badge tone="ok">Up to date · {ageLabel}</Badge>;
};

export const ToggleRow: React.FC<{
  label: string;
  description?: string;
  checked: boolean;
  disabled?: boolean;
  onChange: (next: boolean) => void;
}> = ({ label, description, checked, disabled = false, onChange }) => (
  <label className={`toggle-row${disabled ? ' is-disabled' : ''}`} aria-disabled={disabled || undefined}>
    <span>
      {label}
      {description && <div className="toggle-description">{description}</div>}
    </span>
    <input
      className="toggle-switch"
      type="checkbox"
      checked={checked}
      disabled={disabled}
      onChange={(e) => onChange(e.target.checked)}
    />
  </label>
);

export function SegmentedControl<T extends string>({
  value,
  options,
  disabled = false,
  onChange,
}: {
  value: T;
  options: ReadonlyArray<readonly [T, string]>;
  disabled?: boolean;
  onChange: (next: T) => void;
}) {
  return (
    <div className="segmented-control">
      {options.map(([key, label]) => (
        <button
          key={key}
          type="button"
          className="button"
          disabled={disabled}
          aria-pressed={value === key}
          onClick={() => onChange(key)}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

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

export const EmptyState: React.FC<{
  icon?: React.ReactNode;
  title: string;
  description?: string;
  actions?: React.ReactNode;
}> = ({ icon, title, description, actions }) => (
  <div className="empty-state">
    {icon}
    <div className="empty-state-title">{title}</div>
    {description && <div className="empty-state-description">{description}</div>}
    {actions && <div className="empty-actions">{actions}</div>}
  </div>
);
