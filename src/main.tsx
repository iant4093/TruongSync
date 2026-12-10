import React from 'react';
import ReactDOM from 'react-dom/client';
import { App } from './App';
import { isTauri } from './lib/tauri';
import { isWindowsPlatform, WindowsCaptionButtons } from './components/WindowControls';
import './styles/theme.css';

// Apply frameless/transparent classes BEFORE first paint to avoid an opaque
// square-corner flash on Windows.
if (isTauri() && isWindowsPlatform()) {
  document.documentElement.classList.add('tauri-frameless');
  document.body.classList.add('tauri-transparent');
}

class RootErrorBoundary extends React.Component<
  { children: React.ReactNode },
  { error: Error | null; hasError: boolean; captionError: string | null }
> {
  state = {
    error: null as Error | null,
    hasError: false,
    captionError: null as string | null,
  };
  static getDerivedStateFromError(error: unknown) {
    // Normalize non-Error throws (Tauri IPC rejects with strings; falsy
    // throws must still engage the fallback via the separate flag).
    const normalized =
      error instanceof Error ? error : new Error(String(error ?? 'Unknown error'));
    return { error: normalized, hasError: true, captionError: null };
  }
  componentDidCatch(error: unknown) {
    console.error('TruongSync crashed:', error);
  }
  render() {
    if (this.state.hasError) {
      const showCaption = isTauri() && isWindowsPlatform();
      return (
        <div
          className="app-window-frame crash-fallback"
          style={{
            minHeight: '100vh',
            background: 'var(--bg, #171717)',
            color: 'var(--text, #f3f3f3)',
            fontFamily: 'sans-serif',
          }}
        >
          {showCaption && (
            <div data-tauri-drag-region style={{ height: 36, display: 'flex', justifyContent: 'flex-end' }}>
              <WindowsCaptionButtons
                onActionError={(msg) => this.setState({ captionError: msg })}
              />
            </div>
          )}
          <div style={{ padding: 32 }}>
            <h2>TruongSync ran into a problem</h2>
            <p style={{ whiteSpace: 'pre-wrap' }}>{this.state.error?.message}</p>
            {this.state.captionError && (
              <p role="alert" style={{ whiteSpace: 'pre-wrap', color: 'var(--danger-text, #f0a8a8)' }}>
                Window action failed: {this.state.captionError}
              </p>
            )}
            <button type="button" onClick={() => window.location.reload()}>
              Reload TruongSync
            </button>
          </div>
        </div>
      );
    }
    return this.props.children;
  }
}

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <RootErrorBoundary>
      <App />
    </RootErrorBoundary>
  </React.StrictMode>,
);
