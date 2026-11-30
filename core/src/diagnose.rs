//! Standalone diagnostic session — spawns a temporary AI agent, embeds
//! config/log data directly in the prompt, and collects the AI's analysis.
//!
//! Used by the TUI `/debug` → "Run Diagnostics" action. Independent of the
//! bridge's agent pool so it doesn't interfere with active sessions.
//!
//! Data is collected in Rust (via `mcp::gather_diagnostic_data`) and embedded
//! directly in the prompt, so no MCP tool calls are needed during the session.
//! This avoids permission prompts and host-policy blocks that affect MCP.

use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tracing::{debug, warn};

const DIAGNOSE_PROMPT_PREFIX: &str = "\
You are running a diagnostic check on the Aptove bridge. The data below was collected \
directly from the bridge's config and log files. Analyze it and provide a report.

Based on the data, provide a clear diagnostic report:
- Overall health status (OK / Warning / Error)
- Any errors or warnings found in the logs
- Configuration issues (missing fields, misconfigurations)
- Push relay status
- Transport status
- Recommended actions to fix any issues found

Be concise and actionable. Format for a terminal display (plain text, no markdown formatting).

--- BRIDGE DATA ---
";

/// Run a full diagnostic session: spawn agent, send diagnostic prompt with
/// embedded bridge data, and collect the AI's analysis.
///
/// Bridge data (config, logs, tasks) is gathered in Rust first and embedded
/// directly in the prompt text. This avoids any need for MCP tool calls during
/// the session, which sidesteps permission prompts and host-policy restrictions.
pub async fn run_diagnose_session(
    agent_command: String,
    config_dir: PathBuf,
) -> Result<String, String> {
    let parts = shlex::split(&agent_command)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("Failed to parse agent command: {}", agent_command))?;
    if parts.is_empty() {
        return Err("Empty agent command".into());
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    // Gather bridge data before spawning the agent so we can embed it in the prompt.
    debug!("Diagnose: gathering bridge data from {}", config_dir.display());
    let bridge_data = crate::mcp::gather_diagnostic_data(&config_dir);
    let full_prompt = format!("{}{}", DIAGNOSE_PROMPT_PREFIX, bridge_data);
    debug!("Diagnose: prompt length = {} bytes", full_prompt.len());

    debug!("Diagnose: spawning agent: {} {:?}", parts[0], &parts[1..]);

    let mut child = Command::new(&parts[0])
        .args(&parts[1..])
        .current_dir(&cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Failed to spawn agent: {}", e))?;

    let stdin = child.stdin.take().ok_or("Failed to open agent stdin")?;
    let stdout = child.stdout.take().ok_or("Failed to open agent stdout")?;

    let mut writer = stdin;
    let mut reader = BufReader::new(stdout).lines();

    // Step 1: initialize handshake
    let init_req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "__diagnose_init",
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "aptove-diagnose", "version": crate::VERSION }
        }
    });
    send_msg(&mut writer, &init_req).await?;

    let _init_resp = wait_for_response(&mut reader, "__diagnose_init", 15)
        .await
        .map_err(|e| format!("Agent did not respond to initialize: {}", e))?;
    debug!("Diagnose: agent initialized");

    send_msg(
        &mut writer,
        &serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
    )
    .await?;

    // Step 2: session/new — no MCP servers needed; data is in the prompt
    let session_new = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "__diagnose_session",
        "method": "session/new",
        "params": {
            "cwd": cwd.to_string_lossy(),
            "mcpServers": []
        }
    });
    send_msg(&mut writer, &session_new).await?;

    // Wait for session/new response
    let mut session_id: Option<String> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let line = match tokio::time::timeout_at(deadline, reader.next_line()).await {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => return Err("Agent closed stdout while waiting for session".into()),
            Ok(Err(e)) => return Err(format!("Read error: {}", e)),
            Err(_) => return Err("Timeout waiting for session/new response".into()),
        };

        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
            if let Some(sid) = v.pointer("/params/sessionId").and_then(|s| s.as_str()) {
                session_id = Some(sid.to_string());
            }
            if v.get("id").and_then(|id| id.as_str()) == Some("__diagnose_session") {
                if session_id.is_none() {
                    session_id = v
                        .pointer("/result/sessionId")
                        .and_then(|s| s.as_str())
                        .map(String::from);
                }
                break;
            }
        }
    }

    let session_id = session_id.ok_or("Agent did not return a sessionId")?;
    debug!("Diagnose: session created: {}", session_id);

    // Step 3: Send the diagnostic prompt with embedded bridge data
    let prompt_msg = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "__diagnose_prompt",
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": full_prompt }]
        }
    });
    send_msg(&mut writer, &prompt_msg).await?;

    // Step 4: Collect AI response text.
    // The agent streams session/update notifications with text chunks, then
    // sends a final session/prompt response (with stopReason) when done.
    // Idle timeout: 60s without any output → give up.
    let mut collected_text = String::new();
    let idle_timeout = std::time::Duration::from_secs(60);

    loop {
        let line = match tokio::time::timeout(idle_timeout, reader.next_line()).await {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => {
                warn!("Diagnose: read error: {}", e);
                break;
            }
            Err(_) => {
                if collected_text.is_empty() {
                    return Err("Timeout: AI did not respond within 60 seconds".into());
                }
                break;
            }
        };

        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
            let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");

            if method == "session/update" {
                let before = collected_text.len();
                extract_text_from_update(&v, &mut collected_text);
                if collected_text.len() > before {
                    debug!("Diagnose: collected {} bytes of text so far", collected_text.len());
                }
            } else if !method.is_empty() {
                debug!("Diagnose: received {}", method);
            }

            if v.get("id").and_then(|id| id.as_str()) == Some("__diagnose_prompt") {
                debug!("Diagnose: prompt response received (collected {} bytes)", collected_text.len());
                break;
            }
        }
    }

    let _ = child.kill().await;
    debug!("Diagnose: agent process terminated");

    if collected_text.trim().is_empty() {
        Err("AI agent did not produce any diagnostic output.".into())
    } else {
        Ok(collected_text)
    }
}

async fn send_msg(
    writer: &mut tokio::process::ChildStdin,
    msg: &serde_json::Value,
) -> Result<(), String> {
    let s = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    writer.write_all(s.as_bytes()).await.map_err(|e| format!("Write failed: {}", e))?;
    writer.write_all(b"\n").await.map_err(|e| format!("Write newline failed: {}", e))?;
    writer.flush().await.map_err(|e| format!("Flush failed: {}", e))?;
    Ok(())
}

async fn wait_for_response(
    reader: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    expected_id: &str,
    timeout_secs: u64,
) -> Result<serde_json::Value, String> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        let line = match tokio::time::timeout_at(deadline, reader.next_line()).await {
            Ok(Ok(Some(line))) => line,
            Ok(Ok(None)) => return Err("Agent closed stdout".into()),
            Ok(Err(e)) => return Err(format!("Read error: {}", e)),
            Err(_) => return Err(format!("Timeout after {}s", timeout_secs)),
        };

        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
            if v.get("id").and_then(|id| id.as_str()) == Some(expected_id) {
                return Ok(v);
            }
            // Skip notifications and other messages
        }
    }
}

/// Extract plain text content from a session/update notification.
///
/// ACP agents send streaming text as:
/// ```json
/// { "params": { "update": {
///     "sessionUpdate": "agent_message_chunk",
///     "content": { "type": "text", "text": "chunk" },
///     "messageId": "..."
/// }}}
/// ```
fn extract_text_from_update(v: &serde_json::Value, out: &mut String) {
    let update = match v.get("params").and_then(|p| p.get("update")) {
        Some(u) => u,
        None => return,
    };

    let session_update = update.get("sessionUpdate").and_then(|s| s.as_str()).unwrap_or("");

    if session_update == "agent_message_chunk" {
        // ACP format: text lives in update.content.text
        if let Some(content) = update.get("content") {
            let content_type = content.get("type").and_then(|t| t.as_str()).unwrap_or("");
            if content_type == "text" {
                if let Some(text) = content.get("text").and_then(|t| t.as_str()) {
                    out.push_str(text);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ── extract_text_from_update ─────────────────────────────────────────

    #[test]
    fn extracts_text_from_agent_message_chunk() {
        let v = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "abc",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Hello world" },
                    "messageId": "m1"
                }
            }
        });
        let mut out = String::new();
        extract_text_from_update(&v, &mut out);
        assert_eq!(out, "Hello world");
    }

    #[test]
    fn accumulates_multiple_chunks() {
        let chunk = |text: &str| json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "abc",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text },
                    "messageId": "m1"
                }
            }
        });
        let mut out = String::new();
        extract_text_from_update(&chunk("Hello"), &mut out);
        extract_text_from_update(&chunk(" world"), &mut out);
        assert_eq!(out, "Hello world");
    }

    #[test]
    fn ignores_usage_update() {
        let v = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "abc",
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 1000,
                    "size": 200000
                }
            }
        });
        let mut out = String::new();
        extract_text_from_update(&v, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn ignores_non_text_content_type() {
        let v = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "abc",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "image", "url": "http://example.com/img.png" },
                    "messageId": "m1"
                }
            }
        });
        let mut out = String::new();
        extract_text_from_update(&v, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn ignores_missing_params() {
        let v = json!({ "jsonrpc": "2.0", "method": "session/update" });
        let mut out = String::new();
        extract_text_from_update(&v, &mut out);
        assert!(out.is_empty());
    }

    // ── run_diagnose_session integration tests ───────────────────────────

    #[test]
    fn rejects_empty_agent_command() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_diagnose_session(
            "".to_string(),
            PathBuf::from("/tmp"),
        ));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to parse agent command"));
    }

    #[test]
    fn rejects_unparseable_agent_command() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        // Unterminated quote — shlex::split returns None
        let result = rt.block_on(run_diagnose_session(
            "agent 'unterminated".to_string(),
            PathBuf::from("/tmp"),
        ));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to parse agent command"));
    }

    #[test]
    fn rejects_nonexistent_agent_binary() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(run_diagnose_session(
            "/no/such/binary__xyz".to_string(),
            PathBuf::from("/tmp"),
        ));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Failed to spawn agent"));
    }

    /// Spawn a mock agent (bash script via stdin) that echoes the full
    /// ACP handshake + a diagnostic text response, then verify we collect it.
    #[tokio::test]
    async fn collects_text_from_mock_agent() {
        // The mock agent script:
        // 1. Reads initialize → responds
        // 2. Reads notifications/initialized → ignores (no id)
        // 3. Reads session/new → responds with sessionId
        // 4. Reads session/prompt → sends session/update chunks + prompt response
        let script = r#"
import sys, json
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method", "")
    if method == "initialize":
        resp = {"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"mock","version":"0.1"}}}
        print(json.dumps(resp), flush=True)
    elif method == "notifications/initialized":
        pass
    elif method == "session/new":
        # send a session/update first (like real agents do)
        upd = {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test-session-123","update":{"sessionUpdate":"usage_update","used":100,"size":200000}}}
        print(json.dumps(upd), flush=True)
        resp = {"jsonrpc":"2.0","id":mid,"result":{"sessionId":"test-session-123"}}
        print(json.dumps(resp), flush=True)
    elif method == "session/prompt":
        # stream two text chunks
        for chunk_text in ["Diagnostic ", "Report: OK"]:
            upd = {"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"test-session-123","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":chunk_text},"messageId":"msg1"}}}
            print(json.dumps(upd), flush=True)
        resp = {"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}
        print(json.dumps(resp), flush=True)
    else:
        pass
"#;
        let result = run_diagnose_session(
            format!("python3 -c {}", shlex::try_quote(script).unwrap()),
            PathBuf::from("/tmp"),
        )
        .await;
        assert!(result.is_ok(), "Expected Ok, got: {:?}", result);
        assert_eq!(result.unwrap(), "Diagnostic Report: OK");
    }

    /// Agent that closes stdout without sending text → should return an error.
    #[tokio::test]
    async fn returns_error_when_agent_produces_no_text() {
        let script = r#"
import sys, json
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    mid = msg.get("id")
    method = msg.get("method", "")
    if method == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"mock","version":"0.1"}}}), flush=True)
    elif method == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"s1"}}), flush=True)
    elif method == "session/prompt":
        # Send prompt response with no text chunks
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}), flush=True)
    else:
        pass
"#;
        let result = run_diagnose_session(
            format!("python3 -c {}", shlex::try_quote(script).unwrap()),
            PathBuf::from("/tmp"),
        )
        .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("did not produce any diagnostic output"));
    }
}
