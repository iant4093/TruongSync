import React, { useCallback, useEffect, useId, useRef } from 'react';
import { X } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { useFeedback, type Toast } from '../store/feedback';

// Expiry/pause is owned by the feedback store (single authority shared by
// the toast stack and the status banner): components only report
// hover/focus transitions, balanced on unmount.

// Dismissing the FOCUSED close button unmounts it and drops focus to
// <body>: move focus to the next Dismiss button in DOM order (or the
// previous one) BEFORE dismissing so keyboard/AT users keep their place.
function focusDismissSuccessor(current: HTMLButtonElement) {
  if (document.activeElement !== current) return;
  const all = Array.from(
    document.querySelectorAll<HTMLButtonElement>('.toast-close, .status-banner-close'),
  );
  const idx = all.indexOf(current);
  if (idx < 0) return;
  const target = all[idx + 1] ?? all[idx - 1];
  target?.focus();
}
const ToastItem: React.FC<{ toast: Toast }> = ({ toast }) => {
  const dismiss = useFeedback((s) => s.dismiss);
  const setToastPaused = useFeedback((s) => s.setToastPaused);
  const hovered = useRef(false);
  const focused = useRef(false);
  useEffect(
    () => () => {
      if (hovered.current) setToastPaused(toast.id, false);
      if (focused.current) setToastPaused(toast.id, false);
    },
    [toast.id, setToastPaused],
  );
  return (
    <div
      className={`toast toast-${toast.tone}`}
      role={toast.tone === 'error' ? 'alert' : 'status'}
      onMouseEnter={() => {
        hovered.current = true;
        setToastPaused(toast.id, true);
      }}
      onMouseLeave={() => {
        hovered.current = false;
        setToastPaused(toast.id, false);
      }}
      onFocus={() => {
        focused.current = true;
        setToastPaused(toast.id, true);
      }}
      onBlur={() => {
        focused.current = false;
        setToastPaused(toast.id, false);
      }}
    >
      <span className="toast-text">{toast.message}</span>
      <button
        type="button"
        className="icon-button toast-close"
        aria-label={`Dismiss: ${toast.message}`}
        onClick={(e) => {
          focusDismissSuccessor(e.currentTarget);
          dismiss(toast.id);
        }}
      >
        <X size={14} />
      </button>
    </div>
  );
};

const ConfirmDialog: React.FC = () => {
  const request = useFeedback((s) => s.confirm);
  const answer = useFeedback((s) => s.answer);
  const titleId = useId();
  const descId = useId();
  const cancelRef = useRef<HTMLButtonElement>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (!request) return;
    const prevFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const layer = pushEscapeLayer();
    cancelRef.current?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        answer(false);
      } else if (event.key === 'Tab') {
        // Trap Tab whenever the confirm is present (even if another layer
        // sits above): aria-modal focus must never escape behind it. Only
        // Escape handling stays top-layer-gated.
        const focusables = [cancelRef.current, confirmRef.current].filter(
          (el): el is HTMLButtonElement => Boolean(el),
        );
        if (focusables.length === 0) return;
        event.preventDefault();
        const idx = focusables.indexOf(document.activeElement as HTMLButtonElement);
        const nextIdx = event.shiftKey
          ? (idx <= 0 ? focusables.length - 1 : idx - 1)
          : (idx + 1) % focusables.length;
        focusables[nextIdx].focus();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
      prevFocused?.focus();
    };
  }, [request, answer]);

  if (!request) return null;
  return (
    <div className="modal-backdrop" onClick={() => answer(false)}>
      <div
        className="panel confirm-dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby={titleId}
        aria-describedby={request.message ? descId : undefined}
        onClick={(e) => e.stopPropagation()}
      >
        <h3 id={titleId}>{request.title}</h3>
        {request.message && <p id={descId}>{request.message}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" onClick={() => answer(false)}>
            Cancel
          </button>
          <button
            type="button"
            ref={confirmRef}
            className="button button-primary"
            onClick={() => answer(true)}
          >
            {request.confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
};

export const FeedbackHost: React.FC = () => {
  const toasts = useFeedback((s) => s.toasts);
  return (
    <>
      <div className="toast-stack">
        {toasts.map((t) => (
          <ToastItem key={t.id} toast={t} />
        ))}
      </div>
      <ConfirmDialog />
    </>
  );
};

const BannerItem: React.FC<{ toast: Toast; onDismiss: (id: number) => void }> = ({
  toast,
  onDismiss,
}) => {
  const setToastPaused = useFeedback((s) => s.setToastPaused);
  const hovered = useRef(false);
  const focused = useRef(false);
  useEffect(
    () => () => {
      if (hovered.current) setToastPaused(toast.id, false);
      if (focused.current) setToastPaused(toast.id, false);
    },
    [toast.id, setToastPaused],
  );
  return (
    <div
      className={`status-banner status-${toast.tone}`}
      title={toast.message}
      onMouseEnter={() => {
        hovered.current = true;
        setToastPaused(toast.id, true);
      }}
      onMouseLeave={() => {
        hovered.current = false;
        setToastPaused(toast.id, false);
      }}
      onFocus={() => {
        focused.current = true;
        setToastPaused(toast.id, true);
      }}
      onBlur={() => {
        focused.current = false;
        setToastPaused(toast.id, false);
      }}
    >
      <span className="status-banner-text">{toast.message}</span>
      <button
        type="button"
        className="status-banner-close"
        aria-label={`Dismiss: ${toast.message}`}
        onClick={(e) => {
          focusDismissSuccessor(e.currentTarget);
          onDismiss(toast.id);
        }}
      >
        <X size={12} />
      </button>
    </div>
  );
};

export const StatusBanner: React.FC = () => {
  const latest = useFeedback((s) => s.toasts[s.toasts.length - 1]);
  const dismiss = useFeedback((s) => s.dismiss);
  const dismissedUpTo = useRef(0);
  const visible = latest && latest.id > dismissedUpTo.current ? latest : null;
  const dismissLatest = useCallback(
    (id: number) => {
      dismissedUpTo.current = id;
      dismiss(id);
    },
    [dismiss],
  );
  return (
    <div className="status-banner-slot">
      {visible && <BannerItem key={visible.id} toast={visible} onDismiss={dismissLatest} />}
    </div>
  );
};
