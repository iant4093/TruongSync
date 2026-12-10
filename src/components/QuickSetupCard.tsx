import React, { useState } from 'react';
import { CheckCircle2, CloudUpload, FolderOpen, HardDrive, MapPin, Sparkles, X } from 'lucide-react';
import { api, pickDirectory } from '../lib/tauri';
import { notifyError, notifySuccess } from '../store/feedback';
import { useSyncStore } from '../store/useSyncStore';
import { Badge } from './ui';

/**
 * Guided first-run Quick Setup checklist shown until the user configures their library root
 * and cloud/backup targets (or dismisses it). Makes TruongSync effortless for any new user.
 */
export const QuickSetupCard: React.FC<{
  onRootPicked?: (root: string) => void;
  disabled?: boolean;
}> = ({ onRootPicked, disabled = false }) => {
  const settings = useSyncStore((s) => s.settings);
  const tools = useSyncStore((s) => s.tools);
  const toolsChecked = useSyncStore((s) => s.toolsChecked);
  const toolsError = useSyncStore((s) => s.toolsError);
  const cloudProfiles = useSyncStore((s) => s.cloudProfiles);
  const externalProfiles = useSyncStore((s) => s.externalProfiles);
  const setActiveNav = useSyncStore((s) => s.setActiveNav);
  const refreshSettings = useSyncStore((s) => s.refreshSettings);
  const refreshProfiles = useSyncStore((s) => s.refreshProfiles);

  const [dismissed, setDismissed] = useState(() => {
    // localStorage access itself can throw (SecurityError in blocked-
    // storage contexts): an unguarded initializer would crash the view.
    try {
      return typeof localStorage !== 'undefined' && localStorage.getItem('ts_hide_quick_setup') === '1';
    } catch {
      return false;
    }
  });
  const [picking, setPicking] = useState(false);

  // Wait until the initial tool probe settles before deciding whether to show Quick Setup,
  // avoiding a layout-shift flash on cold launch for already-configured users.
  if (dismissed || !settings || (!toolsChecked && !tools)) return null;

  const hasLibraryRoot = Boolean(settings.default_import_root.trim());
  // Shared "usable cloud" predicate with Sidebar: the binary must actually
  // be available (conf-parsed remotes alone do not prove a working setup).
  const enabledCloudCount =
    tools?.rclone.available && tools?.rclone_config_exists
      ? cloudProfiles.filter(
          (p) => p.enabled && (tools?.rclone_remotes ?? []).includes(p.remote_name.trim().replace(/:$/, '')),
        ).length
      : 0;
  // Probe failed / conf listing failed: status UNKNOWN — never read as
  // definitively "not set up" (and never auto-hide from it).
  const cloudUnknown = Boolean(toolsError || tools?.remotes_error);
  const hasCloud = enabledCloudCount > 0 && !cloudUnknown;
  const hasExternal = externalProfiles.some((p) => p.enabled);
  const hasGpxFolder = Boolean(settings.watched_gpx_folder);
  const toolsReady = Boolean(tools?.exiftool.available && tools?.rclone.available);

  // Auto-hide once core steps are done
  if (hasLibraryRoot && hasCloud) return null;

  const pickLibraryRoot = async () => {
    if (picking || disabled) return;
    setPicking(true);
    try {
      const dir = await pickDirectory('Choose Your Photo Library Root Folder');
      if (!dir) return;
      // Re-read the freshest settings AFTER the picker: spreading the render-time
      // snapshot would silently revert concurrent Settings edits.
      const fresh = useSyncStore.getState().settings ?? settings;
      await api.saveSettings({ ...fresh, default_import_root: dir });
      const refreshed = await refreshSettings();
      await refreshProfiles();
      onRootPicked?.(dir);
      if (refreshed && useSyncStore.getState().settings?.default_import_root === dir) {
        notifySuccess(`Default library root saved: ${dir}`);
      } else {
        notifyError(
          new Error(`Saved, but the app failed to reload settings (still showing the old root).`),
          'Saved with refresh failure',
        );
      }
    } catch (err) {
      notifyError(err, 'Could not save library root');
    } finally {
      setPicking(false);
    }
  };

  const pickGpxFolder = async () => {
    if (picking || disabled) return;
    setPicking(true);
    try {
      const dir = await pickDirectory('Choose Your Watched GPX Folder');
      if (!dir) return;
      const fresh = useSyncStore.getState().settings ?? settings;
      await api.saveSettings({ ...fresh, watched_gpx_folder: dir });
      const refreshed = await refreshSettings();
      if (refreshed && useSyncStore.getState().settings?.watched_gpx_folder === dir) {
        notifySuccess(`Watched GPX folder saved: ${dir}`);
      } else {
        notifyError(
          new Error('Saved, but the app failed to reload settings.'),
          'Saved with refresh failure',
        );
      }
    } catch (err) {
      notifyError(err, 'Could not save GPX folder');
    } finally {
      setPicking(false);
    }
  };

  const hide = () => {
    setDismissed(true);
    try {
      localStorage.setItem('ts_hide_quick_setup', '1');
    } catch {
      // ignore
    }
  };

  return (
    <div className="card" style={{ marginBottom: 18 }}>
      <div className="card-body stack-md">
        <div className="row-between">
          <div className="row-wrap">
            <Sparkles size={15} color="var(--ok)" />
            <strong style={{ fontSize: 14 }}>Quick Setup</strong>
            {toolsReady && (
              <Badge tone="ok">
                {tools?.exiftool.bundled && tools?.rclone.bundled
                  ? 'All tools bundled (ExifTool + rclone)'
                  : `Tools ready (${tools?.exiftool.bundled ? 'Bundled ExifTool' : 'System ExifTool'} + ${tools?.rclone.bundled ? 'Bundled rclone' : 'System rclone'})`}
              </Badge>
            )}
          </div>
          <button type="button" className="icon-button" title="Dismiss Quick Setup" disabled={disabled} onClick={hide}>
            <X size={14} />
          </button>
        </div>

        <div className="stack">
          <div className="row-between" style={{ padding: '6px 0', borderBottom: '1px solid var(--border-subtle)' }}>
            <div className="row">
              {hasLibraryRoot ? (
                <CheckCircle2 size={16} color="var(--ok)" />
              ) : (
                <FolderOpen size={16} color="var(--text-secondary)" />
              )}
              <div>
                <div style={{ fontWeight: 500 }}>1. Choose your main photos folder</div>
                <div className="muted">
                  {hasLibraryRoot ? settings.default_import_root : 'Where imported shoots are organized using your folder naming pattern (customizable in Settings)'}
                </div>
              </div>
            </div>
            <button type="button" className={`button ${hasLibraryRoot ? '' : 'button-primary'}`} disabled={picking || disabled} onClick={() => void pickLibraryRoot()}>
              {hasLibraryRoot ? 'Change' : 'Choose Folder'}
            </button>
          </div>

          <div className="row-between" style={{ padding: '6px 0', borderBottom: '1px solid var(--border-subtle)' }}>
            <div className="row">
              {hasCloud ? (
                <CheckCircle2 size={16} color="var(--ok)" />
              ) : (
                <CloudUpload size={16} color="var(--text-secondary)" />
              )}
              <div>
                <div style={{ fontWeight: 500 }}>2. Connect Cloud Backup</div>
                <div className="muted">
                  {hasCloud
                    ? `${enabledCloudCount} cloud backup folder${enabledCloudCount === 1 ? '' : 's'} set up`
                    : cloudUnknown
                      ? 'Couldn’t check cloud connection status — open Cloud Sync to verify'
                      : 'Sign in with Google Drive, OneDrive, or Dropbox (no API key needed) — or import an rclone.conf'}
                </div>
              </div>
            </div>
            <button
              type="button"
              className={`button ${!hasCloud && hasLibraryRoot ? 'button-primary' : ''}`}
              onClick={() => setActiveNav('cloud')}
            >
              {hasCloud ? 'Manage' : 'Set Up Cloud Backup'}
            </button>
          </div>

          <div className="row-between" style={{ padding: '6px 0' }}>
            <div className="row">
              {hasExternal && hasGpxFolder ? (
                <CheckCircle2 size={16} color="var(--ok)" />
              ) : (
                <HardDrive size={16} color="var(--text-secondary)" />
              )}
              <div>
                <div style={{ fontWeight: 500 }}>3. Optional: Backup Drive &amp; GPS Tracks Folder</div>
                <div className="muted">
                  Automatically recognize your external SSD and match GPS (.gpx) tracks when you insert an SD card
                </div>
              </div>
            </div>
            <div className="row">
              <button type="button" className="button" disabled={picking || disabled} onClick={() => void pickGpxFolder()}>
                <MapPin size={13} /> {hasGpxFolder ? 'GPS Folder Set' : 'GPS Folder'}
              </button>
              <button type="button" className="button" onClick={() => setActiveNav('backup')}>
                {hasExternal ? 'Drives Set' : 'Add Drive'}
              </button>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
};
