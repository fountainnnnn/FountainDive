use super::*;
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};
use wayland_client::Connection;

#[test]
fn missing_layer_shell_reports_the_compositor_limitation() {
    let (client, mut server) = UnixStream::pair().unwrap();
    server
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    // A compositor with an empty registry still answers wl_display.sync.
    let compositor = std::thread::spawn(move || {
        let mut request = [0; 12];
        server.read_exact(&mut request).unwrap(); // get_registry
        server.read_exact(&mut request).unwrap(); // sync
        let mut done = [0; 12];
        done[..4].copy_from_slice(&request[8..]);
        done[4..8].copy_from_slice(&(12u32 << 16).to_ne_bytes());
        server.write_all(&done).unwrap();
        server
    });
    let result = Windows::from_connection(Connection::from_socket(client).unwrap());
    assert!(matches!(result, Err(OverlayError::Unavailable(reason))
        if reason.contains("compositor lacks zwlr_layer_shell_v1")));
    compositor.join().unwrap();
}

#[test]
fn display_only_hud_sleeps_until_woken() -> ResultOf<()> {
    if std::env::var_os("FOUNTAINDIVE_TEST_WAYLAND").is_none() {
        return Ok(());
    }
    assert_eq!(has_layer_shell(), Some(true));
    let mut hud = Windows::new()?;
    assert!(!hud.supports_confirmation());
    assert_eq!(hud.poll_interval(), None);
    assert_eq!(
        hud.capture_strategy()?,
        crate::overlay::CaptureStrategy::Hide
    );
    let displays = hud.displays()?;
    let primary = displays.first().expect("wayland screen");
    assert!(primary.bounds.width > 0 && primary.bounds.height > 0);
    assert!(hud.ui_scale(primary)? > 0.);
    assert!(hud.poll()?.is_empty());
    let wake = hud.waker().expect("worker needs an out-of-band wakeup");
    wake();
    let start = std::time::Instant::now();
    hud.wait(Some(Duration::from_secs(1)))?;
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(hud.poll()?.is_empty());
    Ok(())
}

#[test]
fn retained_canvas_survives_scale_only_redraw() -> ResultOf<()> {
    if std::env::var_os("FOUNTAINDIVE_TEST_SWAY").is_none() {
        return Ok(());
    }
    fn scale(value: &str) {
        assert!(
            std::process::Command::new("swaymsg")
                .args(["output", "HEADLESS-1", "scale", value])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            scale("1.5");
        }
    }
    let mut hud = Windows::new()?;
    let workspace = hud.workspace()?;
    let mut canvas = Pixmap::new(workspace.width, workspace.height).unwrap();
    canvas.fill(tiny_skia::Color::from_rgba8(11, 30, 77, 255));
    let pill = Pixmap::new(30, 30).unwrap();
    let bounds = Rect {
        x: 90,
        y: 0,
        width: 30,
        height: 30,
    };
    hud.draw(Some(&canvas), &pill, workspace, bounds)?;
    hud.set_visible(true)?;
    let _restore = Restore;
    scale("1");
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        hud.wait(Some(Duration::from_millis(50)))?;
        if hud.poll()?.iter().any(|e| matches!(e, UiInput::Redraw)) {
            break;
        }
    }
    let displays = hud.displays()?;
    assert_eq!(hud.ui_scale(&displays[0])?, 1.);
    assert_eq!(hud.workspace()?, workspace);
    hud.draw(None, &pill, workspace, bounds)?;
    hud.set_visible(true)?;
    let shot = std::process::Command::new("grim")
        .arg("-")
        .output()
        .unwrap();
    let image = image::load_from_memory(&shot.stdout).unwrap().to_rgb8();
    assert_eq!(image.get_pixel(5, 5).0, [11, 30, 77]);
    Ok(())
}

/// An isolated 960x540 wlroots output at 150%. The screenshot is taken by an
/// independent client so the test checks the final placement and channel order.
#[test]
fn fractional_output_maps_hides_and_restores_both_surfaces() -> ResultOf<()> {
    if std::env::var_os("FOUNTAINDIVE_TEST_WLR").is_none() {
        return Ok(());
    }
    let screenshot = || {
        let shot = std::process::Command::new("grim")
            .args(["-s", "1.5", "-"])
            .output()
            .unwrap();
        assert!(
            shot.status.success(),
            "{}",
            String::from_utf8_lossy(&shot.stderr)
        );
        image::load_from_memory(&shot.stdout).unwrap().to_rgb8()
    };
    let mut hud = Windows::new()?;
    let workspace = hud.workspace()?;
    assert_eq!((workspace.width, workspace.height), (960, 540));
    let displays = hud.displays()?;
    assert_eq!(hud.ui_scale(&displays[0])?, 1.5);
    let mut canvas = Pixmap::new(960, 540).unwrap();
    canvas.fill(tiny_skia::Color::from_rgba8(220, 31, 9, 255));
    let mut pill = Pixmap::new(60, 45).unwrap();
    pill.fill(tiny_skia::Color::from_rgba8(20, 95, 238, 255));
    let bounds = Rect {
        x: 300,
        y: 90,
        width: 60,
        height: 45,
    };
    let before = screenshot();
    hud.draw(Some(&canvas), &pill, workspace, bounds)?;
    hud.set_visible(true)?;
    let shown = screenshot();
    assert_eq!(shown.get_pixel(10, 10).0, [220, 31, 9]);
    assert_eq!(shown.get_pixel(308, 104).0, [20, 95, 238]);
    assert_eq!(shown.get_pixel(372, 104).0, [220, 31, 9]);
    hud.set_visible(false)?;
    assert_eq!(screenshot(), before);
    hud.set_visible(true)?;
    assert_eq!(screenshot(), shown);
    Ok(())
}

#[test]
fn pointer_routes_only_local_controls_and_scales_each_surface() {
    use super::pointer::{Action, translate};
    let bounds = Rect {
        x: 1728,
        y: 30,
        width: 144,
        height: 144,
    };
    let logical = Rect {
        x: 1152,
        y: 20,
        width: 96,
        height: 96,
    };
    let shape = InputShape {
        rect: Rect {
            x: 0,
            y: 0,
            ..bounds
        },
        radius_px: 0,
    };
    let event = |role, action| translate(role, bounds, logical, shape, (21.5, 28.), action);
    assert!(event(Role::Canvas, Action::Press).is_none());
    assert!(matches!(
        event(Role::Companion, Action::Motion),
        Some(UiInput::Motion(1760, 72))
    ));
    assert!(matches!(
        event(Role::Companion, Action::Press),
        Some(UiInput::Press(1760, 72))
    ));
    assert!(matches!(
        event(Role::Companion, Action::Release),
        Some(UiInput::Release(1760, 72))
    ));
    assert!(matches!(
        event(Role::Panel, Action::Press),
        Some(UiInput::PanelClick(32, 42))
    ));
    assert!(matches!(
        event(Role::Panel, Action::Release),
        Some(UiInput::PanelDrag(32, 42, true))
    ));
    assert!(matches!(
        event(Role::Panel, Action::Scroll(-1)),
        Some(UiInput::PanelScroll(-1))
    ));
}

#[test]
fn full_pill_mask_and_half_open_edges_survive_fractional_scaling() {
    use pointer::{Action, translate};
    let host = Rect {
        x: -1920,
        y: -50,
        width: 1920,
        height: 1080,
    };
    let bounds = Rect {
        x: -1139,
        y: -32,
        width: 357,
        height: 66,
    };
    let dest = surface::logical_rect(bounds, host, (1280, 720));
    assert_eq!(
        dest,
        Rect {
            x: 521,
            y: 12,
            width: 238,
            height: 44
        }
    );
    let input = InputShape {
        rect: Rect {
            x: 0,
            y: 0,
            ..bounds
        },
        radius_px: 33,
    };
    let mut regions = Vec::new();
    surface::input_runs(input, dest, bounds, |r| regions.push(r));
    let hit = |x, y| regions.iter().any(|r| r.contains(x, y));
    assert!(hit(20, 10) && hit(237, 22) && hit(0, 22));
    assert!(!hit(0, 0) && !hit(238, 22) && !hit(20, 44));
    let event = |x, y, action| translate(Role::Pill, bounds, dest, input, (x, y), action);
    assert!(matches!(
        event(20., 10., Action::Press),
        Some(UiInput::PillClick(30, 15))
    ));
    assert!(event(20., 10., Action::Release).is_none());
    assert!(event(0., 0., Action::Press).is_none());
    assert!(event(238., 22., Action::Press).is_none());
    assert!(event(20., 44., Action::Press).is_none());

    let clipped = InputShape {
        rect: Rect {
            x: 330,
            y: 6,
            width: 27,
            height: 54,
        },
        radius_px: 0,
    };
    regions.clear();
    surface::input_runs(clipped, dest, bounds, |r| regions.push(r));
    assert_eq!(
        regions,
        [Rect {
            x: 220,
            y: 4,
            width: 18,
            height: 36
        }]
    );
}
