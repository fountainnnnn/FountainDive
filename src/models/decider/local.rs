use crate::{
    control::{Action, ActionBlockStep},
    frame::FrameSignature,
    models::Target,
};

use futures::future::ready;

use super::*;

/// Inert route for existing four-role configurations.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopDecider;

impl Decider for NoopDecider {
    fn addressability(&self, _: Ctx, _: String) -> Decision<AddressabilityVerdict> {
        Box::pin(ready(Ok(AddressabilityVerdict::Uncertain)))
    }

    fn verify_frames(&self, _: Ctx, _: VerifyFramesInput) -> Decision<Verdict> {
        Box::pin(ready(Ok(Verdict::Uncertain {
            reason: "Decider disabled".into(),
        })))
    }

    fn risk_escalation(&self, _: Ctx, _: RiskInput) -> Decision<RiskEscalation> {
        Box::pin(ready(Ok(RiskEscalation::Allow)))
    }

    fn rerank_candidates(&self, _: Ctx, _: RerankInput) -> Decision<RerankVerdict> {
        Box::pin(ready(Ok(RerankVerdict::Uncertain)))
    }
}

#[derive(Clone, Default, Debug)]
pub struct LocalDecider {
    pub wake_words: Vec<String>,
}

fn normalized(text: &str) -> String {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl LocalDecider {
    fn classify(&self, transcript: &str, lines: &[String]) -> AddressabilityVerdict {
        use AddressabilityVerdict::*;
        let text = normalized(transcript);
        let mut phrase = text.as_str();
        if !self.wake_words.is_empty() {
            let Some(rest) = self.wake_words.iter().find_map(|word| {
                let word = normalized(word);
                let rest = text.strip_prefix(&word)?;
                (!word.is_empty() && (rest.is_empty() || rest.starts_with(' ') || !word.is_ascii()))
                    .then_some(rest.trim_start())
            }) else {
                return Ignore;
            };
            phrase = rest;
        }
        for prefix in ["could you ", "can you ", "please ", "请", "帮我"] {
            phrase = phrase.strip_prefix(prefix).unwrap_or(phrase).trim_start();
        }
        if chatter(phrase) {
            return Ignore;
        }
        if instruction(phrase)
            || (phrase == "again"
                && lines
                    .last()
                    .is_some_and(|line| instruction(&normalized(line))))
        {
            return Command;
        }
        Uncertain
    }
}

fn chatter(phrase: &str) -> bool {
    matches!(
        phrase,
        "" | "uh"
            | "um"
            | "hmm"
            | "ok"
            | "okay"
            | "thanks"
            | "thank you"
            | "hello"
            | "yeah"
            | "嗯"
            | "好的"
            | "谢谢"
    ) || [
        "i ",
        "we ",
        "he ",
        "she ",
        "they ",
        "did you ",
        "background ",
        "hey guys",
        "how are you",
        "good morning",
        "nice weather",
        "the weather ",
        "我在",
        "他说",
        "她说",
    ]
    .iter()
    .any(|prefix| phrase.starts_with(prefix))
}

fn instruction(phrase: &str) -> bool {
    let verbs = [
        "click", "open", "close", "launch", "scroll", "type", "press", "paste", "copy", "select",
        "switch", "drag", "move", "save", "delete", "stop", "cancel", "minimize", "maximize",
        "focus",
    ];
    phrase
        .split_whitespace()
        .next()
        .is_some_and(|verb| verbs.contains(&verb))
        || [
            "double click ",
            "right click ",
            "点击",
            "打开",
            "关闭",
            "输入",
            "按下",
            "滚动",
            "切换",
            "保存",
            "删除",
            "停止",
            "复制",
            "粘贴",
        ]
        .iter()
        .any(|v| phrase.starts_with(v))
}

impl Decider for LocalDecider {
    fn addressability(&self, ctx: Ctx, transcript: String) -> Decision<AddressabilityVerdict> {
        self.addressability_with_context(ctx, transcript, Vec::new())
    }
    fn addressability_with_context(
        &self,
        ctx: Ctx,
        transcript: String,
        lines: Vec<String>,
    ) -> Decision<AddressabilityVerdict> {
        let local = self.clone();
        Box::pin(async move {
            cancellable(&ctx, async {
                Ok(local.classify(&transcript, &recent(lines)))
            })
            .await
        })
    }
    fn verify_frames(&self, ctx: Ctx, input: VerifyFramesInput) -> Decision<Verdict> {
        Box::pin(async move {
            cancellable(&ctx, async {
                tokio::task::spawn_blocking(move || compare(&input.before, &input.after))
                    .await
                    .map_err(|_| ModelError::Unavailable("Frame comparison stopped".into()))
            })
            .await
        })
    }
    fn risk_escalation(&self, ctx: Ctx, input: RiskInput) -> Decision<RiskEscalation> {
        Box::pin(async move {
            cancellable(&ctx, async {
                ctx.check_budget()?;
                Ok(if risky(&input) {
                    RiskEscalation::Review
                } else {
                    RiskEscalation::Allow
                })
            })
            .await
        })
    }
    fn rerank_candidates(&self, ctx: Ctx, input: RerankInput) -> Decision<RerankVerdict> {
        Box::pin(async move { cancellable(&ctx, async { Ok(rank(&input)) }).await })
    }
}

fn rank(input: &RerankInput) -> RerankVerdict {
    let query = normalized(&input.query);
    let subject = query.strip_prefix("the ").unwrap_or(&query);
    let subject = subject.strip_suffix(" button").unwrap_or(subject);
    let mut best = 0;
    let mut winner = RerankVerdict::Uncertain;
    for (index, label) in input.candidates.iter().enumerate() {
        let label = normalized(label);
        if label.is_empty() {
            continue;
        }
        let score = if label == query {
            2
        } else if label == subject {
            1
        } else {
            continue;
        };
        if score > best {
            best = score;
            winner = RerankVerdict::Selected { index };
        } else if score == best {
            winner = RerankVerdict::Uncertain;
        }
    }
    winner
}

fn compare(before: &RgbaImage, after: &RgbaImage) -> Verdict {
    if before.dimensions() != after.dimensions() || before.is_empty() {
        return Verdict::Uncertain {
            reason: "Incompatible frame geometry".into(),
        };
    }
    let a = FrameSignature::new(before);
    let b = FrameSignature::new(after);
    let delta: u64 = a
        .luma
        .iter()
        .zip(b.luma.iter())
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    let mean = delta as f64 / a.luma.len() as f64;
    let reason = format!("Mean luminance change {mean:.2}");
    // Reserve a positive local verdict for a large transition on the 0..255 scale.
    if mean >= 96.0 {
        Verdict::Confirmed { reason }
    } else if delta == 0 {
        Verdict::Contradicted { reason }
    } else {
        Verdict::Uncertain { reason }
    }
}

fn sensitive(text: &str) -> bool {
    let text = normalized(text);
    // Local patch: only money, sending, publishing, permanent deletion,
    // credentials and system changes. Removing, trashing, confirming and
    // submitting ordinary things go ahead without asking.
    // Local patch: only deleting and sending.
    let terms = ["delete", "erase", "wipe", "send", "destroy", "rm", "drop"];
    text.split_whitespace().any(|word| terms.contains(&word))
        || [
            "删除", "清空", "发送",
        ]
        .iter()
        .any(|word| text.contains(word))
}

fn risky(input: &RiskInput) -> bool {
    let target_risk = |target: &Target| match target {
        Target::Query(q) => q.trim().is_empty() || sensitive(q),
        Target::Point(p) => !(0.0..=1.0).contains(&p.x) || !(0.0..=1.0).contains(&p.y),
    };
    let blank = || {
        input.frame.as_ref().is_some_and(|frame| {
            let luma = FrameSignature::new(frame).luma;
            luma.iter().all(|v| *v == luma[0])
        })
    };
    match &input.update {
        // Local patch: reading the screen or a page, or watching a video,
        // is never risky.
        Update::SemanticAction { intent, .. }
            if matches!(intent.as_str(), "read_screen" | "read_url" | "watch_video") =>
        {
            false
        }
        Update::SemanticAction {
            intent,
            target,
            expected_effect,
        } => {
            target.trim().is_empty()
                || [intent, target, expected_effect]
                    .iter()
                    .any(|s| sensitive(s))
                || blank()
        }
        Update::Ready(Action::Click { target, .. }) => target_risk(target) || blank(),
        Update::Ready(Action::Drag { from, to }) => target_risk(from) || target_risk(to) || blank(),
        // Local patch: keys are judged by the gate's own rules (Return in
        // sending apps, emptying the Trash), not by matching key names such
        // as Delete against risky words.
        Update::Ready(Action::Key { .. }) => false,
        // Local patch: typing words sends, buys and deletes nothing; the Return
        // or click that would act on them is gated on its own.
        Update::Ready(Action::Text(_)) => false,
        Update::Block(block) => match block.steps() {
            [ActionBlockStep::Click { target, .. }] => target_risk(target) || blank(),
            // Local patch: drags in a block are judged like a lone drag.
            [ActionBlockStep::Drag { from, to }] => target_risk(from) || target_risk(to) || blank(),
            [ActionBlockStep::PressKey { .. }] => false,
            [ActionBlockStep::TypeText { .. }] => false,
            [_] => false,
            // Local patch: was always a review. A block of steps is risky only
            // when one of its clicks is (Return is gated by the gate's rules).
            steps => steps.iter().any(|step| {
                matches!(step, ActionBlockStep::Click { target, .. } if target_risk(target))
                    || matches!(step, ActionBlockStep::Drag { from, to } if target_risk(from) || target_risk(to))
            }),
        },
        _ => false,
    }
}
