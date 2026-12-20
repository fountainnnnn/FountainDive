use fountaindive::overlay::companion::{
    CompanionState::*, SkinCatalog, SkinFrame, SkinId, SkinLoadOutcome,
};
use image::{Rgba, RgbaImage};
use std::{fs, path::Path};
use tempfile::TempDir;

fn fixture(manifest: &str) -> (TempDir, SkinCatalog, SkinId) {
    let root = tempfile::tempdir().unwrap();
    let catalog = SkinCatalog::new(root.path()).unwrap();
    let id = "reef".parse().unwrap();
    let path = catalog.manifest_path(&id);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, manifest).unwrap();
    (root, catalog, id)
}

fn png(path: &Path, size: u32, color: [u8; 4]) {
    RgbaImage::from_pixel(size, size, Rgba(color))
        .save(path)
        .unwrap();
}

#[test]
fn overlay_skin_decodes_premultiplied_looping_frames_and_falls_back_per_state() {
    let (_root, mut catalog, id) = fixture(
        "fps=24\n[states]\nidle='a.png'\nlistening=['a.png','b.png']\nacting=['b.png','missing.png']",
    );
    let path = catalog.manifest_path(&id);
    let pack = path.parent().unwrap();
    png(&pack.join("a.png"), 3, [255, 0, 0, 128]);
    png(&pack.join("b.png"), 2, [0, 255, 0, 255]);
    assert_eq!(catalog.load(&id), SkinLoadOutcome::Selected);
    assert_eq!(catalog.active(), &id);
    assert_eq!(catalog.fps(), 24);
    assert_eq!(catalog.frame_count(Listening), 2);
    assert_eq!(
        &catalog.pixmap(Idle, 0).unwrap().data()[..4],
        &[128, 0, 0, 128]
    );
    assert_eq!(
        &catalog.pixmap(Listening, 3).unwrap().data()[..4],
        &[0, 255, 0, 255]
    );
    for state in [Acting, Confirm] {
        assert!(catalog.pixmap(state, 0).is_none());
        assert_eq!(catalog.frame(state, 0), SkinFrame::BuiltIn);
    }

    assert_eq!(catalog.load(&SkinId::default()), SkinLoadOutcome::BuiltIn);
    assert_eq!(catalog.retained_bytes(), 0);
    assert!(catalog.pixmap(Idle, 0).is_none());
}

#[test]
fn overlay_skin_worker_coalesces_100_switches_and_discards_unread_results() {
    use fountaindive::overlay::companion::SkinWorker;
    use std::{sync::mpsc, thread, time::Duration};

    let (root, catalog, id) = fixture("[states]\nidle='idle.png'");
    png(
        &catalog.manifest_path(&id).with_file_name("idle.png"),
        1,
        [255; 4],
    );

    let (notify, notified) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let timeout = Duration::from_secs(5);
    let mut worker = SkinWorker::with_wake(root.path(), move || {
        if notify.send(thread::current().id()).is_ok() {
            let _ = resumed.recv_timeout(timeout);
        }
    })
    .unwrap();
    worker.request(SkinId::default());
    let worker_thread = notified.recv_timeout(timeout).unwrap();
    assert_ne!(worker_thread, thread::current().id());

    // Keep the first update unread and the worker paused until all requests are in.
    let mut revision = 0;
    for n in 0..100 {
        revision = worker.request(if n % 2 == 0 {
            SkinId::default()
        } else {
            id.clone()
        });
    }
    assert!(worker.try_recv().is_none());
    resume.send(()).unwrap();
    assert_eq!(notified.recv_timeout(timeout).unwrap(), worker_thread);
    let update = worker.try_recv().unwrap();
    assert_eq!(update.revision, revision);
    assert_eq!(update.requested, id);
    assert_eq!(update.outcome, SkinLoadOutcome::Selected);
    assert_eq!(update.catalog.active(), &id);
    assert_eq!(update.available, [SkinId::default(), id]);
    assert_eq!(update.catalog.pixmap(Idle, 0).unwrap().data(), &[255; 4]);
    assert!(worker.try_recv().is_none());
    resume.send(()).unwrap();
}

#[test]
fn overlay_skin_rejects_apng_chunks_anywhere_and_truncated_pngs() {
    let (_root, mut catalog, id) = fixture("[states]\nidle='idle.png'");
    let path = catalog.manifest_path(&id).with_file_name("idle.png");
    png(&path, 1, [255; 4]);
    let original = fs::read(&path).unwrap();
    let end = original.len() - 12;
    // A first-frame decoder may never inspect chunks following IDAT.
    for tag in [b"acTL", b"fcTL", b"fdAT"] {
        let mut bytes = original[..end].to_vec();
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(tag);
        bytes.extend_from_slice(&[0; 4]);
        bytes.extend_from_slice(&original[end..]);
        fs::write(&path, bytes).unwrap();
        assert_eq!(catalog.load(&id), SkinLoadOutcome::Fallback, "{tag:?}");
    }
    for truncated in [&original[..end], &original[..15], b"not a PNG"] {
        fs::write(&path, truncated).unwrap();
        assert_eq!(catalog.load(&id), SkinLoadOutcome::Fallback);
    }
}

#[cfg(unix)]
#[test]
fn overlay_skin_rejects_links_at_pack_manifest_and_asset_and_disallows_traversal() {
    use std::os::unix::fs::symlink;
    let (root, mut catalog, id) = fixture(
        "[states]\nidle='alias.png'\nlistening='../outside.png'\nthinking='inside.png'\nacting='other.png'",
    );
    let path = catalog.manifest_path(&id);
    let pack = path.parent().unwrap();
    let outside = root.path().join("skins/outside.png");
    png(&outside, 1, [255; 4]);
    png(&pack.join("inside.png"), 1, [255; 4]);
    symlink(&outside, pack.join("alias.png")).unwrap();
    symlink("inside.png", pack.join("other.png")).unwrap();
    assert_eq!(catalog.load(&id), SkinLoadOutcome::Selected);
    assert!(catalog.pixmap(Thinking, 0).is_some());
    for state in [Idle, Listening, Acting] {
        assert!(catalog.pixmap(state, 0).is_none(), "{state:?}");
    }

    let linked: SkinId = "alias".parse().unwrap();
    symlink(pack, root.path().join("skins/alias")).unwrap();
    assert_eq!(catalog.load(&linked), SkinLoadOutcome::Fallback);
    assert_eq!(
        catalog.list_skins().unwrap(),
        [SkinId::default(), id.clone()]
    );

    let moved = pack.join("other.toml");
    fs::rename(&path, &moved).unwrap();
    symlink(moved, path).unwrap();
    assert_eq!(catalog.load(&id), SkinLoadOutcome::Fallback);
    assert_eq!(catalog.list_skins().unwrap(), [SkinId::default()]);
}

#[test]
fn overlay_skin_manifest_is_strict_and_bounded() {
    let (_root, mut catalog, id) = fixture("");
    let path = catalog.manifest_path(&id);
    png(&path.with_file_name("ok.png"), 2, [255; 4]);
    let valid = "[states]\nidle='ok.png'\n#";
    let exact = format!("{valid}{}", "x".repeat(16 * 1024 - valid.len()));
    fs::write(&path, &exact).unwrap();
    assert_eq!(catalog.load(&id), SkinLoadOutcome::Selected);
    assert_eq!(catalog.fps(), 12);
    for invalid in [
        &format!("{exact}x"),
        "fps=0\n[states]\nidle='ok.png'",
        "fps=25\n[states]\nidle='ok.png'",
        "unknown=1\n[states]\nidle='ok.png'",
        "[states]\nidle='ok.png'\nconfirm_button='ok.png'",
        "[states]\nidle=[]",
        "[states]\nidle='dir/ok.png'",
        "[states]\nidle='..\\ok.png'",
        "[states]\nidle='C:ok.png'",
    ] {
        fs::write(&path, invalid).unwrap();
        assert_eq!(catalog.load(&id), SkinLoadOutcome::Fallback);
        assert_eq!(catalog.active(), &SkinId::default());
        assert_eq!(catalog.retained_bytes(), 0);
    }
}

#[test]
fn overlay_skin_bad_frames_invalidate_only_their_state() {
    use image::{
        ExtendedColorType, ImageEncoder,
        codecs::png::{CompressionType, FilterType, PngEncoder},
    };

    let too_many = ["'ok.png'"; 17].join(",");
    let (_root, mut catalog, id) = fixture(&format!(
        "[states]\nidle=['ok.png','blank.png']\nlistening='large.png'\nthinking='wide.png'\nacting=[{too_many}]\nconfirm='ok.png'",
    ));
    let path = catalog.manifest_path(&id);
    png(&path.with_file_name("ok.png"), 2, [255; 4]);
    png(&path.with_file_name("blank.png"), 2, [255, 0, 0, 0]);
    png(&path.with_file_name("wide.png"), 257, [255; 4]);

    // A valid PNG with in-bounds dimensions but over 512 KiB on disk.
    let mut bytes = Vec::new();
    PngEncoder::new_with_quality(
        &mut bytes,
        CompressionType::Uncompressed,
        FilterType::NoFilter,
    )
    .write_image(
        &vec![255; 256 * 256 * 8],
        256,
        256,
        ExtendedColorType::Rgba16,
    )
    .unwrap();
    assert!(bytes.len() > 512 * 1024);
    fs::write(path.with_file_name("large.png"), bytes).unwrap();

    assert_eq!(catalog.load(&id), SkinLoadOutcome::Selected);
    for state in [Idle, Listening, Thinking, Acting] {
        assert!(catalog.pixmap(state, 0).is_none(), "{state:?}");
        assert_eq!(catalog.frame_count(state), 0);
    }
    assert_eq!(catalog.frame_count(Confirm), 1);
    assert_eq!(catalog.retained_bytes(), 16);
}

#[test]
fn overlay_skin_budget_reclaims_failed_sequences_and_keeps_shared_art() {
    let sequence = |start: usize| {
        (start..start + 16)
            .map(|n| format!("'{n}.png'"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let (_root, mut catalog, id) = fixture(&format!(
        "[states]\nidle=['32.png','missing.png']\nlistening=[{}]\nthinking=[{}]\nacting='32.png'\nconfirm='0.png'",
        sequence(0),
        sequence(16),
    ));
    let path = catalog.manifest_path(&id);
    let first = path.with_file_name("0.png");
    png(&first, 256, [255; 4]);
    for n in 1..=32 {
        fs::copy(&first, path.with_file_name(format!("{n}.png"))).unwrap();
    }

    assert_eq!(catalog.load(&id), SkinLoadOutcome::Selected);
    assert_eq!(catalog.frame_count(Listening), 16);
    assert_eq!(catalog.frame_count(Thinking), 16);
    assert_eq!(catalog.retained_bytes(), 8 * 1024 * 1024);
    assert!(catalog.pixmap(Idle, 0).is_none());
    assert!(catalog.pixmap(Acting, 0).is_none());
    assert!(catalog.pixmap(Confirm, 0).is_some());
    catalog.clear();
    assert_eq!(catalog.retained_bytes(), 0);
}

#[test]
fn overlay_skin_discovery_scans_at_most_64_local_packs_plus_builtin() {
    let root = tempfile::tempdir().unwrap();
    let catalog = SkinCatalog::new(root.path()).unwrap();
    for n in 0..70 {
        let pack = root.path().join(format!("skins/pack{n}"));
        fs::create_dir_all(&pack).unwrap();
        fs::write(pack.join("skin.toml"), "[states]\nidle='idle.png'").unwrap();
    }
    let available = catalog.list_skins().unwrap();
    assert_eq!(available[0], SkinId::default());
    assert_eq!(available[1..].len(), 64);
    assert!(available[1..].is_sorted());
}

#[test]
fn unreadable_skin_directory_preserves_the_request_and_offers_builtin_art() {
    use fountaindive::overlay::companion::SkinWorker;
    use std::{sync::mpsc, time::Duration};
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("skins"), b"").unwrap();
    let (notify, woke) = mpsc::channel();
    let mut worker = SkinWorker::with_wake(root.path(), move || notify.send(()).unwrap()).unwrap();
    let id: SkinId = "reef".parse().unwrap();
    worker.request(id.clone());
    woke.recv_timeout(Duration::from_secs(5)).unwrap();
    let update = worker.try_recv().unwrap();
    assert!(update.discovery_failed);
    assert_eq!(update.requested, id);
    assert_eq!(update.available, [SkinId::default()]);
    assert_eq!(update.outcome, SkinLoadOutcome::Fallback);
    assert_eq!(update.catalog.active(), &SkinId::default());
}

#[tokio::test(start_paused = true)]
async fn paused_mark_covers_a_static_first_png_frame_at_each_inward_edge() {
    use fountaindive::{
        config::{HudAnchor::*, HudStyle},
        desktop::Rect,
        overlay::{FakeOverlay, HudContext, Overlay, PillState, Scene},
    };
    let (_root, mut catalog, id) = fixture("fps=24\n[states]\nidle=['a.png','b.png']");
    let manifest = catalog.manifest_path(&id);
    png(&manifest.with_file_name("a.png"), 4, [255, 0, 255, 255]);
    png(&manifest.with_file_name("b.png"), 4, [0, 255, 0, 255]);
    assert_eq!(catalog.load(&id), SkinLoadOutcome::Selected);
    let overlay = FakeOverlay::with_skin_catalog(catalog);
    overlay.set_hud_style(HudStyle::Companion);
    let scene = |pill| Scene {
        revision: 1,
        bounds: Rect {
            x: -800,
            y: 40,
            width: 800,
            height: 600,
        },
        shapes: vec![],
        pill,
    };
    let draw = || overlay.render().unwrap().unwrap().pill;
    overlay
        .present_hud(scene(PillState::Ready), HudContext::default())
        .await
        .unwrap();
    let ready = draw();
    tokio::time::advance(std::time::Duration::from_secs(11)).await;
    draw();
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    let tucked = draw();
    assert_ne!(ready.data(), tucked.data());

    overlay
        .present_hud(scene(PillState::Paused), HudContext::default())
        .await
        .unwrap();
    for (anchor, x) in [
        (TopRight, 24),
        (MiddleRight, 24),
        (BottomRight, 24),
        (TopLeft, 72),
        (MiddleLeft, 72),
        (BottomLeft, 72),
    ] {
        overlay.set_hud_anchor(anchor);
        let paused = draw();
        let rgb = |x, y| {
            let p = paused.pixel(x, y).unwrap();
            [p.red(), p.green(), p.blue()]
        };
        assert_eq!(rgb(48, 48), [255, 0, 255]);
        assert_eq!(rgb(48, 13), [255, 211, 148]);
        assert_eq!(rgb(x, 72), [20, 21, 24]);
        assert_eq!(rgb(x - 3, 72), [255, 211, 148]);
        assert_eq!(rgb(x + 3, 72), [255, 211, 148]);
        tokio::time::advance(std::time::Duration::from_secs(60)).await;
        assert_eq!(draw().data(), paused.data());
    }
}
