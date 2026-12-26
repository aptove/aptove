use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::sync::broadcast;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response, ErrorResponse};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::tungstenite::http::StatusCode;
use subtle::ConstantTimeEq;
use tracing::{debug, error, info, warn};

use crate::agent_manager::AgentManager;
use crate::common_config::SlashCommandConfig;
use crate::rate_limiter::RateLimiter;
use crate::tls::TlsConfig;
use crate::pairing::{PairingManager, PairingError, PairingErrorResponse};
use crate::push::PushRelayClient;

// ---------------------------------------------------------------------------
// Webhook support types
// ---------------------------------------------------------------------------

/// Information about a resolved webhook trigger, returned by the resolver.
#[derive(Debug, Clone)]
pub struct WebhookTarget {
    pub workspace_id: String,
    pub trigger_id: String,
    pub trigger_name: String,
    pub rate_limit_per_minute: u32,
    pub hmac_secret: Option<String>,
    pub accepted_content_types: Vec<String>,
}

/// Async callback used by `StdioBridge` to look up a trigger token.
///
/// Implementors (e.g., `agent-bridge`) resolve the token via `TriggerStore`.
/// Returns `Some(target)` if the token is valid and trigger is enabled,
/// `None` if unknown or disabled.
pub type WebhookResolverFn =
    Arc<dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<WebhookTarget>> + Send>> + Send + Sync>;

/// Per-trigger sliding-window rate limiter (used internally by the bridge).
struct TriggerRateLimiter {
    /// token → timestamps of recent events (last 60 s)
    windows: HashMap<String, Vec<Instant>>,
}

impl TriggerRateLimiter {
    fn new() -> Self {
        Self { windows: HashMap::new() }
    }

    /// Returns `true` if the event is allowed, `false` if rate-limited.
    fn check_and_record(&mut self, token: &str, limit_per_minute: u32) -> bool {
        if limit_per_minute == 0 {
            return true; // unlimited
        }
        let now = Instant::now();
        let window = Duration::from_secs(60);
        let stamps = self.windows.entry(token.to_string()).or_default();
        stamps.retain(|t| now.duration_since(*t) < window);
        if stamps.len() >= limit_per_minute as usize {
            return false;
        }
        stamps.push(now);
        true
    }
}

/// Describes how the bridge connects to the ACP agent backend.
#[derive(Clone)]
pub enum AgentHandle {
    /// Spawn an external subprocess (existing behavior).
    /// The command is behind an Arc<Mutex> so it can be hot-reloaded without
    /// restarting the bridge transport.
    Command(Arc<std::sync::Mutex<String>>),
    /// Communicate via in-process channels (embedded mode).
    InProcess {
        stdin_tx: mpsc::Sender<Vec<u8>>,
        stdout_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>>,
    },
}

/// Bridge between stdio-based ACP agents and WebSocket clients
pub struct StdioBridge {
    agent_handle: AgentHandle,
    port: u16,
    bind_addr: String,
    auth_token: Option<String>,
    rate_limiter: Arc<RateLimiter>,
    tls_config: Option<Arc<TlsConfig>>,
    pairing_manager: Option<Arc<PairingManager>>,
    agent_manager: Option<Arc<tokio::sync::RwLock<AgentManager>>>,
    push_relay: Option<Arc<PushRelayClient>>,
    /// Optional resolver for webhook token → trigger mapping.
    webhook_resolver: Option<WebhookResolverFn>,
    /// Per-trigger sliding-window rate limiter.
    webhook_rate_limiter: Arc<Mutex<TriggerRateLimiter>>,
    /// When `true`, TLS is handled by an external proxy (e.g. Tailscale serve
    /// or Cloudflare). Suppresses the "TLS disabled" warning since the
    /// public-facing connection is still encrypted end-to-end.
    external_tls: bool,
    /// Working directory for spawned agent processes.
    working_dir: PathBuf,
    /// Slash commands to inject via `available_commands_update` after every
    /// session/new or session/load, for agents that don't send the notification
    /// themselves (e.g. Copilot CLI).
    slash_commands: Arc<Vec<SlashCommandConfig>>,
    /// Path to MEMORY.md — loaded into context on new sessions and appended
    /// to by `bridge/appendMemory` notifications from clients.
    memory_path: Option<PathBuf>,
    /// Maximum size of MEMORY.md in bytes. Warn at 80%, block appends at 100%.
    memory_max_bytes: u64,
    /// Maximum WebSocket message size in bytes.
    ws_max_message_bytes: usize,
    /// Stable UUID identifying this bridge instance (from CommonConfig.agent_id).
    /// Sent to every connected client as the first `bridge/identify` notification
    /// so the mobile app can verify it connected to the expected bridge.
    bridge_agent_id: String,
    /// User-visible name for this agent instance, included in `bridge/identify` and
    /// used as the push notification title.
    agent_name: String,
    /// Config directory for persisting name changes received via `bridge/setAgentName`.
    config_dir: Option<PathBuf>,
    /// Directory for scheduled task JSON files (`~/.aptove/projects/<cwd>/tasks/`).
    tasks_dir: Option<PathBuf>,
    /// Notifies the TUI when an iOS client updates the agent command via
    /// `bridge/setAgentCommand`, so the TUI's in-memory config stays in sync.
    agent_cmd_changed_tx: Option<mpsc::Sender<String>>,
}

impl StdioBridge {
    pub fn new(agent_command: String, port: u16) -> Self {
        Self {
            agent_handle: AgentHandle::Command(Arc::new(std::sync::Mutex::new(agent_command))),
            port,
            bind_addr: "0.0.0.0".to_string(),
            auth_token: None,
            rate_limiter: Arc::new(RateLimiter::new(5, 30)),
            tls_config: None,
            pairing_manager: None,
            agent_manager: None,
            push_relay: None,
            webhook_resolver: None,
            webhook_rate_limiter: Arc::new(Mutex::new(TriggerRateLimiter::new())),
            external_tls: false,
            working_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            slash_commands: Arc::new(Vec::new()),
            memory_path: None,
            memory_max_bytes: 1024 * 1024,       // 1 MB default
            ws_max_message_bytes: 50 * 1024 * 1024, // 50 MB default
            bridge_agent_id: String::new(),
            agent_name: String::new(),
            config_dir: None,
            tasks_dir: None,
            agent_cmd_changed_tx: None,
        }
    }

    /// Set the path to MEMORY.md for persistent memory injection.
    pub fn with_memory_path(mut self, path: PathBuf) -> Self {
        self.memory_path = Some(path);
        self
    }

    /// Set the maximum MEMORY.md file size in bytes.
    pub fn with_memory_max_bytes(mut self, bytes: u64) -> Self {
        self.memory_max_bytes = bytes;
        self
    }

    /// Set the maximum WebSocket message size in bytes.
    pub fn with_ws_max_message_bytes(mut self, bytes: usize) -> Self {
        self.ws_max_message_bytes = bytes;
        self
    }

    /// Set the stable bridge agent ID (from CommonConfig.agent_id).
    /// This is sent to every connecting client as the first message so
    /// the mobile app can verify it connected to the expected bridge.
    pub fn with_bridge_agent_id(mut self, id: String) -> Self {
        self.bridge_agent_id = id;
        self
    }

    /// Set the user-visible agent name included in `bridge/identify` params.
    pub fn with_agent_name(mut self, name: String) -> Self {
        self.agent_name = name;
        self
    }

    /// Set the config directory for persisting name changes from `bridge/setAgentName`.
    pub fn with_config_dir(mut self, dir: PathBuf) -> Self {
        self.config_dir = Some(dir);
        self
    }

    /// Set a channel to notify the TUI when an iOS client updates the agent command.
    pub fn with_agent_cmd_changed_tx(mut self, tx: mpsc::Sender<String>) -> Self {
        self.agent_cmd_changed_tx = Some(tx);
        self
    }

    /// Set the directory for scheduled task files.
    pub fn with_tasks_dir(mut self, dir: PathBuf) -> Self {
        self.tasks_dir = Some(dir);
        self
    }

    /// Set slash commands to inject after session creation for agents that
    /// don't send `available_commands_update` themselves.
    pub fn with_slash_commands(mut self, commands: Vec<SlashCommandConfig>) -> Self {
        self.slash_commands = Arc::new(commands);
        self
    }

    /// Set the working directory for spawned agent processes.
    /// By default this is the directory where the bridge was started.
    pub fn with_working_dir(mut self, dir: PathBuf) -> Self {
        self.working_dir = dir;
        self
    }

    /// Mark this bridge as sitting behind an external TLS proxy (e.g. Tailscale
    /// serve, Cloudflare tunnel). Suppresses the spurious "TLS disabled" warning
    /// since the public connection is already encrypted end-to-end.
    pub fn with_external_tls(mut self) -> Self {
        self.external_tls = true;
        self
    }

    /// Use an in-process agent handle instead of spawning a subprocess.
    pub fn with_agent_handle(mut self, handle: AgentHandle) -> Self {
        self.agent_handle = handle;
        self
    }

    /// Returns the Arc<Mutex<String>> backing the agent command, so callers
    /// can send a hot-reload update without restarting the bridge.
    pub fn agent_command_arc(&self) -> Option<Arc<std::sync::Mutex<String>>> {
        if let AgentHandle::Command(ref arc) = self.agent_handle {
            Some(Arc::clone(arc))
        } else {
            None
        }
    }

    /// Set the bind address
    pub fn with_bind_addr(mut self, addr: String) -> Self {
        self.bind_addr = addr;
        self
    }

    /// Set the required authentication token
    pub fn with_auth_token(mut self, token: Option<String>) -> Self {
        self.auth_token = token;
        self
    }

    /// Set the rate limiter configuration
    pub fn with_rate_limits(mut self, max_connections_per_ip: usize, max_attempts_per_minute: usize) -> Self {
        self.rate_limiter = Arc::new(RateLimiter::new(max_connections_per_ip, max_attempts_per_minute));
        self
    }

    /// Enable TLS with the given configuration
    pub fn with_tls(mut self, tls_config: TlsConfig) -> Self {
        self.tls_config = Some(Arc::new(tls_config));
        self
    }

    /// Enable pairing with the given manager
    pub fn with_pairing(mut self, pairing_manager: Arc<PairingManager>) -> Self {
        self.pairing_manager = Some(pairing_manager);
        self
    }

    /// Enable agent pool for keep-alive sessions
    pub fn with_agent_manager(mut self, pool: Arc<tokio::sync::RwLock<AgentManager>>) -> Self {
        self.agent_manager = Some(pool);
        self
    }

    /// Enable push notifications via relay
    pub fn with_push_relay(mut self, client: Arc<PushRelayClient>) -> Self {
        self.push_relay = Some(client);
        self
    }

    /// Enable webhook trigger resolution. When set, incoming `POST /webhook/<token>`
    /// requests are handled: the resolver is called to look up the trigger, and a
    /// `triggers/execute` ACP notification is sent to the in-process agent.
    pub fn with_webhook_resolver(mut self, resolver: WebhookResolverFn) -> Self {
        self.webhook_resolver = Some(resolver);
        self
    }

    /// Get a reference to the pairing manager (if enabled)
    #[allow(dead_code)]
    pub fn pairing_manager(&self) -> Option<&Arc<PairingManager>> {
        self.pairing_manager.as_ref()
    }

    /// Start the bridge server.
    /// `update_rx` receives new agent command strings for hot-reload.
    /// When a command arrives, all existing pool agents are killed and the
    /// command Arc is updated; the next connection spawns a fresh agent.
    pub async fn start(&self, mut update_rx: tokio::sync::mpsc::Receiver<String>) -> Result<()> {
        let addr = format!("{}:{}", self.bind_addr, self.port);
        let listener = TcpListener::bind(&addr)
            .await
            .context(format!("Failed to bind to {}", addr))?;

        let protocol = if self.tls_config.is_some() { "wss" } else { "ws" };
        info!("✅ WebSocket server listening on {} ({}://{})", addr, protocol, addr);
        
        if self.tls_config.is_some() {
            debug!("🔒 TLS enabled");
        } else if self.external_tls {
            debug!("🔒 TLS handled by external proxy (Tailscale / Cloudflare)");
        } else {
            warn!("⚠️  TLS disabled - connections are not encrypted!");
        }

        if self.auth_token.is_some() {
            debug!("🔐 Authentication required for connections");
        } else {
            warn!("⚠️  Authentication disabled - connections are not secured!");
        }

        if self.pairing_manager.is_some() {
            debug!("🔗 Pairing endpoint available at /pair/<transport>");
        }
        
        info!("🤖 Ready to accept mobile connections...");

        let auth_token = Arc::new(self.auth_token.clone());
        let rate_limiter = Arc::clone(&self.rate_limiter);
        let tls_config = self.tls_config.clone();
        let pairing_manager = self.pairing_manager.clone();
        let webhook_resolver = self.webhook_resolver.clone();
        let webhook_rate_limiter = Arc::clone(&self.webhook_rate_limiter);

        loop {
            tokio::select! {
                accept_result = listener.accept() => {
                    match accept_result {
                        Ok((stream, addr)) => {
                            // Extract IP for rate limiting
                            let client_ip = addr.ip();

                            // Check rate limits before processing
                            if let Err(e) = rate_limiter.check_connection(client_ip).await {
                                warn!("🚫 Rate limit exceeded for {}: {}", client_ip, e);
                                // Connection will be dropped, client should retry later
                                continue;
                            }

                            info!("📱 New connection from: {}", addr);
                            let agent_handle = self.agent_handle.clone();
                            let auth_token = Arc::clone(&auth_token);
                            let rate_limiter = Arc::clone(&rate_limiter);
                            let tls_config = tls_config.clone();
                            let pairing_manager = pairing_manager.clone();
                            let agent_manager = self.agent_manager.clone();
                            let push_relay = self.push_relay.clone();
                            let webhook_resolver = webhook_resolver.clone();
                            let webhook_rate_limiter = Arc::clone(&webhook_rate_limiter);
                            let client_ip_str = addr.ip().to_string();
                            let working_dir = self.working_dir.clone();
                            let slash_commands = Arc::clone(&self.slash_commands);
                            let memory_path = self.memory_path.clone();
                            let memory_max_bytes = self.memory_max_bytes;
                            let ws_max_message_bytes = self.ws_max_message_bytes;
                            let bridge_agent_id = self.bridge_agent_id.clone();
                            let agent_name = self.agent_name.clone();
                            let config_dir = self.config_dir.clone();
                            let tasks_dir = self.tasks_dir.clone();
                            let cmd_changed_tx = self.agent_cmd_changed_tx.clone();

                            tokio::spawn(async move {
                                // Register connection
                                rate_limiter.add_connection(client_ip).await;

                                let result = if let Some(tls) = tls_config {
                                    // TLS connection
                                    match tls.acceptor.accept(stream).await {
                                        Ok(tls_stream) => {
                                            handle_connection_generic(tls_stream, agent_handle, auth_token, pairing_manager, agent_manager, push_relay, webhook_resolver, webhook_rate_limiter, client_ip_str, working_dir, slash_commands, memory_path, memory_max_bytes, ws_max_message_bytes, bridge_agent_id, agent_name, config_dir, tasks_dir, cmd_changed_tx).await
                                        }
                                        Err(e) => {
                                            warn!("🚫 TLS handshake failed: {}", e);
                                            Ok(())
                                        }
                                    }
                                } else {
                                    // Plain TCP connection
                                    handle_connection_generic(stream, agent_handle, auth_token, pairing_manager, agent_manager, push_relay, webhook_resolver, webhook_rate_limiter, client_ip_str, working_dir, slash_commands, memory_path, memory_max_bytes, ws_max_message_bytes, bridge_agent_id, agent_name, config_dir, tasks_dir, cmd_changed_tx).await
                                };

                                // Always remove connection when done
                                rate_limiter.remove_connection(client_ip).await;

                                if let Err(e) = result {
                                    error!("Connection error: {}", e);
                                }
                            });
                        }
                        Err(e) => {
                            error!("Failed to accept connection: {}", e);
                        }
                    }
                }
                Some(new_cmd) = update_rx.recv() => {
                    // Hot-reload: update the agent command and kill all running agents.
                    // Active iOS connections drop when the agent dies; iOS reconnects
                    // immediately to the still-running bridge and gets a fresh agent.
                    if let AgentHandle::Command(ref cmd_arc) = self.agent_handle {
                        *cmd_arc.lock().unwrap() = new_cmd.clone();
                    }
                    if let Some(ref pool) = self.agent_manager {
                        pool.write().await.kill_all_agents().await;
                    }
                    info!("🔄 Agent command updated to: {}", new_cmd);
                }
            }
        }
    }
}

/// Handle a single connection (generic over stream type for TLS/non-TLS)
/// Extract the effective client IP from an HTTP request.
///
/// When the socket address is a loopback IP (indicating a local reverse proxy such
/// as nginx or another forwarding layer), the `X-Forwarded-For` or `X-Real-IP`
/// header value is used as the effective IP.  For `X-Forwarded-For` lists the
/// first entry (original client) is taken.
///
/// **Tailscale limitation:** `tailscale serve` does not inject `X-Forwarded-For`.
/// All connections through Tailscale serve appear as `127.0.0.1`, so per-IP
/// limits apply to the entire tailnet rather than individual tailnet nodes.
/// If per-device isolation is needed, restrict access via Tailscale ACLs.
fn extract_forwarded_ip<'a>(request: &'a str, socket_ip: &'a str) -> &'a str {
    // Only trust forwarding headers when the connection comes from localhost
    // to avoid IP spoofing by external clients.
    if socket_ip != "127.0.0.1" && socket_ip != "::1" {
        return socket_ip;
    }
    for line in request.lines().skip(1) {
        if line.is_empty() { break; }
        let lower = line.to_ascii_lowercase();
        let value = if lower.starts_with("x-forwarded-for:") {
            &line["x-forwarded-for:".len()..]
        } else if lower.starts_with("x-real-ip:") {
            &line["x-real-ip:".len()..]
        } else {
            continue;
        };
        // X-Forwarded-For may be a comma-separated list; take the leftmost (original) IP.
        if let Some(ip) = value.split(',').next() {
            let ip = ip.trim();
            if !ip.is_empty() {
                return ip;
            }
        }
    }
    socket_ip
}

/// Constant-time token comparison to prevent timing side-channel attacks.
fn token_matches(provided: &str, expected: &str) -> bool {
    bool::from(provided.as_bytes().ct_eq(expected.as_bytes()))
}

/// This function first peeks at the HTTP request to determine if it's:
/// 1. A pairing request (/pair/local) - respond with JSON
/// 2. A webhook request (POST /webhook/<token>) - handle and return immediately
/// 3. A WebSocket upgrade request - proceed with WebSocket handling
async fn handle_connection_generic<S>(
    mut stream: S,
    agent_handle: AgentHandle,
    auth_token: Arc<Option<String>>,
    pairing_manager: Option<Arc<PairingManager>>,
    agent_manager: Option<Arc<tokio::sync::RwLock<AgentManager>>>,
    push_relay: Option<Arc<PushRelayClient>>,
    webhook_resolver: Option<WebhookResolverFn>,
    webhook_rate_limiter: Arc<Mutex<TriggerRateLimiter>>,
    client_ip: String,
    working_dir: PathBuf,
    slash_commands: Arc<Vec<SlashCommandConfig>>,
    memory_path: Option<PathBuf>,
    memory_max_bytes: u64,
    ws_max_message_bytes: usize,
    bridge_agent_id: String,
    agent_name: String,
    config_dir: Option<PathBuf>,
    tasks_dir: Option<PathBuf>,
    cmd_changed_tx: Option<mpsc::Sender<String>>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // Read the HTTP request headers to determine the request type
    let mut buffer = vec![0u8; 8192];
    let n = stream.read(&mut buffer).await.context("Failed to read request")?;
    let request_data = &buffer[..n];

    // Parse the first line to get the path
    let request_str = String::from_utf8_lossy(request_data);
    let first_line = request_str.lines().next().unwrap_or("");

    // Extract the effective client IP from forwarding headers when behind a local
    // reverse proxy.  Falls back to the socket IP for direct connections.
    let effective_ip = extract_forwarded_ip(&request_str, &client_ip);

    // Check if this is a pairing request
    if first_line.starts_with("GET") && first_line.contains("/pair/") {
        info!("🔗 Pairing request received");
        return handle_pairing_request(&mut stream, &request_str, pairing_manager, effective_ip).await;
    }

    // Check if this is a webhook request (POST /webhook/<token>)
    if first_line.starts_with("POST") && first_line.contains("/webhook/") {
        info!("🪝 Webhook request received");
        return handle_webhook_request(
            &mut stream,
            request_data,
            &request_str,
            &agent_handle,
            webhook_resolver,
            webhook_rate_limiter,
            effective_ip.to_string(),
        )
        .await;
    }
    
    // Cloudflare (and other proxies) strip the `Connection: upgrade` hop-by-hop header
    // before forwarding WebSocket upgrade requests to the origin. tungstenite strictly
    // requires `Connection: upgrade`, so we inject it if `Upgrade: websocket` is present.
    let lower = request_str.to_ascii_lowercase();
    let request_bytes = if lower.contains("upgrade: websocket") && !lower.contains("connection: upgrade") {
        // Insert `Connection: upgrade` after the first header line (after the request line)
        let mut patched = request_str.to_string();
        if let Some(pos) = patched.find("\r\n") {
            patched.insert_str(pos + 2, "Connection: upgrade\r\n");
        }
        patched.into_bytes()
    } else {
        request_data.to_vec()
    };
    
    // Otherwise, it's a WebSocket upgrade - we need to create a stream that
    // "unreads" the data we already consumed
    let prefixed_stream = PrefixedStream::new(request_bytes, stream);
    
    // Continue with WebSocket handling
    handle_websocket_connection(prefixed_stream, agent_handle, auth_token, agent_manager, push_relay, working_dir, slash_commands, memory_path, memory_max_bytes, ws_max_message_bytes, bridge_agent_id, agent_name, config_dir, tasks_dir, cmd_changed_tx).await
}

/// Handle a pairing request - validate the code and return connection details
async fn handle_pairing_request<S>(
    stream: &mut S,
    request: &str,
    pairing_manager: Option<Arc<PairingManager>>,
    client_ip: &str,
) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    // Extract the code from the query string
    let code = request
        .lines()
        .next()
        .and_then(|line| {
            // GET /pair/local?code=123456&fp=... HTTP/1.1
            let path_part = line.split_whitespace().nth(1)?;
            let query = path_part.split('?').nth(1)?;
            query
                .split('&')
                .find(|p| p.starts_with("code="))
                .map(|p| p[5..].to_string())
        });

    let Some(code) = code else {
        let response = create_http_response(400, "Bad Request", r#"{"error":"missing_code","message":"Missing 'code' query parameter"}"#);
        stream.write_all(response.as_bytes()).await?;
        return Ok(());
    };

    let Some(manager) = pairing_manager else {
        let response = create_http_response(503, "Service Unavailable", r#"{"error":"pairing_disabled","message":"Pairing is not enabled on this bridge"}"#);
        stream.write_all(response.as_bytes()).await?;
        return Ok(());
    };

    // Validate the pairing code
    match manager.validate(&code, client_ip) {
        Ok(pairing_response) => {
            info!("✅ Pairing successful");
            let json = serde_json::to_string(&pairing_response).unwrap_or_default();
            let response = create_http_response(200, "OK", &json);
            stream.write_all(response.as_bytes()).await?;
        }
        Err(PairingError::RateLimited) => {
            warn!("🚫 Pairing rate limited");
            let json = serde_json::to_string(&PairingErrorResponse::rate_limited()).unwrap_or_default();
            let response = create_http_response(429, "Too Many Requests", &json);
            stream.write_all(response.as_bytes()).await?;
        }
        Err(_) => {
            warn!("🚫 Invalid pairing code");
            let json = serde_json::to_string(&PairingErrorResponse::invalid_code()).unwrap_or_default();
            let response = create_http_response(401, "Unauthorized", &json);
            stream.write_all(response.as_bytes()).await?;
        }
    }

    Ok(())
}

/// Handle an incoming webhook HTTP POST request.
///
/// Flow:
/// 1. Extract the trigger token from the URL path.
/// 2. Resolve the token via the optional resolver.
/// 3. Check per-trigger rate limit.
/// 4. Optionally verify HMAC-SHA256 signature.
/// 5. Send `triggers/execute` ACP notification to the in-process agent.
/// 6. Return 200 OK immediately (fire-and-forget execution).
#[allow(clippy::too_many_arguments)]
async fn handle_webhook_request<S>(
    stream: &mut S,
    raw_data: &[u8],
    headers_str: &str,
    agent_handle: &AgentHandle,
    resolver: Option<WebhookResolverFn>,
    rate_limiter: Arc<Mutex<TriggerRateLimiter>>,
    client_ip: String,
) -> Result<()>
where
    S: AsyncWrite + AsyncRead + Unpin,
{
    // --- 1. Extract token from the request line ----------------------------
    // Format: "POST /webhook/<token> HTTP/1.1"
    let token = {
        let line = headers_str.lines().next().unwrap_or("");
        let path = line.split_whitespace().nth(1).unwrap_or("");
        let stripped = path.trim_start_matches('/');
        // stripped = "webhook/<token>"
        stripped
            .strip_prefix("webhook/")
            .map(|t| t.split('?').next().unwrap_or(t).to_string())
            .unwrap_or_default()
    };

    if token.is_empty() {
        let resp = create_http_response(400, "Bad Request", r#"{"error":"missing_token"}"#);
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    if token.len() > 256 {
        let resp = create_http_response(400, "Bad Request", r#"{"error":"invalid_token"}"#);
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    // --- 2. Resolve the token ---------------------------------------------
    let Some(ref resolver_fn) = resolver else {
        let resp = create_http_response(
            503,
            "Service Unavailable",
            r#"{"error":"webhooks_not_configured"}"#,
        );
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    };

    let target = resolver_fn(token.clone()).await;

    let Some(target) = target else {
        warn!(token = %&token[..token.len().min(12)], "webhook: unknown or disabled token");
        let resp = create_http_response(404, "Not Found", r#"{"error":"not_found"}"#);
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    };

    // --- 3. Per-trigger rate limit ----------------------------------------
    if target.rate_limit_per_minute > 0 {
        let allowed = rate_limiter
            .lock()
            .await
            .check_and_record(&token, target.rate_limit_per_minute);

        if !allowed {
            warn!(trigger = %target.trigger_id, "webhook: rate limit exceeded");
            let resp = create_http_response(
                429,
                "Too Many Requests",
                r#"{"error":"rate_limited","retry_after":60}"#,
            );
            stream.write_all(resp.as_bytes()).await?;
            return Ok(());
        }
    }

    // --- 4. Read the request body -----------------------------------------
    // Find the end of headers (\r\n\r\n)
    let header_end = raw_data
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .unwrap_or(raw_data.len());

    let already_read = &raw_data[header_end..];

    // Parse Content-Length
    let content_length: usize = headers_str
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
        .and_then(|l| l.splitn(2, ':').nth(1))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);

    // Max payload size: 256 KB
    const MAX_PAYLOAD: usize = 256 * 1024;
    if content_length > MAX_PAYLOAD {
        let resp = create_http_response(413, "Payload Too Large", r#"{"error":"payload_too_large"}"#);
        stream.write_all(resp.as_bytes()).await?;
        return Ok(());
    }

    let mut body = already_read.to_vec();
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let read_size = remaining.min(8192);
        let mut chunk = vec![0u8; read_size];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }

    // --- 5. Extract Content-Type and headers for the event ----------------
    let content_type = headers_str
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
        .and_then(|l| l.splitn(2, ':').nth(1))
        .map(|v| v.trim().to_string())
        .unwrap_or_else(|| "application/octet-stream".to_string());

    // Collect selected headers for the event payload
    let mut event_headers: HashMap<String, String> = HashMap::new();
    for line in headers_str.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.splitn(2, ':').collect::<Vec<_>>().as_slice().get(0..2).and_then(|s| Some((s[0], s[1]))) {
            let key_lower = k.trim().to_ascii_lowercase();
            // Collect X-* headers and a few standard ones
            if key_lower.starts_with("x-")
                || key_lower == "content-type"
                || key_lower == "user-agent"
            {
                event_headers.insert(k.trim().to_string(), v.trim().to_string());
            }
        }
    }

    // --- 6. HMAC verification (optional) ---------------------------------
    if let Some(ref secret) = target.hmac_secret {
        if !secret.is_empty() {
            let sig_header = event_headers
                .get("X-Hub-Signature-256")
                .or_else(|| event_headers.get("X-Signature"))
                .map(|s| s.as_str())
                .unwrap_or("");

            if sig_header.is_empty() || !verify_hmac_sha256(secret, &body, sig_header) {
                warn!(trigger = %target.trigger_id, "webhook: HMAC verification failed");
                let resp =
                    create_http_response(401, "Unauthorized", r#"{"error":"invalid_signature"}"#);
                stream.write_all(resp.as_bytes()).await?;
                return Ok(());
            }
        }
    }

    // --- 7. Convert body to UTF-8 payload string -------------------------
    let payload = format_payload(&body, &content_type);

    // --- 8. Send triggers/execute ACP notification to the agent ----------
    let received_at = chrono::Utc::now();
    let run_id = received_at.format("%Y-%m-%dT%H-%M-%SZ").to_string();

    let notification = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "triggers/execute",
        "params": {
            "trigger_id": target.trigger_id,
            "workspace_id": target.workspace_id,
            "payload": payload,
            "content_type": content_type,
            "headers": event_headers,
            "received_at": received_at.to_rfc3339(),
            "source_ip": client_ip,
        }
    });

    let notification_bytes = {
        let mut bytes = serde_json::to_vec(&notification).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    };

    match agent_handle {
        AgentHandle::InProcess { stdin_tx, .. } => {
            if let Err(e) = stdin_tx.send(notification_bytes).await {
                error!(trigger = %target.trigger_id, err = %e, "failed to send triggers/execute to agent");
            } else {
                info!(trigger = %target.trigger_id, workspace = %target.workspace_id, "triggers/execute sent to agent");
            }
        }
        AgentHandle::Command(_) => {
            warn!("webhook received but agent is in Command mode — webhooks require InProcess (serve) mode");
        }
    }

    // --- 9. Return 200 OK immediately (async execution) ------------------
    let response_body = serde_json::json!({
        "status": "accepted",
        "run_id": run_id,
    })
    .to_string();
    let resp = create_http_response(200, "OK", &response_body);
    stream.write_all(resp.as_bytes()).await?;

    Ok(())
}


/// Verify an HMAC-SHA256 signature.
/// `signature` is expected in the form `sha256=<hex>` (GitHub style) or plain hex.
fn verify_hmac_sha256(secret: &str, body: &[u8], signature: &str) -> bool {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    type HmacSha256 = Hmac<Sha256>;

    let expected_hex = signature
        .strip_prefix("sha256=")
        .unwrap_or(signature);

    let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
        Ok(m) => m,
        Err(_) => return false,
    };
    mac.update(body);
    let result = mac.finalize().into_bytes();
    // Constant-time comparison to prevent timing side-channel attacks.
    let expected_bytes = hex::decode(expected_hex).unwrap_or_default();
    result.ct_eq(expected_bytes.as_slice()).into()
}

/// Convert a raw body to a human-readable string based on Content-Type.
fn format_payload(body: &[u8], content_type: &str) -> String {
    let ct = content_type.to_ascii_lowercase();
    if ct.contains("application/json") {
        // Pretty-print JSON if valid
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(body) {
            return serde_json::to_string_pretty(&v).unwrap_or_else(|_| {
                String::from_utf8_lossy(body).into_owned()
            });
        }
    } else if ct.contains("application/x-www-form-urlencoded") {
        // Convert key=value&key2=value2 to readable text
        return String::from_utf8_lossy(body)
            .split('&')
            .map(|pair| {
                let decoded = pair.replace('+', " ");
                let mut parts = decoded.splitn(2, '=');
                let k = parts.next().unwrap_or("");
                let v = parts.next().unwrap_or("");
                format!("{}: {}", k, v)
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    // Default: raw UTF-8 string
    String::from_utf8_lossy(body).into_owned()
}

/// Create an HTTP response with the given status and body
fn create_http_response(status_code: u16, status_text: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {} {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {}",
        status_code,
        status_text,
        body.len(),
        body
    )
}

/// A stream wrapper that prepends buffered data before reading from the underlying stream
struct PrefixedStream<S> {
    prefix: Vec<u8>,
    prefix_pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            prefix_pos: 0,
            inner,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        // First, drain the prefix buffer
        if self.prefix_pos < self.prefix.len() {
            let remaining = &self.prefix[self.prefix_pos..];
            let to_copy = std::cmp::min(remaining.len(), buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.prefix_pos += to_copy;
            return std::task::Poll::Ready(Ok(()));
        }
        
        // Then read from the inner stream
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Handle WebSocket connection after initial HTTP parsing
async fn handle_websocket_connection<S>(stream: S, agent_handle: AgentHandle, auth_token: Arc<Option<String>>, agent_manager: Option<Arc<tokio::sync::RwLock<AgentManager>>>, push_relay: Option<Arc<PushRelayClient>>, working_dir: PathBuf, slash_commands: Arc<Vec<SlashCommandConfig>>, memory_path: Option<PathBuf>, memory_max_bytes: u64, ws_max_message_bytes: usize, bridge_agent_id: String, agent_name: String, config_dir: Option<PathBuf>, tasks_dir: Option<PathBuf>, cmd_changed_tx: Option<mpsc::Sender<String>>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // Custom callback to validate auth token during WebSocket handshake
    // We also extract the token value for pool-based routing
    let auth_token_for_callback = Arc::clone(&auth_token);
    let extracted_token = Arc::new(tokio::sync::Mutex::new(String::new()));
    let extracted_token_clone = Arc::clone(&extracted_token);
    let extracted_client_id = Arc::new(tokio::sync::Mutex::new(String::new()));
    let extracted_client_id_clone = Arc::clone(&extracted_client_id);

    let callback = move |req: &Request, response: Response| -> std::result::Result<Response, ErrorResponse> {
        if let Some(expected_token) = auth_token_for_callback.as_ref() {
            // Check for auth token in headers
            let header_token = req.headers()
                .get("X-Bridge-Token")
                .and_then(|v| v.to_str().ok())
                .map(|t| t.to_string());

            let token_valid = header_token.as_deref()
                .map(|t| token_matches(t, expected_token))
                .unwrap_or(false);

            if !token_valid {
                let error_response = tokio_tungstenite::tungstenite::http::Response::builder()
                    .status(StatusCode::UNAUTHORIZED)
                    .body(Some("Unauthorized: invalid or missing auth token".into()))
                    .unwrap();
                return Err(error_response);
            }

            // Store the validated token for pool routing
            if let Some(t) = header_token.filter(|t| token_matches(t, expected_token)) {
                // We can't await here (sync closure), so use try_lock
                if let Ok(mut guard) = extracted_token_clone.try_lock() {
                    *guard = t;
                }
            }
        }

        // Extract X-Client-Id header for multi-device message sync
        let client_id = req.headers()
            .get("X-Client-Id")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if let Ok(mut guard) = extracted_client_id_clone.try_lock() {
            *guard = client_id;
        }

        Ok(response)
    };
    
    // Upgrade to WebSocket with auth callback and message size limit
    let mut ws_config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    ws_config.max_message_size = Some(ws_max_message_bytes);
    ws_config.max_frame_size = Some(ws_max_message_bytes);
    let ws_stream = match tokio_tungstenite::accept_hdr_async_with_config(stream, callback, Some(ws_config)).await {
        Ok(ws) => ws,
        Err(e) => {
            warn!("🚫 Connection rejected: {}", e);
            return Err(anyhow::anyhow!("WebSocket handshake failed: {}", e));
        }
    };
    
    if auth_token.is_some() {
        debug!("🔓 Auth token validated");
    }

    debug!("✅ WebSocket connection established");

    // Get the token value for pool routing
    let client_token = extracted_token.lock().await.clone();
    let device_client_id = extracted_client_id.lock().await.clone();

    // Decide whether to use pool-based or legacy handling
    if let Some(pool) = agent_manager {
        if client_token.is_empty() {
            warn!("Keep-alive enabled but no auth token found, falling back to legacy mode");
            handle_websocket_with_handle(ws_stream, agent_handle, push_relay, working_dir).await
        } else {
            if let AgentHandle::Command(ref cmd_arc) = agent_handle {
                let cmd = cmd_arc.lock().unwrap().clone();
                handle_websocket_pooled(ws_stream, cmd, Some(Arc::clone(cmd_arc)), client_token, pool, push_relay, working_dir.clone(), slash_commands, device_client_id, memory_path, memory_max_bytes, bridge_agent_id, agent_name, config_dir, tasks_dir, cmd_changed_tx).await
            } else {
                // InProcess handles don't support pooling yet; fall back to per-connection
                handle_websocket_with_handle(ws_stream, agent_handle, push_relay, working_dir).await
            }
        }
    } else {
        handle_websocket_with_handle(ws_stream, agent_handle, push_relay, working_dir).await
    }
}

/// Pre-ACP bridge protocol handshake.
///
/// Runs immediately after the WebSocket connection is established, before any ACP
/// message exchange begins. Sends `bridge/identify` so the mobile client can verify
/// it connected to the expected bridge (by `bridgeAgentId`) rather than a stale
/// endpoint reused by a different project.
async fn bridge_handshake<S>(
    ws_sender: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    bridge_agent_id: &str,
    working_dir: &std::path::Path,
    agent_name: &str,
    agent_command: Option<&str>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut params = serde_json::json!({
        "bridgeAgentId": bridge_agent_id,
        "cwd": working_dir.to_string_lossy(),
        "agentName": agent_name
    });
    if let Some(cmd) = agent_command {
        params["agentCommand"] = serde_json::Value::String(cmd.to_string());
    }
    let msg = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "bridge/identify",
        "params": params
    });
    ws_sender.send(Message::Text(serde_json::to_string(&msg)?.into())).await
        .context("Failed to send bridge/identify")?;
    Ok(())
}

/// Handle WebSocket connection with agent pool (keep-alive mode)
async fn handle_websocket_pooled<S>(
    ws_stream: tokio_tungstenite::WebSocketStream<S>,
    agent_command: String,
    cmd_arc: Option<Arc<std::sync::Mutex<String>>>,
    token: String,
    pool: Arc<tokio::sync::RwLock<AgentManager>>,
    push_relay: Option<Arc<PushRelayClient>>,
    working_dir: PathBuf,
    slash_commands: Arc<Vec<SlashCommandConfig>>,
    device_client_id: String,
    memory_path: Option<PathBuf>,
    memory_max_bytes: u64,
    bridge_agent_id: String,
    agent_name: String,
    config_dir: Option<PathBuf>,
    tasks_dir: Option<PathBuf>,
    cmd_changed_tx: Option<mpsc::Sender<String>>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_sender, mut ws_receiver) = ws_stream.split();

    // Bridge protocol handshake — must be the very first message sent to the client,
    // before any ACP exchange. The mobile app validates bridgeAgentId here and
    // disconnects immediately if it doesn't match the expected bridge.
    bridge_handshake(&mut ws_sender, &bridge_agent_id, &working_dir, &agent_name, Some(&agent_command)).await?;

    // Pre-read the first client message to check for bridge/ping health checks before
    // spawning an agent. Normal connections send `initialize` here; health-check
    // connections send `bridge/ping` and must not consume a pool slot.
    let first_msg = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        ws_receiver.next(),
    ).await {
        Ok(Some(Ok(msg))) => msg,
        _ => return Ok(()),
    };

    // Determine the method without consuming first_msg yet.
    let first_msg_method: Option<String> = if let Ok(text) = first_msg.to_text() {
        serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|v| v["method"].as_str().map(str::to_owned))
    } else {
        None
    };

    if first_msg_method.as_deref() == Some("bridge/ping") {
        // Lightweight health-check connection — respond and hold open.
        // iOS opens one of these when the agent is in the orange "AI offline" state so
        // it can detect within ~1 second when Aptove Router stops entirely.
        // We also select on kill_notify: when the user updates the agent command,
        // kill_all_agents() fires the notify and we close this connection so iOS
        // retries immediately instead of waiting out the 5-minute spawn-error backoff.
        debug!("🏓 bridge/ping health check — holding connection open (no agent spawned)");
        let pong = serde_json::json!({"jsonrpc":"2.0","method":"bridge/pong","params":{}});
        let _ = ws_sender.send(Message::Text(pong.to_string().into())).await;
        let kill_notify = pool.read().await.kill_notify.clone();
        loop {
            tokio::select! {
                msg = ws_receiver.next() => {
                    match msg {
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        Some(Ok(Message::Ping(data))) => { let _ = ws_sender.send(Message::Pong(data)).await; }
                        _ => {}
                    }
                }
                _ = kill_notify.notified() => {
                    // Agent command changed — close so the mobile client retries immediately.
                    debug!("🏓 bridge/ping: agent command changed — closing health monitor connection");
                    let _ = ws_sender.send(Message::Close(None)).await;
                    break;
                }
            }
        }
        return Ok(());
    }

    // Not a health check — store the pre-read message so it can be re-injected
    // into the agent message pipeline after pool.get_or_spawn().
    let mut pending_first_msg: Option<String> = if first_msg.is_text() || first_msg.is_binary() {
        Some(String::from_utf8_lossy(&first_msg.into_data()).to_string())
    } else {
        None
    };

    // Get or spawn agent from pool
    // broadcast_tx is intentionally destructured as `_` and dropped immediately.
    // Holding a long-lived broadcast::Sender clone prevents kill_all_agents() from
    // closing the channel — Task 2 would never see RecvError::Closed and would
    // never send the WebSocket close frame that tells iOS to reconnect.
    // Multi-device echo in Task 1 fetches the sender on-demand from the pool instead.
    let (ws_to_agent_tx, mut agent_to_ws_rx, buffered, was_reused, cached_init, cached_session, _) = {
        let mut pool = pool.write().await;
        match pool.get_or_spawn(&token, &agent_command, &device_client_id).await {
            Ok(result) => result,
            Err(e) => {
                // Notify the client that the AI agent process failed to start before closing.
                // The transport (WebSocket) is reachable but the AI command is misconfigured.
                // iOS uses this to create the agent entity with an "AI offline" indicator.
                let error_msg = format!("{:#}", e);
                let notif = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "bridge/agentError",
                    "params": {
                        "bridgeAgentId": bridge_agent_id,
                        "error": error_msg,
                        "code": "spawn_failed"
                    }
                });
                let _ = ws_sender.send(Message::Text(notif.to_string().into())).await;
                return Err(e);
            }
        }
    };
    
    if was_reused {
        debug!("♻️  Reconnected to existing agent session");
    } else {
        debug!("🆕 Started new agent session");
    }

    // Evict any stale connection from the same device, and enforce the per-agent
    // device cap (pool config max_devices). When more devices connect than the cap
    // allows, the oldest device is evicted to make room.
    //
    // Returns Some(rx) if the eviction signal was registered; None if the agent
    // entry was not found in the pool (should not happen in normal flow). Task 2
    // uses pending() as a substitute when None so its select loop is unaffected.
    let mut evict_rx_opt: Option<tokio::sync::oneshot::Receiver<()>> = {
        let pool_read = pool.read().await;
        let max_devices = pool_read.max_devices();
        if let Some(agent) = pool_read.agents.get(&token) {
            let (evict_tx, evict_rx) = tokio::sync::oneshot::channel::<()>();
            let mut clients = agent.connected_clients.lock().unwrap();

            // If this is a new device and we're at the cap, evict the oldest device
            if !clients.contains_key(&device_client_id)
                && clients.len() >= max_devices
            {
                // Evict the first (oldest inserted) device that isn't the current one
                let evict_key = clients.keys()
                    .find(|k| *k != &device_client_id)
                    .cloned();
                if let Some(key) = evict_key {
                    info!("📱 Device cap reached ({}) — evicting oldest device {} to make room for {}",
                        max_devices, key, device_client_id);
                    if let Some(old_tx) = clients.remove(&key) {
                        let _ = old_tx.send(());
                    }
                }
            }

            let old_tx = clients.insert(device_client_id.clone(), evict_tx);
            if let Some(old) = old_tx {
                info!("🔁 Evicting stale connection for device {} (reconnect detected)", device_client_id);
                let _ = old.send(());
            }
            Some(evict_rx)
        } else {
            None
        }
    };

    // Memory injection: start as false (inject on first session/prompt).
    // Set to true only when reusing an agent with a session/load (resume) — memory already in context.
    let mut initial_memory_injected = false;

    // When a session request is forwarded to the agent (not intercepted), the consumed
    // message is stored here for Task 1 to inject into the agent pipeline.
    let mut pending_session_msg: Option<String> = None;
    // Session capture flag: true when Task 2 must capture the agent's session response
    // and update the pool cache. Set for fresh connections and forwarded session requests.
    let mut needs_session_capture_flag = false;

    // Delivery confirmation buffer: accumulates messages sent via WebSocket since
    // the client's last outgoing message forwarded to the agent. On disconnect,
    // remaining entries are flushed into the per-device message buffer so they can
    // be replayed on the next reconnect — handling the case where TCP send succeeded
    // but the iOS app didn't process the data (e.g. app suspended in background).
    let max_delivery_buffer = {
        let pool_guard = pool.read().await;
        pool_guard.max_buffer_size()
    };
    let delivery_buffer: Arc<tokio::sync::Mutex<Vec<String>>> =
        Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let delivery_buffer_for_task1 = Arc::clone(&delivery_buffer);
    let delivery_buffer_for_task2 = Arc::clone(&delivery_buffer);

    // Helper: check if the connection has been evicted during the handshake.
    // A new connection from the same device may register at any time, sending
    // the eviction signal while we're still intercepting initialize / session.
    // Completing the full handshake for a doomed connection wastes time and
    // triggers the rapid-reconnect loop where connections keep evicting each
    // other before either one enters the main loop.
    let check_evicted_during_handshake = |rx: &mut Option<tokio::sync::oneshot::Receiver<()>>| -> bool {
        match rx {
            Some(ref mut r) => r.try_recv().is_ok(),
            None => false,
        }
    };

    // If reconnecting and we have a cached initialize response, intercept the
    // client's `initialize` request and reply with the cached response.
    // This prevents the agent from being re-initialized and losing its state.
    if was_reused {
        if let Some(ref cached) = cached_init {
            debug!("🔄 Intercepting initialize for session resumption");
            // Use the pre-read first message (captured before pool.get_or_spawn)
            // rather than reading a new one from the WebSocket.
            let init_handled = handle_initialize_intercept(
                &mut ws_receiver, &mut ws_sender, cached, pending_first_msg.take()
            ).await;
            if init_handled {
                debug!("✅ Initialize intercepted, session state preserved");
            } else {
                warn!("⚠️  First message was not initialize, proceeding normally");
            }
        } else {
            debug!("No cached initialize response, first connection will capture it");
        }

        // Abort early if evicted during the initialize intercept — a newer
        // connection from the same device has already taken over.
        if check_evicted_during_handshake(&mut evict_rx_opt) {
            info!("🔁 Connection evicted during handshake — aborting early ({})", device_client_id);
            let _ = ws_sender.send(Message::Close(None)).await;
            let mut pool = pool.write().await;
            pool.mark_disconnected(&token);
            return Ok(());
        }

        // Try to intercept session requests — only intercepts session/load with the
        // same session ID (reconnect). Forwards session/new and session/load with a
        // different ID to the agent (thread switch / new thread).
        if let Some(ref cached) = cached_session {
            let cached_sid = extract_session_id_from_response(cached);
            debug!("🔄 Checking session request for resumption (cached_session={:?})", cached_sid);
            let (session_handled, _was_new, forwarded_msg) = handle_create_session_intercept(
                &mut ws_receiver, &mut ws_sender, cached, &slash_commands,
                cached_sid.as_deref(),
            ).await;
            if session_handled {
                debug!("✅ Session request intercepted — same session resumed");
                // Memory is already in the agent's context for the same session.
                initial_memory_injected = true;
            } else if let Some(msg) = forwarded_msg {
                debug!("🔀 Session request forwarded to agent — new/different session");
                pending_session_msg = Some(msg);
                // New or different session — memory needs injection on first prompt.
                initial_memory_injected = false;
                // Task 2 must capture the agent's response to update the cache.
                needs_session_capture_flag = true;
            } else {
                warn!("⚠️  Next message was not a session request, proceeding normally");
            }
        } else {
            debug!("No cached session response, first connection will capture it");
        }

        // Abort early if evicted during the session intercept.
        if check_evicted_during_handshake(&mut evict_rx_opt) {
            info!("🔁 Connection evicted during handshake — aborting early ({})", device_client_id);
            let _ = ws_sender.send(Message::Close(None)).await;
            let mut pool = pool.write().await;
            pool.mark_disconnected(&token);
            return Ok(());
        }

        // Replay buffered messages after session is determined.
        //
        // When the same session was resumed (intercepted), replay all buffered messages.
        //
        // When the session was forwarded (thread switch / new thread), the buffer may
        // contain messages from MULTIPLE sessions. We parse each message's sessionId and:
        //   - Replay messages matching the REQUESTED session (the one the client asked for)
        //   - Replay messages with no sessionId (responses, non-session notifications)
        //   - Defer messages from OTHER sessions back to the per-device buffer
        //
        // This prevents the "infinite defer" bug where buffer messages from session A are
        // deferred because the client loaded session B, then deferred again when the client
        // loads session A (because the cached session changed to B in the meantime).
        //
        // NOTE: Replayed messages are NOT added to the delivery buffer. Only NEW messages
        // from Task 2 (agent stdout) go into the delivery buffer. Adding replayed messages
        // would create a feedback loop: replay → delivery buffer → flush on disconnect →
        // per-device buffer → replay on reconnect → delivery buffer → …
        let total = buffered.len();
        let replay_count;
        if needs_session_capture_flag && total > 0 {
            // Extract the requested session ID from the forwarded session request
            let requested_sid = pending_session_msg.as_ref()
                .and_then(|msg| serde_json::from_str::<serde_json::Value>(msg).ok())
                .and_then(|v| v.pointer("/params/sessionId").and_then(|s| s.as_str()).map(String::from));

            let mut to_replay = Vec::new();
            let mut to_defer = Vec::new();

            for msg in buffered.into_iter() {
                let msg_sid = serde_json::from_str::<serde_json::Value>(&msg).ok()
                    .and_then(|v| v.pointer("/params/sessionId").and_then(|s| s.as_str()).map(String::from));

                match (&requested_sid, &msg_sid) {
                    // Message matches the requested session → replay
                    (Some(req), Some(mid)) if req == mid => to_replay.push(msg),
                    // No session ID on message (response, non-session notification) → replay
                    (_, None) => to_replay.push(msg),
                    // Different session → defer
                    _ => to_defer.push(msg),
                }
            }

            if !to_replay.is_empty() {
                debug!("Replaying {} buffered message(s) matching requested session {:?} (deferring {})",
                    to_replay.len(), requested_sid, to_defer.len());
                for (i, msg) in to_replay.iter().enumerate() {
                    debug!("Buffered [{}/{}] ({}B){}", i + 1, to_replay.len(), msg.len(),
                        crate::file_log_layer::content_suffix(msg, 200));
                    if let Err(e) = ws_sender.send(Message::Text(msg.clone().into())).await {
                        error!("Failed to replay buffered message: {}", e);
                    }
                }
            } else if to_defer.is_empty() {
                debug!("No buffered messages to replay or defer");
            } else {
                debug!("Deferring {} buffered message(s) — none match requested session {:?}",
                    to_defer.len(), requested_sid);
            }

            if !to_defer.is_empty() {
                let mut pool_guard = pool.write().await;
                for msg in to_defer.into_iter() {
                    pool_guard.buffer_message_for_device(&token, &device_client_id, msg);
                }
            }

            replay_count = to_replay.len();
        } else if total > 0 {
            debug!("Replaying {} buffered message(s) after session resume", total);
            for (i, msg) in buffered.into_iter().enumerate() {
                debug!("Buffered [{}/{}] ({}B){}", i + 1, total, msg.len(), crate::file_log_layer::content_suffix(&msg, 200));
                if let Err(e) = ws_sender.send(Message::Text(msg.into())).await {
                    error!("Failed to replay buffered message: {}", e);
                }
            }
            replay_count = total;
        } else {
            replay_count = 0;
        }
        if was_reused {
            let notif = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "bridge/bufferReplayComplete",
                "params": { "count": replay_count, "bridgeAgentId": bridge_agent_id }
            });
            debug!("Sending bridge/bufferReplayComplete (count={})", replay_count);
            if let Err(e) = ws_sender.send(Message::Text(serde_json::to_string(&notif).unwrap_or_default().into())).await {
                error!("Failed to send bufferReplayComplete: {}", e);
            }
        }
    }
    
    // If push relay is configured, ask the client to send its push token.
    // The bridge drives this so the client never needs to store pushRelayUrl.
    if push_relay.is_some() {
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "bridge/requestPushToken",
            "params": { "bridgeAgentId": bridge_agent_id }
        });
        if let Err(e) = ws_sender.send(Message::Text(serde_json::to_string(&req).unwrap_or_default().into())).await {
            error!("Failed to send bridge/requestPushToken: {}", e);
        }
    }

    // Create shutdown channel
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);
    
    // Capture the initialize response from the agent so we can cache it for
    // future reconnections.  This is always needed on a fresh connection, but
    // also on a *reused* connection when the cache is missing — which happens
    // when the first connection was evicted before Task 2 captured the response.
    let needs_init_capture = !was_reused || cached_init.is_none();
    // Session capture is needed for fresh connections, reused connections where
    // the session request was forwarded to the agent (thread switch / new
    // thread), AND reused connections that lost their session cache.
    let needs_session_capture = needs_init_capture || needs_session_capture_flag || cached_session.is_none();
    let token_for_capture = token.clone();
    let pool_for_capture = Arc::clone(&pool);

    // Track the request ID of `session/new` so Task 2 can identify the response
    // regardless of the response shape (some agents don't return `sessionId`).
    let pending_session_req_id: Arc<std::sync::Mutex<Option<serde_json::Value>>> =
        Arc::new(std::sync::Mutex::new(None));
    let pending_session_req_id_writer = Arc::clone(&pending_session_req_id);
    let pending_session_req_id_reader = Arc::clone(&pending_session_req_id);

    // Keepalive / zombie-connection detection.
    // Starts as `true` (healthy). Task 2 swaps it to `false` each time it sends a
    // Ping; Task 1 resets it to `true` when a Pong arrives. If it is still `false`
    // on the next ping interval the client is considered dead and the connection is
    // closed so the rate-limiter slot is freed.
    // Channel for Task 1 to inject synthetic responses back to the client
    // (e.g., session/load errors on fresh agents). Task 2 reads from this.
    let (inject_tx, mut inject_rx) = mpsc::channel::<String>(8);

    let pong_received = Arc::new(AtomicBool::new(true));
    let pong_received_for_receiver = Arc::clone(&pong_received);

    // Session ID shared between Task 1 (memory update sender) and Task 2 (session capturer).
    // Pre-populated from cached session for reconnects; Task 2 fills it on fresh sessions.
    let current_session_id: Arc<std::sync::Mutex<Option<String>>> = Arc::new(
        std::sync::Mutex::new(
            cached_session.as_ref().and_then(|s| extract_session_id_from_response(s))
        )
    );
    // When Task 1 sends a silent memory-update prompt, it records the request id here.
    // Task 2 drops all agent output until it sees a response with that id, then clears it.
    // Shared with the pool so the task scheduler can also suppress compact-memory responses.
    let suppress_response_id: Arc<std::sync::Mutex<Option<String>>> = {
        let pool_guard = pool.read().await;
        pool_guard.get_suppress_response_id(&token)
            .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(None)))
    };

    // Set of device tokens already registered with the push relay this session.
    // Avoids redundant register_device() calls on every reconnect.
    let registered_push_tokens: Arc<std::sync::Mutex<std::collections::HashSet<String>>> = {
        let pool_guard = pool.read().await;
        pool_guard.get_registered_push_tokens(&token)
            .unwrap_or_else(|| Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())))
    };

    // Task 1: WebSocket → Agent (via channel)
    // pending_first_msg holds the pre-read first message (the `initialize` request)
    // when it was not consumed by handle_initialize_intercept above.
    // pending_session_msg holds a session request that was consumed by
    // handle_create_session_intercept but NOT intercepted (thread switch / new thread).
    let pending_for_task1 = pending_first_msg;
    let pending_session_for_task1 = pending_session_msg;
    let ws_to_agent_tx_clone = ws_to_agent_tx.clone();
    let push_relay_for_register = push_relay.clone();
    let registered_tokens_for_register = Arc::clone(&registered_push_tokens);
    let memory_path_for_task1 = memory_path.clone();
    let memory_max_bytes_task1 = memory_max_bytes;
    let current_session_id_task1 = Arc::clone(&current_session_id);
    let suppress_response_id_task1 = Arc::clone(&suppress_response_id);
    let bridge_agent_id_task1 = bridge_agent_id.clone();
    let pool_for_set_name = Arc::clone(&pool);
    let config_dir_for_task1 = config_dir.clone();
    let cmd_arc_for_set_cmd = cmd_arc.clone();
    let cmd_changed_tx_for_task1 = cmd_changed_tx.clone();
    let working_dir_for_task1 = working_dir.clone();
    let tasks_dir_for_task1 = tasks_dir.clone();
    let mut ws_to_agent = tokio::spawn(async move {
        // True once memory has been prepended to the first session/prompt of this connection.
        // Pre-set to true for reused agents resuming an existing session (session/load) since
        // memory is already in context. False for fresh agents or session/new resets.
        let mut memory_injected = initial_memory_injected;

        // Forward the pre-read first message (initialize) to the agent when it was not
        // intercepted by handle_initialize_intercept (i.e. fresh agent or no cached init).
        if let Some(pending_text) = pending_for_task1 {
            debug!("📥 Injecting pre-read first message ({} bytes) into agent pipeline", pending_text.len());
            if ws_to_agent_tx_clone.send(pending_text).await.is_err() {
                error!("Failed to forward pre-read first message to agent channel");
                return;
            }
        }

        // Forward a session request that was consumed by session intercept but NOT
        // intercepted (thread switch via session/load with different ID, or session/new).
        if let Some(mut pending_text) = pending_session_for_task1 {
            debug!("📥 Injecting forwarded session request ({} bytes) into agent pipeline", pending_text.len());
            // Track the request ID so Task 2 can identify the session response.
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&pending_text) {
                let method = v.get("method").and_then(|m| m.as_str());
                if let Some(id) = v.get("id") {
                    debug!("📋 Tracking forwarded session request id={}", id);
                    if let Ok(mut guard) = pending_session_req_id_writer.lock() {
                        *guard = Some(id.clone());
                    }
                }
                // Inject aptove-diagnostics MCP server for session/new requests.
                if method == Some("session/new") {
                    let mcp_dir = config_dir_for_task1
                        .as_deref()
                        .unwrap_or_else(|| std::path::Path::new(".aptove"));
                    pending_text = inject_aptove_mcp(&pending_text, mcp_dir);
                    debug!("🔧 Injected aptove-diagnostics MCP server into forwarded session/new");
                }
            }
            if ws_to_agent_tx_clone.send(pending_text).await.is_err() {
                error!("Failed to forward session request to agent channel");
                return;
            }
        }

        while let Some(msg_result) = ws_receiver.next().await {
            match msg_result {
                Ok(msg) => {
                    if msg.is_text() || msg.is_binary() {
                        let data = msg.into_data();
                        let mut text = String::from_utf8_lossy(&data).to_string();
                        debug!("📥 Received from Mobile ({} bytes)", text.len());
                        crate::file_log_layer::log_content_if_enabled(&text);

                        // Intercept bridge/registerPushToken and bridge/unregisterPushToken.
                        // These are bridge-protocol messages; never forward them to the agent.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            let method = v.get("method").and_then(|m| m.as_str());
                            if method == Some("bridge/registerPushToken") {
                                if let Some(ref relay) = push_relay_for_register {
                                    if let Some(params) = v.get("params") {
                                        let platform = params.get("platform").and_then(|p| p.as_str()).unwrap_or("");
                                        let device_token = params.get("deviceToken").and_then(|t| t.as_str()).unwrap_or("");
                                        let bundle_id = params.get("bundleId").and_then(|b| b.as_str()).unwrap_or("");

                                        // Skip registration if this token was already registered this session
                                        let already_registered = registered_tokens_for_register
                                            .lock()
                                            .map(|set| set.contains(device_token))
                                            .unwrap_or(false);

                                        if already_registered {
                                            debug!("📲 Push token already registered this session, skipping: token={}", crate::file_log_layer::redact_token(device_token));
                                        } else {
                                            info!("📲 Registering push token: platform={}, bundle_id={}, token={}", platform, bundle_id, crate::file_log_layer::redact_token(device_token));
                                            let relay = Arc::clone(relay);
                                            let platform = platform.to_string();
                                            let device_token = device_token.to_string();
                                            let bundle_id = bundle_id.to_string();
                                            let tokens_set = Arc::clone(&registered_tokens_for_register);
                                            tokio::spawn(async move {
                                                if let Err(e) = relay.register_device(&device_token, &platform, Some(&bundle_id)).await {
                                                    error!("Failed to register push token: {}", e);
                                                } else {
                                                    info!("✅ Push token registered successfully");
                                                    if let Ok(mut set) = tokens_set.lock() {
                                                        set.insert(device_token);
                                                    }
                                                }
                                            });
                                        }
                                    }
                                }
                                continue; // Always skip — never forward to agent
                            }
                            if method == Some("bridge/unregisterPushToken") {
                                if let Some(ref relay) = push_relay_for_register {
                                    if let Some(params) = v.get("params") {
                                        let device_token = params.get("deviceToken").and_then(|t| t.as_str()).unwrap_or("");
                                        info!("📲 Unregistering push token");
                                        let relay = Arc::clone(relay);
                                        let device_token = device_token.to_string();
                                        tokio::spawn(async move {
                                            if let Err(e) = relay.unregister_device(&device_token).await {
                                                error!("Failed to unregister push token: {}", e);
                                            }
                                        });
                                    }
                                }
                                continue; // Always skip — never forward to agent
                            }
                            if method == Some("bridge/setAgentName") {
                                if let Some(name) = v.pointer("/params/name").and_then(|n| n.as_str()) {
                                    let name = name.to_string();
                                    {
                                        let mut pool = pool_for_set_name.write().await;
                                        pool.set_configured_agent_name(name.clone());
                                    }
                                    if let Some(ref dir) = config_dir_for_task1 {
                                        if let Ok(mut cfg) = crate::common_config::CommonConfig::load_from_dir(dir) {
                                            cfg.agent_name = Some(name.clone());
                                            let _ = cfg.save_to_dir(dir);
                                        }
                                    }
                                    info!("Agent name updated to '{}'", name);
                                }
                                continue; // Always skip — never forward to agent
                            }
                            if method == Some("bridge/setAgentCommand") {
                                if let Some(cmd) = v.pointer("/params/command").and_then(|c| c.as_str()) {
                                    let cmd = cmd.to_string();
                                    // Hot-reload: update the shared command arc so the next spawned
                                    // agent uses the new command without restarting the bridge transport.
                                    if let Some(ref arc) = cmd_arc_for_set_cmd {
                                        *arc.lock().unwrap() = cmd.clone();
                                    }
                                    // Kill all pool agents — iOS reconnects to the still-running
                                    // bridge and gets a fresh agent with the new command.
                                    {
                                        let mut pool = pool_for_set_name.write().await;
                                        pool.kill_all_agents().await;
                                    }
                                    // Persist to common.toml so the command survives restarts.
                                    if let Some(ref dir) = config_dir_for_task1 {
                                        if let Ok(mut cfg) = crate::common_config::CommonConfig::load_from_dir(dir) {
                                            cfg.agent_command = Some(cmd.clone());
                                            let _ = cfg.save_to_dir(dir);
                                        }
                                    }
                                    info!("🔄 Agent command updated to: '{}'", cmd);
                                    // Notify the TUI so its in-memory config stays in sync.
                                    if let Some(ref tx) = cmd_changed_tx_for_task1 {
                                        let _ = tx.try_send(cmd.clone());
                                    }
                                }
                                continue; // Never forward to agent
                            }
                            if method == Some("bridge/files/list") {
                                let path = v.pointer("/params/path")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let result = files_list_response(&working_dir_for_task1, &path).await;
                                let _ = inject_tx.send(result).await;
                                continue;
                            }
                            if method == Some("bridge/files/content") {
                                let path = v.pointer("/params/path")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let result = files_content_response(&working_dir_for_task1, &path).await;
                                let _ = inject_tx.send(result).await;
                                continue;
                            }
                        }

                        // Handle bridge/appendMemory — append text to MEMORY.md, then
                        // send a silent session/prompt so the agent updates its context.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            if v.get("method").and_then(|m| m.as_str()) == Some("bridge/appendMemory") {
                                if let Some(entry_text) = v.pointer("/params/text").and_then(|t| t.as_str()) {
                                    if let Some(ref path) = memory_path_for_task1 {
                                        // Check file size before appending.
                                        let current_size = tokio::fs::metadata(path).await
                                            .map(|m| m.len()).unwrap_or(0);
                                        let limit = memory_max_bytes_task1;
                                        let warn_threshold = limit * 80 / 100;

                                        if current_size >= limit {
                                            error!("MEMORY.md has reached the size limit ({} KB) — append blocked",
                                                limit / 1024);
                                            let notif = serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "method": "bridge/memoryLimitReached",
                                                "params": {
                                                    "bridgeAgentId": bridge_agent_id_task1,
                                                    "currentBytes": current_size,
                                                    "limitBytes": limit,
                                                    "message": format!(
                                                        "Memory file has reached its limit ({} KB). \
                                                        No new entries will be saved until you clear it \
                                                        or increase memory_max_kb in common.toml.",
                                                        limit / 1024
                                                    )
                                                }
                                            });
                                            let _ = inject_tx.send(notif.to_string()).await;
                                            continue;
                                        } else if current_size >= warn_threshold {
                                            warn!("MEMORY.md is {}% full ({}/{} KB)",
                                                current_size * 100 / limit,
                                                current_size / 1024,
                                                limit / 1024);
                                        }

                                        let entry = format!("\n{}\n", entry_text.trim());
                                        let mut write_ok = false;
                                        match tokio::fs::OpenOptions::new()
                                            .create(true)
                                            .append(true)
                                            .open(path)
                                            .await
                                        {
                                            Ok(mut f) => {
                                                use tokio::io::AsyncWriteExt;
                                                if let Err(e) = f.write_all(entry.as_bytes()).await {
                                                    error!("Failed to write to MEMORY.md: {}", e);
                                                } else {
                                                    info!("🧠 Appended memory entry ({} bytes)", entry.len());
                                                    write_ok = true;
                                                }
                                            }
                                            Err(e) => error!("Failed to open MEMORY.md: {}", e),
                                        }

                                        // After a successful write, push the full updated memory
                                        // into the agent as a silent context-update prompt.
                                        if write_ok {
                                            let session_id_opt = current_session_id_task1
                                                .lock().ok().and_then(|g| g.clone());
                                            if let Some(session_id) = session_id_opt {
                                                if let Ok(contents) = tokio::fs::read_to_string(path).await {
                                                    let trimmed = contents.trim().to_string();
                                                    if !trimmed.is_empty() {
                                                        let req_id = format!(
                                                            "__memory_update_{}",
                                                            uuid::Uuid::new_v4().simple()
                                                        );
                                                        let prompt_msg = serde_json::json!({
                                                            "jsonrpc": "2.0",
                                                            "id": req_id,
                                                            "method": "session/prompt",
                                                            "params": {
                                                                "sessionId": session_id,
                                                                "prompt": [{
                                                                    "type": "text",
                                                                    "text": format!(
                                                                        "[SYSTEM: Memory File Update]\nYour persistent memory file has been updated. The full content (including the latest entry at the bottom) is shown below. The latest entry OVERRIDES any earlier conflicting information on the same topic.\n\nYour task: produce the consolidated memory with conflicts resolved (keep only the newest value for each topic). You MUST respond with ONLY the consolidated content wrapped in exactly these XML tags — no other text before or after:\n\n<merged_memory>\n(consolidated content here)\n</merged_memory>\n\nCurrent file:\n<memory>\n{}\n</memory>",
                                                                        trimmed
                                                                    )
                                                                }]
                                                            }
                                                        });
                                                        // Arm suppression before sending so Task 2
                                                        // immediately starts dropping responses.
                                                        if let Ok(mut guard) = suppress_response_id_task1.lock() {
                                                            *guard = Some(req_id);
                                                        }
                                                        let msg_str = serde_json::to_string(&prompt_msg)
                                                            .unwrap_or_default();
                                                        if !msg_str.is_empty() {
                                                            info!("🧠 Sending silent memory context update to agent (session={})", session_id);
                                                            let _ = ws_to_agent_tx_clone.send(msg_str).await;
                                                        }
                                                    }
                                                }
                                            } else {
                                                info!("🧠 Memory saved; skipping agent update (no active session yet)");
                                            }
                                        }
                                    }
                                }
                                continue; // don't forward original notification to agent
                            }
                        }
                        
                        // Handle bridge/createTask — create a new scheduled task file.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            if v.get("method").and_then(|m| m.as_str()) == Some("bridge/createTask") {
                                if let Some(ref dir) = tasks_dir_for_task1 {
                                    let req_id = v.get("id").cloned();
                                    let params = v.get("params").cloned().unwrap_or(serde_json::json!({}));

                                    let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("Untitled").to_string();
                                    let prompt = params.get("prompt").and_then(|p| p.as_str()).unwrap_or("").to_string();
                                    let schedule: Option<crate::task_scheduler::TaskSchedule> = params.get("schedule")
                                        .and_then(|s| serde_json::from_value(s.clone()).ok());

                                    if let Some(schedule) = schedule {
                                        let mut task = crate::task_scheduler::ScheduledTask {
                                            id: uuid::Uuid::new_v4().to_string(),
                                            name,
                                            prompt,
                                            schedule,
                                            enabled: true,
                                            created_at: chrono::Utc::now().to_rfc3339(),
                                            last_run_at: None,
                                            next_run_at: None,
                                        };
                                        task.next_run_at = crate::task_scheduler::compute_next_run(&task);

                                        match crate::task_scheduler::save_task_async(dir, &task).await {
                                            Ok(_) => {
                                                info!("⏰ Created scheduled task: {} ({})", task.name, task.id);
                                                let response = serde_json::json!({
                                                    "jsonrpc": "2.0",
                                                    "id": req_id,
                                                    "result": { "task": task }
                                                });
                                                let _ = inject_tx.send(response.to_string()).await;
                                            }
                                            Err(e) => {
                                                error!("Failed to save task: {}", e);
                                                let response = serde_json::json!({
                                                    "jsonrpc": "2.0",
                                                    "id": req_id,
                                                    "error": { "code": -32000, "message": format!("Failed to save task: {}", e) }
                                                });
                                                let _ = inject_tx.send(response.to_string()).await;
                                            }
                                        }
                                    } else {
                                        let response = serde_json::json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "error": { "code": -32602, "message": "Invalid or missing schedule parameter" }
                                        });
                                        let _ = inject_tx.send(response.to_string()).await;
                                    }
                                }
                                continue;
                            }
                        }

                        // Handle bridge/listTasks — return all tasks for this agent.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            if v.get("method").and_then(|m| m.as_str()) == Some("bridge/listTasks") {
                                if let Some(ref dir) = tasks_dir_for_task1 {
                                    let req_id = v.get("id").cloned();
                                    let tasks = crate::task_scheduler::load_tasks_async(dir).await;
                                    let response = serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": req_id,
                                        "result": { "tasks": tasks }
                                    });
                                    let _ = inject_tx.send(response.to_string()).await;
                                }
                                continue;
                            }
                        }

                        // Handle bridge/updateTask — update fields of an existing task.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            if v.get("method").and_then(|m| m.as_str()) == Some("bridge/updateTask") {
                                if let Some(ref dir) = tasks_dir_for_task1 {
                                    let req_id = v.get("id").cloned();
                                    let params = v.get("params").cloned().unwrap_or(serde_json::json!({}));
                                    let task_id = params.get("id").and_then(|i| i.as_str()).unwrap_or("");

                                    let tasks = crate::task_scheduler::load_tasks_async(dir).await;
                                    if let Some(mut task) = tasks.into_iter().find(|t| t.id == task_id) {
                                        if let Some(name) = params.get("name").and_then(|n| n.as_str()) {
                                            task.name = name.to_string();
                                        }
                                        if let Some(prompt) = params.get("prompt").and_then(|p| p.as_str()) {
                                            task.prompt = prompt.to_string();
                                        }
                                        if let Some(enabled) = params.get("enabled").and_then(|e| e.as_bool()) {
                                            task.enabled = enabled;
                                        }
                                        if let Some(schedule) = params.get("schedule")
                                            .and_then(|s| serde_json::from_value::<crate::task_scheduler::TaskSchedule>(s.clone()).ok())
                                        {
                                            task.schedule = schedule;
                                        }
                                        task.next_run_at = crate::task_scheduler::compute_next_run(&task);

                                        match crate::task_scheduler::save_task_async(dir, &task).await {
                                            Ok(_) => {
                                                info!("⏰ Updated task: {} ({})", task.name, task.id);
                                                let response = serde_json::json!({
                                                    "jsonrpc": "2.0",
                                                    "id": req_id,
                                                    "result": { "task": task }
                                                });
                                                let _ = inject_tx.send(response.to_string()).await;
                                            }
                                            Err(e) => {
                                                error!("Failed to update task: {}", e);
                                                let response = serde_json::json!({
                                                    "jsonrpc": "2.0",
                                                    "id": req_id,
                                                    "error": { "code": -32000, "message": format!("Failed to update task: {}", e) }
                                                });
                                                let _ = inject_tx.send(response.to_string()).await;
                                            }
                                        }
                                    } else {
                                        let response = serde_json::json!({
                                            "jsonrpc": "2.0",
                                            "id": req_id,
                                            "error": { "code": -32001, "message": "Task not found" }
                                        });
                                        let _ = inject_tx.send(response.to_string()).await;
                                    }
                                }
                                continue;
                            }
                        }

                        // Handle bridge/deleteTask — remove a task file.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                            if v.get("method").and_then(|m| m.as_str()) == Some("bridge/deleteTask") {
                                if let Some(ref dir) = tasks_dir_for_task1 {
                                    let req_id = v.get("id").cloned();
                                    let task_id = v.pointer("/params/id").and_then(|i| i.as_str()).unwrap_or("");

                                    match crate::task_scheduler::delete_task_async(dir, task_id).await {
                                        Ok(_) => {
                                            info!("⏰ Deleted task: {}", task_id);
                                            let response = serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "id": req_id,
                                                "result": { "deleted": true }
                                            });
                                            let _ = inject_tx.send(response.to_string()).await;
                                        }
                                        Err(e) => {
                                            error!("Failed to delete task {}: {}", task_id, e);
                                            let response = serde_json::json!({
                                                "jsonrpc": "2.0",
                                                "id": req_id,
                                                "error": { "code": -32000, "message": format!("Failed to delete task: {}", e) }
                                            });
                                            let _ = inject_tx.send(response.to_string()).await;
                                        }
                                    }
                                }
                                continue;
                            }
                        }

                        // Track session/new request IDs and inject MCP diagnostics server.
                        // session/load is always forwarded to the agent — the agent
                        // returns its own error if it doesn't recognise the session,
                        // and the client handles the fallback to session/new.
                        if needs_init_capture {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                                let method = v.get("method").and_then(|m| m.as_str());
                                // Track session/new request IDs and inject MCP diagnostics server
                                if method == Some("session/new") {
                                    if let Some(id) = v.get("id") {
                                        debug!("📋 Tracking session/new request id={}", id);
                                        if let Ok(mut guard) = pending_session_req_id_writer.lock() {
                                            *guard = Some(id.clone());
                                        }
                                    }
                                    // Inject aptove-diagnostics MCP server so the AI can
                                    // self-diagnose when users ask about issues.
                                    let mcp_dir = config_dir_for_task1
                                        .as_deref()
                                        .unwrap_or_else(|| std::path::Path::new(".aptove"));
                                    text = inject_aptove_mcp(&text, mcp_dir);
                                    debug!("🔧 Injected aptove-diagnostics MCP server into session/new");
                                }
                            }
                        }

                        // Inject MEMORY.md content into the first session/prompt.
                        // Runs for fresh agents and for reused agents after session/new (clear session).
                        if !memory_injected {
                            if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text) {
                                if v.get("method").and_then(|m| m.as_str()) == Some("session/prompt") {
                                    if let Some(ref path) = memory_path_for_task1 {
                                        let too_large = tokio::fs::metadata(path).await
                                            .map(|m| m.len() > memory_max_bytes_task1)
                                            .unwrap_or(false);
                                        if too_large {
                                            warn!("MEMORY.md exceeds the configured limit — skipping injection");
                                        } else if let Ok(contents) = tokio::fs::read_to_string(path).await {
                                            let trimmed = contents.trim();
                                            if !trimmed.is_empty() {
                                                let memory_block = serde_json::json!({
                                                    "type": "text",
                                                    "text": format!("<memory>\n{}\n</memory>\n\n", trimmed)
                                                });
                                                if let Some(prompt_arr) = v.pointer_mut("/params/prompt") {
                                                    if let Some(arr) = prompt_arr.as_array_mut() {
                                                        arr.insert(0, memory_block);
                                                        debug!("🧠 Injected memory context into session/prompt ({} bytes)", trimmed.len());
                                                    }
                                                }
                                                text = serde_json::to_string(&v).unwrap_or(text);
                                            }
                                        }
                                    }
                                    memory_injected = true;
                                }
                            }
                        }

                        // Client sent a real message to the agent — it is
                        // alive and processing. Clear the delivery buffer so
                        // already-received messages are not replayed on the
                        // next reconnect.
                        delivery_buffer_for_task1.lock().await.clear();

                        if ws_to_agent_tx_clone.send(text).await.is_err() {
                            error!("Failed to send to agent channel");
                            break;
                        }
                        debug!("✅ Forwarded to agent");
                    } else if msg.is_pong() {
                        pong_received_for_receiver.store(true, Ordering::Relaxed);
                        debug!("📶 Pong received from client");
                    } else if msg.is_close() {
                        debug!("📱 Client closed connection");
                        break;
                    }
                }
                Err(e) => {
                    error!("WebSocket receive error: {}", e);
                    break;
                }
            }
        }
        debug!("WebSocket receiver task ended");
    });
    
    // Task 2: Agent → WebSocket (via broadcast channel)
    let shutdown_tx_clone = shutdown_tx.clone();
    let token_for_buffer = token.clone();
    let device_id_for_buffer = device_client_id.clone();
    let device_id_for_flush = device_client_id.clone();
    // Set to true when this connection is evicted by a newer connection from the
    // same device. When evicted, the delivery buffer must NOT be flushed to the
    // per-device buffer — the new connection handles everything and flushing would
    // re-poison the buffer with stale responses (causing a reconnect loop).
    let evicted_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let evicted_flag_task2 = Arc::clone(&evicted_flag);
    let pool_for_buffer = Arc::clone(&pool);
    let agent_name_for_push = {
        let pool = pool.read().await;
        pool.get_agent_name(&token)
    };
    let current_session_id_task2 = Arc::clone(&current_session_id);
    let suppress_response_id_task2 = Arc::clone(&suppress_response_id);
    let registered_tokens_for_push = Arc::clone(&registered_push_tokens);
    let memory_path_for_task2 = memory_path.clone();
    let agent_to_ws = tokio::spawn(async move {
        let mut init_captured = false;
        let mut session_captured = false;
        // Accumulates plain text extracted from suppressed memory-update responses.
        // Streaming agents split content across multiple messages, so we buffer
        // across messages and search the combined text for <merged_memory> tags.
        let mut suppressed_text_buf = String::new();
        // Send a Ping every 30 s; if no Pong arrives before the next Ping the
        // connection is treated as dead and closed (frees the rate-limiter slot).
        let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
        ping_interval.tick().await; // skip the immediate first tick
        // Eviction future: resolves when a new connection from the same device
        // registers itself in connected_clients, signalling this stale connection
        // to close. If no eviction signal was registered, pending() never resolves.
        let evict_fut = async {
            match evict_rx_opt {
                Some(rx) => { let _ = rx.await; }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(evict_fut);
        loop {
            tokio::select! {
                result = agent_to_ws_rx.recv() => { match result {
                Ok(mut line) => {
                    // On first connection, capture the initialize response
                    if needs_init_capture && !init_captured {
                        if is_initialize_response(&line) {
                            debug!("📋 Captured initialize response for future reconnections");
                            let mut pool = pool_for_capture.write().await;
                            pool.cache_init_response(&token_for_capture, line.clone());
                            init_captured = true;
                        }
                    }
                    
                    // Capture the createSession response — needed for fresh connections
                    // AND for reused connections where a session request was forwarded
                    // to the agent (thread switch / new thread).
                    // First try matching by response shape (result.sessionId), then
                    // fall back to matching the response ID against the tracked
                    // session/new request ID — this handles agents (e.g. Goose)
                    // whose session response doesn't include a sessionId field.
                    if needs_session_capture && !session_captured {
                        let is_session_resp = if is_create_session_response(&line) {
                            true
                        } else if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                            if v.get("result").is_some() {
                                if let Some(resp_id) = v.get("id") {
                                    let matches = pending_session_req_id_reader
                                        .lock()
                                        .map(|guard| guard.as_ref() == Some(resp_id))
                                        .unwrap_or(false);
                                    if matches {
                                        debug!("📋 Session response matched by request ID (id={})", resp_id);
                                    }
                                    matches
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        if is_session_resp {
                            debug!("📋 Captured createSession response for future reconnections");
                            let mut pool = pool_for_capture.write().await;
                            pool.cache_session_response(&token_for_capture, line.clone());
                            session_captured = true;
                            // Store session ID so Task 1 can send silent memory-update prompts.
                            if let Some(sid) = extract_session_id_from_response(&line) {
                                if let Ok(mut guard) = current_session_id_task2.lock() {
                                    *guard = Some(sid);
                                }
                            }
                        }
                    }

                    // Log agent errors for visibility and handle special cases.
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                        if let Some(err) = v.get("error") {
                            let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                            let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("unknown");
                            let data = err.get("data").and_then(|d| d.as_str()).unwrap_or("");
                            if msg.to_lowercase().contains("authentication") || msg.to_lowercase().contains("unauthorized") {
                                error!("🔐 Agent returned authentication error (code={}, message=\"{}\") — check API key / agent auth config", code, msg);
                            } else if msg.contains("is already loaded") {
                                // The session IS loaded but the bridge's cache was lost (e.g. the
                                // first connection was evicted before Task 2 captured the response).
                                // Convert the error into a synthetic success so the client proceeds
                                // normally, and cache it for future reconnects.
                                if let Some(session_id) = extract_session_id_from_error_message(msg) {
                                    let request_id = v.get("id").cloned().unwrap_or(serde_json::json!(null));
                                    let synthetic = serde_json::json!({
                                        "jsonrpc": "2.0",
                                        "id": request_id,
                                        "result": { "sessionId": session_id }
                                    });
                                    let synthetic_str = serde_json::to_string(&synthetic).unwrap();
                                    info!("🔄 Session already loaded — synthesizing success response and caching (session={})", session_id);
                                    let mut pool = pool_for_capture.write().await;
                                    pool.cache_session_response(&token_for_capture, synthetic_str.clone());
                                    session_captured = true;
                                    // Store session ID for memory prompts.
                                    if let Ok(mut guard) = current_session_id_task2.lock() {
                                        *guard = Some(session_id.to_string());
                                    }
                                    line = synthetic_str;
                                } else {
                                    warn!("⚠️ Agent returned 'already loaded' but could not extract session ID: {}", msg);
                                }
                            } else if code == -32602 && err.get("data").and_then(|d| d.get("sessionId")).is_some()
                                || (msg.contains("Session") && msg.contains("not found"))
                                || (data.contains("Session") && data.contains("not found")) {
                                warn!("🗑️ Agent reported session not found (code={}, message=\"{}\") — invalidating cached session", code, msg);
                                let mut pool = pool_for_capture.write().await;
                                pool.clear_session_response(&token_for_capture);
                            } else {
                                warn!("⚠️ Agent returned error (code={}, message=\"{}\")", code, msg);
                            }
                        }
                    }

                    // Drop this message if it belongs to a silent memory-update prompt.
                    // Task 1 arms `suppress_response_id` before sending the prompt; we clear
                    // it once we see the final JSON-RPC response (has a matching `id` field).
                    //
                    // Streaming agents split content across many messages, so we accumulate
                    // ALL plain-text extracted from suppressed messages into suppressed_text_buf
                    // and search the COMBINED buffer for <merged_memory> tags.
                    {
                        // Determine suppression state without holding the lock across an await.
                        let (is_suppressed, is_final) = {
                            let mut sup = suppress_response_id_task2.lock().unwrap();
                            if sup.is_some() {
                                let final_resp = if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                                    v.get("id").and_then(|i| i.as_str()) == sup.as_deref()
                                } else {
                                    false
                                };
                                if final_resp {
                                    *sup = None; // final response received — stop suppressing
                                }
                                (true, final_resp)
                            } else {
                                (false, false)
                            }
                        }; // lock dropped here
                        if is_suppressed {
                            // Accumulate text from ACP content blocks in this chunk.
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                                collect_content_text_into(&v, &mut suppressed_text_buf);
                            }
                            // Check if the buffer now contains a complete <merged_memory> block.
                            if let Some(merged) = extract_merged_memory_from_text(&suppressed_text_buf) {
                                suppressed_text_buf.clear();
                                if let Some(ref path) = memory_path_for_task2 {
                                    let content = format!("{}\n", merged.trim());
                                    // Read the current file so we can back it up and validate the new content.
                                    let prev_bytes = tokio::fs::read(path).await.unwrap_or_default();
                                    let prev_len = prev_bytes.len();
                                    if !should_write_consolidated_memory(content.len(), prev_len) {
                                        if content.trim().is_empty() {
                                            error!(
                                                "🧠 Memory consolidation produced empty content \
                                                 — refusing to overwrite MEMORY.md ({} bytes protected)",
                                                prev_len
                                            );
                                        } else {
                                            error!(
                                                "🧠 Memory consolidation result ({} bytes) is less than 20% \
                                                 of original ({} bytes) — refusing to overwrite MEMORY.md",
                                                content.len(),
                                                prev_len
                                            );
                                        }
                                    } else {
                                        // Back up the original before overwriting.
                                        if !prev_bytes.is_empty() {
                                            let bak_path = std::path::PathBuf::from(
                                                format!("{}.bak", path.display()),
                                            );
                                            if let Err(e) =
                                                tokio::fs::write(&bak_path, &prev_bytes).await
                                            {
                                                warn!("🧠 Failed to write MEMORY.md.bak: {}", e);
                                            }
                                        }
                                        match tokio::fs::write(path, content.as_bytes()).await {
                                            Ok(_) => debug!(
                                                "🧠 MEMORY.md rewritten with merged content \
                                                 ({} bytes, backup at MEMORY.md.bak)",
                                                content.len()
                                            ),
                                            Err(e) => error!("Failed to rewrite MEMORY.md: {}", e),
                                        }
                                    }
                                }
                            } else if is_final {
                                // Final response arrived but no <merged_memory> found — give up.
                                warn!("🧠 Memory-update finished with no <merged_memory> block — file unchanged. Agent replied ({} bytes){}",
                                    suppressed_text_buf.len(),
                                    crate::file_log_layer::content_suffix(&suppressed_text_buf, 500));
                                suppressed_text_buf.clear();
                            }
                            debug!("🔇 Suppressed silent memory-update agent response (is_final={})", is_final);
                            continue;
                        }
                    }

                    // Check whether this line is a session response we should
                    // follow up with available_commands_update.
                    let inject_commands = !slash_commands.is_empty()
                        && is_create_session_response(&line)
                        && !line.contains("\"error\"");

                    debug!("ws_sender.send() attempting ({} bytes)", line.len());
                    debug!("📤 Sending to Mobile ({} bytes)", line.len());
                    crate::file_log_layer::log_content_if_enabled(&line);

                    if let Err(e) = ws_sender.send(Message::Text(line.clone().into())).await {
                        warn!("ws_sender.send() FAILED — client disconnected: {}", e);
                        let mut pool = pool_for_buffer.write().await;
                        pool.buffer_message_for_device(&token_for_buffer, &device_id_for_buffer, line);
                        // Send push notification since client is disconnected
                        if let Some(ref relay) = push_relay {
                            debug!("triggering push via relay (active-connection-drop path)");
                            let relay = Arc::clone(relay);
                            let name = agent_name_for_push.clone();
                            let tokens_set = Arc::clone(&registered_tokens_for_push);
                            tokio::spawn(async move {
                                let agent_name = name.read().await.clone();
                                match relay.notify(&agent_name).await {
                                    Ok(sent) => debug!("push relay notify: sent={}", sent),
                                    Err(e) => {
                                        warn!("push relay notify failed: {}", e);
                                        // Clear registered tokens so devices re-register on next connect
                                        if let Ok(mut set) = tokens_set.lock() {
                                            set.clear();
                                        }
                                    }
                                }
                            });
                        } else {
                            debug!("no push relay configured — push skipped");
                        }
                        break;
                    }
                    debug!("ws_sender.send() OK — message delivered to connected client");

                    // Track sent message for delivery confirmation. If the
                    // client disconnects without sending a new message, these
                    // are flushed to the per-device buffer for replay.
                    {
                        let mut buf = delivery_buffer_for_task2.lock().await;
                        if buf.len() < max_delivery_buffer {
                            buf.push(line.clone());
                        }
                    }

                    // Inject available_commands_update immediately after the session
                    // response so clients that connect to agents without native support
                    // (e.g. Copilot CLI) still get the command picker populated.
                    if inject_commands {
                        if let Some(session_id) = extract_session_id_from_response(&line) {
                            let notification = build_available_commands_notification(
                                &session_id, &slash_commands,
                            );
                            debug!("📋 Injecting available_commands_update for session {}", session_id);
                            let _ = ws_sender.send(Message::Text(notification.into())).await;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("Agent-to-WS receiver lagged, skipped {} messages", n);
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    debug!("Agent process exited — closing client WebSocket so it reconnects to the new agent");
                    let _ = ws_sender.send(Message::Close(None)).await;
                    break;
                }
            } } // end match result / end recv arm
            Some(injected) = inject_rx.recv() => {
                // Synthetic response injected by Task 1 (e.g., session/load error)
                debug!("📤 Sending injected response to Mobile ({} bytes)", injected.len());
                if let Err(e) = ws_sender.send(Message::Text(injected.into())).await {
                    debug!("Client disconnected while sending injected response: {}", e);
                    break;
                }
            }
            _ = ping_interval.tick() => {
                // If the previous ping went unanswered the client is gone.
                if !pong_received.swap(false, Ordering::Relaxed) {
                    warn!("💀 Ping timeout: no pong from client, closing dead connection");
                    break;
                }
                debug!("📶 Sending WebSocket ping to client");
                if let Err(e) = ws_sender.send(Message::Ping(vec![].into())).await {
                    debug!("Ping send failed (client disconnected): {}", e);
                    break;
                }
            }
            _ = &mut evict_fut => {
                // A new connection from the same device has taken over. Close this
                // stale connection cleanly so the device receives only one copy of
                // each agent message going forward.
                info!("🔁 Closing stale connection — same device reconnected ({})", device_client_id);
                evicted_flag_task2.store(true, Ordering::Relaxed);
                let _ = ws_sender.send(Message::Close(None)).await;
                break;
            }
            } // end select!
        }

        debug!("Agent-to-WS forwarder task ended");
        let _ = shutdown_tx_clone.send(()).await;
    });
    
    // Wait for either task to finish
    tokio::select! {
        _ = &mut ws_to_agent => {
            debug!("WS-to-agent task completed first");
        }
        _ = shutdown_rx.recv() => {
            debug!("Agent-to-WS task completed first");
        }
    }
    
    debug!("💤 Client disconnected, agent stays alive in pool");
    
    // Abort forwarding tasks - agent process stays alive
    ws_to_agent.abort();
    agent_to_ws.abort();

    // Await the agent→WS task so its broadcast::Receiver is dropped before we
    // return. Without this, the receiver stays alive until the runtime processes
    // the cancellation — opening a window where a reconnecting client calls
    // get_or_spawn() → subscribe() while the stale receiver is still live.
    // That gives 2 receivers on the same broadcast channel, causing every agent
    // message to be forwarded twice (duplicate responses on iOS).
    let _ = agent_to_ws.await;

    // Flush unacknowledged sent messages to per-device buffer so they are
    // replayed on the next reconnect. This covers the "zombie connection" case
    // where ws_sender.send() succeeded (TCP accepted) but the iOS app never
    // processed the data (e.g. suspended in background).
    //
    // SKIP the flush when this connection was evicted by a newer connection from
    // the same device. In that case the bridge itself closed the socket — the
    // delivery buffer contains responses the client may have already processed
    // or that will be re-generated on the new connection. Flushing them would
    // re-poison the per-device buffer and cause a reconnect feedback loop:
    //   flush → per-device buffer → replay on reconnect → delivery buffer →
    //   eviction → flush → …
    {
        let was_evicted = evicted_flag.load(std::sync::atomic::Ordering::Relaxed);
        let pending = delivery_buffer.lock().await;
        let mut pool = pool.write().await;
        if was_evicted && !pending.is_empty() {
            debug!(
                "Skipping delivery-buffer flush ({} message(s)) for {} — connection was evicted by same-device reconnect",
                pending.len(),
                device_id_for_flush
            );
        } else if !pending.is_empty() {
            debug!(
                "Flushing {} delivery-buffer message(s) to per-device buffer for {}",
                pending.len(),
                device_id_for_flush
            );
            for msg in pending.iter() {
                pool.buffer_message_for_device(&token, &device_id_for_flush, msg.clone());
            }
        }
        // Mark agent as disconnected in pool (don't kill it)
        pool.mark_disconnected(&token);
    }

    Ok(())
}

/// Check if a JSON-RPC message is an `initialize` response.
/// Supports both MCP-style (capabilities, serverInfo) and ACP-style (agentCapabilities, agentInfo, protocolVersion) responses.
fn is_initialize_response(msg: &str) -> bool {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(msg) {
        // It's a response (has "result") and the result contains agent/server capabilities
        v.get("result").is_some()
            && (v["result"].get("capabilities").is_some()
                || v["result"].get("serverInfo").is_some()
                || v["result"].get("agentInfo").is_some()
                || v["result"].get("agentCapabilities").is_some()
                || v["result"].get("protocolVersion").is_some())
    } else {
        false
    }
}

/// Extract a UUID session ID from an "already loaded" error message.
/// E.g. `"Session f5455d53-2d8e-4761-b3ae-943c16d329e7 is already loaded"` → Some("f5455d53-…")
fn extract_session_id_from_error_message(msg: &str) -> Option<&str> {
    // The message format is "Session <UUID> is already loaded".
    let after = msg.strip_prefix("Session ")?;
    let end = after.find(" is already loaded")?;
    let candidate = &after[..end];
    // Basic UUID sanity check (8-4-4-4-12 = 36 chars with hyphens)
    if candidate.len() >= 32 && candidate.contains('-') {
        Some(candidate)
    } else {
        None
    }
}

/// Check if a JSON-RPC message is a `createSession` response (has "result" with "sessionId")
fn is_create_session_response(msg: &str) -> bool {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(msg) {
        // It's a response (has "result") and the result contains a sessionId
        if let Some(result) = v.get("result") {
            result.get("sessionId").is_some()
        } else {
            false
        }
    } else {
        false
    }
}

/// Recursively extract text from ACP content blocks (`{"type":"text","text":"..."}`)
/// within a JSON value. Only collects the actual message text, ignoring protocol
/// fields like method names, session IDs, and "jsonrpc" version strings.
fn collect_content_text_into(v: &serde_json::Value, buf: &mut String) {
    match v {
        serde_json::Value::Object(map) => {
            // ACP content block: {"type": "text", "text": "actual content"}
            if map.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(text) = map.get("text").and_then(|t| t.as_str()) {
                    buf.push_str(text);
                    return; // don't recurse further into this block
                }
            }
            // Otherwise recurse into values to find nested content blocks
            for val in map.values() {
                collect_content_text_into(val, buf);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_content_text_into(item, buf);
            }
        }
        _ => {} // Ignore bare strings — only collect from structured content blocks
    }
}

/// Returns true if the consolidated memory content should be written to disk.
/// Rejects empty content and results that are less than 20% of the previous file size,
/// which indicates a truncated or failed agent response.
fn should_write_consolidated_memory(new_len: usize, prev_len: usize) -> bool {
    if new_len == 0 {
        return false;
    }
    if prev_len > 0 && new_len * 5 < prev_len {
        return false;
    }
    true
}

/// Extract the content inside `<merged_memory>...</merged_memory>` tags from plain text.
fn extract_merged_memory_from_text(text: &str) -> Option<String> {
    let start_tag = "<merged_memory>";
    let end_tag = "</merged_memory>";
    let start = text.find(start_tag)? + start_tag.len();
    let end = text[start..].find(end_tag)? + start;
    Some(text[start..end].to_string())
}

/// Extract the `sessionId` string from a JSON-RPC session/new response.
fn extract_session_id_from_response(response: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(response)
        .ok()
        .and_then(|v| {
            v.get("result")
                .and_then(|r| r.get("sessionId"))
                .and_then(|s| s.as_str())
                .map(String::from)
        })
}

///
/// The serialisation follows the ACP schema:
/// - `SessionUpdate` is tagged with `"sessionUpdate": "available_commands_update"`
/// - `AvailableCommand` uses camelCase; `input` is only present when `input_hint` is set
fn build_available_commands_notification(
    session_id: &str,
    commands: &[SlashCommandConfig],
) -> String {
    let cmds: Vec<serde_json::Value> = commands
        .iter()
        .map(|c| {
            let mut obj = serde_json::json!({
                "name": c.name,
                "description": c.description,
            });
            if let Some(ref hint) = c.input_hint {
                obj["input"] = serde_json::json!({ "hint": hint });
            }
            obj
        })
        .collect();

    serde_json::to_string(&serde_json::json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": cmds
            }
        }
    }))
    .unwrap_or_default()
}

/// Intercept the client's session request and reply with a cached response when
/// the client is reconnecting to the **same** session (session resumption).
///
/// Multi-session aware: only intercepts `session/load` / `session/resume` when the
/// requested session ID matches the cached one. `session/new` and requests for a
/// different session ID are **not** intercepted — the consumed message is returned
/// so the caller can forward it to the agent.
///
/// Returns (intercepted, was_new_session, forwarded_msg):
///   intercepted    = true if the request was answered from cache
///   was_new_session = true if the client sent session/new
///   forwarded_msg  = the raw message text when NOT intercepted (needs forwarding to agent)
async fn handle_create_session_intercept<S>(
    ws_receiver: &mut futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    ws_sender: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    cached_response: &str,
    slash_commands: &[SlashCommandConfig],
    cached_session_id: Option<&str>,
) -> (bool, bool, Option<String>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // The ACP protocol flow after initialize is:
    //   Client → notifications/initialized (notification, no id)
    //   Client → session/new (request) OR session/load (request for reconnection)
    // We need to skip any notifications before finding the session request.
    let mut request: serde_json::Value;
    let raw_msg: String;
    let max_skip = 5; // safety limit to avoid infinite loop
    let mut skipped = 0;

    loop {
        let msg = match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            ws_receiver.next(),
        ).await {
            Ok(Some(Ok(msg))) if msg.is_text() || msg.is_binary() => {
                String::from_utf8_lossy(&msg.into_data()).to_string()
            }
            _ => return (false, false, None),
        };

        request = match serde_json::from_str(&msg) {
            Ok(v) => v,
            Err(_) => return (false, false, None),
        };

        let method = request.get("method").and_then(|m| m.as_str());

        // Accept session/new (new session), session/load (V1 resume), session/resume (V2 resume)
        if method == Some("session/new") || method == Some("session/load") || method == Some("session/resume") {
            raw_msg = msg;
            break; // found it
        }

        // If it's a notification (has method but no id), skip it
        if method.is_some() && request.get("id").is_none() {
            debug!("📨 Skipping notification during session intercept: {:?}", method);
            skipped += 1;
            if skipped >= max_skip {
                warn!("⚠️  Too many notifications before session request, giving up");
                return (false, false, None);
            }
            continue;
        }

        // If it's an initialize request, respond with a minimal ACP initialize response
        // and continue looking for session/new. This happens when cached_init was None
        // (e.g., agent's initialize response format wasn't recognized on first connection).
        if method == Some("initialize") {
            if let Some(req_id) = request.get("id") {
                debug!("📨 Handling uncached initialize during session intercept (id={})", req_id);
                let init_response = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {
                        "protocolVersion": 1,
                        "agentCapabilities": {},
                        "agentInfo": {
                            "name": "bridge",
                            "version": "1.0.0"
                        }
                    }
                });
                let resp_str = serde_json::to_string(&init_response).unwrap_or_default();
                if let Err(e) = ws_sender.send(Message::Text(resp_str.into())).await {
                    error!("Failed to send synthetic initialize response: {}", e);
                    return (false, false, None);
                }
                skipped += 1;
                if skipped >= max_skip {
                    warn!("⚠️  Too many messages before session request, giving up");
                    return (false, false, None);
                }
                continue;
            }
        }

        // It's some other request, not a session request — can't intercept
        warn!("⚠️  Message is not session/new or session/load (method={:?}, has_id={}), cannot intercept",
            method, request.get("id").is_some());
        return (false, false, None);
    }

    let method_str = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let was_new = method_str == "session/new";

    // Extract the request ID so we can match it in the response
    let request_id = match request.get("id") {
        Some(id) => id.clone(),
        None => return (false, false, None),
    };

    // Multi-session check: only intercept when the requested session matches the cached one.
    // session/new always goes to the agent (new thread). session/load and session/resume
    // are only intercepted when the session ID matches (reconnect to same session).
    if was_new {
        debug!("🔀 session/new on reused agent — forwarding to agent for new thread (id={})", request_id);
        return (false, true, Some(raw_msg));
    }

    // For session/load and session/resume, compare session IDs
    let requested_sid = request.pointer("/params/sessionId")
        .and_then(|s| s.as_str());

    let session_matches = match (requested_sid, cached_session_id) {
        (Some(req), Some(cached)) => req == cached,
        _ => false, // can't compare → don't intercept
    };

    if !session_matches {
        debug!("🔀 {} with different session (requested={:?}, cached={:?}) — forwarding to agent (id={})",
            method_str, requested_sid, cached_session_id, request_id);
        return (false, false, Some(raw_msg));
    }

    // Session IDs match — this is a reconnect to the same session. Intercept.
    debug!("🔄 Intercepting {} request — same session {:?} (id={})", method_str, cached_session_id, request_id);

    // Parse the cached response and replace its "id" with the new request's "id"
    let mut cached: serde_json::Value = match serde_json::from_str(cached_response) {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to parse cached session response: {}", e);
            return (false, false, None);
        }
    };

    cached["id"] = request_id;

    let response_str = serde_json::to_string(&cached).unwrap_or_default();
    debug!("🔄 Sending cached session response ({} bytes){}", response_str.len(),
        crate::file_log_layer::content_suffix(&response_str, 200));

    if let Err(e) = ws_sender.send(Message::Text(response_str.into())).await {
        error!("Failed to send cached session response: {}", e);
        return (false, false, None);
    }

    // Inject available_commands_update so clients get the command picker
    // even when the agent doesn't send this notification itself.
    if !slash_commands.is_empty() {
        if let Some(session_id) = extract_session_id_from_response(cached_response) {
            let notification = build_available_commands_notification(&session_id, slash_commands);
            debug!("📋 Injecting available_commands_update for cached session {}", session_id);
            let _ = ws_sender.send(Message::Text(notification.into())).await;
        }
    }

    (true, false, None)
}

/// Intercept the client's `initialize` request and reply with a cached response.
/// Returns true if an initialize was intercepted, false otherwise.
async fn handle_initialize_intercept<S>(
    ws_receiver: &mut futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
    ws_sender: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    cached_response: &str,
    pending_msg: Option<String>,
) -> bool
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    // Use the pre-read message if provided; otherwise read the next message from the stream.
    let first_msg = match pending_msg {
        Some(text) => text,
        None => match tokio::time::timeout(
            std::time::Duration::from_secs(30),
            ws_receiver.next(),
        ).await {
            Ok(Some(Ok(msg))) if msg.is_text() || msg.is_binary() => {
                String::from_utf8_lossy(&msg.into_data()).to_string()
            }
            _ => return false,
        },
    };
    
    // Parse it as JSON-RPC to check if it's an `initialize` request
    let request: serde_json::Value = match serde_json::from_str(&first_msg) {
        Ok(v) => v,
        Err(_) => return false,
    };
    
    let method = request.get("method").and_then(|m| m.as_str());
    if method != Some("initialize") {
        debug!("First message is not initialize (method={:?}), cannot intercept", method);
        return false;
    }
    
    // Extract the request ID so we can match it in the response
    let request_id = match request.get("id") {
        Some(id) => id.clone(),
        None => return false,
    };
    
    debug!("🔄 Intercepting initialize request (id={})", request_id);
    
    // Parse the cached response and replace its "id" with the new request's "id"
    let mut cached: serde_json::Value = match serde_json::from_str(cached_response) {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to parse cached initialize response: {}", e);
            return false;
        }
    };
    
    cached["id"] = request_id;
    
    let response_str = serde_json::to_string(&cached).unwrap_or_default();
    debug!("🔄 Sending cached initialize response ({} bytes)", response_str.len());
    
    if let Err(e) = ws_sender.send(Message::Text(response_str.into())).await {
        error!("Failed to send cached initialize response: {}", e);
        return false;
    }
    
    true
}


/// Dispatch to the correct WebSocket handler based on the AgentHandle variant.
async fn handle_websocket_with_handle<S>(
    ws_stream: tokio_tungstenite::WebSocketStream<S>,
    agent_handle: AgentHandle,
    push_relay: Option<Arc<PushRelayClient>>,
    working_dir: PathBuf,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    match agent_handle {
        AgentHandle::Command(cmd_arc) => {
            let cmd = cmd_arc.lock().unwrap().clone();
            handle_websocket_legacy(ws_stream, cmd, push_relay, working_dir).await
        }
        AgentHandle::InProcess { stdin_tx, stdout_rx } => {
            handle_websocket_inprocess(ws_stream, stdin_tx, stdout_rx).await
        }
    }
}

/// Handle WebSocket connection backed by in-process channels.
async fn handle_websocket_inprocess<S>(
    ws_stream: tokio_tungstenite::WebSocketStream<S>,
    stdin_tx: mpsc::Sender<Vec<u8>>,
    stdout_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Vec<u8>>>>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_sender, mut ws_receiver) = ws_stream.split();
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

    // Dedicated channel so that ws_to_agent can tell agent_to_ws to stop
    // reading stdout_rx the moment the WebSocket closes. This prevents the
    // outgoing task from consuming messages (e.g. an initialize response)
    // that were meant for the *next* connection, which would cause the new
    // connection to time out waiting for a reply that was already discarded.
    let (agent_stop_tx, mut agent_stop_rx) = mpsc::channel::<()>(1);

    // Task 1: WebSocket → agent channel
    let shutdown_tx_ws = shutdown_tx.clone();
    let ws_to_agent = tokio::spawn(async move {
        while let Some(msg_result) = ws_receiver.next().await {
            match msg_result {
                Ok(msg) if msg.is_text() || msg.is_binary() => {
                    let mut data = msg.into_data().to_vec();
                    data.push(b'\n');
                    debug!("📥 WS→agent ({} bytes)", data.len());
                    if stdin_tx.send(data).await.is_err() {
                        break;
                    }
                }
                Ok(msg) if msg.is_close() => {
                    debug!("📱 Client closed connection");
                    break;
                }
                Err(e) => { error!("WebSocket receive error: {}", e); break; }
                _ => {}
            }
        }
        debug!("ws_to_agent task ended");
        // Stop agent_to_ws before signalling main, so the mutex is released
        // before handle_websocket_inprocess returns and a new connection begins.
        let _ = agent_stop_tx.send(()).await;
        let _ = shutdown_tx_ws.send(()).await;
    });

    // Task 2: agent channel → WebSocket
    let shutdown_tx_clone = shutdown_tx.clone();
    let agent_to_ws = tokio::spawn(async move {
        let mut rx = stdout_rx.lock().await;
        loop {
            tokio::select! {
                bytes_opt = rx.recv() => {
                    match bytes_opt {
                        Some(bytes) => {
                            let line = String::from_utf8_lossy(&bytes).trim_end_matches('\n').to_string();
                            debug!("📤 agent→WS ({} bytes)", line.len());
                            if let Err(e) = ws_sender.send(Message::Text(line.into())).await {
                                let msg = e.to_string();
                                if msg.contains("Sending after closing") || msg.contains("connection closed") {
                                    debug!("WebSocket closed before message could be sent (client disconnected)");
                                } else {
                                    error!("Failed to send to WebSocket: {}", e);
                                }
                                break;
                            }
                        }
                        None => break,
                    }
                }
                _ = agent_stop_rx.recv() => {
                    // WebSocket is closing; exit immediately so the stdout_rx
                    // mutex is released before the next connection acquires it.
                    debug!("agent_to_ws: stop signal received, releasing stdout_rx");
                    break;
                }
            }
        }
        let _ = shutdown_tx_clone.send(()).await;
    });

    shutdown_rx.recv().await;
    ws_to_agent.abort();
    // Await (not just abort) so we guarantee the stdout_rx mutex is released
    // before this function returns and any new connection handler starts.
    let _ = agent_to_ws.await;

    Ok(())
}


async fn handle_websocket_legacy<S>(ws_stream: tokio_tungstenite::WebSocketStream<S>, agent_command: String, _push_relay: Option<Arc<PushRelayClient>>, working_dir: PathBuf) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut ws_sender, mut ws_receiver) = ws_stream.split();

    // Parse the agent command
    let parts: Vec<&str> = agent_command.split_whitespace().collect();
    if parts.is_empty() {
        anyhow::bail!("Empty agent command");
    }

    let command = parts[0];
    let args = &parts[1..];

    // Spawn the ACP agent process
    info!("🚀 Spawning agent: {} {:?} (cwd: {})", command, args, working_dir.display());
    
    let mut child = Command::new(command)
        .args(args)
        .current_dir(&working_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context(format!("Failed to spawn agent command: {}", agent_command))?;

    let stdin = child
        .stdin
        .take()
        .context("Failed to open agent stdin")?;
    
    let stdout = child
        .stdout
        .take()
        .context("Failed to open agent stdout")?;
    
    let stderr = child
        .stderr
        .take()
        .context("Failed to open agent stderr")?;

    // Create channels for coordinating the tasks
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

    // Task 1: WebSocket -> Agent stdin
    let mut stdin_writer = stdin;
    let ws_to_agent = tokio::spawn(async move {
        while let Some(msg_result) = ws_receiver.next().await {
            match msg_result {
                Ok(msg) => {
                    if msg.is_text() || msg.is_binary() {
                        let raw = msg.into_data();
                        let data = String::from_utf8_lossy(&raw);
                        debug!("📥 Received from Mobile ({} bytes){}", data.len(),
                            crate::file_log_layer::content_suffix(data.as_ref(), 200));

                        if let Err(e) = stdin_writer.write_all(data.as_bytes()).await {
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
                        
                        debug!("✅ Forwarded to agent");
                    } else if msg.is_close() {
                        debug!("📱 Client closed connection");
                        break;
                    }
                }
                Err(e) => {
                    error!("WebSocket receive error: {}", e);
                    break;
                }
            }
        }
        
        debug!("WebSocket receiver task ended");
    });

    // Task 2: Agent stdout -> WebSocket
    let shutdown_tx_clone = shutdown_tx.clone();
    let stdout_reader = BufReader::new(stdout);
    let agent_to_ws = tokio::spawn(async move {
        let mut lines = stdout_reader.lines();
        debug!("📖 Agent stdout reader task started");

        while let Ok(Some(line)) = lines.next_line().await {
            debug!("📤 Agent -> Mobile ({} bytes){}", line.len(),
                crate::file_log_layer::content_suffix(&line, 200));

            if let Err(e) = ws_sender.send(Message::Text(line.into())).await {
                let msg = e.to_string();
                if msg.contains("Sending after closing") || msg.contains("connection closed") {
                    debug!("WebSocket closed before message could be sent (client disconnected)");
                } else {
                    error!("Failed to send to WebSocket: {}", e);
                }
                break;
            }
            debug!("✅ Message sent to WebSocket successfully");
        }

        debug!("Agent stdout reader task ended");
        let _ = shutdown_tx_clone.send(()).await;
    });

    // Task 3: Log agent stderr
    let stderr_reader = BufReader::new(stderr);
    let stderr_logger = tokio::spawn(async move {
        let mut lines = stderr_reader.lines();
        
        while let Ok(Some(line)) = lines.next_line().await {
            warn!("🤖 Agent stderr: {}", line);
        }
        
        debug!("Agent stderr reader task ended");
    });

    // Task 4: Monitor child process
    let mut child_monitor = child;
    let shutdown_tx_clone = shutdown_tx.clone();
    let process_monitor = tokio::spawn(async move {
        match child_monitor.wait().await {
            Ok(status) => {
                if status.success() {
                    debug!("🤖 Agent process exited successfully");
                } else {
                    error!("🤖 Agent process exited with: {}", status);
                }
            }
            Err(e) => {
                error!("Failed to wait for agent process: {}", e);
            }
        }
        
        let _ = shutdown_tx_clone.send(()).await;
    });

    // Wait for any task to complete (which signals shutdown)
    shutdown_rx.recv().await;

    debug!("🔌 Connection closing, cleaning up...");

    // Abort all tasks
    ws_to_agent.abort();
    agent_to_ws.abort();
    stderr_logger.abort();
    process_monitor.abort();

    Ok(())
}

// ─── Computer File Browser Helpers ───────────────────────────────────────────

/// Resolve a client-supplied relative path to an absolute path, verifying
/// it stays within `working_dir`. Returns `None` if the path is forbidden
/// (contains `..`, resolves outside the sandbox, or canonicalization fails).
fn resolve_safe_path(working_dir: &std::path::Path, relative: &str) -> Option<std::path::PathBuf> {
    if relative.contains("..") {
        return None;
    }
    let joined = working_dir.join(relative.trim_start_matches('/'));
    let canonical = joined.canonicalize().ok()?;
    let base = working_dir.canonicalize().ok()?;
    if canonical.starts_with(&base) { Some(canonical) } else { None }
}

/// Return a MIME type string for a file extension.
fn mime_for_ext(ext: &str) -> &'static str {
    match ext.to_lowercase().as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" | "heif" => "image/heic",
        "bmp" => "image/bmp",
        "tiff" | "tif" => "image/tiff",
        "svg" => "image/svg+xml",
        "txt" => "text/plain",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" | "cjs" => "text/javascript",
        "ts" | "mts" | "cts" => "text/typescript",
        "rs" => "text/x-rust",
        "swift" => "text/x-swift",
        "py" => "text/x-python",
        "rb" => "text/x-ruby",
        "go" => "text/x-go",
        "java" => "text/x-java",
        "kt" | "kts" => "text/x-kotlin",
        "c" | "cc" | "cpp" | "cxx" => "text/x-c",
        "h" | "hpp" => "text/x-c",
        "cs" => "text/x-csharp",
        "sh" | "bash" | "zsh" | "fish" => "text/x-shellscript",
        "md" | "markdown" => "text/markdown",
        "json" => "application/json",
        "xml" => "application/xml",
        "toml" | "yaml" | "yml" | "ini" | "cfg" | "conf" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn is_image_mime(mime: &str) -> bool {
    mime.starts_with("image/")
}

fn is_text_mime(mime: &str) -> bool {
    mime.starts_with("text/") || matches!(mime, "application/json" | "application/xml")
}

fn file_browse_error(method: &str, path: &str, error: &str) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": { "path": path, "error": error }
    }).to_string()
}

/// Handle `bridge/files/list` — list directory entries within the working dir.
async fn files_list_response(working_dir: &std::path::Path, path: &str) -> String {
    let target = if path.is_empty() {
        match working_dir.canonicalize() {
            Ok(p) => p,
            Err(_) => return file_browse_error("bridge/files/listResponse", path, "not_found"),
        }
    } else {
        match resolve_safe_path(working_dir, path) {
            Some(p) => p,
            None => return file_browse_error("bridge/files/listResponse", path, "forbidden"),
        }
    };

    if !target.is_dir() {
        return file_browse_error("bridge/files/listResponse", path, "not_a_directory");
    }

    let mut entries: Vec<serde_json::Value> = Vec::new();
    if let Ok(mut dir) = tokio::fs::read_dir(&target).await {
        while let Ok(Some(entry)) = dir.next_entry().await {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue; // skip hidden files/dirs
            }
            let Ok(metadata) = entry.metadata().await else { continue };
            let kind = if metadata.is_dir() { "dir" } else { "file" };
            let size = if metadata.is_file() { metadata.len() } else { 0 };
            let ext = entry.path().extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_string();
            let is_image = is_image_mime(mime_for_ext(&ext));
            entries.push(serde_json::json!({
                "name": name,
                "kind": kind,
                "size": size,
                "isImage": is_image,
            }));
        }
    }

    // Sort: directories first, then files; alphabetically within each group
    entries.sort_by(|a, b| {
        let ak = a["kind"].as_str().unwrap_or("file");
        let bk = b["kind"].as_str().unwrap_or("file");
        match (ak, bk) {
            ("dir", "file") => std::cmp::Ordering::Less,
            ("file", "dir") => std::cmp::Ordering::Greater,
            _ => a["name"].as_str().unwrap_or("").cmp(b["name"].as_str().unwrap_or("")),
        }
    });

    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "bridge/files/listResponse",
        "params": { "path": path, "entries": entries }
    }).to_string()
}

/// Handle `bridge/files/content` — return file bytes; text files as UTF-8 strings,
/// binary/image files base64-encoded.
async fn files_content_response(working_dir: &std::path::Path, path: &str) -> String {
    let target = match resolve_safe_path(working_dir, path) {
        Some(p) => p,
        None => return file_browse_error("bridge/files/contentResponse", path, "forbidden"),
    };

    // Block dotfiles and dot-directories anywhere in the resolved path.
    // Strip the working-dir prefix and reject if any component starts with '.'.
    let base = working_dir.canonicalize().unwrap_or_else(|_| working_dir.to_path_buf());
    let rel = target.strip_prefix(&base).unwrap_or(target.as_path());
    if rel.components().any(|c| {
        c.as_os_str().to_str().map_or(false, |s| s.starts_with('.'))
    }) {
        return file_browse_error("bridge/files/contentResponse", path, "forbidden");
    }

    if target.is_dir() {
        return file_browse_error("bridge/files/contentResponse", path, "is_directory");
    }

    let ext = target.extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
    let mime = mime_for_ext(&ext);

    match tokio::fs::read(&target).await {
        Err(_) => file_browse_error("bridge/files/contentResponse", path, "not_found"),
        Ok(bytes) => {
            // For known text MIME types or unknown extensions (octet-stream),
            // attempt UTF-8 decode so text files with unrecognized extensions
            // (e.g. .env, .lock, Dockerfile, Makefile) are shown as text.
            let try_text = is_text_mime(mime) || mime == "application/octet-stream";
            if try_text {
                match String::from_utf8(bytes) {
                    Ok(text) => {
                        // For octet-stream that decoded as UTF-8, use text/plain
                        let effective_mime = if mime == "application/octet-stream" { "text/plain" } else { mime };
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "bridge/files/contentResponse",
                            "params": {
                                "path": path,
                                "mimeType": effective_mime,
                                "encoding": "text",
                                "data": text,
                            }
                        }).to_string()
                    }
                    Err(e) => {
                        // Not valid UTF-8 — fall back to base64
                        use base64::{Engine, engine::general_purpose};
                        let encoded = general_purpose::STANDARD.encode(e.into_bytes());
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "method": "bridge/files/contentResponse",
                            "params": {
                                "path": path,
                                "mimeType": mime,
                                "encoding": "base64",
                                "data": encoded,
                            }
                        }).to_string()
                    }
                }
            } else {
                use base64::{Engine, engine::general_purpose};
                let encoded = general_purpose::STANDARD.encode(&bytes);
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "bridge/files/contentResponse",
                    "params": {
                        "path": path,
                        "mimeType": mime,
                        "encoding": "base64",
                        "data": encoded,
                    }
                }).to_string()
            }
        }
    }
}

/// Inject the `aptove-diagnostics` MCP server into a `session/new` JSON message.
/// The MCP server is added to the `mcpServers` array in `params`, creating it if absent.
/// Returns the modified message, or the original on parse failure.
pub fn inject_aptove_mcp(msg: &str, config_dir: &std::path::Path) -> String {
    let mut v: serde_json::Value = match serde_json::from_str(msg) {
        Ok(v) => v,
        Err(_) => return msg.to_string(),
    };
    if let Some(params) = v.get_mut("params") {
        let dir_str = config_dir.to_string_lossy().to_string();
        // Use the current executable's full path so the MCP server can be found
        // even when aptove is not installed in $PATH (e.g. dev builds).
        let command = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "aptove".to_string());
        let entry = serde_json::json!({
            "type": "stdio",
            "name": "aptove-diagnostics",
            "command": command,
            "args": ["mcp", "--config-dir", dir_str],
            "env": []
        });
        match params.get_mut("mcpServers").and_then(|s| s.as_array_mut()) {
            Some(arr) => arr.push(entry),
            None => { params["mcpServers"] = serde_json::json!([entry]); }
        }
    }
    v.to_string()
}

#[cfg(test)]
mod forwarded_ip_tests {
    use super::*;

    fn req(headers: &str) -> String {
        format!("GET / HTTP/1.1\r\n{}\r\n\r\n", headers)
    }

    #[test]
    fn direct_connection_uses_socket_ip() {
        let r = req("");
        assert_eq!(extract_forwarded_ip(&r, "192.168.1.50"), "192.168.1.50");
    }

    #[test]
    fn non_loopback_ignores_forwarded_header() {
        // A non-loopback socket IP means the client connected directly — do not
        // trust any X-Forwarded-For it may have injected.
        let r = req("X-Forwarded-For: 10.0.0.1");
        assert_eq!(extract_forwarded_ip(&r, "192.168.1.50"), "192.168.1.50");
    }

    #[test]
    fn loopback_reads_x_forwarded_for() {
        let r = req("X-Forwarded-For: 100.64.1.5");
        assert_eq!(extract_forwarded_ip(&r, "127.0.0.1"), "100.64.1.5");
    }

    #[test]
    fn loopback_takes_first_ip_from_list() {
        let r = req("X-Forwarded-For: 100.64.1.5, 10.0.0.1");
        assert_eq!(extract_forwarded_ip(&r, "127.0.0.1"), "100.64.1.5");
    }

    #[test]
    fn loopback_reads_x_real_ip() {
        let r = req("X-Real-IP: 100.64.2.9");
        assert_eq!(extract_forwarded_ip(&r, "127.0.0.1"), "100.64.2.9");
    }

    #[test]
    fn header_matching_is_case_insensitive() {
        let r = req("x-forwarded-for: 100.64.3.1");
        assert_eq!(extract_forwarded_ip(&r, "127.0.0.1"), "100.64.3.1");
    }

    #[test]
    fn loopback_without_header_falls_back_to_socket_ip() {
        // tailscale serve does not inject X-Forwarded-For; this is the expected
        // path for Tailscale transport — the whole tailnet shares 127.0.0.1.
        let r = req("Host: my-laptop.tail1234.ts.net");
        assert_eq!(extract_forwarded_ip(&r, "127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn ipv6_loopback_is_also_trusted() {
        let r = req("X-Forwarded-For: 100.64.1.7");
        assert_eq!(extract_forwarded_ip(&r, "::1"), "100.64.1.7");
    }
}

#[cfg(test)]
mod token_tests {
    use super::*;

    #[test]
    fn token_matches_accepts_correct_token() {
        assert!(token_matches("abc123", "abc123"));
    }

    #[test]
    fn token_matches_rejects_wrong_token() {
        assert!(!token_matches("wrong", "abc123"));
    }

    #[test]
    fn token_matches_rejects_empty_vs_nonempty() {
        assert!(!token_matches("", "abc123"));
        assert!(!token_matches("abc123", ""));
    }

    #[test]
    fn token_matches_rejects_prefix() {
        // A token that is a prefix of the expected must not match
        assert!(!token_matches("abc", "abc123"));
    }
}

#[cfg(test)]
mod file_browse_tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn resolve_safe_path_allows_valid_subpath() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let result = resolve_safe_path(dir.path(), "sub");
        assert!(result.is_some());
    }

    #[test]
    fn resolve_safe_path_blocks_dotdot() {
        let dir = TempDir::new().unwrap();
        let result = resolve_safe_path(dir.path(), "../../etc/passwd");
        assert!(result.is_none());
    }

    #[test]
    fn resolve_safe_path_blocks_encoded_traversal() {
        let dir = TempDir::new().unwrap();
        // Even without .., a symlink outside the dir should be blocked.
        // A path with .. embedded is always rejected early.
        let result = resolve_safe_path(dir.path(), "foo/../../../etc");
        assert!(result.is_none());
    }

    #[test]
    fn mime_for_common_extensions() {
        assert_eq!(mime_for_ext("rs"), "text/x-rust");
        assert_eq!(mime_for_ext("swift"), "text/x-swift");
        assert_eq!(mime_for_ext("json"), "application/json");
        assert_eq!(mime_for_ext("jpg"), "image/jpeg");
        assert_eq!(mime_for_ext("PNG"), "image/png"); // case insensitive
    }

    #[tokio::test]
    async fn files_list_response_lists_entries() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("hello.rs"), b"fn main() {}").unwrap();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        // Hidden files are excluded
        std::fs::write(dir.path().join(".hidden"), b"secret").unwrap();

        let resp = files_list_response(dir.path(), "").await;
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        let entries = v["params"]["entries"].as_array().unwrap();
        // subdir first (dir), then hello.rs (file); .hidden excluded
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["kind"], "dir");
        assert_eq!(entries[0]["name"], "subdir");
        assert_eq!(entries[1]["name"], "hello.rs");
    }

    #[tokio::test]
    async fn files_list_response_forbids_traversal() {
        let dir = TempDir::new().unwrap();
        let resp = files_list_response(dir.path(), "../../etc").await;
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["params"]["error"], "forbidden");
    }

    #[tokio::test]
    async fn files_content_response_returns_text() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("lib.rs"), b"fn main() {}").unwrap();
        let resp = files_content_response(dir.path(), "lib.rs").await;
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["params"]["encoding"], "text");
        assert_eq!(v["params"]["mimeType"], "text/x-rust");
        assert!(v["params"]["data"].as_str().unwrap().contains("fn main"));
    }

    #[tokio::test]
    async fn files_content_response_forbids_traversal() {
        let dir = TempDir::new().unwrap();
        let resp = files_content_response(dir.path(), "../../etc/passwd").await;
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["params"]["error"], "forbidden");
    }

    #[tokio::test]
    async fn files_content_blocks_dotfile_at_root() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join(".env"), b"SECRET=foo").unwrap();
        let resp = files_content_response(dir.path(), ".env").await;
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["params"]["error"], "forbidden");
    }

    #[tokio::test]
    async fn files_content_blocks_nested_dotfile() {
        let dir = TempDir::new().unwrap();
        let sub = dir.path().join("src");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".hidden"), b"hidden").unwrap();
        let resp = files_content_response(dir.path(), "src/.hidden").await;
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["params"]["error"], "forbidden");
    }

    #[tokio::test]
    async fn files_content_blocks_dotdir_traversal() {
        let dir = TempDir::new().unwrap();
        let dotdir = dir.path().join(".git");
        std::fs::create_dir_all(&dotdir).unwrap();
        std::fs::write(dotdir.join("config"), b"[core]").unwrap();
        let resp = files_content_response(dir.path(), ".git/config").await;
        let v: serde_json::Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["params"]["error"], "forbidden");
    }
}

#[cfg(test)]
mod memory_consolidation_tests {
    use super::*;

    #[test]
    fn rejects_empty_content() {
        assert!(!should_write_consolidated_memory(0, 1000));
    }

    #[test]
    fn rejects_severely_truncated_content() {
        // 100 bytes vs 1000 bytes original = 10% — rejected
        assert!(!should_write_consolidated_memory(100, 1000));
    }

    #[test]
    fn accepts_at_exactly_20_percent() {
        // 200 bytes vs 1000 bytes original = 20% — accepted (boundary)
        assert!(should_write_consolidated_memory(200, 1000));
    }

    #[test]
    fn accepts_legitimate_reduction() {
        // 250 bytes vs 1000 bytes original = 25% — accepted (genuine deduplication)
        assert!(should_write_consolidated_memory(250, 1000));
    }

    #[test]
    fn accepts_when_no_previous_file() {
        // prev_len == 0 means fresh file; any non-empty result is fine
        assert!(should_write_consolidated_memory(500, 0));
    }

    #[test]
    fn accepts_equal_or_larger() {
        assert!(should_write_consolidated_memory(1500, 1000));
    }
}

#[cfg(test)]
mod session_helpers_tests {
    use super::*;

    // ── extract_session_id_from_response ──────────────────────────────

    #[test]
    fn extracts_session_id_from_valid_response() {
        let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses-abc-123"}}"#;
        assert_eq!(
            extract_session_id_from_response(resp),
            Some("ses-abc-123".to_string())
        );
    }

    #[test]
    fn returns_none_for_missing_session_id() {
        let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"models":[]}}"#;
        assert_eq!(extract_session_id_from_response(resp), None);
    }

    #[test]
    fn returns_none_for_error_response() {
        let resp = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Invalid params"}}"#;
        assert_eq!(extract_session_id_from_response(resp), None);
    }

    #[test]
    fn returns_none_for_invalid_json() {
        assert_eq!(extract_session_id_from_response("not json"), None);
    }

    #[test]
    fn returns_none_for_numeric_session_id() {
        // sessionId must be a string
        let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":12345}}"#;
        assert_eq!(extract_session_id_from_response(resp), None);
    }

    // ── is_create_session_response ────────────────────────────────────

    #[test]
    fn recognizes_session_response_with_session_id() {
        let resp = r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"ses-xyz"}}"#;
        assert!(is_create_session_response(resp));
    }

    #[test]
    fn rejects_response_without_session_id() {
        let resp = r#"{"jsonrpc":"2.0","id":2,"result":{"models":[]}}"#;
        assert!(!is_create_session_response(resp));
    }

    #[test]
    fn rejects_error_as_session_response() {
        let resp = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-1,"message":"fail"}}"#;
        assert!(!is_create_session_response(resp));
    }

    #[test]
    fn rejects_notification_as_session_response() {
        let resp = r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#;
        assert!(!is_create_session_response(resp));
    }

    #[test]
    fn rejects_invalid_json_as_session_response() {
        assert!(!is_create_session_response("garbage"));
    }

    // ── is_initialize_response ────────────────────────────────────────

    #[test]
    fn recognizes_acp_initialize_response() {
        let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{},"agentInfo":{"name":"test","version":"1.0"}}}"#;
        assert!(is_initialize_response(resp));
    }

    #[test]
    fn recognizes_mcp_initialize_response() {
        let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{},"serverInfo":{"name":"test"}}}"#;
        assert!(is_initialize_response(resp));
    }

    #[test]
    fn rejects_session_response_as_initialize() {
        let resp = r#"{"jsonrpc":"2.0","id":1,"result":{"sessionId":"ses-abc"}}"#;
        assert!(!is_initialize_response(resp));
    }

    #[test]
    fn rejects_error_as_initialize() {
        let resp = r#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"fail"}}"#;
        assert!(!is_initialize_response(resp));
    }
}

// ── Stale eviction + delivery buffer flush regression tests ───────────
//
// Reproduces the feedback loop where a rapid same-device reconnect causes
// the bridge to flush its delivery buffer (containing an error response)
// back into the per-device buffer, which is then replayed on the next
// reconnect, triggering another error, another eviction, another flush…
//
// The fix: set an `evicted_flag` AtomicBool when the evict signal fires,
// then skip the delivery buffer flush if was_evicted is true.
#[cfg(test)]
mod eviction_flush_tests {
    use super::*;
    use crate::agent_manager::{AgentManager, AgentManagerConfig};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_config() -> AgentManagerConfig {
        AgentManagerConfig {
            idle_timeout: Duration::from_secs(2),
            buffer_messages: true,
            max_buffer_size: 100,
            ..AgentManagerConfig::default()
        }
    }

    /// The delivery_buffer + evicted_flag logic from handle_client_connection,
    /// extracted for testability.  Returns true if the flush was performed.
    fn simulate_disconnect_flush(
        evicted: bool,
        delivery_buffer: &[String],
        pool: &mut AgentManager,
        token: &str,
        device_id: &str,
    ) -> bool {
        if evicted && !delivery_buffer.is_empty() {
            // Evicted: skip flush
            false
        } else if !delivery_buffer.is_empty() {
            for msg in delivery_buffer {
                pool.buffer_message_for_device(token, device_id, msg.clone());
            }
            true
        } else {
            false
        }
    }

    /// When evicted, the delivery buffer must NOT be flushed to per-device buffer.
    #[tokio::test]
    async fn evicted_connection_does_not_flush_to_per_device_buffer() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        let delivery = vec![
            r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Session is already loaded"}}"#.to_string(),
        ];

        let flushed = simulate_disconnect_flush(true, &delivery, &mut pool, "tok", "dev_a");
        assert!(!flushed, "evicted connection should skip flush");

        // Per-device buffer must be empty
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert!(buffered.is_empty(), "per-device buffer should be empty after eviction");

        pool.shutdown_all().await;
    }

    /// Normal disconnect (not evicted) SHOULD flush — the fix only applies
    /// to stale eviction, not to network disconnects or app backgrounding.
    #[tokio::test]
    async fn normal_disconnect_still_flushes_to_per_device_buffer() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        let delivery = vec!["important-response".to_string()];

        let flushed = simulate_disconnect_flush(false, &delivery, &mut pool, "tok", "dev_a");
        assert!(flushed, "normal disconnect should flush");

        // Per-device buffer must have the message
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert_eq!(buffered.len(), 1);
        assert_eq!(buffered[0], "important-response");

        pool.shutdown_all().await;
    }

    /// Empty delivery buffer: no flush regardless of eviction state.
    #[tokio::test]
    async fn empty_delivery_buffer_is_noop() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        assert!(!simulate_disconnect_flush(false, &[], &mut pool, "tok", "dev_a"));
        assert!(!simulate_disconnect_flush(true, &[], &mut pool, "tok", "dev_a"));

        pool.shutdown_all().await;
    }

    /// Full scenario: reproduces the exact feedback loop from the logs.
    ///
    /// Without the fix (evicted=false on every cycle), the poison error
    /// persists forever. With the fix (evicted=true), the loop breaks
    /// after the first reconnect.
    #[tokio::test]
    async fn full_eviction_feedback_loop_scenario() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        // Seed: agent sends "session already loaded" error, it's in per-device buffer
        let error_msg = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Session is already loaded"}}"#.to_string();
        pool.buffer_message_for_device("tok", "dev_a", error_msg.clone());

        // ── Broken behaviour (evicted=false): 5 cycles, poison never cleared ──
        for cycle in 0..5 {
            // Reconnect — drain per-device buffer
            let (_, _, buffered, _, _, _, _) = pool
                .get_or_spawn("tok", "cat", "dev_a")
                .await
                .unwrap();
            assert_eq!(buffered.len(), 1, "broken cycle {}: should replay poison", cycle);

            pool.mark_disconnected("tok");

            // After reconnect, the agent sends the same error (session/load forwarded).
            // Delivery buffer contains this error at disconnect time.
            let delivery = vec![error_msg.clone()];

            // NOT evicted → flush proceeds → poison goes back to per-device buffer
            simulate_disconnect_flush(false, &delivery, &mut pool, "tok", "dev_a");
        }

        // Still poisoned after 5 cycles
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert_eq!(buffered.len(), 1, "poison persists in broken scenario");
        pool.mark_disconnected("tok");

        // ── Fixed behaviour (evicted=true): poison is cleared in one cycle ──

        // Re-seed for the fixed scenario
        pool.buffer_message_for_device("tok", "dev_a", error_msg.clone());

        // First reconnect with fix — drain the poison
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert_eq!(buffered.len(), 1, "fixed: first reconnect drains the poison");
        pool.mark_disconnected("tok");

        // The delivery buffer has the error but we're evicted → skip flush
        let delivery = vec![error_msg.clone()];
        simulate_disconnect_flush(true, &delivery, &mut pool, "tok", "dev_a");

        // Second reconnect — buffer should be empty, loop is broken
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert!(buffered.is_empty(), "fixed: poison loop broken after eviction-aware disconnect");

        pool.shutdown_all().await;
    }

    /// AtomicBool eviction flag behaves correctly with Relaxed ordering
    /// (the same ordering used in bridge.rs).
    #[test]
    fn eviction_flag_atomic_behaviour() {
        let flag = AtomicBool::new(false);
        assert!(!flag.load(Ordering::Relaxed), "initial state should be false");

        flag.store(true, Ordering::Relaxed);
        assert!(flag.load(Ordering::Relaxed), "should be true after store");

        // Cloning via Arc preserves shared state
        let flag = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::clone(&flag);
        flag2.store(true, Ordering::Relaxed);
        assert!(flag.load(Ordering::Relaxed), "Arc-shared flag should reflect write from clone");
    }

    /// Eviction flag + oneshot channel work together: the evict signal
    /// triggers the flag before the connection teardown.
    #[tokio::test]
    async fn eviction_signal_sets_flag_before_teardown() {
        let evicted_flag = Arc::new(AtomicBool::new(false));
        let flag_clone = Arc::clone(&evicted_flag);

        let (evict_tx, evict_rx) = tokio::sync::oneshot::channel::<()>();

        // Simulate Task 2's evict_fut handling
        let task = tokio::spawn(async move {
            let _ = evict_rx.await;
            // This mirrors the fix in bridge.rs: set flag before close
            flag_clone.store(true, Ordering::Relaxed);
        });

        // Send eviction signal (simulates new connection from same device)
        evict_tx.send(()).unwrap();
        task.await.unwrap();

        assert!(
            evicted_flag.load(Ordering::Relaxed),
            "eviction flag must be set after eviction signal"
        );
    }

    /// Multiple delivery buffer messages: ALL are skipped on eviction, not
    /// just the first. Prevents partial flush bugs.
    #[tokio::test]
    async fn eviction_skips_all_delivery_buffer_messages() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        let delivery = vec![
            "msg1".to_string(),
            "msg2".to_string(),
            "msg3".to_string(),
        ];

        let flushed = simulate_disconnect_flush(true, &delivery, &mut pool, "tok", "dev_a");
        assert!(!flushed);

        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert!(buffered.is_empty(), "all 3 messages should be skipped on eviction");

        pool.shutdown_all().await;
    }

    // ── Handshake early-abort tests ───────────────────────────────────────
    //
    // The handshake phase (initialize intercept → session intercept → buffer
    // replay) runs BEFORE Task 2's select! loop where eviction is detected.
    // Without early-abort checks, a doomed connection completes the entire
    // handshake even when already evicted, wasting time and triggering a
    // rapid-reconnect loop.
    //
    // The fix: `check_evicted_during_handshake` calls `try_recv()` on the
    // oneshot eviction channel between handshake steps, aborting early if
    // the signal has already arrived.

    /// Mirrors `check_evicted_during_handshake` from handle_client_connection.
    fn check_evicted(rx: &mut Option<tokio::sync::oneshot::Receiver<()>>) -> bool {
        match rx {
            Some(ref mut r) => r.try_recv().is_ok(),
            None => false,
        }
    }

    /// try_recv on a signalled oneshot correctly detects eviction.
    #[test]
    fn handshake_abort_detects_signalled_eviction() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut opt = Some(rx);

        // Signal sent before check
        tx.send(()).unwrap();
        assert!(check_evicted(&mut opt), "should detect eviction after signal");
    }

    /// try_recv on None receiver (no eviction registered) returns false.
    #[test]
    fn handshake_abort_none_receiver_returns_false() {
        let mut opt: Option<tokio::sync::oneshot::Receiver<()>> = None;
        assert!(!check_evicted(&mut opt), "None receiver should not report eviction");
    }

    /// try_recv returns false when no signal has been sent yet — the
    /// connection is still valid and the handshake should proceed.
    #[test]
    fn handshake_abort_unsignalled_receiver_returns_false() {
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut opt = Some(rx);
        assert!(!check_evicted(&mut opt), "unsignalled receiver should not report eviction");
    }

    /// After the sender is dropped without sending (connection registrar gone),
    /// try_recv returns Err(Closed), not Ok — so we don't false-positive abort.
    #[test]
    fn handshake_abort_dropped_sender_does_not_false_positive() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut opt = Some(rx);

        // Drop sender without sending
        drop(tx);
        assert!(!check_evicted(&mut opt), "dropped sender should not trigger eviction");
    }

    /// Two-checkpoint pattern: eviction arrives between initialize and session
    /// intercept. The first check passes, the second catches it.
    #[tokio::test]
    async fn handshake_abort_detected_between_checkpoints() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut opt = Some(rx);

        // Checkpoint 1: after initialize intercept — not evicted yet
        assert!(!check_evicted(&mut opt), "checkpoint 1 should pass (not evicted)");

        // Between checkpoints: new connection evicts us
        tx.send(()).unwrap();

        // Checkpoint 2: after session intercept — evicted
        assert!(check_evicted(&mut opt), "checkpoint 2 should detect eviction");
    }

    /// Once try_recv() consumes the value, subsequent calls return false
    /// (Err(Empty) on a consumed channel). This verifies the check is
    /// idempotent-safe — aborting at the first checkpoint that detects
    /// eviction, not accidentally re-detecting at later points.
    #[test]
    fn handshake_abort_consumed_value_not_re_detected() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut opt = Some(rx);

        tx.send(()).unwrap();
        assert!(check_evicted(&mut opt), "first check should detect eviction");
        // After try_recv() consumed Ok, the receiver is in a terminal state.
        // Subsequent try_recv() returns Err(Closed), not Ok.
        assert!(!check_evicted(&mut opt), "second check should not re-detect eviction");
    }

    /// End-to-end: eviction during handshake means the connection should NOT
    /// proceed to buffer replay or enter the main loop. We simulate the
    /// decision flow from handle_client_connection.
    #[tokio::test]
    async fn handshake_early_abort_prevents_buffer_replay() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        // Seed per-device buffer with messages that would be replayed
        pool.buffer_message_for_device("tok", "dev_a", "buffered-msg-1".to_string());
        pool.buffer_message_for_device("tok", "dev_a", "buffered-msg-2".to_string());

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut evict_rx = Some(rx);

        // Simulate: eviction arrives during handshake
        tx.send(()).unwrap();

        // Handshake checkpoint detects eviction
        let evicted = check_evicted(&mut evict_rx);
        assert!(evicted, "should detect eviction");

        // On early abort, we mark_disconnected and return — WITHOUT draining
        // the per-device buffer. The buffer stays intact for the NEXT (valid)
        // connection to replay.
        pool.mark_disconnected("tok");

        // Verify: per-device buffer is preserved (not drained by aborted connection)
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert_eq!(buffered.len(), 2, "buffer should be preserved for next valid connection");
        assert_eq!(buffered[0], "buffered-msg-1");
        assert_eq!(buffered[1], "buffered-msg-2");

        pool.shutdown_all().await;
    }

    /// Combined scenario: rapid reconnect with both fixes working together.
    /// 1. Connection A starts handshake
    /// 2. Connection B arrives, evicts A during handshake
    /// 3. A aborts early (Fix 2) — buffer preserved
    /// 4. B completes normally, drains the buffer
    /// 5. B gets evicted by C — delivery buffer NOT flushed (Fix 1)
    /// 6. C connects — clean buffer, no poison loop
    #[tokio::test]
    async fn combined_handshake_abort_and_flush_skip() {
        let mut pool = AgentManager::new(test_config());
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        // Seed buffer
        pool.buffer_message_for_device("tok", "dev_a", "original-msg".to_string());

        // ── Connection A: evicted during handshake ──
        let (tx_a, rx_a) = tokio::sync::oneshot::channel::<()>();
        let mut evict_rx_a = Some(rx_a);

        tx_a.send(()).unwrap(); // B evicts A
        assert!(check_evicted(&mut evict_rx_a), "A should detect eviction");
        // A aborts — does NOT drain buffer, does NOT flush delivery buffer
        pool.mark_disconnected("tok");

        // ── Connection B: completes handshake, drains buffer ──
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert_eq!(buffered.len(), 1, "B should drain the preserved buffer");
        assert_eq!(buffered[0], "original-msg");

        // B processes messages, then gets evicted by C
        pool.mark_disconnected("tok");
        let error_msg = r#"{"error":"session loaded"}"#.to_string();
        let delivery_b = vec![error_msg];

        // Fix 1: delivery buffer NOT flushed because B was evicted
        let flushed = simulate_disconnect_flush(true, &delivery_b, &mut pool, "tok", "dev_a");
        assert!(!flushed, "evicted B should not flush delivery buffer");

        // ── Connection C: clean state ──
        let (_, _, buffered, _, _, _, _) = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert!(buffered.is_empty(), "C should have clean buffer — no poison loop");

        pool.shutdown_all().await;
    }
}

// ── Session "already loaded" recovery tests ───────────────────────────
//
// When the bridge's init/session cache is lost (e.g. the first connection
// was evicted before Task 2 captured the responses), subsequent connections
// forward session/load to the agent.  The agent returns "Session X is
// already loaded" — an error that poisons the per-device buffer.
//
// The fix has two parts:
//   1. `needs_init_capture` is now true when cache is missing, even on reuse
//   2. The "already loaded" error is converted to a synthetic success
//      response and cached, breaking the poison loop.
#[cfg(test)]
mod session_already_loaded_tests {
    use super::*;

    #[test]
    fn extract_session_id_standard_uuid() {
        let msg = "Session f5455d53-2d8e-4761-b3ae-943c16d329e7 is already loaded";
        assert_eq!(
            extract_session_id_from_error_message(msg),
            Some("f5455d53-2d8e-4761-b3ae-943c16d329e7")
        );
    }

    #[test]
    fn extract_session_id_different_uuid() {
        let msg = "Session 00000000-0000-0000-0000-000000000000 is already loaded";
        assert_eq!(
            extract_session_id_from_error_message(msg),
            Some("00000000-0000-0000-0000-000000000000")
        );
    }

    #[test]
    fn extract_session_id_no_match_wrong_prefix() {
        let msg = "Error: Session f5455d53-2d8e is already loaded";
        assert_eq!(extract_session_id_from_error_message(msg), None);
    }

    #[test]
    fn extract_session_id_no_match_wrong_suffix() {
        let msg = "Session f5455d53-2d8e-4761-b3ae-943c16d329e7 was loaded";
        assert_eq!(extract_session_id_from_error_message(msg), None);
    }

    #[test]
    fn extract_session_id_no_match_too_short() {
        let msg = "Session abc is already loaded";
        assert_eq!(extract_session_id_from_error_message(msg), None);
    }

    #[test]
    fn extract_session_id_no_match_empty() {
        assert_eq!(extract_session_id_from_error_message(""), None);
        assert_eq!(extract_session_id_from_error_message("random error"), None);
    }

    /// The synthetic success response has the correct shape for the client
    /// and for the session cache.
    #[test]
    fn synthetic_success_response_shape() {
        let error_line = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Session f5455d53-2d8e-4761-b3ae-943c16d329e7 is already loaded"}}"#;
        let v: serde_json::Value = serde_json::from_str(error_line).unwrap();
        let msg = v["error"]["message"].as_str().unwrap();
        let session_id = extract_session_id_from_error_message(msg).unwrap();
        let request_id = v.get("id").cloned().unwrap();

        let synthetic = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": { "sessionId": session_id }
        });
        let synthetic_str = serde_json::to_string(&synthetic).unwrap();

        // Must be detected as a valid session response
        assert!(is_create_session_response(&synthetic_str));

        // Must have correct session ID
        let parsed: serde_json::Value = serde_json::from_str(&synthetic_str).unwrap();
        assert_eq!(
            parsed["result"]["sessionId"].as_str().unwrap(),
            "f5455d53-2d8e-4761-b3ae-943c16d329e7"
        );
        assert_eq!(parsed["id"], 2);
    }

    /// needs_init_capture should be true when cache is missing on reuse.
    #[test]
    fn needs_init_capture_missing_cache() {
        // Fresh connection: always true
        let was_reused = false;
        let cached_init: Option<String> = None;
        assert!(!was_reused || cached_init.is_none());

        // Reused with cache: false (normal case)
        let was_reused = true;
        let cached_init: Option<String> = Some("cached".to_string());
        assert!(was_reused && cached_init.is_some()); // NOT needs_init
        let needs = !was_reused || cached_init.is_none();
        assert!(!needs);

        // Reused WITHOUT cache: true (the bug case)
        let was_reused = true;
        let cached_init: Option<String> = None;
        let needs = !was_reused || cached_init.is_none();
        assert!(needs, "reused + missing cache should trigger capture");
    }

    /// End-to-end: "already loaded" error should NOT poison the per-device
    /// buffer when the bridge converts it to a success.
    #[tokio::test]
    async fn already_loaded_error_converted_breaks_poison_loop() {
        use crate::agent_manager::{AgentManager, AgentManagerConfig};

        let config = AgentManagerConfig {
            idle_timeout: Duration::from_secs(2),
            buffer_messages: true,
            max_buffer_size: 100,
            ..AgentManagerConfig::default()
        };
        let mut pool = AgentManager::new(config);
        let _ = pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        pool.mark_disconnected("tok");

        // Simulate: the error arrives from the agent in Task 2
        let error_line = r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"Session f5455d53-2d8e-4761-b3ae-943c16d329e7 is already loaded"}}"#;
        let v: serde_json::Value = serde_json::from_str(error_line).unwrap();
        let msg = v["error"]["message"].as_str().unwrap();

        // Bridge detects "already loaded" and synthesizes success
        let session_id = extract_session_id_from_error_message(msg).unwrap();
        let request_id = v.get("id").cloned().unwrap();
        let synthetic = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": { "sessionId": session_id }
        });
        let synthetic_str = serde_json::to_string(&synthetic).unwrap();

        // Cache the synthetic response
        pool.cache_session_response("tok", synthetic_str.clone());

        // The synthetic success (not the error) goes into the delivery buffer
        // and gets flushed on normal disconnect
        pool.buffer_message_for_device("tok", "dev_a", synthetic_str);

        // On next reconnect, the buffer has a SUCCESS, not a poison error
        let (_, _, buffered, _, _, cached_session, _) =
            pool.get_or_spawn("tok", "cat", "dev_a").await.unwrap();
        assert_eq!(buffered.len(), 1);
        let replayed: serde_json::Value = serde_json::from_str(&buffered[0]).unwrap();
        assert!(replayed.get("result").is_some(), "should be a success, not error");
        assert!(replayed.get("error").is_none(), "should not contain error");

        // Cache is populated for future reconnects
        assert!(cached_session.is_some(), "session should be cached");

        pool.shutdown_all().await;
    }
}

// Tests for the session-aware buffer replay logic introduced to fix the
// "infinite defer" bug: buffer messages from session A were permanently
// trapped when the client repeatedly loaded session B (different thread).
// The fix parses each buffered message's params.sessionId and replays
// messages matching the REQUESTED session, deferring only mismatches.
#[cfg(test)]
mod session_aware_buffer_replay_tests {
    /// Helper that mirrors the buffer-splitting logic in handle_client_connection.
    /// Returns (to_replay, to_defer).
    fn split_buffer_by_session(
        buffered: Vec<String>,
        requested_sid: Option<&str>,
    ) -> (Vec<String>, Vec<String>) {
        let requested_sid = requested_sid.map(String::from);
        let mut to_replay = Vec::new();
        let mut to_defer = Vec::new();

        for msg in buffered.into_iter() {
            let msg_sid = serde_json::from_str::<serde_json::Value>(&msg).ok()
                .and_then(|v| v.pointer("/params/sessionId").and_then(|s| s.as_str()).map(String::from));

            match (&requested_sid, &msg_sid) {
                (Some(req), Some(mid)) if req == mid => to_replay.push(msg),
                (_, None) => to_replay.push(msg),
                _ => to_defer.push(msg),
            }
        }

        (to_replay, to_defer)
    }

    #[test]
    fn matching_session_messages_are_replayed() {
        let buf = vec![
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"aaa","update":{}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"aaa","update":{}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("aaa"));
        assert_eq!(replay.len(), 2);
        assert_eq!(defer.len(), 0);
    }

    #[test]
    fn non_matching_session_messages_are_deferred() {
        let buf = vec![
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"bbb","update":{}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("aaa"));
        assert_eq!(replay.len(), 0);
        assert_eq!(defer.len(), 1);
    }

    #[test]
    fn messages_without_session_id_are_always_replayed() {
        // Responses (have "id", no "params.sessionId") should always be replayed
        let buf = vec![
            r#"{"jsonrpc":"2.0","id":5,"result":{"ok":true}}"#.into(),
            r#"{"jsonrpc":"2.0","id":6,"error":{"code":-32602,"message":"oops"}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("aaa"));
        assert_eq!(replay.len(), 2);
        assert_eq!(defer.len(), 0);
    }

    #[test]
    fn mixed_buffer_is_split_correctly() {
        let buf = vec![
            // Session A message → should replay (matches requested)
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello"}}}}"#.into(),
            // Session B message → should defer
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-B","update":{"sessionUpdate":"end_turn"}}}"#.into(),
            // Response (no session) → should replay
            r#"{"jsonrpc":"2.0","id":10,"result":{"sessionId":"sess-A"}}"#.into(),
            // Another session A message → should replay
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"end_turn"}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("sess-A"));
        assert_eq!(replay.len(), 3, "2 session-A notifications + 1 response");
        assert_eq!(defer.len(), 1, "1 session-B notification");
        // Verify the deferred message is from session B
        assert!(defer[0].contains("sess-B"));
    }

    #[test]
    fn no_requested_session_replays_all_without_session_id() {
        // session/new has no sessionId in params → requested_sid is None
        let buf = vec![
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"old","update":{}}}"#.into(),
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, None);
        // Messages with sessionId are deferred (None != Some("old"))
        // Messages without sessionId are replayed
        assert_eq!(replay.len(), 1, "only the response (no sessionId) replayed");
        assert_eq!(defer.len(), 1, "notification with sessionId deferred");
    }

    #[test]
    fn empty_buffer_produces_empty_results() {
        let (replay, defer) = split_buffer_by_session(vec![], Some("aaa"));
        assert!(replay.is_empty());
        assert!(defer.is_empty());
    }

    #[test]
    fn malformed_json_messages_are_replayed() {
        // If a message can't be parsed as JSON, it has no sessionId → replayed
        let buf = vec!["not-valid-json".into()];
        let (replay, defer) = split_buffer_by_session(buf, Some("aaa"));
        assert_eq!(replay.len(), 1);
        assert_eq!(defer.len(), 0);
    }

    #[test]
    fn uuid_session_ids_matched_correctly() {
        let sid = "f5455d53-2d8e-4761-b3ae-943c16d329e7";
        let buf = vec![
            format!(r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"{}","update":{{}}}}}}"#, sid),
            format!(r#"{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"other-uuid-1234","update":{{}}}}}}"#),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some(sid));
        assert_eq!(replay.len(), 1);
        assert_eq!(defer.len(), 1);
    }

    #[test]
    fn deferred_messages_preserve_order() {
        let buf = vec![
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{"n":1}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{"n":2}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{"n":3}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("target"));
        assert_eq!(replay.len(), 0);
        assert_eq!(defer.len(), 3);
        assert!(defer[0].contains("\"n\":1"));
        assert!(defer[1].contains("\"n\":2"));
        assert!(defer[2].contains("\"n\":3"));
    }

    #[test]
    fn replayed_messages_preserve_order() {
        let buf = vec![
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"target","update":{"n":1}}}"#.into(),
            r#"{"jsonrpc":"2.0","id":99,"result":{}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"target","update":{"n":2}}}"#.into(),
        ];
        let (replay, _) = split_buffer_by_session(buf, Some("target"));
        assert_eq!(replay.len(), 3);
        assert!(replay[0].contains("\"n\":1"));
        assert!(replay[1].contains("\"id\":99"));
        assert!(replay[2].contains("\"n\":2"));
    }

    // --- Regression: bufferReplayComplete count must reflect only replayed messages ---
    //
    // The bridge sends `bridge/bufferReplayComplete` with a `count` field. iOS uses
    // this count to decide whether the cold-start buffer should be saved. If `count`
    // includes deferred messages, iOS misinterprets a 0-replay as having content.

    #[test]
    fn replay_count_excludes_deferred_messages() {
        // 5 messages in buffer: 2 match session A, 3 from session B.
        // replay_count (to_replay.len()) must be 2, not 5.
        let buf = vec![
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"n":1}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-B","update":{"n":2}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-B","update":{"n":3}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"n":4}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-B","update":{"n":5}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("sess-A"));
        // This is the value that goes into bufferReplayComplete.count
        assert_eq!(replay.len(), 2, "replay_count must only include messages matching the requested session");
        assert_eq!(defer.len(), 3, "deferred count must be the remainder");
    }

    #[test]
    fn replay_count_zero_when_all_deferred() {
        // All messages from a different session → replay_count = 0.
        // iOS receives count=0 and knows no new content was replayed.
        let buf = vec![
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("target"));
        assert_eq!(replay.len(), 0, "replay_count must be 0 when no messages match");
        assert_eq!(defer.len(), 2);
    }

    #[test]
    fn replay_count_includes_no_session_id_messages() {
        // Messages without sessionId (responses) are always replayed and must be
        // counted in replay_count.
        let buf = vec![
            r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other","update":{}}}"#.into(),
            r#"{"jsonrpc":"2.0","id":2,"result":{}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("target"));
        assert_eq!(replay.len(), 2, "responses (no sessionId) must be counted in replay_count");
        assert_eq!(defer.len(), 1);
    }

    #[test]
    fn timer_response_scenario_replays_correctly() {
        // End-to-end scenario: user asks AI to send message in 30 seconds, closes app.
        // Bridge buffers the agent's response chunks. On reconnect, the client requests
        // the same session (session-A). All buffered messages are from session-A.
        // Everything must be replayed, nothing deferred.
        let buf = vec![
            // agent_message_chunk with the timer response text
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello! "}}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"This is your 30-second reminder."}}}}"#.into(),
            // tool_result for the timer
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"tool_result","toolUseId":"timer-1"}}}"#.into(),
            // end_turn
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"end_turn"}}}"#.into(),
            // session/prompt response
            r#"{"jsonrpc":"2.0","id":42,"result":{"sessionId":"sess-A"}}"#.into(),
            // Another agent_message_chunk after end_turn
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done!"}}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("sess-A"));
        assert_eq!(replay.len(), 6, "All messages from the same session must be replayed");
        assert_eq!(defer.len(), 0, "No messages should be deferred for same-session reconnect");
    }

    #[test]
    fn multi_session_buffer_with_timer_response() {
        // Scenario: buffer has messages from two sessions. Session B has the timer
        // response. Client reconnects requesting session B. Session A messages deferred.
        let buf = vec![
            // Old session A messages (from before thread switch)
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-A","update":{"sessionUpdate":"end_turn"}}}"#.into(),
            // Session B timer response
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-B","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hello from timer!"}}}}"#.into(),
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-B","update":{"sessionUpdate":"end_turn"}}}"#.into(),
        ];
        let (replay, defer) = split_buffer_by_session(buf, Some("sess-B"));
        assert_eq!(replay.len(), 2, "Session B messages (timer response) must be replayed");
        assert_eq!(defer.len(), 1, "Session A message must be deferred");
        assert!(defer[0].contains("sess-A"));
        assert!(replay[0].contains("Hello from timer!"));
    }
}

#[cfg(test)]
mod inject_mcp_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn injects_mcp_into_session_new_with_empty_servers() {
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}"#;
        let result = inject_aptove_mcp(msg, Path::new("/home/user/.aptove"));
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        let servers = v.pointer("/params/mcpServers").unwrap().as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "aptove-diagnostics");
        assert_eq!(servers[0]["type"], "stdio");
        // command is the current exe path (or "aptove" fallback)
        assert!(servers[0]["command"].as_str().unwrap().len() > 0);
        assert_eq!(servers[0]["args"][0], "mcp");
        assert_eq!(servers[0]["args"][1], "--config-dir");
        assert_eq!(servers[0]["args"][2], "/home/user/.aptove");
        assert_eq!(servers[0]["env"], serde_json::json!([]));
    }

    #[test]
    fn preserves_existing_mcp_servers() {
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[{"type":"stdio","name":"existing","command":"foo","args":[],"env":[]}]}}"#;
        let result = inject_aptove_mcp(msg, Path::new("/cfg"));
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        let servers = v.pointer("/params/mcpServers").unwrap().as_array().unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0]["name"], "existing");
        assert_eq!(servers[1]["name"], "aptove-diagnostics");
    }

    #[test]
    fn creates_mcp_servers_array_if_missing() {
        let msg = r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp"}}"#;
        let result = inject_aptove_mcp(msg, Path::new("/cfg"));
        let v: serde_json::Value = serde_json::from_str(&result).unwrap();
        let servers = v.pointer("/params/mcpServers").unwrap().as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["name"], "aptove-diagnostics");
    }

    #[test]
    fn returns_original_on_invalid_json() {
        let msg = "not json";
        let result = inject_aptove_mcp(msg, Path::new("/cfg"));
        assert_eq!(result, "not json");
    }
}
