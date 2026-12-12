//! Types shared by the ws plugin host and by plugins.
//!
//! This crate is deliberately dependency-light and never depends on `ws-core`.

pub mod manifest;
pub mod permission;
pub mod protocol;
pub mod session;

pub use manifest::{CommandSpec, Limits, Manifest, ManifestError, PermissionSet};
pub use permission::{method_permission, Gate, Permission, PermissionError, Risk, WsPermission};
pub use protocol::{
    ErrorCode, Message, ProtocolError, Request, Response, RpcError, PROTOCOL_VERSION,
};
