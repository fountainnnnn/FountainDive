//! Local patch: a continuous, change-gated capture stream
//! (`FOUNTAINDIVE_CAPTURE_STREAM=on`, default off, read once).
//!
//! While the owner is acting on the desktop (or the user is speaking and no
//! model request is out), a background task keeps capturing, about 8 frames a
//! second, and keeps the latest frame with its signature, the time its
//! capture began and whether it differs from the frame before. A step that
//! needs the screen now takes that frame when it is at most 150 ms old,
//! instead of paying for a capture, and settling after an action waits on
//! the stream's frames instead of polling captures of its own.
//!
//! This is a background polling capturer, not a ScreenCaptureKit `SCStream`:
//! every frame goes through the same `DesktopBackend::observe` path as any
//! other capture (ScreenCaptureKit screenshots with the HUD windows excluded
//! by the content filter, between the overlay's hide/restore pair), so the
//! HUD stays out of frames exactly as before. A true `SCStream` would need a
//! new Objective-C sample-buffer delegate and its own HUD filter bookkeeping.
//!
//! It never runs while a model request is out with an earlier frame: the
//! desktop backend keeps only the last 16 observations, and the model's
//! actions refer to the frame it was sent. It stops for good when the
//! overlay has to hide the HUD for each capture (that would make the pill
//! flicker); the owner then captures on demand as before.
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use tokio::{sync::watch, time::Instant};

use crate::{
    desktop::{CaptureRequest, DesktopBackend, Observation},
    frame::FrameSignature,
    overlay::{CaptureStrategy, Overlay},
};

/// Gap between frames while the stream runs.
pub(super) const PERIOD: Duration = Duration::from_millis(125);
/// The oldest frame a step that needs "the screen now" may take.
pub(super) const FRESH: Duration = Duration::from_millis(150);

/// The `FOUNTAINDIVE_CAPTURE_STREAM` switch, read once.
pub fn switch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::feed::env_on("FOUNTAINDIVE_CAPTURE_STREAM"))
}

#[derive(Clone)]
pub(super) struct Frame {
    pub observation: Observation,
    pub signature: Arc<FrameSignature>,
    /// When the capture began: the pixels are no older than this.
    pub started: Instant,
    pub seq: u64,
    /// The newest frame (by `seq`) that differed from the one before it.
    pub changed_at: u64,
}

impl Frame {
    /// The screen changed after frame `seq` (in any frame up to this one).
    pub fn changed_since(&self, seq: u64) -> bool {
        self.changed_at > seq
    }
}

pub(super) struct CaptureStream {
    request: CaptureRequest,
    latest: Mutex<Option<Frame>>,
    frames: watch::Sender<u64>,
    active: watch::Sender<bool>,
    /// Capture back to back until then (settling after an action).
    burst_until: Mutex<Option<Instant>>,
    disabled: AtomicBool,
    /// Measurement: captures taken and the time spent in them.
    pub captures: AtomicU64,
    pub busy_us: AtomicU64,
}

impl CaptureStream {
    pub fn start(
        desktop: Arc<dyn DesktopBackend>,
        overlay: Arc<dyn Overlay>,
        request: CaptureRequest,
    ) -> Arc<Self> {
        let stream = Arc::new(Self {
            request,
            latest: Mutex::new(None),
            frames: watch::channel(0).0,
            active: watch::channel(false).0,
            burst_until: Mutex::new(None),
            disabled: AtomicBool::new(false),
            captures: AtomicU64::new(0),
            busy_us: AtomicU64::new(0),
        });
        let active = stream.active.subscribe();
        tokio::spawn(run(Arc::downgrade(&stream), desktop, overlay, active));
        stream
    }

    /// Run or pause. Paused, the task waits and costs nothing.
    pub fn set_active(&self, on: bool) {
        let on = on && !self.disabled.load(Ordering::Relaxed);
        self.active.send_if_modified(|active| {
            let changed = *active != on;
            *active = on;
            changed
        });
    }

    pub fn running(&self) -> bool {
        *self.active.borrow() && !self.disabled.load(Ordering::Relaxed)
    }

    pub fn latest(&self) -> Option<Frame> {
        self.latest.lock().unwrap().clone()
    }

    /// The latest frame, when it is for this request and at most `max_age` old.
    pub fn fresh(&self, request: &CaptureRequest, max_age: Duration) -> Option<Observation> {
        if self.disabled.load(Ordering::Relaxed) || *request != self.request {
            return None;
        }
        self.latest()
            .filter(|frame| frame.observation.captured_at.elapsed() <= max_age)
            .map(|frame| frame.observation)
    }

    /// Capture back to back for a while (settling wants every frame).
    pub fn burst(&self, span: Duration) {
        *self.burst_until.lock().unwrap() = Some(Instant::now() + span);
        // Wake the task if it is between frames.
        self.active.send_modify(|_| {});
    }

    /// Wait (at most `limit`) for a frame that satisfies `accept`.
    pub async fn wait_for(
        &self,
        limit: Duration,
        accept: impl Fn(&Frame) -> bool,
    ) -> Option<Frame> {
        let deadline = Instant::now() + limit;
        let mut frames = self.frames.subscribe();
        loop {
            if let Some(frame) = self.latest().filter(&accept) {
                return Some(frame);
            }
            if !self.running() {
                return None;
            }
            match tokio::time::timeout_at(deadline, frames.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
    }

    fn publish(&self, observation: Observation, started: Instant) {
        let signature = Arc::new(FrameSignature::new(&observation.frame));
        let mut latest = self.latest.lock().unwrap();
        let (seq, changed_at) = match latest.as_ref() {
            Some(previous) => {
                let seq = previous.seq + 1;
                let changed = crate::frame::changed(
                    &previous.observation,
                    &previous.signature,
                    &observation,
                    &signature,
                );
                (seq, if changed { seq } else { previous.changed_at })
            }
            None => (1, 1),
        };
        *latest = Some(Frame {
            observation,
            signature,
            started,
            seq,
            changed_at,
        });
        drop(latest);
        self.frames.send_replace(seq);
    }
}

async fn run(
    stream: Weak<CaptureStream>,
    desktop: Arc<dyn DesktopBackend>,
    overlay: Arc<dyn Overlay>,
    mut active: watch::Receiver<bool>,
) {
    loop {
        while !*active.borrow_and_update() {
            if active.changed().await.is_err() {
                return;
            }
        }
        let Some(this) = stream.upgrade() else { return };
        // Never make the HUD flicker: where the overlay hides itself for each
        // capture, the stream stops and captures stay on demand.
        if matches!(overlay.hud_diagnostics(), Some((_, CaptureStrategy::Hide))) {
            tracing::warn!("capture stream off: the HUD would have to hide for every frame");
            this.disabled.store(true, Ordering::Relaxed);
            this.active.send_replace(false);
            return;
        }
        let started = Instant::now();
        let hidden = overlay.hide_for_capture().await;
        let observed = match hidden {
            Ok(()) => desktop.observe(this.request.clone()).await.ok(),
            Err(_) => None,
        };
        let _ = overlay.restore_after_capture().await;
        this.captures.fetch_add(1, Ordering::Relaxed);
        this.busy_us
            .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        if let Some(observation) = observed {
            this.publish(observation, started);
        }
        let bursting = this
            .burst_until
            .lock()
            .unwrap()
            .is_some_and(|until| Instant::now() < until);
        drop(this);
        if bursting {
            tokio::task::yield_now().await;
            continue;
        }
        let gap = PERIOD.saturating_sub(started.elapsed());
        tokio::select! {
            _ = tokio::time::sleep(gap) => {}
            changed = active.changed() => if changed.is_err() { return },
        }
    }
}

impl super::work::Work {
    /// Local patch: the screen now. A stream frame at most [`FRESH`] old
    /// when the stream runs, otherwise a capture as before.
    pub(super) async fn capture_fresh(
        &mut self,
        request: CaptureRequest,
    ) -> Result<Observation, super::ControlError> {
        if let Some(observation) = self
            .stream
            .as_ref()
            .and_then(|stream| stream.fresh(&request, FRESH))
        {
            self.capture_request = request;
            self.last = Some(observation.clone());
            return Ok(observation);
        }
        self.capture(request).await
    }

    /// Local patch: settling on the stream's frames. `None` when the stream
    /// is not running (the caller then polls captures as before).
    pub(super) async fn settle_on_stream(
        &mut self,
        plan: super::settle::Plan,
    ) -> Option<Result<Observation, super::ControlError>> {
        use crate::frame::changed;
        let stream = self.stream.clone().filter(|stream| {
            stream.running() && stream.request == self.capture_request
        })?;
        let started = Instant::now();
        let change_limit = plan.expect.change_limit(plan.limit);
        let limit = plan.expect.limit(plan.limit);
        let needs_stable = plan.expect.needs_stable();
        stream.burst(limit.max(Duration::from_millis(100)));
        // The first frame whose capture began after the action.
        let wait = limit.max(Duration::from_millis(500));
        let first = self
            .wait(async {
                Ok::<_, crate::models::ModelError>(
                    stream.wait_for(wait, |frame| frame.started >= started).await,
                )
            })
            .await;
        let mut frame = match first {
            Ok(frame) => frame?,
            Err(error) => return Some(Err(error)),
        };
        let reference_sig = FrameSignature::new(&plan.reference.frame);
        let mut moved = changed(&plan.reference, &reference_sig, &frame.observation, &frame.signature);
        let mut stable = false;
        let mut frames = 1;
        let mut checks = moved.then_some(0u32);
        loop {
            let elapsed = started.elapsed();
            let done = if moved {
                !needs_stable || stable || elapsed >= limit
            } else {
                elapsed >= change_limit
            };
            if done {
                break;
            }
            let until = if moved { limit } else { change_limit };
            let seq = frame.seq;
            let next = self
                .wait(async {
                    Ok::<_, crate::models::ModelError>(
                        stream
                            .wait_for(until.saturating_sub(elapsed), |frame| frame.seq > seq)
                            .await,
                    )
                })
                .await;
            let next = match next {
                Ok(Some(next)) => next,
                Ok(None) => break,
                Err(error) => return Some(Err(error)),
            };
            if let Some(count) = checks.as_mut() {
                // Stable: no frame since the last one used showed a change.
                stable = !next.changed_since(frame.seq);
                *count += 1;
            } else if changed(&plan.reference, &reference_sig, &next.observation, &next.signature) {
                moved = true;
                checks = Some(0);
            }
            frame = next;
            frames += 1;
        }
        stream.burst(Duration::ZERO);
        let settled = super::settle::Settled {
            changed: moved,
            still_changing: moved && needs_stable && !stable,
            waited: started.elapsed(),
            captures: frames,
        };
        tracing::debug!(
            expect = ?plan.expect,
            changed = settled.changed,
            still_changing = settled.still_changing,
            waited_ms = settled.waited.as_millis() as u64,
            frames,
            "post-action frame (capture stream)"
        );
        self.settled = Some(settled);
        self.last = Some(frame.observation.clone());
        Some(Ok(frame.observation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::{
        Capabilities, DesktopError, InputEvent, Primitive, Rect, Receipt,
    };
    use crate::overlay::{NoopOverlay, OverlayError, OverlayEvent, PresentationSlot, Scene};
    use futures::{future::BoxFuture, stream::BoxStream};
    use tokio_util::sync::CancellationToken;

    /// A screen whose pixel value the test sets; counts captures.
    #[derive(Default)]
    struct Screen {
        pixel: std::sync::atomic::AtomicU8,
        captures: AtomicU64,
    }

    impl DesktopBackend for Screen {
        fn observe(&self, _: CaptureRequest) -> BoxFuture<'_, Result<Observation, DesktopError>> {
            Box::pin(async move {
                let id = self.captures.fetch_add(1, Ordering::Relaxed) + 1;
                let value = self.pixel.load(Ordering::Relaxed);
                Ok(Observation {
                    observation_id: id,
                    captured_at: Instant::now(),
                    bounds: Rect { x: 0, y: 0, width: 64, height: 48 },
                    frame: Arc::new(image::RgbaImage::from_pixel(64, 48, image::Rgba([value, value, value, 255]))),
                    monitors: vec![],
                    active_window: None,
                    pointer: None,
                })
            })
        }
        fn apply(&self, id: u64, _: Primitive, _: CancellationToken) -> BoxFuture<'_, Result<Receipt, DesktopError>> {
            Box::pin(async move {
                let now = Instant::now();
                Ok(Receipt { observation_id: id, started_at: now, completed_at: now })
            })
        }
        fn events(&self) -> BoxStream<'static, Result<InputEvent, DesktopError>> {
            Box::pin(futures::stream::pending())
        }
        fn release_all_inputs(&self) -> BoxFuture<'_, Result<(), DesktopError>> {
            Box::pin(async { Ok(()) })
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities { capture: true, ..Default::default() }
        }
    }

    /// An overlay that has to hide itself for every capture.
    #[derive(Default)]
    struct Hiding(PresentationSlot);

    impl Overlay for Hiding {
        fn presentation_slot(&self) -> &PresentationSlot {
            &self.0
        }
        fn present(&self, _: Scene) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }
        fn events(&self) -> BoxStream<'static, Result<OverlayEvent, OverlayError>> {
            Box::pin(futures::stream::pending())
        }
        fn hide_for_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }
        fn restore_after_capture(&self) -> BoxFuture<'_, Result<(), OverlayError>> {
            Box::pin(async { Ok(()) })
        }
        fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
            Some((1.0, CaptureStrategy::Hide))
        }
    }

    #[tokio::test]
    async fn paused_it_captures_nothing_and_running_it_keeps_a_fresh_frame() {
        let screen = Arc::new(Screen::default());
        let stream = CaptureStream::start(screen.clone(), Arc::new(NoopOverlay::new()), CaptureRequest::default());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(screen.captures.load(Ordering::Relaxed), 0);
        assert!(stream.fresh(&CaptureRequest::default(), FRESH).is_none());
        stream.set_active(true);
        let frame = stream.wait_for(Duration::from_secs(2), |_| true).await.unwrap();
        assert!(stream.fresh(&CaptureRequest::default(), FRESH).is_some());
        let other = CaptureRequest { monitor_id: Some("other".into()), ..Default::default() };
        assert!(stream.fresh(&other, FRESH).is_none(), "only frames of the stream's own request");
        // About 8 frames a second.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let taken = screen.captures.load(Ordering::Relaxed);
        assert!((3..=8).contains(&taken), "{taken} captures in ~0.5 s");
        stream.set_active(false);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let paused = screen.captures.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(screen.captures.load(Ordering::Relaxed), paused, "paused means no captures");
        tokio::time::sleep(FRESH).await;
        assert!(stream.fresh(&CaptureRequest::default(), FRESH).is_none(), "an old frame is not fresh");
        assert!(frame.seq >= 1);
    }

    #[tokio::test]
    async fn frames_say_whether_the_screen_changed_since_an_earlier_one() {
        let screen = Arc::new(Screen::default());
        let stream = CaptureStream::start(screen.clone(), Arc::new(NoopOverlay::new()), CaptureRequest::default());
        stream.set_active(true);
        let first = stream.wait_for(Duration::from_secs(2), |_| true).await.unwrap();
        let seq = first.seq;
        let same = stream.wait_for(Duration::from_secs(2), |f| f.seq > seq).await.unwrap();
        assert!(!same.changed_since(seq));
        screen.pixel.store(200, Ordering::Relaxed);
        let after = Instant::now();
        let changed = stream.wait_for(Duration::from_secs(2), |f| f.started >= after).await.unwrap();
        assert!(changed.changed_since(seq));
        assert!(changed.started >= after, "only a frame captured after the change");
    }

    #[tokio::test]
    async fn it_stays_off_where_the_hud_would_hide_for_every_frame() {
        let screen = Arc::new(Screen::default());
        let stream = CaptureStream::start(screen.clone(), Arc::new(Hiding::default()), CaptureRequest::default());
        stream.set_active(true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(screen.captures.load(Ordering::Relaxed), 0);
        assert!(!stream.running());
        stream.set_active(true);
        assert!(!stream.running(), "it stays off");
    }

    /// Measurement on the real desktop (read-only: it only captures). Run with
    /// `cargo test --release --lib capture_stream_real_desktop -- --ignored --nocapture`.
    #[cfg(target_os = "macos")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "captures the real screen; needs Screen Recording permission"]
    async fn capture_stream_real_desktop_timing() {
        unsafe extern "C" {
            fn getrusage(who: i32, usage: *mut [i64; 18]) -> i32;
        }
        fn cpu() -> Duration {
            let mut usage = [0i64; 18];
            unsafe { getrusage(0, &mut usage) };
            let time = |sec: i64, usec: i64| Duration::from_secs(sec as u64) + Duration::from_micros((usec & 0xffff_ffff) as u64);
            time(usage[0], usage[1]) + time(usage[2], usage[3])
        }
        fn stats(mut samples: Vec<Duration>) -> String {
            samples.sort();
            let mean = samples.iter().sum::<Duration>() / samples.len() as u32;
            format!("p50 {:?} mean {:?} max {:?} (n={})", samples[samples.len() / 2], mean, samples.last().unwrap(), samples.len())
        }
        let desktop: Arc<dyn DesktopBackend> = Arc::new(crate::desktop::macos::MacDesktop::new().unwrap());
        let request = CaptureRequest::default();
        // On demand, as every step captures today.
        let mut on_demand = Vec::new();
        for _ in 0..15 {
            let started = Instant::now();
            desktop.observe(request.clone()).await.unwrap();
            on_demand.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        eprintln!("MEASURE capture on demand: {}", stats(on_demand.clone()));
        let stream = CaptureStream::start(desktop.clone(), Arc::new(NoopOverlay::new()), request.clone());
        // Paused (no task, no speech): CPU and captures.
        let (cpu0, wall0) = (cpu(), Instant::now());
        tokio::time::sleep(Duration::from_secs(5)).await;
        let idle = cpu() - cpu0;
        eprintln!(
            "MEASURE capture stream paused: {} captures, CPU {:?} in {:?} ({:.2}% of one core)",
            stream.captures.load(Ordering::Relaxed),
            idle,
            wall0.elapsed(),
            100.0 * idle.as_secs_f64() / wall0.elapsed().as_secs_f64()
        );
        // Running at 8 fps.
        stream.set_active(true);
        let (cpu0, wall0, n0, busy0) = (cpu(), Instant::now(), stream.captures.load(Ordering::Relaxed), stream.busy_us.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_secs(5)).await;
        let used = cpu() - cpu0;
        let frames = stream.captures.load(Ordering::Relaxed) - n0;
        let busy = stream.busy_us.load(Ordering::Relaxed) - busy0;
        eprintln!(
            "MEASURE capture stream running: {frames} frames in {:?} ({:.1} fps), {:.1} ms per frame, CPU {:?} ({:.1}% of one core)",
            wall0.elapsed(),
            frames as f64 / wall0.elapsed().as_secs_f64(),
            busy as f64 / 1000.0 / frames.max(1) as f64,
            used,
            100.0 * used.as_secs_f64() / wall0.elapsed().as_secs_f64()
        );
        // "The screen now": a fresh stream frame versus a capture.
        let mut now_stream = Vec::new();
        let mut misses = 0;
        for i in 0..20u64 {
            tokio::time::sleep(Duration::from_millis(37 * (i % 5) + 60)).await;
            let started = Instant::now();
            match stream.fresh(&request, FRESH) {
                Some(_) => now_stream.push(started.elapsed()),
                None => {
                    misses += 1;
                    desktop.observe(request.clone()).await.unwrap();
                    now_stream.push(started.elapsed());
                }
            }
        }
        eprintln!("MEASURE screen-now with stream: {} ({misses} of 20 fell back to a capture)", stats(now_stream));
        // The first frame captured after an action (settling's first frame).
        let mut after_stream = Vec::new();
        let mut after_burst = Vec::new();
        for i in 0..10u64 {
            tokio::time::sleep(Duration::from_millis(41 * (i % 4) + 30)).await;
            let started = Instant::now();
            stream.wait_for(Duration::from_secs(2), |f| f.started >= started).await.unwrap();
            after_stream.push(started.elapsed());
            tokio::time::sleep(Duration::from_millis(41 * (i % 4) + 30)).await;
            let started = Instant::now();
            stream.burst(Duration::from_millis(300));
            stream.wait_for(Duration::from_secs(2), |f| f.started >= started).await.unwrap();
            after_burst.push(started.elapsed());
            stream.burst(Duration::ZERO);
        }
        eprintln!("MEASURE frame-after-action: stream at 8 fps {}; stream in burst {}; capture on demand {}", stats(after_stream), stats(after_burst), stats(on_demand));
        stream.set_active(false);
    }
}
