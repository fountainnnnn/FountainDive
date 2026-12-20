//! Local session contracts. The daemon owns grants and physical review stays in control.

pub mod acp;
pub mod ipc;
pub mod lifecycle;
pub mod local_stream;
mod server;
pub mod uplink;

pub use crate::control::GrantOwner;
pub use crate::host::IPC_PROTOCOL_VERSION;
pub use ipc::{
    DaemonIpc, IpcRequest, IpcResponse, LocalIpcClient, default_ipc_endpoint, spawn_ipc_server,
};
pub use lifecycle::{
    DaemonStatus, InstanceMetadata, RuntimeSettings, RuntimeSettingsPatch, UplinkInfo,
};
pub use server::DaemonServer;
pub use uplink::{
    AgentPermissionDecision, AgentPermissionRequest, JobRef, PromptReceipt, UplinkAdaptor,
    UplinkCapabilities, UplinkEvent,
};
