import './theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { App } from './App';
import { ErrorBoundary } from './components/ErrorBoundary';
import './styles/theme.css';
import './styles/motion.css';
import { installMotion } from './lib/motion';
import { installAppShell } from './lib/appShell';
import './blockPrint';

installMotion();
installAppShell({ appName: 'TruongSync', main: true });

ReactDOM.createRoot(document.getElementById('root')!).render(
  <React.StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </React.StrictMode>,
);
