import React from 'react';
import { logError } from '../lib/appShell';
import { forgetLastPage } from '../lib/lastPage';

interface ErrorBoundaryState {
  error: Error | null;
  copied?: boolean;
}

/** Self-contained on purpose: the crash screen can't lean on code that may have crashed. */
function copyError(error: Error): Promise<boolean> {
  const text = [error.message || 'Unknown error', error.stack ?? ''].join('\n').trim();
  const fallback = () => {
    const area = document.createElement('textarea');
    area.value = text;
    area.style.position = 'fixed';
    area.style.opacity = '0';
    document.body.appendChild(area);
    area.select();
    let ok: boolean;
    try {
      ok = document.execCommand('copy');
    } catch {
      ok = false;
    }
    area.remove();
    return ok;
  };
  return navigator.clipboard
    ? navigator.clipboard.writeText(text).then(() => true, fallback)
    : Promise.resolve(fallback());
}

/** Shows a crash screen instead of a blank window when the UI throws while rendering. */
export class ErrorBoundary extends React.Component<
  { children: React.ReactNode },
  ErrorBoundaryState
> {
  state: ErrorBoundaryState = { error: null };

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error };
  }

  componentDidCatch(error: Error, info: React.ErrorInfo) {
    console.error('UI crashed', error, info.componentStack);
    logError('render', error);
    // Don't reopen on the page that crashed.
    forgetLastPage();
  }

  render() {
    const { error } = this.state;
    if (!error) return this.props.children;
    return (
      <div
        role="alert"
        style={{
          minHeight: '100vh',
          display: 'flex',
          alignItems: 'center',
          justifyContent: 'center',
          padding: 24,
          background: 'var(--surface-main, #15161b)',
          color: 'var(--text-primary, #f2f4f8)',
        }}
      >
        <div
          style={{
            maxWidth: 480,
            width: '100%',
            display: 'flex',
            flexDirection: 'column',
            gap: 12,
            padding: 20,
            borderRadius: 12,
            background: 'var(--surface-card, #1d1f26)',
            border: '1px solid var(--border, rgba(255, 255, 255, 0.08))',
          }}
        >
          <strong>Something went wrong</strong>
          <div
            className="selectable"
            style={{
              fontSize: 12,
              fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Consolas, monospace',
              color: 'var(--text-secondary, #a6acb8)',
              wordBreak: 'break-word',
            }}
          >
            {error.message || 'Unknown error'}
          </div>
          <div style={{ display: 'flex', gap: 8 }}>
            <button
              type="button"
              className="button button-primary"
              onClick={() => this.setState({ error: null, copied: false })}
            >
              Try Again
            </button>
            <button type="button" className="button" onClick={() => window.location.reload()}>
              Reload
            </button>
            <button
              type="button"
              className="button"
              onClick={() =>
                void copyError(error).then((ok) => {
                  if (ok) this.setState({ copied: true });
                })
              }
            >
              {this.state.copied ? 'Copied' : 'Copy error'}
            </button>
          </div>
        </div>
      </div>
    );
  }
}
