//! Both buffers share a private memfd. The compositor owns an attached slot
//! until wl_buffer.release, independently of the frame callback.
use super::{ResultOf, backend, display::State};
use std::{
    fs::File,
    os::{
        fd::{AsFd, FromRawFd},
        unix::fs::FileExt,
    },
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tiny_skia::{IntRect, Pixmap};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_shm::{Format, WlShm},
        wl_shm_pool::WlShmPool,
    },
};

pub(super) struct Buffers {
    file: File,
    slots: [Slot; 2],
    pixels: Vec<u8>,
    pub size: (u32, u32),
}

struct Slot {
    buffer: WlBuffer,
    released: Arc<AtomicBool>,
    dirty: bool,
}

impl Buffers {
    pub fn new(shm: &WlShm, qh: &QueueHandle<State>, size: (u32, u32)) -> ResultOf<Self> {
        let (width, height) = size;
        let bytes = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(8))
            .and_then(|n| i32::try_from(n).ok())
            .ok_or_else(|| backend("surface too large for wl_shm"))?;
        // SAFETY: a valid nul-terminated name is passed, and a non-negative
        // result is a fresh descriptor owned exclusively by this File.
        let fd = unsafe { libc::memfd_create(c"fountaindive-hud".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(backend(std::io::Error::last_os_error()));
        }
        let file = unsafe { File::from_raw_fd(fd) };
        file.set_len(bytes as u64).map_err(backend)?;
        let pool = shm.create_pool(file.as_fd(), bytes, qh, ());
        let slots = [0, bytes / 2].map(|offset| {
            let released = Arc::new(AtomicBool::new(true));
            let buffer = pool.create_buffer(
                offset,
                width as i32,
                height as i32,
                (width * 4) as i32,
                Format::Argb8888,
                qh,
                released.clone(),
            );
            Slot {
                buffer,
                released,
                dirty: true,
            }
        });
        pool.destroy();
        Ok(Self {
            file,
            slots,
            pixels: vec![0; bytes as usize / 2],
            size,
        })
    }

    pub fn paint(&mut self, image: &Pixmap, source: IntRect) {
        let pitch = image.width() as usize * 4;
        let row = source.width() as usize * 4;
        for (y, dst) in self.pixels.chunks_mut(row).enumerate() {
            let start = (source.y() as usize + y) * pitch + source.x() as usize * 4;
            let src = &image.data()[start..start + row];
            // tiny-skia and wl_shm both use premultiplied alpha.
            for ([r, g, b, a], pixel) in src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst.as_chunks_mut::<4>().0)
            {
                *pixel = u32::from_be_bytes([*a, *r, *g, *b]).to_ne_bytes();
            }
        }
        for slot in &mut self.slots {
            slot.dirty = true;
        }
    }

    pub fn acquire(&mut self) -> ResultOf<Option<&WlBuffer>> {
        let Some((index, slot)) = self
            .slots
            .iter_mut()
            .enumerate()
            .find(|(_, s)| s.released.load(Ordering::Relaxed))
        else {
            return Ok(None);
        };
        if slot.dirty {
            self.file
                .write_all_at(&self.pixels, (index * self.pixels.len()) as u64)
                .map_err(backend)?;
            slot.dirty = false;
        }
        slot.released.store(false, Ordering::Relaxed);
        Ok(Some(&slot.buffer))
    }
}

impl Drop for Buffers {
    fn drop(&mut self) {
        for slot in &self.slots {
            slot.buffer.destroy();
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);

impl Dispatch<WlBuffer, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wl_buffer::Event,
        released: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        released.store(true, Ordering::Relaxed);
    }
}
