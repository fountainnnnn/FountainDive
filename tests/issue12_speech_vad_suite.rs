use std::{sync::Arc, time::Duration};

use fountaindive::models::{Ctx, ProfileConfig, Speech, SpeechEvent, speech};
use futures::{StreamExt, TryStreamExt, channel::mpsc::unbounded, stream};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::Instant,
};

const BLOCK: usize = 320;
const PAUSE: usize = 20 * BLOCK;

fn context() -> Ctx {
    Ctx {
        budget: None,
        execution_mode: Default::default(),
        command_origin: None,
        memory: Default::default(),
        session_id: "mic".into(),
        generation_id: 1,
        deadline: Instant::now() + Duration::from_secs(5),
        cancellation_token: Default::default(),
    }
}

// Local patch: a local recognizer whose model is a Whisper (so short
// transcripts are checked against its confidence).
async fn local_whisper() -> (Arc<dyn Speech>, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = ProfileConfig {
        adapter: "openai-stt".into(),
        model: Some("whisper-1".into()),
        endpoint: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
    };
    (speech::build(&profile, None).unwrap(), listener)
}

async fn local_base() -> (Arc<dyn Speech>, TcpListener) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let profile = ProfileConfig {
        adapter: "openai-stt".into(),
        model: Some("base".into()),
        endpoint: Some(format!("http://{}/v1", listener.local_addr().unwrap())),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
    };
    (speech::build(&profile, None).unwrap(), listener)
}

async fn reply(listener: &TcpListener, streaming: bool, status: &str, json: &str) -> Vec<i16> {
    let mut socket = BufReader::new(listener.accept().await.unwrap().0);
    let mut header = String::new();
    while !header.ends_with("\r\n\r\n") {
        assert_ne!(socket.read_line(&mut header).await.unwrap(), 0);
    }
    assert!(header.starts_with("POST /v1/audio/transcriptions "));
    let size = header
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; size];
    socket.read_exact(&mut body).await.unwrap();
    let start = body.windows(4).position(|w| w == b"RIFF").unwrap();
    let fields = std::str::from_utf8(&body[..start]).unwrap();
    assert!(fields.contains("name=\"model\"\r\n\r\nbase\r\n"));
    if streaming {
        assert!(fields.contains("name=\"stream\"\r\n\r\ntrue\r\n"));
    } else {
        assert!(!fields.contains("name=\"stream\""));
    }
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    socket
        .get_mut()
        .write_all(response.as_bytes())
        .await
        .unwrap();
    let wav = &body[start..];
    let len = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
    wav[44..44 + len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&s| i16::from_le_bytes(s))
        .collect()
}

// Three tones with a combined RMS of 189 and a peak of 441, as on the MacBook mic.
fn ambient() -> Vec<i16> {
    (0..BLOCK)
        .map(|i| {
            let t = std::f64::consts::TAU * i as f64 / BLOCK as f64;
            (207.0 * (3.0 * t).cos() + 143.0 * (7.0 * t).cos() + 91.0 * (31.0 * t).cos()).round()
                as i16
        })
        .collect()
}

fn speech_clip() -> Vec<i16> {
    (0..BLOCK * 12)
        .map(|i| (4417.0 * (std::f64::consts::TAU * i as f64 / 80.0).cos()).round() as i16)
        .collect()
}

#[tokio::test]
async fn cold_start_at_502_rms_stays_idle_for_a_minute_then_detects_speech() {
    let (stt, listener) = local_base().await;
    let noise: Vec<_> = ambient()
        .iter()
        .map(|&s| (f32::from(s) * 2.65).round() as i16)
        .collect();
    let minute = noise.repeat(60 * 50);
    let mut idle = stt.open(context(), stream::iter([minute.clone()]).boxed());
    tokio::select! {
        event = idle.try_next() => assert_eq!(event.unwrap(), None),
        _ = listener.accept() => panic!("ambient noise triggered an upload"),
    }

    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"hello"}"#).await });
    let voice = speech_clip();
    let pcm = stream::iter([minute, voice.clone(), noise.repeat(20)]).chain(stream::pending());
    let events = stt
        .open(context(), pcm.boxed())
        .take(3)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(events, transcript("hello"));
    let wav = server.await.unwrap();
    assert!(wav.len() <= 3 * BLOCK + voice.len() + PAUSE);
    assert!(wav.ends_with(&[voice, noise.repeat(20)].concat()));
}

#[tokio::test]
async fn noisy_mic_uploads_after_400_ms_and_stays_idle_without_eof() {
    let (stt, listener) = local_base().await;
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"hello"}"#).await });
    let (mic, pcm) = unbounded();
    let mut events = stt.open(context(), pcm.boxed());
    let noise = ambient();
    let attack = vec![300; BLOCK];
    let voice = speech_clip();
    mic.unbounded_send(noise.repeat(50)).unwrap();
    mic.unbounded_send(attack.clone()).unwrap();
    mic.unbounded_send(voice[..BLOCK].to_vec()).unwrap();
    mic.unbounded_send(voice[BLOCK..2 * BLOCK].to_vec())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    mic.unbounded_send(voice[2 * BLOCK..].to_vec()).unwrap();
    mic.unbounded_send(noise.repeat(20)).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final("hello".into()))
    );
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechEnded)
    );
    let wav = server.await.unwrap();
    assert!(wav.ends_with(&[attack, voice, noise.repeat(20)].concat()));
    assert!(wav.len() <= (3 + 12) * BLOCK + PAUSE);
    mic.unbounded_send(noise.repeat(100)).unwrap();
    drop(mic);
    assert_eq!(events.try_next().await.unwrap(), None);
}

#[tokio::test]
async fn ambient_and_one_loud_block_do_not_interrupt_a_turn() {
    let (stt, _listener) = local_base().await;
    let noise = ambient();
    let pcm = stream::iter([noise.repeat(25), vec![4417; BLOCK], noise.repeat(25)]);
    let mut events = stt.open(context(), pcm.boxed());
    assert_eq!(events.try_next().await.unwrap(), None);
}

#[tokio::test]
async fn packet_size_does_not_turn_a_single_spike_into_speech_or_clip_a_short_burst() {
    let noise = ambient();
    let burst = [vec![1, 2, 1024], vec![0; PAUSE]].concat();
    let clip = [
        noise.repeat(25),
        vec![4417; BLOCK],
        noise.repeat(25),
        vec![0; BLOCK],
        burst.clone(),
    ]
    .concat();
    for size in [320, 160, 113] {
        let (stt, listener) = local_base().await;
        let server =
            tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"go"}"#).await });
        let frames: Vec<_> = clip.chunks(size).map(<[_]>::to_vec).collect();
        let mut events = stt.open(context(), stream::iter(frames).boxed());
        for event in transcript("go") {
            assert_eq!(events.try_next().await.unwrap(), Some(event));
        }
        let wav = server.await.unwrap();
        assert_eq!(wav.len(), burst.len(), "packet size {size}");
        assert_eq!(wav, burst);
        assert_eq!(events.try_next().await.unwrap(), None);
    }
}

#[tokio::test]
async fn learned_floor_rejects_a_rise_in_noise_but_holds_quieter_speech() {
    let (stt, listener) = local_base().await;
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"hello"}"#).await });
    // At a floor near 300, 750 is too low to start a turn but loud enough
    // to sustain one, even after a second of much louder speech.
    let voice = [vec![2200; 50 * BLOCK], vec![750; 25 * BLOCK]].concat();
    let pcm = stream::iter([
        vec![300; 60 * BLOCK],
        vec![750; 2 * BLOCK],
        vec![300; 30 * BLOCK],
        voice.clone(),
        vec![300; PAUSE],
    ])
    .chain(stream::pending());
    let events = stt
        .open(context(), pcm.boxed())
        .take(3)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(events, transcript("hello"));
    let wav = server.await.unwrap();
    assert!(wav.ends_with(&[voice, vec![300; PAUSE]].concat()));
    assert!(wav.len() <= (3 + 75) * BLOCK + PAUSE);
}

fn transcript(text: &str) -> [SpeechEvent; 3] {
    [
        SpeechEvent::SpeechStarted,
        SpeechEvent::Final(text.into()),
        SpeechEvent::SpeechEnded,
    ]
}

#[tokio::test]
async fn short_burst_on_digital_silence_keeps_its_attack_and_does_not_restart_on_noise() {
    let (stt, listener) = local_base().await;
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"go"}"#).await });
    let (mic, pcm) = unbounded();
    let mut events = stt.open(context(), pcm.boxed());
    // The same input as whisper_flushes_at_a_pause_without_waiting_for_microphone_eof,
    // with the burst and its zero padding delivered in one frame.
    let clip = [vec![0; BLOCK], vec![1, 2, 1024], vec![0; PAUSE]].concat();
    mic.unbounded_send(clip).unwrap();
    for event in transcript("go") {
        assert_eq!(events.try_next().await.unwrap(), Some(event));
    }
    let wav = server.await.unwrap();
    assert_eq!(&wav[..3], &[1, 2, 1024]);
    assert_eq!(&wav[3..], &[0; PAUSE]);
    mic.unbounded_send(ambient().repeat(50)).unwrap();
    drop(mic);
    assert_eq!(events.try_next().await.unwrap(), None);
}

#[tokio::test]
async fn continuous_speech_flushes_at_30_seconds_and_the_partial_block_at_eof() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        let first = reply(&listener, true, "200 OK", r#"{"text":"long"}"#).await;
        let tail = reply(&listener, true, "200 OK", r#"{"text":"end"}"#).await;
        (first, tail)
    });
    let limit = 30 * 16_000;
    let (mic, pcm) = unbounded();
    let mut events = stt.open(context(), pcm.boxed());
    mic.unbounded_send(vec![1024; 17]).unwrap();
    mic.unbounded_send([vec![1024; limit - 17], vec![400; 17]].concat())
        .unwrap();
    for event in transcript("long") {
        assert_eq!(events.try_next().await.unwrap(), Some(event));
    }
    drop(mic);
    let rest = events.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(
        rest,
        [SpeechEvent::Final("end".into()), SpeechEvent::SpeechEnded]
    );
    let (first, tail) = server.await.unwrap();
    assert_eq!(first, vec![1024; limit]);
    assert_eq!(tail, [400; 17]);
}

#[tokio::test]
async fn rollover_keeps_quieter_speech_without_a_second_start() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        let first = reply(&listener, true, "200 OK", r#"{"text":"first"}"#).await;
        let second = reply(&listener, true, "200 OK", r#"{"text":"tail"}"#).await;
        (first, second)
    });
    let pcm = stream::iter([vec![1024; 480_000], vec![400; 8_000], vec![0; PAUSE]])
        .chain(stream::pending());
    let events = stt
        .open(context(), pcm.boxed())
        .take(5)
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(
        events,
        [
            SpeechEvent::SpeechStarted,
            SpeechEvent::Final("first".into()),
            SpeechEvent::SpeechEnded,
            SpeechEvent::Final("tail".into()),
            SpeechEvent::SpeechEnded,
        ]
    );
    let (first, second) = server.await.unwrap();
    assert_eq!(first, vec![1024; 480_000]);
    assert_eq!(second, [vec![400; 8_000], vec![0; PAUSE]].concat());
}

#[tokio::test]
async fn a_pause_across_rollover_does_not_upload_a_silence_only_wav() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        let wav = reply(&listener, true, "200 OK", r#"{"text":"done"}"#).await;
        (listener, wav)
    });
    let pcm = stream::iter([vec![1024; 480_000 - PAUSE / 2], vec![0; PAUSE]]);
    let mut events = stt.open(context(), pcm.boxed());
    for event in transcript("done") {
        assert_eq!(events.try_next().await.unwrap(), Some(event));
    }
    let (listener, wav) = server.await.unwrap();
    assert_eq!(wav.len(), 480_000);
    tokio::select! {
        event = events.try_next() => assert_eq!(event.unwrap(), None),
        _ = listener.accept() => panic!("the second half of the pause triggered an upload"),
    }
}

#[tokio::test]
async fn base_retries_the_same_wav_and_remembers_only_the_successful_fallback() {
    for status in [
        "400 Bad Request",
        "422 Unprocessable Content",
        "501 Not Implemented",
    ] {
        let (stt, listener) = local_base().await;
        let server = tokio::spawn(async move {
            let first = reply(&listener, true, status, r#"{"error":"unsupported stream"}"#).await;
            let retry = reply(&listener, false, "200 OK", r#"{"text":"one"}"#).await;
            let second = reply(&listener, false, "200 OK", r#"{"text":"two"}"#).await;
            assert_eq!(first, retry);
            assert_eq!(first, [1024]);
            assert_eq!(second, [-1024]);
        });
        for (sample, text) in [(1024, "one"), (-1024, "two")] {
            let events = stt
                .open(context(), stream::iter([vec![sample]]).boxed())
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            assert_eq!(events, transcript(text));
        }
        server.await.unwrap();
    }
}

#[tokio::test]
async fn base_accepts_plain_json_without_retry_or_disabling_streaming() {
    let (stt, listener) = local_base().await;
    let server = tokio::spawn(async move {
        reply(&listener, true, "200 OK", r#"{"text": "one"}"#).await;
        reply(&listener, true, "200 OK", r#"{"text": "two"}"#).await;
    });
    let pcm = stream::iter([vec![1024; 2 * BLOCK], vec![0; PAUSE], vec![2048]]);
    let events = stt
        .open(context(), pcm.boxed())
        .try_collect::<Vec<_>>()
        .await
        .unwrap();
    assert_eq!(events, [transcript("one"), transcript("two")].concat());
    server.await.unwrap();
}

#[tokio::test]
async fn short_100ms_warm_up_at_502_rms_segments_speech_at_400ms_pause() {
    let (stt, listener) = local_base().await;
    let noise: Vec<_> = ambient()
        .iter()
        .map(|&s| (f32::from(s) * 2.65).round() as i16)
        .collect();
    let warm_up = noise.repeat(5); // 100 ms at ~502 RMS
    let short_speech = vec![2200; 2 * BLOCK]; // 40 ms
    let trailing = noise.repeat(25); // 500 ms at ~502 RMS
    let server =
        tokio::spawn(async move { reply(&listener, true, "200 OK", r#"{"text":"quick"}"#).await });
    let pcm = stream::iter([warm_up, short_speech.clone(), trailing]).chain(stream::pending());
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        stt.open(context(), pcm.boxed())
            .take(3)
            .try_collect::<Vec<_>>(),
    )
    .await
    .expect("VAD must release on 502 RMS noise within 400ms instead of hitting 30s limit")
    .unwrap();
    assert_eq!(events, transcript("quick"));
    let wav = server.await.unwrap();
    assert!(wav.len() <= 3 * BLOCK + short_speech.len() + PAUSE + 5 * BLOCK);
}

#[tokio::test]
async fn speculative_pause_retracts_on_resume_and_only_commits_after_600ms() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    let before = vec![110; 1_600];
    let first = vec![2100; 3200];
    mic.unbounded_send([before.clone(), first.clone(), vec![0; 3999]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    tokio::select! {
        _ = listener.accept() => panic!("premature upload"),
        _ = events.next() => panic!("premature event"),
        _ = tokio::time::sleep(Duration::from_millis(25)) => {}
    }
    mic.unbounded_send(vec![0]).unwrap();
    let (wav, early) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"discard"}"#),
        events.try_next()
    );
    assert!(wav.starts_with(&[before, first].concat()));
    assert_eq!(early.unwrap(), Some(SpeechEvent::Partial("discard".into())));
    // Local patch: having already paused 250 ms, the speaker must now pause
    // 60 ms longer than that before the next speculative upload.
    mic.unbounded_send([vec![2300; 3200], vec![0; 4960]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Partial(String::new()))
    );
    let (wav, early) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"whole"}"#),
        events.try_next()
    );
    assert!(wav.contains(&2100) && wav.contains(&2300));
    assert_eq!(early.unwrap(), Some(SpeechEvent::Partial("whole".into())));
    mic.unbounded_send(vec![0; 9600 - 4960 - 1]).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), events.next())
            .await
            .is_err()
    );
    mic.unbounded_send(vec![0]).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final("whole".into()))
    );
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechEnded)
    );
}

#[tokio::test]
async fn stalled_upload_neither_stalls_capture_nor_survives_resumption() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let (observed, mut frames) = unbounded();
    let pcm = pcm.inspect(move |_| observed.unbounded_send(()).unwrap());
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    mic.unbounded_send([vec![2300; 3200], vec![0; 4000]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let (mut socket, _) = tokio::select! {
        result=listener.accept()=>result.unwrap(),
        event=events.next()=>panic!("unexpected {event:?}"),
    };
    frames.next().await.unwrap();
    mic.unbounded_send(vec![2300; 3200]).unwrap();
    tokio::time::timeout(Duration::from_secs(1), frames.next())
        .await
        .expect("capture stalled behind ASR")
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Partial(String::new()))
    );
    let mut body = Vec::new();
    tokio::time::timeout(Duration::from_secs(1), socket.read_to_end(&mut body))
        .await
        .expect("stale ASR still connected")
        .unwrap();
}

#[tokio::test]
async fn turncheck_can_extend_configured_silence_without_another_upload() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let cfg = fountaindive::control::ControlConfig {
        min_silence_ms: 350,
        ..Default::default()
    };
    let mut events = speech::open_with_turncheck(
        stt.as_ref(),
        context(),
        pcm.boxed(),
        &cfg,
        Some(|samples| samples.ends_with(&[0; 6400])),
    );
    mic.unbounded_send([vec![2400; 3200], vec![0; 5600]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let (_, partial) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"one"}"#),
        events.try_next()
    );
    assert_eq!(partial.unwrap(), Some(SpeechEvent::Partial("one".into())));
    assert!(
        tokio::time::timeout(Duration::from_millis(20), events.next())
            .await
            .is_err()
    );
    mic.unbounded_send(vec![0; 960]).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final("one".into()))
    );
}

#[tokio::test]
async fn controlled_short_noise_stays_silent_and_wake_never_feeds_a_cloud_recognizer() {
    let (local, listener) = local_base().await;
    let pcm = stream::iter([vec![2300; 1280], vec![0; 9600]]).boxed();
    let mut events = speech::open_controlled(local.as_ref(), context(), pcm, &Default::default());
    tokio::select! {
        event=events.try_next()=>assert_eq!(event.unwrap(),None),
        _=listener.accept()=>panic!("short noise uploaded"),
    }
    let remote = speech::build(
        &ProfileConfig {
            adapter: "openai-stt".into(),
            model: Some("base".into()),
            endpoint: Some("https://cloud.invalid/v1".into()),
            api_key_env: None,
            thinking: None,
            reasoning_effort: None,
            cache: None,
        },
        None,
    )
    .unwrap();
    let config = fountaindive::control::ControlConfig {
        wake_enabled: true,
        wake_words: vec!["Dive".into()],
        ..Default::default()
    };
    let pcm = stream::poll_fn(|_| panic!("remote recognizer read ungated PCM")).boxed();
    assert!(matches!(
        speech::open_controlled(remote.as_ref(), context(), pcm, &config)
            .next()
            .await,
        Some(Err(fountaindive::models::ModelError::Config(_)))
    ));
}

#[path = "control_support.rs"]
pub mod support;

#[tokio::test]
async fn review_cancel_is_local_at_250ms_even_when_wake_is_required() {
    use fountaindive::{
        control::*,
        models::{ModelBundle, ModelCapabilities, NoopDecider},
    };
    let (stt, listener) = local_base().await;
    let io = Arc::new(support::Harness {
        capabilities: ModelCapabilities {
            speech_input: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let control = start_control(
        ControlConfig {
            wake_enabled: true,
            wake_words: vec!["Dive".into()],
            ..support::config()
        },
        io.clone(),
        io.clone(),
        Some(io.clone()),
        ModelBundle {
            speech: stt,
            brain: io.clone(),
            motor: io.clone(),
            verify: io.clone(),
            decider: Arc::new(NoopDecider),
            capabilities: io.capabilities,
        },
    )
    .await
    .unwrap();
    let status = control.status().await.unwrap();
    control
        .submit(
            support::envelope(&status),
            Update::Ready(Action::Key {
                // Local patch: Shift+Delete no longer asks; emptying the Trash still does.
                chord: vec!["Shift".into(), "Cmd".into(), "Delete".into()],
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        control.status().await.unwrap().state,
        SessionState::Reviewing
    );
    let mic = io.microphones.lock().unwrap()[0].clone();
    mic.unbounded_send([vec![2200; 3200], vec![0; 4000]].concat())
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        reply(&listener, true, "200 OK", r#"{"text":"Dive, cancel."}"#).await;
        while control.status().await.unwrap().state != SessionState::Paused {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(io.applied.lock().unwrap().is_empty());
    assert!(io.brains.lock().unwrap().is_empty());
    control.stop().await.unwrap();
}

fn tone(rms: f64, blocks: usize) -> Vec<i16> {
    (0..blocks * BLOCK)
        .map(|i| {
            let phase = std::f64::consts::TAU * i as f64 / 40.0;
            (rms * std::f64::consts::SQRT_2 * phase.cos()).round() as i16
        })
        .collect()
}

// Local patch: a live test came back as one word. Soft words after a
// speculative clip (quieter than it takes to open a turn, loud enough to hold
// one) withdraw that clip's transcript; the final text covers them.
#[tokio::test]
async fn soft_words_after_a_speculative_clip_are_transcribed_with_the_commit() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    let room = ambient().repeat(50);
    let loud = tone(4417.0, 15);
    // About +5 dB over the room: below the 2x that opens a turn, above the
    // 1.6x that holds one.
    let soft = tone(340.0, 20);
    mic.unbounded_send([room, loud.clone(), ambient().repeat(13)].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let (prefix, early) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"The"}"#),
        events.try_next()
    );
    assert_eq!(early.unwrap(), Some(SpeechEvent::Partial("The".into())));
    mic.unbounded_send([soft.clone(), ambient().repeat(17)].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Partial(String::new()))
    );
    let (whole, partial) = tokio::join!(
        reply(&listener, true, "200 OK", r#"{"text":"The whole sentence."}"#),
        events.try_next()
    );
    let text = "The whole sentence.";
    assert_eq!(partial.unwrap(), Some(SpeechEvent::Partial(text.into())));
    mic.unbounded_send(ambient().repeat(15)).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final(text.into()))
    );
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechEnded)
    );
    assert!(prefix.windows(loud.len()).any(|w| w == loud));
    assert!(whole.starts_with(&prefix) && whole.len() > prefix.len());
    assert!(whole.windows(soft.len()).any(|w| w == soft));
}

// Local patch: a stand-in recognizer. Answers `answer(clip)` after `delay`
// and records each clip's length, whether its client hung up before the
// answer, and the most requests it ever had in flight at once.
#[derive(Debug)]
struct Heard {
    samples: usize,
    aborted: bool,
}

#[derive(Debug, Default)]
struct Recognizer {
    heard: Vec<Heard>,
    busy: usize,
    most: usize,
}

fn fake_recognizer(
    listener: TcpListener,
    delay: Duration,
    answer: fn(&[i16]) -> String,
) -> Arc<std::sync::Mutex<Recognizer>> {
    fake_whisper_with_confidence(listener, delay, answer, None)
}

// Local patch: as `fake_recognizer`, and a verbose_json request is answered
// with one segment whose average log-probability is `confidence(clip)`.
fn fake_whisper_with_confidence(
    listener: TcpListener,
    delay: Duration,
    answer: fn(&[i16]) -> String,
    confidence: Option<fn(&[i16]) -> f64>,
) -> Arc<std::sync::Mutex<Recognizer>> {
    let log = Arc::new(std::sync::Mutex::new(Recognizer::default()));
    let record = log.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let record = record.clone();
            tokio::spawn(async move {
                let mut socket = BufReader::new(socket);
                let mut header = String::new();
                while !header.ends_with("\r\n\r\n") {
                    if socket.read_line(&mut header).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let size: usize = header
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; size];
                if socket.read_exact(&mut body).await.is_err() {
                    return;
                }
                let at = body.windows(4).position(|w| w == b"RIFF").unwrap();
                let len = u32::from_le_bytes(body[at + 40..at + 44].try_into().unwrap()) as usize;
                let clip: Vec<i16> = body[at + 44..at + 44 + len]
                    .chunks_exact(2)
                    .map(|b| i16::from_le_bytes([b[0], b[1]]))
                    .collect();
                let index = {
                    let mut log = record.lock().unwrap();
                    log.heard.push(Heard {
                        samples: clip.len(),
                        aborted: false,
                    });
                    log.busy += 1;
                    log.most = log.most.max(log.busy);
                    log.heard.len() - 1
                };
                let mut probe = [0; 1];
                let hung_up = tokio::select! {
                    () = tokio::time::sleep(delay) => false,
                    read = socket.read(&mut probe) => matches!(read, Ok(0) | Err(_)),
                };
                {
                    let mut log = record.lock().unwrap();
                    log.busy -= 1;
                    log.heard[index].aborted = hung_up;
                }
                if hung_up {
                    return;
                }
                let verbose = body[..at]
                    .windows(12)
                    .any(|w| w == b"verbose_json");
                let text = answer(&clip);
                let json = match confidence {
                    Some(confidence) if verbose => serde_json::json!({
                        "text": text,
                        "segments": [{"text": text, "avg_logprob": confidence(&clip), "no_speech_prob": 1e-9}],
                    }),
                    _ => serde_json::json!({ "text": text }),
                }
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = socket.get_mut().write_all(response.as_bytes()).await;
            });
        }
    });
    log
}

fn fake_whisper(listener: TcpListener, delay: Duration) -> Arc<std::sync::Mutex<Recognizer>> {
    fake_recognizer(listener, delay, heard_as)
}

// What `fake_whisper` answers: a sentence naming the clip's length.
fn heard_as(clip: &[i16]) -> String {
    format!("open the clip of {} samples please", clip.len())
}

fn quick_turns() -> fountaindive::control::ControlConfig {
    fountaindive::control::ControlConfig {
        early_asr_ms: 200,
        min_silence_ms: 800,
        min_speech_ms: 100,
        ..Default::default()
    }
}

// Local patch: a 2.2 s command with ordinary gaps between its words makes
// exactly one request, ~200 ms after the last word; its answer shows at once
// and becomes the final text the moment the pause is confirmed.
#[tokio::test]
async fn a_command_makes_one_early_request_and_its_answer_is_final_at_the_pause() {
    let (stt, listener) = local_base().await;
    let heard = fake_whisper(listener, Duration::from_millis(300));
    let (mic, pcm) = unbounded();
    let mut events = speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &quick_turns());
    let mut command = ambient().repeat(25);
    for _ in 0..5 {
        command.extend(tone(2500.0, 15)); // a 300 ms word
        command.extend(ambient().repeat(8)); // a 160 ms gap
    }
    command.extend(ambient().repeat(12)); // 400 ms after the last word
    mic.unbounded_send(command).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let Some(SpeechEvent::Partial(text)) = events.try_next().await.unwrap() else {
        panic!("the early answer is not shown as it arrives");
    };
    assert!(text.starts_with("open the clip of"));
    let confirmed = Instant::now();
    mic.unbounded_send(ambient().repeat(25)).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final(text.clone()))
    );
    let waited = confirmed.elapsed();
    assert!(waited < Duration::from_millis(50), "final after {waited:?}");
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechEnded)
    );
    drop(mic);
    assert_eq!(events.try_next().await.unwrap(), None);
    let heard = &heard.lock().unwrap().heard;
    assert_eq!(heard.len(), 1, "{heard:?}");
    assert!(!heard[0].aborted);
    assert_eq!(text, heard_as(&vec![0; heard[0].samples]));
}

// Local patch: speech resuming after a long pause cancels the request in
// flight; the next one, for the longer clip, waits for a longer pause than
// the one just made, and only its text is emitted.
#[tokio::test]
async fn resumed_speech_cancels_the_early_request_and_the_longer_clip_is_final() {
    let (stt, listener) = local_base().await;
    let heard = fake_whisper(listener, Duration::from_millis(300));
    let (mic, pcm) = unbounded();
    let mut events = speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &quick_turns());
    let word = tone(2500.0, 15);
    let first = [
        ambient().repeat(25),
        word.clone(),
        ambient().repeat(8),
        word.clone(),
        ambient().repeat(20), // a 400 ms pause: an early request goes out
    ]
    .concat();
    mic.unbounded_send(first).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    // Let the first request reach the recognizer (its answer takes 300 ms).
    assert!(
        tokio::time::timeout(Duration::from_millis(100), events.next())
            .await
            .is_err()
    );
    assert_eq!(heard.lock().unwrap().heard.len(), 1);
    mic.unbounded_send([word.clone(), ambient().repeat(20)].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Partial(String::new()))
    );
    // 400 ms is no longer enough: this speaker already paused that long.
    assert!(
        tokio::time::timeout(Duration::from_millis(400), events.next())
            .await
            .is_err()
    );
    assert_eq!(heard.lock().unwrap().heard.len(), 1);
    mic.unbounded_send(ambient().repeat(5)).unwrap();
    let Some(SpeechEvent::Partial(text)) = events.try_next().await.unwrap() else {
        panic!("no early answer for the longer clip");
    };
    mic.unbounded_send(ambient().repeat(20)).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final(text.clone()))
    );
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechEnded)
    );
    drop(mic);
    assert_eq!(events.try_next().await.unwrap(), None);
    let heard = &heard.lock().unwrap().heard;
    assert_eq!(heard.len(), 2, "{heard:?}");
    assert!(heard[0].aborted && !heard[1].aborted, "{heard:?}");
    assert!(heard[1].samples > heard[0].samples);
    assert_eq!(text, heard_as(&vec![0; heard[1].samples]));
}

#[tokio::test]
async fn microphone_eof_does_not_promote_a_speculative_command() {
    let (stt, listener) = local_base().await;
    let (mic, pcm) = unbounded();
    let mut events =
        speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &Default::default());
    mic.unbounded_send([vec![2100; 3200], vec![0; 4000]].concat())
        .unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    let (_, partial) = tokio::join!(
        reply(
            &listener,
            true,
            "200 OK",
            r#"{"text":"remember unfinished"}"#
        ),
        events.try_next()
    );
    assert_eq!(
        partial.unwrap(),
        Some(SpeechEvent::Partial("remember unfinished".into()))
    );
    drop(mic);
    while let Some(event) = events.try_next().await.unwrap() {
        assert!(
            !matches!(event, SpeechEvent::Final(_)),
            "unexpected commit at EOF"
        );
    }
}

// Local patch: transcript-stability endpointing with a stand-in recognizer.
// "Music" here never lets the level fall back far enough for an acoustic
// pause: 100 ms at 1,000 RMS, then 100 ms at 1,700 RMS, over and over (its
// beats hold a turn open but stay under the voiced level).
fn music(seconds: usize) -> Vec<i16> {
    (0..seconds * 5)
        .flat_map(|_| [tone(1000.0, 5), tone(1700.0, 5)])
        .flatten()
        .collect()
}

// A voice: 250 ms syllables at 6,000 RMS with 80 ms dips between them.
fn voice(seconds: usize) -> Vec<i16> {
    let syllable = [tone(6000.0, 12), tone(1000.0, 4)].concat();
    syllable.repeat(seconds * 50 / 16 + 1)[..seconds * 16_000].to_vec()
}

// What the stand-in recognizer hears: a word per 0.4 s of voice in the clip.
fn words_in(clip: &[i16]) -> usize {
    let loud = clip
        .chunks(BLOCK)
        .filter(|b| b.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / b.len() as f64 > 4000.0f64.powi(2))
        .count();
    loud / 20
}

fn says(clip: &[i16]) -> String {
    const WORDS: [&str; 30] = [
        "hey", "dive", "what's", "two", "plus", "two", "and", "then", "open", "the", "notes",
        "app", "and", "write", "down", "the", "answer", "for", "me", "please", "then", "read",
        "it", "back", "to", "me", "slowly", "and", "clearly", "thanks",
    ];
    WORDS[..words_in(clip).min(WORDS.len())].join(" ")
}

// Plays `audio` five times faster than real time, keeps the microphone
// open afterwards, and returns every event with how much audio had been
// played when it arrived.
async fn listen(
    stt: &dyn Speech,
    audio: Vec<i16>,
    config: &fountaindive::control::ControlConfig,
) -> Vec<(Duration, SpeechEvent)> {
    let (mic, pcm) = unbounded();
    // Three seconds of silence at the end, so every turn gets to end.
    let audio = [audio, vec![0; 3 * 16_000]].concat();
    let total = audio.len();
    let played = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = played.clone();
    let player = tokio::spawn(async move {
        for chunk in audio.chunks(5 * BLOCK) {
            mic.unbounded_send(chunk.to_vec()).unwrap();
            counter.fetch_add(chunk.len(), std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::future::pending::<()>().await;
    });
    let ctx = Ctx {
        deadline: Instant::now() + Duration::from_secs(60),
        ..context()
    };
    let mut events = speech::open_controlled(stt, ctx, pcm.boxed(), config);
    let mut heard = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_millis(500), events.try_next()).await {
            Ok(event) => {
                let event = event.unwrap().expect("speech ended early");
                let at = played.load(std::sync::atomic::Ordering::SeqCst);
                heard.push((Duration::from_micros(at as u64 * 1_000_000 / 16_000), event));
            }
            Err(_) if played.load(std::sync::atomic::Ordering::SeqCst) == total => break,
            Err(_) => {}
        }
    }
    player.abort();
    heard
}

fn finals(events: &[(Duration, SpeechEvent)]) -> Vec<(Duration, String)> {
    events
        .iter()
        .filter_map(|(at, e)| match e {
            SpeechEvent::Final(text) => Some((*at, text.clone())),
            _ => None,
        })
        .collect()
}

// Every turn that showed words ends in a final or is cleared (an empty
// partial, the explicit "that was background"); none is left hanging.
fn assert_no_partial_left_hanging(events: &[(Duration, SpeechEvent)]) {
    let mut showing = None;
    for (at, event) in events {
        match event {
            SpeechEvent::Partial(text) if text.trim().is_empty() => showing = None,
            SpeechEvent::Partial(text) => showing = Some((*at, text.clone())),
            SpeechEvent::Final(_) => showing = None,
            _ => {}
        }
    }
    assert!(showing.is_none(), "partial never resolved: {showing:?}\n{events:?}");
}

#[tokio::test]
async fn over_music_a_command_commits_once_its_transcript_stops_growing() {
    let (stt, listener) = local_base().await;
    let recognizer = fake_recognizer(listener, Duration::from_millis(20), says);
    let audio = [music(6), voice(3), music(6)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    let finals = finals(&events);
    assert_eq!(finals.len(), 1, "{events:?}");
    let (at, text) = &finals[0];
    assert_eq!(*text, says(&voice(3)));
    // 2 s after the last word in audio time, not at a 10 s bound.
    assert!(*at <= Duration::from_millis(11_100), "final at {at:?}");
    // The words were shown while the turn was open.
    assert!(events.iter().any(|(_, e)| matches!(e, SpeechEvent::Partial(t) if t.starts_with("hey"))));
    assert_eq!(recognizer.lock().unwrap().most, 1);
    assert_no_partial_left_hanging(&events);
}

// Local patch: follow-up from a live test. A short command heard in full by
// the first pass after it ended never grows; it commits on the next pass
// that agrees, not at a pause or the hard bound (music never lets one come).
#[tokio::test]
async fn over_music_a_short_command_heard_whole_commits_on_the_second_agreeing_pass() {
    let (stt, listener) = local_base().await;
    fake_recognizer(listener, Duration::from_millis(20), |clip| {
        if words_in(clip) >= 1 { "What's on my screen right now?" } else { "" }.into()
    });
    let audio = [music(6), voice(1), music(6)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    let finals = finals(&events);
    assert_eq!(finals.len(), 1, "{events:?}");
    let (at, text) = &finals[0];
    assert_eq!(text, "What's on my screen right now?");
    // Spoken until 7 s: the first pass after it may come up to 0.8 s later
    // and the agreeing one 0.8 s after that.
    assert!(*at <= Duration::from_millis(9_000), "final at {at:?}");
    assert_no_partial_left_hanging(&events);
}

#[tokio::test]
async fn a_transcript_that_keeps_growing_is_committed_only_at_the_hard_bound() {
    let (stt, listener) = local_base().await;
    let recognizer = fake_recognizer(listener, Duration::from_millis(20), says);
    let audio = [voice(11), music(4)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    let finals = finals(&events);
    assert!(!finals.is_empty(), "{events:?}");
    let (at, text) = &finals[0];
    assert!(*at >= Duration::from_secs(10), "committed early at {at:?}: {text}");
    assert!(text.split(' ').count() >= 15, "{text}");
    assert_eq!(recognizer.lock().unwrap().most, 1);
    assert_no_partial_left_hanging(&events);
}

#[tokio::test]
async fn music_heard_only_as_tags_never_becomes_a_command() {
    let (stt, listener) = local_base().await;
    // Slower than a pass interval: snapshots wait, never overlap.
    let recognizer = fake_recognizer(listener, Duration::from_millis(150), |_| " *upbeat music*\n".into());
    let events = listen(stt.as_ref(), music(25), &quick_turns()).await;
    assert!(finals(&events).is_empty(), "{events:?}");
    assert_no_partial_left_hanging(&events);
    let recognizer = recognizer.lock().unwrap();
    // Never two at once (and, since turns of music alone now end on their
    // own, possibly none).
    assert!(recognizer.most <= 1);
    // At most one pass per 0.8 s of open turn.
    assert!(recognizer.heard.len() <= 25 * 5 / 4, "{}", recognizer.heard.len());
}

#[tokio::test]
async fn music_guesses_that_change_from_pass_to_pass_are_never_committed() {
    let (stt, listener) = local_base().await;
    // What Whisper answers music with: a different guess each pass (passes
    // are 0.8 s apart, so each one falls on the next guess).
    fake_recognizer(listener, Duration::from_millis(20), |clip| {
        ["Thank you.", "Okay.", "so", "you"][clip.len() / 12_800 % 4].into()
    });
    let events = listen(stt.as_ref(), music(25), &quick_turns()).await;
    assert!(finals(&events).is_empty(), "{events:?}");
    assert_no_partial_left_hanging(&events);
}

#[tokio::test]
async fn the_same_music_guess_turn_after_turn_is_never_committed() {
    let (stt, listener) = local_base().await;
    // Whisper giving music the same short answer every time, from a server
    // that reports no confidence; no turn opens after idle room. The first
    // answer cannot be told from speech without that confidence (a Whisper
    // server drops it, see the knock test); every repeat is dropped.
    fake_recognizer(listener, Duration::from_millis(20), |_| "Thank you.".into());
    let events = listen(stt.as_ref(), music(30), &quick_turns()).await;
    assert!(finals(&events).len() <= 1, "{events:?}");
    assert_no_partial_left_hanging(&events);
}

// Local patch: follow-up from a live test. Two passes agreed on the first
// half of a sentence while its second half was still being spoken ("Create a
// text file on my desktop." / "that says good morning.", and "called
// hello.txt" lost between them). Agreement counts only once speech-level
// sound has stopped, and nothing falls between turns.
#[tokio::test]
async fn passes_that_agree_while_words_are_still_arriving_do_not_commit() {
    let (stt, listener) = local_base().await;
    // The recognizer lags: through the second half of the sentence it still
    // answers with the first half, as Whisper did live.
    fake_recognizer(listener, Duration::from_millis(20), |clip| {
        match words_in(clip) {
            0 => "",
            1..3 => "Create a",
            3..5 => "Create a text file on my desktop.",
            _ => "Create a text file on my desktop called hello.txt that says good morning.",
        }
        .into()
    });
    // The recognizer lags by the last second of the sentence: two passes
    // agree on its first half while the rest is still being spoken.
    let audio = [music(6), voice(2), voice(1), music(6)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    let finals = finals(&events);
    assert_eq!(finals.len(), 1, "{events:?}");
    assert_eq!(
        finals[0].1,
        "Create a text file on my desktop called hello.txt that says good morning."
    );
    assert_no_partial_left_hanging(&events);
}

// Local patch: Whisper's "Thank you." for a knock in a humming room. A short
// transcript is checked against Whisper's own confidence (low for its
// guesses at noise, measured on room-microphone clips) and dropped; the
// same words are then remembered as background.
fn loud_blocks(clip: &[i16]) -> usize {
    clip.chunks(BLOCK)
        .filter(|b| b.iter().map(|&s| f64::from(s).powi(2)).sum::<f64>() / b.len() as f64 > 2500.0f64.powi(2))
        .count()
}

#[tokio::test]
async fn a_short_guess_whisper_doubts_is_dropped_but_spoken_words_are_not() {
    let hum = |seconds: usize| tone(400.0, seconds * 50);
    let knock = || [tone(4000.0, 2), tone(400.0, 98)].concat();
    let doubt: fn(&[i16]) -> f64 = |clip| if loud_blocks(clip) >= 8 { -0.16 } else { -0.73 };
    let whisper = |stt_listener| {
        fake_whisper_with_confidence(stt_listener, Duration::from_millis(20), |_| "Thank you.".into(), Some(doubt))
    };
    let (stt, listener) = local_whisper().await;
    whisper(listener);
    let audio = [hum(2), knock(), knock(), knock(), knock(), knock(), hum(2)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    assert!(finals(&events).is_empty(), "{events:?}");
    assert_no_partial_left_hanging(&events);

    let (stt, listener) = local_whisper().await;
    whisper(listener);
    // About 0.6 s of voice: "Thank you" said near the laptop.
    let thanks = [tone(3000.0, 12), tone(400.0, 4), tone(3000.0, 14)].concat();
    let audio = [hum(2), thanks, hum(3)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    let finals = finals(&events);
    assert_eq!(finals.len(), 1, "{events:?}");
    assert_eq!(finals[0].1, "Thank you.");
}

// Local patch: knocks and shuffles after a command (each long enough to
// hold the turn, all well under the voice) kept the pause from completing,
// so the command waited for the 10 s bound. Once the voice has been gone for
// the pause plus 2 s, the turn ends.
#[tokio::test]
async fn room_bumps_after_a_command_do_not_hold_it_to_the_hard_bound() {
    let (stt, listener) = local_base().await;
    fake_recognizer(listener, Duration::from_millis(20), |clip| {
        if words_in(clip) > 0 { "Open calculator." } else { "" }.into()
    });
    let still = |blocks: usize| ambient().repeat(blocks);
    let bump = || [tone(1500.0, 5), still(20)].concat();
    let audio = [still(100), voice(2), bump().repeat(20), still(100)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    let finals = finals(&events);
    assert_eq!(finals.len(), 1, "{events:?}");
    assert_eq!(finals[0].1, "Open calculator.");
    // The voice ends at 4 s; the hard bound would have ended the turn at 12 s.
    assert!(finals[0].0 < Duration::from_millis(7_500), "{finals:?}");
    assert_no_partial_left_hanging(&events);
}

// Local patch: in a quiet room a short command is not checked again with
// verbose_json (which costs ~0.45 s more): one request, and the final as
// soon as the pause is confirmed.
#[tokio::test]
async fn in_a_quiet_room_a_short_command_needs_one_request() {
    let (stt, listener) = local_whisper().await;
    let heard = fake_whisper_with_confidence(
        listener,
        Duration::from_millis(20),
        |_| "Open calculator.".into(),
        Some(|_| -0.1),
    );
    let (mic, pcm) = unbounded();
    let mut events = speech::open_controlled(stt.as_ref(), context(), pcm.boxed(), &quick_turns());
    // Ambient at ~190 RMS (the MacBook microphone), then two words.
    let command = [
        ambient().repeat(25),
        tone(2500.0, 15),
        ambient().repeat(8),
        tone(2500.0, 15),
        ambient().repeat(20), // 400 ms after the last word
    ]
    .concat();
    mic.unbounded_send(command).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::SpeechStarted)
    );
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Partial("Open calculator.".into()))
    );
    let confirmed = Instant::now();
    mic.unbounded_send(ambient().repeat(25)).unwrap();
    assert_eq!(
        events.try_next().await.unwrap(),
        Some(SpeechEvent::Final("Open calculator.".into()))
    );
    assert!(confirmed.elapsed() < Duration::from_millis(50));
    assert_eq!(heard.lock().unwrap().heard.len(), 1);
}

// Local patch: ...but a knock in the same quiet room (far quieter than a
// voice at the microphone) is still checked, and Whisper's doubtful
// "Thank you." for it is dropped.
#[tokio::test]
async fn in_a_quiet_room_a_knock_is_still_checked() {
    let (stt, listener) = local_whisper().await;
    let heard = fake_whisper_with_confidence(
        listener,
        Duration::from_millis(20),
        |_| "Thank you.".into(),
        Some(|_| -0.8),
    );
    let still = |blocks: usize| ambient().repeat(blocks);
    let knock = [tone(1400.0, 2), tone(700.0, 12)].concat();
    let audio = [still(100), knock, still(100)].concat();
    let events = listen(stt.as_ref(), audio, &quick_turns()).await;
    assert!(finals(&events).is_empty(), "{events:?}");
    assert_no_partial_left_hanging(&events);
    assert!(heard.lock().unwrap().heard.len() >= 2);
}

// Local patch: measurement on generated clips against the local whisper.cpp
// server. Point FOUNTAINDIVE_SPEECH_CLIPS at a folder of 16 kHz mono WAVs:
// bed_*.wav (silence, hum, pink noise, music-like tones; no speech) and
// mix_<bed>_<Words_of_the_command>.wav (`say -o` rendered over the beds).
// Each is played in real time followed by 2 s of its own end; beds must give
// no final and mixes their command.
#[tokio::test]
#[ignore = "needs the local whisper.cpp server and FOUNTAINDIVE_SPEECH_CLIPS"]
async fn generated_beds_give_no_final_and_spoken_commands_still_commit() {
    let Some(dir) = std::env::var_os("FOUNTAINDIVE_SPEECH_CLIPS") else {
        eprintln!("skipped: FOUNTAINDIVE_SPEECH_CLIPS is not set");
        return;
    };
    let read = |path: &std::path::Path| -> Vec<i16> {
        let bytes = std::fs::read(path).unwrap();
        let at = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
        bytes[at..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect()
    };
    let profile = ProfileConfig {
        adapter: "openai-stt".into(),
        model: Some("whisper-1".into()),
        endpoint: Some("http://127.0.0.1:8178/v1".into()),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
    };
    let stt = speech::build(&profile, None).unwrap();
    let mut clips: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            name.ends_with(".wav")
                && ["bed_", "mix_", "roll_", "room_"].iter().any(|prefix| name.starts_with(prefix))
        })
        .collect();
    clips.sort();
    let mut wrong = Vec::new();
    for path in clips {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let audio = read(&path);
        let tail = audio[audio.len().saturating_sub(2 * 16_000)..].to_vec();
        let audio = [audio, tail].concat();
        let until = Instant::now() + Duration::from_millis(audio.len() as u64 / 16 + 4_000);
        let (mic, pcm) = unbounded();
        let ctx = Ctx {
            deadline: until + Duration::from_secs(30),
            ..context()
        };
        let mut events = speech::open_controlled(stt.as_ref(), ctx, pcm.boxed(), &quick_turns());
        let started = Instant::now();
        let feeder = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            for frame in audio.chunks(BLOCK) {
                tick.tick().await;
                if mic.unbounded_send(frame.to_vec()).is_err() {
                    break;
                }
            }
            std::future::pending::<()>().await;
        });
        let mut heard = Vec::new();
        let mut at = Vec::new();
        while let Ok(Some(event)) = tokio::time::timeout_at(until, events.try_next())
            .await
            .map(Result::unwrap)
        {
            if let SpeechEvent::Final(text) = event {
                heard.push(text.trim().to_owned());
                at.push(started.elapsed());
            }
        }
        feeder.abort();
        let plain = |text: &str| {
            text.to_lowercase()
                .chars()
                .map(|c| if c.is_alphanumeric() || c == ' ' { c } else { ' ' })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let ok = if let Some(rest) = name.strip_prefix("mix_") {
            let command = rest.split_once('_').unwrap().1.replace('_', " ");
            heard.len() == 1 && plain(&heard[0]) == plain(&command)
        } else if let Some(rest) = name.strip_prefix("room_") {
            // Real microphone audio (research/voice/mic-dump, stitched into
            // episodes): room_<ms the command ends>_<its words>. One final
            // must hold every word; how long after the speech it came is
            // reported.
            let (end, wanted) = rest.split_once('_').unwrap();
            let end = Duration::from_millis(end.parse().unwrap());
            let wanted: Vec<_> = wanted.split('_').map(str::to_owned).collect();
            let whole = heard.iter().zip(&at).find(|(text, _)| {
                let got = plain(text);
                let got: Vec<_> = got.split(' ').collect();
                wanted.iter().all(|w| got.contains(&w.as_str()))
            });
            match whole {
                Some((_, when)) => {
                    eprintln!("PICKUP {name}: {:?} after the command ended", when.saturating_sub(end));
                    true
                }
                None => false,
            }
        } else if let Some(rest) = name.strip_prefix("roll_") {
            // A sentence with a pause in it, in a room made noisy first: one
            // final, holding every word.
            heard.len() == 1 && plain(&heard[0]) == plain(&rest.replace('_', " "))
        } else {
            heard.is_empty()
        };
        eprintln!("CLIP {name}: {heard:?} {}", if ok { "ok" } else { "WRONG" });
        if !ok {
            wrong.push(name);
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

// Local patch: offline replay of real room audio with music playing, from
// research/voice/room-dump (FOUNTAINDIVE_DUMP_AUDIO). Needs the local
// whisper.cpp server on 127.0.0.1:8178, so it is ignored by default:
//   cargo test --release --test issue12_speech_vad_suite -- --ignored replay
// Each command clip (committed live at the 10 s bound or a late pause) is
// played in real time after 10 s of the same room's music, then followed by
// 3 s more of it. Where the speech ends inside each clip was found by
// transcribing growing prefixes of the clip (the last word first appears in
// full at 9.50 s, 7.50 s and 4.50 s) and by the level falling back to the
// music after it; it matches the live log's end-of-speech times.
#[tokio::test]
#[ignore = "needs the local whisper.cpp server and research/voice/room-dump"]
async fn replay_commands_over_music_commit_soon_after_the_last_word() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("research/voice/room-dump");
    if !dir.join("1797777969150-commit-10000ms.wav").exists() {
        eprintln!("skipped: the room recordings in {} are gone", dir.display());
        return;
    }
    let read = |name: &str| -> Vec<i16> {
        let bytes = std::fs::read(dir.join(name)).unwrap();
        let at = bytes.windows(4).position(|w| w == b"data").unwrap() + 8;
        bytes[at..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect()
    };
    let before = read("1797777969150-commit-10000ms.wav"); // music only
    let after = read("1797778019571-commit-10000ms.wav"); // music only
    let profile = ProfileConfig {
        adapter: "openai-stt".into(),
        model: Some("whisper-1".into()),
        endpoint: Some("http://127.0.0.1:8178/v1".into()),
        api_key_env: None,
        thinking: None,
        reasoning_effort: None,
        cache: None,
    };
    let stt = speech::build(&profile, None).unwrap();
    let config = fountaindive::control::ControlConfig {
        early_asr_ms: 200,
        min_silence_ms: 800,
        min_speech_ms: 100,
        ..Default::default()
    };
    for (clip, spoken_until_ms, expected) in [
        ("1797777979134-commit-10000ms.wav", 9_775, "2"),
        ("1797777995048-commit-10000ms.wav", 7_822, "monday"),
        ("1797778009672-commit-7920ms.wav", 4_830, "10"),
    ] {
        let audio = [before.clone(), read(clip), after[..3 * 16_000].to_vec()].concat();
        let spoken_until = before.len() + spoken_until_ms * 16;
        let (mic, pcm) = unbounded();
        let ctx = Ctx {
            deadline: Instant::now() + Duration::from_secs(120),
            ..context()
        };
        let mut events = speech::open_controlled(stt.as_ref(), ctx, pcm.boxed(), &config);
        let start = Instant::now();
        let feeder = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            for frame in audio.chunks(BLOCK) {
                tick.tick().await;
                if mic.unbounded_send(frame.to_vec()).is_err() {
                    break;
                }
            }
            // Keep the microphone open; the test ends the stream.
            std::future::pending::<()>().await;
        });
        let spoken_at = Duration::from_millis((spoken_until / 16) as u64);
        let mut finals = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(30), events.try_next()).await.map(Result::unwrap)
        {
            if let SpeechEvent::Final(text) = event {
                let at = start.elapsed();
                finals.push((at, text.clone()));
                let words = text.to_lowercase();
                if at > spoken_at && words.contains(expected) {
                    break;
                }
            }
            if start.elapsed() > spoken_at + Duration::from_secs(12) {
                break;
            }
        }
        feeder.abort();
        let found = finals
            .iter()
            .find(|(at, text)| *at > spoken_at && text.to_lowercase().contains(expected))
            .cloned();
        eprintln!("REPLAY {clip}: speech ends {spoken_at:?}; finals {finals:?}");
        let (at, _) = found.unwrap_or_else(|| panic!("{clip}: no final with {expected:?}: {finals:?}"));
        // The music before and after the command produced no final.
        assert_eq!(finals.len(), 1, "{clip}: {finals:?}");
        let latency = at - spoken_at;
        eprintln!("REPLAY {clip}: end of speech -> final {latency:?}");
        assert!(latency <= Duration::from_millis(2_000), "{clip}: {latency:?}");
    }
}
