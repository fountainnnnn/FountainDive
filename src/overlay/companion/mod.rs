//! Logical companion geometry belongs to FountainDive, independent of skin pixels.
use std::{collections::BTreeMap, time::Duration};
use tokio::time::Instant;

mod skins;
mod vector;
use crate::config::HudAnchor;
pub use skins::*;
pub(super) use vector::Helmet;

use serde::{Deserialize, Serialize};

pub use crate::config::SkinId;
use crate::desktop::Rect;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompanionState {
    #[default]
    Idle,
    Listening,
    Thinking,
    Acting,
    Confirm,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompanionGeometry {
    pub surface_bounds: Rect,
    pub sprite_bounds: Rect,
    pub interactive_region: Rect,
}

pub struct CompanionSurface {
    geometry: CompanionGeometry,
    state: CompanionState,
    skin: SkinId,
}

impl CompanionSurface {
    pub const MAX_SIZE: u32 = 96;

    pub fn new(geometry: CompanionGeometry, skin: SkinId) -> Result<Self, &'static str> {
        let surface = geometry.surface_bounds;
        let fits = |rect: Rect| {
            surface.contains(rect.x, rect.y)
                && rect.width > 0
                && rect.height > 0
                && rect.width <= surface.width - surface.x.abs_diff(rect.x)
                && rect.height <= surface.height - surface.y.abs_diff(rect.y)
        };
        let sprite = geometry.sprite_bounds;
        let hit = geometry.interactive_region;
        let grip = (16..=20).contains(&hit.width)
            && hit.height == sprite.height
            && hit.y == sprite.y
            && (hit.x == sprite.x
                || hit.x.saturating_add_unsigned(hit.width)
                    == sprite.x.saturating_add_unsigned(sprite.width));
        if surface.width > Self::MAX_SIZE
            || !(48..=56).contains(&sprite.width)
            || sprite.width != sprite.height
            || sprite.x
                != surface
                    .x
                    .saturating_add_unsigned(surface.width.saturating_sub(sprite.width) / 2)
            || sprite.y
                != surface
                    .y
                    .saturating_add_unsigned(surface.height.saturating_sub(sprite.height) / 2)
            || (hit != sprite && !grip)
            || surface.height > Self::MAX_SIZE
            || !fits(geometry.sprite_bounds)
            || !fits(geometry.interactive_region)
        {
            return Err("Invalid companion geometry");
        }
        Ok(Self {
            geometry,
            state: CompanionState::Idle,
            skin,
        })
    }

    pub(super) fn docked(
        host: Rect,
        options: &super::HudOptions,
        scale: f32,
        motion: &Motion,
        now: Instant,
    ) -> Self {
        Self {
            geometry: CompanionGeometry::docked(host, options.anchor, scale, motion.pose(now)),
            state: motion.state,
            skin: options.skin.clone(),
        }
    }

    pub fn state(&self) -> CompanionState {
        self.state
    }

    pub fn skin(&self) -> &SkinId {
        &self.skin
    }

    pub fn geometry(&self) -> CompanionGeometry {
        self.geometry
    }

    pub fn hit_test(&self, x: i32, y: i32) -> bool {
        self.geometry.interactive_region.contains(x, y)
    }
}

/// Untrusted TOML. Only the catalog resolves assets. Confirm art is passive.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkinManifest {
    pub fps: Option<u8>,
    pub states: BTreeMap<CompanionState, SkinFrames>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum SkinFrames {
    Single(String),
    Sequence(Vec<String>),
}

impl SkinFrames {
    fn names(&self) -> &[String] {
        match self {
            Self::Single(name) => std::slice::from_ref(name),
            Self::Sequence(names) => names,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkinLoadOutcome {
    BuiltIn,
    Selected,
    Fallback,
}

/// Manifest-level frame source. Only the catalog's loader opens PNG files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkinFrame<'a> {
    BuiltIn,
    Png(&'a str),
}

impl CompanionGeometry {
    /// Global physical coordinates. The window slides across the display edge,
    /// while the sprite stays centered in its local backing store.
    pub fn docked(host: Rect, anchor: HudAnchor, scale: f32, tucked: f32) -> Self {
        use HudAnchor::*;
        let s = scale
            .clamp(0.5, 3.)
            .min(host.width.min(host.height) as f32 / 96.);
        let px = |n: f32| (n * s).round() as u32;
        let size = px(96.);
        let side = px(56.);
        let pad = (size - side) / 2;
        let left = matches!(anchor, TopLeft | MiddleLeft | BottomLeft);
        let margin = if left { pad } else { size - side - pad };
        let shift = (((margin + side - px(18.)) as f32) * tucked.clamp(0., 1.)).round() as u32;
        let x = if left {
            host.x.saturating_sub_unsigned(shift)
        } else {
            host.x.saturating_add_unsigned(host.width - size + shift)
        };
        let y = host.y.saturating_add_unsigned(match anchor {
            TopLeft | TopRight => 0,
            MiddleLeft | MiddleRight => (host.height - size) / 2,
            BottomLeft | BottomRight => host.height - size,
        });
        let sprite_bounds = Rect {
            x: x + pad as i32,
            y: y + pad as i32,
            width: side,
            height: side,
        };
        let interactive_region = Rect {
            x: sprite_bounds.x.max(host.x),
            width: side - shift.saturating_sub(margin),
            ..sprite_bounds
        };
        Self {
            surface_bounds: Rect {
                x,
                y,
                width: size,
                height: size,
            },
            sprite_bounds,
            interactive_region,
        }
    }

    pub(super) fn local(&self, r: Rect) -> Rect {
        Rect {
            x: r.x - self.surface_bounds.x,
            y: r.y - self.surface_bounds.y,
            ..r
        }
    }
}

pub(super) const CADENCE: Duration = Duration::from_millis(42);
const SLIDE: Duration = Duration::from_millis(252);
const REST: Duration = Duration::from_secs(10);
pub(super) const CELEBRATE: Duration = Duration::from_millis(1050);

/// Animation is driven by one-shot deadlines. A tucked or hovered idle
/// companion has no timer. Reversals start at the current interpolated pose.
#[derive(Default)]
pub(super) struct Motion {
    pub state: CompanionState,
    pub done: Option<Instant>,
    pub hovered: bool,
    rest: Option<Instant>,
    slide: Option<(Instant, f32)>,
    tucked: bool,
    pub next: Option<Instant>,
    pub since: Option<Instant>,
    last: Option<Instant>,
}
impl Motion {
    pub fn request_frame(&mut self, now: Instant) {
        if let Some(last) = self.last {
            let at = now.max(last + CADENCE);
            self.next = Some(self.next.map_or(at, |old| old.min(at)));
        }
    }

    pub fn pose(&self, now: Instant) -> f32 {
        let end = u8::from(self.tucked) as f32;
        let Some((at, start)) = self.slide else {
            return end;
        };
        let t = (now.saturating_duration_since(at).as_secs_f32() / SLIDE.as_secs_f32()).min(1.);
        start + (end - start) * t * t * (3. - 2. * t)
    }

    pub fn update(
        &mut self,
        now: Instant,
        state: CompanionState,
        open: bool,
        paused: bool,
        skin: Option<&SkinCatalog>,
    ) {
        use CompanionState::*;
        self.last = Some(now);
        if self.state != state || self.since.is_none() {
            self.state = state;
            self.since = Some(now);
        }
        if paused {
            // A paused session must reveal the mark immediately, even mid-tuck.
            self.tucked = false;
            self.slide = None;
        }
        let idle = state == Idle && !open && !self.hovered && !paused;
        if !idle {
            self.rest = None;
        }
        let tuck = idle && now >= *self.rest.get_or_insert(now + REST);
        if tuck != self.tucked {
            self.slide = Some((now, self.pose(now)));
            self.tucked = tuck;
        }
        if self.slide.is_some_and(|(start, _)| now >= start + SLIDE) {
            self.slide = None;
        }
        let frames = skin.map_or(0, |s| s.frame_count(state));
        self.next = if self.slide.is_some()
            || state == Done
            || (frames == 0 && matches!(state, Thinking | Listening | Acting))
        {
            Some(now + CADENCE)
        } else if frames > 1 && !matches!(state, Idle | Confirm) {
            Some(now + Duration::from_secs_f64(1. / skin.unwrap().fps() as f64).max(CADENCE))
        } else if idle && !tuck {
            self.rest
        } else {
            None
        };
    }
}

pub(super) fn expression(
    pill: &super::PillState,
    phase: Option<super::HudPhase>,
    speech_active: bool,
    done: Option<Instant>,
    now: Instant,
) -> CompanionState {
    use super::{HudPhase::*, PillState as P};
    use CompanionState::*;
    match pill {
        P::Reviewing(_) => Confirm,
        P::Listening if speech_active => Listening,
        P::Ready | P::Listening | P::Running if done.is_some_and(|at| now < at + CELEBRATE) => Done,
        P::Running if done.is_some() => Idle,
        P::Running
            if matches!(
                phase,
                Some(Moving | Clicking | Dragging | Scrolling | Typing)
            ) =>
        {
            Acting
        }
        P::Running => CompanionState::Thinking,
        _ => Idle,
    }
}

impl CompanionSurface {
    pub(super) fn render(
        &self,
        helmet: &mut Helmet,
        host: Rect,
        skin: Option<&SkinCatalog>,
        t: f32,
        dir: (f32, f32),
        paused: bool,
    ) -> tiny_skia::Pixmap {
        let state = self.state;
        let g = self.geometry;
        let image = skin.and_then(|s| {
            let index = if state == CompanionState::Idle {
                0
            } else {
                (t * s.fps() as f32) as usize
            };
            s.pixmap(state, index)
        });
        let mut pixels = helmet.frame(
            g.surface_bounds.width,
            vector::HelmetPose {
                state,
                paused,
                inward_left: g.sprite_bounds.x + (g.sprite_bounds.width / 2) as i32
                    >= host.x + (host.width / 2) as i32,
                t,
                dir,
            },
            image,
            g.local(g.sprite_bounds),
        );
        // The host may border a second physical monitor. Never spill onto it.
        let x = g.surface_bounds.x - host.x;
        let width = host.width as i32;
        let stride = pixels.width() as usize;
        if x < 0 || x + stride as i32 > width {
            for row in pixels.pixels_mut().chunks_mut(stride) {
                row[..(-x).max(0) as usize].fill(tiny_skia::PremultipliedColorU8::TRANSPARENT);
                row[((width - x) as usize).min(stride)..]
                    .fill(tiny_skia::PremultipliedColorU8::TRANSPARENT);
            }
        }
        pixels
    }
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn symlinked_skins_root_cannot_discover_or_select_an_external_pack() {
        let config = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let pack = external.path().join("reef");
        fs::create_dir(&pack).unwrap();
        fs::write(pack.join("skin.toml"), "[states]\nidle='idle.png'").unwrap();
        let mut catalog = SkinCatalog::new(config.path()).unwrap();
        symlink(external.path(), config.path().join("skins")).unwrap();
        assert!(catalog.list_skins().is_err());
        assert_eq!(
            catalog.select(&"reef".parse().unwrap()),
            SkinLoadOutcome::Fallback
        );
        assert_eq!(catalog.active(), &SkinId::default());
    }
}
