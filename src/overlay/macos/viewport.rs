use super::Rect;

pub fn clamp_viewport(requested: Rect, visible_pixels: Rect) -> Option<(Rect, Rect)> {
    let axis = |a: i32, w: u32, b: i32, v: u32| {
        let start = a.max(b);
        let end = (i64::from(a) + i64::from(w)).min(i64::from(b) + i64::from(v));
        let length = u32::try_from(end - i64::from(start)).ok()?;
        (length > 0).then_some((start, start.checked_sub(a)?, length))
    };
    let (x, dx, width) = axis(
        requested.x,
        requested.width,
        visible_pixels.x,
        visible_pixels.width,
    )?;
    let (y, dy, height) = axis(
        requested.y,
        requested.height,
        visible_pixels.y,
        visible_pixels.height,
    )?;
    let screen = Rect {
        x,
        y,
        width,
        height,
    };
    Some((
        screen,
        Rect {
            x: dx,
            y: dy,
            ..screen
        },
    ))
}

// AppKit frames have a bottom-left origin. Round both edges into the visible area.
pub fn visible_pixels(
    screen: Rect,
    (sx, sy, sh): (f64, f64, f64),
    (x, y, w, h): (f64, f64, f64, f64),
    scale: f64,
) -> Rect {
    let left = ((x - sx) * scale).ceil() as u32;
    let top = ((sy + sh - y - h) * scale).ceil() as u32;
    let right = (((x + w - sx) * scale).floor() as u32).min(screen.width);
    let bottom = (((sy + sh - y) * scale).floor() as u32).min(screen.height);
    Rect {
        x: screen.x.saturating_add_unsigned(left),
        y: screen.y.saturating_add_unsigned(top),
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    pub screen: Rect,
    pub crop_offset: (i32, i32),
}
impl Viewport {
    pub fn panel_click(self, kind: usize, physical: bool, (x, y): (i32, i32)) -> bool {
        kind == 1 && physical && self.screen.contains(x, y)
    }
    pub fn coordinates(self, (x, y): (i32, i32)) -> ((i32, i32), (i32, i32)) {
        (
            (x + self.screen.x, y + self.screen.y),
            (x + self.crop_offset.0, y + self.crop_offset.1),
        )
    }
}
pub fn damage_region(patch: Rect, display: Rect) -> Option<(Rect, Rect)> {
    let (area, source) = clamp_viewport(patch, display)?;
    Some((
        source,
        Rect {
            x: area.x.checked_sub(display.x)?,
            y: area.y.checked_sub(display.y)?,
            ..area
        },
    ))
}

#[derive(Default)]
pub struct Pointer {
    pub region: Option<Rect>,
    dragging: bool,
}
impl Pointer {
    pub fn dragging(&self) -> bool {
        self.dragging
    }

    pub fn accepts(&mut self, kind: usize, (x, y): (i32, i32), physical: bool) -> bool {
        let inside = self.region.is_some_and(|r| r.contains(x, y));
        match kind {
            1 if physical && inside => {
                self.dragging = true;
                true
            }
            2 if physical => std::mem::take(&mut self.dragging),
            4 => physical && inside,
            6 => physical && self.dragging,
            5 | 8 => self.region.is_some(),
            9 => true,
            _ => false,
        }
    }
}

pub fn should_ignore_mouse(
    region: Option<Rect>,
    local: Option<(i32, i32)>,
    dragging: bool,
) -> bool {
    let Some(region) = region else {
        return true;
    };
    !dragging && local.is_some_and(|(x, y)| !region.contains(x, y))
}

pub fn hit_rect_in_points(
    region: Option<Rect>,
    viewport: Viewport,
    (bx, by): (f64, f64),
    scale: f64,
) -> Option<(f64, f64, f64, f64)> {
    let region = region?;
    let visible_local = Rect {
        x: viewport.crop_offset.0,
        y: viewport.crop_offset.1,
        width: viewport.screen.width,
        height: viewport.screen.height,
    };
    let (clipped, _) = clamp_viewport(region, visible_local)?;
    Some((
        bx + f64::from(clipped.x - viewport.crop_offset.0) / scale,
        by + f64::from(clipped.y - viewport.crop_offset.1) / scale,
        f64::from(clipped.width) / scale,
        f64::from(clipped.height) / scale,
    ))
}
