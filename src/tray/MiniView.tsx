// The mini view shown when the menu bar / tray icon is clicked (window label `tray-popover`,
// created by `tray_popover.rs`). Every app uses this frame so the mini views look the same; only
// the rows and buttons inside differ. Styles: `.mini-view*` in `styling/codex-dark/theme.css`.
import { useEffect, useRef } from 'react';
import type { MouseEvent, ReactNode } from 'react';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';

const isTauri = (): boolean => typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

export type MiniTone = 'ok' | 'warn' | 'danger' | 'info' | 'muted';

/** Hides the mini view (Escape, or after a button opened the main window). */
export function hideMiniView(): void {
  if (!isTauri()) return;
  void getCurrentWebviewWindow()
    .hide()
    .catch(() => {});
}

/**
 * Runs `onShow` each time the mini view is shown (and once on mount) and `onHide` when it hides,
 * so live updates (events, sockets, timers) run only while it is on screen and cost nothing
 * while hidden. Escape hides it.
 */
export function useMiniViewVisibility(onShow: () => void, onHide?: () => void): void {
  const show = useRef(onShow);
  const hide = useRef(onHide);
  show.current = onShow;
  hide.current = onHide;

  useEffect(() => {
    show.current();
    const onKey = (event: KeyboardEvent) => {
      if (event.key === 'Escape') hideMiniView();
    };
    document.addEventListener('keydown', onKey);
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    if (isTauri()) {
      void getCurrentWebviewWindow()
        .onFocusChanged(({ payload: focused }) => {
          if (focused) show.current();
          else hide.current?.();
        })
        .then((fn) => {
          if (cancelled) fn();
          else unlisten = fn;
        })
        .catch(() => {});
    }
    return () => {
      cancelled = true;
      unlisten?.();
      document.removeEventListener('keydown', onKey);
      hide.current?.();
    };
  }, []);
}

/** `onMouseEnter` for text that may be cut short: the whole of it shows on hover, only when it is. */
export function showCutText(event: MouseEvent<HTMLElement>): void {
  const el = event.currentTarget;
  const cut = el.scrollWidth > el.clientWidth || el.scrollHeight > el.clientHeight;
  el.title = cut ? (el.textContent ?? '') : '';
}

interface MiniViewProps {
  name: string;
  /** Path of the app icon in `public/`, e.g. `/app-icon.png`. */
  icon?: string;
  status?: { label: string; tone: MiniTone };
  /** Rows and details; scrolls when taller than the window. */
  children: ReactNode;
  /** The app's own quick actions, one or two rows of buttons. */
  actions?: ReactNode;
  /** Opens the main window; the mini view hides itself afterwards. */
  onOpen: () => Promise<unknown> | void;
  /** Quits through `quit.rs`: `invoke('request_quit')`, which asks first while something runs. */
  onQuit: () => Promise<unknown> | void;
  error?: string | null;
}

export function MiniView({
  name,
  icon,
  status,
  children,
  actions,
  onOpen,
  onQuit,
  error,
}: MiniViewProps) {
  return (
    <div className="app-window-frame mini-view">
      <div className="mini-view-header">
        <div className="row">
          {icon && <img src={icon} width={20} height={20} alt="" />}
          <strong className="mini-view-name">{name}</strong>
        </div>
        {status && <span className={`badge badge-${status.tone}`}>{status.label}</span>}
      </div>
      <div className="card mini-view-card">
        <div className="mini-view-body">
          {children}
          {error && (
            <div className="mini-view-error" role="alert" onMouseEnter={showCutText}>
              {error}
            </div>
          )}
        </div>
        <div className="mini-view-actions">
          {actions}
          <div className="mini-view-actions-row">
            <button
              type="button"
              className="button button-primary"
              aria-label={`Open ${name}`}
              onClick={() => {
                void Promise.resolve(onOpen()).then(hideMiniView, () => {});
              }}
            >
              <span>Open</span>
            </button>
            <button type="button" className="button" onClick={() => void onQuit()}>
              <span>Quit</span>
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

interface MiniRowProps {
  label: string;
  children: ReactNode;
  /** Follows the value and is never cut short, e.g. a job's result after its long title. */
  tail?: string;
  /** For a label that is a name of any length: it is cut short instead of the value. */
  longLabel?: boolean;
}

/** One label / value line. It stays on one line; what doesn't fit shows on hover. */
export function MiniRow({ label, children, tail, longLabel = false }: MiniRowProps) {
  return (
    <div className={`mini-view-row${longLabel ? ' has-long-label' : ''}`}>
      <span className="mini-view-label" onMouseEnter={showCutText}>
        {label}
      </span>
      <span className="mini-view-values">
        <span className="mini-view-value" onMouseEnter={showCutText}>
          {children}
        </span>
        {tail && <span className="mini-view-tail">{tail}</span>}
      </span>
    </div>
  );
}

/** A sentence instead of a label / value line; it may take two lines. */
export function MiniNote({ children }: { children: ReactNode }) {
  return <div className="mini-view-note">{children}</div>;
}

/** A row of fixed-size buttons inside `actions`. Put each label in a `<span>` so a long one is cut short. */
export function MiniActions({ children }: { children: ReactNode }) {
  return <div className="mini-view-actions-row">{children}</div>;
}
