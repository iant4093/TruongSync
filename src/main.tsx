import React from 'react';
import ReactDOM from 'react-dom/client';
import { App } from './App';
import { isTauri } from './lib/tauri';
import { isWindowsPlatform } from './components/WindowControls';
import './styles/theme.css';

// Apply frameless/transparent classes BEFORE first paint to avoid an opaque
// square-corner flash on Windows.
if (isTauri() && isWindowsPlatform()) {
  document.documentElement.classList.add('tauri-frameless');
  document.body.classList.add('tauri-transparent');
}

class RootErrorBoundary extends React.Component<
  { children: React.ReactNode },
  { error: Error | null }
> {
  state = { error: null as Error | null };
  static getDerivedStateFromError(error: Error) {
    return { error };
  }
  componentDidCatch(error: Error) {
    console.error('TruongSync crashed:', error);
  }
  render() {
    if (this.state.error) {
      return (
        <div style={{ padding: 32, fontFamily: 'sans-serif' }}>
          <h2>TruongSync ran into a problem</h2>
          <p>{this.state.error.message}</p>
          <button type="button" onClick={() => window.location.reload()}>
            Reload TruongSync
          </button>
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
