import React, { useCallback, useEffect, useId, useRef } from 'react';
import { X } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { TOAST_ERROR_MS, TOAST_MS, useFeedback, type Toast } from '../store/feedback';

const ToastItem: React.FC<{ toast: Toast }> = ({ toast }) => {
  const dismiss = useFeedback((s) => s.dismiss);
  const hovered = useRef(false);
  const focused = useRef(false);
  const timerRef = useRef<number | undefined>(undefined);
  const deadlineRef = useRef(0);
  const remainingRef = useRef(toast.tone === 'error' ? TOAST_ERROR_MS : TOAST_MS);
  const arm = useCallback(
    (ms: number) => {
      window.clearTimeout(timerRef.current);
      remainingRef.current = ms;
      deadlineRef.current = Date.now() + ms;
      timerRef.current = window.setTimeout(() => dismiss(toast.id), ms);
    },
    [dismiss, toast.id],
  );
  const pause = useCallback(() => {
    window.clearTimeout(timerRef.current);
    remainingRef.current = Math.max(0, deadlineRef.current - Date.now());
  }, []);
  const maybeResume = useCallback(() => {
    if (!hovered.current && !focused.current) arm(remainingRef.current);
  }, [arm]);
  useEffect(() => {
    arm(toast.tone === 'error' ? TOAST_ERROR_MS : TOAST_MS);
    return () => window.clearTimeout(timerRef.current);
  }, [toast.id, toast.tone, arm]);
  return (
    <div
      className={`toast toast-${toast.tone}`}
      role={toast.tone === 'error' ? 'alert' : 'status'}
      onMouseEnter={() => {
        hovered.current = true;
        pause();
      }}
      onMouseLeave={() => {
        hovered.current = false;
        maybeResume();
      }}
      onFocus={() => {
        focused.current = true;
        pause();
      }}
      onBlur={() => {
        focused.current = false;
        maybeResume();
      }}
    >
      <span className="toast-text">{toast.message}</span>
      <button
        type="button"
        className="icon-button toast-close"
        aria-label="Dismiss"
        onClick={() => dismiss(toast.id)}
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

export const StatusBanner: React.FC = () => {
  const latest = useFeedback((s) => s.toasts[s.toasts.length - 1]);
  const dismiss = useFeedback((s) => s.dismiss);
  const dismissedUpTo = useRef(0);
  const visible = latest && latest.id > dismissedUpTo.current ? latest : null;
  const dismissLatest = useCallback(() => {
    if (visible) {
      dismissedUpTo.current = visible.id;
      dismiss(visible.id);
    }
  }, [visible, dismiss]);
  // Same hover/focus pause-with-remaining as ToastItem: the banner must not
  // expire (unmounting a focused close button) while interacted with.
  const hovered = useRef(false);
  const focused = useRef(false);
  const timerRef = useRef<number | undefined>(undefined);
  const deadlineRef = useRef(0);
  const remainingRef = useRef(TOAST_MS);
  const armBanner = useCallback(
    (ms: number) => {
      window.clearTimeout(timerRef.current);
      remainingRef.current = ms;
      deadlineRef.current = Date.now() + ms;
      timerRef.current = window.setTimeout(dismissLatest, ms);
    },
    [dismissLatest],
  );
  const pauseBanner = useCallback(() => {
    window.clearTimeout(timerRef.current);
    remainingRef.current = Math.max(0, deadlineRef.current - Date.now());
  }, []);
  const maybeResumeBanner = useCallback(() => {
    if (!hovered.current && !focused.current) armBanner(remainingRef.current);
  }, [armBanner]);
  const visibleId = visible?.id;
  const visibleTone = visible?.tone;
  useEffect(() => {
    if (!visibleId) return;
    armBanner(visibleTone === 'error' ? TOAST_ERROR_MS : TOAST_MS);
    return () => window.clearTimeout(timerRef.current);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [visibleId, visibleTone]);
  return (
    <div className="status-banner-slot">
      {visible && (
        <div
          key={visible.id}
          className={`status-banner status-${visible.tone}`}
          title={visible.message}
          onMouseEnter={() => {
            hovered.current = true;
            pauseBanner();
          }}
          onMouseLeave={() => {
            hovered.current = false;
            maybeResumeBanner();
          }}
          onFocus={() => {
            focused.current = true;
            pauseBanner();
          }}
          onBlur={() => {
            focused.current = false;
            maybeResumeBanner();
          }}
        >
          <span className="status-banner-text">{visible.message}</span>
          <button type="button" className="status-banner-close" aria-label="Dismiss" onClick={dismissLatest}>
            <X size={12} />
          </button>
        </div>
      )}
    </div>
  );
};
