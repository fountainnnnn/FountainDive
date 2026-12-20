use super::{
    InputShape, OverlayError, Rect, ResultOf, backend,
    display::{Display, State},
    layer_shell::{
        zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
    },
    output::Screen,
    shm::Buffers,
};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, Ordering},
};
use tiny_skia::{IntRect, Pixmap};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    protocol::{
        wl_callback, wl_compositor::WlCompositor, wl_region::WlRegion, wl_shm::WlShm,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

pub(super) struct Shell {
    compositor: WlCompositor,
    shell: ZwlrLayerShellV1,
    shm: WlShm,
    viewporter: Option<WpViewporter>,
    qh: QueueHandle<State>,
}

impl Shell {
    pub fn bind(display: &Display) -> ResultOf<Self> {
        let missing = |name| OverlayError::Unavailable(format!("compositor lacks {name}"));
        Ok(Self {
            shell: display
                .bind()
                .ok_or_else(|| missing("zwlr_layer_shell_v1"))?,
            compositor: display.bind().ok_or_else(|| missing("wl_compositor"))?,
            shm: display.bind().ok_or_else(|| missing("wl_shm"))?,
            viewporter: display.bind(),
            qh: display.queue.handle(),
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Role {
    Canvas,
    Pill,
    Companion,
    Panel,
}

pub(super) struct Plane {
    role: Role,
    screen: Screen,
    bounds: Rect,
    buffers: Buffers,
    surface: Option<Surface>,
    input: Option<InputShape>,
    dirty: bool,
}

impl Plane {
    pub fn new(shell: &Shell, screen: &Screen, role: Role, bounds: Rect) -> ResultOf<Self> {
        let buffers = Buffers::new(&shell.shm, &shell.qh, (bounds.width, bounds.height))?;
        Ok(Self {
            role,
            screen: screen.clone(),
            bounds,
            buffers,
            surface: None,
            input: None,
            dirty: true,
        })
    }

    pub fn stage(
        plane: &mut Option<Self>,
        shell: &Shell,
        screen: &Screen,
        role: Role,
        (image, bounds): (&Pixmap, Rect),
        input: Option<InputShape>,
        repaint: bool,
    ) -> ResultOf<()> {
        let replace = plane
            .as_ref()
            .is_none_or(|p| p.role != role || p.screen != *screen);
        if replace {
            *plane = Some(Self::new(shell, screen, role, bounds)?);
        }
        let p = plane.as_mut().unwrap();
        if repaint || replace || bounds != p.bounds {
            p.update(shell, image, bounds, bounds)?;
        }
        p.input = input;
        Ok(())
    }

    pub fn usable_size(&self) -> Option<(String, Rect)> {
        let &(width, height) = self.surface.as_ref()?.configured.get()?;
        let b = self.screen.bounds;
        let (w, h) = self.screen.size;
        let scale = |length: u32, full: u32, physical: u32| {
            if length == 0 || length >= full {
                physical
            } else {
                (u64::from(length) * u64::from(physical) / u64::from(full)) as u32
            }
        };
        // Layer shell reports the available extent, but owns its origin.
        // Keep coordinates relative to that origin for zone-zero placement.
        Some((
            self.screen.id.clone(),
            Rect {
                width: scale(width, w, b.width),
                height: scale(height, h, b.height),
                ..b
            },
        ))
    }

    pub fn update(
        &mut self,
        shell: &Shell,
        image: &Pixmap,
        image_bounds: Rect,
        bounds: Rect,
    ) -> ResultOf<()> {
        let source = IntRect::from_xywh(
            bounds.x - image_bounds.x,
            bounds.y - image_bounds.y,
            bounds.width,
            bounds.height,
        )
        .filter(|r| {
            r.x() >= 0
                && r.y() >= 0
                && r.right() as u32 <= image.width()
                && r.bottom() as u32 <= image.height()
        })
        .ok_or_else(|| backend("HUD pixels do not cover the output"))?;
        if self.buffers.size != (bounds.width, bounds.height) {
            self.buffers = Buffers::new(&shell.shm, &shell.qh, (bounds.width, bounds.height))?;
        }
        self.bounds = bounds;
        self.buffers.paint(image, source);
        self.dirty = true;
        Ok(())
    }

    pub fn hide(&mut self) {
        self.surface = None;
        self.dirty = true;
    }

    pub fn rebind(&mut self, screen: &Screen) {
        self.hide();
        self.screen = screen.clone();
    }

    pub fn input(
        &self,
        id: &wayland_client::backend::ObjectId,
        pos: (f64, f64),
        action: super::pointer::Action,
    ) -> Option<super::UiInput> {
        let surface = self.surface.as_ref()?;
        if surface.wl.id() != *id {
            return None;
        }
        super::pointer::translate(
            self.role,
            surface.pixels?,
            surface.bounds?,
            surface.input?,
            pos,
            action,
        )
    }

    pub fn show(&mut self, shell: &Shell, usable: Option<Rect>) -> ResultOf<()> {
        let surface = self
            .surface
            .get_or_insert_with(|| Surface::new(shell, &self.screen, self.role));
        if surface.configured.get().is_none() {
            return Ok(());
        }
        let moved = surface.pixels != Some(self.bounds);
        if !self.dirty && surface.input == self.input && !moved {
            return Ok(());
        }
        let logical = logical_rect(self.bounds, self.screen.bounds, self.screen.size);
        if surface.input.is_some() && (surface.input != self.input || moved) {
            // Revoke the previous contour even when both buffers are busy.
            surface.region(shell, None, logical, self.bounds);
            surface.wl.commit();
        }
        if !self.dirty {
            surface.region(shell, self.input, logical, self.bounds);
            surface.wl.commit();
            return Ok(());
        }
        if !surface.ready.load(Ordering::Relaxed) {
            return Ok(());
        }
        let integer_scale = if surface.viewport.is_none() {
            let host = self.screen.bounds;
            let (w, h) = self.screen.size;
            let scale = host.width / w;
            if scale == 0
                || w * scale != host.width
                || h * scale != host.height
                || (scale > 1 && surface.wl.version() < 3)
                || !self.bounds.width.is_multiple_of(scale)
                || !self.bounds.height.is_multiple_of(scale)
            {
                return Err(OverlayError::Unavailable(
                    "compositor lacks wp_viewporter for fractional scaling".into(),
                ));
            }
            Some(scale)
        } else {
            None
        };
        let Some(buffer) = self.buffers.acquire()? else {
            return Ok(());
        };
        let extent = logical_rect(
            usable.unwrap_or(self.screen.bounds),
            self.screen.bounds,
            self.screen.size,
        );
        surface.place(self.role, logical, extent);
        if let Some(viewport) = &surface.viewport {
            viewport.set_destination(logical.width as i32, logical.height as i32);
        } else if let Some(scale) = integer_scale
            && surface.wl.version() >= 3
        {
            surface.wl.set_buffer_scale(scale as i32);
        }
        if moved || surface.input != self.input {
            surface.region(shell, self.input, logical, self.bounds);
        }
        surface.pixels = Some(self.bounds);
        surface.wl.attach(Some(buffer), 0, 0);
        surface.wl.damage(0, 0, i32::MAX, i32::MAX);
        surface.ready.store(false, Ordering::Relaxed);
        surface.wl.frame(&shell.qh, surface.ready.clone());
        surface.wl.commit();
        self.dirty = false;
        Ok(())
    }

    pub fn layout_pending(&self) -> bool {
        self.surface.as_ref().is_none_or(|surface| {
            surface.pixels != Some(self.bounds) || surface.input != self.input
        })
    }

    pub fn mapped(&self) -> bool {
        !self.dirty
    }
}

pub(super) fn logical_rect(bounds: Rect, host: Rect, size: (u32, u32)) -> Rect {
    let axis = |start: i32, extent: u32, physical: u32, logical: u32| {
        let edge =
            |n: i32| (f64::from(n) * f64::from(logical) / f64::from(physical)).round() as i32;
        let near = edge(start);
        (near, (edge(start + extent as i32) - near).max(1) as u32)
    };
    let (x, width) = axis(bounds.x - host.x, bounds.width, host.width, size.0);
    let (y, height) = axis(bounds.y - host.y, bounds.height, host.height, size.1);
    Rect {
        x,
        y,
        width,
        height,
    }
}

// wl_region is integral in destination coordinates. Sample cell centres
// through the same inverse viewport used by the final pointer hit test.
pub(super) fn input_runs(
    shape: InputShape,
    logical: Rect,
    pixels: Rect,
    mut add: impl FnMut(Rect),
) {
    let map = |pos: i32, dst: u32, src: u32| {
        ((f64::from(pos) + 0.5) * f64::from(src) / f64::from(dst)).floor() as i32
    };
    let mut pending: Option<Rect> = None;
    for y in 0..logical.height as i32 {
        let py = map(y, logical.height, pixels.height);
        let hit = |x: &i32| shape.contains(map(*x, logical.width, pixels.width), py);
        let mut xs = 0..logical.width as i32;
        let Some(x) = xs.find(hit) else { continue };
        let width = (xs.rfind(hit).unwrap_or(x) - x + 1) as u32;
        if let Some(r) = &mut pending
            && r.x == x
            && r.width == width
        {
            r.height += 1;
        } else if let Some(r) = pending.replace(Rect {
            x,
            y,
            width,
            height: 1,
        }) {
            add(r);
        }
    }
    if let Some(r) = pending {
        add(r);
    }
}

/// Dropping the role and wl_surface unmaps the layer before a capture. On
/// restore the new role goes through an empty commit and configure again.
struct Surface {
    wl: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    viewport: Option<WpViewport>,
    configured: Arc<OnceLock<(u32, u32)>>,
    ready: Arc<AtomicBool>,
    bounds: Option<Rect>,
    pixels: Option<Rect>,
    input: Option<InputShape>,
}

impl Surface {
    fn new(shell: &Shell, screen: &Screen, role: Role) -> Self {
        let wl = shell.compositor.create_surface(&shell.qh, ());
        let configured = Arc::new(OnceLock::new());
        let namespace = match role {
            Role::Canvas => "fountaindive-canvas",
            Role::Pill => "fountaindive-pill",
            Role::Companion => "fountaindive-companion",
            Role::Panel => "fountaindive-panel",
        };
        let layer = shell.shell.get_layer_surface(
            &wl,
            Some(&screen.output),
            Layer::Overlay,
            namespace.into(),
            &shell.qh,
            configured.clone(),
        );
        // An empty first commit with all edges anchored asks for the
        // available size. Only Canvas extends behind reserved desktop strips.
        layer.set_anchor(Anchor::all());
        layer.set_size(0, 0);
        layer.set_exclusive_zone(if role == Role::Canvas { -1 } else { 0 });
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        let region = shell.compositor.create_region(&shell.qh, ());
        wl.set_input_region(Some(&region));
        region.destroy();
        let viewport = shell
            .viewporter
            .as_ref()
            .map(|v| v.get_viewport(&wl, &shell.qh, ()));
        let surface = Self {
            wl,
            layer,
            viewport,
            configured,
            ready: Arc::new(AtomicBool::new(true)),
            bounds: None,
            pixels: None,
            input: None,
        };
        surface.wl.commit();
        surface
    }

    fn region(&mut self, shell: &Shell, input: Option<InputShape>, logical: Rect, pixels: Rect) {
        let region = shell.compositor.create_region(&shell.qh, ());
        if let Some(mask) = input {
            input_runs(mask, logical, pixels, |r| {
                region.add(r.x, r.y, r.width as i32, r.height as i32)
            });
        }
        self.wl.set_input_region(Some(&region));
        region.destroy();
        self.input = input;
    }

    fn place(&mut self, role: Role, bounds: Rect, extent: Rect) {
        if self.bounds == Some(bounds) {
            return;
        }
        self.layer.set_size(bounds.width, bounds.height);
        if role != Role::Canvas {
            let right = extent.width as i32 - bounds.x - bounds.width as i32;
            let bottom = extent.height as i32 - bounds.y - bounds.height as i32;
            let mut anchor = if bounds.y <= bottom {
                Anchor::Top
            } else {
                Anchor::Bottom
            };
            if role == Role::Companion || (right - bounds.x).abs() > 1 {
                anchor |= if bounds.x <= right {
                    Anchor::Left
                } else {
                    Anchor::Right
                };
            }
            self.layer.set_anchor(anchor);
            let margin = |edge, value| if anchor.contains(edge) { value } else { 0 };
            self.layer.set_margin(
                margin(Anchor::Top, bounds.y),
                margin(Anchor::Right, right),
                margin(Anchor::Bottom, bottom),
                margin(Anchor::Left, bounds.x),
            );
        }
        self.bounds = Some(bounds);
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        if let Some(viewport) = &self.viewport {
            viewport.destroy();
        }
        self.layer.destroy();
        self.wl.destroy();
    }
}

delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);

impl Dispatch<ZwlrLayerSurfaceV1, Arc<OnceLock<(u32, u32)>>> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        configured: &Arc<OnceLock<(u32, u32)>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                let _ = configured.set((width, height));
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        ready: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        ready.store(true, Ordering::Relaxed);
    }
}
