// TruongSync's own building blocks, beside the shared ones in ui.tsx.
import React from 'react';
import { formatRelativeAge } from '../lib/tauri';
import { Badge } from './ui';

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
