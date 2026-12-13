//! Bridge orchestration — starts all transports and the WebSocket server.

use anyhow::{Context, Result};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Scan [preferred, preferred+50] and return the first port that:
///   (a) is not claimed by any sibling project config, AND
///   (b) can be bound on `addr`.
///
/// Falls back to a bind-only check if all ports in the range are claimed
/// (edge case: many configured projects). Returns `preferred` if nothing
/// succeeds (the real bind will then fail with a clear OS-level error).
fn find_free_port(addr: &str, preferred: u16, claimed: &std::collections::HashSet<u16>) -> u16 {
    // First pass: skip both claimed-by-config and actively-bound ports.
    for port in preferred..=preferred.saturating_add(50) {
        if !claimed.contains(&port) {
            if std::net::TcpListener::bind(format!("{}:{}", addr, port)).is_ok() {
                return port;
            }
        }
    }
    // Fallback: ignore the claimed set (handles >50 configured-project edge case).
    for port in preferred..=preferred.saturating_add(50) {
        if std::net::TcpListener::bind(format!("{}:{}", addr, port)).is_ok() {
            return port;
        }
    }
    preferred
}

use crate::bridge::StdioBridge;
use crate::common_config::{CommonConfig, SlashCommandConfig};
use crate::push::PushRelayClient;
use crate::transport;
use crate::tui::events::{AppEvent, BridgeEvent};
use crate::agent_manager::{AgentManager, AgentManagerConfig, start_reaper};

/// Build the transport handle for a given transport name using the plugin registry.
pub fn build_transport(
    transport_name: &str,
    config: &CommonConfig,
    config_dir: &std::path::PathBuf,
    advertise_addr: Option<&str>,
    cwd: &str,
) -> Result<transport::TransportHandle> {
    let transport_cfg = config.transports.get(transport_name)
        .ok_or_else(|| anyhow::anyhow!("Transport '{}' not found in config", transport_name))?;

    let plugin = transport::get(transport_name)
        .ok_or_else(|| anyhow::anyhow!(
            "Transport '{}' is not supported by this build.", transport_name
        ))?;

    plugin.build(transport_cfg, config, config_dir, advertise_addr, cwd)
}

/// Start the bridge on the given `transport_name`.
///
/// Runs until the bridge exits or `shutdown_rx` fires.
pub async fn run_bridge(
    mut config: CommonConfig,
    transport_name: String,
    event_tx: mpsc::Sender<AppEvent>,
    mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
    qr_visible: Arc<AtomicBool>,
    agent_update_rx: tokio::sync::mpsc::Receiver<String>,
) -> Result<()> {
    let agent_command = config.agent_command.clone()
        .ok_or_else(|| anyhow::anyhow!("No agent_command in config"))?;

    // Acquire exclusive lock on the config dir.
    let _bridge_lock = {
        use fs2::FileExt;
        let lock_path = CommonConfig::config_dir().join("aptove.lock");
        let lock_file = std::fs::OpenOptions::new()
            .create(true).write(true)
            .open(&lock_path)
            .with_context(|| format!("Failed to open aptove lock file: {}", lock_path.display()))?;
        lock_file.try_lock_exclusive().map_err(|_| anyhow::anyhow!(
            "Another Aptove instance is already running for this directory."
        ))?;
        lock_file
    };

    let config_dir = CommonConfig::config_dir();
    let cwd = std::env::current_dir()
        .unwrap_or_else(|_| std::path::PathBuf::from("."))
        .to_string_lossy()
        .to_string();

    // Derive a default agent_name from the working directory folder name and persist it.
    if config.agent_name.is_none() {
        let folder = std::env::current_dir()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_else(|| "Agent".to_string());
        config.agent_name = Some(folder);
        let _ = config.save();
    }
    let agent_name = config.agent_name.clone().unwrap_or_else(|| "Agent".to_string());

    let mut transport_cfg = config.transports.get(&transport_name)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Transport '{}' not found in config", transport_name))?;

    let bind_address = if transport_name == "tailscale-serve" {
        "127.0.0.1".to_string()
    } else {
        config.bind_address.clone().unwrap_or_else(|| "0.0.0.0".to_string())
    };

    // Auto-resolve port conflicts for transports that bind a TCP port directly.
    // If the configured (or default) port is in use, scan upward and persist
    // the chosen port so subsequent restarts are stable without re-pairing.
    if transport_name == "local" || transport_name == "tailscale-serve" {
        let default_port: u16 = if transport_name == "tailscale-serve" { 8766 } else { 8765 };
        let preferred = transport_cfg.port.unwrap_or(default_port);
        let claimed = CommonConfig::claimed_local_ports();
        let chosen = find_free_port(&bind_address, preferred, &claimed);
        if chosen != preferred {
            warn!(
                "Port {} is already in use; switching to {} for '{}' transport. Config updated.",
                preferred, chosen, transport_name
            );
            if let Some(tc) = config.transports.get_mut(&transport_name) {
                tc.port = Some(chosen);
            }
            if let Err(e) = config.save() {
                warn!("Could not persist new port to config: {}", e);
            }
            transport_cfg = config.transports.get(&transport_name).cloned()
                .ok_or_else(|| anyhow::anyhow!("Transport config missing after port update"))?;
            let _ = event_tx.send(AppEvent::Bridge(BridgeEvent::PortConflictResolved {
                old_port: preferred,
                new_port: chosen,
            })).await;
        }
    }

    let port = transport_cfg.port.unwrap_or(if transport_name == "tailscale-serve" { 8766 } else { 8765 });

    let handle = build_transport(
        &transport_name,
        &config,
        &config_dir,
        config.advertise_addr.as_deref(),
        &cwd,
    )?;

    let hostname = handle.hostname;
    let pm_owned = handle.pairing_manager;
    let tls_config = handle.tls_config;
    let _guard = handle.guard;
    let uses_external_tls = handle.uses_external_tls;

    // Attach push relay URL to pairing responses.
    let pm_owned = if let Some(push_cfg) = config.effective_push_relay() {
        if !push_cfg.url.is_empty() && !push_cfg.client_id.is_empty() {
            pm_owned.with_relay_url(push_cfg.url.clone())
        } else { pm_owned }
    } else { pm_owned };

    // Wrap in Arc so the auto-renew task can share ownership with the bridge.
    let pm = Arc::new(pm_owned);

    // Send pairing URL to TUI.
    let base_url = hostname.replace("wss://", "https://").replace("ws://", "http://");
    let pairing_url = pm.get_pairing_url(&base_url);
    let _ = event_tx.send(AppEvent::Bridge(BridgeEvent::PairingUrlReady {
        url: pairing_url,
        transport: transport_name.clone(),
    })).await;

    if let Some(tls) = &tls_config {
        let _ = event_tx.send(AppEvent::Bridge(BridgeEvent::TlsFingerprint {
            fingerprint: tls.fingerprint_short(),
        })).await;
    }

    let _ = event_tx.send(AppEvent::Bridge(BridgeEvent::TransportUp {
        name: transport_name.clone(),
        addr: hostname.clone(),
    })).await;

    info!("Bridge started on {} transport: {}", transport_name, hostname);
    info!("Agent command: {}", agent_command);

    // Build push relay client.
    let device_id = crate::device_id::get_device_id();
    let push_relay_arc: Option<std::sync::Arc<PushRelayClient>> = if let Some(push_cfg) = config.effective_push_relay() {
        if !push_cfg.url.is_empty() && !push_cfg.token_url.is_empty() && !push_cfg.client_id.is_empty() {
            // Callback to persist binding_secret to config on first use
            let config_dir_for_cb = config_dir.to_path_buf();
            let push_selection_for_cb = config.push_selection.clone();
            let event_tx_for_cb = event_tx.clone();
            let binding_cb = move |secret: String| {
                if let Ok(mut cfg) = crate::common_config::CommonConfig::load_from_dir(&config_dir_for_cb) {
                    // Update the correct push relay config based on selection
                    let target = match &push_selection_for_cb {
                        Some(crate::common_config::PushSelection::Custom) => cfg.custom_push_relay.as_mut(),
                        _ => cfg.aptove_push_relay.as_mut(),
                    };
                    if let Some(pr) = target {
                        pr.binding_secret = Some(secret.clone());
                        if let Err(e) = cfg.save_to_dir(&config_dir_for_cb) {
                            tracing::error!("Failed to save binding_secret to config: {}", e);
                        } else {
                            tracing::info!("Binding secret saved to config");
                            // Keep in-memory app config in sync so reconfiguring push
                            // via the popup preserves the binding_secret.
                            let _ = event_tx_for_cb.try_send(
                                crate::tui::events::AppEvent::BindingSecretReceived(secret),
                            );
                        }
                    }
                }
            };

            let client = PushRelayClient::new(push_cfg.url.clone())
                .with_jwt_credentials(
                    push_cfg.token_url.clone(),
                    push_cfg.client_id.clone(),
                    push_cfg.client_secret.clone(),
                )
                .with_generic_title(config.push_generic_title)
                .with_agent_id(Some(config.agent_id.clone()).filter(|s| !s.is_empty()))
                .with_binding_secret(push_cfg.binding_secret.clone())
                .with_device_id(device_id.clone())
                .with_binding_secret_callback(binding_cb);
            info!("Push relay: JWT auth (client_id={}, relay={})", push_cfg.client_id, push_cfg.url);
            Some(std::sync::Arc::new(client))
        } else {
            warn!("Push relay config incomplete — push notifications disabled");
            None
        }
    } else {
        None
    };

    // Channel: bridge → TUI, notifies when an iOS client updates the agent command.
    let (cmd_changed_tx, mut cmd_changed_rx) = mpsc::channel::<String>(4);
    let event_tx_cmd = event_tx.clone();
    tokio::spawn(async move {
        while let Some(cmd) = cmd_changed_rx.recv().await {
            let _ = event_tx_cmd.send(AppEvent::AgentCommandUpdated(cmd)).await;
        }
    });

    let max_devices = config.max_devices_per_agent;
    let mut bridge = StdioBridge::new(agent_command.clone(), port)
        .with_bind_addr(bind_address)
        .with_auth_token(Some(config.auth_token.clone()))
        // +5 headroom: rate limiter checks before WebSocket upgrade/device eviction,
        // so reconnecting devices need extra slots to avoid being rejected.
        .with_rate_limits(max_devices + 5, 30)
        .with_pairing(Arc::clone(&pm))
        .with_bridge_agent_id(config.agent_id.clone())
        .with_agent_name(agent_name.clone())
        .with_config_dir(config_dir.clone())
        .with_agent_cmd_changed_tx(cmd_changed_tx);

    if let Some(tls) = tls_config {
        bridge = bridge.with_tls(tls);
    } else if uses_external_tls {
        bridge = bridge.with_external_tls();
    }

    let mgr_config = AgentManagerConfig { max_devices, ..AgentManagerConfig::default() };
    let mut pool_builder = AgentManager::new(mgr_config)
        .with_working_dir(cwd.clone().into())
        .with_configured_agent_name(agent_name.clone());
    if let Some(ref relay) = push_relay_arc {
        pool_builder = pool_builder.with_push_relay(std::sync::Arc::clone(relay));

        // Channel for push delivery results: pool → TUI event loop.
        let (push_result_tx, mut push_result_rx) = mpsc::channel::<bool>(8);
        pool_builder = pool_builder.with_push_result_sender(push_result_tx);
        let event_tx_push = event_tx.clone();
        tokio::spawn(async move {
            while let Some(delivered) = push_result_rx.recv().await {
                let ev = if delivered { BridgeEvent::PushNotified } else { BridgeEvent::PushFailed };
                let _ = event_tx_push.send(AppEvent::Bridge(ev)).await;
            }
        });
    }
    let pool = std::sync::Arc::new(tokio::sync::RwLock::new(pool_builder));
    let _reaper = start_reaper(pool.clone(), std::time::Duration::from_secs(60));
    bridge = bridge.with_agent_manager(pool.clone());

    if let Some(relay) = push_relay_arc {
        bridge = bridge.with_push_relay(relay);
    }

    let slash_commands = if config.slash_commands.is_empty() {
        vec![
            SlashCommandConfig { name: "help".into(), description: "Show available commands".into(), input_hint: None },
            SlashCommandConfig { name: "clear".into(), description: "Clear conversation history".into(), input_hint: None },
            SlashCommandConfig { name: "compact".into(), description: "Compact conversation history".into(), input_hint: Some("focus topic (optional)".into()) },
            SlashCommandConfig { name: "agent".into(), description: "Configure agent settings".into(), input_hint: None },
        ]
    } else {
        config.slash_commands.clone()
    };
    bridge = bridge.with_slash_commands(slash_commands);

    let memory_path = config_dir.join("MEMORY.md");
    if !memory_path.exists() {
        let _ = std::fs::write(&memory_path, "");
    }
    bridge = bridge.with_memory_path(memory_path.clone())
        .with_memory_max_bytes(config.memory_max_kb * 1024)
        .with_ws_max_message_bytes((config.ws_max_message_mb * 1024 * 1024) as usize);

    // Scheduled tasks
    let tasks_dir = config_dir.join("tasks");
    if !tasks_dir.exists() {
        let _ = std::fs::create_dir_all(&tasks_dir);
        let _ = crate::file_permissions::restrict_dir_to_owner(&tasks_dir);
    }
    bridge = bridge.with_tasks_dir(tasks_dir.clone());

    // Spawn the task scheduler
    let _scheduler = crate::task_scheduler::start_scheduler(
        tasks_dir,
        pool.clone(),
        config.auth_token.clone(),
        agent_command.clone(),
        cwd.clone(),
        Some(memory_path),
        config.memory_max_kb * 1024,
    ).await;

    // Spawn a task that renews the pairing code only while the QR popup is visible.
    // When qr_visible transitions false→true, a fresh code is generated immediately.
    // The task stops when `cancel_tx` is dropped at the end of this function.
    let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let pm_renew = Arc::clone(&pm);
        let tx_renew = event_tx.clone();
        let base_url_renew = base_url.clone();
        let transport_renew = transport_name.clone();
        let qr_visible_task = Arc::clone(&qr_visible);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut was_visible = false;
            // Track whether PairingCompleted has been fired for the current code so
            // we don't spam the event every tick after a successful scan.
            let mut paired_notified = false;
            loop {
                tokio::select! {
                    _ = interval.tick() => {}
                    _ = &mut cancel_rx => break,
                }
                // Fire PairingCompleted once when the current code is used, but keep
                // the task alive so future /qr openings get a fresh code.
                if !paired_notified && pm_renew.is_used() {
                    let _ = tx_renew.send(AppEvent::Bridge(BridgeEvent::PairingCompleted)).await;
                    paired_notified = true;
                }
                let is_visible = qr_visible_task.load(Ordering::Relaxed);
                let just_opened = is_visible && !was_visible;
                was_visible = is_visible;

                // Renew immediately when QR opens (fresh code every time), or when
                // the code expires while the popup stays open.
                if is_visible && (just_opened || pm_renew.is_expired()) {
                    pm_renew.renew();
                    paired_notified = false; // new code — allow PairingCompleted again
                    let _ = tx_renew.send(AppEvent::Bridge(BridgeEvent::PairingUrlReady {
                        url: pm_renew.get_pairing_url(&base_url_renew),
                        transport: transport_renew.clone(),
                    })).await;
                } else if is_visible {
                    // Send a Tick every second while the QR popup is open so the
                    // countdown timer redraws and visibly counts down.
                    let _ = tx_renew.send(AppEvent::Tick).await;
                }
            }
        });
    }

    let result = tokio::select! {
        r = bridge.start(agent_update_rx) => r,
        _ = &mut shutdown_rx => {
            info!("Bridge shutdown requested");
            Ok(())
        }
    };

    // Signal the renewal task to stop.
    let _ = cancel_tx.send(());
    // Drop the transport guard (e.g. TailscaleServeGuard) BEFORE sending
    // BridgeStopped.  BridgeStopped triggers an immediate restart in the TUI,
    // which spawns a new run_bridge() that re-registers the tailscale serve
    // route.  If the guard were dropped after BridgeStopped (at function
    // return), the new bridge would register the route first and the old
    // guard's drop would then remove it — leaving the route gone on restart.
    drop(_guard);
    drop(_bridge_lock);
    let _ = event_tx.send(AppEvent::Bridge(BridgeEvent::BridgeStopped)).await;
    result
}

#[cfg(test)]
mod tests {
    use super::find_free_port;
    use std::collections::HashSet;

    #[test]
    fn find_free_port_returns_value_in_range() {
        // Pick a high ephemeral port unlikely to be in use.
        let port = find_free_port("127.0.0.1", 19876, &HashSet::new());
        assert!(
            port >= 19876 && port <= 19876 + 50,
            "Expected port in [19876, 19926], got {}",
            port
        );
    }

    #[test]
    fn find_free_port_skips_occupied_port() {
        // Bind a listener to occupy a specific port, then verify find_free_port skips it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let occupied = listener.local_addr().unwrap().port();
        let chosen = find_free_port("127.0.0.1", occupied, &HashSet::new());
        assert_ne!(chosen, occupied, "find_free_port must not return the occupied port");
        // The listener is still held, so chosen must be strictly higher.
        assert!(chosen > occupied, "Expected find_free_port to scan upward from {}", occupied);
    }

    #[test]
    fn find_free_port_returns_preferred_when_free() {
        // Port 0 triggers OS assignment — use a known free approach: bind then release.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = listener.local_addr().unwrap().port();
        drop(listener); // release the port
        // Now free_port should be available; find_free_port should return it unchanged.
        let chosen = find_free_port("127.0.0.1", free_port, &HashSet::new());
        assert_eq!(chosen, free_port, "find_free_port should return preferred when it is free");
    }

    #[test]
    fn find_free_port_skips_claimed_port() {
        // Bind a port to know its number, then release it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let free_port = listener.local_addr().unwrap().port();
        drop(listener);

        // Mark the port as claimed — it should be skipped even though it's free.
        let claimed: HashSet<u16> = [free_port].into();
        let chosen = find_free_port("127.0.0.1", free_port, &claimed);
        assert_ne!(chosen, free_port, "find_free_port must skip a claimed port even when it is not bound");
    }
}
