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
    assert_eq!(sync(), (1, 5));
    lib.write("both.XMP", &rating(4), 1_700_000_002);
    assert_eq!(sync(), (0, 5));
    for name in ["empty.jpg", "truncated.dng", "same.raw", "empty.xmp"] {
        lib.assert_backup(name, XMP);
    }
    lib.assert_backup("same.xmp", &rating(5));
    lib.assert_backup("both.XMP", &rating(3));
    lib.write("empty.xmp", &rating(2), 1_700_000_003);
    assert_eq!(sync(), (1, 4));
    lib.assert_backup("empty.xmp", &rating(2));
    for partial in [
        &XMP[..32],
        &XMP[..XMP.len() - 1],
        "<x:xmpmeta><rdf:RDF></x:xmpmeta>",
    ] {
        lib.write("same.xmp", partial, 1_700_000_004);
        assert_eq!(sync(), (0, 5));
        lib.assert_backup("same.xmp", &rating(5));
    }
    lib.write("same.xmp", &rating(3), 1_700_000_005);
    assert_eq!(sync(), (1, 4));
    lib.assert_backup("same.xmp", &rating(3));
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
    assert_eq!(lib.check(true).conflicts.len(), 4);
}

#[test]
fn backup_only_files_keep_checksums_and_deletions_after_case_changes() {
    for cloud in [false, true] {
        if cloud && resolve_rclone_binary(None).is_none() {
            continue;
        }
        let lib = Library::new();
        let sync = |restore| {
            if cloud {
                let r = lib.run_cloud(restore);
                assert_eq!(r.failed_count, 0);
                (r.downloaded_count, r.conflicts_count)
            } else {
                let r = lib.run_drive(restore);
                assert_eq!(r.failed_count, 0);
                (r.pulled_count, r.conflicts_count)
            }
        };
        let full = || {
            if cloud {
                lib.check(true).conflicts.len()
            } else {
                verify_external_roots(
                    &lib.drive,
                    &lib.local,
                    &lib.backup,
                    &lib.db,
                    true,
                    false,
                    &CancellationToken::new(),
                )
                .unwrap()
                .conflicts
                .len()
            }
        };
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
                lib.write("reappeared.jpg", "new local photo", 1_700_000_123);
            }
        },
    )
    .unwrap();
    assert_eq!(
        (res.downloaded_count, res.conflicts_count, res.failed_count),
        (1, 1, 1)
    );
    assert_eq!(
        fs::read_to_string(lib.local.join("valid.jpg")).unwrap(),
        "valid.jpg"
    );
    assert!(!lib.local.join("changed.jpg").exists());
    assert_eq!(
        fs::read_to_string(lib.local.join("reappeared.jpg")).unwrap(),
        "new local photo"
    );
    let after = lib.db.load_manifest_map("cloud", &lib.cloud.id).unwrap();
    assert_eq!(
        after["changed.jpg"].md5_hash,
        before["changed.jpg"].md5_hash
    );
    assert_eq!(fs::read_dir(&lib.local).unwrap().count(), 2);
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

#[test]
fn no_native_md5_full_check_compares_bytes_and_verifies_same_size_gps_updates() {
    let Some(bin) = resolve_rclone_binary(None) else {
        return;
    };
    let lib = Library::new();
    // rclone's local crypt wrapper is a writable backend without native MD5.
    let fixture = std::process::Command::new(&bin)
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
    let sync_drive = || {
        sync_external_roots(
            &lib.drive,
            &lib.local,
            &drive,
            true,
            None,
            db,
            &settings,
            false,
            &cancel,
            |_, _, _, _| {},
        )
        .unwrap()
    };
    assert_eq!(sync_drive().pushed_count, 8);
    assert_eq!(lib.cloud_sync().uploaded_count, 8);

    let mut gpx = load_gpx_files(&[]).unwrap();
    let preview = |track: &truongsync_geo::gpx::ParsedGpx| {
        build_geotag_plan(&first.dest_photo_paths, track, 0, 900, false, &settings).unwrap()
    };
    let raw = preview(&gpx);
    assert_eq!(raw.already_tagged_count, 0);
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
        rec.remember_copy(db).unwrap();
        db.record_intentional_update(&rec.path, &rec.pre_md5, &rec.post_md5, "gps_backfill")
            .unwrap();
    }
    assert_eq!(sync_drive().backfill_replaced_count, 8);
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
