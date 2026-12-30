import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import { Download, ExternalLink, RefreshCw } from 'lucide-react';
import {
  AUTO_UPDATE_LABEL,
  autoUpdateDescription,
  describeAutoUpdate,
  useAutoUpdate,
} from '../lib/autoUpdate';
import { formatBytes } from '../lib/format';

export interface UpdateFeedStatus {
  available: boolean;
  version: string | null;
  notes: string | null;
}

interface UpdateProgressPayload {
  downloaded: number;
  total: number | null;
  finished: boolean;
}

interface UpdateSettingsCardProps {
  appName: string;
  currentVersion: string;
  releasesUrl: string;
  onError?: (err: unknown, context: string) => void;
  /** Show the "Install updates automatically" toggle. Only for apps that wired up `auto_update.rs`. */
  autoUpdate?: boolean;
}

/** The optional automatic-update toggle and its status line. */
const AutoUpdateRow: React.FC<{
  appName: string;
  onError?: (err: unknown, context: string) => void;
}> = ({ appName, onError }) => {
  const autoUpdate = useAutoUpdate(onError);
  const autoUpdateLine = describeAutoUpdate(autoUpdate.status);
  return (
    <div style={{ marginTop: 12, paddingTop: 12, borderTop: '1px solid var(--border)' }}>
      <label className="toggle-row" style={{ marginBottom: 0 }}>
        <div>
          <div>{AUTO_UPDATE_LABEL}</div>
          <div className="toggle-description">{autoUpdateDescription(appName)}</div>
        </div>
        <input
          type="checkbox"
          className="toggle-switch"
          disabled={!autoUpdate.status}
          checked={autoUpdate.status?.enabled ?? false}
          onChange={(e) => void autoUpdate.setEnabled(e.target.checked)}
        />
      </label>
      {autoUpdateLine && (
        <div className="muted" style={{ fontSize: 12, marginTop: 4 }} role="status">
          {autoUpdateLine}
        </div>
      )}
    </div>
  );
};

/**
 * Drop-in Codex Dark settings card for checking and installing signed GitHub Releases updates.
 */
export const UpdateSettingsCard: React.FC<UpdateSettingsCardProps> = ({
  appName,
  currentVersion,
  releasesUrl,
  onError,
  autoUpdate = false,
}) => {
  const [checking, setChecking] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [status, setStatus] = useState<UpdateFeedStatus | null>(null);
  const [progress, setProgress] = useState<UpdateProgressPayload | null>(null);

  useEffect(() => {
    // The card can close before listen() resolves; then stop listening as soon as it does.
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    listen<UpdateProgressPayload>('desktop-update-progress', (ev) => {
      setProgress(ev.payload);
    })
      .then((fn) => {
        if (cancelled) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, []);

  const checkForUpdates = async () => {
    setChecking(true);
    try {
      const res = await invoke<UpdateFeedStatus>('check_update_feed');
      setStatus(res);
    } catch (err) {
      onError?.(err, 'Could not check for updates');
    } finally {
      setChecking(false);
    }
  };

  const installUpdate = async () => {
    setInstalling(true);
    setProgress(null);
    try {
      await invoke<void>('install_native_update');
    } catch (err) {
      onError?.(err, 'Update installation failed');
      setInstalling(false);
    }
  };

  return (
    <div className="card">
      <div className="card-body">
        <div className="row-between" style={{ flexWrap: 'wrap', gap: 12 }}>
          <div>
            <div style={{ fontWeight: 500, fontSize: 13 }}>
              {appName} v{currentVersion}
            </div>
          </div>
          <div className="row" style={{ gap: 8 }}>
            <button
              type="button"
              className="button"
              onClick={() =>
                void openShellUrl(releasesUrl).catch((err) =>
                  onError?.(err, 'Could not open GitHub Releases'),
                )
              }
            >
              <ExternalLink size={14} /> GitHub Releases
            </button>
            <button
              type="button"
              className="button button-primary"
              disabled={checking || installing}
              onClick={() => void checkForUpdates()}
            >
              <RefreshCw size={14} /> {checking ? 'Checking…' : 'Check for Updates'}
            </button>
          </div>
        </div>

        {autoUpdate && <AutoUpdateRow appName={appName} onError={onError} />}

        {status && (
          <div style={{ marginTop: 12, paddingTop: 12, borderTop: '1px solid var(--border)' }}>
            {status.available && status.version ? (
              <div className="stack" style={{ gap: 10 }}>
                <div className="row-between" style={{ flexWrap: 'wrap', gap: 8 }}>
                  <div className="row" style={{ gap: 8 }}>
                    <span className="badge badge-ok">Update Available</span>
                    <strong style={{ fontSize: 13 }}>v{status.version}</strong>
                  </div>
                  <button
                    type="button"
                    className="button button-primary"
                    disabled={installing}
                    onClick={() => void installUpdate()}
                  >
                    <Download size={14} />{' '}
                    {installing
                      ? progress?.finished
                        ? 'Installing & Restarting…'
                        : progress?.total
                          ? `Downloading ${Math.min(100, Math.round((progress.downloaded / progress.total) * 100))}%`
                          : `Downloading (${formatBytes(progress?.downloaded ?? 0)})…`
                      : 'Download & Install Update'}
                  </button>
                </div>
                {status.notes && (
                  <pre
                    className="mono muted"
                    style={{
                      fontSize: 12,
                      whiteSpace: 'pre-wrap',
                      margin: 0,
                      padding: 10,
                      borderRadius: 8,
                      background: 'rgba(255,255,255,0.03)',
                    }}
                  >
                    {status.notes}
                  </pre>
                )}
              </div>
            ) : (
              <div className="muted" style={{ fontSize: 12 }}>
                {status.notes ?? `You are running the latest version (v${currentVersion}).`}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
