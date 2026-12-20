use super::{CompanionState, SkinFrame, SkinFrames, SkinId, SkinLoadOutcome, SkinManifest};
use image::{DynamicImage, ImageDecoder, Limits, codecs::png::PngDecoder};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
};
use tiny_skia::{ColorU8, IntSize, Pixmap};

pub struct SkinCatalog {
    root: PathBuf,
    active: SkinId,
    manifest: Option<SkinManifest>,
    images: BTreeMap<String, Pixmap>,
}

impl SkinCatalog {
    pub const MAX_PACKS: usize = 64;
    pub const MAX_MANIFEST_BYTES: usize = 16 * 1024;
    pub const MAX_PNG_BYTES: usize = 512 * 1024;
    pub const MAX_DIMENSION: u32 = 256;
    pub const MAX_FRAMES_PER_STATE: usize = 16;
    pub const MAX_FPS: u8 = 24;
    pub const MAX_RGBA_BYTES: usize = 8 * 1024 * 1024;

    pub fn new(config_dir: impl AsRef<Path>) -> io::Result<Self> {
        let root = config_dir.as_ref();
        if !root.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected absolute config directory",
            ));
        }
        Ok(Self::empty(root.join("skins")))
    }

    fn empty(root: PathBuf) -> Self {
        Self {
            root,
            active: SkinId::default(),
            manifest: None,
            images: BTreeMap::new(),
        }
    }

    pub fn manifest_path(&self, skin: &SkinId) -> PathBuf {
        self.root.join(skin.as_str()).join("skin.toml")
    }

    fn checked_root(&self) -> io::Result<PathBuf> {
        // Only the supplied config directory is trusted. Resolve it once, then
        // require every component underneath it to be a direct child.
        let root = self.root.parent().unwrap().canonicalize()?.join("skins");
        if !root.symlink_metadata()?.is_dir() || root.canonicalize()? != root {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Expected a local skins directory",
            ));
        }
        Ok(root)
    }

    pub fn list_skins(&self) -> io::Result<Vec<SkinId>> {
        let mut ids = vec![SkinId::default()];
        let entries = match self.checked_root().and_then(fs::read_dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(ids),
            Err(e) => return Err(e),
        };
        for entry in entries.take(Self::MAX_PACKS) {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && let Some(id) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<SkinId>().ok())
                && id != ids[0]
                && entry
                    .path()
                    .join("skin.toml")
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file())
            {
                ids.push(id);
            }
        }
        ids[1..].sort();
        Ok(ids)
    }

    pub fn active(&self) -> &SkinId {
        &self.active
    }

    pub fn clear(&mut self) {
        self.active = SkinId::default();
        self.manifest = None;
        self.images.clear();
    }

    /// Manifest-only lookup for configuration clients. Rendering uses `load`.
    pub fn select(&mut self, id: &SkinId) -> SkinLoadOutcome {
        self.activate(id, None)
    }

    /// Blocking loader. A failed sequence leaves no partial frames in the catalog.
    pub fn load(&mut self, id: &SkinId) -> SkinLoadOutcome {
        self.activate(id, Some(&|| true))
    }

    fn activate(&mut self, id: &SkinId, decode_if: Option<&dyn Fn() -> bool>) -> SkinLoadOutcome {
        self.clear();
        if *id == self.active {
            return SkinLoadOutcome::BuiltIn;
        }
        let Some((pack, mut manifest)) = self.read_manifest(id) else {
            return SkinLoadOutcome::Fallback;
        };
        if let Some(current) = decode_if {
            manifest.states.retain(|state, frames| {
                self.load_sequence(&pack, *state, frames, current).is_some()
            });
        }
        if manifest.states.is_empty() {
            return SkinLoadOutcome::Fallback;
        }
        self.active = id.clone();
        self.manifest = Some(manifest);
        SkinLoadOutcome::Selected
    }

    fn load_sequence(
        &mut self,
        pack: &Path,
        state: CompanionState,
        frames: &SkinFrames,
        current: &dyn Fn() -> bool,
    ) -> Option<()> {
        let mut extra = BTreeMap::new();
        let mut remaining = Self::MAX_RGBA_BYTES.checked_sub(self.retained_bytes())?;
        for name in frames.names() {
            if !current() {
                return None;
            }
            if self.images.contains_key(name) || extra.contains_key(name) {
                continue;
            }
            let bytes = read_asset(&pack.join(name), Self::MAX_PNG_BYTES)?;
            let image = decode_png(&bytes, &mut remaining)?;
            if state == CompanionState::Idle && image.pixels().iter().all(|p| p.alpha() == 0) {
                return None;
            }
            extra.insert(name.clone(), image);
        }
        self.images.append(&mut extra);
        Some(())
    }

    fn read_manifest(&self, id: &SkinId) -> Option<(PathBuf, SkinManifest)> {
        let pack = self.checked_root().ok()?.join(id.as_str());
        if !pack.symlink_metadata().ok()?.is_dir() || pack.canonicalize().ok()? != pack {
            return None;
        }
        let bytes = read_asset(&pack.join("skin.toml"), Self::MAX_MANIFEST_BYTES)?;
        let mut manifest: SkinManifest = toml::from_str(std::str::from_utf8(&bytes).ok()?).ok()?;
        if manifest
            .fps
            .is_some_and(|fps| !(1..=Self::MAX_FPS).contains(&fps))
        {
            return None;
        }
        manifest.states.retain(|_, frames| {
            let names = frames.names();
            (1..=Self::MAX_FRAMES_PER_STATE).contains(&names.len())
                && names
                    .iter()
                    .all(|name| name.ends_with(".png") && !name.contains(['/', '\\', ':', '\0']))
        });
        Some((pack, manifest))
    }

    pub fn frame(&self, state: CompanionState, index: usize) -> SkinFrame<'_> {
        let Some(frames) = self.manifest.as_ref().and_then(|m| m.states.get(&state)) else {
            return SkinFrame::BuiltIn;
        };
        let names = frames.names();
        SkinFrame::Png(&names[index % names.len()])
    }

    pub fn retained_bytes(&self) -> usize {
        self.images.values().map(|image| image.data().len()).sum()
    }

    pub fn fps(&self) -> u8 {
        self.manifest.as_ref().and_then(|m| m.fps).unwrap_or(12)
    }

    pub fn frame_count(&self, state: CompanionState) -> usize {
        self.manifest
            .as_ref()
            .and_then(|m| m.states.get(&state))
            .map_or(0, |f| f.names().len())
    }

    pub fn pixmap(&self, state: CompanionState, index: usize) -> Option<&Pixmap> {
        match self.frame(state, index) {
            SkinFrame::Png(name) => self.images.get(name),
            SkinFrame::BuiltIn => None,
        }
    }
}

fn read_asset(path: &Path, limit: usize) -> Option<Vec<u8>> {
    // Never probe one handle and decode from a second open. Bound the read too,
    // in case the file grows after the metadata check.
    let entry = path.symlink_metadata().ok()?;
    if !entry.is_file() || entry.len() > limit as u64 {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let actual = file.metadata().ok()?;
    if !actual.is_file() || actual.len() > limit as u64 || path.canonicalize().ok()? != path {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (entry.dev(), entry.ino()) != (actual.dev(), actual.ino()) {
            return None;
        }
    }
    let mut bytes = Vec::with_capacity(actual.len() as usize + 1);
    file.take(limit as u64 + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

// A first-frame decode can stop at IDAT. Inspect chunk boundaries all the way
// through IEND, without mistaking a byte sequence in compressed data for a tag.
fn check_static_png(bytes: &[u8]) -> Option<()> {
    let mut chunks = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    loop {
        let (len, rest) = chunks.split_first_chunk::<4>()?;
        let (tag, data) = rest.split_first_chunk::<4>()?;
        let len = u32::from_be_bytes(*len) as usize;
        let (crc, rest) = data.get(len..)?.split_first_chunk::<4>()?;
        match tag {
            b"acTL" | b"fcTL" | b"fdAT" => return None,
            b"IEND" => {
                return (len == 0 && crc == b"\xae\x42\x60\x82" && rest.is_empty()).then_some(());
            }
            _ => chunks = rest,
        }
    }
}

fn decode_png(bytes: &[u8], remaining: &mut usize) -> Option<Pixmap> {
    check_static_png(bytes)?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(SkinCatalog::MAX_DIMENSION);
    limits.max_image_height = Some(SkinCatalog::MAX_DIMENSION);
    limits.max_alloc = Some(SkinCatalog::MAX_PNG_BYTES as u64);
    let decoder = PngDecoder::with_limits(io::Cursor::new(bytes), limits).ok()?;
    let (width, height) = decoder.dimensions();
    let size = IntSize::from_wh(width, height)?;
    let len = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    *remaining = remaining.checked_sub(len)?;
    let mut rgba = DynamicImage::from_decoder(decoder).ok()?.into_rgba8();
    for pixel in rgba.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let p = ColorU8::from_rgba(r, g, b, a).premultiply();
        pixel.0 = [p.red(), p.green(), p.blue(), p.alpha()];
    }
    Pixmap::from_vec(rgba.into_raw(), size)
}

/// The catalog and the panel's choices come from the same request.
pub struct SkinUpdate {
    pub revision: u64,
    pub requested: SkinId,
    pub outcome: SkinLoadOutcome,
    pub catalog: SkinCatalog,
    pub available: Vec<SkinId>,
    pub discovery_failed: bool,
}

#[derive(Default)]
struct Slot {
    revision: u64,
    pending: Option<SkinId>,
    ready: Option<SkinUpdate>,
    stopped: bool,
}

/// One sleeping decoder for the native event loop, which has no async runtime.
/// A newer request replaces both queued work and any unread result.
pub struct SkinWorker {
    shared: Arc<(Mutex<Slot>, Condvar)>,
}

impl SkinWorker {
    pub fn new(config_dir: impl AsRef<Path>) -> io::Result<Self> {
        Self::with_wake(config_dir, || {})
    }

    pub fn with_wake(
        config_dir: impl AsRef<Path>,
        wake: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let root = SkinCatalog::new(config_dir)?.root;
        let shared = Arc::new((Mutex::new(Slot::default()), Condvar::new()));
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("fountaindive-skins".into())
            .spawn(move || {
                let (slot, signal) = &*worker;
                loop {
                    let (revision, requested) = {
                        let mut s = signal
                            .wait_while(slot.lock().unwrap(), |s| !s.stopped && s.pending.is_none())
                            .unwrap();
                        if s.stopped {
                            break;
                        }
                        (s.revision, s.pending.take().unwrap())
                    };
                    let mut catalog = SkinCatalog::empty(root.clone());
                    let skins = catalog.list_skins();
                    let discovery_failed = skins.is_err();
                    let available = skins.unwrap_or_else(|_| vec![SkinId::default()]);
                    let outcome = catalog.activate(
                        &requested,
                        Some(&|| {
                            let s = slot.lock().unwrap();
                            !s.stopped && s.revision == revision
                        }),
                    );
                    let mut s = slot.lock().unwrap();
                    if !s.stopped && s.revision == revision {
                        s.ready = Some(SkinUpdate {
                            revision,
                            requested,
                            outcome,
                            catalog,
                            available,
                            discovery_failed,
                        });
                        drop(s);
                        wake();
                    }
                }
            })?;
        Ok(Self { shared })
    }

    pub fn request(&mut self, id: SkinId) -> u64 {
        let mut slot = self.shared.0.lock().unwrap();
        slot.revision += 1;
        slot.pending = Some(id);
        slot.ready = None;
        self.shared.1.notify_one();
        slot.revision
    }

    pub fn try_recv(&mut self) -> Option<SkinUpdate> {
        self.shared.0.lock().unwrap().ready.take()
    }
}

impl Drop for SkinWorker {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().stopped = true;
        self.shared.1.notify_one();
    }
}
