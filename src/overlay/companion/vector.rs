//! Helmet paths are authored on a 96-unit square. Only the face and
//! expression marks change between frames at a fixed backing scale.
use super::{CELEBRATE, CompanionState, Rect};
use tiny_skia::{
    FillRule, LineCap, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform,
};

const RED: u32 = 0xd94e28;
const COAL: u32 = 0x202226;
const GLASS: u32 = 0x141518;
const MILK: u32 = 0xf4f1ea;
const ICE: u32 = 0x7dd3fc;
const AMBER: u32 = 0xffd394;

struct Brush<'a>(&'a mut Pixmap, Transform);
impl Brush<'_> {
    fn path(&mut self, p: Path, color: u32, width: f32, alpha: u8) {
        let mut ink = Paint::default();
        ink.set_color_rgba8((color >> 16) as u8, (color >> 8) as u8, color as u8, alpha);
        if width == 0. {
            self.0.fill_path(&p, &ink, FillRule::Winding, self.1, None);
        } else {
            self.0.stroke_path(
                &p,
                &ink,
                &Stroke {
                    width,
                    line_cap: LineCap::Round,
                    ..Default::default()
                },
                self.1,
                None,
            );
        }
    }
    fn dot(&mut self, x: f32, y: f32, r: f32, c: u32) {
        self.path(PathBuilder::from_circle(x, y, r).unwrap(), c, 0., 255);
    }
    fn line(&mut self, points: &[(f32, f32)], width: f32, color: u32) {
        let mut path = PathBuilder::new();
        path.move_to(points[0].0, points[0].1);
        for &(x, y) in &points[1..] {
            path.line_to(x, y);
        }
        self.path(path.finish().unwrap(), color, width, 255);
    }
    fn base(&mut self) {
        for d in [-1., 1.] {
            let x = 48. + d * 24.;
            self.line(&[(x, 44.), (x, 54.)], 8., COAL);
            self.line(&[(48. + d * 10., 66.), (48. + d * 19., 71.)], 7., COAL);
        }
        self.dot(48., 46., 24., COAL);
        self.dot(48., 46., 22.5, RED);
        self.line(&[(43., 22.), (53., 22.)], 4., COAL);
        self.line(&[(35., 32.), (38., 30.), (41., 29.)], 2., 0xff9871);
        self.line(&[(43., 50.), (53., 50.)], 34., COAL);
        self.line(&[(43., 50.), (53., 50.)], 27., GLASS);
        for x in [29., 67.] {
            self.dot(x, 50., 1., MILK);
        }
        self.line(&[(44., 69.), (52., 69.)], 3., COAL);
    }
    fn pause_mark(&mut self, inward_left: bool) {
        self.path(
            PathBuilder::from_circle(48., 48., 35.).unwrap(),
            AMBER,
            2.,
            255,
        );
        let x = if inward_left { 24. } else { 72. };
        self.dot(x, 72., 11., GLASS);
        for bar in [x - 3., x + 3.] {
            self.line(&[(bar, 68.), (bar, 76.)], 3., AMBER);
        }
    }

    fn expression(&mut self, state: CompanionState, t: f32, dir: (f32, f32)) {
        use CompanionState::*;
        let wave = (t * 5.).sin();
        for d in [-1., 1.] {
            let x = 48. + 7. * d;
            if state == Done {
                self.line(&[(x - 3., 52.), (x, 48.), (x + 3., 52.)], 2.6, MILK);
            } else {
                let (dx, dy) = if state == Acting {
                    (dir.0 * 4., dir.1 * 3.)
                } else {
                    (0., 0.)
                };
                self.line(&[(x + dx, 47. + dy), (x + dx, 53. + dy)], 4.5, MILK);
            }
            match state {
                Listening => {
                    for i in [0., 1.] {
                        let edge = 48. + d * (31. + i * 5. + wave);
                        let h = 6. + i * 4.;
                        let mut arc = PathBuilder::new();
                        arc.move_to(edge, 49. - h);
                        arc.quad_to(edge + d * h, 49., edge, 49. + h);
                        let arc = arc.finish().unwrap();
                        self.path(arc.clone(), ICE, 5., 45);
                        self.path(arc, ICE, 2.3, 255);
                    }
                }
                Acting => {
                    let (u, v) = dir;
                    let a = 48. - d * v * 6.;
                    let b = 48. + d * u * 6.;
                    self.line(
                        &[
                            (a - u * 31., b - v * 31.),
                            (a - u * (40. + wave * 2.), b - v * (40. + wave * 2.)),
                        ],
                        2.4,
                        ICE,
                    );
                }
                Done => {
                    let p = (t / CELEBRATE.as_secs_f32()).clamp(0., 1.);
                    let circle =
                        PathBuilder::from_circle(74. + d * 5., 27. - p * 14. - d * 5., 3. + d)
                            .unwrap();
                    self.path(circle, ICE, 1.8, (255. * (1. - p)) as u8);
                }
                Confirm => self.path(
                    PathBuilder::from_circle(48., 48., 35. + d * 2.).unwrap(),
                    RED,
                    2.,
                    255,
                ),
                _ => {}
            }
        }
        if state == Thinking {
            let arc: [_; 17] = std::array::from_fn(|i| {
                let a = t * 4. + i as f32 * 0.09;
                (48. + 18. * a.cos(), 50. + 14.8 * a.sin())
            });
            self.line(&arc, 2., ICE);
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::overlay) struct HelmetPose {
    pub state: CompanionState,
    pub paused: bool,
    pub inward_left: bool,
    pub t: f32,
    pub dir: (f32, f32),
}

#[derive(Default)]
pub(in crate::overlay) struct Helmet {
    base: Option<Pixmap>,
}

impl Helmet {
    pub fn frame(
        &mut self,
        size: u32,
        pose: HelmetPose,
        skin: Option<&Pixmap>,
        slot: Rect,
    ) -> Pixmap {
        let mut out = Pixmap::new(size, size).unwrap();
        let s = size as f32 / 96.;
        let scale = Transform::from_scale(s, s);
        if let Some(image) = skin {
            Self::avatar(&mut out, slot, image);
        } else {
            if self.base.as_ref().is_none_or(|base| base.width() != size) {
                let mut base = Pixmap::new(size, size).unwrap();
                Brush(&mut base, scale).base();
                self.base = Some(base);
            }
            let tilt = if pose.state == CompanionState::Thinking {
                -6.
            } else {
                0.
            };
            let rotation = Transform::from_rotate_at(tilt, 48. * s, 48. * s);
            out.draw_pixmap(
                0,
                0,
                self.base.as_ref().unwrap().as_ref(),
                &PixmapPaint {
                    quality: tiny_skia::FilterQuality::Bilinear,
                    ..Default::default()
                },
                rotation,
                None,
            );
            Brush(&mut out, scale.post_concat(rotation)).expression(pose.state, pose.t, pose.dir);
        }
        if pose.paused {
            Brush(&mut out, scale).pause_mark(pose.inward_left);
        }
        out
    }

    /// Clip even filtered edge samples by resampling into a separate slot.
    fn avatar(card: &mut Pixmap, slot: Rect, image: &Pixmap) {
        let mut tile = Pixmap::new(slot.width, slot.height).unwrap();
        let scale = (slot.width as f32 / image.width() as f32)
            .min(slot.height as f32 / image.height() as f32);
        let transform = Transform::from_scale(scale, scale).post_translate(
            (slot.width as f32 - image.width() as f32 * scale) / 2.,
            (slot.height as f32 - image.height() as f32 * scale) / 2.,
        );
        tile.draw_pixmap(
            0,
            0,
            image.as_ref(),
            &PixmapPaint {
                quality: tiny_skia::FilterQuality::Bilinear,
                ..Default::default()
            },
            transform,
            None,
        );
        card.draw_pixmap(
            slot.x,
            slot.y,
            tile.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
}
