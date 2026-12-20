#![cfg(target_os = "linux")]

use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_fountaindive");

/// `FOUNTAINDIVE_SESSION` is how some users pick a session without a flag, so it
/// must travel with the printed command too. An explicit flag still wins.
#[test]
fn printed_mcp_config_keeps_a_session_chosen_through_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let print = |value: &str, args: &[&str]| {
        Command::new(BIN)
            .args(["mcp", "--print-config"])
            .args(args)
            .env("HOME", dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env("FOUNTAINDIVE_SESSION", value)
            .output()
            .unwrap()
    };
    let command = |output: &std::process::Output| -> Vec<String> {
        let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        serde_json::from_value(config["mcp"]["servers"]["fountaindive"]["command"].clone()).unwrap()
    };
    let output = print("WL", &[]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(command(&output)[1..], ["mcp", "--session", "wayland"]);

    let output = print("wayland", &["--session", "x11"]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(command(&output)[1..], ["mcp", "--session", "x11"]);

    // Printing config still works when the environment names no valid session.
    let output = print("not-a-session", &[]);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(command(&output)[1..], ["mcp"]);
}
