//! The ws plugin host. This crate sits above `ws-core`; plugins never depend on it.
//!
//! This first slice has no process spawning: discovery, hash-pinned grants,
//! the consent state machine and the audit log.

pub mod audit;
pub mod consent;
pub mod grants;
pub mod paths;
pub mod policy;
pub mod registry;
pub mod sandbox;

mod fsutil;
