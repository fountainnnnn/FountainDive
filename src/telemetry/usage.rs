use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UsageRecord {
    pub timestamp_ms: u64,
    pub role: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub text_input_tokens: u64,
    pub image_input_tokens: u64,
    pub audio_input_tokens: u64,
    /// Subset of input tokens served from cache.
    pub cached_tokens: u64,
    pub cached_text_input_tokens: u64,
    pub cached_image_input_tokens: u64,
    pub cached_audio_input_tokens: u64,
    pub output_tokens: u64,
    pub text_output_tokens: u64,
    pub audio_output_tokens: u64,
    pub images_sent: u64,
    pub frames_skipped: u64,
    pub decider_calls_saved: u64,
    pub bytes_avoided: u64,
    pub retries: u64,
    pub rotations: u64,
    /// None means the route has no known price. Some(0) is measured zero cost.
    pub micro_usd: Option<u64>,
}

impl UsageRecord {
    pub fn from_brain_usage(
        timestamp_ms: u64,
        role: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        usage: crate::models::brain::Usage,
        bytes_avoided: u64,
        decider_calls_saved: u64,
    ) -> Self {
        let provider = provider.into();
        let model = model.into();
        let micro_usd = super::pricing::quote_micro_usd(&provider, &model, &usage);
        Self {
            timestamp_ms,
            role: role.into(),
            provider,
            model,
            input_tokens: usage.input_tokens,
            text_input_tokens: usage.text_input_tokens,
            image_input_tokens: usage.image_input_tokens,
            audio_input_tokens: usage.audio_input_tokens,
            cached_tokens: usage.cached_input_tokens,
            cached_text_input_tokens: usage.cached_text_input_tokens,
            cached_image_input_tokens: usage.cached_image_input_tokens,
            cached_audio_input_tokens: usage.cached_audio_input_tokens,
            output_tokens: usage.output_tokens,
            text_output_tokens: usage.text_output_tokens,
            audio_output_tokens: usage.audio_output_tokens,
            images_sent: usage.images_sent,
            frames_skipped: usage.frames_skipped,
            decider_calls_saved,
            bytes_avoided,
            retries: usage.retries,
            rotations: usage.rotations,
            micro_usd,
        }
        .with_totals()
    }

    /// Ollama can supply only modality counts. Explicit totals already
    /// include these tokens and can include additional unclassified tokens.
    pub(super) fn with_totals(mut self) -> Self {
        self.input_tokens = self.input_tokens.max(
            self.text_input_tokens
                .saturating_add(self.image_input_tokens)
                .saturating_add(self.audio_input_tokens),
        );
        self.output_tokens = self.output_tokens.max(
            self.text_output_tokens
                .saturating_add(self.audio_output_tokens),
        );
        self.cached_tokens = self.cached_tokens.max(
            self.cached_text_input_tokens
                .saturating_add(self.cached_image_input_tokens)
                .saturating_add(self.cached_audio_input_tokens),
        );
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderUsageSummary {
    pub role: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub bytes_avoided: u64,
    #[serde(default)]
    pub decider_calls_saved: u64,
    pub known_micro_usd: u64,
    pub has_unknown_pricing: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSummary {
    pub records: usize,
    pub input_tokens: u64,
    pub text_input_tokens: u64,
    pub image_input_tokens: u64,
    pub audio_input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub text_output_tokens: u64,
    pub audio_output_tokens: u64,
    pub images_sent: u64,
    pub frames_skipped: u64,
    pub decider_calls_saved: u64,
    pub bytes_avoided: u64,
    pub known_micro_usd: u64,
    pub has_unknown_pricing: bool,
    pub by_route: Vec<ProviderUsageSummary>,
}

impl UsageSummary {
    pub(super) fn aggregate(records: Vec<UsageRecord>) -> Self {
        let mut totals = Self {
            records: records.len(),
            ..Self::default()
        };
        let mut routes = std::collections::BTreeMap::new();
        for r in records {
            totals.input_tokens = totals.input_tokens.saturating_add(r.input_tokens);
            totals.text_input_tokens = totals.text_input_tokens.saturating_add(r.text_input_tokens);
            totals.image_input_tokens = totals
                .image_input_tokens
                .saturating_add(r.image_input_tokens);
            totals.audio_input_tokens = totals
                .audio_input_tokens
                .saturating_add(r.audio_input_tokens);
            totals.cached_tokens = totals.cached_tokens.saturating_add(r.cached_tokens);
            totals.output_tokens = totals.output_tokens.saturating_add(r.output_tokens);
            totals.text_output_tokens = totals
                .text_output_tokens
                .saturating_add(r.text_output_tokens);
            totals.audio_output_tokens = totals
                .audio_output_tokens
                .saturating_add(r.audio_output_tokens);
            totals.images_sent = totals.images_sent.saturating_add(r.images_sent);
            totals.frames_skipped = totals.frames_skipped.saturating_add(r.frames_skipped);
            totals.decider_calls_saved = totals
                .decider_calls_saved
                .saturating_add(r.decider_calls_saved);
            totals.bytes_avoided = totals.bytes_avoided.saturating_add(r.bytes_avoided);
            let route = routes
                .entry((r.role, r.provider, r.model))
                .or_insert_with_key(|(role, provider, model)| ProviderUsageSummary {
                    role: role.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    ..Default::default()
                });
            route.input_tokens = route.input_tokens.saturating_add(r.input_tokens);
            route.cached_tokens = route.cached_tokens.saturating_add(r.cached_tokens);
            route.output_tokens = route.output_tokens.saturating_add(r.output_tokens);
            route.bytes_avoided = route.bytes_avoided.saturating_add(r.bytes_avoided);
            route.decider_calls_saved = route
                .decider_calls_saved
                .saturating_add(r.decider_calls_saved);
            if let Some(cost) = r.micro_usd {
                route.known_micro_usd = route.known_micro_usd.saturating_add(cost);
                totals.known_micro_usd = totals.known_micro_usd.saturating_add(cost);
            } else {
                route.has_unknown_pricing = true;
                totals.has_unknown_pricing = true;
            }
        }
        totals.by_route = routes.into_values().collect();
        totals
    }
}
