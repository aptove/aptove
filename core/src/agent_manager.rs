use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot, Notify, RwLock};
use tracing::{debug, error, info, warn};

use crate::push::PushRelayClient;

/// Configuration for the agent manager
#[derive(Debug, Clone)]
pub struct AgentManagerConfig {
    /// How long to keep idle agents alive (no client connected)
    pub idle_timeout: Duration,
    /// Whether to buffer agent messages while client is disconnected
    pub buffer_messages: bool,
    /// Maximum number of buffered messages per agent
    pub max_buffer_size: usize,
    /// Maximum number of devices that can be connected to a single agent.
    /// When a new device connects and we're at the cap, the oldest connected
    /// device is evicted. Per-device message buffers also use this limit.
    pub max_devices: usize,
}

impl Default for AgentManagerConfig {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(1800),
            buffer_messages: true,
            max_buffer_size: 10_000,
            max_devices: 3,
        }
    }
}

/// A managed agent process with its I/O handles
pub struct ManagedAgent {
    /// The spawned child process
    process: Child,
    /// Sender for messages going to the agent (from WebSocket to stdin)
    pub ws_to_agent_tx: mpsc::Sender<String>,
    /// Broadcast sender for messages from agent stdout.
    /// Each new connection subscribes via .subscribe()
    pub agent_to_ws_tx: broadcast::Sender<String>,
    /// Whether a client is currently connected
    pub connected: bool,
    /// When the client last disconnected (for idle timeout)
    pub disconnected_at: Option<Instant>,
    /// Per-device message buffers, keyed by `device_client_id`.
    /// When a WebSocket send fails for a specific device, the message is buffered here
    /// so it can be replayed when that device reconnects. Each device gets its own
    /// buffer (up to `max_buffer_size` messages per device, max `AgentManagerConfig::max_devices` devices).
    pub message_buffers: HashMap<String, Vec<String>>,
    /// Overflow buffer written by the stdout broadcast task when there are 0 receivers.
    /// Drained into all device buffers on the next reconnect.
    overflow_buffer: Arc<tokio::sync::Mutex<Vec<String>>>,
    /// Cached `initialize` response from the agent (raw JSON-RPC result).
    /// On reconnect we intercept the client's `initialize` request and reply
    /// with this cached response instead of forwarding to the agent.
    pub cached_init_response: Option<String>,
    /// Cached `createSession` response from the agent (raw JSON-RPC result).
    /// On reconnect we intercept the client's `createSession` request and reply
    /// with this cached response, preserving the same session ID so the agent
    /// keeps its conversation history.
    pub cached_session_response: Option<String>,
    /// The agent command used to spawn this agent
    #[allow(dead_code)]
    pub agent_command: String,
    /// Human-readable agent name (from initialize response). Shared with the
    /// stdout broadcast task for push notification titles.
    pub agent_name: Arc<tokio::sync::RwLock<String>>,
    /// Shared suppress-response ID used by both connection handlers and the
    /// task scheduler to suppress memory-compaction responses from reaching clients.
    pub suppress_response_id: Arc<std::sync::Mutex<Option<String>>>,
    /// Device tokens already registered with cf-push-relay this session.
    /// Checked before calling `register_device()` to avoid redundant KV writes
    /// on every reconnect. Cleared when `notify()` fails so re-registration
    /// happens on the next connect.
    pub registered_push_tokens: Arc<std::sync::Mutex<HashSet<String>>>,
    /// Maps persistent device_client_id → eviction signal sender.
    /// When a device reconnects (same persistent X-Client-Id), the new connection
    /// sends the eviction signal to the stale old connection, closing it before
    /// both are simultaneously subscribed to the broadcast channel.
    pub connected_clients: Arc<std::sync::Mutex<HashMap<String, oneshot::Sender<()>>>>,
    /// Signals the stdout-reader background task to stop immediately.
    /// Sending on this closes the broadcast channel, which makes Task 2 in
    /// bridge.rs receive RecvError::Closed and send a WebSocket Close frame to
    /// iOS so it reconnects and picks up the new agent command.
    stdout_kill_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl ManagedAgent {
    /// Check if this agent's process is still running
    pub fn is_alive(&mut self) -> bool {
        match self.process.try_wait() {
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Kill the agent process and stop the stdout reader task.
    /// Stopping the stdout reader drops its broadcast::Sender clone, which closes
    /// the broadcast channel and causes Task 2 in bridge.rs to send a WebSocket
    /// Close frame to the iOS client so it reconnects to the new agent.
    pub async fn kill(&mut self) {
        // Stop the stdout reader task first so the broadcast channel closes immediately,
        // even if the underlying process has orphan child processes still alive.
        if let Some(tx) = self.stdout_kill_tx.take() {
            let _ = tx.send(());
        }
        debug!("Killing managed agent process");
        if let Err(e) = self.process.kill().await {
            error!("Failed to kill agent process: {}", e);
        }
    }


    /// Subscribe to agent stdout messages
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.agent_to_ws_tx.subscribe()
    }
}

/// Manages the long-lived agent process, keeping it alive across client disconnections
pub struct AgentManager {
    pub(crate) agents: HashMap<String, ManagedAgent>,
    config: AgentManagerConfig,
    push_relay: Option<Arc<PushRelayClient>>,
    /// Forwards push delivery results (true = delivered, false = failed) to the TUI.
    push_result_tx: Option<mpsc::Sender<bool>>,
    working_dir: PathBuf,
    /// User-configured name for this agent instance. When set, overrides the name
    /// extracted from the ACP `initialize` response for push notification titles.
    configured_agent_name: Option<String>,
    /// Notified whenever kill_all_agents() is called. Health-monitor (bridge/ping)
    /// connections select on this so they close immediately when the agent command changes,
    /// letting the mobile client retry without waiting for the 5-minute spawn-error backoff.
    pub kill_notify: Arc<Notify>,
}

impl AgentManager {
    pub fn new(config: AgentManagerConfig) -> Self {
        Self {
            agents: HashMap::new(),
            config,
            push_relay: None,
            push_result_tx: None,
            working_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            configured_agent_name: None,
            kill_notify: Arc::new(Notify::new()),
        }
    }

    /// Maximum devices per agent (from `AgentManagerConfig.max_devices`).
    pub fn max_devices(&self) -> usize {
        self.config.max_devices
    }

    pub fn max_buffer_size(&self) -> usize {
        self.config.max_buffer_size
    }

    /// Set the working directory for spawned agent processes.
    pub fn with_working_dir(mut self, dir: PathBuf) -> Self {
        self.working_dir = dir;
        self
    }

    /// Set the push relay client for sending notifications
    pub fn with_push_relay(mut self, push_relay: Arc<PushRelayClient>) -> Self {
        self.push_relay = Some(push_relay);
        self
    }

    /// Set a channel for reporting push delivery results to the TUI.
    /// `true` = delivered to at least one device, `false` = delivery failed.
    pub fn with_push_result_sender(mut self, tx: mpsc::Sender<bool>) -> Self {
        self.push_result_tx = Some(tx);
        self
    }

    /// Set the user-configured agent name. When set, this name takes priority over
    /// the name extracted from the ACP `initialize` response for push notifications.
    pub fn with_configured_agent_name(mut self, name: String) -> Self {
        self.configured_agent_name = Some(name);
        self
    }

    /// Update the configured agent name at runtime (called when `bridge/setAgentName` is received).
    /// Updates all existing agents' name arcs so push notifications use the new name immediately.
    pub fn set_configured_agent_name(&mut self, name: String) {
        self.configured_agent_name = Some(name.clone());
        for agent in self.agents.values() {
            let arc = Arc::clone(&agent.agent_name);
            let n = name.clone();
            tokio::spawn(async move { *arc.write().await = n; });
        }
    }

    /// Get an existing agent or spawn a new one for the given token.
    /// Returns (ws_to_agent_tx, agent_to_ws_rx, buffered_messages, was_reused, cached_init_response, cached_session_response, broadcast_tx)
    pub async fn get_or_spawn(
        &mut self,
        token: &str,
        agent_command: &str,
        device_client_id: &str,
    ) -> Result<(mpsc::Sender<String>, broadcast::Receiver<String>, Vec<String>, bool, Option<String>, Option<String>, broadcast::Sender<String>)> {
        // Check if we have an existing agent for this token
        if let Some(agent) = self.agents.get_mut(token) {
            if agent.is_alive() {
                debug!("Reusing existing agent for token (keep-alive)");
                agent.connected = true;
                agent.disconnected_at = None;

                // Drain messages buffered by the stdout task (broadcast Err path).
                // Overflow = messages produced when NO device was connected.
                // All devices missed them, so distribute into all existing device buffers
                // and also the reconnecting device's buffer.
                {
                    let mut overflow = agent.overflow_buffer.lock().await;
                    let overflow_count = overflow.len();
                    if overflow_count > 0 {
                        debug!("draining {} overflow message(s) into per-device buffers", overflow_count);
                        // Ensure the reconnecting device has a buffer entry
                        agent.message_buffers.entry(device_client_id.to_string()).or_default();
                        for msg in overflow.drain(..) {
                            for buf in agent.message_buffers.values_mut() {
                                if buf.len() < self.config.max_buffer_size {
                                    buf.push(msg.clone());
                                }
                            }
                        }
                    }
                }

                // Return only this device's buffered messages
                let buffered = agent.message_buffers.remove(device_client_id).unwrap_or_default();
                if !buffered.is_empty() {
                    debug!("Replaying {} buffered messages for device {}", buffered.len(), device_client_id);
                }

                let tx = agent.ws_to_agent_tx.clone();
                let rx = agent.subscribe();
                let cached_init = agent.cached_init_response.clone();
                let cached_session = agent.cached_session_response.clone();
                let broadcast_tx = agent.agent_to_ws_tx.clone();

                return Ok((tx, rx, buffered, true, cached_init, cached_session, broadcast_tx));
            } else {
                warn!("Agent process died, removing from manager");
                self.agents.remove(token);
            }
        }

        // Spawn a new agent
        info!("Spawning new agent");
        self.spawn_agent(token, agent_command).await
    }

    /// Spawn a new agent process and set up I/O channels
    async fn spawn_agent(
        &mut self,
        token: &str,
        agent_command: &str,
    ) -> Result<(mpsc::Sender<String>, broadcast::Receiver<String>, Vec<String>, bool, Option<String>, Option<String>, broadcast::Sender<String>)> {
        let parts = shlex::split(agent_command)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| anyhow::anyhow!(
                "Failed to parse agent command (check quoting): {}", agent_command
            ))?;
        if parts.is_empty() {
            anyhow::bail!("Empty agent command");
        }

        info!("🚀 Spawning agent: {} {:?} (cwd: {})", parts[0], &parts[1..], self.working_dir.display());

        let mut child = Command::new(&parts[0])
            .args(&parts[1..])
            .current_dir(&self.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false)
            .spawn()
            .context(format!("Failed to spawn agent command: {}", agent_command))?;

        let stdin = child.stdin.take().context("Failed to open agent stdin")?;
        let stdout = child.stdout.take().context("Failed to open agent stdout")?;
        let stderr = child.stderr.take().context("Failed to open agent stderr")?;

        // Channel: WebSocket messages to agent stdin (mpsc)
        let (ws_to_agent_tx, mut ws_to_agent_rx) = mpsc::channel::<String>(100);

        // Channel: agent stdout to WebSocket (broadcast, supports reconnection)
        let (agent_to_ws_tx, agent_to_ws_rx) = broadcast::channel::<String>(256);

        // Background task: forward ws_to_agent_rx to agent stdin
        let mut stdin_writer = stdin;
        tokio::spawn(async move {
            while let Some(msg) = ws_to_agent_rx.recv().await {
                if let Err(e) = stdin_writer.write_all(msg.as_bytes()).await {
                    error!("Failed to write to agent stdin: {}", e);
                    break;
                }
                if let Err(e) = stdin_writer.write_all(b"\n").await {
                    error!("Failed to write newline to agent stdin: {}", e);
                    break;
                }
                if let Err(e) = stdin_writer.flush().await {
                    error!("Failed to flush agent stdin: {}", e);
                    break;
                }
            }
            debug!("Pooled agent stdin writer task ended");
        });

        // Background task: forward agent stdout to broadcast channel
        let stdout_tx = agent_to_ws_tx.clone();
        let stdout_reader = BufReader::new(stdout);
        let push_relay_for_stdout: Option<Arc<PushRelayClient>> = self.push_relay.clone();
        let push_result_tx_for_stdout: Option<mpsc::Sender<bool>> = self.push_result_tx.clone();
        let initial_name = self.configured_agent_name.clone().unwrap_or_else(|| "Agent".to_string());
        let agent_name_shared = Arc::new(tokio::sync::RwLock::new(initial_name));
        let agent_name_for_stdout = Arc::clone(&agent_name_shared);
        let overflow_buffer = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let overflow_for_stdout = Arc::clone(&overflow_buffer);
        let max_buffer = self.config.max_buffer_size;
        let buffer_enabled = self.config.buffer_messages;
        let (stdout_kill_tx, mut stdout_kill_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut lines = stdout_reader.lines();
            loop {
            // Select between kill signal and next stdout line so kill() immediately
            // drops stdout_tx (closing the broadcast channel) even when an orphan
            // child process (e.g. node.js spawned by npx) is still running.
            let line = tokio::select! {
                biased;
                _ = &mut stdout_kill_rx => {
                    debug!("Stdout reader task received kill signal — stopping");
                    break;
                }
                result = lines.next_line() => {
                    match result {
                        Ok(Some(l)) => l,
                        _ => break,
                    }
                }
            };
            {
                debug!(
                    "Agent stdout ({} bytes)",
                    line.len(),
                );
                crate::file_log_layer::log_content_if_enabled(&line);

                // Attempt to send to broadcast channel
                match stdout_tx.send(line) {
                    Ok(receiver_count) => {
                        // Message was sent successfully; receiver_count = number of active WS clients
                        debug!("agent stdout → broadcast OK ({} receiver(s) connected)", receiver_count);
                    }
                    Err(e) => {
                        // No receivers = no WebSocket client connected; buffer the message and push
                        let msg = e.0;
                        if buffer_enabled {
                            let mut buf = overflow_for_stdout.lock().await;
                            if buf.len() < max_buffer {
                                debug!("0 receivers — buffering message #{} ({}B){}",
                                    buf.len() + 1,
                                    msg.len(),
                                    crate::file_log_layer::content_suffix(&msg, 120));
                                buf.push(msg);
                            } else {
                            }
                        } else {
                            debug!("0 receivers — buffering disabled, message dropped");
                        }
                        if let Some(ref push_relay) = push_relay_for_stdout {
                            let name = agent_name_for_stdout.read().await.clone();
                            debug!("triggering push notification (overflow-buffer path) for '{}'", name);
                            match push_relay.notify(&name).await {
                                Ok(sent) => {
                                    debug!("push relay notify: sent={}", sent);
                                    if sent {
                                        if let Some(ref tx) = push_result_tx_for_stdout {
                                            let _ = tx.try_send(true);
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!("push relay notify failed: {}", e);
                                    if let Some(ref tx) = push_result_tx_for_stdout {
                                        let _ = tx.try_send(false);
                                    }
                                }
                            }
                        } else {
                            debug!("no push relay configured — push skipped");
                        }
                    }
                }
            } // end line-processing block
            } // end loop
            debug!("Agent stdout reader task ended");
        });

        // Background task: log stderr
        let stderr_reader = BufReader::new(stderr);
        tokio::spawn(async move {
            let mut lines = stderr_reader.lines();
            while let Ok(Some(line)) = lines.next_line().await {
                debug!("Agent stderr ({} bytes){}", line.len(), crate::file_log_layer::content_suffix(&line, 200));
            }
            debug!("Agent stderr reader task ended");
        });

        let managed = ManagedAgent {
            process: child,
            ws_to_agent_tx: ws_to_agent_tx.clone(),
            agent_to_ws_tx,
            connected: true,
            disconnected_at: None,
            message_buffers: HashMap::new(),
            overflow_buffer,
            cached_init_response: None,
            stdout_kill_tx: Some(stdout_kill_tx),
            cached_session_response: None,
            agent_command: agent_command.to_string(),
            agent_name: agent_name_shared,
            suppress_response_id: Arc::new(std::sync::Mutex::new(None)),
            registered_push_tokens: Arc::new(std::sync::Mutex::new(HashSet::new())),
            connected_clients: Arc::new(std::sync::Mutex::new(HashMap::new())),
        };

        self.agents.insert(token.to_string(), managed);

        let broadcast_tx = self.agents.get(token).unwrap().agent_to_ws_tx.clone();

        Ok((ws_to_agent_tx, agent_to_ws_rx, Vec::new(), false, None, None, broadcast_tx))
    }

    /// Return a broadcast sender for a live agent, or None if the agent is gone.
    /// Used by connection handlers to send multi-device echo messages without
    /// holding a long-lived sender clone (which would prevent kill_all_agents()
    /// from closing the channel and triggering connected-client disconnects).
    pub fn get_broadcast_tx(&self, token: &str) -> Option<broadcast::Sender<String>> {
        self.agents.get(token).map(|a| a.agent_to_ws_tx.clone())
    }

    /// Mark a client as disconnected. The agent stays alive for idle_timeout.
    pub fn mark_disconnected(&mut self, token: &str) {
        if let Some(agent) = self.agents.get_mut(token) {
            debug!("Client disconnected, agent entering idle state (keep-alive)");
            agent.connected = false;
            agent.disconnected_at = Some(Instant::now());
        }
    }

    /// Cache the agent's `initialize` response so reconnections can skip re-initialization.
    /// Also extracts and stores the agent name from the response.
    pub fn cache_init_response(&mut self, token: &str, response: String) {
        if let Some(agent) = self.agents.get_mut(token) {
            debug!("Cached initialize response for agent (keep-alive)");
            // Only update name from ACP response when the user hasn't configured a custom name.
            if self.configured_agent_name.is_none() {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&response) {
                    let name = v["result"]["agentInfo"]["name"].as_str()
                        .or_else(|| v["result"]["serverInfo"]["name"].as_str());
                    if let Some(name) = name {
                        let agent_name = Arc::clone(&agent.agent_name);
                        let name_owned = name.to_string();
                        tokio::spawn(async move {
                            *agent_name.write().await = name_owned;
                        });
                        debug!("Agent name set to '{}' (from ACP initialize)", name);
                    }
                }
            }
            agent.cached_init_response = Some(response);
        }
    }

    /// Get the agent name for push notifications
    pub fn get_agent_name(&self, token: &str) -> Arc<tokio::sync::RwLock<String>> {
        self.agents.get(token)
            .map(|a| Arc::clone(&a.agent_name))
            .unwrap_or_else(|| Arc::new(tokio::sync::RwLock::new("Agent".to_string())))
    }

    /// Cache the agent's `createSession` response so reconnections reuse the same session ID
    pub fn cache_session_response(&mut self, token: &str, response: String) {
        if let Some(agent) = self.agents.get_mut(token) {
            debug!("Cached createSession response for agent (keep-alive)");
            agent.cached_session_response = Some(response);
        }
    }

    /// Get the cached session response for a token (used by the task scheduler).
    pub fn get_cached_session(&self, token: &str) -> Option<&str> {
        self.agents
            .get(token)
            .and_then(|a| a.cached_session_response.as_deref())
    }

    /// Get the shared suppress-response ID for a token (used by the task scheduler
    /// and connection handlers to suppress memory-compaction responses).
    pub fn get_suppress_response_id(&self, token: &str) -> Option<Arc<std::sync::Mutex<Option<String>>>> {
        self.agents
            .get(token)
            .map(|a| Arc::clone(&a.suppress_response_id))
    }

    /// Get the shared registered-push-tokens set for a token.
    pub fn get_registered_push_tokens(&self, token: &str) -> Option<Arc<std::sync::Mutex<HashSet<String>>>> {
        self.agents
            .get(token)
            .map(|a| Arc::clone(&a.registered_push_tokens))
    }

    /// Clear the cached session response (e.g., when agent reports "Session not found")
    pub fn clear_session_response(&mut self, token: &str) {
        if let Some(agent) = self.agents.get_mut(token) {
            if agent.cached_session_response.is_some() {
                debug!("Cleared cached session response for agent (session invalidated)");
                agent.cached_session_response = None;
            }
        }
    }

    /// Remove and kill an agent
    #[allow(dead_code)]
    pub async fn remove_agent(&mut self, token: &str) {
        if let Some(mut agent) = self.agents.remove(token) {
            agent.kill().await;
        }
    }

    /// Kill and remove all agents. Called when the agent command changes so the
    /// next connection spawns a fresh agent with the new command.
    pub async fn kill_all_agents(&mut self) {
        let keys: Vec<String> = self.agents.keys().cloned().collect();
        for key in keys {
            if let Some(mut agent) = self.agents.remove(&key) {
                agent.kill().await;
            }
        }
        info!("All agents killed (agent command update)");
        // Wake all bridge/ping health-monitor connections so they close immediately.
        // This lets mobile clients retry without waiting for the spawn-error backoff.
        self.kill_notify.notify_waiters();
    }

    /// Check for idle agents that have exceeded the timeout and kill them
    pub async fn reap_idle_agents(&mut self) {
        let timeout = self.config.idle_timeout;
        let mut to_remove = Vec::new();

        for (token, agent) in self.agents.iter_mut() {
            if !agent.is_alive() {
                debug!("Agent for token {}... died, removing", &token[..8.min(token.len())]);
                to_remove.push(token.clone());
                continue;
            }

            if !agent.connected {
                if let Some(disconnected_at) = agent.disconnected_at {
                    if disconnected_at.elapsed() > timeout {
                        debug!(
                            "Agent for token {}... idle for {:?}, terminating",
                            &token[..8.min(token.len())],
                            disconnected_at.elapsed()
                        );
                        to_remove.push(token.clone());
                    }
                }
            }
        }

        for token in to_remove {
            if let Some(mut agent) = self.agents.remove(&token) {
                agent.kill().await;
            }
        }
    }

    /// Get statistics
    pub fn stats(&self) -> AgentManagerStats {
        let total = self.agents.len();
        let connected = self.agents.values().filter(|a| a.connected).count();
        let idle = total - connected;
        AgentManagerStats {
            total,
            connected,
            idle,
        }
    }

    /// Check if the manager contains an agent for the given token
    #[allow(dead_code)]
    pub fn contains(&self, token: &str) -> bool {
        self.agents.contains_key(token)
    }

    /// Kill a specific agent's process (for testing).
    /// Returns true if the agent existed.
    #[allow(dead_code)]
    pub async fn kill_agent(&mut self, token: &str) -> bool {
        if let Some(agent) = self.agents.get_mut(token) {
            agent.kill().await;
            true
        } else {
            false
        }
    }

    /// Buffer a message for a disconnected agent
    /// Buffer a message for a specific device. Called when a WebSocket send fails
    /// in Task 2 (device disconnected mid-session while other devices may still be connected).
    pub fn buffer_message_for_device(&mut self, token: &str, device_id: &str, message: String) {
        if !self.config.buffer_messages {
            return;
        }
        if let Some(agent) = self.agents.get_mut(token) {
            // Enforce per-agent device buffer cap
            if !agent.message_buffers.contains_key(device_id)
                && agent.message_buffers.len() >= self.config.max_devices
            {
                // Evict the oldest disconnected device buffer
                let connected = agent.connected_clients.lock()
                    .map(|g| g.keys().cloned().collect::<HashSet<_>>())
                    .unwrap_or_default();
                let evict_key = agent.message_buffers.keys()
                    .find(|k| !connected.contains(*k))
                    .cloned();
                if let Some(key) = evict_key {
                    debug!("Evicting orphaned device buffer for {} to make room for {}", key, device_id);
                    agent.message_buffers.remove(&key);
                } else {
                    error!("All {} device buffers are for connected devices, dropping message for {}", self.config.max_devices, device_id);
                    return;
                }
            }
            let buf = agent.message_buffers.entry(device_id.to_string()).or_default();
            if buf.len() < self.config.max_buffer_size {
                buf.push(message);
            } else {
                error!("Message buffer full for device {}, dropping message", device_id);
            }
        }
    }

    /// Shut down all agents
    #[allow(dead_code)]
    pub async fn shutdown_all(&mut self) {
        info!("Shutting down all agents ({} total)", self.agents.len());
        let tokens: Vec<String> = self.agents.keys().cloned().collect();
        for token in tokens {
            if let Some(mut agent) = self.agents.remove(&token) {
                agent.kill().await;
            }
        }
    }
}

/// Agent manager statistics
#[derive(Debug)]
pub struct AgentManagerStats {
    pub total: usize,
    pub connected: usize,
    pub idle: usize,
}

impl std::fmt::Display for AgentManagerStats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "AgentManager: {} agents ({} connected, {} idle)",
            self.total, self.connected, self.idle
        )
    }
}

/// Start the background reaper task that periodically checks for idle agents
pub fn start_reaper(pool: Arc<RwLock<AgentManager>>, check_interval: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(check_interval);
        loop {
            interval.tick().await;
            let mut pool = pool.write().await;
            pool.reap_idle_agents().await;
            let stats = pool.stats();
            if stats.total > 0 {
                debug!("AgentManager stats: {}", stats);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> AgentManagerConfig {
        AgentManagerConfig {
            idle_timeout: Duration::from_secs(2),
            buffer_messages: true,
            max_buffer_size: 5,
            ..AgentManagerConfig::default()
        }
    }

    // ── AgentManagerConfig defaults ──────────────────────────────────────────

    #[test]
    fn config_default_values() {
        let cfg = AgentManagerConfig::default();
        assert_eq!(cfg.idle_timeout, Duration::from_secs(1800));
        assert!(cfg.buffer_messages);
        assert_eq!(cfg.max_buffer_size, 10_000);
        assert_eq!(cfg.max_devices, 3);
    }

    // ── AgentManager::new ───────────────────────────────────────────────

    #[test]
    fn new_manager_is_empty() {
        let mgr = AgentManager::new(test_config());
        let stats = mgr.stats();
        assert_eq!(stats.total, 0);
        assert_eq!(stats.connected, 0);
        assert_eq!(stats.idle, 0);
    }

    // ── get_or_spawn ─────────────────────────────────────────────────

    #[tokio::test]
    async fn spawn_new_agent_with_cat() {
        let mut pool = AgentManager::new(test_config());
        let result = pool.get_or_spawn("token_a", "cat", "device_a").await;
        assert!(result.is_ok());

        let (_tx, _rx, buffered, was_reused, cached_init, _cached_session, _) = result.unwrap();
        assert!(!was_reused, "first spawn should not be reused");
        assert!(buffered.is_empty(), "first spawn should have no buffered msgs");
        assert!(cached_init.is_none(), "first spawn should have no cached init");

        let stats = pool.stats();
        assert_eq!(stats.total, 1);
        assert_eq!(stats.connected, 1);

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn reuse_existing_agent() {
        let mut pool = AgentManager::new(test_config());

        // First spawn
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        pool.mark_disconnected("token_a");

        // Reconnect
        let (_tx, _rx, _buf, was_reused, _cached, _, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(was_reused, "second call should reuse the agent");
        assert_eq!(pool.stats().total, 1);

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn spawn_different_tokens() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        let _ = pool.get_or_spawn("token_b", "cat", "device_b").await.unwrap();

        assert_eq!(pool.stats().total, 2);
        assert_eq!(pool.stats().connected, 2);

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn spawn_with_invalid_command_fails() {
        let mut pool = AgentManager::new(test_config());
        let result = pool.get_or_spawn("token_a", "nonexistent_binary_xyz_42", "device_a").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn spawn_with_empty_command_fails() {
        let mut pool = AgentManager::new(test_config());
        let result = pool.get_or_spawn("token_a", "", "device_a").await;
        assert!(result.is_err());
    }

    // ── mark_disconnected / mark_connected ───────────────────────────

    #[tokio::test]
    async fn mark_disconnected_updates_state() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        assert!(pool.agents.get("token_a").unwrap().connected);

        pool.mark_disconnected("token_a");

        let agent = pool.agents.get("token_a").unwrap();
        assert!(!agent.connected);
        assert!(agent.disconnected_at.is_some());

        let stats = pool.stats();
        assert_eq!(stats.connected, 0);
        assert_eq!(stats.idle, 1);

        pool.shutdown_all().await;
    }

    // ── broadcast receiver deduplication (regression for duplicate messages) ─────
    //
    // When a client disconnects and reconnects, the bridge calls:
    //   agent_to_ws.abort();
    //   let _ = agent_to_ws.await;   ← the fix
    //   pool.mark_disconnected(token);
    //
    // Without the `await`, the aborted task's broadcast::Receiver isn't dropped
    // before the reconnecting client calls get_or_spawn() → subscribe(), leaving
    // 2 live receivers on the channel.  Every agent message is then forwarded
    // twice — duplicated responses on iOS.
    //
    // This test reproduces the exact sequence to prove that:
    //   1. abort + await leaves exactly 1 receiver after reconnect.
    //   2. A broadcast message is received exactly once.
    #[tokio::test]
    async fn reconnect_does_not_duplicate_broadcast_messages() {
        let mut pool = AgentManager::new(test_config());

        // ── first "connection": get a subscriber ──────────────────────────────
        let (_, rx1, _, _, _, _, _) = pool.get_or_spawn("tok", "cat", "device_tok").await.unwrap();

        // Simulate Task 2 (agent_to_ws in bridge.rs) holding the receiver.
        let task = tokio::spawn(async move {
            let mut rx = rx1;
            loop {
                match rx.recv().await {
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });

        // ── connection ends: abort AND await (the fix) ────────────────────────
        task.abort();
        let _ = task.await; // ensures rx1 is dropped before we continue

        pool.mark_disconnected("tok");

        // ── reconnect: second subscriber ──────────────────────────────────────
        let (_, mut rx2, _, _, _, _, _) = pool.get_or_spawn("tok", "cat", "device_tok").await.unwrap();

        let tx = pool.agents.get("tok").unwrap().agent_to_ws_tx.clone();

        // Exactly 1 receiver must be active — no stale subscriber from task above.
        assert_eq!(tx.receiver_count(), 1, "stale receiver from aborted task still alive");

        // Send one message; it must arrive exactly once.
        tx.send("hello".to_string()).expect("send failed");
        let msg = rx2.try_recv().expect("message not received");
        assert_eq!(msg, "hello");
        // No duplicate.
        assert!(
            rx2.try_recv().is_err(),
            "message received more than once — duplicate broadcast regression"
        );

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn reconnect_clears_disconnected_state() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        pool.mark_disconnected("token_a");

        // Reconnect
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        let agent = pool.agents.get("token_a").unwrap();
        assert!(agent.connected);
        assert!(agent.disconnected_at.is_none());

        pool.shutdown_all().await;
    }

    // ── idle timeout / reap ──────────────────────────────────────────

    #[tokio::test]
    async fn reap_removes_timed_out_agents() {
        let cfg = AgentManagerConfig {
            idle_timeout: Duration::from_millis(50),

            buffer_messages: false,
            max_buffer_size: 100,
            ..AgentManagerConfig::default()
        };
        let mut pool = AgentManager::new(cfg);

        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        pool.mark_disconnected("token_a");

        // Wait for timeout
        tokio::time::sleep(Duration::from_millis(100)).await;

        pool.reap_idle_agents().await;
        assert_eq!(pool.stats().total, 0, "timed-out agent should be reaped");
    }

    #[tokio::test]
    async fn reap_keeps_connected_agents() {
        let cfg = AgentManagerConfig {
            idle_timeout: Duration::from_millis(50),

            buffer_messages: false,
            max_buffer_size: 100,
            ..AgentManagerConfig::default()
        };
        let mut pool = AgentManager::new(cfg);

        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        // Don't disconnect — stays connected

        tokio::time::sleep(Duration::from_millis(100)).await;

        pool.reap_idle_agents().await;
        assert_eq!(pool.stats().total, 1, "connected agent should survive reaping");

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn reap_keeps_recently_disconnected() {
        let cfg = AgentManagerConfig {
            idle_timeout: Duration::from_secs(60),

            buffer_messages: false,
            max_buffer_size: 100,
            ..AgentManagerConfig::default()
        };
        let mut pool = AgentManager::new(cfg);

        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        pool.mark_disconnected("token_a");

        // Not enough time for timeout
        pool.reap_idle_agents().await;
        assert_eq!(pool.stats().total, 1, "recently-disconnected agent should survive");

        pool.shutdown_all().await;
    }

    // ── message buffering ────────────────────────────────────────────

    #[tokio::test]
    async fn buffer_message_stores_messages() {
        let mut pool = AgentManager::new(test_config()); // buffer_messages = true, max_buffer_size = 5
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        pool.mark_disconnected("token_a");

        pool.buffer_message_for_device("token_a", "device_a", "msg1".into());
        pool.buffer_message_for_device("token_a", "device_a", "msg2".into());

        let agent = pool.agents.get("token_a").unwrap();
        let buf = agent.message_buffers.get("device_a").unwrap();
        assert_eq!(buf.len(), 2);
        assert_eq!(buf[0], "msg1");
        assert_eq!(buf[1], "msg2");

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn buffer_message_respects_max_size() {
        let mut pool = AgentManager::new(test_config()); // max_buffer_size = 5
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        for i in 0..10 {
            pool.buffer_message_for_device("token_a", "device_a", format!("msg{}", i));
        }

        let agent = pool.agents.get("token_a").unwrap();
        let buf = agent.message_buffers.get("device_a").unwrap();
        assert_eq!(buf.len(), 5, "should cap at max_buffer_size");

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn buffer_disabled_drops_messages() {
        let cfg = AgentManagerConfig {
            buffer_messages: false,
            ..test_config()
        };
        let mut pool = AgentManager::new(cfg);
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        pool.buffer_message_for_device("token_a", "device_a", "msg1".into());

        let agent = pool.agents.get("token_a").unwrap();
        assert!(agent.message_buffers.is_empty(), "buffering disabled, should drop");

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn reconnect_drains_device_buffer() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        pool.mark_disconnected("token_a");

        pool.buffer_message_for_device("token_a", "device_a", "buffered1".into());
        pool.buffer_message_for_device("token_a", "device_a", "buffered2".into());

        // Reconnect — get_or_spawn returns this device's buffered messages
        let (_tx, _rx, buffered, was_reused, _cached, _, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(was_reused);
        assert_eq!(buffered.len(), 2);
        assert_eq!(buffered[0], "buffered1");
        assert_eq!(buffered[1], "buffered2");

        // Device buffer should be drained
        let agent = pool.agents.get("token_a").unwrap();
        assert!(!agent.message_buffers.contains_key("device_a"));

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn buffer_per_device_isolation() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        pool.mark_disconnected("token_a");

        // Buffer messages for two different devices
        pool.buffer_message_for_device("token_a", "device_a", "for_a".into());
        pool.buffer_message_for_device("token_a", "device_b", "for_b".into());

        // Device A reconnects — only gets its own buffer
        let (_tx, _rx, buffered, _, _, _, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert_eq!(buffered.len(), 1);
        assert_eq!(buffered[0], "for_a");

        // Device B's buffer is still there
        let agent = pool.agents.get("token_a").unwrap();
        let buf_b = agent.message_buffers.get("device_b").unwrap();
        assert_eq!(buf_b.len(), 1);
        assert_eq!(buf_b[0], "for_b");

        pool.shutdown_all().await;
    }

    // ── remove_agent / shutdown_all ──────────────────────────────────

    #[tokio::test]
    async fn remove_agent_kills_and_removes() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert_eq!(pool.stats().total, 1);

        pool.remove_agent("token_a").await;
        assert_eq!(pool.stats().total, 0);
    }

    #[tokio::test]
    async fn shutdown_all_clears_pool() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("t1", "cat", "device_1").await.unwrap();
        let _ = pool.get_or_spawn("t2", "cat", "device_2").await.unwrap();
        let _ = pool.get_or_spawn("t3", "cat", "device_3").await.unwrap();
        assert_eq!(pool.stats().total, 3);

        pool.shutdown_all().await;
        assert_eq!(pool.stats().total, 0);
    }

    // ── stats ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn stats_reflect_state() {
        let mut mgr = AgentManager::new(test_config());
        let _ = mgr.get_or_spawn("t1", "cat", "device_1").await.unwrap();
        let _ = mgr.get_or_spawn("t2", "cat", "device_2").await.unwrap();
        mgr.mark_disconnected("t2");

        let s = mgr.stats();
        assert_eq!(s.total, 2);
        assert_eq!(s.connected, 1);
        assert_eq!(s.idle, 1);
        assert!(format!("{}", s).contains("2 agents"));

        mgr.shutdown_all().await;
    }

    // ── is_alive ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn dead_agent_is_replaced_on_reconnect() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        // Kill the agent manually
        pool.agents.get_mut("token_a").unwrap().kill().await;
        // Give the process a moment to exit
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Reconnect should spawn fresh
        let (_tx, _rx, _buf, was_reused, _cached, _, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(!was_reused, "dead agent should be replaced, not reused");

        pool.shutdown_all().await;
    }

    // ── start_reaper ─────────────────────────────────────────────────

    #[tokio::test]
    async fn reaper_task_cleans_up() {
        let cfg = AgentManagerConfig {
            idle_timeout: Duration::from_millis(50),

            buffer_messages: false,
            max_buffer_size: 100,
            ..AgentManagerConfig::default()
        };
        let pool = Arc::new(RwLock::new(AgentManager::new(cfg)));

        // Spawn and disconnect an agent
        {
            let mut p = pool.write().await;
            let _ = p.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
            p.mark_disconnected("token_a");
        }

        // Start reaper with short interval
        let handle = start_reaper(Arc::clone(&pool), Duration::from_millis(30));

        // Wait for reaper to run at least once past the idle timeout
        tokio::time::sleep(Duration::from_millis(200)).await;

        let stats = pool.read().await.stats();
        assert_eq!(stats.total, 0, "reaper should have cleaned up the idle agent");

        handle.abort();
    }

    // ── cached initialize response ───────────────────────────────────

    #[tokio::test]
    async fn cache_init_response_stores_and_returns() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        // No cached response initially
        let agent = pool.agents.get("token_a").unwrap();
        assert!(agent.cached_init_response.is_none());

        // Cache a response
        let fake_init = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#.to_string();
        pool.cache_init_response("token_a", fake_init.clone());

        let agent = pool.agents.get("token_a").unwrap();
        assert_eq!(agent.cached_init_response.as_deref(), Some(fake_init.as_str()));

        // Disconnect and reconnect — cached response should be returned
        pool.mark_disconnected("token_a");
        let (_tx, _rx, _buf, was_reused, cached, _, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(was_reused);
        assert_eq!(cached.as_deref(), Some(fake_init.as_str()));

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn no_cached_init_for_fresh_spawn() {
        let mut pool = AgentManager::new(test_config());
        let (_tx, _rx, _buf, was_reused, cached, _, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(!was_reused);
        assert!(cached.is_none(), "fresh spawn should have no cached init");

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn dead_agent_loses_cached_init() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        pool.cache_init_response(
            "token_a",
            r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#.to_string(),
        );

        // Kill the agent
        pool.agents.get_mut("token_a").unwrap().kill().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Reconnect — dead agent is replaced, so cached init is gone
        let (_tx, _rx, _buf, was_reused, cached, _, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(!was_reused, "dead agent should be replaced");
        assert!(cached.is_none(), "dead agent's cached init should not carry over");

        pool.shutdown_all().await;
    }

    // ── cached session response ──────────────────────────────────────

    #[tokio::test]
    async fn cache_session_response_stores_and_returns() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        // No cached session response initially
        let agent = pool.agents.get("token_a").unwrap();
        assert!(agent.cached_session_response.is_none());

        // Cache a session response
        let fake_session = r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses-abc-123"}}"#.to_string();
        pool.cache_session_response("token_a", fake_session.clone());

        let agent = pool.agents.get("token_a").unwrap();
        assert_eq!(agent.cached_session_response.as_deref(), Some(fake_session.as_str()));

        // Disconnect and reconnect — cached session response should be returned
        pool.mark_disconnected("token_a");
        let (_tx, _rx, _buf, was_reused, _cached_init, cached_session, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(was_reused);
        assert_eq!(cached_session.as_deref(), Some(fake_session.as_str()));

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn no_cached_session_for_fresh_spawn() {
        let mut pool = AgentManager::new(test_config());
        let (_tx, _rx, _buf, was_reused, _cached_init, cached_session, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(!was_reused);
        assert!(cached_session.is_none(), "fresh spawn should have no cached session");

        pool.shutdown_all().await;
    }

    #[tokio::test]
    async fn dead_agent_loses_cached_session() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        pool.cache_session_response(
            "token_a",
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses-abc-123"}}"#.to_string(),
        );

        // Kill the agent
        pool.agents.get_mut("token_a").unwrap().kill().await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Reconnect — dead agent is replaced, so cached session is gone
        let (_tx, _rx, _buf, was_reused, _cached_init, cached_session, _) = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();
        assert!(!was_reused, "dead agent should be replaced");
        assert!(cached_session.is_none(), "dead agent's cached session should not carry over");

        pool.shutdown_all().await;
    }

    // ── connected_clients eviction (duplicate-response prevention) ───

    /// A fresh ManagedAgent has an empty eviction map — no prior connections.
    #[tokio::test]
    async fn connected_clients_starts_empty() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        let agent = pool.agents.get("token_a").unwrap();
        assert!(
            agent.connected_clients.lock().unwrap().is_empty(),
            "connected_clients should be empty on fresh spawn"
        );

        pool.shutdown_all().await;
    }

    /// When the same device reconnects, inserting its device_client_id again
    /// displaces the old sender and returns it, so the caller can send the
    /// eviction signal to the stale connection.
    #[tokio::test]
    async fn same_device_reconnect_delivers_eviction_signal() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        let clients = pool
            .agents
            .get("token_a")
            .unwrap()
            .connected_clients
            .clone();

        // First connection from device-X registers its eviction receiver.
        let (tx1, rx1) = oneshot::channel::<()>();
        clients.lock().unwrap().insert("device-X".to_string(), tx1);

        // Same device reconnects — inserts a new sender, gets the old one back.
        let (tx2, _rx2) = oneshot::channel::<()>();
        let old_tx = clients.lock().unwrap().insert("device-X".to_string(), tx2);

        assert!(
            old_tx.is_some(),
            "inserting the same device_client_id should displace the old sender"
        );

        // The new connection fires the eviction signal on the old sender.
        old_tx.unwrap().send(()).unwrap();

        // The stale connection's receiver resolves — it can now close.
        rx1.await.expect("eviction signal must reach the stale connection's receiver");

        pool.shutdown_all().await;
    }

    /// Two different device IDs must not displace each other.
    /// Multi-device use (e.g. iPhone + iPad connected simultaneously) is intentional.
    #[tokio::test]
    async fn different_devices_do_not_evict_each_other() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("token_a", "cat", "device_a").await.unwrap();

        let clients = pool
            .agents
            .get("token_a")
            .unwrap()
            .connected_clients
            .clone();

        let (tx_a, _rx_a) = oneshot::channel::<()>();
        let (tx_b, _rx_b) = oneshot::channel::<()>();
        clients.lock().unwrap().insert("device-A".to_string(), tx_a);
        let displaced = clients.lock().unwrap().insert("device-B".to_string(), tx_b);

        assert!(
            displaced.is_none(),
            "inserting a different device_client_id must not displace an existing entry"
        );
        assert_eq!(
            clients.lock().unwrap().len(),
            2,
            "both devices should coexist in the eviction map"
        );

        pool.shutdown_all().await;
    }

    /// The eviction receiver stays unresolved until the signal is explicitly sent.
    /// This is a pure sync test — no agent or process needed.
    #[test]
    fn eviction_rx_is_pending_until_signal_sent() {
        let (tx, mut rx) = oneshot::channel::<()>();

        // Before signal: receiver is not ready.
        assert!(
            rx.try_recv().is_err(),
            "eviction receiver must be pending before the signal is sent"
        );

        // Send eviction signal.
        tx.send(()).unwrap();

        // After signal: receiver resolves.
        assert!(
            rx.try_recv().is_ok(),
            "eviction receiver must resolve immediately after the signal is sent"
        );
    }
}
