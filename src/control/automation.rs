//! Local patch: never let a script raise macOS's "FountainDive wants to
//! control <app>" prompt in the middle of a task.
//!
//! Before AppleScript (or a shell command running `osascript`) talks to an
//! app, the apps it names are checked with
//! `AEDeterminePermissionToAutomateTarget(..., askUserIfNeeded = false)`,
//! which answers without asking. An app that is not allowed yet, or was
//! refused, is not scripted: the step fails with a message that tells the
//! model to use the app's window instead, or to tell the user once that it
//! needs the Automation permission.

/// App names a script addresses: `application "X"`, `app "X"`, also with
/// escaped quotes inside a shell command. `application id "com.x"` gives a
/// bundle id directly, marked with a leading `id:`.
pub(super) fn targets(script: &str) -> Vec<String> {
    let text = script.replace("\\\"", "\"");
    let mut out: Vec<String> = Vec::new();
    for marker in ["application id \"", "application \"", "app \""] {
        let mut rest = text.as_str();
        while let Some(at) = rest.find(marker) {
            let before = &rest[..at];
            rest = &rest[at + marker.len()..];
            // "application id" was handled by its own marker.
            if marker == "application \"" && before.ends_with("id ") {
                continue;
            }
            let Some(end) = rest.find('"') else { break };
            let name = rest[..end].trim();
            if !name.is_empty() {
                let name = if marker == "application id \"" {
                    format!("id:{name}")
                } else {
                    name.to_owned()
                };
                if !out.contains(&name) {
                    out.push(name);
                }
            }
            rest = &rest[end..];
        }
    }
    out
}

/// Whether a script command addresses other apps through Apple events.
pub(super) fn scripts_apps(intent: &str, target: &str) -> bool {
    intent == "applescript"
        || (intent == "run_shell"
            && target
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '/' && c != '_')
                .any(|word| word.rsplit('/').next() == Some("osascript")))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Permission {
    Granted,
    /// Not decided yet: scripting it would put up the prompt.
    WouldAsk,
    Denied,
    /// No app by that name in the usual folders: AppleScript would show a
    /// "Where is ...?" chooser.
    NotFound,
    /// Could not tell (the check failed).
    Unknown,
}

#[cfg(target_os = "macos")]
mod mac {
    use super::Permission;
    use std::ffi::c_void;

    #[repr(C)]
    struct AEDesc {
        descriptor_type: u32,
        data_handle: *mut c_void,
    }

    #[link(name = "CoreServices", kind = "framework")]
    unsafe extern "C" {
        fn AECreateDesc(type_code: u32, data: *const c_void, size: isize, result: *mut AEDesc) -> i16;
        fn AEDisposeDesc(desc: *mut AEDesc) -> i16;
        fn AEDeterminePermissionToAutomateTarget(
            target: *const AEDesc,
            event_class: u32,
            event_id: u32,
            ask_user_if_needed: u8,
        ) -> i32;
    }

    const fn code(s: &[u8; 4]) -> u32 {
        u32::from_be_bytes(*s)
    }

    pub(super) fn check(bundle_id: &str) -> Result<Permission, i32> {
        let bytes = bundle_id.as_bytes();
        let mut desc = AEDesc {
            descriptor_type: 0,
            data_handle: std::ptr::null_mut(),
        };
        // SAFETY: the descriptor is created from a valid byte slice and
        // disposed of before returning; askUserIfNeeded is false, so no UI.
        let status = unsafe {
            let made = AECreateDesc(code(b"bund"), bytes.as_ptr().cast(), bytes.len() as isize, &mut desc);
            if made != 0 {
                return Err(i32::from(made));
            }
            let status = AEDeterminePermissionToAutomateTarget(&desc, code(b"****"), code(b"****"), 0);
            AEDisposeDesc(&mut desc);
            status
        };
        match status {
            0 => Ok(Permission::Granted),
            -1744 => Ok(Permission::WouldAsk),
            -1743 => Ok(Permission::Denied),
            other => Err(other),
        }
    }
}

/// The bundle id of an installed app, read from its Info.plist in the usual
/// app folders. Nothing is asked of the app or of AppleScript (which shows a
/// "Where is ...?" chooser for an unknown name).
#[cfg(target_os = "macos")]
async fn bundle_id(name: &str) -> Option<String> {
    if let Some(id) = name.strip_prefix("id:") {
        return Some(id.to_owned());
    }
    let file = format!("{}.app", name.trim_end_matches(".app"));
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let dirs = [
        Some(std::path::PathBuf::from("/Applications")),
        Some(std::path::PathBuf::from("/System/Applications")),
        Some(std::path::PathBuf::from("/System/Applications/Utilities")),
        Some(std::path::PathBuf::from("/Applications/Utilities")),
        Some(std::path::PathBuf::from("/System/Library/CoreServices")),
        home.map(|h| h.join("Applications")),
    ];
    let plist = dirs
        .into_iter()
        .flatten()
        .map(|dir| dir.join(&file).join("Contents/Info.plist"))
        .find(|path| path.is_file())?;
    let output = tokio::process::Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleIdentifier", "raw", "-o", "-"])
        .arg(&plist)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .ok()?;
    let id = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !id.is_empty()).then_some(id)
}

/// Local patch: what macOS would say to scripting `app`, without asking. The
/// check needs the app to be running; an app that is not is started in the
/// background first, which the script itself would do anyway.
#[cfg(target_os = "macos")]
pub(super) async fn permission(app: &str) -> Permission {
    let Some(id) = bundle_id(app).await else {
        return Permission::NotFound;
    };
    for attempt in 0..20 {
        let id_now = id.clone();
        match tokio::task::spawn_blocking(move || mac::check(&id_now)).await {
            Ok(Ok(answer)) => return answer,
            // procNotFound: start it hidden, then look again.
            Ok(Err(-600)) if attempt == 0 => {
                let _ = tokio::process::Command::new("/usr/bin/open")
                    .args(["-g", "-b", &id])
                    .stdin(std::process::Stdio::null())
                    .status()
                    .await;
            }
            Ok(Err(-600)) => {}
            _ => return Permission::Unknown,
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    Permission::Unknown
}

#[cfg(not(target_os = "macos"))]
pub(super) async fn permission(_app: &str) -> Permission {
    Permission::Granted
}

/// Local patch: Some(message) when the script must not run because an app
/// it scripts has not been allowed (or was refused) to be controlled.
pub(super) async fn blocked(intent: &str, target: &str) -> Option<String> {
    if !scripts_apps(intent, target) {
        return None;
    }
    for app in targets(target) {
        let name = app.strip_prefix("id:").unwrap_or(&app).to_owned();
        match permission(&app).await {
            Permission::Granted | Permission::Unknown => {}
            Permission::WouldAsk => {
                tracing::warn!(app = %name, "script not run: it would ask for Automation permission");
                return Some(format!(
                    "Not run: FountainDive is not yet allowed to control {name}, and scripting it would put a macOS permission prompt in front of the user. Do not script {name} again. Go straight to the next most direct route: a shell command if one can do it (files, folders, links, aliases, opening things), otherwise {name}'s own window with clicks and keys. Only if neither can, tell the user once that it needs the Automation permission for {name} (System Settings > Privacy & Security > Automation) and why."
                ));
            }
            Permission::NotFound => {
                tracing::warn!(app = %name, "script not run: no such app");
                return Some(format!(
                    "Not run: there is no app called {name} in the Applications folders, and scripting it would make macOS ask the user where it is. Check the app's exact name, or use launch_app or the screen."
                ));
            }
            Permission::Denied => {
                tracing::warn!(app = %name, "script not run: Automation permission refused");
                return Some(format!(
                    "Not run: the user has not allowed FountainDive to control {name} (Automation permission). Do not script {name} again. Use a shell command if one can do it, otherwise {name}'s own window, or tell the user once that it needs that permission."
                ));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_targets_are_read_from_tell_blocks_in_any_quoting() {
        assert_eq!(targets("tell application \"Notes\" to activate"), ["Notes"]);
        assert_eq!(
            targets("osascript -e 'tell application \"Brave Browser\" to get URL of tabs of windows'"),
            ["Brave Browser"]
        );
        assert_eq!(
            targets("osascript -e \"tell app \\\"Reminders\\\" to make new reminder\""),
            ["Reminders"]
        );
        assert_eq!(
            targets("tell application id \"com.apple.Notes\" to activate\ntell application \"System Events\" to keystroke \"a\""),
            ["id:com.apple.Notes", "System Events"]
        );
        assert!(targets("display dialog \"hi\"").is_empty());
    }

    #[test]
    fn only_scripts_that_send_apple_events_are_checked() {
        assert!(scripts_apps("applescript", "tell application \"Notes\" to activate"));
        assert!(scripts_apps("run_shell", "osascript -e 'tell app \"Notes\" to quit'"));
        assert!(scripts_apps("run_shell", "/usr/bin/osascript x.scpt"));
        assert!(!scripts_apps("run_shell", "ls ~/Desktop && echo osascripts"));
        assert!(!scripts_apps("read_url", "https://example.com"));
    }
}
