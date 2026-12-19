//! A test that every backend command is listed in all three places a Tauri app needs it:
//! `generate_handler![..]` in `lib.rs`, `APP_COMMANDS` in `build.rs` (the app ACL manifest) and
//! an `allow-<command>` in some window's capability. A command missing from one of them fails
//! only at run time, with a silent "not allowed" in the window, so the test catches it first.
//!
//! Add `#[cfg(test)] mod command_check;` to `lib.rs`, then:
//!
//! ```rust,ignore
//! #[test]
//! fn every_command_is_registered_listed_and_allowed() {
//!     crate::command_check::check(
//!         include_str!("lib.rs"),
//!         include_str!("../build.rs"),
//!         &[include_str!("../capabilities/main.json"), include_str!("../capabilities/tray.json")],
//!     );
//! }
//! ```

use std::collections::BTreeSet;

/// Command names in `generate_handler![ ... ]` (the part after the last `::`).
pub fn registered_commands(lib_rs: &str) -> BTreeSet<String> {
    let start = lib_rs
        .find("generate_handler![")
        .expect("generate_handler! in lib.rs")
        + "generate_handler![".len();
    let end = start + lib_rs[start..].find(']').expect("end of generate_handler!");
    lib_rs[start..end]
        .split(',')
        .flat_map(|chunk| chunk.lines())
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("//"))
        .map(|l| {
            l.trim_end_matches(',')
                .rsplit("::")
                .next()
                .unwrap_or(l)
                .trim()
                .to_string()
        })
        .filter(|l| !l.is_empty())
        .collect()
}

/// Names in `const APP_COMMANDS: &[&str] = &[ ... ];` of `build.rs`.
pub fn manifest_commands(build_rs: &str) -> BTreeSet<String> {
    let start = build_rs
        .find("APP_COMMANDS: &[&str] = &[")
        .expect("APP_COMMANDS in build.rs");
    let end = start + build_rs[start..].find("];").expect("end of APP_COMMANDS");
    build_rs[start..end]
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("//"))
        .flat_map(|l| {
            l.split('"')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// `allow-<command>` permissions in one capability file, as command names.
pub fn granted_commands(capability_json: &str) -> BTreeSet<String> {
    let value: serde_json::Value =
        serde_json::from_str(capability_json).expect("capability file is JSON");
    value["permissions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str())
        .filter_map(|p| p.strip_prefix("allow-"))
        .map(|p| p.replace('-', "_"))
        .collect()
}

/// Panics with the names that are missing from one of the three lists.
pub fn check(lib_rs: &str, build_rs: &str, capabilities: &[&str]) {
    let registered = registered_commands(lib_rs);
    let manifest = manifest_commands(build_rs);
    let granted: BTreeSet<String> = capabilities
        .iter()
        .flat_map(|c| granted_commands(c))
        .collect();

    let not_in_manifest: Vec<_> = registered.difference(&manifest).collect();
    let not_registered: Vec<_> = manifest.difference(&registered).collect();
    let never_allowed: Vec<_> = registered.difference(&granted).collect();
    let allowed_unknown: Vec<_> = granted.difference(&registered).collect();
    assert!(
        not_in_manifest.is_empty()
            && not_registered.is_empty()
            && never_allowed.is_empty()
            && allowed_unknown.is_empty(),
        "commands out of step:\n  registered but not in build.rs APP_COMMANDS: {not_in_manifest:?}\n  in APP_COMMANDS but not registered: {not_registered:?}\n  registered but no window allows it: {never_allowed:?}\n  allowed but not a command: {allowed_unknown:?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIB: &str = r#"
        .invoke_handler(tauri::generate_handler![
            settings_file::get_theme,
            // a comment
            commands::list_apps,
            quit::request_quit
        ])
    "#;
    const BUILD: &str = r#"
        const APP_COMMANDS: &[&str] = &[
            "get_theme",
            "list_apps", "request_quit",
        ];
    "#;

    #[test]
    fn matching_lists_pass() {
        check(
            LIB,
            BUILD,
            &[
                r#"{"permissions": ["core:default", "allow-get-theme", "allow-list-apps"]}"#,
                r#"{"permissions": ["allow-request-quit"]}"#,
            ],
        );
    }

    #[test]
    #[should_panic(expected = "registered but no window allows it")]
    fn a_command_no_window_allows_fails() {
        check(LIB, BUILD, &[r#"{"permissions": ["allow-get-theme"]}"#]);
    }

    #[test]
    fn parses_each_list() {
        assert_eq!(registered_commands(LIB).len(), 3);
        assert!(manifest_commands(BUILD).contains("request_quit"));
        assert!(
            granted_commands(r#"{"permissions":["allow-open-data-folder"]}"#)
                .contains("open_data_folder")
        );
    }
}
