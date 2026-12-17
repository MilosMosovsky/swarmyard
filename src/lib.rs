//! Paceyard library crate: quota pacing, multi-provider readers, hub mailboxes,
//! cross-origin advisors, PreToolUse guards, installer, and MCP server.

pub mod advice;
pub mod advisor;
pub mod chooser;
pub mod cli;
pub mod config;
pub mod guard;
pub mod hub;
pub mod install;
pub mod pace;
pub mod provider;
pub mod push;
pub mod runner;
pub mod server;
pub mod skills;
pub mod store;

use std::future::Future;
use std::pin::Pin;

/// Canonical application / binary / MCP server name.
pub const APP_NAME: &str = "paceyard";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Environment variable names (PACEYARD_ prefix).
pub const TOKEN_ENV: &str = "PACEYARD_TOKEN";
pub const ADVISOR_ENV: &str = "PACEYARD_ADVISOR";
pub const DB_ENV: &str = "PACEYARD_DB";
pub const CONFIG_ENV: &str = "PACEYARD_CONFIG";

/// Boxed `Send` future used across async trait interfaces.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
