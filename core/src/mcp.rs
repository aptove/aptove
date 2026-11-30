//! MCP (Model Context Protocol) diagnostic server for Aptove.
//!
//! Runs as `aptove mcp [--config-dir <path>]`, speaks JSON-RPC 2.0 over stdio.
//! The AI agent spawns this process to gain self-diagnostic capabilities —
//! reading logs, checking config, and inspecting Aptove state.
//!
//! Tools respect `debug_mode` in `common.toml` (re-read on each call):
//! - Debug OFF: ERROR/WARN logs only, config always available, some tools disabled
//! - Debug ON:  full logs including DEBUG + AI message content, all tools enabled

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use crate::common_config::CommonConfig;

/// Entry point for `aptove mcp [--config-dir <path>]`.
pub async fn run_mcp_server(args: &[String]) -> Result<()> {
    let config_dir = parse_config_dir(args);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut stdout = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line.context("Failed to read stdin")?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let request: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => continue,
        };

        let method = request.get("method").and_then(|m| m.as_str());
        let id = request.get("id");

        // Notifications (no id) — just acknowledge silently
        if id.is_none() {
            continue;
        }
        let id = id.unwrap().clone();

        let response = match method {
            Some("initialize") => handle_initialize(id),
            Some("tools/list") => handle_tools_list(id),
            Some("tools/call") => handle_tools_call(id, &request, &config_dir),
            Some("ping") => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("Method not found: {}", method.unwrap_or("null"))
                }
            }),
        };

        let out = serde_json::to_string(&response).unwrap_or_default();
        writeln!(stdout, "{}", out)?;
        stdout.flush()?;
    }

    Ok(())
}

fn parse_config_dir(args: &[String]) -> PathBuf {
    for (i, arg) in args.iter().enumerate() {
        if arg == "--config-dir" {
            if let Some(dir) = args.get(i + 1) {
                return PathBuf::from(dir);
            }
        }
    }
    CommonConfig::config_dir()
}

// ---------------------------------------------------------------------------
// MCP protocol handlers
// ---------------------------------------------------------------------------

fn handle_initialize(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "tools": {}
            },
            "serverInfo": {
                "name": "aptove-diagnostics",
                "version": crate::VERSION
            }
        }
    })
}

fn handle_tools_list(id: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "tools": tool_definitions()
        }
    })
}

fn handle_tools_call(id: Value, request: &Value, config_dir: &Path) -> Value {
    let name = request
        .pointer("/params/name")
        .and_then(|n| n.as_str())
        .unwrap_or("");
    let arguments = request
        .pointer("/params/arguments")
        .cloned()
        .unwrap_or(json!({}));

    let result = match name {
        "aptove_get_status" => tool_get_status(config_dir),
        "aptove_get_logs" => tool_get_logs(config_dir, &arguments),
        "aptove_get_config" => tool_get_config(config_dir),
        "aptove_get_tasks" => tool_get_tasks(config_dir),
        "aptove_get_agent_status" => tool_get_agent_status(config_dir),
        "aptove_test_push_relay" => tool_test_push_relay(config_dir),
        "aptove_reconnect_agent" => tool_reconnect_agent(config_dir),
        _ => Err(format!("Unknown tool: {}", name)),
    };

    match result {
        Ok(text) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": text }]
            }
        }),
        Err(err) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": err }],
                "isError": true
            }
        }),
    }
}

// ---------------------------------------------------------------------------
// Tool definitions
// ---------------------------------------------------------------------------

fn tool_definitions() -> Value {
    json!([
        {
            "name": "aptove_get_status",
            "description": "Get the status of the Aptove bridge running this AI conversation. Shows debug mode state, configured transports, push relay status, agent command, and key settings. Use this first when diagnosing any issue.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "aptove_get_logs",
            "description": "Read recent log entries from the Aptove bridge running this conversation. Use to diagnose connection issues, push notification problems, authentication errors, or any unexpected behavior reported by the user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "integer",
                        "description": "Number of log lines to return (default: 100)",
                        "default": 100
                    },
                    "level": {
                        "type": "string",
                        "description": "Minimum log level to include. When debug mode is off, only ERROR and WARN are available.",
                        "enum": ["error", "warn", "info", "debug"]
                    },
                    "search": {
                        "type": "string",
                        "description": "Optional text to filter log lines (case-insensitive substring match)"
                    }
                }
            }
        },
        {
            "name": "aptove_get_config",
            "description": "Read the Aptove bridge configuration (secrets redacted). Shows transport setup, push relay config, agent command, and other settings. Always available regardless of debug mode.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "aptove_get_tasks",
            "description": "List scheduled tasks and their status. Shows task name, schedule, enabled state, and next run time. Always available regardless of debug mode.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "aptove_get_agent_status",
            "description": "Analyze recent log entries to determine agent connection state, transport health, and recent errors. Requires debug mode to be enabled.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "lines": {
                        "type": "integer",
                        "description": "Number of recent log lines to analyze (default: 200)",
                        "default": 200
                    }
                }
            }
        },
        {
            "name": "aptove_test_push_relay",
            "description": "Test push notification relay connectivity by verifying the configuration is present and credentials are set. Requires debug mode to be enabled.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        },
        {
            "name": "aptove_reconnect_agent",
            "description": "Suggest how to reconnect an agent. This tool cannot directly control the running Aptove process, but provides instructions for the user.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

// ---------------------------------------------------------------------------
// Tool implementations
// ---------------------------------------------------------------------------

fn load_config(config_dir: &Path) -> Result<CommonConfig, String> {
    CommonConfig::load_from_dir(config_dir)
        .map_err(|e| format!("Failed to load config from {:?}: {}", config_dir, e))
}

fn is_debug_mode(config_dir: &Path) -> bool {
    load_config(config_dir).map(|c| c.debug_mode).unwrap_or(false)
}

fn require_debug(config_dir: &Path) -> Result<(), String> {
    if is_debug_mode(config_dir) {
        Ok(())
    } else {
        Err(
            "This tool requires debug mode. Ask the user to type /debug in the \
             Aptove terminal to enable detailed diagnostics, then try again."
                .to_string(),
        )
    }
}

/// Gather diagnostic data from config and log files, returning a formatted string
/// suitable for embedding directly in an AI diagnostic prompt.
///
/// Called by the TUI `/debug` → "Run Diagnostics" flow to collect data before
/// sending to the AI, so no MCP tool calls are needed during the session.
pub fn gather_diagnostic_data(config_dir: &Path) -> String {
    let mut out = String::new();

    // Status section
    out.push_str("=== STATUS ===\n");
    match tool_get_status(config_dir) {
        Ok(s) => out.push_str(&s),
        Err(e) => out.push_str(&format!("(error reading status: {})\n", e)),
    }

    // Config section
    out.push_str("\n=== CONFIG ===\n");
    match tool_get_config(config_dir) {
        Ok(s) => out.push_str(&s),
        Err(e) => out.push_str(&format!("(error reading config: {})\n", e)),
    }

    // Logs section — always show WARN+ERROR regardless of debug mode.
    // Read the log file directly rather than calling tool_get_logs, which is
    // gated behind debug mode and would suppress errors when debug is OFF.
    out.push_str("\n=== RECENT LOGS (WARN/ERROR) ===\n");
    let log_path = config_dir.join("logs").join("aptove.log");
    if log_path.exists() {
        match std::fs::read_to_string(&log_path) {
            Ok(content) => {
                let lines: Vec<&str> = content
                    .lines()
                    .filter(|line| {
                        line.len() > 24
                            && matches!(line[20..25].trim(), "ERROR" | "WARN")
                    })
                    .collect();
                let total = lines.len();
                let start = total.saturating_sub(150);
                let shown = &lines[start..];
                out.push_str(&format!(
                    "Showing {} of {} WARN/ERROR entries:\n\n",
                    shown.len(),
                    total
                ));
                for line in shown {
                    out.push_str(line);
                    out.push('\n');
                }
                // Also check if debug mode is on and include recent info lines
                if is_debug_mode(config_dir) {
                    let info_lines: Vec<&str> = content
                        .lines()
                        .rev()
                        .filter(|line| {
                            line.len() > 24
                                && matches!(line[20..25].trim(), "INFO")
                        })
                        .take(50)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    if !info_lines.is_empty() {
                        out.push_str("\nRecent INFO entries (debug mode ON):\n");
                        for line in info_lines {
                            out.push_str(line);
                            out.push('\n');
                        }
                    }
                }
            }
            Err(e) => out.push_str(&format!("(error reading log file: {})\n", e)),
        }
    } else {
        out.push_str("Log file not found — Aptove may not have started yet.\n");
    }

    // Tasks section
    out.push_str("\n=== SCHEDULED TASKS ===\n");
    match tool_get_tasks(config_dir) {
        Ok(s) => out.push_str(&s),
        Err(e) => out.push_str(&format!("(error reading tasks: {})\n", e)),
    }

    out
}

fn tool_get_status(config_dir: &Path) -> Result<String, String> {
    let config = load_config(config_dir)?;
    let mut out = String::new();

    out.push_str(&format!("Aptove Diagnostics (v{})\n", crate::VERSION));
    out.push_str(&format!("Config directory: {}\n", config_dir.display()));
    out.push_str(&format!(
        "Debug mode: {}\n",
        if config.debug_mode { "ON" } else { "OFF — type /debug in Aptove terminal to enable detailed diagnostics" }
    ));
    out.push_str(&format!(
        "Agent command: {}\n",
        config.agent_command.as_deref().unwrap_or("(not configured)")
    ));

    // Transports
    out.push_str("\nTransports:\n");
    if config.transports.is_empty() {
        out.push_str("  (none configured)\n");
    } else {
        for (name, tc) in &config.transports {
            out.push_str(&format!(
                "  {} — enabled: {}{}\n",
                name,
                tc.enabled,
                tc.port.map(|p| format!(", port: {}", p)).unwrap_or_default()
            ));
        }
    }

    // Push relay
    let active_push = match &config.push_selection {
        Some(crate::common_config::PushSelection::Aptove) => config.aptove_push_relay.as_ref(),
        Some(crate::common_config::PushSelection::Custom) => config.custom_push_relay.as_ref(),
        _ => None,
    };
    out.push_str(&format!(
        "\nPush relay: {}\n",
        match &config.push_selection {
            Some(crate::common_config::PushSelection::Aptove) => "Aptove hosted",
            Some(crate::common_config::PushSelection::Custom) => "Custom / self-managed",
            Some(crate::common_config::PushSelection::None) => "Disabled",
            None => "Not configured",
        }
    ));
    if let Some(pr) = active_push {
        out.push_str(&format!("  URL: {}\n", if pr.url.is_empty() { "(empty)" } else { &pr.url }));
        out.push_str(&format!(
            "  Credentials: {}\n",
            if pr.client_id.is_empty() || pr.client_secret.is_empty() {
                "MISSING — push will not work"
            } else {
                "configured"
            }
        ));
    }

    // Log file
    let log_path = config_dir.join("logs").join("aptove.log");
    if log_path.exists() {
        if let Ok(meta) = std::fs::metadata(&log_path) {
            out.push_str(&format!(
                "\nLog file: {} ({:.1} KB)\n",
                log_path.display(),
                meta.len() as f64 / 1024.0
            ));
        }
    } else {
        out.push_str("\nLog file: not found (Aptove may not have started yet)\n");
    }

    Ok(out)
}

fn tool_get_logs(config_dir: &Path, arguments: &Value) -> Result<String, String> {
    let debug = is_debug_mode(config_dir);
    let max_lines = arguments
        .get("lines")
        .and_then(|v| v.as_u64())
        .unwrap_or(100) as usize;
    let level_filter = arguments
        .get("level")
        .and_then(|v| v.as_str())
        .unwrap_or(if debug { "debug" } else { "warn" });
    let search = arguments
        .get("search")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let log_path = config_dir.join("logs").join("aptove.log");
    if !log_path.exists() {
        return Err("Log file not found. Aptove may not have started yet, or logs \
                     are in a different directory."
            .to_string());
    }

    let content =
        std::fs::read_to_string(&log_path).map_err(|e| format!("Failed to read log: {}", e))?;

    let min_level = match level_filter {
        "error" => 4,
        "warn" => 3,
        "info" => 2,
        "debug" => 1,
        _ => 2,
    };

    // When debug mode is off, cap at WARN level
    let effective_min = if debug { min_level } else { min_level.max(3) };

    let search_lower = search.to_lowercase();

    let filtered: Vec<&str> = content
        .lines()
        .filter(|line| {
            let level_val = if line.len() > 24 {
                match line[20..25].trim() {
                    "ERROR" => 4,
                    "WARN" => 3,
                    "INFO" => 2,
                    "DEBUG" => 1,
                    _ => 0,
                }
            } else {
                0
            };
            level_val >= effective_min
                && (search.is_empty() || line.to_lowercase().contains(&search_lower))
        })
        .collect();

    let total = filtered.len();
    let start = total.saturating_sub(max_lines);
    let lines: Vec<&str> = filtered[start..].to_vec();

    let mut out = String::new();
    if !debug {
        out.push_str(
            "NOTE: Debug mode is OFF. Only showing ERROR and WARN entries. \
             Ask the user to type /debug in the Aptove terminal for detailed logs \
             (including DEBUG level and AI message content).\n\n",
        );
    }
    out.push_str(&format!(
        "Showing {} of {} matching entries (last {}):\n\n",
        lines.len(),
        total,
        max_lines
    ));
    for line in lines {
        out.push_str(line);
        out.push('\n');
    }

    Ok(out)
}

fn tool_get_config(config_dir: &Path) -> Result<String, String> {
    let config_path = config_dir.join("common.toml");
    if !config_path.exists() {
        return Err(format!(
            "Config file not found at {}. Aptove may not have been configured yet.",
            config_path.display()
        ));
    }

    let content = std::fs::read_to_string(&config_path)
        .map_err(|e| format!("Failed to read config: {}", e))?;

    // Redact sensitive fields
    let mut redacted = String::new();
    for line in content.lines() {
        let trimmed = line.trim();
        let is_sensitive = trimmed.starts_with("auth_token")
            || trimmed.starts_with("client_secret")
            || trimmed.starts_with("token_url")
            || trimmed.starts_with("tunnel_secret")
            || trimmed.starts_with("binding_secret");

        if is_sensitive {
            if let Some(eq_pos) = line.find('=') {
                redacted.push_str(&line[..eq_pos + 1]);
                redacted.push_str(" \"[REDACTED]\"");
            } else {
                redacted.push_str(line);
            }
        } else {
            redacted.push_str(line);
        }
        redacted.push('\n');
    }

    Ok(format!(
        "Configuration from {}:\n\n{}",
        config_path.display(),
        redacted
    ))
}

fn tool_get_tasks(config_dir: &Path) -> Result<String, String> {
    let tasks_dir = config_dir.join("tasks");
    if !tasks_dir.exists() {
        return Ok("No scheduled tasks directory found. No tasks have been created.".to_string());
    }

    let entries = std::fs::read_dir(&tasks_dir)
        .map_err(|e| format!("Failed to read tasks directory: {}", e))?;

    let mut tasks = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                if let Ok(task) = serde_json::from_str::<Value>(&content) {
                    tasks.push(task);
                }
            }
            Err(_) => continue,
        }
    }

    if tasks.is_empty() {
        return Ok("No scheduled tasks found.".to_string());
    }

    let mut out = format!("Scheduled tasks ({}):\n\n", tasks.len());
    for task in &tasks {
        let name = task.get("name").and_then(|v| v.as_str()).unwrap_or("(unnamed)");
        let enabled = task.get("enabled").and_then(|v| v.as_bool()).unwrap_or(false);
        let schedule = task.get("schedule").and_then(|v| v.as_str()).unwrap_or("(none)");
        let next_run = task
            .get("next_run_at")
            .and_then(|v| v.as_str())
            .unwrap_or("(not scheduled)");
        out.push_str(&format!(
            "- {} [{}]\n  Schedule: {}\n  Next run: {}\n",
            name,
            if enabled { "enabled" } else { "disabled" },
            schedule,
            next_run
        ));
    }

    Ok(out)
}

fn tool_get_agent_status(config_dir: &Path) -> Result<String, String> {
    require_debug(config_dir)?;

    let max_lines = 200;
    let log_path = config_dir.join("logs").join("aptove.log");
    if !log_path.exists() {
        return Err("Log file not found. Cannot determine agent status.".to_string());
    }

    let content =
        std::fs::read_to_string(&log_path).map_err(|e| format!("Failed to read log: {}", e))?;

    // Look for connection-related log entries
    let keywords = [
        "connected",
        "disconnected",
        "connection",
        "transport",
        "agent",
        "spawned",
        "pairing",
        "WebSocket",
        "session/new",
        "pool",
    ];

    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let recent = &lines[start..];

    let mut relevant: Vec<&str> = recent
        .iter()
        .filter(|line| {
            let lower = line.to_lowercase();
            keywords.iter().any(|kw| lower.contains(&kw.to_lowercase()))
        })
        .copied()
        .collect();

    if relevant.is_empty() {
        return Ok(
            "No connection-related log entries found in the last 200 lines. \
             The agent may not have had any recent activity."
                .to_string(),
        );
    }

    // Keep last 50 relevant entries
    if relevant.len() > 50 {
        relevant = relevant[relevant.len() - 50..].to_vec();
    }

    let mut out = format!(
        "Agent connection activity (last {} relevant entries from recent logs):\n\n",
        relevant.len()
    );
    for line in relevant {
        out.push_str(line);
        out.push('\n');
    }

    Ok(out)
}

fn tool_test_push_relay(config_dir: &Path) -> Result<String, String> {
    require_debug(config_dir)?;

    let config = load_config(config_dir)?;

    let active_push = match &config.push_selection {
        Some(crate::common_config::PushSelection::Aptove) => {
            ("Aptove hosted", config.aptove_push_relay.as_ref())
        }
        Some(crate::common_config::PushSelection::Custom) => {
            ("Custom", config.custom_push_relay.as_ref())
        }
        Some(crate::common_config::PushSelection::None) => {
            return Ok("Push notifications are explicitly disabled in configuration.".to_string());
        }
        None => {
            return Ok(
                "Push relay has not been configured yet. The user should run the \
                 push setup wizard or type /push in the Aptove terminal."
                    .to_string(),
            );
        }
    };

    let (provider, relay) = active_push;
    let relay = match relay {
        Some(r) => r,
        None => {
            return Ok(format!(
                "Push provider is set to '{}' but no credentials are configured. \
                 The user should type /push in the Aptove terminal to set up push notifications.",
                provider
            ));
        }
    };

    let mut out = format!("Push relay diagnostic ({}):\n\n", provider);

    // Check fields
    let url_ok = !relay.url.is_empty();
    let token_url_ok = !relay.token_url.is_empty();
    let client_id_ok = !relay.client_id.is_empty();
    let secret_ok = !relay.client_secret.is_empty();

    out.push_str(&format!("  Relay URL:     {} {}\n", if url_ok { "OK" } else { "MISSING" }, if url_ok { &relay.url } else { "" }));
    out.push_str(&format!("  Token URL:     {} {}\n", if token_url_ok { "OK" } else { "MISSING" }, if token_url_ok { "[REDACTED]" } else { "" }));
    out.push_str(&format!("  Client ID:     {}\n", if client_id_ok { "OK (set)" } else { "MISSING" }));
    out.push_str(&format!("  Client Secret: {}\n", if secret_ok { "OK (set)" } else { "MISSING" }));
    out.push_str(&format!(
        "  Binding Secret: {}\n",
        if relay.binding_secret.is_some() { "OK (set)" } else { "not set (may be normal for first use)" }
    ));

    if !url_ok || !token_url_ok || !client_id_ok || !secret_ok {
        out.push_str(
            "\nDiagnosis: One or more required push relay fields are missing. \
             Push notifications will not work. The user should type /push in \
             the Aptove terminal to reconfigure push settings.\n",
        );
    } else {
        out.push_str(
            "\nDiagnosis: All required fields are present. If push is still \
             not working, check the logs (aptove_get_logs with search 'push') \
             for JWT or relay errors.\n",
        );
    }

    Ok(out)
}

fn tool_reconnect_agent(_config_dir: &Path) -> Result<String, String> {
    Ok(
        "The MCP diagnostic server cannot directly control the running Aptove process. \
         To reconnect, ask the user to:\n\
         1. Type /reconnect in the Aptove terminal to restart the transport\n\
         2. Or restart Aptove entirely if the issue persists\n\n\
         If the mobile app shows the agent as offline, the user can also pull-to-refresh \
         in the agent list to trigger a reconnection attempt from the app side."
            .to_string(),
    )
}
