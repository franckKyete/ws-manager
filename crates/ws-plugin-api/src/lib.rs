//! Types shared by the ws plugin host and by plugins.
//!
//! This crate is deliberately dependency-light and never depends on `ws-core`.

pub mod permission;

pub use permission::{method_gate, Gate, Permission, PermissionError, Risk, WsPermission};
