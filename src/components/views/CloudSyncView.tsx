import React, { useEffect, useRef, useState } from 'react';
import {
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  CloudDownload,
  CloudUpload,
  FolderOpen,
  Link2,
  Plus,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from 'lucide-react';
import { api, formatBytes, pickDirectory, pickFiles } from '../../lib/tauri';
import { confirmAction, notifyError, notifyInfo, notifySuccess } from '../../store/feedback';
import { useSyncStore } from '../../store/useSyncStore';
import type { CloudProfile, CloudVerifyReport } from '../../types/api';
import { Dropdown } from '../Dropdown';
import { Badge, EmptyState, FreshnessBadge, SectionTitle, SegmentedControl, ToggleRow, ViewHeader } from '../ui';

type CloudProvider = 'drive' | 'onedrive' | 'dropbox';

const PROVIDER_META: Record<CloudProvider, { label: string; defaultRemote: string }> = {
  drive: { label: 'Google Drive', defaultRemote: 'gdrive' },
  onedrive: { label: 'OneDrive', defaultRemote: 'onedrive' },
  dropbox: { label: 'Dropbox', defaultRemote: 'dropbox' },
};

const BLANK_PROFILE: CloudProfile = {
  id: '',
  name: 'Photo Library Backup',
  local_root: '',
  remote_name: 'gdrive',
  remote_path: 'Photo Backups',
  direction: 'two_way_additive',
  enabled: true,
  schedule_mode: 'startup',
  schedule_value: '6',
  schedule_action: 'sync',
  last_sync_at: null,
  last_verify_at: null,
  last_status: 'never',
  last_error: null,
  pending_upload_count: 0,
  pending_download_count: 0,
  pending_bytes: 0,
  stale_after_days: 7,
};

function cloudVerifyStamp(p: CloudProfile): string {
  return JSON.stringify([
    p.direction,
    p.last_sync_at,
    p.last_verify_at,
    p.last_status,
    p.last_error,
    p.pending_upload_count,
    p.pending_download_count,
    p.pending_bytes,
  ]);
}

function cloudActionLabel(direction: string): string {
  switch (direction) {
    case 'upload':
      return 'Upload';
    case 'download':
      return 'Download';
    case 'backfill_replace':
      return 'GPS Update';
    case 'duplicate_elsewhere':
      return 'Duplicate';
    case 'tombstone_restore':
      return 'Restore';
    case 'conflict':
      return 'Conflict';
    default:
      return direction.replace(/_/g, ' ');
  }
}

export const CloudSyncView: React.FC = () => {
  const cloudProfiles = useSyncStore((s) => s.cloudProfiles);
  const cloudLoadedFlag = useSyncStore((s) => s.cloudLoadedFlag);
  const tools = useSyncStore((s) => s.tools);
  const toolsError = useSyncStore((s) => s.toolsError);
  const toolsReady = useSyncStore((s) => s.toolsChecked || s.tools !== null);
  const refreshProfiles = useSyncStore((s) => s.refreshProfiles);
  const refreshTools = useSyncStore((s) => s.refreshTools);
  const refreshJobs = useSyncStore((s) => s.refreshJobs);

  const [editing, setEditing] = useState<CloudProfile | null>(null);
  const [staleDaysText, setStaleDaysText] = useState('7');
  const [oauthOpen, setOauthOpen] = useState(false);
  const [oauthProvider, setOauthProvider] = useState<CloudProvider>('drive');
  const [oauthRemote, setOauthRemote] = useState('gdrive');
  const [oauthClientId, setOauthClientId] = useState('');
  const [oauthClientSecret, setOauthClientSecret] = useState('');
  const [showAdvancedOauth, setShowAdvancedOauth] = useState(false);
  const [oauthBusy, setOauthBusy] = useState(false);
  const [busyMap, setBusyMap] = useState<Record<string, 'verify' | 'sync' | 'restore'>>({});
  const [savingProfile, setSavingProfile] = useState(false);
  const [deletingId, setDeletingId] = useState<string | null>(null);
  // True once the user types a remote name themselves: the tools-arrival
  // resync must never overwrite a manually typed value (even "gdrive",
  // which is indistinguishable from the preselection by value alone).
  const remoteTouchedRef = useRef(false);
  // Editor instance token: distinguishes a replacement editor (incl.
  // blank-id new profiles) opened mid-save from the one being saved.
  const editorInstanceRef = useRef(0);
  const [verifyReports, setVerifyReports] = useState<Record<string, CloudVerifyReport>>({});
  const [reportSyncStamps, setReportSyncStamps] = useState<Record<string, string>>({});

  // Auto-invalidate stale verify reports whenever a profile completes a full/partial sync,
  // restore, or background verify check (skip while a re-verify is in-flight to prevent flicker).
  useEffect(() => {
    setVerifyReports((prev) => {
      let changed = false;
      const next = { ...prev };
      for (const id of Object.keys(prev)) {
        // Skip invalidation for ANY busy kind (verify/sync/restore): a
        // stamp mismatch landing mid-sync deleted just-shown reports.
        if (busyMap[id]) continue;
        const p = cloudProfiles.find((c) => c.id === id);
        if (!p || cloudVerifyStamp(p) !== reportSyncStamps[id]) {
          delete next[id];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [cloudProfiles, reportSyncStamps, busyMap]);

  const openEditor = (profile: CloudProfile) => {
    editorInstanceRef.current += 1;
    remoteTouchedRef.current = false;
    setEditing(profile);
    setStaleDaysText(String(profile.stale_after_days || 7));
  };

  const openNewProfile = () =>
    openEditor({
      ...BLANK_PROFILE,
      remote_name: tools?.rclone_remotes[0] ?? 'gdrive',
    });

  // Resync the untouched new-profile remote preselection once tools land
  // (or an account is connected while the editor is open). A manually
  // typed remote name (remoteTouchedRef) is never overwritten.
  useEffect(() => {
    const first = tools?.rclone_remotes[0];
    if (!first || remoteTouchedRef.current) return;
    setEditing((cur) =>
      cur && !cur.id && cur.remote_name === 'gdrive' && first !== 'gdrive'
        ? { ...cur, remote_name: first }
        : cur,
    );
  }, [tools?.rclone_remotes]);

  const setProfileBusy = (id: string, kind: 'verify' | 'sync' | 'restore' | null) => {
    setBusyMap((prev) => {
      if (!kind) {
        const next = { ...prev };
        delete next[id];
        return next;
      }
      return { ...prev, [id]: kind };
    });
  };

  const handleImportConf = async () => {
    const files = await pickFiles('Select existing rclone.conf', ['conf'], false);
    if (files.length === 0) return;
    try {
      const remotes = await api.importRcloneConf(files[0]);
      notifySuccess(`Imported rclone config (${remotes.join(', ') || 'ready'}).`);
      await refreshTools();
    } catch (err) {
      notifyError(err, 'Failed to import rclone.conf');
    }
  };

  const handleProviderChange = (next: CloudProvider) => {
    const prevDefault = PROVIDER_META[oauthProvider].defaultRemote;
    setOauthProvider(next);
    setOauthRemote((cur) => (!cur.trim() || cur === prevDefault ? PROVIDER_META[next].defaultRemote : cur));
  };

  const handleConnectOauth = async () => {
    const providerLabel = PROVIDER_META[oauthProvider].label;
    setOauthBusy(true);
    try {
      const remotes = await api.connectGoogleDrive(
        oauthRemote,
        oauthClientId,
        oauthClientSecret,
        oauthProvider,
      );
      notifySuccess(`Connected ${providerLabel} account "${oauthRemote}" (${remotes.length} total).`);
      setOauthOpen(false);
      await refreshTools();
    } catch (err) {
      notifyError(err, `${providerLabel} sign-in failed`);
    } finally {
      setOauthBusy(false);
    }
  };

  const handleSaveProfile = async () => {
    if (!editing || savingProfile) return;
    if (deletingId && deletingId === editing.id) return;
    if (!editing.name.trim() || !editing.local_root.trim() || !editing.remote_name.trim()) {
      notifyError('Name, local folder, and remote name are required.');
      return;
    }
    if (editing.schedule_mode === 'daily') {
      const m = /^([01]\d|2[0-3]):([0-5]\d)$/.exec(editing.schedule_value.trim());
      if (!m) {
        notifyError('Daily schedule time must use 24-hour HH:MM format (e.g., 20:00).');
        return;
      }
    } else if (editing.schedule_mode === 'interval') {
      // Strict digits only: Number() would accept 6.0/6e0/0x6 which the
      // backend u32 parse rejects at save time.
      if (!/^\d+$/.test(editing.schedule_value.trim())) {
        notifyError('Interval schedule must be a whole number of hours between 1 and 168.');
        return;
      }
      const hrs = Number(editing.schedule_value.trim());
      if (hrs < 1 || hrs > 168) {
        notifyError('Interval schedule must be a whole number of hours between 1 and 168.');
        return;
      }
    }
    const parsedDays = Number(staleDaysText.trim());
    if (!Number.isInteger(parsedDays) || parsedDays < 1 || parsedDays > 3650) {
      notifyError('Freshness warning days must be a whole number between 1 and 3650.');
      return;
    }
    setSavingProfile(true);
    const editorInstanceAtSave = editorInstanceRef.current;
    try {
      const savedId = editing.id;
      await api.saveCloudProfile({
        ...editing,
        schedule_value:
          editing.schedule_mode === 'interval'
            ? String(Number(editing.schedule_value.trim()))
            : editing.schedule_value.trim(),
        stale_after_days: parsedDays,
      });
      if (savedId) {
        setVerifyReports((prev) => {
          const next = { ...prev };
          delete next[savedId];
          return next;
        });
      }
      notifySuccess(`Saved cloud profile "${editing.name}".`);
      // Close only if this editor instance is still current: a replacement
      // editor opened mid-save (token changed) must not be discarded.
      if (editorInstanceRef.current === editorInstanceAtSave) {
        setEditing(null);
      }
      await refreshProfiles();
    } catch (err) {
      notifyError(err, 'Failed to save profile');
    } finally {
      setSavingProfile(false);
    }
  };

  const handleVerify = async (profileId: string, deepMd5 = false) => {
    setProfileBusy(profileId, 'verify');
    try {
      const rep = await api.verifyCloud(profileId, deepMd5);
      const refreshed = await refreshProfiles();
      // Stamp from the SAME object the store/effect compares against (never
      // a bypassing direct fetch, which can self-invalidate the report).
      const freshProfile =
        refreshed?.cloudProfiles.find((c) => c.id === profileId) ??
        useSyncStore.getState().cloudProfiles.find((c) => c.id === profileId);
      const checkedMs = Date.parse(rep.checked_at);
      const syncMs = freshProfile?.last_sync_at ? Date.parse(freshProfile.last_sync_at) : Number.NaN;
      const verifyMs = freshProfile?.last_verify_at
        ? Date.parse(freshProfile.last_verify_at)
        : Number.NaN;
      const superseded =
        Boolean(freshProfile) &&
        Number.isFinite(checkedMs) &&
        ((Number.isFinite(syncMs) && syncMs >= checkedMs) ||
          (Number.isFinite(verifyMs) && verifyMs > checkedMs));
      if (freshProfile && !superseded) {
        setReportSyncStamps((prev) => ({ ...prev, [profileId]: cloudVerifyStamp(freshProfile) }));
        setVerifyReports((prev) => ({ ...prev, [profileId]: rep }));
        const isPushOnly = freshProfile.direction === 'push_only';
        const dupCount = rep.cross_path_duplicates?.length ?? 0;
        const dupSuffix =
          dupCount > 0 ? `, ${dupCount} duplicate${dupCount === 1 ? '' : 's'} already on Drive (skipped)` : '';
        const conflictSuffix =
          rep.conflicts.length > 0
            ? ` ${rep.conflicts.length} conflict(s) need review.`
            : '';
        const verifiedMsg = isPushOnly
          ? `Verified (Upload Only): ${rep.up_to_date_count.toLocaleString()} up to date, ↑${rep.missing_on_remote.length} to upload${dupSuffix}.${conflictSuffix}`
          : `Verified: ${rep.up_to_date_count.toLocaleString()} up to date, ↑${rep.missing_on_remote.length} upload, ↓${rep.missing_on_local.length} download${dupSuffix}.${conflictSuffix}`;
        if (rep.remote_root_exists === false) {
          // Missing remote root: the "up to date" counts are vacuous (a
          // mistyped remote path) — flag it instead of a clean success.
          notifyInfo(
            `${verifiedMsg} Remote folder "${freshProfile.remote_name}:${freshProfile.remote_path}" does not exist on Drive yet (check the remote path); nothing can sync to it until it exists.`,
          );
        } else if (rep.conflicts.length > 0) {
          notifyInfo(verifiedMsg);
        } else {
          notifySuccess(verifiedMsg);
        }
      } else {
        setVerifyReports((prev) => {
          const next = { ...prev };
          delete next[profileId];
          return next;
        });
        if (superseded) {
          notifyInfo('A newer sync or verify finished for this profile; refreshed profile status.');
        }
      }
    } catch (err) {
      notifyError(err, 'Verify failed');
    } finally {
      setProfileBusy(profileId, null);
    }
  };

  const handleSync = async (profile: CloudProfile, restoreMode: boolean) => {
    if (restoreMode) {
      const ok = await confirmAction(
        `Restore missing local files from "${profile.name}"?`,
        'Restore Missing Files',
        'Downloads any files from Google Drive that are not currently on this computer — including files you previously removed locally. Existing files will not be overwritten.',
      );
      if (!ok) return;
    }
    setProfileBusy(profile.id, restoreMode ? 'restore' : 'sync');
    try {
      const res = await api.syncCloud(profile.id, restoreMode);
      const isPushOnly = profile.direction === 'push_only';
      const summary =
        isPushOnly && !restoreMode
          ? `Uploaded "${profile.name}": ↑${res.uploaded_count} uploaded${
              res.backfill_replaced_count > 0 ? `, ${res.backfill_replaced_count} GPS backfills updated` : ''
            }`
          : `${restoreMode ? 'Restored' : 'Synced'} "${profile.name}": ↑${res.uploaded_count} uploaded, ↓${res.downloaded_count} downloaded${
              res.backfill_replaced_count > 0 ? `, ${res.backfill_replaced_count} GPS backfills updated` : ''
            }`;
      const dupSkipped = res.skipped_duplicates ?? 0;
      const dupNote =
        dupSkipped > 0
          ? `, ${dupSkipped} already on Drive at another path (skipped)`
          : '';
      if (res.failed_count > 0 || res.conflicts_count > 0) {
        notifyError(
          `${summary} (${res.failed_count} failed, ${res.conflicts_count} conflict(s) skipped safely${dupNote}).`,
        );
      } else if (res.remote_root_exists === false) {
        // Missing remote root with nothing transferred: surface the
        // backend notes instead of a clean "Synced" success.
        const notesSuffix = res.notes.length > 0 ? ` ${res.notes.join(' ')}` : '';
        notifyError(
          `${summary} — remote folder does not exist on Drive yet (check the remote path in this profile).${notesSuffix}`,
        );
      } else if (dupSkipped > 0) {
        notifyInfo(`${summary} (${dupSkipped} duplicate${dupSkipped === 1 ? '' : 's'} already on Drive at another path — skipped).`);
      } else {
        notifySuccess(`${summary}.`);
      }
      let refreshed = await refreshProfiles();
      if (!refreshed) refreshed = await refreshProfiles();
      if (res.failed_count > 0 || res.conflicts_count === 0) {
        // Failed transfers leave preserved rows stale; a conflict-free
        // clean sync resolves every row. Either way the report is dropped.
        setVerifyReports((prev) => {
          const next = { ...prev };
          delete next[profile.id];
          return next;
        });
        setReportSyncStamps((prev) => {
          const next = { ...prev };
          delete next[profile.id];
          return next;
        });
      } else {
        // Conflicts were skipped safely (failed==0), so the report rows are
        // still the actionable list: PRUNE the categories this sync
        // resolved (mode-aware) and keep conflicts/duplicates. Pruned
        // counts fold into up_to_date. Restamp from the LANDED refresh
        // return value (retry above on null) — never getState() alone,
        // whose superseded snapshot self-invalidated the report.
        setVerifyReports((prev) => {
          const rep = prev[profile.id];
          if (!rep) return prev;
          let resolved = 0;
          let missingOnRemote = rep.missing_on_remote;
          let missingOnLocal = rep.missing_on_local;
          let tombstonedLocal = rep.tombstoned_local;
          let backfillUpdates = rep.backfill_updates;
          if (restoreMode) {
            resolved += missingOnLocal.length + tombstonedLocal.length;
            missingOnLocal = [];
            tombstonedLocal = [];
          } else {
            resolved += missingOnRemote.length + backfillUpdates.length;
            missingOnRemote = [];
            backfillUpdates = [];
            if (!isPushOnly) {
              resolved += missingOnLocal.length;
              missingOnLocal = [];
            }
          }
          return {
            ...prev,
            [profile.id]: {
              ...rep,
              missing_on_remote: missingOnRemote,
              missing_on_local: missingOnLocal,
              tombstoned_local: tombstonedLocal,
              backfill_updates: backfillUpdates,
              up_to_date_count: rep.up_to_date_count + resolved,
            },
          };
        });
        const fresh = refreshed?.cloudProfiles.find((c) => c.id === profile.id);
        if (fresh) {
          setReportSyncStamps((prev) => ({
            ...prev,
            [profile.id]: cloudVerifyStamp(fresh),
          }));
        }
      }
      await refreshJobs();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes('follow-up pass has been queued')) {
        notifyInfo('A sync is already running for this profile; your pass was queued and will run automatically.');
      } else {
        notifyError(err, restoreMode ? 'Restore failed' : 'Google Drive sync failed');
      }
    } finally {
      setProfileBusy(profile.id, null);
    }
  };

  const handleDelete = async (profile: CloudProfile) => {
    if (deletingId || savingProfile) return;
    const ok = await confirmAction(
      `Remove cloud profile "${profile.name}"?`,
      'Remove Profile',
      'Only removes the sync configuration from TruongSync. No local or Google Drive files are deleted.',
    );
    if (!ok) return;
    setDeletingId(profile.id);
    try {
      await api.deleteCloudProfile(profile.id);
      setEditing((cur) => (cur?.id === profile.id ? null : cur));
      setVerifyReports((prev) => {
        const next = { ...prev };
        delete next[profile.id];
        return next;
      });
      notifySuccess(`Removed cloud profile "${profile.name}".`);
      await refreshProfiles();
    } catch (err) {
      notifyError(err, 'Failed to remove cloud profile');
    } finally {
      setDeletingId(null);
    }
  };

  return (
    <div className="view-content">
      <ViewHeader
        title="Cloud Backup"
        subtitle="Safely backs up your shoots to Google Drive, OneDrive, Dropbox, or any rclone remote. Never deletes files and skips duplicates already saved in the cloud."
        actions={
          <>
            <button type="button" className="button" onClick={() => void handleImportConf()}>
              <FolderOpen size={14} /> Import rclone.conf
            </button>
            <button
              type="button"
              className="button"
              onClick={() => setOauthOpen((v) => (oauthBusy ? true : !v))}
            >
              <Link2 size={14} /> Connect Cloud Account
            </button>
            <button
              type="button"
              className="button button-primary"
              disabled={!toolsReady || savingProfile}
              title={!toolsReady ? 'Waiting for connection check…' : undefined}
              onClick={openNewProfile}
            >
              <Plus size={14} /> Add Backup Folder
            </button>
          </>
        }
      />

      {/* Connection Status Card */}
      <div className="card" style={{ marginBottom: 16 }}>
        <div className="card-body row-between">
          <div className="row-wrap">
            <Badge
              tone={
                !toolsReady ? 'muted' : toolsError ? 'warn' : tools?.rclone.available ? 'ok' : 'danger'
              }
            >
              Sync Engine:{' '}
              {!toolsReady
                ? 'Checking…'
                : toolsError
                  ? 'Check failed'
                  : tools?.rclone.available
                    ? `Ready (${tools.rclone.bundled ? 'Built-in' : tools.rclone.version})`
                    : 'Not installed'}
            </Badge>
            <Badge
              tone={
                !toolsReady
                  ? 'muted'
                  : toolsError || tools?.remotes_error
                    ? 'warn'
                    : (tools?.rclone_remotes.length ?? 0) > 0
                      ? 'ok'
                      : 'warn'
              }
            >
              {!toolsReady
                ? 'Checking cloud accounts…'
                : toolsError
                  ? 'Check failed'
                  : tools?.remotes_error
                    ? `Accounts check failed (${tools.remotes_error})`
                    : (tools?.rclone_remotes.length ?? 0) > 0
                      ? `Accounts: ${(tools?.rclone_remotes ?? []).join(', ')}`
                      : 'No cloud account connected yet'}
            </Badge>
            <Badge>Never Deletes · Duplicate Protection</Badge>
          </div>
          <button type="button" className="button button-quiet" onClick={() => void refreshTools()}>
            <RefreshCw size={13} /> Recheck
          </button>
        </div>
      </div>

      {/* Built-in OAuth Sign-in Card */}
      {oauthOpen && (
        <div className="card" style={{ marginBottom: 16 }}>
          <div className="card-body stack-md">
            <div className="row-between">
              <strong>Connect Cloud Storage</strong>
              <SegmentedControl
                value={oauthProvider}
                disabled={oauthBusy}
                options={[
                  ['drive', 'Google Drive'],
                  ['onedrive', 'OneDrive'],
                  ['dropbox', 'Dropbox'],
                ]}
                onChange={handleProviderChange}
              />
            </div>

            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Account Name (any short label, e.g. gdrive)</span>
              <input
                className="text-input mono"
                value={oauthRemote}
                disabled={oauthBusy}
                onChange={(e) => setOauthRemote(e.target.value)}
              />
            </div>

            <div>
              <button
                type="button"
                className="button button-quiet"
                style={{ paddingLeft: 4 }}
                onClick={() => setShowAdvancedOauth((v) => !v)}
              >
                {showAdvancedOauth ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                Advanced: Use your own OAuth Client ID (optional — faster for 100+ GB libraries)
              </button>
              {showAdvancedOauth && (
                <div className="panel stack-md" style={{ marginTop: 8, padding: 12 }}>
                  <div className="muted">
                    Leave these blank to sign in normally using built-in OAuth (no setup required).
                    Only add your own key if you upload massive libraries and want dedicated API rate limits.
                  </div>
                  <div className="grid-2">
                    <div className="settings-field" style={{ marginBottom: 0 }}>
                      <span>OAuth Client ID (optional)</span>
                      <input
                        className="text-input mono"
                        value={oauthClientId}
                        placeholder="Leave blank for built-in sign-in"
                        onChange={(e) => setOauthClientId(e.target.value)}
                      />
                    </div>
                    <div className="settings-field" style={{ marginBottom: 0 }}>
                      <span>OAuth Client Secret (optional)</span>
                      <input
                        type="password"
                        className="text-input mono"
                        value={oauthClientSecret}
                        placeholder="Leave blank for built-in sign-in"
                        onChange={(e) => setOauthClientSecret(e.target.value)}
                      />
                    </div>
                  </div>
                  {oauthProvider === 'drive' && (
                    <div className="muted" style={{ fontSize: 11, lineHeight: 1.55 }}>
                      <strong style={{ color: 'var(--text-secondary)' }}>
                        Quick guide for your own Google Drive key (free, no Google review needed):
                      </strong>
                      <ol style={{ margin: '4px 0 0', paddingLeft: 18 }}>
                        <li>Open Google Cloud Console → create a free project and enable the <strong>Google Drive API</strong>.</li>
                        <li>Go to <strong>Google Auth Platform → Audience</strong>, choose <strong>External</strong>, and click <strong>Publish App</strong> (prevents 7-day token expiry; you don&apos;t need to submit for verification).</li>
                        <li>Go to <strong>Clients → Create Client → Desktop App</strong> and copy the Client ID &amp; Secret here.</li>
                        <li>Click <strong>Sign in with Google Drive</strong> below; on the one-time unverified notice click <strong>Advanced → Continue</strong>.</li>
                      </ol>
                    </div>
                  )}
                </div>
              )}
            </div>

            <div className="row-between">
              <span className="muted">
                No API key needed — opens your browser to sign in with {PROVIDER_META[oauthProvider].label} and stores access securely on this device. For Backblaze B2, S3, or NAS/SFTP, use Import rclone.conf.
              </span>
              <div className="row">
                {oauthBusy && (
                  <button
                    type="button"
                    className="button button-danger"
                    onClick={() =>
                      void api
                        .cancelOAuth()
                        .catch((err) => notifyError(err, 'Could not cancel cloud sign-in'))
                    }
                  >
                    Cancel Sign-In
                  </button>
                )}
                <button
                  type="button"
                  className="button button-primary"
                  disabled={oauthBusy}
                  onClick={() => void handleConnectOauth()}
                >
                  {oauthBusy ? 'Waiting for browser…' : `Sign in with ${PROVIDER_META[oauthProvider].label}`}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}

      {/* Profile Editor */}
      {editing && (
        <div className="card" style={{ marginBottom: 18 }}>
          <div className="card-body stack-md">
            <strong>{editing.id ? 'Edit Backup Folder' : 'Add Google Drive Backup Folder'}</strong>
            <fieldset disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])} style={{ border: 0, padding: 0, margin: 0, minWidth: 0 }}>
            <div className="grid-2">
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Name</span>
                <input
                  className="text-input"
                  value={editing.name}
                  onChange={(e) => setEditing({ ...editing, name: e.target.value })}
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Folder on This Computer</span>
                <div className="row">
                  <input
                    className="text-input mono"
                    value={editing.local_root}
                    placeholder="e.g., ~/Documents/Photography/Photo Dump"
                    onChange={(e) => setEditing({ ...editing, local_root: e.target.value })}
                  />
                  <button
                    type="button"
                    className="button"
                    onClick={async () => {
                      let d: string | null;
                      try {
                        d = await pickDirectory('Choose Folder to Back Up');
                      } catch (err) {
                        notifyError(err, 'Could not open folder picker');
                        return;
                      }
                      if (d) setEditing((prev) => (prev ? { ...prev, local_root: d } : prev));
                    }}
                  >
                    Browse
                  </button>
                </div>
              </div>
            </div>
            <div className="grid-3">
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Google Drive Account</span>
                <input
                  className="text-input mono"
                  value={editing.remote_name}
                  onChange={(e) => {
                    remoteTouchedRef.current = true;
                    setEditing({ ...editing, remote_name: e.target.value });
                  }}
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Folder on Google Drive</span>
                <input
                  className="text-input mono"
                  value={editing.remote_path}
                  placeholder="Raw Photo Backup"
                  onChange={(e) => setEditing({ ...editing, remote_path: e.target.value })}
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Sync Mode</span>
                <Dropdown
                  label="Sync Mode"
                  disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])}
                  value={editing.direction || 'two_way_additive'}
                  options={[
                    ['two_way_additive', 'Two-Way Sync (Best for Main PC)'],
                    ['push_only', 'Upload Only — Computer → Drive (Best for Laptop)'],
                  ]}
                  onChange={(v) => setEditing({ ...editing, direction: v })}
                />
              </div>
            </div>
            <div className="muted" style={{ fontSize: 12 }}>
              {editing.direction === 'push_only'
                ? 'Uploads new shoots from this computer to Google Drive without downloading your full library. Safe to remove local shoots once your main PC has synced them.'
                : 'Uploads new local shoots and downloads shoots added from other devices. Existing files are never deleted on either side.'}
            </div>
            <div className="grid-3">
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Automatic Schedule</span>
                <Dropdown
                  label="Schedule"
                  disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])}
                  value={editing.schedule_mode}
                  options={[
                    ['manual', 'Manual only'],
                    ['startup', 'When TruongSync opens'],
                    ['interval', 'Every few hours'],
                    ['daily', 'Daily at a set time'],
                  ]}
                  onChange={(v) =>
                    setEditing({
                      ...editing,
                      schedule_mode: v,
                      schedule_value:
                        v === 'daily' && !editing.schedule_value.includes(':')
                          ? '20:00'
                          : v === 'interval' && editing.schedule_value.includes(':')
                            ? '6'
                            : editing.schedule_value,
                    })
                  }
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>When Scheduled</span>
                <Dropdown
                  label="Action"
                  disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])}
                  value={editing.schedule_action}
                  options={[
                    [
                      'sync',
                      editing.direction === 'push_only'
                        ? 'Upload new files automatically'
                        : 'Sync both ways automatically',
                    ],
                    ['check', 'Check status only (no transfers)'],
                  ]}
                  onChange={(v) => setEditing({ ...editing, schedule_action: v })}
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Warn If Not Synced For (Days)</span>
                <input
                  type="text"
                  inputMode="numeric"
                  className="text-input"
                  value={staleDaysText}
                  onChange={(e) => setStaleDaysText(e.target.value)}
                />
              </div>
            </div>
            {(editing.schedule_mode === 'daily' || editing.schedule_mode === 'interval') && (
              <div className="grid-2">
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>
                    {editing.schedule_mode === 'daily' ? 'Daily Time (24-hour, e.g. 20:00)' : 'Check Every (Hours)'}
                  </span>
                  <input
                    className="text-input mono"
                    value={editing.schedule_value}
                    placeholder={editing.schedule_mode === 'daily' ? '20:00' : '6'}
                    onChange={(e) => setEditing({ ...editing, schedule_value: e.target.value })}
                  />
                </div>
              </div>
            )}
            <ToggleRow
              label="Run automatically on schedule"
              description="Turn off to pause automatic runs — you can still check or sync manually anytime."
              checked={editing.enabled}
              onChange={(v) => setEditing({ ...editing, enabled: v })}
            />
            </fieldset>
            <div className="row" style={{ justifyContent: 'flex-end' }}>
              <button type="button" className="button" disabled={savingProfile} onClick={() => setEditing(null)}>
                Cancel
              </button>
              <button type="button" className="button button-primary" disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])} onClick={() => void handleSaveProfile()}>
                Save Backup Folder
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Profile List & Freshness */}
      <SectionTitle>Google Drive Backup Folders</SectionTitle>
      {cloudProfiles.length === 0 ? (
        !cloudLoadedFlag ? (
          <EmptyState
            icon={<CloudUpload size={28} strokeWidth={1.4} />}
            title="Loading backup folders…"
            description="Still loading your configured folders."
            actions={
              <button type="button" className="button" onClick={() => void refreshProfiles()}>
                <RefreshCw size={14} /> Retry
              </button>
            }
          />
        ) : (
          <EmptyState
            icon={<CloudUpload size={28} strokeWidth={1.4} />}
            title="No Google Drive folders linked yet"
            description="Pick a folder on your computer (like Photo Dump) and connect it to a folder in Google Drive. Your existing Drive folders work right away."
            actions={
              <button
                type="button"
                className="button button-primary"
                disabled={!toolsReady || savingProfile}
                title={!toolsReady ? 'Waiting for connection check…' : undefined}
                onClick={openNewProfile}
              >
                <Plus size={14} /> Add Backup Folder
              </button>
            }
          />
        )
      ) : (
        <div className="stack-md">
          {cloudProfiles.map((p) => {
            const report = verifyReports[p.id];
            const busyKind = busyMap[p.id];
            const isBusy = Boolean(busyKind);
            const isPushOnly = p.direction === 'push_only';
            // Conflicts/duplicates/tombstones first so the 150-row cap can
            // never silently hide the rows that need human review.
            const reportRows = report
              ? [
                  ...report.conflicts,
                  ...(report.cross_path_duplicates ?? []),
                  ...report.tombstoned_local,
                  ...report.backfill_updates,
                  ...report.missing_on_local,
                  ...report.missing_on_remote,
                ]
              : [];
            return (
              <div key={p.id} className="card">
                <div className="folder-row">
                  <div className="stack" style={{ gap: 4 }}>
                    <div className="row-wrap">
                      <strong style={{ fontSize: 14 }}>{p.name}</strong>
                      {isPushOnly && <Badge tone="info">Upload Only</Badge>}
                      {!p.enabled && <Badge tone="warn">Paused</Badge>}
                      <FreshnessBadge
                        lastSyncAt={p.last_sync_at}
                        lastVerifyAt={p.last_verify_at}
                        lastStatus={p.last_status}
                        staleAfterDays={p.stale_after_days}
                      />
                      <Badge>
                        {p.schedule_mode === 'interval'
                          ? `Every ${p.schedule_value || 6}h`
                          : p.schedule_mode === 'daily'
                            ? `Daily ${p.schedule_value}`
                            : p.schedule_mode === 'startup'
                              ? 'On open'
                              : 'Manual'}
                      </Badge>
                    </div>
                    <div className="mono muted">
                      {p.local_root} {isPushOnly ? '→' : '↔'} {p.remote_name}:{p.remote_path}
                    </div>
                    {(p.pending_upload_count > 0 || p.pending_download_count > 0) && (
                      <div className="row-wrap">
                        {p.pending_upload_count > 0 && (
                          <Badge tone="info">↑ {p.pending_upload_count} to upload</Badge>
                        )}
                        {!isPushOnly && p.pending_download_count > 0 && (
                          <Badge tone="info">↓ {p.pending_download_count} on Drive</Badge>
                        )}
                        <Badge>{formatBytes(p.pending_bytes)}</Badge>
                      </div>
                    )}
                    {p.last_error && <div style={{ color: 'var(--danger-text)', fontSize: 12 }}>{p.last_error}</div>}
                  </div>
                  <div className="row-wrap">
                    <button
                      type="button"
                      className="button"
                      disabled={isBusy}
                      onClick={() => void handleVerify(p.id, false)}
                    >
                      <ShieldCheck size={14} /> {busyKind === 'verify' ? 'Checking…' : 'Check Differences'}
                    </button>
                    <button
                      type="button"
                      className="button"
                      disabled={isBusy}
                      onClick={() => void handleSync(p, true)}
                    >
                      <CloudDownload size={14} /> {busyKind === 'restore' ? 'Restoring…' : 'Restore Missing…'}
                    </button>
                    <button
                      type="button"
                      className="button button-primary"
                      disabled={isBusy}
                      onClick={() => void handleSync(p, false)}
                    >
                      <CloudUpload size={14} />{' '}
                      {busyKind === 'sync'
                        ? isPushOnly
                          ? 'Uploading…'
                          : 'Syncing…'
                        : isPushOnly
                          ? 'Upload Now'
                          : 'Sync Now'}
                    </button>
                    <button
                      type="button"
                      className="button button-quiet"
                      disabled={isBusy || savingProfile}
                      onClick={() => openEditor(p)}
                    >
                      Edit
                    </button>
                    <button
                      type="button"
                      className="icon-button button-danger-quiet"
                      title="Remove profile"
                      disabled={isBusy || deletingId === p.id || savingProfile}
                      onClick={() => void handleDelete(p)}
                    >
                      <Trash2 size={14} />
                    </button>
                  </div>
                </div>

                {report && (
                  <div className="card-body" style={{ borderTop: '1px solid var(--border)', background: '#1e1e1e' }}>
                    <div className="row-between" style={{ marginBottom: 10 }}>
                      <div className="row-wrap">
                        <Badge tone="ok">
                          <CheckCircle2 size={12} /> {report.up_to_date_count.toLocaleString()} up to date
                        </Badge>
                        <Badge tone={report.missing_on_remote.length > 0 ? 'info' : 'muted'}>
                          ↑ {report.missing_on_remote.length} to upload
                        </Badge>
                        {isPushOnly ? (
                          <Badge>Upload Only (Drive downloads off)</Badge>
                        ) : (
                          <Badge tone={report.missing_on_local.length > 0 ? 'info' : 'muted'}>
                            ↓ {report.missing_on_local.length} new on Drive
                          </Badge>
                        )}
                        {report.backfill_updates.length > 0 && (
                          <Badge tone="ok">{report.backfill_updates.length} GPS updates</Badge>
                        )}
                        {report.tombstoned_local.length > 0 && (
                          <Badge>{report.tombstoned_local.length} removed locally (can Restore)</Badge>
                        )}
                        {report.conflicts.length > 0 && (
                          <Badge tone="danger">{report.conflicts.length} conflicts</Badge>
                        )}
                        {(report.cross_path_duplicates?.length ?? 0) > 0 && (
                          <Badge tone="warn">
                            {report.cross_path_duplicates.length} duplicate
                            {report.cross_path_duplicates.length === 1 ? '' : 's'} already on Drive (skipped)
                          </Badge>
                        )}
                        {report.duplicate_remote_paths.length > 0 && (
                          <Badge tone="warn">{report.duplicate_remote_paths.length} duplicate Drive paths</Badge>
                        )}
                      </div>
                      <div className="row">
                        {(report.missing_on_remote.length > 0 ||
                          report.missing_on_local.length > 0 ||
                          report.backfill_updates.length > 0) && (
                          <button
                            type="button"
                            className="button button-primary"
                            disabled={isBusy}
                            onClick={() => void handleSync(p, false)}
                          >
                            <CloudUpload size={13} /> {isPushOnly ? 'Upload Now' : 'Sync Differences'}
                          </button>
                        )}
                        <button
                          type="button"
                          className="button button-quiet"
                          disabled={isBusy}
                          onClick={() => void handleVerify(p.id, true)}
                        >
                          Deep Check (Full Scan)
                        </button>
                      </div>
                    </div>
                    {reportRows.length > 0 && (
                      <div className="data-table-wrap">
                        <table className="data-table">
                          <thead>
                            <tr>
                              <th>Action</th>
                              <th>Path</th>
                              <th>Size</th>
                              <th>Notes</th>
                            </tr>
                          </thead>
                          <tbody>
                            {reportRows
                              .slice(0, 150)
                              .map((d) => (
                                <tr key={`${d.direction}:${d.rel_path}`}>
                                  <td>
                                    <Badge
                                      tone={
                                        d.direction === 'conflict'
                                          ? 'danger'
                                          : d.direction === 'duplicate_elsewhere'
                                            ? 'warn'
                                            : d.direction === 'backfill_replace'
                                              ? 'ok'
                                              : 'info'
                                      }
                                    >
                                      {cloudActionLabel(d.direction)}
                                    </Badge>
                                  </td>
                                  <td className="mono">{d.rel_path}</td>
                                  <td className="mono tabular">
                                    {formatBytes(d.local_bytes ?? d.remote_bytes)}
                                  </td>
                                  <td className="muted">{d.note ?? '—'}</td>
                                </tr>
                              ))}
                          </tbody>
                        </table>
                        {reportRows.length > 150 && (
                          <div className="muted" style={{ fontSize: 12, marginTop: 6 }}>
                            Showing first 150 of {reportRows.length.toLocaleString()} difference(s) —{' '}
                            {reportRows.length - 150} more not listed here.{' '}
                            {isPushOnly
                              ? 'Use Upload Now — it processes all differences, not just the listed rows.'
                              : 'Use Sync Differences — it processes all differences, not just the listed rows.'}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
};
