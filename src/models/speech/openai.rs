//! Transcriptions take a file, not an unbounded microphone stream. End a WAV
//! on trailing silence or at the segment limit, and flush the final partial WAV.
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::StreamExt;
use uuid::Uuid;

use super::{Ctx, Input, ModelError, Output, Pcm, ProfileConfig, Speech, SpeechEvent};
use crate::models::brain::transport::{Events, Transport, invalid_response, output};
use crate::models::exchange::{
    bounded::{BoundedWire, Reports},
    usage::Billing,
};

const RATE: usize = 16_000;
const BLOCK: usize = RATE / 50;
const PRE_ROLL: usize = 4 * BLOCK; // 80 ms, including the first loud block
const MIN_FLOOR: f32 = 160.0;
const MAX_FLOOR: f32 = 512.0;
const MAX_SAMPLES: usize = RATE * 30;
const SILENCE: usize = RATE * 2 / 5;
// Local patch: live (controlled) capture in a room that is not quiet. The
// 512 cap above still bounds the unconfirmed cold-start peaks and the whole
// floor of file (uncontrolled) capture; a live floor can follow a loud room.
const MAX_AMBIENT: f32 = 12_000.0;
// Above a floor of ~670 (onset) or ~750 (voice), a fixed ratio would demand
// shouting. There, speech must add this much RMS power over the background
// and lift the level at least +3 dB (onset) or +2 dB (voice) above it.
const ONSET_EXCESS: f32 = 2_000.0;
const VOICE_EXCESS: f32 = 1_500.0;
const SUSTAIN_EXCESS: f32 = 1_000.0;
// Within +2 dB of the floor: no evidence of a voice.
const NEAR_NOISE: f32 = 1.25;
// A speculative upload waits this much longer than the longest pause so far.
const EARLY_MARGIN: usize = 3 * BLOCK;
// A run shorter than this (a knock, a click) does not restart a live pause.
const HOLD: usize = 3 * BLOCK;
// Least voiced audio a live clip needs before it is sent at all.
const SEND_MIN: usize = RATE / 5;
// ln(3 / 1.25): what one block at the classic 3x onset level contributes.
const SOFT_STEP: f32 = 0.875_468_7;
// In-utterance noise: the quietest 100 ms of the last 1.5 s (minimum
// statistics). Before 1.5 s of history, the idle floor stands in.
const NOISE_SPAN: usize = RATE * 3 / 2;
const NOISE_SMOOTH: usize = 5;
// No pause within 10 s: commit what was heard (never drop it) and relearn.
const HARD_BOUND: usize = RATE * 10;
// Pre-roll kept ahead of a live turn.
const LIVE_PRE_ROLL: usize = RATE;
// A live floor this loud (about a voice at the laptop) stops gating onset.
const CHUNKED_FLOOR: f32 = 4_000.0;
// At most this much audio per utterance goes out as speculative uploads.
const SPECULATIVE_BUDGET: usize = RATE * 6;
// Local patch: transcript-stability endpointing (see `Room`, `Rolling`).
const ROLL_AFTER: usize = RATE * 6 / 5;
const ROLL_EVERY: usize = RATE * 4 / 5;
const ROLL_LATE: usize = RATE * 3;
const ROLL_MAX: usize = 12;
const ROOM_MEMORY: usize = RATE * 30;
const ROLL_APART: usize = RATE * 4 / 5;
const ROLL_IDLE: usize = 3;
const FRESH_GAP: usize = RATE / 2;
// Speech level: within this factor (about 10 dB) of the turn's loudest block.
const SPEECH_DROP: f32 = 3.0;
const SPEECH_OVER_NOISE: f32 = 2.5;
// Agreement counts only once speech-level sound has stopped this long.
const ROLL_SETTLE: usize = RATE * 7 / 10;
// Whisper's own confidence (verbose_json), checked for transcripts of up to
// SHORT_WORDS words. Measured on 586 clips from the room microphone (the
// voice battery over room noise, hum, babble and music): every battery
// command, partial or whole, had an average log-probability of -0.53 or
// more; 186 of 353 noise guesses were under -0.6. Rules dropped after the
// same measurements: the first word's probability (it rejected a real
// command over babble, and half the babble), and a duration check of voiced
// sound per word (music under a command counts as voice and rejected it).
const LOGPROB_FLOOR: f64 = -0.6;
const SHORT_WORDS: usize = 4;
// A short transcript skips the confidence re-check when the background is
// under QUIET_ROOM (RMS) and the clip's loudest 20 ms is QUIET_VOICE times
// that. Every clip Whisper guessed words for in the room-microphone dump had
// a background of 212 or more (352 of 352), so that room keeps the check; in
// a silent room, generated knocks and shuffles peaked at 9x the background
// or less and spoken commands at 25x or more.
const QUIET_ROOM: f32 = 200.0;
const QUIET_VOICE: f32 = 12.0;
// A live turn whose sound near its loudest (within SPEECH_DROP) stopped this
// long beyond the pause it needs is over, even while the room's own bumps
// keep restarting that pause (they held turns open until the 10 s bound).
// 0.7 s split a generated sentence whose soft words stay ~10 dB under its
// loudest; rolling such turns instead made noisy-room commands ~1 s later.
const STALL: usize = RATE * 2;
// A rolling turn that did not open after idle room and ends on the words of
// a final sent this recently is the room heard the same way again.
const ECHO_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
const HEARD_CAP: usize = 32;
const HEARD_TTL: std::time::Duration = std::time::Duration::from_secs(60);

fn onset_threshold(floor: f32) -> f32 {
    (3.0 * floor).min((1.4 * floor).max(floor.hypot(ONSET_EXCESS)))
}

fn voice_threshold(noise: f32) -> f32 {
    (2.0 * noise).min((1.25 * noise).max(noise.hypot(VOICE_EXCESS)))
}

// Local patch: hysteresis. Once a live turn is open, a block holds it open
// at +4 dB over the background (+2.3 dB, or 1,000 RMS of added power, in a
// loud room), so the soft words of a sentence spoken from across the desk
// do not end it at 2x. Starting a turn and sending a clip still need 2x.
fn sustain_threshold(noise: f32) -> f32 {
    (1.6 * noise).min((1.3 * noise).max(noise.hypot(SUSTAIN_EXCESS)))
}

fn stream_rejected(message: &str) -> bool {
    let status = message
        .split_once(" (")
        .map_or(message, |(status, _)| status);
    matches!(status, "HTTP 400" | "HTTP 422" | "HTTP 501")
}

#[derive(Clone)]
pub(super) struct Transcriber {
    billing: Billing,
    local: bool,
    transport: Transport,
    model: String,
    streaming: Arc<AtomicBool>,
    // Local patch: short transcripts the server's own confidence rejected
    // (see `SHORT_WORDS`); the listener remembers them as background.
    doubted: Arc<std::sync::Mutex<Vec<String>>>,
    // Local patch: the background level the capture side last measured (f32
    // bits); below QUIET_ROOM the confidence re-check is skipped.
    room: Arc<std::sync::atomic::AtomicU32>,
    // Local patch: FOUNTAINDIVE_DUMP_AUDIO=<dir> keeps every clip sent.
    dump: Option<Arc<std::path::Path>>,
}

impl Transcriber {
    pub fn new(
        profile: &ProfileConfig,
        key: Option<&str>,
        billing: Billing,
    ) -> Result<Self, ModelError> {
        let endpoint = profile.endpoint_url()?;
        let transport = Transport::new(endpoint, key, "authorization")?;
        if transport.websocket() {
            return Err(ModelError::Config(
                "Transcription requires an HTTP endpoint".into(),
            ));
        }
        let model = profile
            .model_id()
            .ok_or_else(|| ModelError::Config("Transcription requires a model".into()))?;
        Ok(Self {
            billing,
            local: url::Url::parse(endpoint)
                .ok()
                .is_some_and(|url| match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain("localhost")) => true,
                    _ => false,
                }),
            transport,
            // Local patch: Whisper models (local or hosted) answer in one piece.
            streaming: Arc::new(AtomicBool::new(!model.contains("whisper"))),
            doubted: Arc::default(),
            // Unknown (a file, not the microphone): never counts as quiet.
            room: Arc::new(std::sync::atomic::AtomicU32::new(f32::INFINITY.to_bits())),
            model,
            dump: std::env::var_os("FOUNTAINDIVE_DUMP_AUDIO")
                .filter(|dir| !dir.is_empty())
                .map(|dir| Arc::from(std::path::Path::new(&dir))),
        })
    }

    async fn transcribe(
        &self,
        ctx: &Ctx,
        pcm: &[i16],
        events: &Events<SpeechEvent>,
        kind: &str,
    ) -> Result<(), ModelError> {
        let dumped = self.dump.as_deref().and_then(|dir| dump_clip(dir, kind, pcm));
        // Local patch: a transcription that never answers must not freeze
        // listening; give up after 15 s and keep going.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.transcribe_inner(ctx, pcm, events),
        )
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("transcription timed out; listening continues");
            Err(ModelError::Transport("transcription timed out".into()))
        });
        // A clip with no sidecar was abandoned (a retracted early upload).
        if let Some(stem) = dumped {
            let note = match &result {
                Ok(text) => text.clone(),
                Err(error) => format!("[error] {error}"),
            };
            if let Err(error) = std::fs::write(stem.with_extension("txt"), note) {
                tracing::warn!("could not write the audio dump sidecar: {error}");
            }
        }
        result.map(drop)
    }

    async fn transcribe_inner(
        &self,
        ctx: &Ctx,
        pcm: &[i16],
        events: &Events<SpeechEvent>,
    ) -> Result<String, ModelError> {
        let try_stream = self.streaming.load(Ordering::Relaxed);
        let send = async |stream, verbose| {
            let boundary = Uuid::new_v4().simple().to_string();
            let request = self
                .transport
                .post("/audio/transcriptions")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(multipart(&boundary, &self.model, pcm, stream, verbose));
            BoundedWire::start(ctx, &self.billing, Reports::Cumulative(None), || request)
                .await
                .map_err(|e| e.error)
        };
        let (mut records, retried_without_streaming) = match send(try_stream, false).await {
            Ok(records) => (records, false),
            Err(ModelError::Transport(ref msg)) if try_stream && stream_rejected(msg) => {
                (send(false, false).await?, true)
            }
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        while let Some(record) = records.next().await.map_err(|e| e.error)? {
            match record["type"].as_str() {
                Some("transcript.text.delta") => {
                    text.push_str(record["delta"].as_str().ok_or_else(invalid_response)?);
                    events.emit(SpeechEvent::Partial(text.clone())).await?;
                }
                Some("transcript.text.done") | None => {
                    let mut final_text = spoken_text(&record).ok_or_else(invalid_response)?;
                    if retried_without_streaming {
                        self.streaming.store(false, Ordering::Relaxed);
                    }
                    // Local patch: Whisper's guesses at noise are short
                    // ("Thank you.", "Okay.", "I'm sorry."). A short
                    // transcript is asked again with verbose_json, which
                    // costs ~0.45 s more on the local server, and dropped
                    // if Whisper's own confidence in it is low. The text
                    // kept is the plain one, unchanged.
                    let short = (1..=SHORT_WORDS).contains(&words(&final_text).len());
                    // A voice close to the microphone in a quiet room skips
                    // the check (only a knock or a click could be guessed at
                    // there, and those stay far quieter than a voice).
                    let room = f32::from_bits(self.room.load(Ordering::Relaxed));
                    let peak = pcm.chunks(BLOCK).map(|b| block_level(b).0).fold(0.0, f32::max);
                    let clear = room < QUIET_ROOM && peak >= QUIET_VOICE * room.max(MIN_FLOOR);
                    if short
                        && !clear
                        && self.model.contains("whisper")
                        && record["segments"].is_null()
                        && let Ok(mut checked) = send(false, true).await
                        && let Ok(Some(record)) = checked.next().await.map_err(|e| e.error)
                        && spoken_text(&record).is_some_and(|kept| words(&kept).is_empty())
                    {
                        tracing::debug!("short transcript dropped on Whisper's confidence: {final_text:?}");
                        if let Ok(mut doubted) = self.doubted.lock() {
                            doubted.push(std::mem::take(&mut final_text));
                        }
                    }
                    events.emit(SpeechEvent::Final(final_text.clone())).await?;
                    events.emit(SpeechEvent::SpeechEnded).await?;
                    return Ok(final_text);
                }
                _ => {}
            }
        }
        Err(ModelError::Protocol(
            "Transcription ended without final text".into(),
        ))
    }
}

// Local patch: a reply with segments (verbose_json) drops those Whisper
// itself was unsure of: OpenAI's reference rule (no_speech_prob > 0.6 and
// avg_logprob < -1), or an average log-probability under LOGPROB_FLOOR. A
// reply without segments, or without those fields, keeps `text` as is. This
// server's no_speech_prob is ~1e-9 even for pure noise, so it decides
// nothing here.
fn spoken_text(record: &serde_json::Value) -> Option<String> {
    let text = record["text"].as_str()?;
    let Some(segments) = record["segments"].as_array() else {
        return Some(text.into());
    };
    let silent = |segment: &serde_json::Value| {
        let logprob = segment["avg_logprob"].as_f64();
        (segment["no_speech_prob"].as_f64().is_some_and(|p| p > 0.6)
            && logprob.is_some_and(|p| p < -1.0))
            || logprob.is_some_and(|p| p < LOGPROB_FLOOR)
    };
    if !segments.iter().any(silent) {
        return Some(text.into());
    }
    Some(
        segments
            .iter()
            .filter(|segment| !silent(segment))
            .filter_map(|segment| segment["text"].as_str())
            .collect::<String>(),
    )
}

// Local patch: FOUNTAINDIVE_DUMP_AUDIO debugging aid. Writes the clip as a
// 16 kHz mono WAV named <unix ms>-<kind>-<duration ms>ms.wav and returns
// its path, so the caller can add the transcript beside it.
fn dump_clip(dir: &std::path::Path, kind: &str, pcm: &[i16]) -> Option<std::path::PathBuf> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |t| t.as_millis());
    let path = dir.join(format!("{now}-{kind}-{}ms.wav", pcm.len() * 1000 / RATE));
    let written = std::fs::create_dir_all(dir).and_then(|()| std::fs::write(&path, wav(pcm)));
    match written {
        Ok(()) => Some(path),
        Err(error) => {
            tracing::warn!("could not dump audio to {}: {error}", dir.display());
            None
        }
    }
}

// Zero padding can share a block with a short clip. Keep it in the WAV
// and count the trailing samples toward the pause without diluting the RMS.
fn block_level(block: &[i16]) -> (f32, usize) {
    let Some(last) = block.iter().rposition(|&s| s != 0) else {
        return (0.0, block.len());
    };
    let first = block.iter().take_while(|&&s| s == 0).count();
    let signal = &block[first..=last];
    let energy: i64 = signal.iter().map(|&s| i64::from(s).pow(2)).sum();
    let rms = (energy as f32 / signal.len() as f32).sqrt();
    (rms, block.len() - last - 1)
}

struct VoiceGate {
    floor: f32,
    pre_roll: VecDeque<i16>,
    controlled: bool,
    pending_samples: usize,
    in_speech: bool,
    quiet: usize,
    samples: Vec<i16>,
    // Local patch: (RMS, length) of each block in `samples`.
    levels: Vec<(f32, usize)>,
    // Local patch: evidence of a soft onset, in log units.
    soft: f32,
}

impl VoiceGate {
    fn new() -> Self {
        Self {
            floor: MIN_FLOOR,
            controlled: false,
            pre_roll: VecDeque::with_capacity(PRE_ROLL),
            pending_samples: 0,
            in_speech: false,
            quiet: 0,
            samples: Vec::new(),
            levels: Vec::new(),
            soft: 0.0,
        }
    }

    // Local patch: the background level for the current utterance. File
    // capture keeps the learned floor. Live capture trusts the utterance's
    // own quietest stretch once it has 1.5 s of history; before that, that
    // stretch may only lower the idle floor, never raise it.
    fn noise(&self) -> f32 {
        if !self.controlled {
            return self.floor;
        }
        let quietest = self.quietest();
        if self.samples.len() >= NOISE_SPAN {
            quietest
        } else {
            quietest.min(self.floor)
        }
    }

    // Minimum statistics: the quietest 100 ms of the last 1.5 s.
    fn quietest(&self) -> f32 {
        let mut span = 0;
        let start = self
            .levels
            .iter()
            .rposition(|&(_, len)| {
                span += len;
                span >= NOISE_SPAN
            })
            .unwrap_or(0);
        let recent = &self.levels[start..];
        recent
            .windows(NOISE_SMOOTH.min(recent.len()).max(1))
            .map(|w| {
                let (power, len) = w.iter().fold((0.0, 0), |(p, n), &(level, len)| {
                    (p + level * level * len as f32, n + len)
                });
                (power / len.max(1) as f32).sqrt()
            })
            .fold(f32::INFINITY, f32::min)
            .clamp(MIN_FLOOR, MAX_AMBIENT)
    }

    fn voiced(&self, level: f32, noise: f32) -> bool {
        level >= voice_threshold(noise)
    }

    // Whether a block keeps the current turn open (file capture: as before).
    fn sustains(&self, level: f32, noise: f32) -> bool {
        if self.controlled {
            level >= sustain_threshold(noise)
        } else {
            self.voiced(level, noise)
        }
    }

    // Local patch: whether the clip holds at least `minimum` samples, and
    // never less than 200 ms, of energy at the voiced level over its own
    // background, so Whisper is not asked to transcribe a fan, a hum, a
    // knock or the tail of a forced chunk (it answers those with "Thank
    // you.", "so" or a phrase from the prompt).
    fn speechlike(&self, noise: f32, minimum: usize) -> bool {
        self.voiced_samples(noise) >= minimum.max(SEND_MIN)
    }

    // Local patch: how much of the clip is at the voiced level.
    fn voiced_samples(&self, noise: f32) -> usize {
        self.levels
            .iter()
            .filter(|&&(level, _)| self.voiced(level, noise))
            .map(|&(_, len)| len)
            .sum()
    }

    fn push(&mut self, block: &[i16]) {
        self.samples.extend_from_slice(block);
        self.levels.push((block_level(block).0, block.len()));
    }

    // A clip consisting of just one loud block can also be confirmed by
    // digital silence or EOF. A lone spike amid mic noise doesn't qualify.
    fn isolated_burst(&self) -> bool {
        self.pending_samples != 0 && self.pending_samples == self.pre_roll.len()
    }

    fn starts(&mut self, block: &[i16], level: f32) -> bool {
        // Local patch: identical to `3 * floor` up to a floor of ~670. Once
        // the room is as loud as a voice at the laptop, no energy contrast
        // can find that voice: keep capturing and let each bounded chunk
        // prove it holds more than its own background before it is sent.
        let loud = level >= onset_threshold(self.floor)
            || (self.controlled && self.floor >= CHUNKED_FLOOR);
        if (loud && self.pending_samples != 0) || (level == 0.0 && self.isolated_burst()) {
            self.pending_samples = 0;
            self.soft = 0.0;
            return true;
        }
        // Local patch: a live voice can also open a turn with a weaker
        // contrast held longer. Each block more than +2 dB over the floor adds
        // its excess in log units (at most what a 3x block adds); the turn
        // opens at the evidence of two 3x blocks: ~80 ms at 2x, ~140 ms at
        // 1.6x, ~300 ms at 1.4x. A block back near the floor resets it.
        let excess = (level / self.floor).ln() - NEAR_NOISE.ln();
        self.soft = if self.controlled && excess > 0.0 {
            self.soft + excess.min(SOFT_STEP)
        } else {
            0.0
        };
        if self.soft >= 2.0 * SOFT_STEP - 1e-3 {
            self.pending_samples = 0;
            self.soft = 0.0;
            return true;
        }

        self.pending_samples = if loud { block.len() } else { 0 };
        // At startup the onset threshold can be below MAX_FLOOR. Let even
        // an unconfirmed peak in the ambient range inform the next block.
        // Local patch: a live block between +3.5 dB and the onset level may
        // be a voice building up to its first loud syllable. Learning from it
        // would lift the onset level away from that voice; a room that really
        // got louder is learned when it opens a turn and the turn's own
        // background estimate takes over.
        let ambiguous = self.controlled && level > MAX_FLOOR && level > 1.5 * self.floor;
        if (!loud && !ambiguous) || level <= MAX_FLOOR {
            // Adapt upward quickly within the ambient cap so a short warm-up noise
            // raises the noise floor before speech starts, while decaying slowly.
            // Local patch: past the cold-start range, rise only slowly (~1 s),
            // or a floor chasing a swelling voice would outrun its onset.
            let alpha = match level > self.floor {
                true if self.floor >= MAX_FLOOR => 0.02,
                true => 0.40,
                false => 0.05,
            };
            // Local patch: only a non-loud block may lift a live floor past 512.
            let ceiling = if self.controlled && !loud {
                MAX_AMBIENT
            } else {
                MAX_FLOOR.max(self.floor)
            };
            self.floor = (self.floor + alpha * (level - self.floor)).clamp(MIN_FLOOR, ceiling);
        }
        if level == 0.0 && !self.controlled {
            self.pre_roll.clear();
        } else {
            let excess = (self.pre_roll.len() + block.len()).saturating_sub(if self.controlled {
                // Local patch: a soft or distant voice, or one over a loud
                // room, can confirm its onset a word or two late; keep the
                // last second so those first words still reach the clip.
                LIVE_PRE_ROLL
            } else {
                PRE_ROLL
            });
            self.pre_roll.drain(..excess);
            self.pre_roll.extend(block);
        }
        false
    }
}

// Local patch: live segments carry the serial of their utterance, so the
// recognizer side can ignore what is left of one it has already closed.
enum Segment {
    Start,
    Early(u64, Pcm),
    Retract(u64),
    // `true` only when nothing after the last speculative clip rose above
    // the background, so its transcript may stand in. For a rolling turn,
    // where its last voiced block ends: a rolling pass at least that long
    // heard everything said and may stand in too.
    Commit(u64, Pcm, bool, Option<usize>),
    // The open utterance so far, for transcript-stability endpointing.
    Rolling(Snapshot),
}

// Local patch: where the turn's speech-level sound last ended. A block is at
// speech level if it is voiced, within SPEECH_DROP of the loudest voiced
// block of the turn, and SPEECH_OVER_NOISE above the lowest background seen
// in the turn (continuous speech lifts the running estimate itself); music
// under a voice at the laptop falls short of one or the other. It counts
// once its run held the turn (a knock does not).
#[derive(Default)]
struct SpeechLevel {
    peak: f32,
    floor: Option<f32>,
    candidate: usize,
    end: usize,
    // As `candidate`/`end`, for blocks within SPEECH_DROP of the peak alone
    // (a quiet voice need not clear SPEECH_OVER_NOISE); see STALL.
    near: usize,
    near_end: usize,
}

impl SpeechLevel {
    fn block(&mut self, level: f32, noise: f32, at: usize) {
        self.peak = self.peak.max(level);
        let floor = self.floor.unwrap_or(noise);
        if level * SPEECH_DROP >= self.peak {
            self.near = at;
            if level >= SPEECH_OVER_NOISE * floor {
                self.candidate = at;
            }
        }
    }

    fn confirm(&mut self) {
        self.end = self.candidate;
        self.near_end = self.near;
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

// Local patch: when a live turn is also endpointed by transcript stability.
// A turn rolls once the room has shown it can hide a pause: the turn ran
// ROLL_LATE without one, two of its pauses (each long enough for an early
// upload, which grows with the longest pause so far) were broken, or a turn
// had to be cut at the hard bound. A
// rolling turn makes the room "noisy" for ROOM_MEMORY, so the next turn rolls
// from ROLL_AFTER. A quiet room never meets these and keeps the acoustic
// path alone.
#[derive(Default)]
struct Room {
    serial: u64,
    // Samples heard since capture began, and at this turn's onset.
    clock: usize,
    opened: usize,
    // Where the last turn ended, and whether this one opened after at least
    // FRESH_GAP of idle room: a voice starting, not music that never stops.
    ended: usize,
    fresh: bool,
    noisy_until: usize,
    rolling: bool,
    paused_once: bool,
    breaks: usize,
    pause_rolled: bool,
    last_roll: usize,
    rolls: usize,
}

impl Room {
    fn open(&mut self) {
        *self = Self {
            serial: self.serial + 1,
            clock: self.clock,
            opened: self.clock,
            ended: self.ended,
            fresh: self.clock >= self.ended + FRESH_GAP,
            noisy_until: self.noisy_until,
            rolling: self.clock < self.noisy_until,
            ..Self::default()
        };
    }

    fn close(&mut self) {
        if self.rolling {
            self.noisy_until = self.clock + ROOM_MEMORY;
        }
        self.rolling = false;
        self.ended = self.clock;
    }

    // A run of sound restarted a pause; `long` if an early upload was due.
    fn broke(&mut self, long: bool) {
        self.breaks += usize::from(long);
    }

    fn observe(&mut self, paused: bool, forced: bool) {
        self.paused_once |= paused;
        let late = self.clock - self.opened >= ROLL_LATE && !self.paused_once;
        if forced || late || self.breaks >= 2 {
            self.rolling = true;
            self.noisy_until = self.clock + ROOM_MEMORY;
        }
    }

    // Whether this turn is past ROLL_AFTER and rolling.
    fn rolls(&self) -> bool {
        self.rolling && self.clock - self.opened >= ROLL_AFTER
    }

    // Whether a rolling snapshot of a `len`-sample turn is due now: every
    // ROLL_EVERY while sound goes on, and once at the start of a pause long
    // enough for an early upload (which a rolling turn sends this way, so
    // that one request, not two, races the pause) if something was said
    // (up to `said`) since the last snapshot.
    fn due(&mut self, len: usize, paused: bool, said: usize) -> bool {
        if !paused {
            self.pause_rolled = false;
        }
        let due = if paused {
            !self.pause_rolled && said > self.last_roll
        } else {
            len >= self.last_roll + ROLL_EVERY
        };
        if !self.rolls() || self.rolls >= ROLL_MAX || !due {
            return false;
        }
        self.pause_rolled |= paused;
        self.last_roll = len;
        self.rolls += 1;
        true
    }
}

// Local patch: a rolling snapshot of an open turn.
struct Snapshot {
    serial: u64,
    pcm: Pcm,
    // Taken at the start of a pause.
    pausing: bool,
    // The turn opened fresh (see `Room`).
    fresh: bool,
    // Samples since the last block at speech level (within SPEECH_DROP of
    // the turn's loudest voiced block): words can still be arriving if this
    // is short, so agreement then proves nothing.
    settled: usize,
}

// Local patch: the recognizer side closes an utterance itself, on a stable
// rolling transcript or as background, once it has judged the audio up to
// `keep_from`. Everything after that starts the next turn at once, so no
// audio falls between two turns.
struct Close {
    serial: u64,
    keep_from: usize,
}

fn segments(
    ctx: Ctx,
    mut pcm: Input<Pcm>,
    policy: Option<super::CapturePolicy>,
    mut close: Option<tokio::sync::mpsc::UnboundedReceiver<Close>>,
    room_level: Option<Arc<std::sync::atomic::AtomicU32>>,
) -> Output<Segment> {
    output(ctx, move |events| async move {
        let mut gate = VoiceGate::new();
        gate.controlled = policy.is_some();
        let (early, silence, minimum, check) = policy.map_or((SILENCE, SILENCE, 0, None), |cfg| {
            (cfg.early, cfg.silence, cfg.minimum, cfg.check)
        });
        let mut block = Vec::with_capacity(BLOCK);
        let mut speculative = false;
        // Local patch: audio already sent speculatively for this utterance.
        let mut spent = 0;
        let mut early_at = 0;
        let mut held = 0;
        // Local patch: the longest pause inside the current live turn. A
        // speculative upload waits until the speaker has paused longer than
        // that (and at least `early`), so the gaps between their words do
        // not each start and abort a transcription.
        let mut longest = 0;
        let mut voiced = 0;
        // Local patch: rolling transcription state (live capture only),
        // whether this turn was snapshotted, and where its last voiced
        // block ends.
        let mut room = Room::default();
        let mut rolled = false;
        let mut voiced_end = 0;
        let mut last_voiced = 0;
        let mut speech = SpeechLevel::default();
        let mut frame = Vec::new().into_iter();
        loop {
            let mut eof = false;
            if let Some(rx) = close.as_mut() {
                while let Ok(done) = rx.try_recv() {
                    if !gate.in_speech || done.serial != room.serial {
                        continue;
                    }
                    let noise = gate.noise();
                    let from = done.keep_from.min(gate.samples.len());
                    let rest = gate.samples.split_off(from);
                    gate.floor = noise;
                    gate.samples.clear();
                    gate.levels.clear();
                    gate.pre_roll.clear();
                    gate.quiet = 0;
                    speculative = false;
                    spent = 0;
                    held = 0;
                    longest = 0;
                    voiced = 0;
                    rolled = false;
                    voiced_end = 0;
                    last_voiced = 0;
                    // The room's background carries over to the next turn.
                    let floor = speech.floor;
                    speech.reset();
                    speech.floor = floor;
                    room.close();
                    // The audio not yet judged is the next turn.
                    room.open();
                    for chunk in rest.chunks(BLOCK) {
                        gate.push(chunk);
                    }
                }
            }
            let early_due = if gate.controlled {
                early.max(longest + EARLY_MARGIN)
            } else {
                early
            };
            while block.len() < BLOCK {
                if let Some(sample) = frame.next() {
                    block.push(sample);
                    if gate.in_speech
                        && [early_due, silence].contains(&(gate.quiet + block.len()))
                        && !gate.sustains(block_level(&block).0, gate.noise())
                    {
                        break;
                    }
                } else if let Some(next) = pcm.next().await {
                    tokio::task::consume_budget().await;
                    frame = next.into_iter();
                } else {
                    eof = true;
                    break;
                }
            }
            let (level, padding) = block_level(&block);
            room.clock += block.len();
            if let Some(shared) = &room_level {
                let background = if gate.in_speech { gate.noise() } else { gate.floor };
                shared.store(background.to_bits(), Ordering::Relaxed);
            }
            if !gate.in_speech {
                let pending = gate.pending_samples;
                if !gate.starts(&block, level) {
                    gate.quiet = padding;
                    block.clear();
                    if !eof {
                        continue;
                    }
                    if !gate.isolated_burst() || minimum > 0 {
                        break;
                    }
                }
                voiced = pending;
                room.open();
                let pre_roll: Vec<i16> = gate.pre_roll.drain(..).collect();
                for chunk in pre_roll.chunks(BLOCK) {
                    gate.push(chunk);
                }
                if voiced >= minimum {
                    events.emit(Segment::Start).await?;
                }
            }
            let noise = gate.noise();
            gate.push(&block);
            let sustained = gate.sustains(level, noise);
            // Only an estimate with its full history counts as the room.
            if gate.samples.len() >= NOISE_SPAN + block.len() {
                speech.floor = Some(speech.floor.map_or(noise, |floor| floor.min(noise)));
            }
            held = if sustained { held + block.len() } else { 0 };
            if sustained && gate.voiced(level, noise) {
                last_voiced = gate.samples.len();
                speech.block(level, noise, gate.samples.len());
                let previous = voiced;
                voiced += block.len() - padding;
                if previous < minimum && voiced >= minimum {
                    events.emit(Segment::Start).await?;
                }
            }
            // Local patch: a knock or a click (under 60 ms) inside a live
            // pause does not restart it; a syllable lasts longer than that.
            if !sustained || (gate.controlled && held < HOLD) {
                gate.quiet += block.len();
            } else {
                // The resumed run's first blocks were counted as pause.
                let gap = gate.quiet.saturating_sub(held.saturating_sub(block.len()));
                if voiced >= minimum {
                    longest = longest.max(gap);
                }
                // Only a run that holds the turn (not a knock) was said.
                voiced_end = last_voiced;
                speech.confirm();
                room.broke(gap >= early_due);
                gate.quiet = padding;
                if speculative {
                    events.emit(Segment::Retract(room.serial)).await?;
                    speculative = false;
                }
            }
            block.clear();
            let full = gate.samples.len() >= MAX_SAMPLES;
            // Local patch: blocks of a run that is still under HOLD were
            // counted toward the pause; a run in progress (perhaps the next
            // word) neither completes a pause nor starts an upload.
            let paused = gate.quiet.saturating_sub(held);
            // Local patch: speech stopped long ago and only the room's bumps
            // are holding the pause open (see STALL). A rolling turn ends on
            // its transcript instead (over music, a voice stops counting as
            // sustained, so its loudest sound is no guide).
            let stalled = gate.controlled
                && !room.rolls()
                && speech.near_end > 0
                && gate.samples.len() >= speech.near_end + silence + STALL;
            let pause = (paused >= silence || stalled) && check.is_none_or(|test| test(&gate.samples));
            // Local patch: a live utterance with no pause in HARD_BOUND is
            // committed rather than dropped, so a loud room degrades to
            // chunked transcription instead of going deaf. A file still
            // rolls over at the WAV limit, and EOF still authorizes nothing.
            let forced = gate.controlled && !pause && gate.samples.len() >= HARD_BOUND;
            gate.in_speech = !pause && !forced;
            room.observe(paused >= early_due, forced);
            if eof || full || pause || forced {
                let noise = gate.noise();
                if gate.controlled && (pause || forced) {
                    let keep = gate.quiet.min(RATE / 10).min(gate.samples.len());
                    gate.pre_roll
                        .extend(&gate.samples[gate.samples.len() - keep..]);
                    // Local patch: the background this utterance settled on
                    // becomes the idle floor, so the same steady noise does
                    // not reopen a turn the moment this one closes.
                    gate.floor = noise;
                }
                if (!gate.controlled || pause || forced)
                    && gate.samples.len() > gate.quiet
                    && voiced >= minimum
                    && (!gate.controlled || gate.speechlike(noise, minimum))
                {
                    // Local patch: the speculative transcript stands in only
                    // if nothing after its clip reached the level that holds
                    // a turn open (a click too short to restart the pause
                    // still counts): otherwise transcribe the whole clip.
                    let quiet_since = |at: usize| {
                        gate.levels[at..]
                            .iter()
                            .all(|&(level, _)| !gate.sustains(level, noise))
                    };
                    let reuse = speculative && quiet_since(early_at);
                    let rolled = rolled.then_some(voiced_end);
                    events
                        .emit(Segment::Commit(
                            room.serial,
                            std::mem::take(&mut gate.samples),
                            reuse,
                            rolled,
                        ))
                        .await?;
                } else if speculative {
                    events.emit(Segment::Retract(room.serial)).await?;
                }
                gate.samples.clear();
                gate.levels.clear();
                speculative = false;
                spent = 0;
                held = 0;
                longest = 0;
                rolled = false;
                voiced_end = 0;
                last_voiced = 0;
                speech.reset();
                room.close();
            } else if !speculative
                && !(close.is_some() && room.rolls())
                && paused >= early_due
                && voiced >= minimum
                && gate.samples.len() > gate.quiet
                // Local patch: each abandoned speculative upload costs the
                // recognizer the whole clip; cap that cost per utterance.
                && (!gate.controlled
                    || (spent + gate.samples.len() <= SPECULATIVE_BUDGET
                        && gate.speechlike(gate.noise(), minimum)))
            {
                speculative = true;
                early_at = gate.levels.len();
                spent += gate.samples.len();
                events
                    .emit(Segment::Early(room.serial, gate.samples.clone()))
                    .await?;
            }
            let pausing = paused >= early_due;
            if gate.in_speech
                && close.is_some()
                && !speculative
                && room.due(gate.samples.len(), pausing, voiced_end)
            {
                rolled = true;
                let snapshot = Snapshot {
                    serial: room.serial,
                    pcm: gate.samples.clone(),
                    pausing,
                    fresh: room.fresh,
                    settled: gate.samples.len() - speech.end.min(gate.samples.len()),
                };
                events.emit(Segment::Rolling(snapshot)).await?;
            }
            if eof {
                break;
            }
        }
        Ok(())
    })
}

// Keep the microphone draining even while a committed upload or a Decider
// is pending. Bound the queue by utterance events, not by tiny PCM packets.
fn continuous(mut segments: Output<Segment>) -> Output<Segment> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                next = segments.next() => {
                    let Some(event) = next else { break };
                    if tx.send(event).await.is_err() { break; }
                }
            }
        }
    });
    futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).boxed()
}

impl Speech for Transcriber {
    fn open(&self, ctx: Ctx, pcm: Input<Pcm>) -> Output<SpeechEvent> {
        let mut policy = super::POLICY.try_with(|slot| slot.take()).ok().flatten();
        let pcm = match policy.as_mut().and_then(|p| p.local_only.take()) {
            Some(local) if self.local => local,
            Some(_) => {
                return futures::stream::once(async {
                    Err(ModelError::Config(
                        "Wake words require local transcription".into(),
                    ))
                })
                .boxed();
            }
            None => pcm,
        };
        let controlled = policy.is_some();
        let (closer, closes) = tokio::sync::mpsc::unbounded_channel();
        let room_level = Arc::new(std::sync::atomic::AtomicU32::new(f32::INFINITY.to_bits()));
        let chunks = segments(
            ctx.clone(),
            pcm,
            policy,
            controlled.then_some(closes),
            controlled.then(|| room_level.clone()),
        );
        let mut chunks = if controlled {
            continuous(chunks)
        } else {
            chunks
        };
        let mut client = self.clone();
        if controlled {
            client.room = room_level;
        }
        output(ctx.clone(), move |events| async move {
            let request = |samples: Pcm, kind: &'static str| {
                let client = client.clone();
                let request_ctx = ctx.clone();
                output(ctx.clone(), move |events| async move {
                    client.transcribe(&request_ctx, &samples, &events, kind).await
                })
            };
            // Each speculative stream owns one revision. Dropping it cancels
            // the HTTP request and discards its buffered deltas together.
            let mut active: Option<Output<SpeechEvent>> = None;
            let mut text: Option<String> = None;
            // Local patch: transcript-stability endpointing. At most one
            // recognizer request is in flight: a rolling pass, or an early
            // or committed clip (which cancel a rolling pass). A snapshot
            // that arrives while a pass runs waits; a newer one replaces it.
            let mut roll: Option<(u64, usize, Output<SpeechEvent>)> = None;
            let mut waiting: Option<Snapshot> = None;
            // How long the pass out now had been quiet, and how much voice.
            let mut roll_settled = 0;
            // Whether the pass out now was taken at a pause.
            let mut roll_paused = false;
            let mut judge = Rolling::default();
            // The last rolling answer: serial, snapshot length, text.
            let mut answered: Option<(u64, usize, String)> = None;
            let mut memory = Heard::default();
            // Local patch: the words of the last final and when it went out.
            let mut last_final: Option<(Vec<String>, std::time::Instant)> = None;
            let repeats = |done: &str, last: &Option<(Vec<String>, std::time::Instant)>| {
                last.as_ref()
                    .is_some_and(|(said, at)| at.elapsed() < ECHO_WINDOW && *said == words(done))
            };
            let mut closed = 0;
            loop {
                // Local patch: short texts Whisper itself doubted are guesses
                // at background; the same words again are dropped.
                let doubted: Vec<Vec<String>> = client
                    .doubted
                    .lock()
                    .map(|mut d| d.drain(..).map(|t| words(&t)).collect())
                    .unwrap_or_default();
                memory.learn(doubted.iter());
                if roll.is_none() && active.is_none()
                    && let Some(next) = waiting.take()
                    && next.serial > closed
                {
                    roll_paused = next.pausing;
                    roll_settled = next.settled;
                    roll = Some((next.serial, next.pcm.len(), request(next.pcm, "rolling")));
                }
                tokio::select! {
                    biased;
                    chunk = chunks.next() => match chunk.transpose()? {
                        None => return Ok(()),
                        Some(Segment::Start) => events.emit(SpeechEvent::SpeechStarted).await?,
                        Some(Segment::Early(serial, _) | Segment::Retract(serial) | Segment::Commit(serial, ..) | Segment::Rolling(Snapshot { serial, .. })) if serial <= closed => {}
                        Some(Segment::Rolling(snapshot)) => {
                            let (serial, pausing) = (snapshot.serial, snapshot.pausing);
                            if judge.serial != serial {
                                judge = Rolling { serial, fresh: snapshot.fresh, ..Rolling::default() };
                            }
                            if active.is_none() {
                                // A snapshot at a pause is only taken when
                                // something was said since the last one, so
                                // it replaces a pass that missed those words
                                // (not one taken at an earlier pause, or a
                                // room whose pauses keep breaking would never
                                // let a pass finish).
                                if pausing && !roll_paused {
                                    roll = None;
                                }
                                waiting = Some(snapshot);
                            }
                        }
                        Some(Segment::Early(_, samples)) => {
                            roll = None;
                            waiting = None;
                            active = Some(request(samples, "early"));
                        }
                        Some(Segment::Retract(_)) => {
                            active = None;
                            text = None;
                            events.emit(SpeechEvent::Partial(String::new())).await?;
                        }
                        Some(Segment::Commit(serial, samples, reuse, rolled)) => {
                            // Local patch: a rolling pass over everything the
                            // turn said stands in like an early one; one still
                            // running is awaited rather than sent again.
                            let mut pass = None;
                            if !reuse && let Some(len) = rolled {
                                if let Some((_, _, done)) = answered.take().filter(|a| a.0 == serial && a.1 >= len) {
                                    text = Some(done);
                                    active = None;
                                } else if roll.as_ref().is_some_and(|r| r.0 == serial && r.1 >= len) {
                                    pass = roll.take().map(|r| r.2);
                                }
                            }
                            let rolled_in = text.is_some() || pass.is_some();
                            roll = None;
                            waiting = None;
                            // A rolling turn judged background is dropped and
                            // its guesses remembered. One that sounded like a
                            // voice keeps what it showed: if its final comes
                            // back empty or as a known guess, the last text it
                            // showed is the final instead (a turn that showed
                            // words never ends in silence). A fresh turn is
                            // not held to guesses remembered from music.
                            let judged = judge.serial == serial && !judge.passes.is_empty();
                            // Background: the turn's passes never heard words
                            // that survived the checks. A transcript that did
                            // survive them is not overruled here.
                            let background = judged && judge.passes.iter().all(|p| !p.heard);
                            if background {
                                tracing::debug!("speech turn heard as background; no final");
                                memory.learn(judge.passes.iter().map(|p| &p.words));
                            }
                            let fallback = (judged && !background)
                                .then(|| judge.shown_text.clone())
                                .flatten();
                            // A rolling turn that did not open after idle room
                            // and ends on the very words of the last final is
                            // Whisper giving the room the same answer again.
                            let echo = judged && !judge.fresh;
                            let fallback = fallback.filter(|shown| !(echo && repeats(shown, &last_final)));
                            let heard = |done: &str, memory: &mut Heard, last: &Option<(Vec<String>, std::time::Instant)>| {
                                let again = echo && repeats(done, last);
                                if again {
                                    memory.learn(std::iter::once(&words(done)));
                                }
                                admit(done, background, true, controlled, memory) && !again
                            };
                            judge = Rolling::default();
                            // Local patch: a transcript of a prefix never
                            // stands in for a clip that grew past it.
                            if !reuse && !rolled_in {
                                active = None;
                                text = None;
                            }
                            if reuse && let Some(dir) = client.dump.as_deref() {
                                // The speculative clip's file and sidecar
                                // hold what was transcribed for this one.
                                dump_clip(dir, "commit-reused", &samples);
                            }
                            if let Some(done) = text.take() {
                                match (heard(&done, &mut memory, &last_final), fallback) {
                                    (true, _) => {
                                        last_final = Some((words(&done), std::time::Instant::now()));
                                        events.emit(SpeechEvent::Final(done)).await?;
                                        events.emit(SpeechEvent::SpeechEnded).await?;
                                    }
                                    (false, Some(shown)) => {
                                        last_final = Some((words(&shown), std::time::Instant::now()));
                                        events.emit(SpeechEvent::Final(shown)).await?;
                                        events.emit(SpeechEvent::SpeechEnded).await?;
                                    }
                                    (false, None) => {
                                        events.emit(SpeechEvent::Partial(String::new())).await?;
                                    }
                                }
                            } else {
                                let mut committed = pass
                                    .or_else(|| active.take())
                                    .unwrap_or_else(|| request(samples, "commit"));
                                let mut dropped = false;
                                let mut ended = false;
                                while let Some(event) = committed.next().await {
                                    match event? {
                                        SpeechEvent::Final(done) if !heard(&done, &mut memory, &last_final) => {
                                            dropped = true;
                                            if let Some(shown) = fallback.clone() {
                                                ended = true;
                                                last_final = Some((words(&shown), std::time::Instant::now()));
                                                events.emit(SpeechEvent::Final(shown)).await?;
                                                events.emit(SpeechEvent::SpeechEnded).await?;
                                            } else {
                                                events.emit(SpeechEvent::Partial(String::new())).await?;
                                            }
                                        }
                                        SpeechEvent::SpeechEnded if dropped => {}
                                        SpeechEvent::Final(done) => {
                                            last_final = Some((words(&done), std::time::Instant::now()));
                                            events.emit(SpeechEvent::Final(done)).await?;
                                        }
                                        SpeechEvent::SpeechEnded => {
                                            ended = true;
                                            events.emit(SpeechEvent::SpeechEnded).await?;
                                        }
                                        event => events.emit(event).await?,
                                    }
                                }
                                // A failed request after shown words still
                                // ends the turn with what was shown.
                                if !ended && !dropped && let Some(shown) = fallback {
                                    last_final = Some((words(&shown), std::time::Instant::now()));
                                    events.emit(SpeechEvent::Final(shown)).await?;
                                    events.emit(SpeechEvent::SpeechEnded).await?;
                                } else if !ended && !dropped && judged {
                                    events.emit(SpeechEvent::Partial(String::new())).await?;
                                }
                            }
                        }
                    },
                    result = async { active.as_mut().unwrap().next().await }, if active.is_some() => match result {
                        Some(Ok(SpeechEvent::Final(done))) => {
                            active = None;
                            if !(controlled && memory.knows(&done)) {
                                events.emit(SpeechEvent::Partial(done.clone())).await?;
                            }
                            text = Some(done);
                        }
                        Some(Ok(partial)) => events.emit(partial).await?,
                        // Retry a failed speculative upload only at commit.
                        Some(Err(_)) | None => active = None,
                    },
                    result = async { roll.as_mut().unwrap().2.next().await }, if roll.is_some() => {
                        let done = match result {
                            Some(Ok(SpeechEvent::Final(done))) => done,
                            // Streamed deltas of a rolling pass are not shown.
                            Some(Ok(_)) => continue,
                            Some(Err(_)) | None => {
                                roll = None;
                                continue;
                            }
                        };
                        let (serial, len, _) = roll.take().unwrap();
                        answered = Some((serial, len, done.clone()));
                        if judge.serial != serial {
                            judge = Rolling { serial, ..Rolling::default() };
                        }
                        let known = memory.knows(&done);
                        match judge.pass(len, words(&done), known, roll_settled) {
                            Verdict::Stable => {
                                closed = serial;
                                waiting = None;
                                active = None;
                                text = None;
                                let _ = closer.send(Close { serial, keep_from: len });
                                if !judge.fresh && repeats(&done, &last_final) {
                                    tracing::debug!("speech turn repeated the last final; dropped");
                                    memory.learn(std::iter::once(&words(&done)));
                                    events.emit(SpeechEvent::Partial(String::new())).await?;
                                } else {
                                    last_final = Some((words(&done), std::time::Instant::now()));
                                    events.emit(SpeechEvent::Final(done)).await?;
                                    events.emit(SpeechEvent::SpeechEnded).await?;
                                }
                                judge = Rolling::default();
                            }
                            Verdict::Reset => {
                                closed = serial;
                                waiting = None;
                                let _ = closer.send(Close { serial, keep_from: len });
                                tracing::debug!("speech turn heard as background; dropped");
                                memory.learn(judge.passes.iter().map(|p| &p.words));
                                if judge.shown {
                                    events.emit(SpeechEvent::Partial(String::new())).await?;
                                }
                                judge = Rolling::default();
                            }
                            Verdict::Show => {
                                judge.shown = true;
                                judge.shown_text = Some(done.clone());
                                events.emit(SpeechEvent::Partial(done)).await?;
                            }
                            Verdict::Quiet => {}
                        }
                    }
                }
            }
        })
    }
}

// Local patch: whether a live final is passed on. Not if it holds no words
// (only sound tags such as "*sad music*"), if its turn was judged background,
// or (unless the turn opened fresh) if it repeats words recently heard as
// background.
fn admit(done: &str, background: bool, remember: bool, controlled: bool, memory: &mut Heard) -> bool {
    if !controlled {
        return true;
    }
    let spoken = words(done);
    if background {
        memory.learn(std::iter::once(&spoken));
        return false;
    }
    !spoken.is_empty() && !(remember && memory.knows(done))
}

// Local patch: the words of a transcript, for comparing rolling passes:
// lower case, punctuation dropped, and Whisper's sound tags ("[Music]",
// "(upbeat music)", "*music*", "♪") removed, since they are not words.
fn words(text: &str) -> Vec<String> {
    let mut plain = String::new();
    let mut depth = 0usize;
    let mut starred = false;
    for c in text.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            '*' => starred = !starred,
            _ if depth > 0 || starred => {}
            c if c.is_alphanumeric() || c == '\'' => plain.extend(c.to_lowercase()),
            _ => plain.push(' '),
        }
    }
    plain
        .split_whitespace()
        .map(|w| w.trim_matches('\'').to_owned())
        .filter(|w| !w.is_empty())
        .collect()
}

struct Pass {
    len: usize,
    words: Vec<String>,
    // Words that count: not empty and not a guess known as background.
    heard: bool,
}

enum Verdict {
    // The text stopped gaining words: commit it now.
    Stable,
    // Background only for long enough: drop the turn and start afresh.
    Reset,
    // Words worth showing while the turn is open.
    Show,
    Quiet,
}

// Local patch: judges the rolling passes of one open turn.
//
// The commit criterion is stability: two passes ROLL_APART or more apart
// whose words agree (one word may be heard differently) end the turn with
// that text once speech-level sound has stopped (`settled`), or after three
// agreeing passes. Whisper's guesses at noise are mostly caught before they
// get here (its own confidence for short texts, too much sound for too few
// words, and a memory of guesses already rejected). What is left is told
// apart by how Whisper guesses at music: different words each pass. A window
// of such unrelated, recurring guesses that never settled on one text, never
// grew and did not open after idle room is dropped after ROLL_IDLE passes.
#[derive(Default)]
struct Rolling {
    serial: u64,
    fresh: bool,
    passes: Vec<Pass>,
    // A later pass extended an earlier one.
    evidence: bool,
    // A pass with words was unrelated to the one before it.
    changed: bool,
    idle: usize,
    // Consecutive passes agreeing with the one before.
    agreeing: usize,
    shown: bool,
    // The last text shown while the turn was open.
    shown_text: Option<String>,
}

impl Rolling {
    fn pass(
        &mut self,
        len: usize,
        words: Vec<String>,
        known: bool,
        settled: usize,
    ) -> Verdict {
        let silent = words.is_empty() || known;
        let extends = |p: &Pass| {
            p.heard && p.words.len() < words.len() && p.words[0] == words[0]
        };
        if !silent && self.passes.iter().any(extends) {
            self.evidence = true;
        }
        let previous = self.passes.last();
        // The same number of words, and past the first word one of them may
        // be heard differently ("Tai" for "Ty", "2+" for "2+2").
        let agrees = previous.is_some_and(|p| {
            let differ = p.words.iter().zip(&words).filter(|(a, b)| a != b).count();
            !silent && p.heard && p.words.len() == words.len() && differ <= usize::from(words.len() > 1)
        });
        let apart = previous.is_some_and(|p| len >= p.len + ROLL_APART);
        // Both passes must have heard the speech end: the newer one ends
        // ROLL_SETTLE after the last speech-level sound, and the older one
        // was taken after it too. Otherwise the second request may simply
        // have gone out before the next words were spoken.
        let settled = settled >= ROLL_SETTLE && previous.is_some_and(|p| p.len + settled >= len);
        let grew = previous.is_some_and(extends);
        // Unrelated words count toward giving up only if this window already
        // produced them: music draws on a few guesses again and again, while
        // the first pass of a voice is new (and words after silence fresh).
        let unrelated = previous.is_some_and(|p| p.heard) && !silent && !(agrees || grew);
        self.changed |= unrelated;
        let repeated = self.passes.iter().any(|p| p.words == words);
        if silent || (unrelated && repeated) {
            self.idle += 1;
        } else if !unrelated {
            self.idle = 0;
        }
        self.agreeing = if agrees { self.agreeing + 1 } else { 0 };
        // Three passes in a row over twice ROLL_APART also settle it, so a
        // room whose sound keeps reaching speech level cannot stall the
        // turn; a recognizer would have to miss words still being spoken
        // twice over for that to cut a sentence.
        let held = self.agreeing >= 2
            && self
                .passes
                .len()
                .checked_sub(2)
                .is_some_and(|older| len >= self.passes[older].len + 2 * ROLL_APART);
        self.passes.push(Pass { len, words, heard: !silent });
        if agrees && apart && (settled || held) && self.speech_like() {
            Verdict::Stable
        } else if self.idle >= ROLL_IDLE && (silent || repeated) && !self.speech_like() {
            Verdict::Reset
        } else if silent {
            Verdict::Quiet
        } else {
            Verdict::Show
        }
    }

    // Whether the turn sounds like a voice rather than background.
    fn speech_like(&self) -> bool {
        let words = self
            .passes
            .iter()
            .rev()
            .find(|p| p.heard)
            .map_or(0, |p| p.words.len());
        words > 0
            && (self.evidence
                || self.fresh
                || !self.changed
                || words >= 3
                || self.agreeing >= 1)
    }
}

// Local patch: word sequences recently heard as background (rolling passes
// of a turn that never grew). A final with the same words is Whisper
// answering music the same way again, and is not passed on.
#[derive(Default)]
struct Heard(VecDeque<(Vec<String>, std::time::Instant)>);

impl Heard {
    fn learn<'a>(&mut self, texts: impl Iterator<Item = &'a Vec<String>>) {
        let now = std::time::Instant::now();
        for words in texts.filter(|w| !w.is_empty()) {
            self.0.retain(|(seen, _)| seen != words);
            self.0.push_back((words.clone(), now));
        }
        while self.0.len() > HEARD_CAP {
            self.0.pop_front();
        }
    }

    fn knows(&mut self, text: &str) -> bool {
        self.0.retain(|(_, at)| at.elapsed() < HEARD_TTL);
        let words = words(text);
        !words.is_empty() && self.0.iter().any(|(seen, _)| *seen == words)
    }
}

// The frozen reqwest feature set omits multipart. Each upload has a fresh
// boundary, a model field, an optional stream field, and a little-endian PCM WAV.
fn multipart(boundary: &str, model: &str, pcm: &[i16], stream: bool, verbose: bool) -> Vec<u8> {
    let field =
        |name: &str| format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"");
    let mut bytes = format!("{}\r\n\r\n{model}\r\n", field("model")).into_bytes();
    if stream {
        bytes.extend(format!("{}\r\n\r\ntrue\r\n", field("stream")).bytes());
    }
    // Local patch: English only (auto-detect heard English as Malay). No
    // prompt: whisper echoes its prompt on noise ("Send it." 47 times, then
    // "Dive." once the prompt was shortened), which invents commands.
    if model.contains("whisper") {
        bytes.extend(format!("{}\r\n\r\nen\r\n", field("language")).bytes());
        // Local patch: per-segment confidence, only when asked for (see
        // `SHORT_WORDS`).
        if verbose {
            bytes.extend(format!("{}\r\n\r\nverbose_json\r\n", field("response_format")).bytes());
        }
    }
    bytes.extend(
        format!(
            "{}; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
            field("file")
        )
        .bytes(),
    );

    bytes.extend(wav(pcm));
    bytes.extend(format!("\r\n--{boundary}--\r\n").bytes());
    bytes
}

fn wav(pcm: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(44 + pcm.len() * 2);
    let size = (pcm.len() * 2) as u32;
    bytes.extend(b"RIFF");
    bytes.extend((36 + size).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes()); // PCM
    bytes.extend(1_u16.to_le_bytes()); // mono
    bytes.extend((RATE as u32).to_le_bytes());
    bytes.extend((RATE as u32 * 2).to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(size.to_le_bytes());
    bytes.extend(pcm.iter().flat_map(|s| s.to_le_bytes()));
    bytes
}

#[cfg(test)]
mod tests {
    use super::stream_rejected;

    #[test]
    fn retry_only_recognized_http_statuses_with_or_without_details() {
        for status in ["HTTP 400", "HTTP 422", "HTTP 501"] {
            assert!(stream_rejected(status));
            assert!(stream_rejected(&format!("{status} (unsupported stream)")));
        }
        for other in [
            "HTTP 4000",
            "HTTP 401",
            "HTTP 503 (HTTP 422)",
            "HTTP request failed",
        ] {
            assert!(!stream_rejected(other));
        }
    }

    // Local patch: segments Whisper itself marks as silent are dropped; the
    // rest of the reply, and replies without segments, pass unchanged.
    #[test]
    fn whisper_silent_segments_are_dropped_from_the_final_text() {
        use super::spoken_text;
        let plain = serde_json::json!({"text": " Open Safari.\n"});
        assert_eq!(spoken_text(&plain).as_deref(), Some(" Open Safari.\n"));
        let segment = |text: &str, no_speech: f64, logprob: f64| {
            serde_json::json!({"text": text, "no_speech_prob": no_speech, "avg_logprob": logprob})
        };
        // Measured on the local server: a spoken "Thank you" over hum, and
        // its guess at room noise from the microphone.
        let words = |probabilities: &[f64]| {
            probabilities
                .iter()
                .map(|p| serde_json::json!({"word": "w", "probability": p}))
                .collect::<Vec<_>>()
        };
        let spoken = serde_json::json!({"text": " Thank you.", "segments": [{
            "text": " Thank you.", "no_speech_prob": 4e-11, "avg_logprob": -0.16,
            "words": words(&[0.85, 0.97, 0.64]),
        }]});
        assert_eq!(spoken_text(&spoken).as_deref(), Some(" Thank you."));
        let noise = serde_json::json!({"text": " Thank you.", "segments": [{
            "text": " Thank you.", "no_speech_prob": 3e-9, "avg_logprob": -0.73,
            "words": words(&[0.06, 1.0, 0.97]),
        }]});
        assert_eq!(spoken_text(&noise).as_deref(), Some(""));
        // A real command over babble whose first word Whisper doubted is kept.
        let tokyo = serde_json::json!({"text": " What time is it in Tokyo, right?", "segments": [{
            "text": " What time is it in Tokyo, right?", "no_speech_prob": 1e-9, "avg_logprob": -0.50,
            "words": words(&[0.12, 0.9, 0.9]),
        }]});
        assert_eq!(spoken_text(&tokyo).as_deref(), Some(" What time is it in Tokyo, right?"));
        let unsure = serde_json::json!({"text": " you", "segments": [segment(" you", 0.0, -0.9)]});
        assert_eq!(spoken_text(&unsure).as_deref(), Some(""));
        let mixed = serde_json::json!({"text": " Open Safari. Bye.", "segments": [
            segment(" Open Safari.", 0.01, -0.1),
            segment(" Bye.", 0.9, -1.4),
        ]});
        assert_eq!(spoken_text(&mixed).as_deref(), Some(" Open Safari."));
        let silent = serde_json::json!({"text": " Bye.", "segments": [segment(" Bye.", 0.7, -1.2)]});
        assert_eq!(spoken_text(&silent).as_deref(), Some(""));
        assert_eq!(spoken_text(&serde_json::json!({"segments": []})), None);
    }

    #[test]
    fn dumped_clips_are_16_khz_mono_wavs_named_by_kind_and_length() {
        let dir = std::env::temp_dir().join(format!("dive-dump-{}", std::process::id()));
        let pcm: Vec<i16> = (0..8_000).map(|i| (i % 300) as i16).collect();
        let path = super::dump_clip(&dir, "early", &pcm).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap().to_owned();
        assert!(name.ends_with("-early-500ms.wav"), "{name}");
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 1);
        assert_eq!(u32::from_le_bytes(bytes[24..28].try_into().unwrap()), 16_000);
        let samples: Vec<i16> = bytes[44..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        assert_eq!(samples, pcm);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // Local patch: transcript-stability endpointing, judged pass by pass.
    #[test]
    fn rolling_words_ignore_case_punctuation_and_sound_tags() {
        use super::words;
        assert_eq!(words(" Hey Ty, what's 2+2?\n"), ["hey", "ty", "what's", "2", "2"]);
        for tag in [" *sad music*\n", "[Music]", " (upbeat music) ", "\u{266a}", " . "] {
            assert!(words(tag).is_empty(), "{tag:?}");
        }
        assert_eq!(words("[Music] Open Safari. *beep*"), ["open", "safari"]);
    }

    #[test]
    fn rolling_commits_stable_speech_and_drops_changing_guesses() {
        use super::{RATE, Rolling, Verdict, words};
        let second = RATE * 4 / 5;
        let judge_in = |fresh: bool, texts: &[&str]| {
            let mut rolling = Rolling {
                fresh,
                ..Rolling::default()
            };
            texts
                .iter()
                .enumerate()
                .map(|(i, text)| match rolling.pass((i + 2) * second, words(text), false, RATE) {
                    Verdict::Stable => "stable",
                    Verdict::Reset => "reset",
                    Verdict::Show => "show",
                    Verdict::Quiet => "quiet",
                })
                .collect::<Vec<_>>()
        };
        let judge = |texts: &[&str]| judge_in(false, texts);
        // Follow-up from a live test: a short command heard in full by the
        // first pass after it ended, in a room still marked noisy. It never
        // grows, and it must still commit.
        assert_eq!(
            judge(&["What's on my screen right now?", "What's on my screen right now?"]),
            ["show", "stable"]
        );
        // After idle room, even two words that agree are a voice.
        assert_eq!(judge_in(true, &["Stop it.", "Stop it."]), ["show", "stable"]);
        // Two passes that agree commit: guesses Whisper doubts or has made
        // before are kept out before they reach the judge (see `SHORT_WORDS`,
        // and `Heard`), not by second-guessing a stable text.
        assert_eq!(judge(&["Thank you.", "Thank you."]), ["show", "stable"]);
        // Grows, then holds; the last word may be rewritten.
        assert_eq!(
            judge(&["Hey,", "Hey Dive, open Safar", "Hey Dive, open Safari."]),
            ["show", "show", "stable"]
        );
        // Still growing: never stable.
        assert_eq!(
            judge(&["Hey", "Hey Dive", "Hey Dive open", "Hey Dive open Safari and"]),
            ["show", "show", "show", "show"]
        );
        // Music: guesses that keep changing and coming back, or tags, end the
        // window.
        assert_eq!(
            judge(&["Thank you.", "Okay.", "Thank you.", "so", "Okay.", "Thank you."]),
            ["show", "show", "show", "show", "show", "reset"]
        );
        // A new phrase after music guesses is not held against the window.
        assert_eq!(
            judge(&["Okay.", "So", "Okay.", "Hey, darling.", "Hey Ty, what's 2", "Hey Ty, what's 2"]),
            ["show", "show", "show", "show", "show", "stable"]
        );
        assert_eq!(judge(&["*music*", "", "[Music]"]), ["quiet", "quiet", "reset"]);
        // A name heard two ways is still the same sentence.
        assert_eq!(
            judge(&["Hey", "Hey Tai, what's 2+2?", "Hey Ty, what's 2+2?"]),
            ["show", "show", "stable"]
        );
        // Words after silent passes are fresh, and then grow.
        assert_eq!(
            judge(&["", "", "Hey", "Hey Dai, what", "Hey Dai, what day?", "Hey Dai what day"]),
            ["quiet", "quiet", "show", "show", "show", "stable"]
        );
    }

    // Local patch: the live (controlled) detector on synthetic 16 kHz PCM.
    mod live_vad {
        use std::{ops::Range, time::Duration};

        use futures::{StreamExt, TryStreamExt, stream};

        use super::super::{BLOCK, HARD_BOUND, PRE_ROLL, RATE, Segment, segments};
        use crate::models::{Ctx, speech::CapturePolicy};

        const SECOND: usize = RATE;

        struct Rng(u64);

        impl Rng {
            fn unit(&mut self) -> f32 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                (self.0 >> 40) as f32 / (1u64 << 24) as f32
            }

            // Irwin-Hall: zero mean, unit variance.
            fn gauss(&mut self) -> f32 {
                ((0..4).map(|_| self.unit()).sum::<f32>() - 2.0) * 3f32.sqrt()
            }
        }

        fn white(rng: &mut Rng, rms: f32, len: usize) -> Vec<f32> {
            (0..len).map(|_| rms * rng.gauss()).collect()
        }

        // Noise whose loudness wanders between `low` and `high` RMS, 4% per block.
        fn wandering(rng: &mut Rng, low: f32, high: f32, len: usize) -> Vec<f32> {
            let mut amplitude = (low * high).sqrt();
            (0..len)
                .map(|i| {
                    if i % BLOCK == 0 {
                        amplitude *= (0.04 * rng.gauss()).exp();
                        if amplitude > high {
                            amplitude = high * high / amplitude;
                        } else if amplitude < low {
                            amplitude = low * low / amplitude;
                        }
                    }
                    amplitude * rng.gauss()
                })
                .collect()
        }

        // Voiced harmonics plus breath, three syllables a second, with the
        // envelope dipping to 40%: block RMS ~2,500-6,000, overall ~4,500.
        fn speech(rng: &mut Rng, len: usize) -> Vec<f32> {
            let raw: Vec<f32> = (0..len)
                .map(|i| {
                    let t = i as f32 / RATE as f32;
                    let tau = std::f32::consts::TAU;
                    let voice = (tau * 150.0 * t).sin()
                        + 0.5 * (tau * 300.0 * t).sin()
                        + 0.3 * (tau * 450.0 * t).sin();
                    let envelope = 0.4 + 0.6 * (std::f32::consts::PI * 3.0 * t).sin().powi(2);
                    envelope * (voice + 0.3 * rng.gauss())
                })
                .collect();
            let rms = (raw.iter().map(|s| s * s).sum::<f32>() / len as f32).sqrt();
            raw.iter().map(|s| s * 4_500.0 / rms).collect()
        }

        // Words of 200-450 ms whose loudness varies by 6 dB (peak block RMS
        // `peak` down to half of it), 100-250 ms gaps between them; the last
        // word trails off. Returns the signal, `len` samples long.
        fn sentence(rng: &mut Rng, peak: f32, len: usize) -> Vec<f32> {
            let tau = std::f32::consts::TAU;
            let mut out = vec![0.0; len];
            let mut at = 0;
            while at < len {
                let word = ((0.20 + 0.25 * rng.unit()) * SECOND as f32) as usize;
                let loud = peak * (0.5 + 0.5 * rng.unit());
                let pitch = 120.0 + 60.0 * rng.unit();
                for i in 0..word.min(len - at) {
                    let t = i as f32 / RATE as f32;
                    let shape = (std::f32::consts::PI * i as f32 / word as f32).sin();
                    let trail = if at + word >= len { 1.0 - i as f32 / word as f32 } else { 1.0 };
                    let voice = (tau * pitch * t).sin() + 0.5 * (tau * 2.0 * pitch * t).sin();
                    out[at + i] = loud * 1.2 * shape * trail * (voice + 0.3 * rng.gauss());
                }
                at += word + ((0.10 + 0.15 * rng.unit()) * SECOND as f32) as usize;
            }
            out
        }

        // A quiet room that drifts slowly between `low` and `high` RMS, with
        // a knock or click (10-40 ms, up to 3x louder) every 2 s or so.
        fn room(rng: &mut Rng, low: f32, high: f32, len: usize) -> Vec<f32> {
            let mut amplitude = (low * high).sqrt();
            let mut room: Vec<f32> = (0..len)
                .map(|i| {
                    if i % BLOCK == 0 {
                        amplitude = (amplitude * (0.01 * rng.gauss()).exp()).clamp(low, high);
                    }
                    amplitude * rng.gauss()
                })
                .collect();
            for _ in 0..len / (2 * SECOND) {
                let at = (rng.unit() * (len - SECOND) as f32) as usize;
                let span = (0.01 + 0.03 * rng.unit()) * SECOND as f32;
                let amplitude = high * (1.0 + 2.0 * rng.unit());
                for sample in &mut room[at..at + span as usize] {
                    *sample += amplitude * rng.gauss();
                }
            }
            room
        }

        fn mix(layers: &[&[f32]]) -> Vec<i16> {
            let len = layers.iter().map(|l| l.len()).max().unwrap_or(0);
            (0..len)
                .map(|i| {
                    let sum: f32 = layers.iter().filter_map(|l| l.get(i)).sum();
                    sum.round().clamp(-32_768.0, 32_767.0) as i16
                })
                .collect()
        }

        fn place(at: usize, clip: &[f32], len: usize) -> Vec<f32> {
            let mut out = vec![0.0; len];
            out[at..at + clip.len()].copy_from_slice(clip);
            out
        }

        #[derive(Debug)]
        enum Seen {
            Start,
            Early(Range<usize>),
            Retract,
            Commit(Range<usize>, bool),
        }

        // Every clip is a contiguous run of the input; find where.
        fn locate(input: &[i16], clip: &[i16], from: usize) -> Range<usize> {
            let probe = &clip[..clip.len().min(64)];
            let start = (from.saturating_sub(SECOND)..input.len())
                .find(|&i| input[i..].starts_with(probe))
                .expect("clip is not a run of the input");
            assert_eq!(&input[start..start + clip.len()], clip);
            start..start + clip.len()
        }

        async fn run(input: &[i16], silence_ms: usize, early_ms: usize) -> Vec<Seen> {
            let ctx = Ctx {
                budget: None,
                execution_mode: Default::default(),
                command_origin: None,
                memory: Default::default(),
                session_id: "mic".into(),
                generation_id: 1,
                deadline: tokio::time::Instant::now() + Duration::from_secs(3_600),
                cancellation_token: Default::default(),
            };
            let policy = CapturePolicy {
                early: early_ms * 16,
                silence: silence_ms * 16,
                minimum: 100 * 16,
                check: None,
                local_only: None,
            };
            let frames: Vec<Vec<i16>> = input.chunks(BLOCK).map(<[_]>::to_vec).collect();
            let events = tokio::time::timeout(
                Duration::from_secs(60),
                segments(ctx, stream::iter(frames).boxed(), Some(policy), None, None)
                    .try_collect::<Vec<_>>(),
            )
            .await
            .expect("segmentation stalled")
            .unwrap();
            let mut last = 0;
            events
                .into_iter()
                .map(|event| match event {
                    Segment::Start | Segment::Rolling(..) => Seen::Start,
                    Segment::Retract(_) => Seen::Retract,
                    Segment::Early(_, clip) => Seen::Early(locate(input, &clip, last)),
                    Segment::Commit(_, clip, reuse, ..) => {
                        let at = locate(input, &clip, last);
                        last = at.end;
                        Seen::Commit(at, reuse)
                    }
                })
                .collect()
        }

        // Local patch: a turn closed by the recognizer side (a stable rolling
        // transcript) hands everything after its judged snapshot to the next
        // turn, so every voiced sample lands in exactly one sent clip.
        #[tokio::test]
        async fn closing_turns_mid_speech_sends_every_voiced_sample_exactly_once() {
            use super::super::{Close, Snapshot};
            let mut rng = Rng(0x5eed_0300);
            // Music that never pauses (100 ms at 1,000 RMS, 100 ms at 2,200),
            // so the room turns noisy and turns roll.
            let total = 16 * SECOND;
            let music: Vec<f32> = (0..total)
                .map(|i| if (i / (SECOND / 10)) % 2 == 0 { 1_000.0 } else { 2_200.0 } * rng.gauss())
                .collect();
            let first = 4 * SECOND..7 * SECOND;
            let second = 9 * SECOND..11 * SECOND;
            let voice = |rng: &mut Rng, at: &Range<usize>| place(at.start, &speech(rng, at.len()), total);
            let (a, b) = (voice(&mut rng, &first), voice(&mut rng, &second));
            let mut input = mix(&[&music, &a, &b]);
            input.extend(vec![0; 3 * SECOND]);
            let ctx = Ctx {
                budget: None,
                execution_mode: Default::default(),
                command_origin: None,
                memory: Default::default(),
                session_id: "mic".into(),
                generation_id: 1,
                deadline: tokio::time::Instant::now() + Duration::from_secs(3_600),
                cancellation_token: Default::default(),
            };
            let policy = CapturePolicy {
                early: 200 * 16,
                silence: 800 * 16,
                minimum: 100 * 16,
                check: None,
                local_only: None,
            };
            let (closer, closes) = tokio::sync::mpsc::unbounded_channel();
            let frames: Vec<Vec<i16>> = input.chunks(BLOCK).map(<[_]>::to_vec).collect();
            let mut out = segments(ctx, stream::iter(frames).boxed(), Some(policy), Some(closes), None);
            let mut sent = Vec::new();
            let mut rolls = 0;
            while let Some(event) = tokio::time::timeout(Duration::from_secs(60), out.next())
                .await
                .expect("segmentation stalled")
            {
                match event.unwrap() {
                    // Close every other snapshot, as a stable transcript would.
                    Segment::Rolling(Snapshot { serial, pcm, .. }) => {
                        rolls += 1;
                        if rolls % 2 == 0 {
                            sent.push(locate(&input, &pcm, 0));
                            let _ = closer.send(Close { serial, keep_from: pcm.len() });
                        }
                    }
                    Segment::Commit(_, clip, ..) => sent.push(locate(&input, &clip, 0)),
                    _ => {}
                }
            }
            assert!(rolls >= 4, "the turns never rolled: {sent:?}");
            for i in first.clone().chain(second.clone()).step_by(BLOCK / 4) {
                let holders = sent.iter().filter(|clip| clip.contains(&i)).count();
                assert_eq!(holders, 1, "sample {i} in {holders} clips: {sent:?}");
            }
        }

        fn commits(events: &[Seen]) -> Vec<Range<usize>> {
            events
                .iter()
                .filter_map(|e| match e {
                    Seen::Commit(r, _) => Some(r.clone()),
                    _ => None,
                })
                .collect()
        }

        fn assert_bounded(events: &[Seen]) {
            for event in events {
                if let Seen::Commit(r, _) | Seen::Early(r) = event {
                    assert!(r.len() <= HARD_BOUND + PRE_ROLL + 2 * BLOCK, "{r:?} unbounded");
                }
            }
        }

        // One utterance: committed whole, ending at most 1.2 s after the speech.
        fn assert_one_turn(events: &[Seen], voice: Range<usize>, silence_ms: usize) {
            let turns = commits(events);
            assert_eq!(turns.len(), 1, "{events:?}");
            let turn = &turns[0];
            assert!(turn.start <= voice.start && turn.end >= voice.end, "{turn:?} clips {voice:?}");
            let tail = turn.end - voice.end;
            assert!(tail <= silence_ms * 16 + 2 * BLOCK, "tail {tail}");
            assert!(tail <= SECOND * 6 / 5, "tail {tail}");
        }

        const TOTAL: usize = 9 * SECOND;
        const VOICE: Range<usize> = 4 * SECOND..4 * SECOND + 3 * SECOND / 2;

        #[tokio::test]
        async fn speech_in_a_quiet_room_commits_once_soon_after_it_ends() {
            let mut rng = Rng(0x5eed_0001);
            let room = white(&mut rng, 60.0, TOTAL);
            let voice = place(VOICE.start, &speech(&mut rng, VOICE.len()), TOTAL);
            let input = mix(&[&room, &voice]);
            for (silence, early) in [(600, 250), (800, 200), (1000, 200)] {
                let events = run(&input, silence, early).await;
                assert_one_turn(&events, VOICE, silence);
            }
        }

        #[tokio::test]
        async fn speech_over_a_steady_fan_commits_once_and_the_fan_alone_never_uploads() {
            let mut rng = Rng(0x5eed_0002);
            let fan = white(&mut rng, 1_500.0, TOTAL);
            let voice = place(VOICE.start, &speech(&mut rng, VOICE.len()), TOTAL);
            let input = mix(&[&fan, &voice]);
            for (silence, early) in [(600, 250), (800, 200), (1000, 200)] {
                let events = run(&input, silence, early).await;
                assert_one_turn(&events, VOICE, silence);
                // The fan's cold start opens a turn, but nothing of it is sent.
                assert!(
                    events
                        .iter()
                        .all(|e| !matches!(e, Seen::Early(r) if r.end <= VOICE.start)),
                    "{events:?}"
                );
            }
        }

        #[tokio::test]
        async fn speech_over_loud_fluctuating_sound_is_committed_within_the_hard_bound() {
            for seed in 0..32 {
                let mut rng = Rng(0x5eed_0100 + seed);
                let total = 40 * SECOND;
                let at = 20 * SECOND;
                let voice = at..at + 3 * SECOND / 2;
                let room = wandering(&mut rng, 3_000.0, 8_000.0, total);
                let speech = place(at, &speech(&mut rng, voice.len()), total);
                let events = run(&mix(&[&room, &speech]), 1_600, 200).await;
                assert_bounded(&events);
                let turns = commits(&events);
                // Every voiced sample reaches a commit, each within the hard
                // bound of being spoken. A room louder than the voice is
                // allowed to cost chunked transcription, never the words.
                let covering: Vec<_> = turns
                    .iter()
                    .filter(|t| t.start < voice.end && t.end > voice.start)
                    .collect();
                assert!(
                    voice.clone().all(|i| covering.iter().any(|t| t.contains(&i))),
                    "seed {seed}: {turns:?}"
                );
                for turn in covering {
                    let heard = turn.start.max(voice.start);
                    assert!(turn.end <= heard + HARD_BOUND + BLOCK, "seed {seed}: {turn:?}");
                }
            }
        }

        #[tokio::test]
        async fn forty_seconds_of_noise_stays_bounded_and_steady_noise_sends_nothing() {
            let total = 40 * SECOND;
            let mut rng = Rng(0x5eed_0003);
            for rms in [1_500.0, 2_500.0, 6_000.0] {
                let steady = mix(&[&white(&mut rng, rms, total)]);
                let events = run(&steady, 1_600, 200).await;
                assert!(
                    events
                        .iter()
                        .all(|e| !matches!(e, Seen::Commit(..) | Seen::Early(_))),
                    "steady {rms}: {events:?}"
                );
            }
            let loud = mix(&[&wandering(&mut rng, 3_000.0, 8_000.0, total)]);
            let events = run(&loud, 1_600, 200).await;
            assert_bounded(&events);
        }

        #[tokio::test]
        async fn once_a_loud_room_falls_quiet_normal_speech_commits_promptly_again() {
            let mut rng = Rng(0x5eed_0005);
            let total = 30 * SECOND;
            let voice = 22 * SECOND..22 * SECOND + 3 * SECOND / 2;
            for loud in [
                wandering(&mut rng, 3_000.0, 8_000.0, 15 * SECOND),
                white(&mut rng, 6_000.0, 15 * SECOND),
            ] {
                let room = white(&mut rng, 60.0, total);
                let speech = place(voice.start, &speech(&mut rng, voice.len()), total);
                let events = run(&mix(&[&room, &loud, &speech]), 800, 200).await;
                assert_bounded(&events);
                let late: Vec<_> = commits(&events)
                    .into_iter()
                    .filter(|t| t.end > 16 * SECOND)
                    .collect();
                assert_eq!(late.len(), 1, "{events:?}");
                assert!(late[0].start <= voice.start && late[0].end >= voice.end);
                assert!(late[0].end - voice.end <= SECOND * 6 / 5, "{late:?}");
            }
        }

        // Follow-up from a live test: a 3 s sentence spoken ~7 s after the
        // previous command came back as one word.
        #[tokio::test]
        async fn a_sentence_after_room_noise_commits_whole_as_one_clip() {
            for seed in 0..16 {
                for peak in [1_500.0, 2_000.0, 3_500.0, 6_000.0] {
                    let mut rng = Rng(0x5eed_0200 + seed);
                    let total = 16 * SECOND;
                    let first = SECOND..2 * SECOND;
                    let voice = 9 * SECOND..12 * SECOND;
                    let room = room(&mut rng, 300.0, 600.0, total);
                    let a = place(first.start, &sentence(&mut rng, peak, first.len()), total);
                    let b = place(voice.start, &sentence(&mut rng, peak, voice.len()), total);
                    let input = mix(&[&room, &a, &b]);
                    let events = run(&input, 800, 200).await;
                    let covering: Vec<_> = events
                        .iter()
                        .filter_map(|e| match e {
                            Seen::Commit(r, reuse) if r.start < voice.end && r.end > voice.start => {
                                Some((r.clone(), *reuse))
                            }
                            _ => None,
                        })
                        .collect();
                    let context = format!("seed {seed} peak {peak}: {events:?}");
                    // The knocks between the two commands are never sent.
                    assert!(
                        commits(&events).iter().all(|r| (r.start < first.end && r.end > first.start)
                            || (r.start < voice.end && r.end > voice.start)),
                        "{context}"
                    );
                    assert_eq!(covering.len(), 1, "{context}");
                    let (clip, reuse) = &covering[0];
                    assert!(clip.start <= voice.start && clip.end >= voice.end, "{context}");
                    assert!(clip.end - voice.end <= SECOND * 6 / 5, "{context}");
                    // A speculative transcript may stand in only if what it
                    // left out of the sentence is quieter than the room.
                    if *reuse {
                        let early = events.iter().rev().find_map(|e| match e {
                            Seen::Early(r) if r.start == clip.start => Some(r.end),
                            _ => None,
                        });
                        let end = early.expect("a reused commit had an early clip");
                        if end < voice.end {
                            let rms = |x: &[f32]| {
                                (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
                            };
                            let left = end..voice.end;
                            assert!(rms(&b[left.clone()]) < rms(&room[left]), "{context}");
                        }
                    }
                }
            }
        }

        #[tokio::test]
        async fn a_long_monologue_is_chunked_at_the_hard_bound_not_dropped_at_30_s() {
            let mut rng = Rng(0x5eed_0004);
            let total = 35 * SECOND;
            let room = white(&mut rng, 60.0, total + 2 * SECOND);
            let voice = place(0, &speech(&mut rng, total), total + 2 * SECOND);
            let events = run(&mix(&[&room, &voice]), 1_600, 200).await;
            assert_bounded(&events);
            let turns = commits(&events);
            assert!(turns.len() >= 4, "{turns:?}");
            assert!(
                (0..total).step_by(BLOCK).all(|i| turns.iter().any(|t| t.contains(&i))),
                "{turns:?}"
            );
            // Speculation stops once its budget is spent.
            let early: usize = events
                .iter()
                .filter_map(|e| match e {
                    Seen::Early(r) => Some(r.len()),
                    _ => None,
                })
                .sum();
            assert!(early <= turns.len() * super::super::SPECULATIVE_BUDGET);
        }
    }
}
