pub mod models;

use anyhow::{Context, Result};
use chrono::Utc;
use models::*;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

const MIGRATION_0001: &str = include_str!("../migrations/0001_initial.sql");
const MIGRATION_0002: &str = include_str!("../migrations/0002_backfill_targets.sql");
const MIGRATION_0003: &str = include_str!("../migrations/0003_cloud_direction.sql");
const MIGRATION_0004: &str = include_str!("../migrations/0004_gps_copies.sql");
const MIGRATION_0005: &str = include_str!("../migrations/0005_restored_sidecars.sql");

/// Runs kept in the Activity history; older ones are dropped when the app starts.
const KEPT_JOB_HISTORY: i64 = 500;

#[derive(Clone)]
pub struct DbHandle {
    conn: Arc<Mutex<Connection>>,
}

pub fn backup_folder(path: &str) -> String {
    path.trim()
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Compare the relative destination exactly as it is joined to the mounted volume.
pub fn drive_destination(path: &str) -> String {
    path.trim()
        .split(['/', '\\'])
        .filter(|part| {
            matches!(
                Path::new(part).components().next(),
                Some(std::path::Component::Normal(_))
            )
        })
        .map(|part| {
            if cfg!(windows) {
                part.trim_end_matches(['.', ' '])
            } else {
                part
            }
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

fn drive_folder(path: &str) -> String {
    let folder = drive_destination(path);
    if cfg!(windows) {
        folder.to_lowercase()
    } else {
        folder
    }
}

// Restore checks belong to the backup. A new local folder invalidates the
// local timestamp shortcut, but keeps the verified sizes, hashes and deletions.
fn reset_profile_history(
    tx: &Connection,
    kind: &str,
    id: &str,
    backup_changed: bool,
) -> Result<()> {
    if backup_changed {
        tx.execute(
            "DELETE FROM sync_manifest WHERE profile_kind = ?1 AND profile_id = ?2",
            params![kind, id],
        )?;
        tx.execute(
            "DELETE FROM intentional_update_applied WHERE profile_kind = ?1 AND profile_id = ?2",
            params![kind, id],
        )?;
    } else {
        tx.execute(
            "UPDATE sync_manifest SET mtime_unix = 0 WHERE profile_kind = ?1 AND profile_id = ?2",
            params![kind, id],
        )?;
    }
    Ok(())
}

impl DbHandle {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite db at {}", path.display()))?;
        // Set busy_timeout BEFORE journal_mode=WAL so concurrent opens never fail immediately with SQLITE_BUSY.
        conn.pragma_update(None, "busy_timeout", 5000)?;
        let active_mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        let sync_mode = if active_mode.eq_ignore_ascii_case("wal") {
            "NORMAL"
        } else {
            "FULL"
        };
        conn.pragma_update(None, "synchronous", sync_mode)?;
        conn.pragma_update(None, "cache_size", -16000)?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        let _ = conn.pragma_update(None, "mmap_size", 67_108_864i64);
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let handle = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        handle.migrate()?;
        handle.ensure_defaults()?;
        handle.recover_stale_running_jobs()?;
        let _ = handle.prune_old_jobs(KEPT_JOB_HISTORY);
        Ok(handle)
    }

    /// Opens an existing SQLite database strictly read-only without running migrations,
    /// default seeding, or stale-job recovery (safe for short-lived LaunchAgent helpers).
    pub fn open_readonly(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("failed to open SQLite db read-only at {}", path.display()))?;
        let _ = conn.pragma_update(None, "busy_timeout", 2000);
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Keeps the newest `keep` runs and drops older ones (their items go with them). Import and
    /// geotag runs store every file path in `summary_json`, so without this the database grows
    /// with every shoot forever, while the Activity view only ever shows the latest 100 runs.
    fn prune_old_jobs(&self, keep: i64) -> Result<usize> {
        let conn = self.conn.lock();
        Ok(conn.execute(
            "DELETE FROM jobs WHERE status != 'running' AND id IN (
                SELECT id FROM jobs ORDER BY started_at DESC LIMIT -1 OFFSET ?1
             )",
            params![keep],
        )?)
    }

    fn recover_stale_running_jobs(&self) -> Result<()> {
        let conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE jobs
             SET status = 'interrupted',
                 finished_at = COALESCE(finished_at, ?1),
                 error_message = COALESCE(error_message, 'Interrupted by application exit or crash')
             WHERE status = 'running'",
            params![now],
        )?;
        Ok(())
    }

    fn migrate(&self) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
        )?;
        let migrations: &[(i64, &str)] = &[
            (1, MIGRATION_0001),
            (2, MIGRATION_0002),
            (3, MIGRATION_0003),
            (4, MIGRATION_0004),
            (5, MIGRATION_0005),
        ];
        for (ver, sql) in migrations {
            let applied: Option<i64> = tx
                .query_row(
                    "SELECT version FROM schema_migrations WHERE version = ?1",
                    params![ver],
                    |r| r.get(0),
                )
                .optional()?;
            if applied.is_none() {
                tx.execute_batch(sql)?;
                tx.execute(
                    "INSERT OR IGNORE INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
                    params![ver, Utc::now().to_rfc3339()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    fn ensure_defaults(&self) -> Result<()> {
        let presets = self.list_import_presets()?;
        if presets.is_empty() {
            let defaults = self.load_settings().unwrap_or_default();
            self.upsert_import_preset(&ImportPreset {
                id: "default-photo-dump".into(),
                name: "Photography Default (Year / Category / Shoot M-dd / RAW·JPEG·VID)".into(),
                root_path: defaults.default_import_root,
                folder_template: defaults.folder_template,
                date_format: defaults.date_format,
                raw_folder: defaults.raw_folder_name,
                jpeg_folder: defaults.jpeg_folder_name,
                video_folder: defaults.video_folder_name,
                default_categories: defaults.default_categories,
                transfer_mode: defaults.transfer_mode,
                auto_geotag: false,
                auto_cloud_sync: true,
                auto_external_sync: false,
                eject_after: defaults.eject_after_move,
                is_default: true,
            })?;
        }
        Ok(())
    }

    // ── Settings ─────────────────────────────────────────────────────────────

    pub fn load_settings(&self) -> Result<AppSettings> {
        let conn = self.conn.lock();
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM settings WHERE key = 'app_settings'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match raw {
            Some(s) => match serde_json::from_str::<AppSettings>(&s) {
                Ok(parsed) => Ok(parsed),
                Err(err) => {
                    tracing::error!(error = %err, "failed to deserialize app_settings; returning defaults");
                    Ok(AppSettings::default())
                }
            },
            None => Ok(AppSettings::default()),
        }
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let json = serde_json::to_string(settings)?;
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO settings (key, value_json, updated_at) VALUES ('app_settings', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
            params![json, now],
        )?;
        // Keep the built-in default preset aligned with Import Defaults edited in Settings.
        tx.execute(
            "UPDATE import_presets SET
                root_path = ?1,
                folder_template = ?2,
                date_format = ?3,
                raw_folder = ?4,
                jpeg_folder = ?5,
                video_folder = ?6,
                default_categories_json = ?7,
                transfer_mode = ?8,
                eject_after = ?9,
                updated_at = ?10
             WHERE id = 'default-photo-dump'",
            params![
                settings.default_import_root,
                settings.folder_template,
                settings.date_format,
                settings.raw_folder_name,
                settings.jpeg_folder_name,
                settings.video_folder_name,
                serde_json::to_string(&settings.default_categories)?,
                settings.transfer_mode,
                settings.eject_after_move as i64,
                now,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ── Import Presets ───────────────────────────────────────────────────────

    pub fn list_import_presets(&self) -> Result<Vec<ImportPreset>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder, video_folder,
                    default_categories_json, transfer_mode, auto_geotag, auto_cloud_sync, auto_external_sync,
                    eject_after, is_default
             FROM import_presets ORDER BY is_default DESC, name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let cats_raw: String = r.get(8)?;
            let default_categories: Vec<String> =
                serde_json::from_str(&cats_raw).unwrap_or_default();
            Ok(ImportPreset {
                id: r.get(0)?,
                name: r.get(1)?,
                root_path: r.get(2)?,
                folder_template: r.get(3)?,
                date_format: r.get(4)?,
                raw_folder: r.get(5)?,
                jpeg_folder: r.get(6)?,
                video_folder: r.get(7)?,
                default_categories,
                transfer_mode: r.get(9)?,
                auto_geotag: r.get::<_, i64>(10)? != 0,
                auto_cloud_sync: r.get::<_, i64>(11)? != 0,
                auto_external_sync: r.get::<_, i64>(12)? != 0,
                eject_after: r.get::<_, i64>(13)? != 0,
                is_default: r.get::<_, i64>(14)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn upsert_import_preset(&self, preset: &ImportPreset) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = if preset.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            preset.id.clone()
        };
        if preset.is_default {
            tx.execute("UPDATE import_presets SET is_default = 0", [])?;
        }
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO import_presets (
                id, name, root_path, folder_template, date_format, raw_folder, jpeg_folder, video_folder,
                default_categories_json, transfer_mode, auto_geotag, auto_cloud_sync, auto_external_sync,
                eject_after, is_default, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name, root_path=excluded.root_path, folder_template=excluded.folder_template,
                date_format=excluded.date_format, raw_folder=excluded.raw_folder, jpeg_folder=excluded.jpeg_folder,
                video_folder=excluded.video_folder, default_categories_json=excluded.default_categories_json,
                transfer_mode=excluded.transfer_mode, auto_geotag=excluded.auto_geotag,
                auto_cloud_sync=excluded.auto_cloud_sync, auto_external_sync=excluded.auto_external_sync,
                eject_after=excluded.eject_after, is_default=excluded.is_default, updated_at=excluded.updated_at",
            params![
                id,
                preset.name,
                preset.root_path,
                preset.folder_template,
                preset.date_format,
                preset.raw_folder,
                preset.jpeg_folder,
                preset.video_folder,
                serde_json::to_string(&preset.default_categories)?,
                preset.transfer_mode,
                preset.auto_geotag as i64,
                preset.auto_cloud_sync as i64,
                preset.auto_external_sync as i64,
                preset.eject_after as i64,
                preset.is_default as i64,
                now,
            ],
        )?;
        // Keep `app_settings` aligned when the built-in default preset is edited directly
        // so subsequent `save_settings` / auto-launch toggles never revert preset edits.
        if id == "default-photo-dump" {
            let mut settings: AppSettings = tx
                .query_row(
                    "SELECT value_json FROM settings WHERE key = 'app_settings'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default();
            settings.default_import_root = preset.root_path.clone();
            settings.folder_template = preset.folder_template.clone();
            settings.date_format = preset.date_format.clone();
            settings.raw_folder_name = preset.raw_folder.clone();
            settings.jpeg_folder_name = preset.jpeg_folder.clone();
            settings.video_folder_name = preset.video_folder.clone();
            if !preset.default_categories.is_empty() {
                settings.default_categories = preset.default_categories.clone();
            }
            settings.transfer_mode = preset.transfer_mode.clone();
            settings.eject_after_move = preset.eject_after;
            let json = serde_json::to_string(&settings)?;
            tx.execute(
                "INSERT INTO settings (key, value_json, updated_at) VALUES ('app_settings', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                params![json, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_import_preset(&self, id: &str) -> Result<()> {
        if id == "default-photo-dump" {
            anyhow::bail!("The built-in default preset cannot be deleted.");
        }
        let conn = self.conn.lock();
        conn.execute("DELETE FROM import_presets WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ── Cloud Profiles ───────────────────────────────────────────────────────

    pub fn list_cloud_profiles(&self) -> Result<Vec<CloudProfile>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, local_root, remote_name, remote_path, direction, enabled, schedule_mode,
                    schedule_value, schedule_action, last_sync_at, last_verify_at, last_status,
                    last_error, pending_upload_count, pending_download_count, pending_bytes, stale_after_days
             FROM cloud_profiles ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CloudProfile {
                id: r.get(0)?,
                name: r.get(1)?,
                local_root: r.get(2)?,
                remote_name: r.get(3)?,
                remote_path: r.get(4)?,
                direction: r.get(5)?,
                enabled: r.get::<_, i64>(6)? != 0,
                schedule_mode: r.get(7)?,
                schedule_value: r.get(8)?,
                schedule_action: r.get(9)?,
                last_sync_at: r.get(10)?,
                last_verify_at: r.get(11)?,
                last_status: r.get(12)?,
                last_error: r.get(13)?,
                pending_upload_count: r.get(14)?,
                pending_download_count: r.get(15)?,
                pending_bytes: r.get(16)?,
                stale_after_days: r.get(17)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_cloud_profile(&self, id: &str) -> Result<Option<CloudProfile>> {
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT id, name, local_root, remote_name, remote_path, direction, enabled, schedule_mode,
                        schedule_value, schedule_action, last_sync_at, last_verify_at, last_status,
                        last_error, pending_upload_count, pending_download_count, pending_bytes, stale_after_days
                 FROM cloud_profiles WHERE id = ?1",
                params![id],
                |r| {
                    Ok(CloudProfile {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        local_root: r.get(2)?,
                        remote_name: r.get(3)?,
                        remote_path: r.get(4)?,
                        direction: r.get(5)?,
                        enabled: r.get::<_, i64>(6)? != 0,
                        schedule_mode: r.get(7)?,
                        schedule_value: r.get(8)?,
                        schedule_action: r.get(9)?,
                        last_sync_at: r.get(10)?,
                        last_verify_at: r.get(11)?,
                        last_status: r.get(12)?,
                        last_error: r.get(13)?,
                        pending_upload_count: r.get(14)?,
                        pending_download_count: r.get(15)?,
                        pending_bytes: r.get(16)?,
                        stale_after_days: r.get(17)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_cloud_profile(&self, p: &CloudProfile) -> Result<String> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = if p.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            p.id.clone()
        };
        let direction = if p.direction == "push_only" {
            "push_only"
        } else {
            "two_way_additive"
        };
        let existing_target: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT local_root, remote_name, remote_path, direction FROM cloud_profiles WHERE id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let local_changed = existing_target
            .as_ref()
            .is_some_and(|(lr, ..)| Path::new(lr) != Path::new(&p.local_root));
        let target_changed = existing_target.as_ref().is_some_and(|(_, rn, rp, _)| {
            rn.trim().trim_end_matches(':') != p.remote_name.trim().trim_end_matches(':')
                || backup_folder(rp) != backup_folder(&p.remote_path)
        });
        let direction_changed = existing_target
            .as_ref()
            .is_some_and(|(_, _, _, dir)| dir != direction);
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO cloud_profiles (
                id, name, local_root, remote_name, remote_path, direction, enabled, schedule_mode,
                schedule_value, schedule_action, last_sync_at, last_verify_at, last_status,
                last_error, pending_upload_count, pending_download_count, pending_bytes, stale_after_days, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name, local_root=excluded.local_root, remote_name=excluded.remote_name,
                remote_path=excluded.remote_path, direction=excluded.direction, enabled=excluded.enabled,
                schedule_mode=excluded.schedule_mode, schedule_value=excluded.schedule_value,
                schedule_action=excluded.schedule_action, stale_after_days=excluded.stale_after_days,
                updated_at=excluded.updated_at",
            params![
                id,
                p.name,
                p.local_root,
                p.remote_name,
                p.remote_path,
                direction,
                p.enabled as i64,
                p.schedule_mode,
                p.schedule_value,
                p.schedule_action,
                p.last_sync_at,
                p.last_verify_at,
                p.last_status,
                p.last_error,
                p.pending_upload_count,
                p.pending_download_count,
                p.pending_bytes,
                p.stale_after_days,
                now,
            ],
        )?;
        if target_changed || local_changed {
            reset_profile_history(&tx, "cloud", &id, target_changed)?;
            tx.execute(
                "UPDATE cloud_profiles SET
                    last_sync_at = NULL, last_verify_at = NULL, last_status = 'never',
                    last_error = NULL, pending_upload_count = 0, pending_download_count = 0, pending_bytes = 0
                 WHERE id = ?1",
                params![&id],
            )?;
        } else if direction_changed {
            tx.execute(
                "UPDATE cloud_profiles SET
                    last_verify_at = NULL, pending_upload_count = 0, pending_download_count = 0, pending_bytes = 0
                 WHERE id = ?1",
                params![&id],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_cloud_freshness(
        &self,
        id: &str,
        synced: bool,
        verified: bool,
        status: &str,
        error: Option<&str>,
        pending_upload: i64,
        pending_download: i64,
        pending_bytes: i64,
    ) -> Result<()> {
        let conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE cloud_profiles SET
                last_sync_at = CASE WHEN ?2 THEN ?1 ELSE last_sync_at END,
                last_verify_at = CASE WHEN ?3 THEN ?1 ELSE last_verify_at END,
                last_status = ?4,
                last_error = ?5,
                pending_upload_count = ?6,
                pending_download_count = ?7,
                pending_bytes = ?8,
                updated_at = ?1
             WHERE id = ?9",
            params![
                now,
                synced as i64,
                verified as i64,
                status,
                error,
                pending_upload,
                pending_download,
                pending_bytes,
                id
            ],
        )?;
        Ok(())
    }

    /// The last cloud scan didn't include newly imported files. Preserve any
    /// existing error or review state until a fresh pass can verify the folder.
    pub fn mark_cloud_changes_pending(&self, id: &str) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE cloud_profiles SET last_status='behind', updated_at=?1
             WHERE id=?2 AND last_status='up_to_date'",
            params![Utc::now().to_rfc3339(), id],
        )?;
        Ok(())
    }

    pub fn delete_cloud_profile(&self, id: &str) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM cloud_profiles WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM sync_manifest WHERE profile_kind = 'cloud' AND profile_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM intentional_update_applied WHERE profile_kind = 'cloud' AND profile_id = ?1",
            params![id],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ── External Profiles ────────────────────────────────────────────────────

    pub fn list_external_profiles(&self) -> Result<Vec<ExternalProfile>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, name, local_root, volume_uuid, volume_label, relative_dest_path, direction,
                    enabled, schedule_mode, schedule_value, schedule_action, write_marker_file,
                    last_sync_at, last_verify_at, last_status, last_error, pending_push_count,
                    pending_pull_count, pending_bytes, stale_after_days
             FROM external_profiles ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ExternalProfile {
                id: r.get(0)?,
                name: r.get(1)?,
                local_root: r.get(2)?,
                volume_uuid: r.get(3)?,
                volume_label: r.get(4)?,
                relative_dest_path: r.get(5)?,
                direction: r.get(6)?,
                enabled: r.get::<_, i64>(7)? != 0,
                schedule_mode: r.get(8)?,
                schedule_value: r.get(9)?,
                schedule_action: r.get(10)?,
                write_marker_file: r.get::<_, i64>(11)? != 0,
                last_sync_at: r.get(12)?,
                last_verify_at: r.get(13)?,
                last_status: r.get(14)?,
                last_error: r.get(15)?,
                pending_push_count: r.get(16)?,
                pending_pull_count: r.get(17)?,
                pending_bytes: r.get(18)?,
                stale_after_days: r.get(19)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_external_profile(&self, id: &str) -> Result<Option<ExternalProfile>> {
        let conn = self.conn.lock();
        let row = conn
            .query_row(
                "SELECT id, name, local_root, volume_uuid, volume_label, relative_dest_path, direction,
                        enabled, schedule_mode, schedule_value, schedule_action, write_marker_file,
                        last_sync_at, last_verify_at, last_status, last_error, pending_push_count,
                        pending_pull_count, pending_bytes, stale_after_days
                 FROM external_profiles WHERE id = ?1",
                params![id],
                |r| {
                    Ok(ExternalProfile {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        local_root: r.get(2)?,
                        volume_uuid: r.get(3)?,
                        volume_label: r.get(4)?,
                        relative_dest_path: r.get(5)?,
                        direction: r.get(6)?,
                        enabled: r.get::<_, i64>(7)? != 0,
                        schedule_mode: r.get(8)?,
                        schedule_value: r.get(9)?,
                        schedule_action: r.get(10)?,
                        write_marker_file: r.get::<_, i64>(11)? != 0,
                        last_sync_at: r.get(12)?,
                        last_verify_at: r.get(13)?,
                        last_status: r.get(14)?,
                        last_error: r.get(15)?,
                        pending_push_count: r.get(16)?,
                        pending_pull_count: r.get(17)?,
                        pending_bytes: r.get(18)?,
                        stale_after_days: r.get(19)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn upsert_external_profile(&self, p: &ExternalProfile) -> Result<String> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = if p.id.trim().is_empty() {
            Uuid::new_v4().to_string()
        } else {
            p.id.clone()
        };
        let existing_target: Option<(String, String, String, String)> = tx
            .query_row(
                "SELECT local_root, volume_uuid, volume_label, relative_dest_path FROM external_profiles WHERE id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let local_changed = existing_target
            .as_ref()
            .is_some_and(|(lr, ..)| Path::new(lr) != Path::new(&p.local_root));
        let target_changed = existing_target.is_some_and(|(_, vu, vl, rd)| {
            !vu.eq_ignore_ascii_case(&p.volume_uuid)
                || (vu.is_empty() && !vl.eq_ignore_ascii_case(&p.volume_label))
                || drive_folder(&rd) != drive_folder(&p.relative_dest_path)
        });
        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO external_profiles (
                id, name, local_root, volume_uuid, volume_label, relative_dest_path, direction,
                enabled, schedule_mode, schedule_value, schedule_action, write_marker_file,
                last_sync_at, last_verify_at, last_status, last_error, pending_push_count,
                pending_pull_count, pending_bytes, stale_after_days, updated_at
            ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)
            ON CONFLICT(id) DO UPDATE SET
                name=excluded.name, local_root=excluded.local_root, volume_uuid=excluded.volume_uuid,
                volume_label=excluded.volume_label, relative_dest_path=excluded.relative_dest_path,
                direction=excluded.direction, enabled=excluded.enabled, schedule_mode=excluded.schedule_mode,
                schedule_value=excluded.schedule_value, schedule_action=excluded.schedule_action,
                write_marker_file=excluded.write_marker_file, stale_after_days=excluded.stale_after_days,
                updated_at=excluded.updated_at",
            params![
                id,
                p.name,
                p.local_root,
                p.volume_uuid,
                p.volume_label,
                p.relative_dest_path,
                p.direction,
                p.enabled as i64,
                p.schedule_mode,
                p.schedule_value,
                p.schedule_action,
                p.write_marker_file as i64,
                p.last_sync_at,
                p.last_verify_at,
                p.last_status,
                p.last_error,
                p.pending_push_count,
                p.pending_pull_count,
                p.pending_bytes,
                p.stale_after_days,
                now,
            ],
        )?;
        if target_changed || local_changed {
            reset_profile_history(&tx, "external", &id, target_changed)?;
            tx.execute(
                "UPDATE external_profiles SET
                    last_sync_at = NULL, last_verify_at = NULL, last_status = 'never',
                    last_error = NULL, pending_push_count = 0, pending_pull_count = 0, pending_bytes = 0
                 WHERE id = ?1",
                params![&id],
            )?;
        }
        tx.commit()?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_external_freshness(
        &self,
        id: &str,
        synced: bool,
        verified: bool,
        status: &str,
        error: Option<&str>,
        pending_push: i64,
        pending_pull: i64,
        pending_bytes: i64,
    ) -> Result<()> {
        let conn = self.conn.lock();
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE external_profiles SET
                last_sync_at = CASE WHEN ?2 THEN ?1 ELSE last_sync_at END,
                last_verify_at = CASE WHEN ?3 THEN ?1 ELSE last_verify_at END,
                last_status = ?4,
                last_error = ?5,
                pending_push_count = ?6,
                pending_pull_count = ?7,
                pending_bytes = ?8,
                updated_at = ?1
             WHERE id = ?9",
            params![
                now,
                synced as i64,
                verified as i64,
                status,
                error,
                pending_push,
                pending_pull,
                pending_bytes,
                id
            ],
        )?;
        Ok(())
    }

    pub fn delete_external_profile(&self, id: &str) -> Result<()> {
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM external_profiles WHERE id = ?1", params![id])?;
        tx.execute(
            "DELETE FROM sync_manifest WHERE profile_kind = 'external' AND profile_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM intentional_update_applied WHERE profile_kind = 'external' AND profile_id = ?1",
            params![id],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ── Sync Manifest & Tombstones ───────────────────────────────────────────

    pub fn load_manifest_map(
        &self,
        profile_kind: &str,
        profile_id: &str,
    ) -> Result<HashMap<String, ManifestEntry>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT profile_kind, profile_id, rel_path, size_bytes, md5_hash, mtime_unix, state
             FROM sync_manifest WHERE profile_kind = ?1 AND profile_id = ?2",
        )?;
        let rows = stmt.query_map(params![profile_kind, profile_id], |r| {
            Ok(ManifestEntry {
                profile_kind: r.get(0)?,
                profile_id: r.get(1)?,
                rel_path: r.get(2)?,
                size_bytes: r.get(3)?,
                md5_hash: r.get(4)?,
                mtime_unix: r.get(5)?,
                state: r.get(6)?,
            })
        })?;
        let mut map = HashMap::new();
        for entry in rows {
            let e = entry?;
            map.insert(e.rel_path.clone(), e);
        }
        Ok(map)
    }

    pub fn upsert_manifest_entries(&self, entries: &[ManifestEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "INSERT INTO sync_manifest (profile_kind, profile_id, rel_path, size_bytes, md5_hash, mtime_unix, state, updated_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                 ON CONFLICT(profile_kind, profile_id, rel_path) DO UPDATE SET
                    size_bytes=excluded.size_bytes,
                    md5_hash=CASE
                        WHEN excluded.md5_hash IS NOT NULL THEN excluded.md5_hash
                        WHEN sync_manifest.size_bytes = excluded.size_bytes AND sync_manifest.mtime_unix = excluded.mtime_unix THEN sync_manifest.md5_hash
                        ELSE NULL
                    END,
                    mtime_unix=excluded.mtime_unix,
                    state=excluded.state,
                    updated_at=excluded.updated_at",
            )?;
            for e in entries {
                let norm_md5 = e
                    .md5_hash
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                stmt.execute(params![
                    e.profile_kind,
                    e.profile_id,
                    normalize_rel_path(&e.rel_path),
                    e.size_bytes,
                    norm_md5,
                    e.mtime_unix,
                    e.state,
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn rename_manifest_path(&self, old: &ManifestEntry, new_path: &str) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE sync_manifest SET rel_path = ?4
             WHERE profile_kind = ?1 AND profile_id = ?2 AND rel_path = ?3",
            params![old.profile_kind, old.profile_id, old.rel_path, new_path],
        )?;
        Ok(())
    }

    // A different backup of the same library may be the only one that saw a deletion.
    pub fn deleted_sidecars(&self) -> Result<Vec<(String, String, String, String)>> {
        let conn = self.conn.lock();
        // Start with the small profile lists so SQLite uses the full manifest index.
        let mut stmt = conn.prepare(
            "SELECT p.kind, p.id, p.local_root, m.rel_path
             FROM (SELECT 'cloud' AS kind, id, local_root FROM cloud_profiles
                   UNION ALL SELECT 'external', id, local_root FROM external_profiles) p
             CROSS JOIN sync_manifest m
             WHERE m.profile_kind = p.kind AND m.profile_id = p.id
               AND m.state = 'local_tombstone' AND m.rel_path LIKE '%.xmp'",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_sidecar_returned(&self, kind: &str, id: &str, rel: &str) -> Result<()> {
        self.conn.lock().execute(
            "UPDATE sync_manifest SET state = 'conflict'
             WHERE profile_kind = ?1 AND profile_id = ?2 AND rel_path = ?3 AND state = 'local_tombstone'",
            params![kind, id, rel],
        )?;
        Ok(())
    }

    pub fn remember_restored_sidecar(&self, path: &str, hash: &str) -> Result<()> {
        self.conn.lock().execute(
            "INSERT INTO restored_sidecars(path, md5_hash) VALUES (?1, ?2)
             ON CONFLICT(path) DO UPDATE SET md5_hash = excluded.md5_hash",
            params![path, hash],
        )?;
        Ok(())
    }

    pub fn is_restored_sidecar(&self, path: &str, hash: &str) -> Result<bool> {
        Ok(self.conn.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM restored_sidecars WHERE path = ?1 AND md5_hash = ?2)",
            params![path, hash],
            |row| row.get(0),
        )?)
    }

    pub fn clear_previous_restore(&self, path: &str, synced_hash: &str) -> Result<()> {
        self.conn.lock().execute(
            "DELETE FROM restored_sidecars WHERE path = ?1 AND md5_hash <> ?2",
            params![path, synced_hash],
        )?;
        Ok(())
    }

    pub fn mark_local_tombstones(
        &self,
        profile_kind: &str,
        profile_id: &str,
        rel_paths: &[String],
    ) -> Result<()> {
        if rel_paths.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "UPDATE sync_manifest SET state = 'local_tombstone', updated_at = ?4
                 WHERE profile_kind = ?1 AND profile_id = ?2 AND rel_path = ?3",
            )?;
            for rel in rel_paths {
                stmt.execute(params![
                    profile_kind,
                    profile_id,
                    normalize_rel_path(rel),
                    now
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    // ── Intentional Updates (GPS Backfill Safe Replacement) ──────────────────

    pub fn remember_gps_copy(&self, path: &str, before: &str, after: &str) -> Result<()> {
        self.conn.lock().execute(
            "INSERT INTO gps_copies(path, original_md5, tagged_md5) VALUES (?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET
               original_md5=CASE WHEN gps_copies.tagged_md5=?2 THEN gps_copies.original_md5 ELSE ?2 END,
               tagged_md5=?3",
            params![path, before, after],
        )?;
        Ok(())
    }

    pub fn gps_copy(&self, path: &str) -> Result<Option<(String, String)>> {
        Ok(self
            .conn
            .lock()
            .query_row(
                "SELECT original_md5, tagged_md5 FROM gps_copies WHERE path=?1",
                params![path],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub fn record_intentional_update(
        &self,
        abs_path: &str,
        pre_md5: &str,
        post_md5: &str,
        reason: &str,
    ) -> Result<()> {
        if pre_md5.eq_ignore_ascii_case(post_md5) {
            return Ok(());
        }
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO intentional_updates (id, abs_path, pre_md5, post_md5, reason, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                Uuid::new_v4().to_string(),
                abs_path,
                pre_md5.to_ascii_lowercase(),
                post_md5.to_ascii_lowercase(),
                reason,
                Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(())
    }

    pub fn list_intentional_updates(&self) -> Result<Vec<IntentionalUpdate>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, abs_path, pre_md5, post_md5, reason, created_at
             FROM intentional_updates ORDER BY created_at ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(IntentionalUpdate {
                id: r.get(0)?,
                abs_path: r.get(1)?,
                pre_md5: r.get(2)?,
                post_md5: r.get(3)?,
                reason: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Lists intentional updates not yet applied to `(profile_kind, profile_id)`.
    pub fn list_pending_intentional_updates_for_target(
        &self,
        profile_kind: &str,
        profile_id: &str,
    ) -> Result<Vec<IntentionalUpdate>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT u.id, u.abs_path, u.pre_md5, u.post_md5, u.reason, u.created_at
             FROM intentional_updates u
             WHERE NOT EXISTS (
                 SELECT 1 FROM intentional_update_applied a
                 WHERE a.update_id = u.id AND a.profile_kind = ?1 AND a.profile_id = ?2
             )
             ORDER BY u.created_at ASC, u.rowid ASC",
        )?;
        let rows = stmt.query_map(params![profile_kind, profile_id], |r| {
            Ok(IntentionalUpdate {
                id: r.get(0)?,
                abs_path: r.get(1)?,
                pre_md5: r.get(2)?,
                post_md5: r.get(3)?,
                reason: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Marks intentional update(s) as applied for a specific Cloud or External profile so
    /// other targets (e.g., an unplugged External SSD) still retain the update until they sync too.
    pub fn mark_intentional_updates_applied(
        &self,
        update_ids: &[String],
        profile_kind: &str,
        profile_id: &str,
    ) -> Result<()> {
        if update_ids.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = Utc::now().to_rfc3339();
        {
            let mut stmt = tx.prepare(
                "INSERT OR IGNORE INTO intentional_update_applied (update_id, profile_kind, profile_id, applied_at)
                 SELECT id, ?2, ?3, ?4 FROM intentional_updates WHERE id = ?1",
            )?;
            for id in update_ids {
                stmt.execute(params![id, profile_kind, profile_id, now])?;
            }
        }
        // Prune updates that have been applied across every configured Cloud and External profile
        // (only when at least one profile exists so standalone tests / pre-profile backfills stay intact).
        let total_profiles: i64 = tx.query_row(
            "SELECT (SELECT COUNT(*) FROM cloud_profiles) + (SELECT COUNT(*) FROM external_profiles)",
            [],
            |r| r.get(0),
        )?;
        if total_profiles > 0 {
            tx.execute(
                "DELETE FROM intentional_updates
                 WHERE NOT EXISTS (
                     SELECT 1 FROM cloud_profiles cp
                     WHERE NOT EXISTS (
                         SELECT 1 FROM intentional_update_applied a
                         WHERE a.update_id = intentional_updates.id
                           AND a.profile_kind = 'cloud' AND a.profile_id = cp.id
                     )
                 )
                 AND NOT EXISTS (
                     SELECT 1 FROM external_profiles ep
                     WHERE NOT EXISTS (
                         SELECT 1 FROM intentional_update_applied a
                         WHERE a.update_id = intentional_updates.id
                           AND a.profile_kind = 'external' AND a.profile_id = ep.id
                     )
                 )",
                [],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_intentional_update(&self, id: &str) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute("DELETE FROM intentional_updates WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ── Jobs & History ───────────────────────────────────────────────────────

    // A failed check must replace a stale success without advancing either
    // successful timestamp or clearing the last known pending counts.
    pub fn record_check_failure(
        &self,
        kind: &str,
        id: &str,
        name: &str,
        error: &str,
    ) -> Result<()> {
        let statement = match kind {
            "cloud" => "UPDATE cloud_profiles SET last_status='failed', last_error=?1, updated_at=?2 WHERE id=?3",
            "external" => "UPDATE external_profiles SET last_status='failed', last_error=?1, updated_at=?2 WHERE id=?3",
            _ => anyhow::bail!("Unknown backup type"),
        };
        self.conn
            .lock()
            .execute(statement, params![error, Utc::now().to_rfc3339(), id])?;
        let job = self.create_job(&format!("{kind}_check"), &format!("Check {name}"), 0, 0)?;
        self.finish_job(&job, "failed", 0, 0, 1, 0, None, Some(error))
    }

    pub fn create_job(
        &self,
        kind: &str,
        title: &str,
        files_total: i64,
        bytes_total: i64,
    ) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO jobs (id, kind, title, status, started_at, files_total, bytes_total)
             VALUES (?1, ?2, ?3, 'running', ?4, ?5, ?6)",
            params![
                id,
                kind,
                title,
                Utc::now().to_rfc3339(),
                files_total,
                bytes_total
            ],
        )?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_job(
        &self,
        id: &str,
        status: &str,
        files_done: i64,
        files_skipped: i64,
        files_failed: i64,
        bytes_done: i64,
        summary_json: Option<&str>,
        error_message: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE jobs SET
                status = ?2,
                finished_at = ?3,
                files_done = ?4,
                files_skipped = ?5,
                files_failed = ?6,
                bytes_done = ?7,
                summary_json = ?8,
                error_message = ?9
             WHERE id = ?1",
            params![
                id,
                status,
                Utc::now().to_rfc3339(),
                files_done,
                files_skipped,
                files_failed,
                bytes_done,
                summary_json,
                error_message
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_job_item(
        &self,
        job_id: &str,
        stage: &str,
        source_path: &str,
        dest_path: Option<&str>,
        status: &str,
        bytes: i64,
        message: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO job_items (job_id, stage, source_path, dest_path, status, bytes, message, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                job_id,
                stage,
                source_path,
                dest_path,
                status,
                bytes,
                message,
                Utc::now().to_rfc3339()
            ],
        )?;
        Ok(())
    }

    pub fn list_jobs(&self, limit: i64) -> Result<Vec<JobRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            // summary_json is left out: import summaries hold every imported file path and the
            // Activity list never shows them, so loading 100 of them on each refresh is wasted work.
            "SELECT id, kind, title, status, started_at, finished_at, files_total, files_done,
                    files_skipped, files_failed, bytes_total, bytes_done, NULL, error_message
             FROM jobs ORDER BY started_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |r| {
            Ok(JobRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                status: r.get(3)?,
                started_at: r.get(4)?,
                finished_at: r.get(5)?,
                files_total: r.get(6)?,
                files_done: r.get(7)?,
                files_skipped: r.get(8)?,
                files_failed: r.get(9)?,
                bytes_total: r.get(10)?,
                bytes_done: r.get(11)?,
                summary_json: r.get(12)?,
                error_message: r.get(13)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_job_items(&self, job_id: &str, limit: i64) -> Result<Vec<JobItemRecord>> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT id, job_id, stage, source_path, dest_path, status, bytes, message, created_at
             FROM job_items WHERE job_id = ?1 ORDER BY id ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![job_id, limit], |r| {
            Ok(JobItemRecord {
                id: r.get(0)?,
                job_id: r.get(1)?,
                stage: r.get(2)?,
                source_path: r.get(3)?,
                dest_path: r.get(4)?,
                status: r.get(5)?,
                bytes: r.get(6)?,
                message: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn db_settings_presets_manifest_and_updates_roundtrip() {
        let dir = tempdir().unwrap();
        let db = DbHandle::open(&dir.path().join("state.db")).unwrap();

        let presets = db.list_import_presets().unwrap();
        assert_eq!(presets.len(), 1);
        assert_eq!(presets[0].video_folder, "VID");
        assert_eq!(presets[0].date_format, "M-dd");

        let mut s = db.load_settings().unwrap();
        s.bandwidth_limit_mbps = Some(15.0);
        db.save_settings(&s).unwrap();
        assert_eq!(db.load_settings().unwrap().bandwidth_limit_mbps, Some(15.0));

        db.upsert_manifest_entries(&[ManifestEntry {
            profile_kind: "cloud".into(),
            profile_id: "p1".into(),
            rel_path: r"2026\Hikes\RAW\IMG_0001.CR3".into(),
            size_bytes: 1024,
            md5_hash: Some("abc".into()),
            mtime_unix: 1700000000,
            state: "synced".into(),
        }])
        .unwrap();
        db.mark_local_tombstones("cloud", "p1", &["2026/Hikes/RAW/IMG_0001.CR3".into()])
            .unwrap();
        let map = db.load_manifest_map("cloud", "p1").unwrap();
        assert_eq!(
            map.get("2026/Hikes/RAW/IMG_0001.CR3").unwrap().state,
            "local_tombstone"
        );

        assert!(is_mac_metadata_path("2026/Hikes/._IMG_0001.CR3"));
        assert!(is_mac_metadata_path("2026/.DS_Store"));
        assert!(is_mac_metadata_path("__MACOSX/foo.jpg"));
        assert!(!is_mac_metadata_path("2026/Hikes/IMG_0001.xmp"));

        // CloudProfile direction roundtrip & direction-change freshness reset
        let mut cp = CloudProfile {
            id: "cloud-laptop".into(),
            name: "Laptop Upload".into(),
            local_root: "/tmp/photos".into(),
            remote_name: "rawphotos".into(),
            remote_path: "Raw Photo Backup".into(),
            direction: "push_only".into(),
            enabled: true,
            schedule_mode: "manual".into(),
            schedule_value: "6".into(),
            schedule_action: "sync".into(),
            last_sync_at: None,
            last_verify_at: None,
            last_status: "never".into(),
            last_error: None,
            pending_upload_count: 0,
            pending_download_count: 0,
            pending_bytes: 0,
            stale_after_days: 7,
        };
        db.upsert_cloud_profile(&cp).unwrap();
        assert_eq!(
            db.get_cloud_profile("cloud-laptop")
                .unwrap()
                .unwrap()
                .direction,
            "push_only"
        );
        for (status, expected) in [
            ("up_to_date", "behind"),
            ("needs_review", "needs_review"),
            ("failed", "failed"),
        ] {
            db.update_cloud_freshness(&cp.id, true, true, status, None, 0, 0, 0)
                .unwrap();
            db.mark_cloud_changes_pending(&cp.id).unwrap();
            assert_eq!(
                db.get_cloud_profile(&cp.id).unwrap().unwrap().last_status,
                expected
            );
        }
        db.update_cloud_freshness("cloud-laptop", true, true, "behind", None, 2, 5, 1024)
            .unwrap();
        cp.direction = "two_way_additive".into();
        db.upsert_cloud_profile(&cp).unwrap();
        let reloaded = db.get_cloud_profile("cloud-laptop").unwrap().unwrap();
        assert_eq!(reloaded.direction, "two_way_additive");
        assert!(reloaded.last_verify_at.is_none());
        assert_eq!(reloaded.pending_download_count, 0);
        // Existing last_sync_at is preserved on direction-only switch (only verify/pending reset)
        assert!(reloaded.last_sync_at.is_some());
    }

    #[test]
    fn old_job_history_is_dropped_with_its_items() {
        let dir = tempdir().unwrap();
        let db = DbHandle::open(&dir.path().join("state.db")).unwrap();
        let mut ids = Vec::new();
        for i in 0..5 {
            let id = db.create_job("import", &format!("run {i}"), 1, 1).unwrap();
            db.finish_job(&id, "succeeded", 1, 0, 0, 1, Some("{}"), None)
                .unwrap();
            db.conn
                .lock()
                .execute(
                    "UPDATE jobs SET started_at = ?2 WHERE id = ?1",
                    params![id, format!("2026-01-0{}T00:00:00+00:00", i + 1)],
                )
                .unwrap();
            ids.push(id);
        }
        db.add_job_item(&ids[0], "import", "/card/a.jpg", None, "failed", 0, None)
            .unwrap();

        assert_eq!(db.prune_old_jobs(3).unwrap(), 2);
        let kept: Vec<String> = db
            .list_jobs(10)
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        assert_eq!(kept, vec![ids[4].clone(), ids[3].clone(), ids[2].clone()]);
        assert!(db.list_job_items(&ids[0], 10).unwrap().is_empty());
        assert_eq!(db.prune_old_jobs(3).unwrap(), 0);
    }
}
