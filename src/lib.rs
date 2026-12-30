//! Swarmyard library crate: quota pacing, multi-provider readers, hub mailboxes,
//! cross-origin advisors, PreToolUse guards, installer, and MCP server.

pub mod advice;
pub mod advisor;
pub mod chooser;
pub mod cli;
pub mod config;
pub mod config_edit;
pub mod detect;
mod eligibility;
pub mod forecast;
mod foreign;
pub mod git;
pub mod guard;
pub mod hub;
pub mod install;
pub mod installed;
pub mod instructions_check;
pub mod live;
pub mod model_updates;
pub mod modes;
mod outdated;
pub mod outlook;
pub mod pace;
pub mod priority;
pub mod profiles;
pub mod provider;
pub mod providers;
pub mod push;
pub mod runner;
pub mod server;
pub mod session;
pub mod settings;
pub mod skills;
pub mod stats;
pub mod store;
pub mod supervise;
pub mod swarm;
pub mod trigger;
pub mod update;
pub mod usage;
pub mod usage_turn;

use std::future::Future;
use std::pin::Pin;

/// Canonical application / binary / MCP server name.
pub const APP_NAME: &str = "swarmyard";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Environment variable names (SWARMYARD_ prefix).
pub const TOKEN_ENV: &str = "SWARMYARD_TOKEN";
pub const ADVISOR_ENV: &str = "SWARMYARD_ADVISOR";
pub const DB_ENV: &str = "SWARMYARD_DB";
pub const CONFIG_ENV: &str = "SWARMYARD_CONFIG";

/// Boxed `Send` future used across async trait interfaces.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
