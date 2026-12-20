use fountaindive::i18n::{I18nCatalog, Locale, MsgKey};
use fountaindive::{
    models::brain::Usage,
    telemetry::{
        HistoryRecord, JsonlLedger, TelemetryEvent, TelemetrySink, UsageRecord, quote_micro_usd,
    },
};
use serde_json::json;
use std::{
    fs,
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};

#[test]
fn os_tags_and_catalog_cover_all_locales() {
    use MsgKey::*;
    for (tag, locale, ready) in [
        ("unknown", Locale::En, "Ready"),
        ("zh_CN.UTF-8", Locale::ZhCn, "就绪"),
        ("ja-JP", Locale::Ja, "待機中"),
        ("ko-KR", Locale::Ko, "준비됨"),
        ("es-ES", Locale::Es, "Listo"),
        ("pt_BR", Locale::PtBr, "Pronto"),
    ] {
        let catalog = I18nCatalog::from_tag(tag);
        assert_eq!(catalog.locale, locale);
        if locale != Locale::En {
            assert_eq!(
                serde_json::from_value::<Locale>(tag.into()).unwrap(),
                locale
            );
        }
        assert_eq!(serde_json::to_value(locale).unwrap(), locale.tag());
        assert_eq!(
            serde_json::from_value::<Locale>(locale.tag().into()).unwrap(),
            locale
        );
        assert_eq!(catalog.text(Ready), ready);
        assert_eq!(catalog.text(Confirm), catalog.text(BtnConfirm));
        assert_eq!(catalog.text(Cancel), catalog.text(BtnCancel));
        for &key in MsgKey::ALL {
            let text = catalog.text(key);
            let en = I18nCatalog::new(Locale::En).text(key);
            assert!(
                !text.trim().is_empty() && !text.contains(['`', '—', '!', '！']),
                "{locale:?} {key:?}"
            );
            assert_eq!(
                text.matches('{').count(),
                en.matches('{').count(),
                "{locale:?} {key:?}"
            );
            assert_eq!(
                text.matches('}').count(),
                en.matches('}').count(),
                "{locale:?} {key:?}"
            );
        }
        assert!(catalog.format_auto_cancel(17).contains("17"));
    }
}

#[test]
fn shaped_prompts_resize_and_wrap_without_losing_text() {
    use cosmic_text::{FontSystem, fontdb};
    use fountaindive::i18n::{measure_button_size, measure_width, wrap_text};
    let mut font_sets = vec![
        FontSystem::new(),
        FontSystem::new_with_locale_and_db("en".into(), fontdb::Database::new()),
    ];
    let latin_only = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf";
    if std::path::Path::new(latin_only).exists() {
        let mut db = fontdb::Database::new();
        db.load_font_file(latin_only).unwrap();
        font_sets.push(FontSystem::new_with_locale_and_db("en".into(), db));
    }
    for mut fonts in font_sets {
        let ascii = measure_width(&mut fonts, "Allow", 16.);
        let english = I18nCatalog::default().text(MsgKey::ModeGuide);
        let ascii_estimate = english.len() as f32 * 8.;
        for locale in [Locale::ZhCn, Locale::Ja, Locale::Es, Locale::PtBr] {
            let label = I18nCatalog::new(locale).text(MsgKey::ModeGuide);
            assert!(
                measure_width(&mut fonts, label, 16.) > ascii_estimate,
                "{locale:?}"
            );
        }
        for locale in Locale::ALL {
            let prompt = I18nCatalog::new(locale).text(MsgKey::ErrDrift);
            let width = measure_width(&mut fonts, prompt, 16.);
            assert!(width > ascii * 2.);
            assert_eq!(
                measure_button_size(&mut fonts, prompt, 16., 8., ascii, 30.),
                (width + 16., 30.)
            );
            let (lines, height) = wrap_text(&mut fonts, prompt, 16., width / 2.);
            assert!(lines.len() > 1 && height >= 32.);
            assert_eq!(lines.concat(), prompt);
        }
        assert_eq!(wrap_text(&mut fonts, "a\n\nb", 16., 100.).0, ["a", "", "b"]);
    }
}

#[test]
fn prices_respect_cache_modalities_and_unknown_routes() {
    use fountaindive::telemetry::pricing::format_cost;
    let usage = Usage {
        input_tokens: 1000,
        cached_input_tokens: 400,
        output_tokens: 100,
        ..Default::default()
    };
    assert_eq!(quote_micro_usd("openai", "gpt-4o", &usage), Some(3000));
    assert_eq!(quote_micro_usd("openai", "gpt-5", &usage), Some(1800));
    let split = Usage {
        text_input_tokens: 1000,
        audio_input_tokens: 1000,
        image_input_tokens: 1000,
        text_output_tokens: 1000,
        audio_output_tokens: 1000,
        ..Default::default()
    };
    assert_eq!(
        quote_micro_usd("gemini", "gemini-4-live", &split),
        Some(21250)
    );
    assert_eq!(
        quote_micro_usd("qwen", "qwen3.8-omni-flash-realtime", &split),
        Some(3960)
    );
    for model in ["deepseek-chat", "deepseek-reasoner"] {
        let full = Usage {
            cached_input_tokens: 0,
            ..usage
        };
        assert!(
            quote_micro_usd("deepseek", model, &usage).unwrap()
                < quote_micro_usd("deepseek", model, &full).unwrap()
        );
    }
    for provider in ["ollama", "vlx", "local", "sglang-omni"] {
        assert_eq!(quote_micro_usd(provider, "custom", &usage), Some(0));
    }
    for (provider, model) in [
        ("custom", "gpt-5"),
        ("openai", "gpt-5-unknown"),
        ("gemini", "unknown"),
        ("qwen", "unknown"),
        ("deepseek", "unknown"),
    ] {
        assert_eq!(quote_micro_usd(provider, model, &usage), None);
    }
    assert_eq!(format_cost(0, true), "Unknown");
    assert_eq!(format_cost(1234567, false), "$1.234567");
    assert!(format_cost(123, true).contains("Unknown"));
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn sample(timestamp_ms: u64) -> UsageRecord {
    UsageRecord::from_brain_usage(
        timestamp_ms,
        "brain",
        "openai",
        "gpt-4o",
        Usage {
            input_tokens: 60,
            text_input_tokens: 10,
            image_input_tokens: 20,
            audio_input_tokens: 30,
            cached_input_tokens: 8,
            cached_image_input_tokens: 8,
            output_tokens: 12,
            text_output_tokens: 7,
            audio_output_tokens: 5,
            frames_skipped: 2,
            images_sent: 3,
            ..Default::default()
        },
        4000,
        1,
    )
}

#[test]
fn daily_utc_files_are_private_append_only_and_skip_corrupt_lines() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("telemetry");
    let ledger = JsonlLedger::new(base.clone()).unwrap();
    for ms in [1_709_251_199_999, 1_709_251_200_000, 1_709_251_200_001] {
        ledger.record(TelemetryEvent::Usage(sample(ms))).unwrap();
    }
    assert!(base.join("usage-2024-02-29.jsonl").is_file());
    let path = base.join("usage-2024-03-01.jsonl");
    let data = fs::read_to_string(&path).unwrap();
    let rows: Vec<UsageRecord> = data
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows, [sample(1_709_251_200_000), sample(1_709_251_200_001)]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (p, mode) in [(&base, 0o700), (&path, 0o600)] {
            assert_eq!(fs::metadata(p).unwrap().permissions().mode() & 0o777, mode);
        }
    }
    fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(b"{}\ninvalid\n\xff\n{")
        .unwrap();
    ledger
        .record(TelemetryEvent::Usage(sample(1_709_251_200_002)))
        .unwrap();
    assert_eq!(ledger.usage_records(usize::MAX).unwrap().len(), 4);
    assert!(ledger.usage_records(1).unwrap().is_empty());
}

#[test]
fn aggregate_splits_savings_and_unknowns_by_sorted_route() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = JsonlLedger::new(dir.path().into()).unwrap();
    let r = sample(now_ms());
    let unknown = UsageRecord {
        provider: "custom".into(),
        model: "future".into(),
        micro_usd: None,
        ..r.clone()
    };
    for record in [r.clone(), unknown, r.clone()] {
        ledger.record(TelemetryEvent::Usage(record)).unwrap();
    }
    let s = ledger.usage_summary(1).unwrap();
    assert_eq!(
        (
            s.records,
            s.input_tokens,
            s.text_input_tokens,
            s.image_input_tokens,
            s.audio_input_tokens,
            s.cached_tokens
        ),
        (3, 180, 30, 60, 90, 24)
    );
    assert_eq!(
        (s.output_tokens, s.text_output_tokens, s.audio_output_tokens),
        (36, 21, 15)
    );
    assert_eq!(
        (
            s.frames_skipped,
            s.images_sent,
            s.bytes_avoided,
            s.decider_calls_saved
        ),
        (6, 9, 12000, 3)
    );
    assert_eq!(s.known_micro_usd, 520);
    assert!(s.has_unknown_pricing);
    assert_eq!(s.by_route.len(), 2);
    assert_eq!(s.by_route[0].provider, "custom");
    assert!(s.by_route[0].has_unknown_pricing);
    assert_eq!(s.by_route[1].known_micro_usd, 520);
    assert_eq!(s.by_route[1].cached_tokens, 16);
}

#[test]
fn private_payloads_cannot_enter_usage_or_history() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = JsonlLedger::new(dir.path().into()).unwrap();
    let r = sample(now_ms());
    ledger.record(TelemetryEvent::Usage(r.clone())).unwrap();
    for secret in [
        "sk-live-secret",
        "AIzaSecret",
        "Bearer-token",
        "https://host",
        "Window title",
        "raw transcript",
        "data:image/png;base64,abc",
        "ghp_private",
        "iVBORw0KGgoSecret",
        &"a".repeat(256),
    ] {
        for field in ["model", "provider", "role"] {
            let mut bad = serde_json::to_value(&r).unwrap();
            bad[field] = json!(secret);
            assert!(
                ledger
                    .record(TelemetryEvent::Usage(serde_json::from_value(bad).unwrap()))
                    .is_err()
            );
        }
    }
    let path = fs::read_dir(dir.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(
        fs::read_to_string(path).unwrap(),
        format!("{}\n", serde_json::to_string(&r).unwrap())
    );
    for field in ["screenshot", "url", "transcript", "window_title"] {
        let mut raw = serde_json::to_value(&r).unwrap();
        raw[field] = json!("private");
        assert!(serde_json::from_value::<UsageRecord>(raw).is_err());
    }
    let step = json!({"version":1,"action":"click","descriptor":{"point":[0.1,0.8]},"display_ref":0,
        "offset_ms":5,"disposition":"planned","confirmed":false,"dry_run":true});
    let id = uuid::Uuid::new_v4();
    let mut raw = json!({"timestamp_ms":now_ms(),"session_id":id,"generation_id":1,"turn_id":2,
        "state":"ready","elapsed_ms":60,"steps":[step,step]});
    for (field, value) in [
        ("screenshot", json!([1])),
        ("text", json!("secret")),
        ("descriptor", json!({"point":[1.1,0]})),
        ("offset_ms", json!(4)),
    ] {
        let mut bad = raw.clone();
        bad["steps"][1][field] = value;
        assert!(serde_json::from_value::<HistoryRecord>(bad).is_err());
    }
    for offset in [20, 10] {
        raw["steps"][1]["offset_ms"] = json!(offset);
        raw["timestamp_ms"] = json!(now_ms() / 86400000 * 86400000 + offset);
        ledger
            .record(TelemetryEvent::History(
                serde_json::from_value(raw.clone()).unwrap(),
            ))
            .unwrap();
    }
    assert_eq!(ledger.history_records(1).unwrap().len(), 2);
    assert_eq!(
        ledger.find_history_steps(id).unwrap().unwrap().steps()[1].offset_ms,
        20
    );
    assert!(
        ledger
            .find_history_steps(uuid::Uuid::new_v4())
            .unwrap()
            .is_none()
    );
}

#[test]
fn concurrent_appends_preserve_every_record() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = JsonlLedger::new(dir.path().into()).unwrap();
    let start = now_ms();
    std::thread::scope(|scope| {
        for writer in 0..4 {
            let ledger = &ledger;
            scope.spawn(move || {
                for index in 0..16 {
                    ledger
                        .record(TelemetryEvent::Usage(sample(start - writer * 16 - index)))
                        .unwrap();
                }
            });
        }
    });
    let mut timestamps: Vec<_> = ledger
        .usage_records(2)
        .unwrap()
        .into_iter()
        .map(|row| row.timestamp_ms)
        .collect();
    timestamps.sort_unstable();
    assert_eq!(timestamps, (start - 63..=start).collect::<Vec<_>>());
}

#[test]
fn ollama_modality_only_totals_and_real_savings_survive_ledger_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let ledger = JsonlLedger::new(dir.path().into()).unwrap();
    let row = UsageRecord::from_brain_usage(
        now_ms(),
        "brain",
        "ollama",
        "local",
        Usage {
            text_input_tokens: 21,
            text_output_tokens: 5,
            ..Default::default()
        },
        840,
        2,
    );
    assert_eq!((row.input_tokens, row.output_tokens), (21, 5));
    ledger.record(TelemetryEvent::Usage(row)).unwrap();
    let summary = ledger.usage_summary(1).unwrap();
    let r = &summary.by_route[0];
    assert_eq!(
        (
            r.input_tokens,
            r.output_tokens,
            r.bytes_avoided,
            r.decider_calls_saved
        ),
        (21, 5, 840, 2)
    );
    assert_eq!(
        (
            summary.input_tokens,
            summary.output_tokens,
            summary.bytes_avoided,
            summary.decider_calls_saved
        ),
        (21, 5, 840, 2)
    );
}
