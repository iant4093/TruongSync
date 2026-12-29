use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};
use tokio_util::sync::CancellationToken;
use truongsync_db::{models::*, DbHandle};
use truongsync_geo::exiftool::compute_file_md5;
use truongsync_sync::cloud::*;
use truongsync_sync::external::*;
fn drive_profile(db: &DbHandle, l: &Path) -> ExternalProfile {
    let mut p = ExternalProfile {
        id: "".into(),
        name: "Temp".into(),
        local_root: l.to_string_lossy().into(),
        volume_label: "TEST".into(),
        volume_uuid: "TEST".into(),
        relative_dest_path: "Backup".into(),
        direction: "two_way_additive".into(),
        enabled: true,
        schedule_mode: "manual".into(),
        schedule_value: "".into(),
        schedule_action: "sync".into(),
        write_marker_file: true,
        last_sync_at: None,
        last_verify_at: None,
        last_status: "never".into(),
        last_error: None,
        pending_push_count: 0,
        pending_pull_count: 0,
        pending_bytes: 0,
        stale_after_days: 7,
    };
    p.id = db.upsert_external_profile(&p).unwrap();
    p
}
fn stamp(f: &Path, sec: u64) {
    fs::OpenOptions::new()
        .write(true)
        .open(f)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(sec))
        .unwrap();
}
fn cloud_profile(db: &DbHandle, l: &Path) -> CloudProfile {
    let mut p = CloudProfile {
        id: "".into(),
        name: "Temp".into(),
        local_root: l.to_string_lossy().into(),
        remote_name: "testbackup".into(),
        remote_path: "files".into(),
        direction: "two_way_additive".into(),
        enabled: true,
        schedule_mode: "manual".into(),
        schedule_value: "".into(),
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
    p.id = db.upsert_cloud_profile(&p).unwrap();
    p
}

struct Library {
    db: DbHandle,
    local: PathBuf,
    backup: PathBuf,
    conf: PathBuf,
    cloud: CloudProfile,
    drive: ExternalProfile,
    dir: tempfile::TempDir,
}

impl Library {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = DbHandle::open(&dir.path().join("state.db")).unwrap();
        let local = dir.path().join("local");
        let backup = dir.path().join("remote/files");
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&backup).unwrap();
        let conf = dir.path().join("rclone.conf");
        fs::write(
            &conf,
            format!(
                "[testbackup]\ntype = alias\nremote = {}\n",
                dir.path().join("remote").display()
            ),
        )
        .unwrap();
        let cloud = cloud_profile(&db, &local);
        let drive = drive_profile(&db, &local);
        Self {
            db,
            local,
            backup,
            conf,
            cloud,
            drive,
            dir,
        }
    }

    fn drive_sync(&self) -> ExternalSyncResult {
        self.run_drive(false)
    }

    // Exercise the same deletion and restore scenarios on both targets.
    fn sync(&self, cloud: bool, restore: bool) -> (usize, usize) {
        if cloud {
            let r = self.run_cloud(restore);
            assert_eq!(r.failed_count, 0);
            (r.downloaded_count, r.conflicts_count)
        } else {
            let r = self.run_drive(restore);
            assert_eq!(r.failed_count, 0);
            (r.pulled_count, r.conflicts_count)
        }
    }

    fn full_conflicts(&self, cloud: bool) -> usize {
        if cloud {
            self.check(true).conflicts.len()
        } else {
            verify_external_roots(
                &self.drive,
                &self.local,
                &self.backup,
                &self.db,
                true,
                false,
                &CancellationToken::new(),
            )
            .unwrap()
            .conflicts
            .len()
        }
    }

    fn run_drive(&self, restore: bool) -> ExternalSyncResult {
        sync_external_roots(
            &self.drive,
            &self.local,
            &self.backup,
            true,
            None,
            &self.db,
            &AppSettings::default(),
            restore,
            &CancellationToken::new(),
            |_, _, _, _| {},
        )
        .unwrap()
    }

    fn cloud_sync(&self) -> CloudSyncResult {
        self.run_cloud(false)
    }

    fn run_cloud(&self, restore: bool) -> CloudSyncResult {
        sync_cloud_profile(
            &self.cloud,
            &self.db,
            &AppSettings::default(),
            &self.conf,
            restore,
            &CancellationToken::new(),
            |_, _, _| {},
        )
        .unwrap()
    }

    fn check(&self, deep: bool) -> CloudVerifyReport {
        verify_cloud_profile_cancellable(
            &self.cloud,
            &self.db,
            None,
            &self.conf,
            deep,
            &CancellationToken::new(),
        )
        .unwrap()
    }

    fn write(&self, name: &str, bytes: &str, time: u64) {
        let p = self.local.join(name);
        fs::write(&p, bytes).unwrap();
        stamp(&p, time);
    }

    fn assert_backup(&self, name: &str, expected: &str) {
        assert_eq!(
            fs::read_to_string(self.backup.join(name)).unwrap(),
            expected,
            "{name}"
        );
    }
}

const XMP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:xmp="http://ns.adobe.com/xap/1.0/" xmp:Rating="1"/></rdf:RDF></x:xmpmeta>"#;

fn exercise_edits(lib: &Library, sync: impl Fn() -> (usize, usize)) {
    for name in [
        "empty.jpg",
        "truncated.dng",
        "same.raw",
        "empty.xmp",
        "both.XMP",
        "same.xmp",
    ] {
        lib.write(name, XMP, 1_700_000_000);
    }
    assert_eq!(sync(), (0, 0));
    lib.write("empty.jpg", "", 1_700_000_001);
    lib.write("truncated.dng", "rat", 1_700_000_001);
    lib.write("same.raw", &XMP.replace('1', "2"), 1_700_000_001);
    lib.write("empty.xmp", "", 1_700_000_001);
    let rating = |n| XMP.replace("Rating=\"1\"", &format!("Rating=\"{n}\""));
    lib.write("same.xmp", &rating(5), 1_700_000_000);
    fs::write(lib.backup.join("both.XMP"), rating(3)).unwrap();
    stamp(&lib.backup.join("both.XMP"), 1_700_000_000);
    assert_eq!(sync(), (0, 6));
    lib.write("both.XMP", &rating(4), 1_700_000_002);
    assert_eq!(sync(), (0, 6));
    for name in [
        "empty.jpg",
        "truncated.dng",
        "same.raw",
        "empty.xmp",
        "same.xmp",
    ] {
        lib.assert_backup(name, XMP);
    }
    lib.assert_backup("both.XMP", &rating(3));
    lib.write("empty.xmp", &rating(2), 1_700_000_003);
    assert_eq!(sync(), (0, 6));
    lib.assert_backup("empty.xmp", XMP);
    // Each valid edit can resume only after its own photo is repaired.
    lib.write("empty.jpg", XMP, 1_700_000_003);
    assert_eq!(sync(), (1, 4));
    lib.assert_backup("empty.xmp", &rating(2));
    lib.assert_backup("same.xmp", XMP);
    lib.write("same.raw", XMP, 1_700_000_003);
    assert_eq!(sync(), (1, 2));
    lib.assert_backup("same.xmp", &rating(5));
    for partial in [
        &XMP[..32],
        &XMP[..XMP.len() - 1],
        "<x:xmpmeta><rdf:RDF></x:xmpmeta>",
        &XMP.replace("Rating=\"1\"", "Label=\"A & B\""),
        &XMP.replace("Rating=\"1\"", "Label=\"A &amp B\""),
        &XMP.replace("Rating=\"1\"", "Label=\"bad\x01\""),
        "<RDF>A & B</RDF>",
        "<RDF>&unknown;</RDF>",
        "<RDF>&#x1;</RDF>",
    ] {
        lib.write("same.xmp", partial, 1_700_000_004);
        assert_eq!(sync(), (0, 3));
        lib.assert_backup("same.xmp", &rating(5));
    }
    lib.write("same.xmp", &rating(3), 1_700_000_005);
    assert_eq!(sync(), (1, 2));
    lib.assert_backup("same.xmp", &rating(3));
}

#[test]
fn a_conflicted_photo_keeps_its_backup_edits_until_resolved() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let edited = XMP.replace("Rating=\"1\"", "Rating=\"5\"");
        let photo = "DSCN0020.DNG";
        let edits = ["dscn0020.XMP", "DSCN0020.DNG.xmp", "other/DSCN0020.xmp"];
        fs::create_dir(lib.local.join("other")).unwrap();
        lib.write(photo, "original", 1_700_000_000);
        for name in edits {
            lib.write(name, XMP, 1_700_000_000);
        }
        assert_eq!(lib.sync(cloud, false), (0, 0));
        lib.write(photo, "new shot", 1_700_000_001);
        for name in edits {
            lib.write(name, &edited, 1_700_000_001);
        }
        assert_eq!(lib.full_conflicts(cloud), 3);
        assert_eq!(lib.sync(cloud, false), (0, 3));
        lib.assert_backup(photo, "original");
        lib.assert_backup(edits[0], XMP);
        lib.assert_backup(edits[1], XMP);
        lib.assert_backup(edits[2], &edited);
        lib.write(photo, "original", 1_700_000_002);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        lib.assert_backup(edits[0], &edited);
        lib.assert_backup(edits[1], &edited);
    }
}

#[test]
fn photo_conflicts_hold_new_xmp_uploads_downloads_and_restores() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let photo = "DSCN0020.DNG";
        let local_edit = "dscn0020.XMP";
        let backup_edit = "DSCN0020.DNG.xmp";
        lib.write(photo, "shot A", 1_700_000_000);
        assert_eq!(lib.sync(cloud, false), (0, 0));

        lib.write(photo, "shot B", 1_700_000_010);
        lib.write(local_edit, XMP, 1_700_000_010);
        fs::write(lib.backup.join(backup_edit), XMP).unwrap();
        lib.write("other.jpg", "unrelated", 1_700_000_010);
        assert_eq!(lib.sync(cloud, false), (0, 3));
        lib.assert_backup("other.jpg", "unrelated");
        assert_eq!(lib.sync(cloud, true), (0, 3));
        assert!(!lib.backup.join(local_edit).exists());
        assert!(!lib.local.join(backup_edit).exists());
        lib.assert_backup(backup_edit, XMP);

        lib.write(photo, "shot A", 1_700_000_020);
        assert_eq!(lib.sync(cloud, false), (1, 0));
        lib.assert_backup(local_edit, XMP);
        assert_eq!(
            fs::read_to_string(lib.local.join(backup_edit)).unwrap(),
            XMP
        );
    }
}

#[test]
fn upload_only_never_attaches_a_lone_xmp_to_an_existing_backup_photo() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let mut lib = Library::new();
        lib.drive.direction = "push_only".into();
        lib.cloud.direction = "push_only".into();
        let photo = "DSCN0020.DNG";
        let edit = "DSCN0020.DNG.xmp";
        fs::write(lib.backup.join(photo), "shot A").unwrap();
        lib.write(edit, XMP, 1_700_000_000);
        lib.write("other.jpg", "safe", 1_700_000_000);

        // The first quick scan has no saved history for the backup-only photo.
        let (conflicts, pending) = if cloud {
            let check = lib.check(false);
            (check.conflicts, check.pending_bytes)
        } else {
            let check = verify_external_roots(
                &lib.drive,
                &lib.local,
                &lib.backup,
                &lib.db,
                false,
                false,
                &CancellationToken::new(),
            )
            .unwrap();
            (check.conflicts, check.pending_bytes)
        };
        assert_eq!(pending, 4);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].rel_path, edit);
        assert_eq!(lib.sync(cloud, false), (0, 1));
        lib.assert_backup("other.jpg", "safe");
        assert!(!lib.backup.join(edit).exists());
        assert_eq!(lib.sync(cloud, true), (0, 2));
        assert!(!lib.local.join(photo).exists());
    }
}

#[test]
fn moving_a_conflicted_photo_aside_keeps_its_xmp_separate_until_recovery() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let mut lib = Library::new();
        let photo = "DSCN0020.DNG";
        let edit = "DSCN0020.xmp";
        let other = XMP.replace("Rating=\"1\"", "Rating=\"5\"");
        lib.write(photo, "shot A", 1_700_000_000);
        lib.write(edit, XMP, 1_700_000_000);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        lib.write(photo, "shot B", 1_700_000_010);
        lib.write(edit, &other, 1_700_000_010);
        assert_eq!(lib.full_conflicts(cloud), 2);
        fs::rename(lib.local.join(photo), lib.dir.path().join(photo)).unwrap();

        // Neither a scheduled sync nor an immediate Restore should pair shot A with B's edits.
        if !cloud {
            assert_eq!(lib.sync(cloud, false), (0, 1));
        }
        lib.db = DbHandle::open(&lib.dir.path().join("state.db")).unwrap();
        assert_eq!(lib.sync(cloud, true), (0, 2));
        assert_eq!(lib.sync(cloud, false), (0, 1));
        assert!(!lib.local.join(photo).exists());
        lib.assert_backup(photo, "shot A");
        lib.assert_backup(edit, XMP);
        assert_eq!(fs::read_to_string(lib.local.join(edit)).unwrap(), other);

        // Move the matching edits aside too. Restore can now bring back the intact pair.
        fs::rename(lib.local.join(edit), lib.dir.path().join(edit)).unwrap();
        assert_eq!(lib.sync(cloud, true), (2, 0));
        assert_eq!(fs::read_to_string(lib.local.join(photo)).unwrap(), "shot A");
        assert_eq!(fs::read_to_string(lib.local.join(edit)).unwrap(), XMP);
        lib.write(edit, &other, 1_700_000_030);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        lib.assert_backup(edit, &other);
        // An unchanged sidecar is safe when just the photo needs recovery.
        fs::remove_file(lib.local.join(photo)).unwrap();
        assert_eq!(lib.sync(cloud, true), (1, 0));
        assert_eq!(fs::read_to_string(lib.local.join(edit)).unwrap(), other);
    }
}

#[test]
fn drive_never_replaces_originals_or_independently_edited_sidecars() {
    let lib = Library::new();
    exercise_edits(&lib, || {
        let res = lib.drive_sync();
        assert_eq!(res.failed_count, 0);
        (res.backfill_replaced_count, res.conflicts_count)
    });
}

#[test]
fn cloud_upload_leaves_a_new_card_import_for_the_next_pass() {
    use truongsync_ingest::transfer::{
        build_import_plan, execute_import_plan, scan_media_source, ShootAssignment,
    };

    let bundled = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../src-tauri/resources/rclone")
        .join(format!("rclone{}", std::env::consts::EXE_SUFFIX));
    if resolve_rclone_binary(bundled.to_str()).is_none() {
        return;
    }
    let settings = AppSettings {
        rclone_path_override: bundled.to_str().map(str::to_owned),
        ..AppSettings::default()
    };
    let lib = Library::new();
    let sync = |progress: &(dyn Fn(CloudProgressUpdate) + Sync)| {
        sync_cloud_profile_with_progress(
            &lib.cloud,
            &lib.db,
            &settings,
            &lib.conf,
            false,
            &CancellationToken::new(),
            progress,
        )
        .unwrap()
    };

    // Establish history so the two-way profile downloads new remote files.
    lib.write("known.jpg", "previous shoot", 1_700_000_000);
    assert_eq!(sync(&|_| {}).uploaded_count, 1);
    fs::write(lib.backup.join("remote.jpg"), "from drive").unwrap();
    lib.write("first.jpg", "first card", 1_700_000_001);

    let card = lib.dir.path().join("card");
    fs::create_dir_all(card.join("DCIM")).unwrap();
    let photo = include_bytes!("../../truongsync-ingest/tests/fixtures/companion.jpg");
    fs::write(card.join("DCIM/second.jpg"), photo).unwrap();
    let second = "Evening/JPEG/second.jpg";
    let phases = std::sync::Mutex::new(Vec::new());
    let result = sync(&|update| {
        let mut phases = phases.lock().unwrap();
        assert_eq!(update.uploading, lib.local.join("remote.jpg").exists());
        if update.uploading && !lib.local.join(second).exists() {
            let scan = scan_media_source(&card, &settings).unwrap();
            let plan = build_import_plan(
                &scan,
                &lib.local,
                "{ShootName}/{Type}",
                "yyyy-MM-dd",
                "RAW",
                "JPEG",
                "VID",
                &[ShootAssignment {
                    dates: vec![],
                    shoot_name: "Evening".into(),
                    category: "Travel".into(),
                    folder_date: "2026-12-01".into(),
                }],
            )
            .unwrap();
            let imported =
                execute_import_plan(&plan, false, 1, true, &CancellationToken::new(), |_| {})
                    .unwrap();
            assert_eq!((imported.files_moved, imported.files_failed), (1, 0));
            assert_eq!(fs::read(lib.local.join(second)).unwrap(), photo);
        }
        phases.push((update.uploading, update.files_total));
    });
    let phases = phases.into_inner().unwrap();
    assert!(phases.contains(&(false, 0))); // Scan
    assert!(phases.contains(&(false, 1))); // Download
    assert!(phases.contains(&(true, 1))); // Upload
    assert_eq!((result.downloaded_count, result.uploaded_count), (1, 1));
    lib.assert_backup("first.jpg", "first card");
    assert!(!lib.backup.join(second).exists());

    assert_eq!(sync(&|_| {}).uploaded_count, 1);
    assert_eq!(fs::read(lib.backup.join(second)).unwrap(), photo);
}

#[test]
fn cloud_never_replaces_originals_or_independently_edited_sidecars() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    let lib = Library::new();
    exercise_edits(&lib, || {
        let res = lib.cloud_sync();
        assert_eq!(res.failed_count, 0);
        (res.backfill_replaced_count, res.conflicts_count)
    });
    assert_eq!(lib.check(true).conflicts.len(), 2);
}

#[test]
fn restored_xmp_cannot_roll_back_another_targets_edit() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    for (newer_cloud, manual) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut lib = Library::new();
        let remote = lib.backup.clone();
        lib.backup = lib.dir.path().join("drive");
        let (newer, older) = if newer_cloud {
            (remote, lib.backup.clone())
        } else {
            (lib.backup.clone(), remote)
        };
        let name = "DSCN0020.xmp";
        let five = XMP.replace("Rating=\"1\"", "Rating=\"5\"");
        lib.write(name, XMP, 1_700_000_000);
        assert_eq!(lib.drive_sync().pushed_count, 1);
        assert_eq!(lib.cloud_sync().uploaded_count, 1);
        lib.write(name, &five, 1_700_000_000);
        assert_eq!(lib.sync(newer_cloud, false), (0, 0));
        assert_eq!(fs::read_to_string(newer.join(name)).unwrap(), five);
        fs::remove_file(lib.local.join(name)).unwrap();
        if manual {
            // Only the older target observed the deletion before a manual recovery.
            assert_eq!(lib.sync(!newer_cloud, false), (0, 0));
            fs::copy(older.join(name), lib.local.join(name)).unwrap();
        } else {
            if newer_cloud {
                assert_eq!(lib.sync(newer_cloud, false), (0, 0));
            }
            assert_eq!(lib.sync(!newer_cloud, true), (1, 0));
        }
        lib.db = DbHandle::open(&lib.dir.path().join("state.db")).unwrap();
        for _ in 0..2 {
            assert_eq!(lib.sync(newer_cloud, false), (0, 1));
            assert_eq!(fs::read_to_string(newer.join(name)).unwrap(), five);
            assert_eq!(fs::read_to_string(lib.local.join(name)).unwrap(), XMP);
        }
        // An actual new edit can still sync to both targets.
        let edited = XMP.replace("Rating=\"1\"", "Label=\"A &amp; B\"").replace(
            "</rdf:RDF>",
            "<rdf:li>One &amp; two &#x21;</rdf:li></rdf:RDF>",
        );
        lib.write(name, &edited, 1_700_000_001);
        for cloud in [false, true] {
            assert_eq!(lib.sync(cloud, false), (0, 0));
            assert_eq!(lib.full_conflicts(cloud), 0);
        }
        assert_eq!(fs::read_to_string(newer.join(name)).unwrap(), edited);
        // Once the edit has synced, choosing the original rating again is a new edit.
        lib.write(name, XMP, 1_700_000_002);
        assert_eq!(lib.sync(newer_cloud, false), (0, 0));
        assert_eq!(fs::read_to_string(newer.join(name)).unwrap(), XMP);
    }
}

#[test]
fn first_edit_after_restore_can_sync_to_both_backups() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    for cloud in [false, true] {
        let mut lib = Library::new();
        let remote = lib.backup.clone();
        lib.backup = lib.dir.path().join("drive");
        let name = "DSCN0020.xmp";
        lib.write(name, XMP, 1_700_000_000);
        assert_eq!(lib.drive_sync().pushed_count, 1);
        assert_eq!(lib.cloud_sync().uploaded_count, 1);
        fs::remove_file(lib.local.join(name)).unwrap();
        for target in [false, true] {
            assert_eq!(lib.sync(target, false), (0, 0));
        }
        assert_eq!(lib.sync(cloud, true), (1, 0));
        // No intervening sync or check before opening the editor.
        let edited = XMP.replace("Rating=\"1\"", "Rating=\"3\"");
        lib.write(name, &edited, 1_700_000_001);
        for target in [cloud, !cloud] {
            assert_eq!(lib.sync(target, false), (0, 0));
            assert_eq!(lib.full_conflicts(target), 0);
        }
        lib.assert_backup(name, &edited);
        assert_eq!(fs::read_to_string(remote.join(name)).unwrap(), edited);
    }
}

#[test]
fn failed_checks_replace_stale_success_without_advancing_verification() {
    let lib = Library::new();
    let drive = |token: &CancellationToken| {
        verify_external_roots(
            &lib.drive,
            &lib.local,
            &lib.backup,
            &lib.db,
            false,
            false,
            token,
        )
    };
    let cloud = |token: &CancellationToken| {
        verify_cloud_profile_cancellable(&lib.cloud, &lib.db, None, &lib.conf, false, token)
    };
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let token = CancellationToken::new();
    drive(&token).unwrap();
    let drive_state = || lib.db.get_external_profile(&lib.drive.id).unwrap().unwrap();
    let before = drive_state();
    assert_eq!(before.last_status, "up_to_date");
    assert!(drive(&cancelled).is_err());
    assert_eq!(drive_state().last_status, "up_to_date");
    assert!(lib.db.list_jobs(10).unwrap().is_empty());
    let aside = lib.dir.path().join("offline");
    fs::rename(&lib.local, &aside).unwrap();
    let message = drive(&token).unwrap_err().to_string();
    let failed = drive_state();
    assert_eq!(failed.last_status, "failed");
    assert_eq!(failed.last_error.as_deref(), Some(message.as_str()));
    assert_eq!(failed.last_verify_at, before.last_verify_at);
    assert_eq!(
        lib.db.list_jobs(10).unwrap()[0].error_message,
        failed.last_error
    );
    fs::rename(aside, &lib.local).unwrap();
    drive(&token).unwrap();
    assert!(drive_state().last_error.is_none());

    if resolve_rclone_binary(None).is_none() {
        return;
    }
    lib.write("new.jpg", "image", 1_700_000_000);
    cloud(&token).unwrap();
    let cloud_state = || lib.db.get_cloud_profile(&lib.cloud.id).unwrap().unwrap();
    let before = cloud_state();
    assert_eq!(before.pending_upload_count, 1);
    assert!(cloud(&cancelled).is_err());
    assert_eq!(cloud_state().last_status, before.last_status);
    let offline = lib.conf.with_extension("offline");
    fs::rename(&lib.conf, &offline).unwrap();
    let message = cloud(&token).unwrap_err().to_string();
    let failed = cloud_state();
    assert_eq!(failed.last_status, "failed");
    assert_eq!(failed.last_error.as_deref(), Some(message.as_str()));
    assert_eq!(failed.last_verify_at, before.last_verify_at);
    assert_eq!(failed.pending_upload_count, 1);
    assert_eq!(lib.db.list_jobs(10).unwrap().len(), 2);
    fs::rename(offline, &lib.conf).unwrap();
    cloud(&token).unwrap();
    assert!(cloud_state().last_error.is_none());
}

#[test]
fn manual_xmp_recovery_stays_a_conflict_until_an_actual_edit() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let mut lib = Library::new();
        let names = ["DSCN0020.xmp", "missing.xmp", "changed.xmp"];
        let five = XMP.replace("Rating=\"1\"", "Rating=\"5\"");
        for name in names {
            lib.write(name, &five, 1_700_000_000);
        }
        assert_eq!(lib.sync(cloud, false), (0, 0));
        for name in names {
            fs::remove_file(lib.local.join(name)).unwrap();
        }
        // A concurrent backup problem must not hide the local deletion.
        fs::remove_file(lib.backup.join("missing.xmp")).unwrap();
        fs::write(lib.backup.join("changed.xmp"), "other").unwrap();
        assert_eq!(lib.full_conflicts(cloud), 2);
        for name in names {
            fs::write(lib.backup.join(name), &five).unwrap();
            lib.write(name, XMP, 1_600_000_000);
        }
        assert_eq!(lib.full_conflicts(cloud), 3);
        lib.db = DbHandle::open(&lib.dir.path().join("state.db")).unwrap();
        for _ in 0..2 {
            assert_eq!(lib.sync(cloud, false), (0, 3));
            for name in names {
                lib.assert_backup(name, &five);
            }
        }
        let edited = XMP.replace("Rating=\"1\"", "Rating=\"3\"");
        for name in names {
            lib.write(name, &edited, 1_700_000_001);
        }
        assert_eq!(lib.sync(cloud, false), (0, 0));
        for name in names {
            lib.assert_backup(name, &edited);
        }
    }
}

#[test]
fn equivalent_backup_folders_keep_deletion_history() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let mut lib = Library::new();
        lib.backup = lib.dir.path().join("remote/Photos/Trip");
        fs::create_dir_all(&lib.backup).unwrap();
        let save = |lib: &mut Library, path: &str| {
            if cloud {
                lib.cloud.remote_path = path.into();
                save_cloud_profile(&lib.db, &mut lib.cloud, &lib.conf).unwrap();
            } else {
                lib.drive.relative_dest_path = path.into();
                lib.db.upsert_external_profile(&lib.drive).unwrap();
            }
        };
        save(&mut lib, "Photos/Trip");
        let name = "DSCN0020.JPG";
        lib.write(name, "intact", 1_700_000_000);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        fs::remove_file(lib.local.join(name)).unwrap();
        assert_eq!(lib.sync(cloud, false), (0, 0));
        fs::write(lib.backup.join(name), "cut").unwrap();
        assert_eq!(lib.sync(cloud, true), (0, 1));
        save(&mut lib, "Photos//Trip");
        if cfg!(windows) {
            if cloud {
                save(&mut lib, "photos/trip");
            } else {
                save(&mut lib, "E:\\Photos\\Trip");
                save(&mut lib, "photos\\trip.");
            }
        }
        assert_eq!(lib.sync(cloud, false), (0, 1));
        assert!(!lib.local.join(name).exists());
        assert_eq!(lib.sync(cloud, true), (0, 1));
        if cloud {
            // Profiles can be saved offline. Only their folder comparison needs the provider.
            for provider in ["onedrive", "dropbox", "drive"] {
                fs::write(&lib.conf, format!("[testbackup]\ntype = {provider}\n")).unwrap();
                save(&mut lib, "photos/trip");
                if provider != "drive" {
                    assert!(lib
                        .db
                        .load_manifest_map("cloud", &lib.cloud.id)
                        .unwrap()
                        .contains_key(name));
                }
            }
            assert!(lib
                .db
                .load_manifest_map("cloud", &lib.cloud.id)
                .unwrap()
                .is_empty());
        }
    }
}

#[test]
fn missing_backup_cannot_bless_a_damaged_local_original() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let names = [
            "empty.jpg",
            "short.dng",
            "same.raw",
            "intact.jpg",
            "gps.jpg",
        ];
        for name in names {
            lib.write(name, name, 1_700_000_000);
        }
        assert_eq!(lib.sync(cloud, false), (0, 0));
        lib.write("empty.jpg", "", 1_700_000_000);
        lib.write("short.dng", "cut", 1_700_000_000);
        lib.write("same.raw", "SAME.RAW", 1_700_000_000);
        assert_eq!(lib.full_conflicts(cloud), 3);
        for name in names {
            fs::rename(lib.backup.join(name), lib.dir.path().join(name)).unwrap();
        }
        let gps = lib.local.join("gps.jpg");
        let before = compute_file_md5(&gps).unwrap();
        lib.write("gps.jpg", "tagged photo", 1_700_000_000);
        lib.db
            .record_intentional_update(
                gps.to_str().unwrap(),
                &before,
                &compute_file_md5(&gps).unwrap(),
                "gps",
            )
            .unwrap();
        assert_eq!(lib.full_conflicts(cloud), 3);
        assert_eq!(lib.sync(cloud, false), (0, 3));
        lib.assert_backup("intact.jpg", "intact.jpg");
        lib.assert_backup("gps.jpg", "tagged photo");
        for name in &names[..3] {
            assert!(!lib.backup.join(name).exists());
            fs::remove_file(lib.local.join(name)).unwrap();
            fs::rename(lib.dir.path().join(name), lib.backup.join(name)).unwrap();
        }
        assert_eq!(lib.sync(cloud, true), (3, 0));
        assert_eq!(lib.full_conflicts(cloud), 0);
    }
}

#[test]
fn case_only_conflict_cannot_become_an_automatic_download() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        lib.write("other.jpg", "same", 1_700_000_000);
        for name in ["good", "changed", "short"] {
            lib.write(&format!("{name}.jpg"), "local!", 1_700_000_000);
            fs::write(lib.backup.join(format!("{name}.JPG")), "intact").unwrap();
        }
        assert_eq!(lib.sync(cloud, false), (0, 3));
        for name in ["good", "changed", "short"] {
            fs::remove_file(lib.local.join(format!("{name}.jpg"))).unwrap();
        }
        fs::write(lib.backup.join("changed.JPG"), "broken").unwrap();
        fs::write(lib.backup.join("short.JPG"), "cut").unwrap();
        assert_eq!(lib.full_conflicts(cloud), 2);
        assert_eq!(lib.sync(cloud, false).0, 0);
        assert_eq!(lib.sync(cloud, true), (1, 2));
        assert_eq!(fs::read(lib.local.join("good.JPG")).unwrap(), b"intact");
        for name in ["changed.JPG", "short.JPG"] {
            assert!(!lib.local.join(name).exists());
        }
    }
}

#[test]
fn initial_conflict_allows_restore_of_the_observed_nonempty_backup_only() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let names = ["good.jpg", "empty.jpg", "changed.jpg", "already-empty.jpg"];
        for name in names {
            lib.write(name, "partial", 1_700_000_000);
            fs::write(lib.backup.join(name), "intact").unwrap();
        }
        fs::write(lib.backup.join("already-empty.jpg"), "").unwrap();
        assert_eq!(lib.full_conflicts(cloud), 4);
        for name in names {
            fs::rename(lib.local.join(name), lib.dir.path().join(name)).unwrap();
        }
        fs::write(lib.backup.join("empty.jpg"), "").unwrap();
        fs::write(lib.backup.join("changed.jpg"), "broken").unwrap();
        assert_eq!(lib.sync(cloud, false).0, 0);
        assert_eq!(lib.sync(cloud, true), (1, 3));
        assert_eq!(
            fs::read_to_string(lib.local.join("good.jpg")).unwrap(),
            "intact"
        );
        assert!(!lib.local.join("empty.jpg").exists());
        assert!(!lib.local.join("changed.jpg").exists());
        assert!(!lib.local.join("already-empty.jpg").exists());
    }
}

#[test]
fn older_unknown_conflicts_do_not_count_as_verified_empty_backups() {
    let lib = Library::new();
    for (name, contents) in [("good.jpg", "intact"), ("bad.jpg", "")] {
        lib.db
            .upsert_manifest_entries(&[ManifestEntry {
                profile_kind: "external".into(),
                profile_id: lib.drive.id.clone(),
                rel_path: name.into(),
                size_bytes: 0,
                md5_hash: None,
                mtime_unix: 0,
                state: "conflict".into(),
            }])
            .unwrap();
        fs::write(lib.backup.join(name), contents).unwrap();
    }
    assert_eq!(lib.sync(false, false), (0, 1));
    assert_eq!(lib.sync(false, true), (1, 1));
    assert_eq!(
        fs::read_to_string(lib.local.join("good.jpg")).unwrap(),
        "intact"
    );
    assert!(!lib.local.join("bad.jpg").exists());
}

#[test]
fn changing_backup_case_twice_keeps_the_latest_verified_edit() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let name = "photo.xmp";
        let upper = "photo.XMP";
        lib.write(name, XMP, 1_700_000_000);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        fs::remove_file(lib.local.join(name)).unwrap();
        fs::rename(lib.backup.join(name), lib.backup.join(upper)).unwrap();
        assert_eq!(lib.sync(cloud, true), (1, 0));
        let edited = XMP.replace("Rating=\"1\"", "Rating=\"5\"");
        lib.write(upper, &edited, 1_700_000_001);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        lib.assert_backup(upper, &edited);
        fs::remove_file(lib.local.join(upper)).unwrap();
        fs::rename(lib.backup.join(upper), lib.backup.join(name)).unwrap();
        assert_eq!(lib.sync(cloud, true), (1, 0));
        assert_eq!(fs::read_to_string(lib.local.join(name)).unwrap(), edited);
    }
}

#[test]
fn changing_local_folder_preserves_backup_checksums() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let mut lib = Library::new();
        let name = "DSCN0020.JPG";
        lib.write(name, "intact", 1_700_000_000);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        fs::remove_file(lib.local.join(name)).unwrap();
        fs::write(lib.backup.join(name), "broken").unwrap();
        assert_eq!(lib.sync(cloud, true), (0, 1));
        for path in [lib.local.join(""), lib.dir.path().join("replacement")] {
            lib.local = path.clone();
            if cloud {
                lib.cloud.local_root = path.to_string_lossy().into_owned();
                lib.db.upsert_cloud_profile(&lib.cloud).unwrap();
            } else {
                lib.drive.local_root = path.to_string_lossy().into_owned();
                lib.db.upsert_external_profile(&lib.drive).unwrap();
            }
            assert_eq!(lib.sync(cloud, true), (0, 1));
            assert!(!lib.local.join(name).exists());
        }
        fs::write(lib.backup.join(name), "intact").unwrap();
        assert_eq!(lib.sync(cloud, true), (1, 0));
        assert_eq!(fs::read_to_string(lib.local.join(name)).unwrap(), "intact");

        // A genuinely different backup must start with its own history.
        if cloud {
            lib.cloud.remote_path = "other".into();
            lib.db.upsert_cloud_profile(&lib.cloud).unwrap();
            assert!(lib
                .db
                .load_manifest_map("cloud", &lib.cloud.id)
                .unwrap()
                .is_empty());
        } else {
            lib.drive.relative_dest_path = "other".into();
            lib.db.upsert_external_profile(&lib.drive).unwrap();
            assert!(lib
                .db
                .load_manifest_map("external", &lib.drive.id)
                .unwrap()
                .is_empty());
        }
    }
}

#[test]
fn temporarily_missing_backup_keeps_deletion_and_checksum() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let mut lib = Library::new();
        let name = "DSCN0020.JPG";
        lib.write(name, "intact", 1_700_000_000);
        lib.write("keep.jpg", "other", 1_700_000_000);
        assert_eq!(lib.sync(cloud, false), (0, 0));
        fs::remove_file(lib.local.join(name)).unwrap();
        assert_eq!(lib.sync(cloud, false), (0, 0));
        let backup = lib.backup.join(name);
        fs::remove_file(&backup).unwrap();
        assert_eq!(lib.full_conflicts(cloud), 1);
        lib.db = DbHandle::open(&lib.dir.path().join("state.db")).unwrap();
        fs::write(&backup, "broken").unwrap();
        assert_eq!(lib.sync(cloud, false), (0, 1));
        assert_eq!(lib.sync(cloud, true), (0, 1));
        fs::write(&backup, "intact").unwrap();
        assert_eq!(lib.sync(cloud, false), (0, 0));
        assert!(!lib.local.join(name).exists());
        assert_eq!(lib.sync(cloud, true), (1, 0));
    }
}

#[test]
fn drive_restore_rechecks_scanned_size_even_without_a_hash() {
    let lib = Library::new();
    lib.write("keep.jpg", "local", 1_700_000_000);
    for n in ["a.jpg", "b.jpg"] {
        fs::write(lib.backup.join(n), "camera").unwrap();
    }
    // Files already on the drive at first sync have a size but no saved checksum.
    assert_eq!(lib.drive_sync().pulled_count, 0);
    let settings = AppSettings {
        import_threads: 1,
        ..AppSettings::default()
    };
    let r = sync_external_roots(
        &lib.drive,
        &lib.local,
        &lib.backup,
        true,
        None,
        &lib.db,
        &settings,
        true,
        &CancellationToken::new(),
        |_, done, _, _| {
            if done == 1 {
                let pending = if lib.local.join("a.jpg").exists() {
                    "b.jpg"
                } else {
                    "a.jpg"
                };
                fs::write(lib.backup.join(pending), "").unwrap();
            }
        },
    )
    .unwrap();
    assert_eq!((r.pulled_count, r.failed_count), (1, 1));
    assert_eq!(lib.full_conflicts(false), 1);
    assert_eq!(fs::read_dir(&lib.local).unwrap().count(), 2);
}

#[test]
fn backup_only_files_keep_checksums_and_deletions_after_case_changes() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let sync = |restore| lib.sync(cloud, restore);
        let full = || lib.full_conflicts(cloud);
        let manifest = || {
            if cloud {
                lib.db.load_manifest_map("cloud", &lib.cloud.id).unwrap()
            } else {
                lib.db.load_manifest_map("external", &lib.drive.id).unwrap()
            }
        };
        let damaged = ["bits.jpg", "short.dng", "empty.raw"];
        for name in damaged.into_iter().chain(["good.JPG", "keep.jpg"]) {
            lib.write(name, &format!("original {name}"), 1_700_000_000);
        }
        lib.write("existing.JPG", "already there", 1_700_000_000);
        fs::write(lib.backup.join("existing.jpg"), "already there").unwrap();
        assert_eq!(sync(false), (0, 0));
        assert_eq!(full(), 0);
        let before = manifest();
        for name in damaged.into_iter().chain(["good.JPG", "existing.JPG"]) {
            fs::remove_file(lib.local.join(name)).unwrap();
        }
        assert_eq!(sync(false), (0, 0));
        fs::rename(lib.backup.join("good.JPG"), lib.backup.join("good.jpg")).unwrap();
        for _ in 0..2 {
            assert_eq!(sync(false), (0, 0), "a case-only rename isn't a new photo");
            assert!(!lib.local.join("good.jpg").exists());
            assert!(!lib.local.join("existing.jpg").exists());
        }
        for (name, bytes) in damaged.into_iter().zip(["orifinal bits.jpg", "short", ""]) {
            fs::write(lib.backup.join(name), bytes).unwrap();
            stamp(&lib.backup.join(name), 1_700_000_000);
        }
        assert_eq!(full(), 3);
        assert_eq!(
            sync(false),
            (0, 3),
            "quick sync must retain deep-check conflicts"
        );
        assert_eq!(sync(true), (2, 3), "restore only the healthy photos");
        assert_eq!(
            fs::read_to_string(lib.local.join("existing.jpg")).unwrap(),
            "already there"
        );
        assert_eq!(
            fs::read_to_string(lib.local.join("good.jpg")).unwrap(),
            "original good.JPG"
        );
        let after = manifest();
        for name in damaged {
            assert!(!lib.local.join(name).exists());
            assert!(before[name].md5_hash.is_some());
            assert_eq!(after[name].md5_hash, before[name].md5_hash);
            fs::write(lib.backup.join(name), format!("original {name}")).unwrap();
        }
        assert_eq!(sync(true), (3, 0));
        assert_eq!(full(), 0);
    }
}

#[test]
fn identical_sidecars_belong_to_distinct_photos() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    let lib = Library::new();
    for stem in ["A", "B"] {
        lib.write(&format!("{stem}.jpg"), stem, 1_700_000_000);
        lib.write(&format!("{stem}.XMP"), XMP, 1_700_000_000);
        let r = lib.cloud_sync();
        assert_eq!((r.uploaded_count, r.skipped_duplicates), (2, 0));
    }
    fs::remove_file(lib.local.join("B.XMP")).unwrap();
    assert_eq!(lib.run_cloud(true).downloaded_count, 1);
    assert_eq!(fs::read_to_string(lib.local.join("B.XMP")).unwrap(), XMP);
}

#[test]
fn quick_sync_cannot_erase_a_full_check_conflict_with_unchanged_timestamps() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let sync = || {
            if cloud {
                lib.cloud_sync().conflicts_count
            } else {
                lib.drive_sync().conflicts_count
            }
        };
        let check = |deep| {
            if cloud {
                lib.check(deep).conflicts.len()
            } else {
                verify_external_roots(
                    &lib.drive,
                    &lib.local,
                    &lib.backup,
                    &lib.db,
                    deep,
                    false,
                    &CancellationToken::new(),
                )
                .unwrap()
                .conflicts
                .len()
            }
        };
        let status = || {
            if cloud {
                lib.db
                    .get_cloud_profile(&lib.cloud.id)
                    .unwrap()
                    .unwrap()
                    .last_status
            } else {
                lib.db
                    .get_external_profile(&lib.drive.id)
                    .unwrap()
                    .unwrap()
                    .last_status
            }
        };
        lib.write("photo.jpg", "intact", 1_700_000_000);
        assert_eq!(sync(), 0);
        lib.write("photo.jpg", "broken", 1_700_000_000);
        assert_eq!(check(true), 1);
        assert_eq!(check(false), 1);
        assert_eq!(sync(), 1);
        assert_eq!(status(), "needs_review");
        lib.assert_backup("photo.jpg", "intact");
        lib.write("photo.jpg", "intact", 1_700_000_000);
        assert_eq!(sync(), 0);
        assert_eq!(status(), "up_to_date");
    }
}

#[test]
fn recursive_drive_backup_and_restore_rejected_before_creating_directories() {
    let lib = Library::new();
    let child = lib.local.join("missing/Backup");
    for (local, drive) in [
        (&lib.local, &lib.local),
        (&lib.local, &child),
        (&child, &lib.local),
    ] {
        assert!(verify_external_roots(
            &lib.drive,
            local,
            drive,
            &lib.db,
            false,
            true,
            &CancellationToken::new()
        )
        .is_err());
        assert!(sync_external_roots(
            &lib.drive,
            local,
            drive,
            true,
            None,
            &lib.db,
            &AppSettings::default(),
            true,
            &CancellationToken::new(),
            |_, _, _, _| {}
        )
        .is_err());
    }
    assert!(!child.exists());
}

#[test]
fn marker_cleanup_respects_notes_and_conflicts_do_not_claim_success() {
    let lib = Library::new();
    lib.write("conflict.jpg", "first", 1_700_000_000);
    let old = "Last Sync - 2025-03-14 11-12-13.txt";
    fs::write(lib.backup.join(old), "").unwrap();
    let notes = [
        "Last Backup - 2025-03-14 notes.txt",
        "Last Sync - 2025-03-14 11-12-14.txt",
    ];
    for name in notes {
        fs::write(lib.backup.join(name), "notes").unwrap();
    }
    fs::write(lib.backup.join("conflict.jpg"), "other").unwrap();
    assert_eq!(lib.drive_sync().conflicts_count, 1);
    let profile = lib.db.get_external_profile(&lib.drive.id).unwrap().unwrap();
    assert_eq!(profile.last_status, "needs_review");
    assert!(profile.last_sync_at.is_none());
    assert!(lib.backup.join(old).exists());
    lib.write("conflict.jpg", "other", 1_700_000_001);
    assert_eq!(lib.drive_sync().conflicts_count, 0);
    assert!(!lib.backup.join(old).exists());
    for name in notes {
        lib.assert_backup(name, "notes");
    }
}

#[test]
fn exclusions_do_not_erase_local_deletions() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let sync = || {
            if cloud {
                lib.cloud_sync();
            } else {
                lib.drive_sync();
            }
        };
        lib.write("keep.jpg", "one", 1_700_000_000);
        lib.write("skip.jpg", "two", 1_700_000_000);
        sync();
        fs::remove_file(lib.local.join("skip.jpg")).unwrap();
        sync();
        let original = lib.db.load_settings().unwrap();
        let mut settings = original.clone();
        settings.backup_exclude_patterns.push("skip.*".to_string());
        lib.db.save_settings(&settings).unwrap();
        sync();
        lib.db.save_settings(&original).unwrap();
        sync();
        assert!(!lib.local.join("skip.jpg").exists());
        lib.assert_backup("skip.jpg", "two");
    }
}

#[test]
fn cloud_upload_does_not_trust_a_changed_remote_photo() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    let lib = Library::new();
    lib.write("edited.jpg", "camera", 1_700_000_000);
    lib.write("other.jpg", "other", 1_700_000_000);
    let edited = lib.backup.join("edited.jpg");
    let result = sync_cloud_profile_with_progress(
        &lib.cloud,
        &lib.db,
        &AppSettings::default(),
        &lib.conf,
        false,
        &CancellationToken::new(),
        |u| {
            // rclone finished the batch, but the app has not confirmed its hashes yet.
            if u.message.starts_with("Uploading") && u.files_done == 2 {
                fs::write(&edited, "edited").unwrap();
            }
        },
    )
    .unwrap();
    lib.assert_backup("edited.jpg", "edited");
    assert_eq!(result.uploaded_count, 1);
    assert_eq!((result.conflicts_count, result.failed_count), (1, 0));
    let entry = lib.db.load_manifest_map("cloud", &lib.cloud.id).unwrap();
    assert_eq!(
        entry["edited.jpg"].md5_hash,
        Some(compute_file_md5(&lib.local.join("edited.jpg")).unwrap())
    );
    assert_eq!(lib.check(false).conflicts.len(), 1);
    fs::remove_file(lib.local.join("edited.jpg")).unwrap();
    assert_eq!(lib.sync(true, true), (0, 1));
    assert!(!lib.local.join("edited.jpg").exists());
}

#[test]
fn missing_upload_never_counts_as_backed_up() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    let lib = Library::new();
    lib.write("here.jpg", "one", 1_700_000_000);
    lib.write("gone.jpg", "two", 1_700_000_000);
    let gone = lib.local.join("gone.jpg");
    let res = sync_cloud_profile_with_progress(
        &lib.cloud,
        &lib.db,
        &AppSettings::default(),
        &lib.conf,
        false,
        &CancellationToken::new(),
        |u| {
            if u.message.starts_with("Uploading") && gone.exists() {
                fs::rename(&gone, lib.local.join("renamed.jpg")).unwrap();
            }
        },
    )
    .unwrap();
    assert_eq!((res.uploaded_count, res.failed_count), (1, 1));
    assert!(!lib
        .db
        .load_manifest_map("cloud", &lib.cloud.id)
        .unwrap()
        .contains_key("gone.jpg"));
    let profile = lib.db.get_cloud_profile(&lib.cloud.id).unwrap().unwrap();
    assert_eq!(profile.last_status, "partial");
    assert!(profile.last_sync_at.is_none());
    assert_eq!(lib.cloud_sync().uploaded_count, 1);
}

#[test]
fn normal_cloud_pull_never_counts_a_competing_local_file_as_downloaded() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    let lib = Library::new();
    for name in ["valid.jpg", "race.jpg"] {
        fs::write(lib.backup.join(name), name).unwrap();
        stamp(&lib.backup.join(name), 1_700_000_000);
    }
    let res = sync_cloud_profile_with_progress(
        &lib.cloud,
        &lib.db,
        &AppSettings::default(),
        &lib.conf,
        false,
        &CancellationToken::new(),
        |u| {
            if u.message.starts_with("Downloading") && !lib.local.join("race.jpg").exists() {
                lib.write("race.jpg", "RACE.JPG", 1_700_000_000);
            }
        },
    )
    .unwrap();
    assert_eq!((res.downloaded_count, res.failed_count), (1, 1));
    assert_eq!(
        fs::read_to_string(lib.local.join("race.jpg")).unwrap(),
        "RACE.JPG"
    );
    let history = lib.db.load_manifest_map("cloud", &lib.cloud.id).unwrap();
    assert!(!history.contains_key("race.jpg"));
    assert_eq!(lib.check(false).conflicts.len(), 1);
}

#[test]
fn restore_rechecks_downloaded_bytes_and_never_overwrites_a_new_local_file() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    let lib = Library::new();
    let names = ["valid.jpg", "changed.jpg", "reappeared.jpg"];
    for name in names {
        lib.write(name, name, 1_700_000_000);
    }
    assert_eq!(lib.cloud_sync().uploaded_count, 3);
    let before = lib.db.load_manifest_map("cloud", &lib.cloud.id).unwrap();
    // This older backup has a saved size but no checksum. Its provider now
    // supplies a checksum at scan time, then returns different bytes.
    let unknown = lib.backup.join("unverified.jpg");
    fs::write(&unknown, "from server").unwrap();
    let scanned_hash = compute_file_md5(&unknown).unwrap();
    let mut entry = before["changed.jpg"].clone();
    entry.rel_path = "unverified.jpg".into();
    entry.md5_hash = None;
    entry.size_bytes = 11;
    entry.state = "local_tombstone".into();
    lib.db.upsert_manifest_entries(&[entry]).unwrap();
    for name in names {
        fs::remove_file(lib.local.join(name)).unwrap();
    }
    let res = sync_cloud_profile_with_progress(
        &lib.cloud,
        &lib.db,
        &AppSettings::default(),
        &lib.conf,
        true,
        &CancellationToken::new(),
        |u| {
            if u.message.starts_with("Downloading") && !lib.local.join("reappeared.jpg").exists() {
                fs::write(lib.backup.join("changed.jpg"), "CHANGED.JPG").unwrap();
                fs::write(&unknown, "other bytes").unwrap();
                lib.write("reappeared.jpg", "new local photo", 1_700_000_123);
            }
        },
    )
    .unwrap();
    assert_eq!(
        (res.downloaded_count, res.conflicts_count, res.failed_count),
        (1, 1, 2)
    );
    assert_eq!(
        fs::read_to_string(lib.local.join("valid.jpg")).unwrap(),
        "valid.jpg"
    );
    assert!(!lib.local.join("changed.jpg").exists());
    assert!(!lib.local.join("unverified.jpg").exists());
    assert_eq!(
        fs::read_to_string(lib.local.join("reappeared.jpg")).unwrap(),
        "new local photo"
    );
    let after = lib.db.load_manifest_map("cloud", &lib.cloud.id).unwrap();
    assert_eq!(
        after["unverified.jpg"].md5_hash.as_ref(),
        Some(&scanned_hash)
    );
    assert_eq!(
        after["changed.jpg"].md5_hash,
        before["changed.jpg"].md5_hash
    );
    assert_eq!(fs::read_dir(&lib.local).unwrap().count(), 2);
    assert_eq!(lib.run_cloud(true).downloaded_count, 0);
    assert!(!lib.local.join("unverified.jpg").exists());
}

#[test]
fn two_way_duplicates_stay_skipped_but_real_moves_are_backed_up() {
    if resolve_rclone_binary(None).is_none() {
        return;
    }
    let lib = Library::new();
    lib.write("flat.jpg", "image", 1_700_000_000);
    lib.write("move.jpg", "move", 1_700_000_000);
    fs::write(lib.backup.join("elsewhere.jpg"), "image").unwrap();
    for _ in 0..3 {
        assert_eq!(lib.cloud_sync().skipped_duplicates, 1);
        assert!(!lib.backup.join("flat.jpg").exists());
    }
    fs::rename(lib.local.join("move.jpg"), lib.local.join("moved.jpg")).unwrap();
    assert_eq!(lib.cloud_sync().uploaded_count, 1);
    lib.assert_backup("moved.jpg", "move");
}

fn use_no_hash_backend(lib: &Library, bin: &Path) {
    // rclone's local crypt wrapper is a writable backend without native MD5.
    let fixture = std::process::Command::new(bin)
        .arg("--config")
        .arg(&lib.conf)
        .args(["obscure", "test-fixture"])
        .output()
        .unwrap();
    assert!(fixture.status.success());
    fs::write(
        &lib.conf,
        format!(
            "[testbackup]\ntype = crypt\nremote = {}\npassword = {}\n",
            lib.dir.path().join("nohash").display(),
            String::from_utf8(fixture.stdout).unwrap().trim()
        ),
    )
    .unwrap();
}

fn replace_remote_photo(lib: &Library, bin: &Path, bytes: &str) {
    let file = lib.dir.path().join("source.jpg");
    fs::write(&file, bytes).unwrap();
    let out = std::process::Command::new(bin)
        .arg("--config")
        .arg(&lib.conf)
        .args(["copyto", "--ignore-times"])
        .arg(file)
        .arg("testbackup:files/photo.jpg")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn unverified_same_size_photos_wait_for_full_check_before_syncing_xmp() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    use_no_hash_backend(&lib, &bin);
    replace_remote_photo(&lib, &bin, "shot A");
    lib.write("photo.jpg", "shot B", 1_700_000_010);
    lib.write("photo.xmp", XMP, 1_700_000_010);

    let sync = lib.cloud_sync();
    assert_eq!(sync.unverified_count, 1);
    assert_eq!(sync.uploaded_count, 0);
    let checked = lib.check(true);
    assert_eq!(checked.conflicts.len(), 2);
    assert_eq!(checked.remote_file_count, 1);

    lib.write("photo.jpg", "shot A", 1_700_000_020);
    assert_eq!(lib.check(true).conflicts.len(), 0);
    assert_eq!(lib.cloud_sync().uploaded_count, 1);
    assert_eq!(lib.check(true).up_to_date_count, 2);
}

#[test]
fn full_check_pins_preexisting_backup_only_bytes_for_restore() {
    for cloud in [false, true] {
        let bin = resolve_rclone_binary(None);
        if cloud && bin.is_none() {
            continue;
        }
        for (quick_first, push_only) in [(true, false), (false, false), (false, true)] {
            let mut lib = Library::new();
            if push_only {
                lib.drive.direction = "push_only".into();
                lib.cloud.direction = "push_only".into();
            }
            lib.write("keep.jpg", "local", 1_700_000_000);
            if cloud {
                use_no_hash_backend(&lib, bin.as_ref().unwrap());
            }
            let replace = |bytes: &str| {
                if cloud {
                    replace_remote_photo(&lib, bin.as_ref().unwrap(), bytes);
                } else {
                    fs::write(lib.backup.join("photo.jpg"), bytes).unwrap();
                }
            };
            replace("intact");
            if push_only && cloud {
                let check = lib.check(false);
                assert_eq!(check.size_only_count, 0);
                assert_eq!(check.full_check_download_count, 1);
            }
            if quick_first {
                assert_eq!(lib.sync(cloud, false), (0, 0));
            }
            assert_eq!(lib.full_conflicts(cloud), 0);
            assert!(!lib.local.join("photo.jpg").exists());
            if cloud && !quick_first {
                let check = lib.check(false);
                assert_eq!(check.size_only_count, 0);
                assert_eq!(check.full_check_download_count, 1);
            }
            replace("broken");
            assert_eq!(lib.sync(cloud, true), (0, 1));
            assert!(!lib.local.join("photo.jpg").exists());
            replace("intact");
            assert_eq!(lib.sync(cloud, true), (1, 0));
        }
    }
}

#[test]
fn a_new_verified_upload_settles_gps_only_for_the_matching_target() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    use_no_hash_backend(&lib, &bin);
    let path = lib.local.join("photo.jpg");
    lib.write("photo.jpg", "before", 1_700_000_000);
    let pre = compute_file_md5(&path).unwrap();
    lib.write("photo.jpg", "tagged", 1_700_000_001);
    let post = compute_file_md5(&path).unwrap();
    lib.db
        .record_intentional_update(path.to_str().unwrap(), &pre, &post, "gps")
        .unwrap();
    let pending = |kind, id| {
        lib.db
            .list_pending_intentional_updates_for_target(kind, id)
            .unwrap()
            .len()
    };
    assert_eq!(lib.cloud_sync().uploaded_count, 1);
    assert_eq!(pending("cloud", &lib.cloud.id), 0);
    assert_eq!(pending("external", &lib.drive.id), 1);
    assert_eq!(lib.check(false).size_only_count, 1);
    assert_eq!(lib.drive_sync().pushed_count, 1);
    assert_eq!(pending("external", &lib.drive.id), 0);

    // Another edit after geotagging must not acknowledge the earlier GPS bytes.
    let second = lib.local.join("other.jpg");
    lib.write("other.jpg", "newer!", 1_700_000_002);
    lib.db
        .record_intentional_update(second.to_str().unwrap(), &pre, &post, "gps")
        .unwrap();
    assert_eq!(lib.cloud_sync().uploaded_count, 1);
    assert_eq!(lib.drive_sync().pushed_count, 1);
    assert_eq!(pending("cloud", &lib.cloud.id), 1);
    assert_eq!(pending("external", &lib.drive.id), 1);
}

#[test]
fn an_interrupted_upload_without_a_checksum_stays_visible_until_full_check() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    use_no_hash_backend(&lib, &bin);
    lib.write("photo.jpg", "camera", 1_700_000_000);
    // Bytes reached the remote but the app stopped before recording the verification.
    replace_remote_photo(&lib, &bin, "camera");
    let check = lib.check(false);
    assert_eq!(check.size_only_count, 1);
    assert_eq!(check.unverified_count, 1);
    assert_eq!(check.full_check_download_count, 1);
    assert_eq!(lib.cloud_sync().unverified_count, 1);
    let profile = || lib.db.get_cloud_profile(&lib.cloud.id).unwrap().unwrap();
    assert_ne!(profile().last_status, "up_to_date");
    assert!(profile().last_error.unwrap().contains("1"));
    assert_eq!(lib.check(true).up_to_date_count, 1);
    assert_eq!(profile().last_status, "up_to_date");
    assert_eq!(lib.cloud_sync().unverified_count, 0);
    assert_eq!(profile().last_status, "up_to_date");
}

#[test]
fn full_check_after_size_only_check_pins_first_conflicting_backup() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    use_no_hash_backend(&lib, &bin);
    lib.write("photo.jpg", "local!", 1_700_000_000);
    replace_remote_photo(&lib, &bin, "intact");
    assert_eq!(lib.check(false).size_only_count, 1);
    assert_eq!(lib.full_conflicts(true), 1);
    fs::remove_file(lib.local.join("photo.jpg")).unwrap();
    replace_remote_photo(&lib, &bin, "broken");
    assert_eq!(lib.full_conflicts(true), 1);
    assert_eq!(lib.sync(true, true), (0, 1));
    assert!(!lib.local.join("photo.jpg").exists());
    replace_remote_photo(&lib, &bin, "intact");
    assert_eq!(lib.sync(true, true), (1, 0));
}

#[test]
fn upload_without_native_md5_must_confirm_the_actual_bytes() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    use_no_hash_backend(&lib, &bin);
    lib.write("photo.jpg", "camera", 1_700_000_000);
    let replaced = std::sync::atomic::AtomicBool::new(false);
    let result = sync_cloud_profile_with_progress(
        &lib.cloud,
        &lib.db,
        &AppSettings::default(),
        &lib.conf,
        false,
        &CancellationToken::new(),
        |u| {
            // A concurrent writer wins after the scan, before rclone copies.
            if u.message.starts_with("Uploading")
                && !replaced.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                replace_remote_photo(&lib, &bin, "edited");
            }
        },
    )
    .unwrap();
    assert!(replaced.into_inner());
    assert_eq!(result.uploaded_count, 0);
    assert_eq!((result.conflicts_count, result.failed_count), (1, 0));
    assert_eq!(lib.sync(true, false), (0, 1));
    fs::remove_file(lib.local.join("photo.jpg")).unwrap();
    assert_eq!(lib.sync(true, true), (0, 1));
    assert!(!lib.local.join("photo.jpg").exists());
}

#[test]
fn normal_cloud_pull_without_native_md5_keeps_the_download_hash() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    use_no_hash_backend(&lib, &bin);
    let local = lib.local.join("photo.jpg");
    replace_remote_photo(&lib, &bin, "intact");
    assert_eq!(lib.sync(true, false), (1, 0));
    assert_eq!(fs::read_to_string(&local).unwrap(), "intact");
    fs::remove_file(&local).unwrap();
    assert_eq!(lib.sync(true, false), (0, 0));
    replace_remote_photo(&lib, &bin, "broken");
    assert_eq!(lib.full_conflicts(true), 1);
    assert_eq!(lib.sync(true, true), (0, 1));
    assert!(!local.exists());
}

#[test]
fn no_native_md5_full_check_compares_bytes_and_verifies_same_size_gps_updates() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    use_no_hash_backend(&lib, &bin);
    for name in ["same.jpg", "different.jpg", "gps.jpg"] {
        lib.write(name, name, 1_700_000_000);
    }
    assert_eq!(lib.cloud_sync().uploaded_count, 3);
    let gps = lib.local.join("gps.jpg");
    let before = compute_file_md5(&gps).unwrap();
    lib.write("gps.jpg", "new-tag", 1_700_000_000);
    lib.write("different.jpg", "DIFFERENT.JPG", 1_700_000_000);
    lib.db
        .record_intentional_update(
            gps.to_str().unwrap(),
            &before,
            &compute_file_md5(&gps).unwrap(),
            "gps",
        )
        .unwrap();
    let quick = lib.check(false);
    assert_eq!(quick.size_only_count, 2);
    let full = lib.check(true);
    assert_eq!(
        (
            full.up_to_date_count,
            full.conflicts.len(),
            full.backfill_updates.len()
        ),
        (1, 1, 1)
    );
    let synced = lib.cloud_sync();
    assert_eq!(synced.backfill_replaced_count, 1);
    assert_eq!(synced.conflicts_count, 1);
    assert_eq!(lib.check(false).conflicts.len(), 1);
    let full = lib.check(true);
    assert_eq!(
        (
            full.up_to_date_count,
            full.conflicts.len(),
            full.backfill_updates.len()
        ),
        (2, 1, 0)
    );
    lib.write("different.jpg", "different.jpg", 1_700_000_000);
    assert_eq!(lib.check(true).up_to_date_count, 3);
    assert_eq!(lib.cloud_sync().conflicts_count, 0);

    // A size-only check after a timestamp change cannot discard a Full Check hash.
    let saved = || {
        lib.db.load_manifest_map("cloud", &lib.cloud.id).unwrap()["same.jpg"]
            .md5_hash
            .clone()
    };
    let verified = saved().unwrap();
    stamp(&lib.local.join("same.jpg"), 1_800_000_000);
    assert_eq!(lib.check(false).size_only_count, 3);
    assert_eq!(saved(), Some(verified));

    // No provider checksum. Check the downloaded bytes against the last
    // verified version even after the original is no longer on the PC.
    let changed = lib.dir.path().join("changed.jpg");
    fs::write(&changed, "SAME.JPG").unwrap();
    fs::remove_file(lib.local.join("same.jpg")).unwrap();
    fs::remove_file(lib.local.join("gps.jpg")).unwrap();
    assert!(std::process::Command::new(&bin)
        .arg("--config")
        .arg(&lib.conf)
        .args(["copyto", "--ignore-times"])
        .arg(&changed)
        .arg("testbackup:files/same.jpg")
        .status()
        .unwrap()
        .success());
    let restored = lib.run_cloud(true);
    assert_eq!(
        (restored.downloaded_count, restored.conflicts_count),
        (1, 1)
    );
    assert!(!lib.local.join("same.jpg").exists());
    assert_eq!(fs::read_to_string(&gps).unwrap(), "new-tag");
    assert_eq!(lib.check(true).conflicts.len(), 1);
    assert_eq!(lib.check(false).conflicts.len(), 1);
}

#[test]
#[ignore = "Requires COOLPIX_SAMPLE_DIR with DSCN0020..23 RAW/JPG and ExifTool + rclone on PATH"]
fn coolpix_copy_geotag_repeat_and_move() {
    use truongsync_geo::exiftool::{is_tagged_copy, write_geotags_batch};
    use truongsync_geo::gpx::{load_gpx_files, TrackPoint, TrackSegment};
    use truongsync_geo::matcher::build_geotag_plan;
    use truongsync_ingest::transfer::{
        build_import_plan, execute_import_plan, execute_import_with_history, scan_media_source,
        ShootAssignment,
    };
    let lib = Library::new();
    let dir = &lib.dir;
    let db = &lib.db;
    let samples = PathBuf::from(std::env::var_os("COOLPIX_SAMPLE_DIR").unwrap());
    let card = dir.path().join("card");
    fs::create_dir(&card).unwrap();
    for i in 20..=23 {
        for ext in ["RAW", "JPG"] {
            let name = format!("DSCN{i:04}.{ext}");
            fs::copy(samples.join(&name), card.join(&name)).unwrap();
        }
    }
    // A camera-clock correction on the companion applies to the whole pair.
    let exiftool = truongsync_geo::exiftool::resolve_exiftool_binary(None).unwrap();
    let corrected = std::process::Command::new(exiftool)
        .args([
            "-config",
            "",
            "-overwrite_original",
            "-OffsetTimeOriginal=+07:00",
        ])
        .arg(card.join("DSCN0020.JPG"))
        .output()
        .unwrap();
    assert!(corrected.status.success());
    let settings = AppSettings::default();
    let cancel = CancellationToken::new();
    let scan = scan_media_source(&card, &settings).unwrap();
    assert_eq!((scan.coolpix_raw_count, scan.jpeg_count), (4, 4));
    let make_plan = |dest: &str| {
        build_import_plan(
            &scan,
            &dir.path().join(dest),
            "{ShootName}/{Type}",
            "M-dd",
            "RAW",
            "JPEG",
            "VID",
            &[ShootAssignment {
                dates: vec![],
                shoot_name: "Trip".into(),
                category: String::new(),
                folder_date: "2012-12-07".into(),
            }],
        )
        .unwrap()
    };
    let plan = make_plan("local");
    let copy = || {
        execute_import_with_history(
            &plan,
            false,
            4,
            true,
            &cancel,
            &|a, b| is_tagged_copy(db, a, b),
            |_| {},
        )
        .unwrap()
    };
    let first = copy();
    assert_eq!((first.files_moved, first.files_failed), (8, 0));
    let drive = dir.path().join("external");
    let sync_drive = |restore| {
        sync_external_roots(
            &lib.drive,
            &lib.local,
            &drive,
            true,
            None,
            db,
            &settings,
            restore,
            &cancel,
            |_, _, _, _| {},
        )
        .unwrap()
    };
    assert_eq!(sync_drive(false).pushed_count, 8);
    assert_eq!(lib.cloud_sync().uploaded_count, 8);

    // Reimport a pair that only the backups still have. Inline geotagging
    // must handle both new files and the six local duplicates.
    for path in &first.dest_photo_paths {
        if path.contains("DSCN0020.") {
            fs::remove_file(path).unwrap();
        }
    }
    let reimport = copy();
    assert_eq!(
        (
            reimport.files_moved,
            reimport.files_skipped,
            reimport.files_failed
        ),
        (2, 6, 0)
    );

    let mut gpx = load_gpx_files(&[]).unwrap();
    let preview = |track: &truongsync_geo::gpx::ParsedGpx| {
        build_geotag_plan(&reimport.dest_photo_paths, track, 0, 900, false, &settings).unwrap()
    };
    let raw = preview(&gpx);
    assert_eq!(raw.already_tagged_count, 0);
    let pair: Vec<_> = raw
        .items
        .iter()
        .filter(|i| i.filename.starts_with("DSCN0020."))
        .collect();
    assert_eq!(pair.len(), 2);
    for item in pair {
        assert_eq!(
            item.capture_time_utc.as_deref(),
            Some("2012-12-07T15:18:04+00:00")
        );
    }
    let mut points: Vec<_> = raw
        .items
        .iter()
        .map(|i| TrackPoint {
            lat: 0.0,
            lon: -56.0,
            ele: Some(-2.0),
            time_utc: i.capture_time_utc.as_ref().unwrap().parse().unwrap(),
        })
        .collect();
    points.sort_by_key(|p| p.time_utc);
    gpx.segments.push(TrackSegment { points });
    let matches = preview(&gpx);
    assert_eq!(matches.matched_count, 8);
    let tags = write_geotags_batch(&matches.items, None, true, &cancel, |_, _, _| {}).unwrap();
    assert_eq!(tags.tagged_count, 8, "{:?}", tags.failures);
    for rec in tags.updated_records {
        rec.remember_edit(db, true).unwrap();
    }
    assert_eq!(sync_drive(false).backfill_replaced_count, 8);
    assert_eq!(lib.cloud_sync().backfill_replaced_count, 8);
    assert_eq!(lib.check(true).up_to_date_count, 8);
    for path in &first.dest_photo_paths {
        let local = Path::new(path);
        let rel = local.strip_prefix(&lib.local).unwrap();
        let expected = compute_file_md5(local).unwrap();
        assert_eq!(compute_file_md5(&drive.join(rel)).unwrap(), expected);
        assert_eq!(compute_file_md5(&lib.backup.join(rel)).unwrap(), expected);
    }
    assert_eq!(preview(&gpx).already_tagged_count, 8);
    let repeated = copy();
    assert_eq!(
        (
            repeated.files_moved,
            repeated.files_skipped,
            repeated.files_failed
        ),
        (0, 8, 0)
    );
    assert_eq!(fs::read_dir(&card).unwrap().count(), 8);

    // A deleted, geotagged DNG/JPEG pair stays deleted until an explicit restore.
    let pair: Vec<_> = first
        .dest_photo_paths
        .iter()
        .filter(|p| p.contains("DSCN0020."))
        .map(|p| (Path::new(p), compute_file_md5(Path::new(p)).unwrap()))
        .collect();
    assert_eq!(pair.len(), 2);
    for cloud in [false, true] {
        for (local, _) in &pair {
            assert!(local.starts_with(&lib.local));
            fs::remove_file(local).unwrap();
        }
        if cloud {
            assert_eq!(lib.sync(true, false), (0, 0));
            assert_eq!(lib.sync(true, true), (2, 0));
        } else {
            assert_eq!(sync_drive(false).pulled_count, 0);
            assert_eq!(sync_drive(true).pulled_count, 2);
        }
        for (local, expected) in &pair {
            assert_eq!(&compute_file_md5(local).unwrap(), expected);
        }
        assert_eq!(preview(&gpx).already_tagged_count, 8);
    }

    let moved = execute_import_plan(&make_plan("moved"), true, 4, true, &cancel, |_| {}).unwrap();
    assert_eq!(
        (moved.files_moved, moved.files_failed),
        (8, 0),
        "{:?}",
        moved.failures
    );
    assert_eq!(fs::read_dir(&card).unwrap().count(), 0);
}

#[test]
fn importing_an_account_preserves_existing_remotes_and_rejects_ambiguous_names() {
    let lib = Library::new();
    let new = lib.dir.path().join("new.conf");
    fs::write(&new, "\u{feff}[other]\ntype = dropbox\n").unwrap();
    import_rclone_config(&new, &lib.conf).unwrap();
    let original = fs::read(&lib.conf).unwrap();
    import_rclone_config(&new, &lib.conf).unwrap();
    assert_eq!(list_rclone_remotes(&lib.conf), ["testbackup", "other"]);
    fs::write(
        &new,
        "[third]\ntype = drive\n[testbackup]\ntype = onedrive\n",
    )
    .unwrap();
    assert!(import_rclone_config(&new, &lib.conf).is_err());
    assert_eq!(fs::read(&lib.conf).unwrap(), original);
}

#[test]
fn a_deleted_xmp_cannot_block_edits_in_another_library() {
    let first = Library::new();
    let mut other = Library::new();
    other.db = first.db.clone();
    other.drive = drive_profile(&other.db, &other.local);
    let name = "DSCN0020.XMP";
    for lib in [&first, &other] {
        lib.write(name, XMP, 1_700_000_000);
        assert_eq!(lib.drive_sync().pushed_count, 1);
    }
    fs::remove_file(first.local.join(name)).unwrap();
    assert_eq!(first.full_conflicts(false), 0);
    let five = XMP.replace("Rating=\"1\"", "Rating=\"5\"");
    other.write(name, &five, 1_700_000_001);
    assert_eq!(other.sync(false, false), (0, 0));
    other.assert_backup(name, &five);
    assert_eq!(first.db.deleted_sidecars().unwrap().len(), 1);
}
