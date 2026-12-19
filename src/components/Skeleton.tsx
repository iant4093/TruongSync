// Gray placeholder rows with a soft shimmer while a list loads (styling/codex-dark/motion.css).
// Apps keep this at src/components/Skeleton.tsx. Screen readers hear `label` instead.
import React from 'react';

export const SkeletonList: React.FC<{ rows?: number; label?: string; cards?: boolean }> = ({
  rows = 4,
  label = 'Loading',
  cards = false,
}) => (
  <div className="skeleton-list" role="status" aria-label={label}>
    {Array.from({ length: rows }, (_, i) => (
      <div
        key={i}
        className={`skeleton ${cards ? 'skeleton-card' : `skeleton-line${i % 3 === 2 ? ' is-short' : ''}`}`}
        aria-hidden="true"
      />
    ))}
  </div>
);
