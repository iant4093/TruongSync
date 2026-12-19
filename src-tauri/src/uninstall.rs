//! Clean uninstall: what the app removes when it is uninstalled. See "Uninstall and app data"
//! in `desktop-shell/README.md`.
//!
//! The Windows uninstaller (`installer/installer.nsh`) and TruongLauncher's uninstall on Mac run
//! `<app> --uninstall-cleanup`, with `--delete-data` when the user chose to delete the app's
//! data, before the app's files are removed. `main.rs` calls [`requested`] first thing; when it
//! returns `Some`, it calls [`run`] and exits without starting Tauri, so no window, tray icon or
//! single-instance hand-off happens.
//!
//! - Always: undo everything the app registered with the system (login items, helpers it
//!   started, handlers, drivers), so nothing keeps running or points at a removed app, and clear
//!   logs and temporary caches, which rebuild by themselves ([`clear_rebuildable`]). Data that
//!   takes long to rebuild (thumbnails, face and search data, downloaded models) stays.
//! - With `--delete-data`: also remove what the app keeps outside its identifier-named folders
//!   (the uninstaller and the launcher remove those), and sign-ins it saved elsewhere.
//! - Never: the user's own files (photos, clips, exports, synced folders), even with
//!   `--delete-data`.
//!
//! Every step is best effort and quiet: a step that fails must not stop the uninstall.

// Shared toolkit: each app uses only some helpers.
#![allow(dead_code)]

use std::path::Path;

pub const CLEANUP_ARG: &str = "--uninstall-cleanup";
pub const DELETE_DATA_ARG: &str = "--delete-data";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cleanup {
    /// The user chose to delete the app's settings and data too.
    pub delete_data: bool,
}

/// `Some` when this process was started to clean up for an uninstall.
pub fn requested() -> Option<Cleanup> {
    from_args(std::env::args().skip(1))
}

pub fn from_args<I: IntoIterator<Item = String>>(args: I) -> Option<Cleanup> {
    let args: Vec<String> = args.into_iter().collect();
    args.iter().any(|a| a == CLEANUP_ARG).then(|| Cleanup {
        delete_data: args.iter().any(|a| a == DELETE_DATA_ARG),
    })
}

/// Removes `dir` and everything in it, except entries directly inside it whose names are in
/// `keep` (the user's own files). A kept folder that is empty goes too. `dir` stays only when
/// something in it was kept. A symlinked `dir` is left alone.
pub fn remove_dir_keeping(dir: &Path, keep: &[&str]) {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut kept = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        let name = entry.file_name();
        let keep_it = name
            .to_str()
            .is_some_and(|n| keep.iter().any(|k| n.eq_ignore_ascii_case(k)));
        if keep_it && !(is_dir && dir_is_empty(&path)) {
            kept = true;
            continue;
        }
        let _ = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
    if !kept {
        let _ = std::fs::remove_dir(dir);
    }
}

fn dir_is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut e| e.next().is_none())
}

/// Removes a value from `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` and the matching
/// entry Task Manager keeps for it, such as a login item named after the app.
#[cfg(target_os = "windows")]
pub fn remove_run_value(name: &str) {
    for key in [
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run",
    ] {
        reg(&["delete", key, "/v", name, "/f"]);
    }
}

/// Removes a per-user registry key and everything under it, such as `HKCU\Software\Classes\...`.
#[cfg(target_os = "windows")]
pub fn remove_reg_tree(key: &str) {
    reg(&["delete", key, "/f"]);
}

/// Removes one value from a per-user registry key.
#[cfg(target_os = "windows")]
pub fn remove_reg_value(key: &str, name: &str) {
    reg(&["delete", key, "/v", name, "/f"]);
}

#[cfg(target_os = "windows")]
fn reg(args: &[&str]) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Ends the app's helper processes by file name, such as `truongclips-daemon.exe`, so the
/// uninstaller can remove their files. Give helpers names no other app uses.
#[cfg(target_os = "windows")]
pub fn end_helpers(exe_name: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("taskkill")
        .args(["/F", "/T", "/IM", exe_name])
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Stops and removes `~/Library/LaunchAgents/<name>.plist`, such as the login item Tauri's
/// autostart plugin writes (named after `productName`) or an agent the app installed.
#[cfg(target_os = "macos")]
pub fn remove_launch_agent(name: &str) {
    let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
        return;
    };
    let plist = home
        .join("Library/LaunchAgents")
        .join(format!("{name}.plist"));
    if std::fs::symlink_metadata(&plist).is_err() {
        return;
    }
    let uid = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&home).map(|m| m.uid()).unwrap_or(0)
    };
    let _ = std::process::Command::new("/bin/launchctl")
        .arg("bootout")
        .arg(format!("gui/{uid}"))
        .arg(&plist)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let _ = std::fs::remove_file(&plist);
}

/// Ends the app's helper processes with this name on Mac (`pkill -x`), for helpers that are
/// not started by launchd.
#[cfg(target_os = "macos")]
pub fn end_helpers(process_name: &str) {
    let _ = std::process::Command::new("/usr/bin/pkill")
        .args(["-x", process_name])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Deletes a saved sign-in from the login keychain (macOS) or Credential Manager (Windows), as
/// the `keyring` crate stores it.
pub fn remove_saved_secret(service: &str, account: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/security")
            .args(["delete-generic-password", "-s", service, "-a", account])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("cmdkey")
            .arg(format!("/delete:{account}.{service}"))
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = (service, account);
}

/// Clears what an app rebuilds by itself, for every uninstall: the WebView's HTTP, code and GPU
/// caches (not its storage, which can hold settings) and, on Mac, `~/Library/Caches/<id>` and
/// `~/Library/Logs/<id>`. Pass the app's `identifier`.
pub fn clear_rebuildable(identifier: &str) {
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let webview = std::path::PathBuf::from(local)
            .join(identifier)
            .join("EBWebView");
        for dir in ["GrShaderCache", "ShaderCache", "GraphiteDawnCache"] {
            remove_dir_keeping(&webview.join(dir), &[]);
        }
        for dir in [
            "Cache",
            "Code Cache",
            "GPUCache",
            "DawnGraphiteCache",
            "DawnWebGPUCache",
        ] {
            remove_dir_keeping(&webview.join("Default").join(dir), &[]);
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        let library = std::path::PathBuf::from(home).join("Library");
        remove_dir_keeping(&library.join("Caches").join(identifier), &[]);
        remove_dir_keeping(&library.join("Logs").join(identifier), &[]);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = identifier;
}

// ---------------------------------------------------------------------------------------------
// TruongSync

/// The uninstall clean-up for TruongSync.
pub fn run(cleanup: Cleanup) {
    clear_rebuildable("com.iantruong.truongsync");
    // Start at login (tauri-plugin-autostart, named after productName).
    #[cfg(target_os = "windows")]
    remove_run_value("TruongSync");
    #[cfg(target_os = "macos")]
    remove_launch_agent("TruongSync");

    // "Open when a camera card is inserted": the Mac mount LaunchAgent and the Windows AutoPlay
    // handler.
    let _ = truongsync_desktop_lib::auto_launch::set_os_native_auto_launch(false);

    // The app's folder (data_home.rs) and the folder versions before it used.
    let home = truongsync_desktop_lib::data_move::home();
    let old_dir = truongsync_desktop_lib::data_move::old_dir();
    remove_dir_keeping(&home.cache(), &[]);
    remove_dir_keeping(&home.logs(), &[]);
    remove_dir_keeping(&old_dir.join("logs"), &[]);

    if cleanup.delete_data {
        // Settings, history and cloud sign-ins (rclone.conf), in the app's folder and in the
        // folder older versions used. Imported photos live in the import folders the user
        // picked, never here.
        // Only the app's own entries: on Windows the folder is also where the app is installed.
        home.remove_app_data(&[]);
        if old_dir != home.root {
            remove_dir_keeping(&old_dir, &[]);
        } else {
            // On Mac the old files sat in the same folder; remove only those.
            for name in ["state.db", "state.db-wal", "state.db-shm", "rclone.conf"] {
                let _ = std::fs::remove_file(old_dir.join(name));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_flags() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(from_args(args(&["--autostart"])), None);
        assert_eq!(
            from_args(args(&[CLEANUP_ARG])),
            Some(Cleanup { delete_data: false })
        );
        assert_eq!(
            from_args(args(&[CLEANUP_ARG, DELETE_DATA_ARG])),
            Some(Cleanup { delete_data: true })
        );
        assert_eq!(from_args(args(&[DELETE_DATA_ARG])), None);
    }

    #[test]
    fn keeps_the_users_files() {
        let root = std::env::temp_dir().join(format!("uninstall-keep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("uploads/2026")).unwrap();
        std::fs::write(root.join("uploads/2026/a.jpg"), b"x").unwrap();
        std::fs::create_dir_all(root.join("thumbnails")).unwrap();
        std::fs::write(root.join("library.db"), b"x").unwrap();
        remove_dir_keeping(&root, &["uploads"]);
        assert!(root.join("uploads/2026/a.jpg").is_file());
        assert!(!root.join("thumbnails").exists());
        assert!(!root.join("library.db").exists());

        std::fs::remove_file(root.join("uploads/2026/a.jpg")).unwrap();
        std::fs::remove_dir(root.join("uploads/2026")).unwrap();
        remove_dir_keeping(&root, &["uploads"]);
        assert!(!root.exists(), "an empty kept folder goes with the rest");
    }
}
