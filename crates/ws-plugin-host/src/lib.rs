//! The ws plugin host. This crate sits above `ws-core`; plugins never depend on it.
//!
//! This first slice has no process spawning: discovery, hash-pinned grants,
//! the consent state machine and the audit log.

pub mod api;
pub mod audit;
pub mod conn;
pub mod consent;
pub mod events;
pub mod gitops;
pub mod grants;
pub mod launch;
pub mod manage;
pub mod ops;
pub mod paths;
pub mod policy;
pub mod registry;
pub mod remotes;
pub mod runtime;
pub mod sandbox;
pub mod supervisor;
pub mod watch;

mod fsutil;
