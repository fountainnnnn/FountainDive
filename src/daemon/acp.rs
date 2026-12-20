//! ACP v1 over newline-delimited JSON-RPC. Presets require an installed agent.
use crate::config::{UplinkConfig, UplinkKind};

use super::{
    AgentPermissionDecision as Decision, AgentPermissionRequest, UplinkEvent,
    uplink::{Session, invalid},
};
use crate::control::CommandOutcome;
use serde_json::{Value, json};
use std::{collections::HashSet, io};

#[derive(Clone, Copy, Debug)]
pub enum AcpPreset {
    Codex,
    ClaudeCode,
    QwenCode,
    GeminiCli,
    QoderCli,
}

impl AcpPreset {
    pub fn from_binary_name(name: &str) -> Option<Self> {
        match name {
            "codex" | "codex-acp" => Some(Self::Codex),
            "claude" | "claude-agent-acp" => Some(Self::ClaudeCode),
            "qwen" => Some(Self::QwenCode),
            "gemini" => Some(Self::GeminiCli),
            "qodercli" => Some(Self::QoderCli),
            _ => None,
        }
    }

    pub fn argv_for_binary(name: &str) -> Vec<String> {
        Self::from_binary_name(name)
            .map(|preset| preset.config().argv)
            .unwrap_or_default()
    }

    pub fn config(self) -> UplinkConfig {
        let (executable, argv) = match self {
            Self::Codex => ("codex-acp", vec![]),
            Self::ClaudeCode => ("claude-agent-acp", vec![]),
            Self::QwenCode => ("qwen", vec!["--acp".into()]),
            Self::GeminiCli => ("gemini", vec!["--acp".into()]),
            Self::QoderCli => ("qodercli", vec!["--acp".into()]),
        };
        UplinkConfig {
            enabled: false,
            kind: UplinkKind::Acp,
            executable: executable.into(),
            argv,
        }
    }
}

pub(super) fn response(id: Value, decision: Decision) -> Value {
    let outcome = match decision {
        Decision::AllowOnce { option_id } | Decision::RejectOnce { option_id } => {
            json!({"outcome":"selected","optionId":option_id})
        }
        Decision::Cancelled => json!({"outcome":"cancelled"}),
    };
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}})
}

async fn permission(s: &mut Session<'_>, id: Value, p: &Value) -> io::Result<()> {
    if !(id.is_string() || id.is_i64() || id.is_u64()) {
        return Err(invalid());
    }
    if s.pending.is_some() {
        return s.send(response(id, Decision::Cancelled)).await;
    }
    let mut ids = HashSet::new();
    let mut req = AgentPermissionRequest {
        job_ref: s.job,
        // RPC IDs may repeat across turns. A prior display must never approve a new request.
        request_id: uuid::Uuid::new_v4().to_string(),
        title: p["toolCall"]["title"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .filter(|ch| !ch.is_control())
            .take(256)
            .collect(),
        allow_once: None,
        reject_once: None,
    };
    let mut ambiguous_allow = false;
    for option in p["options"].as_array().ok_or_else(invalid)? {
        let Some(key) = option["optionId"].as_str() else {
            return Err(invalid());
        };
        if key.trim().is_empty() || !ids.insert(key) {
            return s.send(response(id, Decision::Cancelled)).await;
        }
        match option["kind"].as_str() {
            Some("allow_once") => {
                if req.allow_once.is_some() {
                    ambiguous_allow = true;
                } else {
                    req.allow_once = Some(key.into());
                }
            }
            Some("reject_once") if req.reject_once.is_none() => req.reject_once = Some(key.into()),
            _ => {}
        }
    }
    if ambiguous_allow
        || req.title.trim().is_empty()
        || (req.allow_once.is_none() && req.reject_once.is_none())
    {
        return s.send(response(id, Decision::Cancelled)).await;
    }
    s.events
        .try_send(UplinkEvent::Permission(req.clone()))
        .map_err(|_| invalid())?;
    s.pending = Some((req, id));
    Ok(())
}

/// Own the negotiated ACP session and its monotonically increasing request IDs.
/// A call completes before the next prompt can consume a steering message.
pub(super) struct AcpClient<'a, 'b> {
    wire: &'a mut Session<'b>,
    session_id: Option<String>,
    next_id: u64,
}

impl AcpClient<'_, '_> {
    async fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        let s = &mut self.wire;
        self.next_id += 1;
        let id = self.next_id;
        s.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let frame = s.read().await?;
            if frame["jsonrpc"] != "2.0" {
                return Err(invalid());
            }
            let p = &frame["params"];
            let current =
                self.session_id.is_some() && p["sessionId"].as_str() == self.session_id.as_deref();
            match frame["method"].as_str() {
                Some("session/request_permission") if current => {
                    permission(s, frame["id"].clone(), p).await?;
                }
                Some("session/update") if current => {
                    let update = &p["update"];
                    match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => s.progress(&update["content"]["text"]),
                        Some("tool_call" | "tool_call_update") => s.progress(&update["title"]),
                        _ => {}
                    }
                }
                Some(_) if frame.get("id").is_some() => {
                    s.send(json!({
                        "jsonrpc":"2.0", "id":frame["id"],
                        "error":{"code":-32601,"message":"Unsupported method"}
                    }))
                    .await?;
                }
                None if frame["id"] == id => {
                    if s.pending.is_some() || frame.get("error").is_some() {
                        return Err(invalid());
                    }
                    return Ok(frame["result"].clone());
                }
                _ => {}
            }
        }
    }

    async fn initialize(&mut self) -> io::Result<()> {
        let init = self
            .call(
                "initialize",
                json!({"protocolVersion":1,"clientCapabilities":{}}),
            )
            .await?;
        if init["protocolVersion"] != 1 {
            return Err(invalid());
        }
        let session = self
            .call(
                "session/new",
                json!({"cwd":std::env::current_dir()?,"mcpServers":[]}),
            )
            .await?;
        let id = session["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(invalid)?;
        self.session_id = Some(id.into());
        self.wire.cancel =
            Some(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}));
        Ok(())
    }

    pub(super) async fn run(
        wire: &mut Session<'_>,
        mut text: String,
    ) -> io::Result<CommandOutcome> {
        let mut client = AcpClient {
            wire,
            session_id: None,
            next_id: 0,
        };
        tokio::time::timeout(std::time::Duration::from_secs(30), client.initialize()).await??;
        loop {
            let prompt =
                json!({"sessionId":client.session_id,"prompt":[{"type":"text","text":text}]});
            let result = client.call("session/prompt", prompt).await?;
            match result["stopReason"].as_str() {
                Some("end_turn") => match client.wire.queue.pop_front() {
                    Some(next) => text = next,
                    None => return Ok(CommandOutcome::Completed),
                },
                Some("cancelled") => return Ok(CommandOutcome::Cancelled),
                _ => return Ok(CommandOutcome::Failed),
            }
        }
    }
}
