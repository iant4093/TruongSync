import '../theme/themes';
import React from 'react';
import ReactDOM from 'react-dom/client';
import { TrayApp } from './TrayApp';
import '../styles/theme.css';
import '../styles/app.css';
import '../styles/motion.css';
import { installMotion } from '../lib/motion';
import { installAppShell } from '../lib/appShell';
import { loadAppSettings } from '../lib/appSettings';
import '../blockPrint';

installMotion();
installAppShell({ appName: 'TruongSync' });

// The popover has no use for the web view's Reload / Inspect menu.
document.addEventListener('contextmenu', (event) => event.preventDefault());

await loadAppSettings();

ReactDOM.createRoot(document.getElementById('tray-root') as HTMLElement).render(
  <React.StrictMode>
    <TrayApp />
  </React.StrictMode>,
);
