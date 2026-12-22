//! Compact frame metadata and local verification contracts.

use crate::desktop::{MonitorInfo, Observation, Rect, WindowInfo};

pub const GRID_WIDTH: usize = 256;
pub const GRID_HEIGHT: usize = 160;

#[derive(Clone, PartialEq, Eq)]
pub struct FrameSignature {
    /// Row-major luminance, one byte per cell.
    pub luma: Box<[u8; GRID_WIDTH * GRID_HEIGHT]>,
    pub digest: u64,
}

/// Dirty bounds use the same virtual desktop pixels as the source observation.
pub type DirtyRect = Rect;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OsDelta {
    pub focus_changed: bool,
    pub title_changed: bool,
    pub geometry_changed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoiComparison {
    MeaningfulChange,
    CursorFlickerOnly,
    Unchanged,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDecision {
    pub reason: FrameReason,
    pub send_frame: bool,
    pub dirty_rect: Option<DirtyRect>,
    pub os_delta: OsDelta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameReason {
    Initial,
    Uncompared,
    ContentChanged,
    GeometryChanged,
    MonitorChanged,
    FocusChanged,
    Unchanged,
}

/// Local adapter acknowledgement, never a tool argument. Only an unchanged
/// capture can reuse an earlier upload. Failed uploads do not qualify.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameDelivery {
    Sent(u64),
    Unchanged {
        observation_id: u64,
        last_sent_observation_id: u64,
    },
}

/// A stream may alias its latest offered frame to the last successful upload.
/// Review captures and MCP observations are never offered through this path.
#[derive(Default)]
pub(crate) struct TransmittedObservations {
    tracking: bool,
    offered: Option<(u64, Rect, u64)>,
    sent: Option<(u64, Rect, u64)>,
    unchanged: Option<u64>,
    /// Local patch: the id of the last frame the stream actually uploaded,
    /// even when a newer frame was offered meanwhile.
    delivered: Option<u64>,
}

impl TransmittedObservations {
    /// A new socket needs a fresh upload acknowledgement, but may resend the
    /// frame already offered to this stream without another desktop capture.
    pub fn begin_epoch(&mut self, latest: Option<&Observation>, scene_revision: u64) {
        if self.offered.is_none()
            && let Some(frame) = latest
        {
            self.offer(frame, scene_revision);
        }
        self.tracking = true;
        self.sent = None;
        self.unchanged = None;
        self.delivered = None;
    }

    pub fn offer(&mut self, frame: &Observation, scene_revision: u64) {
        let next = (frame.observation_id, frame.bounds, scene_revision);
        if self.offered != Some(next) {
            self.offered = Some(next);
            self.unchanged = None;
        }
    }

    pub fn acknowledge(&mut self, delivery: FrameDelivery) {
        if let FrameDelivery::Sent(sent) = delivery {
            self.delivered = Some(sent);
        }
        let Some((id, bounds, revision)) = self.offered else {
            return;
        };
        match delivery {
            FrameDelivery::Sent(sent) if sent == id => {
                self.tracking = true;
                self.sent = self.offered;
                self.unchanged = None;
            }
            FrameDelivery::Unchanged {
                observation_id,
                last_sent_observation_id,
            } if observation_id == id
                && self.sent == Some((last_sent_observation_id, bounds, revision)) =>
            {
                self.unchanged = Some(id);
            }
            _ => {}
        }
    }

    /// Local patch: the last frame actually delivered to the model for this
    /// scene revision, even if a newer capture is waiting to be sent.
    /// The scene revision only counts FountainDive's own overlay marks, so it
    /// does not make the user's screen in that frame any less current.
    pub fn last_sent_id(&self, _revision: u64) -> Option<u64> {
        self.delivered.or(self.sent.map(|(id, _, _)| id))
    }

    pub fn visible_id(&self, current: u64, revision: u64) -> Option<u64> {
        // Existing adapters without delivery acknowledgements send every frame.
        if !self.tracking {
            return Some(current);
        }
        let (id, _, sent_revision) = self.sent?;
        ((id == current || self.unchanged == Some(current)) && revision == sent_revision)
            .then_some(id)
    }
}

fn bin(i: usize, count: usize, size: u32) -> std::ops::Range<u32> {
    let edge = |n: usize| (n as u64 * u64::from(size) / count as u64) as u32;
    let start = edge(i);
    start..edge(i + 1).max(start + 1)
}

impl FrameSignature {
    pub fn new(frame: &image::RgbaImage) -> Self {
        let mut luma = Box::new([0; GRID_WIDTH * GRID_HEIGHT]);
        let (width, height) = frame.dimensions();
        // Average all pixels in each bin. Repeat source pixels for tiny captures.
        if width != 0 && height != 0 {
            for (i, cell) in luma.iter_mut().enumerate() {
                let xs = bin(i % GRID_WIDTH, GRID_WIDTH, width);
                let ys = bin(i / GRID_WIDTH, GRID_HEIGHT, height);
                let count = xs.len() as u64 * ys.len() as u64;
                let mut sum = 0u64;
                for y in ys {
                    for x in xs.clone() {
                        let [r, g, b, _] = frame.get_pixel(x, y).0;
                        sum += 77 * u64::from(r) + 150 * u64::from(g) + 29 * u64::from(b);
                    }
                }
                *cell = ((sum + 128 * count) / (256 * count)) as u8;
            }
        }
        Self {
            digest: xxhash_rust::xxh3::xxh3_64(luma.as_slice()),
            luma,
        }
    }

    /// Local patch: the grid cells that differ from `other`, as
    /// `[left, top, right, bottom]` with right and bottom exclusive.
    pub(crate) fn changed_cells(&self, other: &Self) -> Option<[usize; 4]> {
        if self.digest == other.digest && self.luma == other.luma {
            return None;
        }
        let (mut left, mut top, mut right, mut bottom) = (GRID_WIDTH, GRID_HEIGHT, 0, 0);
        for (i, (a, b)) in self.luma.iter().zip(other.luma.iter()).enumerate() {
            if a != b {
                let (x, y) = (i % GRID_WIDTH, i / GRID_WIDTH);
                left = left.min(x);
                top = top.min(y);
                right = right.max(x + 1);
                bottom = bottom.max(y + 1);
            }
        }
        (right > left).then_some([left, top, right, bottom])
    }

    fn dirty(&self, other: &Self, bounds: Rect, raster: (u32, u32)) -> Option<Rect> {
        let [left, top, right, bottom] = self.changed_cells(other)?;
        // Map the actual source bins, including rounding at fractional scales.
        let axis = |lo: usize, hi: usize, size: u32, cells: usize, pixels: u32| {
            let scale = |n: u32| u64::from(n) * u64::from(size);
            let first = scale(bin(lo, cells, pixels).start) / u64::from(pixels);
            let end = scale(bin(hi - 1, cells, pixels).end).div_ceil(u64::from(pixels));
            (first as u32, (end - first) as u32)
        };
        let (dx, width) = axis(left, right, bounds.width, GRID_WIDTH, raster.0);
        let (dy, height) = axis(top, bottom, bounds.height, GRID_HEIGHT, raster.1);
        Some(Rect {
            x: bounds.x.saturating_add_unsigned(dx),
            y: bounds.y.saturating_add_unsigned(dy),
            width,
            height,
        })
    }
}

struct Scene {
    id: u64,
    bounds: Rect,
    size: (u32, u32),
    monitors: Vec<MonitorInfo>,
    window: Option<WindowInfo>,
    signature: FrameSignature,
}

#[derive(Default)]
pub struct FrameGate {
    last_sent: Option<u64>,
    committed: Option<Scene>,
    pending: Option<Scene>,
}

impl FrameGate {
    /// Only the matching upload can promote a candidate to the comparison baseline.
    pub fn mark_sent(&mut self, observation_id: u64) {
        self.last_sent = Some(observation_id);
        if self
            .pending
            .as_ref()
            .is_some_and(|s| s.id == observation_id)
        {
            self.committed = self.pending.take();
        } else if self
            .committed
            .as_ref()
            .is_some_and(|s| s.id != observation_id)
        {
            self.committed = None;
        }
    }

    pub fn last_sent_observation_id(&self) -> Option<u64> {
        self.last_sent
    }

    pub fn observe(&mut self, observation: &Observation) -> FrameDecision {
        let next = self.pending.insert(Scene {
            id: observation.observation_id,
            bounds: observation.bounds,
            size: observation.frame.dimensions(),
            monitors: observation.monitors.clone(),
            window: observation.active_window.clone(),
            signature: FrameSignature::new(&observation.frame),
        });
        let Some(prev) = &self.committed else {
            return FrameDecision {
                reason: FrameReason::Initial,
                send_frame: true,
                dirty_rect: Some(next.bounds),
                os_delta: OsDelta::default(),
            };
        };
        let (a, b) = (prev.window.as_ref(), next.window.as_ref());
        let geometry = prev.bounds != next.bounds || prev.size != next.size;
        let monitors = prev.monitors != next.monitors;
        let os_delta = OsDelta {
            focus_changed: a.map(|w| (&w.id, &w.app)) != b.map(|w| (&w.id, &w.app)),
            title_changed: a.map(|w| &w.title) != b.map(|w| &w.title),
            geometry_changed: geometry || a.and_then(|w| w.bounds) != b.and_then(|w| w.bounds),
        };
        let dirty_rect = if geometry || monitors {
            Some(next.bounds)
        } else {
            prev.signature
                .dirty(&next.signature, next.bounds, next.size)
        };
        let reason = if monitors {
            FrameReason::MonitorChanged
        } else if os_delta.geometry_changed {
            FrameReason::GeometryChanged
        } else if os_delta.focus_changed || os_delta.title_changed {
            FrameReason::FocusChanged
        } else if dirty_rect.is_some() {
            FrameReason::ContentChanged
        } else {
            FrameReason::Unchanged
        };
        FrameDecision {
            reason,
            send_frame: reason != FrameReason::Unchanged,
            dirty_rect,
            os_delta,
        }
    }

    pub fn compare_roi(
        &self,
        before: &Observation,
        after: &Observation,
        roi: Rect,
    ) -> RoiComparison {
        if before.bounds != after.bounds
            || before.frame.dimensions() != after.frame.dimensions()
            || before.monitors != after.monitors
        {
            return RoiComparison::Inconclusive;
        }
        let Some((x, y, w, h)) = frame_roi(before, roi) else {
            return RoiComparison::Inconclusive;
        };
        // Ignore rounding noise and alpha. A blinking text caret forms a narrow,
        // contiguous vertical stroke, unlike a dot, a horizontal rule or a glyph.
        let (mut left, mut top, mut right, mut bottom) = (w, h, 0, 0);
        let mut changed = 0;
        for row in 0..h {
            for col in 0..w {
                let a = before.frame.get_pixel(x + col, y + row);
                let b = after.frame.get_pixel(x + col, y + row);
                if (0..3).all(|i| a[i].abs_diff(b[i]) <= 3) {
                    continue;
                }
                changed += 1;
                left = left.min(col);
                right = right.max(col + 1);
                top = top.min(row);
                bottom = bottom.max(row + 1);
                if right - left > 2 || bottom - top > 48 {
                    return RoiComparison::MeaningfulChange;
                }
            }
        }
        if changed == 0 {
            RoiComparison::Unchanged
        } else if bottom - top >= 4 && changed == (right - left) * (bottom - top) {
            RoiComparison::CursorFlickerOnly
        } else {
            RoiComparison::MeaningfulChange
        }
    }
}

/// Local patch: whether `after` shows a meaningful change from `before`: a
/// focus, title or geometry change, or changed pixels beyond a blinking caret.
/// Same rule as the control gate's progress check, but the caller computes
/// each frame's signature once, because settling compares one frame several
/// times.
pub(crate) fn changed(
    before: &Observation,
    before_sig: &FrameSignature,
    after: &Observation,
    after_sig: &FrameSignature,
) -> bool {
    let (a, b) = (before.active_window.as_ref(), after.active_window.as_ref());
    let geometry =
        before.bounds != after.bounds || before.frame.dimensions() != after.frame.dimensions();
    if a.map(|w| (&w.id, &w.app)) != b.map(|w| (&w.id, &w.app))
        || a.map(|w| &w.title) != b.map(|w| &w.title)
        || geometry
        || a.and_then(|w| w.bounds) != b.and_then(|w| w.bounds)
        || before.monitors != after.monitors
    {
        return true;
    }
    // Check actual pixels as well: a caret can change a bin, and a small edit
    // can vanish in its average.
    let dirty = before_sig.dirty(after_sig, after.bounds, after.frame.dimensions());
    // Local patch: menu bar extras (clocks, CPU and network meters) redraw on
    // their own every second or so. A change that stays inside the menu bar
    // made every action look like it changed the screen and kept settling
    // from ever seeing a still screen (up to its 1.5 s bound).
    if dirty.is_some_and(|roi| in_menu_bar(after, roi)) {
        return false;
    }
    let roi = dirty.unwrap_or(before.bounds);
    matches!(
        FrameGate::default().compare_roi(before, after, roi),
        RoiComparison::MeaningfulChange
    )
}

/// Local patch: the macOS menu bar's height in points, notched displays
/// included (about 37 pt; 24 pt without a notch).
const MENU_BAR_POINTS: f64 = 38.0;

/// Local patch: whether a changed area lies wholly in the menu bar strip at
/// the top of one display. macOS only: elsewhere the top of a display is
/// ordinary window content.
fn in_menu_bar(obs: &Observation, roi: Rect) -> bool {
    cfg!(target_os = "macos")
        && obs.monitors.iter().any(|m| {
            let strip = (MENU_BAR_POINTS * m.scale_factor.max(1.0)).round() as i64;
            let (rx, ry) = (i64::from(roi.x), i64::from(roi.y));
            let (mx, my) = (i64::from(m.bounds.x), i64::from(m.bounds.y));
            rx >= mx
                && rx + i64::from(roi.width) <= mx + i64::from(m.bounds.width)
                && ry >= my
                && ry + i64::from(roi.height) <= my + strip
        })
}

/// Map inclusive source pixel endpoints into a possibly reduced capture.
pub(crate) fn frame_roi(obs: &Observation, roi: Rect) -> Option<(u32, u32, u32, u32)> {
    fn axis(origin: i32, length: u32, start: i32, size: u32, pixels: u32) -> Option<(u32, u32)> {
        let first = u32::try_from(origin.checked_sub(start)?).ok()?;
        let last = first.checked_add(length.checked_sub(1)?)?;
        if last >= size || pixels == 0 {
            return None;
        }
        let scale = f64::from(pixels - 1) / f64::from((size - 1).max(1));
        let first = (f64::from(first) * scale).round() as u32;
        let last = (f64::from(last) * scale).round() as u32;
        Some((first, last - first + 1))
    }
    let bounds = obs.bounds;
    let (x, w) = axis(roi.x, roi.width, bounds.x, bounds.width, obs.frame.width())?;
    let (y, h) = axis(
        roi.y,
        roi.height,
        bounds.y,
        bounds.height,
        obs.frame.height(),
    )?;
    Some((x, y, w, h))
}

#[cfg(test)]
mod menu_bar_tests {
    use super::*;
    use crate::desktop::MonitorInfo;
    use std::sync::Arc;

    fn obs(frame: image::RgbaImage) -> Observation {
        let bounds = Rect { x: 0, y: 0, width: 400, height: 300 };
        Observation {
            observation_id: 1,
            captured_at: tokio::time::Instant::now(),
            bounds,
            frame: Arc::new(frame),
            monitors: vec![MonitorInfo {
                id: "1".into(),
                bounds,
                scale_factor: 2.0,
                primary: true,
                work_area: None,
            }],
            active_window: None,
            pointer: None,
        }
    }

    fn with_block(y: u32) -> image::RgbaImage {
        let mut frame = image::RgbaImage::from_pixel(400, 300, image::Rgba([20, 20, 20, 255]));
        for row in y..y + 12 {
            for col in 300..340 {
                frame.put_pixel(col, row, image::Rgba([230, 230, 230, 255]));
            }
        }
        frame
    }

    /// Local patch: a meter redrawing in the menu bar is not a change; the
    /// same redraw below the menu bar is.
    #[test]
    fn a_change_only_in_the_menu_bar_is_not_a_change() {
        let base = obs(image::RgbaImage::from_pixel(400, 300, image::Rgba([20, 20, 20, 255])));
        let check = |after: &Observation| {
            changed(&base, &FrameSignature::new(&base.frame), after, &FrameSignature::new(&after.frame))
        };
        assert_eq!(check(&obs(with_block(20))), !cfg!(target_os = "macos"));
        assert!(check(&obs(with_block(150))));
        let mut no_monitors = obs(with_block(20));
        no_monitors.monitors.clear();
        let mut base_bare = base.clone();
        base_bare.monitors.clear();
        assert!(changed(
            &base_bare,
            &FrameSignature::new(&base_bare.frame),
            &no_monitors,
            &FrameSignature::new(&no_monitors.frame)
        ));
    }
}
