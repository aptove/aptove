# Aptove Development Guidelines

## OSS / Enterprise Architecture

The repo is a Cargo workspace split into two crates:

| Crate | Path | Role |
|-------|------|------|
| `aptove-core` | `core/` | Shared library — consumed by both the OSS binary and `bridge-ent`. |
| `aptove` | `cli/` | OSS binary — depends on `aptove-core`, registers OSS-only plugins. |

`bridge-ent` (separate private repo) is a third binary crate that also depends on `aptove-core` and adds enterprise-only features on top. **`aptove-core` is the shared foundation for both.**

---

## CRITICAL: Changes to `core/` May Break `bridge-ent`

Because `bridge-ent` depends on `aptove-core` as a library, any change to `core/` is effectively a change to a public API consumed by an external crate. **Before making any of the following changes to `core/`, stop and ask the developer for approval:**

- Removing or narrowing `pub` visibility on any type, function, trait, or field
- Changing the signature of a `pub trait` or `pub struct` in a breaking way (adding a required method, removing a field, changing a type)
- Adding a new required method to a trait that `bridge-ent` likely implements (e.g. `TransportPlugin`)
- Adding a new dependency to `core/Cargo.toml` that could conflict with `bridge-ent`'s dependency tree
- Removing or restricting an extension point (a plugin registry, a trait, a callback hook) that `bridge-ent` relies on
- Moving OSS-specific logic into `core/` where it would leak into `bridge-ent`
- Hardcoding behavior in `core/` that was previously delegated to plugins or registered at runtime

**When in doubt, flag it.** Say: "This change to `core/` may affect `bridge-ent` — please confirm before I proceed."

---

## General Rules for `core/`

1. **No enterprise-specific code.** `core/` must compile cleanly with zero knowledge of what `bridge-ent` adds. Any feature that only enterprise builds need belongs in `bridge-ent`.

2. **No hardcoded feature names or assumptions about what is registered.** Logic in `core/` must work generically regardless of which plugins, hooks, or extensions are registered at runtime.

3. **Extension points must remain open.** If `core/` exposes a registry, trait, or callback, do not remove it or make it harder to implement without first confirming with the developer.

4. **Prefer default trait methods over required ones.** When adding a method to a trait in `core/`, give it a default implementation so existing implementors in `bridge-ent` are not broken.

---

## Plugin/Extension Pattern (Transport System as Example)

The transport system illustrates the general pattern used throughout `aptove-core` for extensibility:

- `core/src/transport.rs` defines a `TransportPlugin` trait and a global registry (`OnceLock`)
- `cli/src/main.rs` calls `transport::init(oss_transports())` at startup
- `bridge-ent` calls `transport::init(ent_transports())` with its own set of plugins

This same pattern should be followed for any future extension point: define the trait and registry in `core/`, register implementations in the binary (`cli/` or `bridge-ent`).

### TransportPlugin trait (reference)

```rust
pub trait TransportPlugin: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn is_configured(&self, config: &CommonConfig) -> bool;
    fn build(&self, cfg, common, config_dir, advertise_addr, cwd) -> Result<TransportHandle>;
    fn wizard_fields(&self) -> Option<Vec<WizardField>> { None }  // default = self-configuring
    fn run_setup(&self, fields) -> Future<Result<TransportConfig>> // only needed if wizard_fields is Some
}
```

---

## Bridge Protocol Layer (`bridge/*` namespace)

Every ACP session is wrapped by a bridge-specific protocol layer that operates in the `bridge/*` JSON-RPC namespace. These messages are handled entirely by Aptove Router — they are never forwarded to the underlying agent process.

**Aptove Router must not interfere with ACP protocol messages.** ACP messages (`initialize`, `session/*`, `notifications/*`, `session/prompt`, etc.) must be passed through unchanged. Aptove Router must never modify, suppress, synthesize, or intercept ACP messages except for the explicitly sanctioned extension points documented in `docs/aptove/advanced/`. Before adding any new behavior that touches ACP messages, add a page there and get it reviewed.

### Sanctioned extension points (do not remove without review)

Each item below has a dedicated page in `docs/aptove/advanced/`:

| Behaviour | ACP method(s) touched | Doc page |
|-----------|-----------------------|----------|
| Initialize intercept on reconnect | `initialize` | session-resumption |
| Session request intercept on reconnect | `session/new`, `session/load`, `session/resume` | session-resumption |
| ~~Synthetic `session/load` error on fresh agents~~ (removed) | `session/load` | session-load-error |
| Memory injection into first `session/prompt` | `session/prompt` | memory-injection |
| Silent memory-consolidation `session/prompt` | `session/prompt` (synthesized) | memory-consolidation |
| Memory-update response suppression | Agent responses to `__memory_update_*` ID | memory-consolidation |
| `available_commands_update` injection | `session/update` (synthesized) | commands-injection |
| Response buffering and replay | Any agent message | sessions |
| Scheduled task execution | `session/new`, `session/prompt` (synthesized) | scheduled-task-execution |
| Compact-memory task response suppression | Agent responses to `__task_memory_compact_*` ID | scheduled-task-execution |
| MCP diagnostics server injection | `session/new` (params.mcpServers modified) | mcp-diagnostics |

### `bridge/*` messages (never forwarded to agent)

| Direction | Method | Purpose |
|-----------|--------|---------|
| bridge → client | `bridge/identify` | First message; announces `bridgeAgentId` and `cwd` for identity verification |
| bridge → client | `bridge/requestPushToken` | Ask client to send its push token (only when push relay configured) |
| bridge → client | `bridge/bufferReplayComplete` | Signal end of buffered message replay after reconnect |
| bridge → client | `bridge/memoryLimitReached` | Notify client that `MEMORY.md` is full |
| bridge → client | `bridge/remoteUserMessage` | Broadcast prompt content to other connected devices (multi-device sync) |
| client → bridge | `bridge/registerPushToken` | Register device for push notifications |
| client → bridge | `bridge/unregisterPushToken` | Deregister device |
| client → bridge | `bridge/appendMemory` | Append a note to `MEMORY.md` |
| client → bridge | `bridge/files/list` | List directory entries within the working directory; params: `{ path }` |
| client → bridge | `bridge/files/content` | Fetch file contents (text or base64); params: `{ path }` |
| client → bridge | `bridge/createTask` | Create a scheduled task; params: `{ name, prompt, schedule }` |
| client → bridge | `bridge/listTasks` | List all scheduled tasks |
| client → bridge | `bridge/updateTask` | Update a task; params: `{ id, name?, prompt?, schedule?, enabled? }` |
| client → bridge | `bridge/deleteTask` | Delete a task; params: `{ id }` |
| bridge → client | `bridge/taskExecuted` | Notify that a scheduled task fired; params: `{ taskId, taskName, sessionId }` |
| bridge → client | `bridge/files/listResponse` | Directory listing result; params: `{ path, entries[] }` or `{ path, error }` |
| bridge → client | `bridge/files/contentResponse` | File content result; params: `{ path, mimeType, encoding, data }` or `{ path, error }` |
| bridge → client | `bridge/agentError` | Notify that the AI agent process failed to start; params: `{ bridgeAgentId, error, code }` — sent before closing the connection so the client can create the agent entity with an AI-offline indicator |
| client → bridge | `bridge/ping` | Lightweight health check; bridge responds with `bridge/pong` and holds the connection open without spawning an agent (no pool slot consumed) |
| bridge → client | `bridge/pong` | Response to `bridge/ping` |
| client → bridge | `bridge/setAgentCommand` | Update the AI agent command; params: `{ command }` — bridge persists to `common.toml`, kills all running agents, and lets iOS reconnect with a fresh agent |

---

## TUI Guidelines

### Dark Background Requirement

Every popup and wizard screen **must** render a full-screen dark background (`Color::Black`) before drawing any popup widget. This is implemented in `app.rs`'s draw loop by rendering a `Block::default().style(Style::default().bg(Color::Black))` over `frame.area()` before calling `render_wizard` or `render_popup`.

Do **not** rely solely on the popup widget's own `bg(Color::Black)` style — that only covers the popup rectangle, leaving the log panel visible through the surrounding area.

### Escape Requirement

Every screen (wizard step, popup) **must** have an Escape option:

- Popups: `Esc` closes the popup and returns to the running screen.
- Wizard opened from a running Aptove Router (`/config`, `/reconnect`): `Esc` cancels the wizard and returns to the running screen. This requires `WizardState::cancelable = true`.
- First-run wizard (no config): `Esc` on `AgentSelect` / `TransportPick` is a no-op (the user must configure before Aptove Router can start).
- Wizard sub-steps (`AgentCustomInput`): `Esc` goes back one step (to `AgentSelect`).
- `PushSetup`: `Esc` skips push setup and advances the wizard.
- Enterprise wizard steps: `Esc` goes back to `TransportPick`.

The hint text shown at the bottom of each wizard panel must include `Esc cancel` (cancelable mode) or the appropriate action label so users can discover the shortcut.

### First-Run and Missing-Config Wizard

Every time Aptove Router starts, `WizardState::compute()` checks `CommonConfig` for missing or incomplete configuration and runs the relevant setup screen **before** launching Aptove Router. The checks in order are:

1. `agent_command` missing → `AgentSelect` screen
2. 0 enabled transports → `TransportPick` screen (user must choose a transport)
3. 2+ enabled transports → `TransportPick` screen (user must choose which to run)
4. Enterprise transport enabled but missing required config → transport's own wizard step (driven by `wizard_fields()` in `bridge-ent`)
5. `push_relay` absent → push config popup shown after bridge starts

**`CommonConfig::default()` must NOT pre-enable any transport.** The transport map starts empty so that a brand-new installation always shows the transport picker. Existing configs loaded from `common.toml` are unaffected.

After any wizard completion (`finish_wizard()`), the QR pairing popup is opened automatically as soon as Aptove Router reports `PairingUrlReady`. This lets the user pair their mobile client immediately without typing `/qr`.

---

## Timing Anti-Patterns

### `sleep` is fine for pacing — wrong for synchronization

`sleep` is acceptable for pacing (backoff, rate limiting, debounce). It is a code smell when used for synchronization or sequencing: it is non-deterministic (too short under load, wasteful when idle) and hides the real bug rather than fixing it.

**Wrong:**
```rust
// ❌ Hoping the connection is ready after some delay
tokio::time::sleep(Duration::from_millis(500)).await;
send_message(&client, msg).await?;

// ❌ Hoping a spawned task has started
tokio::time::sleep(Duration::from_millis(100)).await;
assert!(something_the_task_should_have_done());
```

**Right — await the actual condition using a channel, watch, or select:**
```rust
// ✅ Await the connect/handshake itself
let stream = TcpStream::connect(addr).await?;
send_message(&stream, msg).await?;

// ✅ Do setup before spawning; else use a oneshot ready signal
let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
tokio::spawn(async move { /* bind, init… */ ready_tx.send(()).ok(); });
ready_rx.await.ok();
```

| Anti-pattern | Proper mechanism |
|---|---|
| `sleep` before sending on a fresh connection | Await the connect/handshake itself; `watch` channel for connection state |
| `sleep` to wait for a spawned task to start | Do setup (e.g. bind) before spawning; else `oneshot` ready signal |
| Fixed `sleep` in a retry loop | `tokio::time::sleep` with exponential backoff + jitter + cap (`backon`, `tokio-retry`) |
| `sleep` to avoid a race condition | `oneshot` / channel for ordering; `Mutex` for exclusive access |
| `sleep` in tests to wait for side effects | Await the effect via a channel; `tokio::time::pause()`; poll with `timeout` as last resort |
| `std::thread::sleep` in async code | `tokio::time::sleep`, or `spawn_blocking` |

---

## Testing

### CRITICAL: Modifying Existing Tests Requires User Confirmation

**Before editing or deleting any existing test** — even in auto-approve / bypass-permissions mode — you MUST stop and ask the user for explicit confirmation. This applies to:

- Changing assertions in an existing test function
- Removing or disabling (`#[ignore]`) existing test cases
- Altering test setup/teardown in a way that changes what is covered
- Weakening a test to make it pass (loosening assertions, reducing scope)

Adding brand-new `#[test]` functions or new test files for new features does NOT require confirmation.

---

When adding a new feature or changing existing behaviour, you **must**:

1. **Add new tests** covering the happy path and key error cases of the changed logic.
2. **Update any existing tests** that break due to the change — do not just delete them.
3. **Do not skip tests** with `#[ignore]` without a comment explaining why.

Tests live either inline as `#[cfg(test)]` blocks in the source file, or in `core/tests/` for integration scenarios that span multiple components. Follow the style of the surrounding file:

- Pure / sync logic → `#[test]`
- Async logic → `#[tokio::test]`
- Integration tests that spawn real processes → `#[tokio::test]` in `core/tests/`

`tempfile` is already in `[dev-dependencies]` for tests that need a real filesystem path. `mockito` is available for HTTP mocking.

Run the full test suite before committing:
```bash
cargo test
```

---

## Logging

### Log file location

Aptove stores per-project config and logs under `~/.aptove/projects/<cwd>/`, where `<cwd>` is the working directory the binary was launched in, with path separators preserved.

```
~/.aptove/projects/<cwd>/
├── common.toml          # bridge configuration
├── logs/
│   ├── aptove.log       # current log file
│   ├── aptove.log.1     # rotated (most recent)
│   ├── aptove.log.2     # rotated
│   └── ...
└── tasks/               # scheduled task JSON files
```

For example, if Aptove is running in `/home/user/projects/myapp`, the logs are at:
```
~/.aptove/projects/home/user/projects/myapp/logs/aptove.log
```

When the user shares a working directory, look for logs at this path — **not** in the working directory itself.

### Log levels

Use the correct `tracing` log level for every message:

| Level | When to use |
|-------|-------------|
| `error!` | Unrecoverable failures or silent data loss (kill failed, message dropped, critical setup failed) |
| `warn!` | Degraded behaviour the user should notice (unexpected process death, send failure, port conflict) |
| `info!` | Normal lifecycle events (bridge started, transport up, agent spawned, pairing completed) |
| `debug!` | Internal detail useful when diagnosing issues but noisy in production (replay counts, individual messages, per-send status) |

**Rules:**

1. Never use `info!` on an error path — use `warn!` or `error!`.
2. Use `error!` when data may be silently lost or a critical setup step fails.
3. Diagnostic/instrumentation logs belong at `debug!`. Do **not** tag them with `[push-dbg]` or similar markers — just use `debug!` directly.
4. TUI panel messages follow the same hierarchy: use `log_push_warn()` for WARN-level events. For ERROR-level events push a `LogRecord { level: "ERROR".to_string(), ... }` directly — do not use `log_push()` (INFO) for failure messages.

---

## Documentation Updates

When adding, changing, or removing any user-facing feature (TUI wizard steps, slash commands, transport modes, push notifications, configuration fields, CLI flags, etc.), you **must** update the following before committing:

1. **`README.md`** in this repo — keep the TUI section, slash commands table, configuration examples, and feature list accurate.
2. **`docs/aptove/`** in the docs repo — update or create the relevant page under `docs.aptove.com/aptove/`. If a page doesn't exist yet, add it and register it in `docs/docs.json` navigation.

This applies to all change types: new feature, modified behaviour, and removal. Do not leave docs describing functionality that no longer exists or missing docs for functionality that does.

---

## Releasing a New Version Tag

When asked to create a new release tag (e.g. `v0.2.7`), follow these steps in order:

1. **Delete any prematurely pushed tag** (if already pushed by mistake):
   ```bash
   git push origin --delete vX.Y.Z
   git tag -d vX.Y.Z
   ```

2. **Bump versions** in both `cli/Cargo.toml` and `core/Cargo.toml`:
   - Update `version = "old"` → `version = "new"` in each file.

3. **Commit and push the version bump:**
   ```bash
   git add cli/Cargo.toml core/Cargo.toml
   git commit -m "chore: bump version to vX.Y.Z"
   git push
   ```

4. **Create and push the tag from main:**
   ```bash
   git tag vX.Y.Z
   git push origin vX.Y.Z
   ```

5. The GitHub Actions release workflow triggers automatically and publishes:
   - GitHub Release with shell/PowerShell installers + binary archives

6. **Update the submodule pointer in the monorepo** (`openspec-acp-swift-sdk`):
   ```bash
   cd /path/to/openspec-acp-swift-sdk
   git add aptove
   git commit -m "chore: update aptove submodule pointer to vX.Y.Z"
   git push
   ```
