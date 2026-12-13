//! ACP Bridge core library — OSS modules.

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod agent_manager;
pub mod bridge;
pub mod common_config;
pub mod device_id;
pub mod diagnose;
pub mod file_log_layer;
pub mod file_permissions;
pub mod mcp;
pub mod pairing;
pub mod push;
pub mod qr;
pub mod rate_limiter;
pub mod runner;
pub mod tailscale;
pub mod task_scheduler;
pub mod tls;
pub mod transport;
pub mod tui;
