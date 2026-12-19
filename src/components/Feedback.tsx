// Toast stack, sidebar status banner and confirm dialog. Mount <FeedbackHost /> once per window.
// Apps keep this at src/components/Feedback.tsx and import from '../lib/escapeStack' and
// '../store/feedback', '../lib/clipboard' and '../lib/motion'.
import React, { useCallback, useEffect, useId, useRef } from 'react';
import { Check, Copy, X } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { TOAST_ERROR_MS, TOAST_MS, useFeedback, type Toast } from '../store/feedback';
import { copyText } from '../lib/clipboard';
import { useDoneFlash, useLeaving } from '../lib/motion';

const runUndo = (undo: Toast['undo']) => {
  void Promise.resolve(undo?.()).catch(() => {});
};

/** Copies an error's text, so it can be pasted into a bug report. */
const CopyMessage: React.FC<{ text: string; variant: 'toast' | 'banner' }> = ({
  text,
  variant,
}) => {
  const [copied, flashCopied] = useDoneFlash();
  const copy = () => {
    void copyText(text).then((ok) => {
      if (ok) flashCopied();
    });
  };
  if (variant === 'banner') {
    return (
      <button
        type="button"
        className="status-banner-close status-banner-copy"
        aria-label={copied ? 'Copied' : 'Copy message'}
        onClick={copy}
      >
        {copied ? <Check size={12} className="is-done" /> : <Copy size={12} />}
      </button>
    );
  }
  return (
    <button type="button" className="button toast-undo toast-copy" onClick={copy}>
      {copied ? 'Copied' : 'Copy'}
    </button>
  );
};

const ToastItem: React.FC<{ toast: Toast; leaving?: boolean }> = ({ toast, leaving = false }) => {
  const dismiss = useFeedback((s) => s.dismiss);
  const hovered = useRef(false);
  useEffect(() => {
    if (leaving) return;
    let timer: number;
    const arm = () => {
      timer = window.setTimeout(
        () => {
          // Keep it while the pointer is over it, then give a short grace period.
          if (hovered.current) arm();
          else dismiss(toast.id);
        },
        toast.tone === 'error' ? TOAST_ERROR_MS : TOAST_MS,
      );
    };
    arm();
    return () => window.clearTimeout(timer);
  }, [toast.id, toast.tone, dismiss, leaving]);
  return (
    <div
      className={`toast toast-${toast.tone}${leaving ? ' is-leaving' : ''}`}
      role={toast.tone === 'error' ? 'alert' : 'status'}
      onMouseEnter={() => {
        hovered.current = true;
      }}
      onMouseLeave={() => {
        hovered.current = false;
      }}
    >
      <span className="toast-text">{toast.message}</span>
      {toast.undo && (
        <button
          type="button"
          className="button toast-undo"
          onClick={() => {
            const undo = toast.undo;
            dismiss(toast.id);
            runUndo(undo);
          }}
        >
          Undo
        </button>
      )}
      {toast.tone === 'error' && <CopyMessage text={toast.message} variant="toast" />}
      <button
        type="button"
        className="icon-button toast-close"
        aria-label="Dismiss message"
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
  const messageId = useId();
  const cancelRef = useRef<HTMLButtonElement>(null);
  const confirmRef = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (!request) return;
    const previous = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const layer = pushEscapeLayer();
    cancelRef.current?.focus();
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        event.stopImmediatePropagation();
        answer(false);
      } else if (event.key === 'Tab') {
        // Keep focus on the two buttons while the question is open.
        const buttons = [cancelRef.current, confirmRef.current].filter(
          (el): el is HTMLButtonElement => el !== null,
        );
        if (buttons.length === 0) return;
        event.preventDefault();
        const index = buttons.indexOf(document.activeElement as HTMLButtonElement);
        const next = event.shiftKey
          ? index <= 0
            ? buttons.length - 1
            : index - 1
          : (index + 1) % buttons.length;
        buttons[next].focus();
      }
    };
    document.addEventListener('keydown', onKey, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      popEscapeLayer(layer);
      if (previous?.isConnected) previous.focus();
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
        aria-describedby={request.message ? messageId : undefined}
        onClick={(e) => e.stopPropagation()}
      >
        <h3 id={titleId}>{request.title}</h3>
        {request.message && <p id={messageId}>{request.message}</p>}
        <div className="confirm-actions">
          <button type="button" ref={cancelRef} className="button" onClick={() => answer(false)}>
            Cancel
          </button>
          <button
            type="button"
            ref={confirmRef}
            className={`button ${request.tone === 'primary' ? 'button-primary' : 'button-danger'}`}
            onClick={() => answer(true)}
          >
            {request.confirmLabel}
          </button>
        </div>
      </div>
    </div>
  );
};

/** Set floatingToasts={false} where the sidebar's <StatusBanner /> is on screen. */
export const FeedbackHost: React.FC<{ floatingToasts?: boolean }> = ({ floatingToasts = true }) => {
  const toasts = useFeedback((s) => s.toasts);
  const shown = useLeaving(toasts, (t) => t.id);
  return (
    <>
      {floatingToasts && (
        <div className="toast-stack" aria-live="polite">
          {shown.map(({ item: t, leaving }) => (
            <ToastItem key={t.id} toast={t} leaving={leaving} />
          ))}
        </div>
      )}
      <ConfirmDialog />
    </>
  );
};

/** Plain confirmations ("Saved") leave quickly. */
const STATUS_MS = 2500;

/**
 * A quiet one-line status at the bottom of the sidebar. Only the newest message shows; it
 * fades on its own (errors and messages with Undo stay a little longer).
 */
export const StatusBanner: React.FC = () => {
  const newest = useFeedback((s) => s.toasts[s.toasts.length - 1]);
  // The last message slides out after it is dismissed; a newer one replaces it at once.
  const presence = useLeaving(newest ? [newest] : [], (t) => t.id);
  const shown = presence.find((p) => !p.leaving) ?? presence[0];
  const latest = shown?.item;
  const leaving = shown?.leaving ?? false;
  const clearAll = useCallback(() => {
    const { toasts, dismiss } = useFeedback.getState();
    for (const t of toasts) dismiss(t.id);
  }, []);
  useEffect(() => {
    if (!latest || leaving) return;
    const timer = window.setTimeout(
      clearAll,
      latest.tone === 'error' ? TOAST_ERROR_MS : latest.undo ? TOAST_MS : STATUS_MS,
    );
    return () => window.clearTimeout(timer);
  }, [latest, leaving, clearAll]);
  return (
    <div className="status-banner-slot" aria-live="polite">
      {latest && (
        <div
          key={latest.id}
          className={`status-banner status-${latest.tone}${leaving ? ' is-leaving' : ''}`}
          role={latest.tone === 'error' ? 'alert' : 'status'}
          title={latest.message}
        >
          <span className="status-banner-text">{latest.message}</span>
          {latest.undo && (
            <button
              type="button"
              className="status-banner-undo"
              onClick={() => {
                const undo = latest.undo;
                clearAll();
                runUndo(undo);
              }}
            >
              Undo
            </button>
          )}
          {latest.tone === 'error' && <CopyMessage text={latest.message} variant="banner" />}
          <button
            type="button"
            className="status-banner-close"
            aria-label="Dismiss message"
            onClick={clearAll}
          >
            <X size={12} />
          </button>
        </div>
      )}
    </div>
  );
};
