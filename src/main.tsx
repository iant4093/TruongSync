import './theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { App } from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import './styles/theme.css';
import './styles/app.css';
import './styles/motion.css';
import { installMotion } from './lib/motion';
import { installAppShell } from './lib/appShell';
import { importLocalStorage, loadAppSettings } from './lib/appSettings';
import { initialPage, rememberPage } from './lib/lastPage';
import { useSyncStore } from './store/useSyncStore';
import './blockPrint';

installMotion();
installAppShell({ appName: 'TruongSync', main: true });

await loadAppSettings();
// Once, from before settings.json: Quick Setup's "Hide" was kept in the web view's storage.
importLocalStorage({ ts_hide_quick_setup: 'ui.hideQuickSetup' });

// Reopen on the page the app was closed on (never Settings).
useSyncStore.setState({
  activeNav: initialPage(
    ['import', 'geotag', 'cloud', 'backup', 'activity', 'settings'] as const,
    'import',
  ),
});
useSyncStore.subscribe((state, previous) => {
  if (state.activeNav !== previous.activeNav) rememberPage(state.activeNav);
});

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </React.StrictMode>,
);
