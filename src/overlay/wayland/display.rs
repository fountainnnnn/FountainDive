//! One event queue for registry discovery, drawing and capture barriers.
use super::{OverlayError, ResultOf, backend, output::Output};
use std::{
    io,
    os::fd::AsRawFd,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::WaylandError,
    protocol::{wl_callback, wl_registry},
};

pub(super) struct Display {
    pub conn: Connection,
    pub registry: wl_registry::WlRegistry,
    pub state: State,
    pub queue: EventQueue<State>,
}

#[derive(Default)]
pub(super) struct State {
    pub globals: Vec<Global>,
    pub outputs: Vec<Output>,
    pub pointer: super::pointer::Pointer,
    pub outputs_changed: bool,
    pub closed: bool,
    synced: bool,
}

pub(super) struct Global {
    pub name: u32,
    pub interface: String,
    pub version: u32,
}

impl Display {
    pub fn open(conn: Connection, timeout: Duration) -> ResultOf<Self> {
        let queue = conn.new_event_queue();
        let registry = conn.display().get_registry(&queue.handle(), ());
        let mut display = Self {
            conn,
            registry,
            queue,
            state: State::default(),
        };
        display.sync(timeout)?;
        Ok(display)
    }

    pub fn has_layer_shell(&self) -> bool {
        self.state
            .globals
            .iter()
            .any(|g| g.interface == "zwlr_layer_shell_v1")
    }

    pub fn bind<P: Proxy + 'static>(&self) -> Option<P>
    where
        State: Dispatch<P, ()>,
    {
        let interface = P::interface();
        let global = self
            .state
            .globals
            .iter()
            .find(|g| g.interface == interface.name)?;
        Some(self.registry.bind(
            global.name,
            global.version.min(interface.version),
            &self.queue.handle(),
            (),
        ))
    }

    pub fn sync(&mut self, timeout: Duration) -> ResultOf<()> {
        self.state.synced = false;
        self.conn.display().sync(&self.queue.handle(), ());
        let deadline = Instant::now() + timeout;
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(backend)?;
            if self.state.synced {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(OverlayError::Unavailable(
                    "Wayland compositor did not respond".into(),
                ));
            }
            self.read(-1, Some(remaining))?;
        }
    }

    pub fn read(&self, wake: i32, timeout: Option<Duration>) -> ResultOf<()> {
        let Some(guard) = self.conn.prepare_read() else {
            return Ok(());
        };
        let mut fds = [guard.connection_fd().as_raw_fd(), wake].map(|fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        });
        match self.conn.flush() {
            Ok(()) => {}
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {
                fds[0].events |= libc::POLLOUT;
            }
            Err(e) => return Err(backend(e)),
        }
        let millis = timeout.map_or(-1, |d| {
            d.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32
        });
        // SAFETY: poll borrows both entries for this call. A negative fd is ignored.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, millis) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(backend(error));
            }
        } else if fds[0].revents & !libc::POLLOUT != 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(backend(e)),
            }
        }
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                state.outputs_changed |= interface == "wl_output";
                state.globals.push(Global {
                    name,
                    interface,
                    version,
                });
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.outputs_changed |= state
                    .globals
                    .iter()
                    .any(|g| g.name == name && g.interface == "wl_output");
                state.globals.retain(|g| g.name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}
