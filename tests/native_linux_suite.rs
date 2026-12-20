#![cfg(all(target_os = "linux", feature = "wayland"))]

use std::{
    io::{Read, Write},
    os::unix::net::{UnixListener, UnixStream},
    process::Command,
};

fn doctor(advertise: bool) -> serde_json::Value {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("wayland-test");
    let listener = UnixListener::bind(&socket).unwrap();
    let server = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            // Session detection connects without a handshake.
            let mut request = [0; 12];
            if stream.read_exact(&mut request).is_err() {
                continue;
            }
            if &request == b"stop server!" {
                break;
            }
            let registry = u32::from_ne_bytes(request[8..].try_into().unwrap());
            stream.read_exact(&mut request).unwrap();
            let mut response = Vec::new();
            if advertise {
                // wl_registry.global(name, interface, version)
                let interface = b"zwlr_layer_shell_v1\0";
                response.extend(
                    [registry, 40 << 16, 1, 20]
                        .into_iter()
                        .flat_map(u32::to_ne_bytes),
                );
                response.extend(interface);
                response.extend(4u32.to_ne_bytes());
            }
            // wl_callback.done for wl_display.sync
            response.extend(&request[8..]);
            response.extend((12u32 << 16).to_ne_bytes());
            response.extend(1u32.to_ne_bytes());
            stream.write_all(&response).unwrap();
            let _ = stream.read(&mut [0]);
        }
    });
    let config = dir.path().join("offline.toml");
    std::fs::write(
        &config,
        "[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fountaindive"))
        .env_clear()
        .env("HOME", dir.path())
        .env("PATH", dir.path())
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .args(["doctor", "--json", "--session", "wayland", "--config"])
        .arg(config)
        .output()
        .unwrap();
    UnixStream::connect(socket)
        .unwrap()
        .write_all(b"stop server!")
        .unwrap();
    server.join().unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn doctor_distinguishes_layer_shell_from_capture_and_input() {
    for advertised in [false, true] {
        let report = doctor(advertised);
        let checks = report["checks"].as_array().unwrap();
        let check = |name| {
            checks
                .iter()
                .find(|c| c["name"] == name)
                .unwrap_or_else(|| panic!("{report}"))
        };
        let overlay = check("Wayland overlay");
        assert_eq!(overlay["ok"], advertised);
        let detail = overlay["detail"].as_str().unwrap();
        assert!(detail.contains(if advertised {
            "Guide"
        } else {
            "no zwlr_layer_shell_v1"
        }));
        assert_eq!(check("Input injection")["ok"], false);
        assert_eq!(check("Wayland capture")["ok"], false);
    }
}

#[test]
fn black_wayland_frame_does_not_blame_xwayland() {
    use fountaindive::desktop::wayland::WaylandDesktop;
    let mut image = image::RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 255]));
    let hint = WaylandDesktop::blank_capture_diagnostic(&image).unwrap();
    assert!(hint.contains("monitor") && !hint.contains("XWayland"));
    image.put_pixel(0, 1, image::Rgba([0, 0, 1, 255]));
    assert!(WaylandDesktop::blank_capture_diagnostic(&image).is_none());
}

#[test]
fn register_refreshes_plasma_5_cache_when_only_kf5_is_installed() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join("kbuildsycoca5");
    std::fs::write(&cache, "#!/bin/sh\necho \"$@\" > \"$HOME/refresh\"\n").unwrap();
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_fountaindive"))
        .env_clear()
        .env("HOME", home.path())
        .env("PATH", home.path())
        .arg("register")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join("refresh")).unwrap(),
        "--noincremental\n"
    );
}
