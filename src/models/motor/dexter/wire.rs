//! v106 maps. JPEG payloads must be MessagePack bin, never arrays of integers.
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

use crate::models::{ModelError, motor::telemetry::Cache};

pub(super) const VERSION: u32 = 106;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct View {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Request<'a> {
    Config {
        protocol_version: u32,
        platform: &'static str,
        package_version: &'static str,
        features: [&'static str; 0],
    },
    View {
        display: View,
        wanted: View,
    },
    Warmup {
        #[serde(with = "serde_bytes")]
        frame: &'a [u8],
    },
    SessionBegin {
        session_id: &'a str,
    },
    Instruction {
        session_id: &'a str,
        frame_id: u64,
        text: &'a str,
    },
    Obs {
        session_id: &'a str,
        frame_id: u64,
        observation_id: u64,
        t: f64,
        state: [f64; 5],
        request: bool,
        #[serde(with = "serde_bytes")]
        frame: &'a [u8],
    },
    SessionEnd {
        session_id: &'a str,
    },
}

#[derive(Deserialize)]
pub(super) struct Config {
    pub protocol_version: u32,
    pub model: Option<String>,
    pub control_hz: u32,
    pub image_schedule: Schedule,
    pub play: Play,
    pub combine: Combine,
}

#[derive(Deserialize)]
pub(super) struct Schedule {
    pub request_stride: u64,
    pub image_on_every_capture: bool,
}

#[derive(Deserialize)]
pub(super) struct Combine {
    pub name: String,
}

#[derive(Deserialize)]
pub(super) struct Play {
    pub button_threshold: f64,
    pub scroll_threshold: f64,
    pub scroll_gain: f64,
    pub cursor_deadzone: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    None,
    Complete,
    Impossible,
}

#[derive(Deserialize)]
pub(super) struct Actions {
    pub session_id: String,
    pub old_frame_id: Option<u64>,
    pub read_frame_id: u64,
    pub first_frame_id: u64,
    pub observation_id: Option<u64>,
    pub rows: [[f64; 5]; 4],
    pub inference_ms: f64,
    pub step_status: Option<Status>,
    pub cache: Option<Cache>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Reply {
    ServerConfig(Config),
    ViewSet {
        capture: View,
    },
    ViewRefused {
        reason: String,
    },
    WarmupDone,
    SessionReady {
        session_id: String,
    },
    ObsAck {
        session_id: String,
        frame_id: u64,
        observation_id: Option<u64>,
    },
    Actions(Actions),
    SessionEnded {
        session_id: String,
    },
    Keepalive,
}

pub(super) struct Socket(pub WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Socket {
    pub async fn send(&mut self, request: Request<'_>) -> Result<(), ModelError> {
        let packet = rmp_serde::to_vec_named(&request)
            .map_err(|_| ModelError::Protocol("Cannot encode v106 packet".into()))?;
        self.0
            .send(Message::Binary(packet.into()))
            .await
            .map_err(|_| ModelError::Transport("Cannot send v106 packet".into()))
    }

    pub async fn receive(&mut self) -> Result<Reply, ModelError> {
        loop {
            match self.0.next().await {
                Some(Ok(Message::Binary(bytes))) => {
                    let reply = rmp_serde::from_slice(&bytes).map_err(|err| {
                        ModelError::Protocol(format!("Invalid v106 packet: {err}"))
                    })?;
                    match reply {
                        Reply::Keepalive => continue,
                        Reply::ViewRefused { reason } => {
                            return Err(ModelError::Protocol(format!("view_refused: {reason}")));
                        }
                        _ => return Ok(reply),
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                Some(Ok(Message::Close(Some(close)))) => {
                    return Err(ModelError::Protocol(format!(
                        "VLA closed with code {}",
                        close.code
                    )));
                }
                Some(Ok(Message::Text(_) | Message::Frame(_))) => {
                    return Err(ModelError::Protocol("Expected binary MessagePack".into()));
                }
                _ => return Err(ModelError::Transport("VLA connection lost".into())),
            }
        }
    }
}
