import React, { useEffect, useState } from 'react';
import {
  CheckCircle2,
  Download,
  HardDrive,
  Plus,
  RefreshCw,
  ShieldCheck,
  Trash2,
} from 'lucide-react';
import { api, formatBytes, isTauri, pickDirectory } from '../../lib/tauri';
import { confirmAction, notifyError, notifyInfo, notifySuccess } from '../../store/feedback';
import { useSyncStore } from '../../store/useSyncStore';
import type { ExternalProfile, ExternalVerifyReport } from '../../types/api';
import { Dropdown } from '../Dropdown';
import {
  Badge,
  EjectIcon,
  EmptyState,
  FreshnessBadge,
  SectionTitle,
  ToggleRow,
  ViewHeader,
} from '../ui';

const BLANK_EXTERNAL: ExternalProfile = {
  id: '',
  name: 'External Drive Backup',
  local_root: '',
  volume_uuid: '',
  volume_label: '',
  relative_dest_path: 'Photo Backups',
  direction: 'two_way_additive',
  enabled: true,
  schedule_mode: 'on_connect',
  schedule_value: '12',
  schedule_action: 'check',
  write_marker_file: true,
  last_sync_at: null,
  last_verify_at: null,
  last_status: 'never',
  last_error: null,
  pending_push_count: 0,
  pending_pull_count: 0,
  pending_bytes: 0,
  stale_after_days: 14,
};

function externalVerifyStamp(p: ExternalProfile): string {
  return JSON.stringify([
    p.last_sync_at,
    p.last_verify_at,
    p.last_status,
    p.last_error,
    p.pending_push_count,
    p.pending_pull_count,
    p.pending_bytes,
  ]);
}

function driveActionLabel(direction: string): string {
  switch (direction) {
    case 'upload':
      return 'Copy to Drive';
    case 'download':
      return 'Copy from Drive';
    case 'backfill_replace':
      return 'GPS Update';
    case 'tombstone_restore':
      return 'Restore';
    case 'conflict':
      return 'Conflict';
    default:
      return direction.replace(/_/g, ' ');
  }
}

export const DriveBackupView: React.FC = () => {
  const externalProfiles = useSyncStore((s) => s.externalProfiles);
  const profilesLoadedFlag = useSyncStore((s) => s.profilesLoadedFlag);
  const volumesLoadedFlag = useSyncStore((s) => s.volumesLoadedFlag);
  const volumes = useSyncStore((s) => s.volumes);
  const refreshVolumes = useSyncStore((s) => s.refreshVolumes);
  const refreshProfiles = useSyncStore((s) => s.refreshProfiles);
  const refreshJobs = useSyncStore((s) => s.refreshJobs);

  const [editing, setEditing] = useState<ExternalProfile | null>(null);
  const [staleDaysText, setStaleDaysText] = useState('14');
  const [busyMap, setBusyMap] = useState<Record<string, 'verify' | 'sync'>>({});
  const [ejectingPath, setEjectingPath] = useState<string | null>(null);
  const [reports, setReports] = useState<Record<string, ExternalVerifyReport>>({});
  const [reportSyncStamps, setReportSyncStamps] = useState<Record<string, string>>({});

  // Strict volume match mirroring the backend (find_mounted_volume):
  // exactly-one candidate; synthetic label:/serial: UUIDs additionally
  // require the expected label. Hoisted function so effects can use it.
  function matchVolumeStrict(p: ExternalProfile, vols: typeof volumes) {
    const uuid = p.volume_uuid.trim();
    const label = p.volume_label.trim();
    const lower = uuid.toLowerCase();
    const synthetic = lower.startsWith('label:') || lower.startsWith('serial:');
    let expectedLabel: string | null = null;
    if (uuid.length > 6 && lower.startsWith('label:')) {
      const e = uuid.slice(6).trim();
      expectedLabel = e !== '' ? e : null;
    } else if (synthetic) {
      expectedLabel = label !== '' ? label : null;
    }
    // Mirror the backend fold exactly for the VOLUME side: ASCII-only
    // case fold, NO trim (backend compares raw volume fields; a Unicode
    // fold + trim here showed "Connected" for drives the backend rejects
    // on non-ASCII labels). The profile side keeps trim/lower above.
    const asciiFold = (s: string) => s.replace(/[A-Z]/g, (c) => c.toLowerCase());
    const matches = vols.filter((v) => {
      if (uuid) {
        return (
          asciiFold(v.volume_uuid) === lower &&
          (!synthetic ||
            (expectedLabel !== null && asciiFold(v.label) === expectedLabel.toLowerCase()))
        );
      }
      return Boolean(label) && asciiFold(v.label) === label.toLowerCase();
    });
    return matches.length === 1 ? matches[0] : undefined;
  }

  // Auto-invalidate stale verify reports when a background/pipeline/partial sync finishes
  // or when the external drive disconnects (skip while re-verify is in-flight to prevent flicker).
  useEffect(() => {
    setReports((prev) => {
      let changed = false;
      const next = { ...prev };
      for (const id of Object.keys(prev)) {
        // Skip invalidation while busy in EITHER mode: a stamp mismatch
        // landing mid-sync deleted the just-preserved conflicts report.
        if (busyMap[id]) continue;
        const p = externalProfiles.find((e) => e.id === id);
        const connected = p ? matchVolumeStrict(p, volumes) !== undefined : false;
        if (!p || !connected || externalVerifyStamp(p) !== reportSyncStamps[id]) {
          delete next[id];
          changed = true;
        }
      }
      return changed ? next : prev;
    });
  }, [externalProfiles, volumes, reportSyncStamps, busyMap]);

  const openEditor = (profile: ExternalProfile) => {
    setEditing(profile);
    setStaleDaysText(String(profile.stale_after_days || 14));
  };

  const openNewProfile = () => {
    // Never preselect an arbitrary drive: the user must explicitly pick the
    // exact volume chip so a profile cannot silently bind to the wrong drive.
    openEditor({ ...BLANK_EXTERNAL });
  };

  const setProfileBusy = (id: string, kind: 'verify' | 'sync' | null) => {
    setBusyMap((prev) => {
      if (!kind) {
        const next = { ...prev };
        delete next[id];
        return next;
      }
      return { ...prev, [id]: kind };
    });
  };

  const matchVolume = (p: ExternalProfile) => matchVolumeStrict(p, volumes);

  const [savingProfile, setSavingProfile] = useState(false);
  const [deletingId, setDeletingId] = useState<string | null>(null);

  const handleSave = async () => {
    if (!editing || savingProfile) return;
    if (deletingId && deletingId === editing.id) return;
    if (!editing.name.trim() || !editing.local_root.trim() || !editing.volume_label.trim()) {
      notifyError('Name, local root, and target external drive are required.');
      return;
    }
    if (!editing.volume_uuid.trim()) {
      notifyError('Pick the exact connected drive from the list before saving (label-only matching can grab the wrong drive).');
      return;
    }
    if (!editing.relative_dest_path.trim()) {
      notifyError('Backup folder path on the drive is required.');
      return;
    }
    if (
      editing.relative_dest_path.trim().startsWith('/') ||
      editing.relative_dest_path.trim().startsWith('\\') ||
      editing.relative_dest_path.split(/[\\/]/).some((s) => s === '..')
    ) {
      notifyError('Backup folder path must be relative to the drive root and contain no ".." segments.');
      return;
    }
    // '.' (or './') would flatten onto the whole drive root.
    if (!editing.relative_dest_path.split(/[\\/]/).some((s) => s !== '' && s !== '.')) {
      notifyError('Backup folder path must name a folder inside the drive, not the drive root itself.');
      return;
    }
    if (editing.schedule_mode === 'daily') {
      const m = /^([01]\d|2[0-3]):([0-5]\d)$/.exec(editing.schedule_value.trim());
      if (!m) {
        notifyError('Daily schedule time must use 24-hour HH:MM format (e.g., 20:00).');
        return;
      }
    } else if (editing.schedule_mode === 'interval') {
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
    try {
      const savedId = editing.id;
      // Merge fresh runtime fields from the store for an existing profile:
      // the editor snapshot's last_*/pending_* roll back underneath a save
      // (backend preservation is the backend owner's mirroring fix; the
      // frontend must not re-send stale runtime values either).
      const freshRuntime = savedId
        ? (() => {
            const fresh = useSyncStore
              .getState()
              .externalProfiles.find((e) => e.id === savedId);
            return fresh
              ? {
                  last_sync_at: fresh.last_sync_at,
                  last_verify_at: fresh.last_verify_at,
                  last_status: fresh.last_status,
                  last_error: fresh.last_error,
                  pending_push_count: fresh.pending_push_count,
                  pending_pull_count: fresh.pending_pull_count,
                  pending_bytes: fresh.pending_bytes,
                }
              : {};
          })()
        : {};
      await api.saveExternalProfile({
        ...editing,
        ...freshRuntime,
        local_root: editing.local_root.trim(),
        volume_uuid: editing.volume_uuid.trim(),
        volume_label: editing.volume_label.trim(),
        relative_dest_path: editing.relative_dest_path.trim(),
        schedule_value:
          editing.schedule_mode === 'interval'
            ? String(Number(editing.schedule_value.trim()))
            : editing.schedule_value.trim(),
        stale_after_days: parsedDays,
      });
      if (savedId) {
        setReports((prev) => {
          const next = { ...prev };
          delete next[savedId];
          return next;
        });
      }
      notifySuccess(`Saved external backup profile "${editing.name}".`);
      // Close only if the saved editor is still current (a replacement
      // editor opened mid-save must not be discarded).
      setEditing((cur) => (cur?.id === savedId ? null : cur));
      await refreshProfiles();
    } catch (err) {
      notifyError(err, 'Failed to save external profile');
    } finally {
      setSavingProfile(false);
    }
  };

  const handleVerify = async (profileId: string, deepMd5 = false) => {
    setProfileBusy(profileId, 'verify');
    try {
      const rep = await api.verifyExternal(profileId, deepMd5);
      const refreshed = await refreshProfiles();
      // Stamp from the store object (invalidation compares against it).
      const freshProfile =
        refreshed?.externalProfiles.find((e) => e.id === profileId) ??
        useSyncStore.getState().externalProfiles.find((e) => e.id === profileId);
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
        setReportSyncStamps((prev) => ({
          ...prev,
          [profileId]: externalVerifyStamp(freshProfile),
        }));
        setReports((prev) => ({ ...prev, [profileId]: rep }));
        if (!rep.volume_connected) {
          notifyError('External drive is not currently connected.');
        } else if (rep.conflicts.length > 0 || rep.backfill_updates.length > 0) {
          notifyInfo(
            `Verified: ${rep.up_to_date_count.toLocaleString()} up to date, ↑${rep.to_push.length} to drive, ↓${rep.to_pull.length} from drive (${rep.conflicts.length} conflict(s), ${rep.backfill_updates.length} GPS backfill(s) pending).`,
          );
        } else {
          notifySuccess(
            `Verified: ${rep.up_to_date_count.toLocaleString()} up to date, ↑${rep.to_push.length} to drive, ↓${rep.to_pull.length} from drive.`,
          );
        }
      } else {
        setReports((prev) => {
          const next = { ...prev };
          delete next[profileId];
          return next;
        });
        if (superseded) {
          notifyInfo('A newer sync or verify finished for this drive; refreshed drive status.');
        }
      }
    } catch (err) {
      notifyError(err, 'Verify failed');
    } finally {
      setProfileBusy(profileId, null);
    }
  };

  const handleSync = async (profile: ExternalProfile, restoreMode: boolean) => {
    if (restoreMode) {
      const ok = await confirmAction(
        `Restore missing local files from "${profile.volume_label}"?`,
        'Restore Missing Files',
        'Copies any files from this external drive that are not currently on this computer — including files you previously removed locally. Existing files will not be overwritten.',
      );
      if (!ok) return;
    }
    setProfileBusy(profile.id, 'sync');
    try {
      const res = await api.syncExternal(profile.id, restoreMode);
      const conflicts = res.conflicts_count ?? 0;
      const summary = `${restoreMode ? 'Restored' : 'Synced'} "${profile.name}": ↑${res.pushed_count} pushed, ↓${res.pulled_count} pulled${res.backfill_replaced_count > 0 ? `, ${res.backfill_replaced_count} GPS backfills replaced` : ''} (${formatBytes(res.bytes_transferred)})`;
      if (res.failed_count > 0) {
        notifyError(
          `${summary} — ${res.failed_count} file(s) failed${conflicts > 0 ? `, ${conflicts} conflict(s) skipped (run Check to see them)` : ''} (see Activity for details).`,
        );
      } else if (conflicts > 0) {
        notifyInfo(`${summary} — ${conflicts} conflict(s) were skipped and need review (run Check to see them).`);
      } else {
        notifySuccess(`${summary}.`);
      }
      if (conflicts === 0) {
        setReports((prev) => {
          const next = { ...prev };
          delete next[profile.id];
          return next;
        });
      }
      let refreshed = await refreshProfiles();
      if (!refreshed) refreshed = await refreshProfiles();
      if (conflicts > 0) {
        // Preserve the conflicts report across the profile refresh: restamp
        // from the LANDED refreshProfiles() return value (retry on null) —
        // stamping from a superseded getState() snapshot let the
        // invalidation effect delete the just-preserved report.
        const fresh = refreshed?.externalProfiles.find((e) => e.id === profile.id);
        if (fresh) {
          setReportSyncStamps((prev) => ({
            ...prev,
            [profile.id]: externalVerifyStamp(fresh),
          }));
        }
      }
      await refreshJobs();
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (msg.includes('follow-up pass has been queued')) {
        notifyInfo('A sync is already running for this drive; your pass was queued and will run automatically.');
      } else {
        notifyError(err, 'External drive sync failed');
      }
    } finally {
      setProfileBusy(profile.id, null);
    }
  };

  const handleEjectDrive = async (mountPath: string, label: string, profileId: string) => {
    if (ejectingPath) return;
    setEjectingPath(mountPath);
    try {
      await api.ejectVolume(mountPath);
      notifySuccess(`Safely ejected "${label}".`);
      setReports((prev) => {
        const next = { ...prev };
        delete next[profileId];
        return next;
      });
      await refreshVolumes();
    } catch (err) {
      notifyError(err, `Failed to eject "${label}"`);
    } finally {
      setEjectingPath(null);
    }
  };

  const handleDelete = async (profile: ExternalProfile) => {
    if (deletingId || savingProfile) return;
    const ok = await confirmAction(
      `Remove external profile "${profile.name}"?`,
      'Remove Profile',
      'Only removes the backup profile from TruongSync. No files on your PC or external drive are touched.',
    );
    if (!ok) return;
    setDeletingId(profile.id);
    try {
      await api.deleteExternalProfile(profile.id);
      setEditing((cur) => (cur?.id === profile.id ? null : cur));
      setReports((prev) => {
        const next = { ...prev };
        delete next[profile.id];
        return next;
      });
      notifySuccess(`Removed external profile "${profile.name}".`);
      await refreshProfiles();
    } catch (err) {
      notifyError(err, 'Failed to remove external profile');
    } finally {
      setDeletingId(null);
    }
  };

  return (
    <div className="view-content">
      <ViewHeader
        title="External Drive Backup"
        subtitle="Automatically recognizes your external SSD or hard drive across macOS and Windows. Safely backs up new shoots without ever deleting files."
        actions={
          <>
            <button type="button" className="button" onClick={() => void refreshVolumes()}>
              <RefreshCw size={14} /> Refresh Drives
            </button>
            <button type="button" className="button button-primary" disabled={savingProfile} onClick={openNewProfile}>
              <Plus size={14} /> Add Backup Drive
            </button>
          </>
        }
      />

      {editing && (
        <div className="card" style={{ marginBottom: 18 }}>
          <div className="card-body stack-md">
            <strong>{editing.id ? 'Edit Backup Drive' : 'Add External Backup Drive'}</strong>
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

            {isTauri() && !volumesLoadedFlag ? (
              <div className="muted">Checking drives…</div>
            ) : (
              volumes.length > 0 && (
                <div>
                  <div className="muted" style={{ marginBottom: 6 }}>
                    Choose a connected drive (TruongSync remembers this exact drive automatically):
                  </div>
                  <div className="row-wrap">
                    {volumes.map((v) => (
                      <button
                        key={v.mount_path}
                        type="button"
                        className={`chip-button ${
                          matchVolumeStrict(editing, volumes)?.mount_path === v.mount_path
                            ? 'is-selected'
                            : ''
                        }`}
                        onClick={() =>
                          setEditing({
                            ...editing,
                            volume_uuid: v.volume_uuid,
                            volume_label: v.label,
                          })
                        }
                      >
                        <HardDrive size={12} /> {v.label} ·{' '}
                        <span className="mono">{v.mount_path}</span> ({formatBytes(v.free_bytes)} free)
                      </button>
                    ))}
                  </div>
                </div>
              )
            )}

            <div className="grid-3">
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span className="row-between">
                  <span>Drive Name</span>
                  <Badge
                    tone={
                      editing.volume_uuid
                        ? matchVolumeStrict(editing, volumes)
                          ? 'ok'
                          : 'warn'
                        : 'warn'
                    }
                  >
                    {editing.volume_uuid
                      ? matchVolumeStrict(editing, volumes)
                        ? 'Exact drive matched'
                        : 'Saved exact ID — not uniquely matched now'
                      : 'Name match only'}
                  </Badge>
                </span>
                <input
                  className="text-input"
                  value={editing.volume_label}
                  onChange={(e) =>
                    setEditing({
                      ...editing,
                      volume_label: e.target.value,
                      volume_uuid: '',
                    })
                  }
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Folder Path on External Drive</span>
                <input
                  className="text-input mono"
                  value={editing.relative_dest_path}
                  onChange={(e) => setEditing({ ...editing, relative_dest_path: e.target.value })}
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Backup Mode</span>
                <Dropdown
                  label="Backup Mode"
                  disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])}
                  value={editing.direction}
                  options={[
                    ['two_way_additive', 'Two-Way Sync — Never Deletes (Best for Main PC)'],
                    ['push_only', 'Copy to Drive Only — Never Deletes (Best for Laptop)'],
                  ]}
                  onChange={(v) => setEditing({ ...editing, direction: v })}
                />
              </div>
            </div>

            <div className="grid-3">
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>When to Run</span>
                <Dropdown
                  label="When to Run"
                  disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])}
                  value={editing.schedule_mode}
                  options={[
                    ['on_connect', 'When drive is plugged in'],
                    ['manual', 'Manual only'],
                    ['interval', 'Every few hours (while plugged in)'],
                    ['daily', 'Daily at a set time (while plugged in)'],
                  ]}
                  onChange={(v) =>
                    setEditing({
                      ...editing,
                      schedule_mode: v,
                      schedule_value:
                        v === 'daily' && !editing.schedule_value.includes(':')
                          ? '20:00'
                          : v === 'interval' && editing.schedule_value.includes(':')
                            ? '12'
                            : editing.schedule_value,
                    })
                  }
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>When Triggered</span>
                <Dropdown
                  label="Action"
                  disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])}
                  value={editing.schedule_action}
                  options={[
                    ['check', 'Check & notify me'],
                    ['sync', 'Back up automatically'],
                  ]}
                  onChange={(v) => setEditing({ ...editing, schedule_action: v })}
                />
              </div>
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Warn If Not Backed Up For (Days)</span>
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
                    placeholder={editing.schedule_mode === 'daily' ? '20:00' : '12'}
                    onChange={(e) => setEditing({ ...editing, schedule_value: e.target.value })}
                  />
                </div>
              </div>
            )}

            <ToggleRow
              label="Run automatically when this drive connects"
              description="Turn off to pause automatic checks — you can still check or back up manually anytime."
              checked={editing.enabled}
              onChange={(v) => setEditing({ ...editing, enabled: v })}
            />

            <ToggleRow
              label='Save a "Last Sync" date text file on the drive'
              description="Creates a small timestamp file on the backup drive so you can see the last backup date in Finder or Explorer."
              checked={editing.write_marker_file}
              onChange={(v) => setEditing({ ...editing, write_marker_file: v })}
            />

            </fieldset>
            <div className="row" style={{ justifyContent: 'flex-end' }}>
              <button type="button" className="button" disabled={savingProfile} onClick={() => setEditing(null)}>
                Cancel
              </button>
              <button type="button" className="button button-primary" disabled={savingProfile || Boolean(editing.id && busyMap[editing.id])} onClick={() => void handleSave()}>
                Save Backup Drive
              </button>
            </div>
          </div>
        </div>
      )}

      <SectionTitle>Saved Backup Drives</SectionTitle>
      {externalProfiles.length === 0 ? (
        !profilesLoadedFlag ? (
          <EmptyState
            icon={<HardDrive size={28} strokeWidth={1.4} />}
            title="Loading backup drives…"
            description="Still loading your configured drives."
            actions={
              <button type="button" className="button" onClick={() => void refreshProfiles()}>
                <RefreshCw size={14} /> Retry
              </button>
            }
          />
        ) : (
        <EmptyState
          icon={<HardDrive size={28} strokeWidth={1.4} />}
          title="No external backup drives saved yet"
          description="Plug in your external SSD or hard drive and add it here so TruongSync remembers it and keeps your backups up to date."
          actions={
            <button type="button" className="button button-primary" disabled={savingProfile} onClick={openNewProfile}>
              <Plus size={14} /> Add Backup Drive
            </button>
          }
        />
        )
      ) : (
        <div className="stack-md">
          {externalProfiles.map((p) => {
            const vol = matchVolume(p);
            const rep = reports[p.id];
            const repRows = rep
              ? [...rep.conflicts, ...rep.backfill_updates, ...rep.to_pull, ...rep.to_push]
              : [];
            const busyKind = busyMap[p.id];
            const isBusy = Boolean(busyKind);
            // Same-mount eject in flight disables this profile's
            // Check/Restore/Sync actions; a busy same-mount sibling
            // disables this profile's Eject.
            const mountEjecting = Boolean(vol && ejectingPath === vol.mount_path);
            const sameMountBusy = vol
              ? externalProfiles.some(
                  (other) =>
                    Boolean(busyMap[other.id]) &&
                    matchVolumeStrict(other, volumes)?.mount_path === vol.mount_path,
                )
              : false;
            return (
              <div
                key={p.id}
                className="card"
                data-context-volume-path={vol?.mount_path}
                data-context-volume-label={vol?.label}
              >
                <div className="folder-row">
                  <div className="stack" style={{ gap: 4 }}>
                    <div className="row-wrap">
                      <strong style={{ fontSize: 14 }}>{p.name}</strong>
                      {!p.enabled && <Badge tone="warn">Paused</Badge>}
                      <Badge tone={vol ? 'ok' : 'muted'}>
                        {isTauri() && !volumesLoadedFlag
                          ? 'Checking…'
                          : vol
                            ? `Connected · ${formatBytes(vol.free_bytes)} free`
                            : 'Disconnected'}
                      </Badge>
                      <FreshnessBadge
                        lastSyncAt={p.last_sync_at}
                        lastVerifyAt={p.last_verify_at}
                        lastStatus={p.last_status}
                        staleAfterDays={p.stale_after_days}
                      />
                      <Badge>
                        {p.direction === 'two_way_additive' ? 'Two-Way Sync' : 'Copy to Drive Only'}
                      </Badge>
                    </div>
                    <div className="mono muted">
                      {p.local_root} {p.direction === 'push_only' ? '→' : '↔'} [{vol?.label ?? p.volume_label}]/{p.relative_dest_path}
                    </div>
                    {(p.pending_push_count > 0 || p.pending_pull_count > 0) && (
                      <div className="row-wrap">
                        {p.pending_push_count > 0 && (
                          <Badge tone="info">↑ {p.pending_push_count} to drive</Badge>
                        )}
                        {p.pending_pull_count > 0 && (
                          <Badge tone="info">↓ {p.pending_pull_count} from drive</Badge>
                        )}
                        {p.pending_bytes > 0 && <Badge>{formatBytes(p.pending_bytes)}</Badge>}
                      </div>
                    )}
                    {p.last_error && (
                      <div style={{ color: 'var(--danger-text)', fontSize: 12 }}>{p.last_error}</div>
                    )}
                  </div>
                  <div className="row-wrap">
                    <button
                      type="button"
                      className="button"
                      disabled={!vol || isBusy || mountEjecting}
                      onClick={() => void handleVerify(p.id, false)}
                    >
                      <ShieldCheck size={14} /> {busyKind === 'verify' ? 'Checking…' : 'Check Differences'}
                    </button>
                    <button
                      type="button"
                      className="button"
                      disabled={!vol || isBusy || mountEjecting}
                      onClick={() => void handleSync(p, true)}
                    >
                      <Download size={14} /> Restore Missing…
                    </button>
                    <button
                      type="button"
                      className="button button-primary"
                      disabled={!vol || isBusy || mountEjecting}
                      onClick={() => void handleSync(p, false)}
                    >
                      <HardDrive size={14} />{' '}
                      {busyKind === 'sync'
                        ? 'Syncing…'
                        : p.direction === 'push_only'
                          ? 'Back Up Now'
                          : 'Sync Now'}
                    </button>
                    {vol && (
                      <button
                        type="button"
                        className="button"
                        disabled={sameMountBusy || Boolean(ejectingPath)}
                        title={`Safely eject ${vol.label}`}
                        onClick={() => void handleEjectDrive(vol.mount_path, vol.label, p.id)}
                      >
                        <EjectIcon size={13} />{' '}
                        {ejectingPath === vol.mount_path ? 'Ejecting…' : 'Eject'}
                      </button>
                    )}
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

                {rep && vol && rep.volume_connected && (
                  <div className="card-body" style={{ borderTop: '1px solid var(--border)', background: '#1e1e1e' }}>
                    <div className="row-between" style={{ marginBottom: 10 }}>
                      <div className="row-wrap">
                        <Badge tone="ok">
                          <CheckCircle2 size={12} /> {rep.up_to_date_count.toLocaleString()} up to date
                        </Badge>
                        <Badge tone={rep.to_push.length > 0 ? 'info' : 'muted'}>
                          ↑ {rep.to_push.length} to drive
                        </Badge>
                        <Badge tone={rep.to_pull.length > 0 ? 'info' : 'muted'}>
                          ↓ {rep.to_pull.length} from drive
                        </Badge>
                        {rep.backfill_updates.length > 0 && (
                          <Badge tone="ok">{rep.backfill_updates.length} GPS updates</Badge>
                        )}
                        {rep.tombstoned_local.length > 0 && (
                          <Badge>{rep.tombstoned_local.length} removed locally (can Restore)</Badge>
                        )}
                        {rep.conflicts.length > 0 && (
                          <Badge tone="danger">{rep.conflicts.length} conflicts</Badge>
                        )}
                        <Badge>{formatBytes(rep.pending_bytes)} pending</Badge>
                      </div>
                      <div className="row">
                        {(rep.to_push.length > 0 ||
                          rep.to_pull.length > 0 ||
                          rep.backfill_updates.length > 0) && (
                          <button
                            type="button"
                            className="button button-primary"
                            disabled={!vol || isBusy || mountEjecting}
                            onClick={() => void handleSync(p, false)}
                          >
                            <HardDrive size={13} />{' '}
                            {p.direction === 'push_only' ? 'Back Up Differences' : 'Sync Differences'}
                          </button>
                        )}
                        <button
                          type="button"
                          className="button button-quiet"
                          disabled={!vol || isBusy || mountEjecting}
                          onClick={() => void handleVerify(p.id, true)}
                        >
                          Deep Check (Full Scan)
                        </button>
                      </div>
                    </div>
                    {(rep.to_push.length > 0 ||
                      rep.to_pull.length > 0 ||
                      rep.backfill_updates.length > 0 ||
                      rep.conflicts.length > 0) && (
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
                            {repRows
                              .slice(0, 150)
                              .map((d) => (
                                <tr key={`${d.direction}:${d.rel_path}`}>
                                  <td>
                                    <Badge
                                      tone={
                                        d.direction === 'conflict'
                                          ? 'danger'
                                          : d.direction === 'backfill_replace'
                                            ? 'ok'
                                            : 'info'
                                      }
                                    >
                                      {driveActionLabel(d.direction)}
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
                        {repRows.length > 150 && (
                          <div className="muted" style={{ fontSize: 12, marginTop: 6 }}>
                            Showing first 150 of {repRows.length.toLocaleString()} difference(s) —{' '}
                            {repRows.length - 150} more not listed here.{' '}
                            {p.direction === 'push_only'
                              ? 'Back Up Now processes all differences, not just the listed rows.'
                              : 'Sync Now processes all differences, not just the listed rows.'}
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
