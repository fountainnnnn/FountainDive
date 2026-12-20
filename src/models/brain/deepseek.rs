//! The wire API takes thinking at the top level. A mode is immutable for
//! the lifetime of the client and its transcript store.
use serde_json::{Value, json};

use super::{ModelError, ProfileConfig};

#[derive(Clone)]
pub(in crate::models) enum Mode {
    Fast,
    Reasoning { effort: String },
}

impl Mode {
    pub fn new(profile: &ProfileConfig) -> Self {
        if profile.thinking == Some(true) {
            Self::Reasoning {
                effort: profile
                    .reasoning_effort
                    .clone()
                    .unwrap_or_else(|| "low".into()),
            }
        } else {
            Self::Fast
        }
    }

    pub fn configure(&self, request: &mut Value) {
        if request["stream"] != false {
            request["stream_options"] = json!({"include_usage":true});
        }
        match self {
            Self::Fast => request["thinking"] = json!({"type":"disabled"}),
            Self::Reasoning { effort } => {
                request["thinking"] = json!({"type":"enabled"});
                request["reasoning_effort"] = json!(effort);
            }
        }
    }

    pub fn remember(
        &self,
        assistant: &mut Value,
        reasoning: Option<String>,
    ) -> Result<(), ModelError> {
        if matches!(self, Self::Reasoning { .. }) {
            // All requests carry tools, so this also applies to plain answers.
            let raw = reasoning
                .ok_or_else(|| ModelError::Protocol("Missing DeepSeek reasoning_content".into()))?;
            assistant["reasoning_content"] = Value::String(raw);
        }
        Ok(())
    }
}
