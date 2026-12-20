//! Local patch: is another app playing sound right now? Speech heard while
//! the Mac itself is playing a video or music may be that audio, not the user.
//!
//! A background thread polls CoreAudio four times a second; callers only read
//! the last result, so nothing on the owner loop waits on CoreAudio. The
//! default output device's IsRunningSomewhere (about 50 us) is the cheap
//! gate: when it is off, nothing plays. When it is on, the per-process
//! IsRunningOutput flags (macOS 14.2+, about 0.6 ms per audio client) tell
//! another app's output from FountainDive's own playback. Processes already
//! seen playing are re-checked first; a full scan runs at most once a second.
//! Before macOS 14.2, or without access to the process list, nothing is ever
//! reported and speech is handled as if no media were playing.
use std::{
    ffi::c_void,
    ptr::null,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

type ObjectId = u32;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: ObjectId,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: ObjectId,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
}

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

const SYSTEM_OBJECT: ObjectId = 1;
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const DEFAULT_OUTPUT_DEVICE: u32 = fourcc(b"dOut");
const DEVICE_RUNNING_SOMEWHERE: u32 = fourcc(b"gone");
const PROCESS_OBJECT_LIST: u32 = fourcc(b"prs#");
const PROCESS_PID: u32 = fourcc(b"ppid");
const PROCESS_RUNNING_OUTPUT: u32 = fourcc(b"piro");

const POLL: Duration = Duration::from_millis(250);
const RESCAN: Duration = Duration::from_secs(1);

fn address(selector: u32) -> Address {
    Address {
        selector,
        scope: SCOPE_GLOBAL,
        element: 0,
    }
}

/// A fixed-size property (an id, a flag or a pid).
fn read<T: Copy + Default>(id: ObjectId, selector: u32) -> Option<T> {
    let mut value = T::default();
    let mut size = size_of::<T>() as u32;
    // SAFETY: `value` is a writable buffer of `size` bytes and the address
    // outlives the call; CoreAudio writes at most `size` bytes.
    let status = unsafe {
        AudioObjectGetPropertyData(
            id,
            &address(selector),
            0,
            null(),
            &mut size,
            (&raw mut value).cast(),
        )
    };
    (status == 0 && size as usize == size_of::<T>()).then_some(value)
}

/// Every process connected to the audio system. Empty before macOS 14.2.
fn processes() -> Vec<ObjectId> {
    let address = address(PROCESS_OBJECT_LIST);
    let mut size = 0u32;
    // SAFETY: only writes the size of the property into `size`.
    if unsafe { AudioObjectGetPropertyDataSize(SYSTEM_OBJECT, &address, 0, null(), &mut size) } != 0 {
        return Vec::new();
    }
    let mut ids = vec![0 as ObjectId; size as usize / size_of::<ObjectId>()];
    let mut size = (ids.len() * size_of::<ObjectId>()) as u32;
    // SAFETY: `ids` holds `size` bytes; CoreAudio writes at most that and
    // reports how many it wrote.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &address,
            0,
            null(),
            &mut size,
            ids.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return Vec::new();
    }
    ids.truncate(size as usize / size_of::<ObjectId>());
    ids
}

struct Scan {
    me: i32,
    /// Other processes last seen playing.
    playing: Vec<ObjectId>,
    scanned_at: Option<Instant>,
}

impl Scan {
    /// Some(true) while another process plays sound; None when it cannot tell.
    fn others_playing(&mut self) -> Option<bool> {
        let device = read::<ObjectId>(SYSTEM_OBJECT, DEFAULT_OUTPUT_DEVICE)?;
        if device == 0 || read::<u32>(device, DEVICE_RUNNING_SOMEWHERE)? == 0 {
            self.playing.clear();
            return Some(false);
        }
        self.playing
            .retain(|&process| read::<u32>(process, PROCESS_RUNNING_OUTPUT) == Some(1));
        if !self.playing.is_empty() {
            return Some(true);
        }
        // The device runs, perhaps only for FountainDive's own voice.
        if self.scanned_at.is_some_and(|at| at.elapsed() < RESCAN) {
            return Some(false);
        }
        self.scanned_at = Some(Instant::now());
        let all = processes();
        if all.is_empty() {
            return None;
        }
        let me = self.me;
        self.playing = all
            .into_iter()
            .filter(|&process| {
                read::<u32>(process, PROCESS_RUNNING_OUTPUT) == Some(1)
                    && read::<i32>(process, PROCESS_PID) != Some(me)
            })
            .collect();
        Some(!self.playing.is_empty())
    }
}

type Seen = Arc<Mutex<Option<Instant>>>;

fn watch() -> Option<&'static Seen> {
    static WATCH: OnceLock<Option<Seen>> = OnceLock::new();
    WATCH
        .get_or_init(|| {
            let seen = Seen::default();
            let writer = seen.clone();
            let mut scan = Scan {
                me: std::process::id() as i32,
                playing: Vec::new(),
                scanned_at: None,
            };
            let mut reported = None;
            std::thread::Builder::new()
                .name("output-watch".into())
                .spawn(move || {
                    loop {
                        let playing = scan.others_playing();
                        if playing == Some(true) {
                            *writer.lock().unwrap() = Some(Instant::now());
                        }
                        if playing != reported {
                            tracing::info!(?playing, "other apps playing sound");
                            reported = playing;
                        }
                        std::thread::sleep(POLL);
                    }
                })
                .ok()
                .map(|_| seen)
        })
        .as_ref()
}

/// Start watching; cheap to call again.
pub(super) fn start() {
    let _ = watch();
}

/// When another app was last seen playing sound, if ever. Never blocks on
/// CoreAudio.
pub(super) fn last_other_output() -> Option<Instant> {
    *watch()?.lock().unwrap()
}
