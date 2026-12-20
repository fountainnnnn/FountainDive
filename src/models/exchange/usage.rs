//! A binding shares one account across all roles. Only capped, billable
//! HTTP requests need to wait for the previous attempt's final usage.
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::{Mutex, MutexGuard};

pub use crate::models::catalog::{SessionMeter, SpendReservation};
use crate::models::{
    ModelError, ResolvedRoute, Tariff,
    brain::{Usage, UsageMeter, anthropic, ollama},
};

#[derive(Clone, Default)]
pub(in crate::models) struct Billing(Option<Arc<Account>>);

struct Account {
    route: ResolvedRoute,
    meter: SessionMeter,
    pending: Arc<Mutex<()>>,
}

impl Billing {
    pub(in crate::models) fn new(
        route: &ResolvedRoute,
        meter: &SessionMeter,
        pending: &Arc<Mutex<()>>,
    ) -> Self {
        Self(Some(Arc::new(Account {
            route: route.clone(),
            meter: meter.clone(),
            pending: pending.clone(),
        })))
    }

    pub(in crate::models) fn route(&self) -> Option<&ResolvedRoute> {
        self.0.as_ref().map(|a| &a.route)
    }

    pub(in crate::models) fn reserve(&self) -> Result<(), ModelError> {
        if let Some(a) = &self.0 {
            a.meter.reserve(&a.route)?;
        }
        Ok(())
    }

    pub(in crate::models) async fn reserve_http(
        &self,
    ) -> Result<Option<MutexGuard<'_, ()>>, ModelError> {
        let guard = match &self.0 {
            Some(a)
                if a.meter.limit().is_some()
                    && matches!(
                        a.route.tariff,
                        Some(Tariff::Flat { .. } | Tariff::Modality { .. })
                    ) =>
            {
                Some(a.pending.lock().await)
            }
            _ => None,
        };
        self.reserve()?;
        Ok(guard)
    }

    pub(in crate::models) fn settle(&self, usage: &Usage) {
        if let Some(a) = &self.0 {
            a.meter.settle(&a.route, usage);
        }
    }

    pub(in crate::models) fn settle_usage(&self, report: &Value) {
        if self.0.is_some() {
            let usage = UsageMeter::default();
            usage.record(report);
            self.settle(&usage.snapshot());
        }
    }

    pub(in crate::models) fn gateway_usage(&self, meter: Option<&UsageMeter>, value: &Value) {
        let batch = value
            .as_array()
            .map_or_else(|| std::slice::from_ref(value), Vec::as_slice);
        for event in batch {
            if let Some(report) = event.get("usage").filter(|v| v.is_object()) {
                if let Some(meter) = meter {
                    meter.record(report);
                }
                self.settle_usage(report);
            }
        }
    }

    pub(in crate::models) fn settle_json(&self, response: &Value) {
        if let Some(metadata) = response.get("usageMetadata") {
            self.settle_usage(&gemini_usage(metadata));
        } else if response.get("eval_count").is_some() {
            self.settle_usage(&ollama::usage(response));
        } else if let Some(report) = response.get("usage").filter(|v| v.is_object()) {
            if report.get("cache_read_input_tokens").is_some()
                || report.get("cache_creation_input_tokens").is_some()
            {
                let mut report = report.clone();
                anthropic::usage(&mut report);
                self.settle_usage(&report);
            } else {
                self.settle_usage(report);
            }
        }
    }
}

pub(in crate::models) fn gemini_usage(usage: &Value) -> Value {
    let details = |items: &Value| {
        let mut counts = json!({});
        for item in items.as_array().into_iter().flatten() {
            let key = match item["modality"].as_str() {
                Some("TEXT") => "text_tokens",
                Some("AUDIO") => "audio_tokens",
                Some("IMAGE" | "VIDEO") => "image_tokens",
                _ => continue,
            };
            counts[key] = json!(
                counts[key]
                    .as_u64()
                    .unwrap_or_default()
                    .saturating_add(item["tokenCount"].as_u64().unwrap_or_default())
            );
        }
        counts
    };
    let mut input = details(&usage["promptTokensDetails"]);
    input["cached_tokens"] = usage["cachedContentTokenCount"].clone();
    input["cached_tokens_details"] = details(&usage["cacheTokensDetails"]);
    let output = usage["responseTokenCount"].as_u64().unwrap_or_else(|| {
        usage["candidatesTokenCount"]
            .as_u64()
            .unwrap_or_default()
            .saturating_add(usage["thoughtsTokenCount"].as_u64().unwrap_or_default())
    });
    json!({"input_tokens":usage["promptTokenCount"], "input_tokens_details":input,
        "output_tokens":output,
        "output_tokens_details":details(usage.get("responseTokensDetails").unwrap_or(&usage["candidatesTokensDetails"]))})
}
