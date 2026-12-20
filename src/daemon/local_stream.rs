//! Generic local task streams and Codex App Server on stdio.
use crate::config::{UplinkConfig, UplinkKind};

use super::uplink::{Session, Steering, invalid};
use crate::control::CommandOutcome;
use serde_json::{Value, json};
use std::io;

pub fn codex_app_server() -> UplinkConfig {
    UplinkConfig {
        enabled: false,
        kind: UplinkKind::CodexAppServer,
        executable: "codex".into(),
        argv: vec!["app-server".into()],
    }
}

/// One job per process. Each JSON line carries the same job_ref. The agent
/// consumes prompt/steer (text) and cancel, emits progress (message) and
/// finished (snake_case CommandOutcome). EOF alone never signals success.
pub(super) async fn run(s: &mut Session<'_>, text: String) -> io::Result<CommandOutcome> {
    s.steering = Steering::Local;
    s.cancel = Some(json!({"type":"cancel","job_ref":s.job}));
    s.send(json!({"type":"prompt","job_ref":s.job,"text":text}))
        .await?;
    loop {
        let frame = s.read().await?;
        if frame["job_ref"] != json!(s.job) {
            continue;
        }
        match frame["type"].as_str() {
            Some("progress") => s.progress(&frame["message"]),
            Some("finished") => return Ok(serde_json::from_value(frame["outcome"].clone())?),
            _ => return Err(invalid()),
        }
    }
}

async fn codex_frame(s: &mut Session<'_>) -> io::Result<Value> {
    loop {
        let frame = s.read().await?;
        if frame.get("error").is_some() {
            return Err(invalid());
        }
        if frame.get("id").is_some() && frame.get("method").is_some() {
            // Codex approval requests do not offer ACP option IDs.
            s.send(
                json!({"id":frame["id"],"error":{"code":-32601,"message":"Unsupported method"}}),
            )
            .await?;
            continue;
        }
        return Ok(frame);
    }
}

async fn result(s: &mut Session<'_>, id: u64) -> io::Result<Value> {
    loop {
        let frame = codex_frame(s).await?;
        if frame["id"] == id {
            return frame.get("result").cloned().ok_or_else(invalid);
        }
    }
}

pub(super) async fn run_codex(s: &mut Session<'_>, text: String) -> io::Result<CommandOutcome> {
    s.send(json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"fountaindive","title":"FountainDive","version":env!("CARGO_PKG_VERSION")}}})).await?;
    result(s, 1).await?;
    s.send(json!({"method":"initialized"})).await?;
    s.send(json!({"id":2,"method":"thread/start","params":{}}))
        .await?;
    let reply = result(s, 2).await?;
    let thread = reply["thread"]["id"].as_str().ok_or_else(invalid)?;
    s.send(json!({"id":3,"method":"turn/start","params":{"threadId":thread,"input":[{"type":"text","text":text}]}})).await?;
    let reply = result(s, 3).await?;
    let turn = reply["turn"]["id"].as_str().ok_or_else(invalid)?;
    s.cancel =
        Some(json!({"id":4,"method":"turn/interrupt","params":{"threadId":thread,"turnId":turn}}));
    s.steering = Steering::Codex {
        thread: thread.into(),
        turn: turn.into(),
    };
    while let Some(text) = s.queue.pop_front() {
        s.steer(text).await?;
    }
    loop {
        let frame = codex_frame(s).await?;
        let p = &frame["params"];
        if p["threadId"] != thread {
            continue;
        }
        match frame["method"].as_str() {
            Some("item/agentMessage/delta") if p["turnId"] == turn => s.progress(&p["delta"]),
            Some("turn/completed") if p["turn"]["id"] == turn => {
                return Ok(match p["turn"]["status"].as_str() {
                    Some("completed") => CommandOutcome::Completed,
                    Some("interrupted") => CommandOutcome::Cancelled,
                    _ => CommandOutcome::Failed,
                });
            }
            _ => {}
        }
    }
}
