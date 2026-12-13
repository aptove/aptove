use std::sync::{Arc, atomic::{AtomicBool, AtomicU8, Ordering}};

use anyhow::Result;
use crossterm::{
    event::{DisableMouseCapture, EnableMouseCapture, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::Rect,
    style::{Color, Style},
    widgets::{Block, Clear},
    Terminal,
};
use std::io;
use tokio::sync::mpsc;
use tracing::debug;

use crate::common_config::{CommonConfig, PushRelayConfig, PushSelection, TransportConfig};
use crate::transport;
use crate::tui::{
    events::{AppEvent, BridgeEvent},
    screens::{
        popup::{copy_field_at, render_popup, url_at, PopupKind, PushPopupStep},
        running::{render_running, RunningState},
        wizard::{
            compute_transport_statuses, render_wizard, wizard_backspace,
            wizard_delete, wizard_end, wizard_home, wizard_move_cursor_left,
            wizard_move_cursor_right, wizard_move_down, wizard_move_up,
            wizard_next_field, wizard_type_char,
            wizard_url_at, WizardState, WizardStep,
        },
    },
    text_input::TextInput,
    widgets::{
        input_bar::{AcEntry, AutocompleteState},
        status_bar::PushStatus,
    },
};
use crate::runner::run_bridge;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const RETRY_INTERVAL_SECS: u64 = 10;

/// All slash commands with their one-line descriptions.
const COMMANDS: &[(&str, &str)] = &[
    ("/qr",          "Show QR pairing code for the mobile app"),
    ("/transport",   "Change the transport"),
    ("/agent",       "Change the AI agent"),
    ("/push",        "Configure push notifications"),
    ("/keep-alive",  "Toggle to prevent the computer to sleep"),
    ("/debug",       "Toggle DEBUG mode (shows debug logs + logs AI messages for troubleshooting)"),
    ("/rotate-token","Rotate auth token (disconnects all paired devices)"),
    ("/quit",        "Exit Aptove"),
];

#[derive(Debug, PartialEq)]
enum Screen {
    Wizard,
    Running,
}

pub struct App {
    screen: Screen,
    wizard: Option<WizardState>,
    popup: Option<PopupKind>,

    // Config (mutable during wizard).
    config: CommonConfig,

    // Running state.
    transport_name: String,
    transport_addr: String,
    transport_up: bool,
    push_status: PushStatus,
    pairing_url: Option<String>,
    qr_string: Option<String>,    // rendered QR (recomputed when pairing_url changes)
    tls_fingerprint: Option<String>,

    // Logs.
    logs: Vec<crate::tui::events::LogRecord>,
    log_scroll: usize,    // 0 = tail; larger = scrolled up
    auto_scroll: bool,

    // Input bar.
    input: TextInput,
    // Autocomplete: indices into COMMANDS that match the current input prefix.
    ac_matches: Vec<usize>,
    ac_idx: usize,

    // Transport selected for this session (set by wizard or auto-detected).
    selected_transport: Option<String>,

    // Bridge shutdown signal.
    bridge_shutdown: Option<tokio::sync::oneshot::Sender<()>>,

    // Channel to hot-reload the agent command without restarting the bridge.
    agent_update_tx: Option<mpsc::Sender<String>>,

    // Event channel sender (for spawning background tasks).
    event_tx: mpsc::Sender<AppEvent>,

    // Whether quit was requested.
    quit: bool,

    // Keep-alive guard — held while keep_alive is enabled; dropped to release.
    keepalive: Option<keepawake::KeepAwake>,

    // Shared with TuiLogLayer — written here, read in on_event().
    log_level_arc: Arc<AtomicU8>,

    // Terminal size — updated each frame; used for popup URL hit-testing.
    term_area: Rect,

    // When true, render a full-screen Clear widget before the next draw
    // to flush artifacts left by dismissed wizards or popups.
    // NOTE: We avoid terminal.clear() because ratatui 0.30 calls
    // get_cursor_position() internally, which fails on some terminals.
    needs_clear: bool,

    // Countdown ticks for the "Copied!" indicator in the log panel (200ms per tick).
    copy_hint_ticks: u8,
    // Message shown while copy_hint_ticks > 0.
    copy_hint_msg: String,

    // Terminal row the mouse is currently over (hover without button, or drag endpoint).
    hovered_log_row: Option<u16>,
    // Log index of the drag anchor (set on MouseDown, survives scrolling).
    drag_start_idx: Option<usize>,

    // When true, start_bridge() is called as soon as BridgeStopped is received.
    // Used to avoid a lock-file race when restarting: the old bridge must fully
    // release the lock before the new one starts.
    restart_pending: bool,

    // When true, open the QR popup as soon as the pairing URL is ready.
    // Set after any wizard completion so the user can pair immediately.
    show_qr_on_ready: bool,

    // When true, finish_wizard() will NOT auto-open the QR popup.
    // Set for /agent changes: only the subprocess is restarted; the
    // pairing URL is unchanged so paired devices reconnect without re-pairing.
    agent_only_restart: bool,

    // When the current pairing code was issued — used to show the countdown
    // in the QR popup and detect when auto-renew has fired.
    pairing_received_at: Option<std::time::Instant>,

    // Shared with the pairing renewal task — true while the QR popup is open.
    // The task only renews codes when this is true.
    qr_visible: Arc<AtomicBool>,

    // Set when the bridge exits with an error; cleared when a new bridge starts.
    // Used to show an error popup instead of the QR code when the transport is down.
    bridge_error: Option<String>,

    // Auto-retry transport build failures every RETRY_INTERVAL_SECS.
    auto_retry: bool,
    retry_count: u32,

    // Working directory (home-shortened) shown in the status bar.
    cwd: String,

    // Update checker — set when a newer version is detected on GitHub.
    update_available: Option<String>,
    // True while a binary download+replace is running; prevents double-trigger.
    update_in_progress: bool,
    // Send () here to trigger a binary download+replace (wired in cli/main.rs).
    // None in aptove-ent (which passes None to App::new).
    update_trigger_tx: Option<tokio::sync::mpsc::Sender<()>>,
}

impl App {
    /// `update_trigger_tx`: pass `Some(tx)` from the OSS CLI to enable in-TUI updates;
    /// pass `None` from aptove-ent (or any consumer that manages updates externally).
    pub fn new(
        mut config: CommonConfig,
        event_tx: mpsc::Sender<AppEvent>,
        log_level_arc: Arc<AtomicU8>,
        update_trigger_tx: Option<tokio::sync::mpsc::Sender<()>>,
    ) -> Self {
        // Grandfather existing installs: if the agent is already configured and the
        // user has never seen the keep-alive prompt, mark it as prompted so they are
        // not interrupted mid-session. New installs go through the wizard step below.
        if config.agent_command.is_some() && !config.keep_alive_prompted {
            config.keep_alive_prompted = true;
            let _ = config.save();
        }

        let wizard = WizardState::compute(&config);
        let screen = if wizard.is_some() { Screen::Wizard } else { Screen::Running };

        // When no wizard is needed, pre-select the transport: prefer the last used one,
        // fall back to the first enabled (covers the single-transport case).
        let selected_transport = if wizard.is_none() {
            if let Some(ref lt) = config.last_transport {
                let in_enabled = config.enabled_transports().iter().any(|(n, _)| *n == lt.as_str());
                if in_enabled { Some(lt.clone()) } else { config.enabled_transports().first().map(|(n, _)| n.to_string()) }
            } else {
                config.enabled_transports().first().map(|(n, _)| n.to_string())
            }
        } else {
            None
        };

        let keepalive = if config.keep_alive {
            keepawake::Builder::default()
                .idle(true)
                .sleep(true)
                .create()
                .ok()
        } else {
            None
        };

        // If no wizard is needed and the user hasn't made a push choice yet, auto-open the push menu.
        let popup = if wizard.is_none() && config.push_selection.is_none() {
            Some(PopupKind::PushConfig {
                step: PushPopupStep::Menu { selected: 0, active: 0 },
            })
        } else {
            None
        };

        let initial_push_status = if config.effective_push_relay().is_some() { PushStatus::Ok } else { PushStatus::Disabled };

        let cwd = {
            let path = std::env::current_dir().unwrap_or_default();
            let s = path.to_string_lossy().into_owned();
            if let Ok(home) = std::env::var("HOME") {
                if s.starts_with(&home) {
                    format!("~{}", &s[home.len()..])
                } else {
                    s
                }
            } else {
                s
            }
        };

        Self {
            screen,
            wizard,
            popup,
            config,
            transport_name: String::new(),
            transport_addr: String::new(),
            transport_up: false,
            push_status: initial_push_status,
            pairing_url: None,
            qr_string: None,
            tls_fingerprint: None,
            logs: Vec::new(),
            log_scroll: 0,
            auto_scroll: true,
            input: TextInput::default(),
            ac_matches: Vec::new(),
            ac_idx: 0,
            selected_transport,
            bridge_shutdown: None,
            agent_update_tx: None,
            event_tx,
            quit: false,
            keepalive,
            log_level_arc,
            term_area: Rect::default(),
            needs_clear: false,
            copy_hint_ticks: 0,
            copy_hint_msg: String::new(),
            hovered_log_row: None,
            drag_start_idx: None,
            restart_pending: false,
            show_qr_on_ready: false,
            agent_only_restart: false,
            pairing_received_at: None,
            qr_visible: Arc::new(AtomicBool::new(false)),
            bridge_error: None,
            auto_retry: true,
            retry_count: 0,
            cwd,
            update_available: None,
            update_in_progress: false,
            update_trigger_tx,
        }
    }

    /// Start the ratatui terminal, keyboard thread, and run the event loop.
    pub async fn run(mut self, mut event_rx: mpsc::Receiver<AppEvent>) -> Result<()> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;

        // Spawn keyboard thread AFTER raw mode is enabled — crossterm::event::read()
        // queries cursor position internally, which fails and corrupts the terminal
        // if raw mode isn't active yet.
        let key_tx = self.event_tx.clone();
        std::thread::spawn(move || loop {
            match crossterm::event::read() {
                Ok(crossterm::event::Event::Key(key))
                    if key.kind == crossterm::event::KeyEventKind::Press =>
                {
                    if key_tx.blocking_send(AppEvent::Key(key)).is_err() { break; }
                }
                Ok(crossterm::event::Event::Mouse(mouse)) => {
                    let _ = key_tx.blocking_send(AppEvent::Mouse(mouse));
                }
                Ok(crossterm::event::Event::Resize(w, h)) => {
                    let _ = key_tx.blocking_send(AppEvent::Resize(w, h));
                }
                _ => {}
            }
        });

        // EnterAlternateScreen already provides a blank canvas, and the first
        // terminal.draw() paints the full viewport. Calling terminal.clear() is
        // unnecessary and in ratatui 0.30 it triggers a cursor::position() query
        // that can fail on some terminals with "cursor position could not be read".

        // If no wizard needed, start bridge immediately.
        if self.screen == Screen::Running {
            self.start_bridge();
        }

        // First-run: bridge has never been configured in this folder.
        // Emit a persistent WARN so the user sees it in the log panel once setup finishes.
        let is_first_run = matches!(self.wizard, Some(ref w) if !w.cancelable);
        if is_first_run {
            self.log_push_warn(
                "First run in this folder — starting setup wizard. \
                 Use /agent or /transport to update settings at any time."
                .to_string(),
            );
        }

        // Warn if keep-alive is enabled in config but the OS guard couldn't be created.
        if self.config.keep_alive && self.keepalive.is_none() {
            self.log_push_warn(
                "Keep-alive guard creation failed — system may still sleep. \
                 On Linux, systemd-inhibit or a D-Bus session is required. \
                 On Windows, check Group Policy power settings."
                .to_string(),
            );
        }

        // Main event loop.
        loop {
            if let Ok(size) = terminal.size() {
                self.term_area = Rect { x: 0, y: 0, width: size.width, height: size.height };
            }
            if self.needs_clear {
                self.needs_clear = false;
                // Instead of terminal.clear() (which calls get_cursor_position()
                // in ratatui 0.30 and crashes on some terminals), we render a
                // full-screen Clear widget in the next draw call. The draw loop
                // already paints the full viewport, so this is sufficient.
                terminal.draw(|frame| {
                    frame.render_widget(Clear, frame.area());
                })?;
            }
            terminal.draw(|frame| {
                match self.screen {
                    Screen::Wizard => {
                        // Full-screen dark background so no running-screen content bleeds through.
                        // Clear first (resets cell symbols), then paint background black.
                        frame.render_widget(Clear, frame.area());
                        frame.render_widget(
                            Block::default().style(Style::default().bg(Color::Black)),
                            frame.area(),
                        );
                        if let Some(ref wizard) = self.wizard {
                            render_wizard(frame, wizard);
                        }
                    }
                    Screen::Running => {
                        let running_state = RunningState {
                            transport_name: self.transport_name.clone(),
                            transport_addr: self.transport_addr.clone(),
                            transport_up: self.transport_up,
                            push_status: self.push_status.clone(),
                            keep_alive: self.keepalive.is_some(),
                            debug_mode: self.config.debug_mode,
                            cwd: self.cwd.clone(),
                            copy_hint: if self.copy_hint_ticks > 0 { Some(self.copy_hint_msg.as_str()) } else { None },
                            update_available: self.update_available.as_deref(),
                        };
                        // Build autocomplete entries for the renderer (no allocation if empty).
                        let ac_entries: Vec<AcEntry<'_>> = self.ac_matches.iter().map(|&i| AcEntry {
                            command: COMMANDS[i].0,
                            description: COMMANDS[i].1,
                        }).collect();
                        let ac_state = if ac_entries.is_empty() {
                            None
                        } else {
                            Some(AutocompleteState { matches: &ac_entries, selected: self.ac_idx })
                        };
                        // Compute the terminal-row highlight range to pass to the renderer.
                        // During a drag: anchor is stored as a log index; convert back to a
                        // screen row, clamping to the visible area if the anchor has scrolled
                        // off-screen (so the entire visible portion of the selection stays lit).
                        // During plain hover: highlight the single row under the cursor.
                        let log_highlight = if self.popup.is_none() {
                            match (self.drag_start_idx, self.hovered_log_row) {
                                (Some(start_idx), Some(hovered)) => {
                                    let anchor = self.log_idx_to_screen_row(start_idx);
                                    let (top, bot) = match anchor {
                                        Some(a) => (a.min(hovered), a.max(hovered)),
                                        None => {
                                            // Anchor is off-screen; clamp to the edge of the
                                            // visible area so the full visible selection is lit.
                                            let log_top: u16 = 1;
                                            let log_bot = self.term_area.height.saturating_sub(5);
                                            if start_idx < self.first_visible_log_idx() {
                                                (log_top, hovered.max(log_top))
                                            } else {
                                                (hovered.min(log_bot), log_bot)
                                            }
                                        }
                                    };
                                    Some((top, bot))
                                }
                                (None, Some(r)) => Some((r, r)),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        render_running(frame, &running_state, &self.logs, self.log_scroll, log_highlight, &self.input, VERSION, ac_state.as_ref());
                        if let Some(ref popup) = self.popup {
                            // Each popup widget has bg(Color::Black) on its own bordered block,
                            // so the popup content is opaque. The area outside is transparent,
                            // letting the log panel show through.
                            // Compute seconds remaining for countdown display (60s code lifetime).
                            let pairing_secs = self.pairing_received_at.map(|t| {
                                let elapsed = t.elapsed().as_secs();
                                60u64.saturating_sub(elapsed)
                            });
                            render_popup(frame, popup, &self.qr_string, &self.pairing_url, pairing_secs, &self.transport_name);
                        }
                    }
                }
            })?;

            if self.quit {
                break;
            }

            match event_rx.recv().await {
                Some(event) => self.handle_event(event).await,
                None => break,
            }
        }

        // Cleanup terminal.
        disable_raw_mode()?;
        execute!(terminal.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
        terminal.show_cursor()?;

        // Signal bridge shutdown.
        if let Some(tx) = self.bridge_shutdown.take() {
            let _ = tx.send(());
        }

        Ok(())
    }

    async fn handle_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Key(key) => self.handle_key(key).await,
            AppEvent::Bridge(ev) => self.handle_bridge_event(ev),
            AppEvent::Log(record) => {
                self.logs.push(record);
                if self.logs.len() > 10_000 {
                    self.logs.drain(0..1_000);
                }
                if self.auto_scroll {
                    self.log_scroll = 0;
                }
            }
            AppEvent::Mouse(mouse) => self.handle_mouse(mouse),
            AppEvent::Tick => {
                if self.copy_hint_ticks > 0 {
                    self.copy_hint_ticks -= 1;
                }
            }
            AppEvent::Resize(w, h) => {
                self.term_area = Rect { x: 0, y: 0, width: w, height: h };
            }
            AppEvent::PluginSetupResult { transport_name, result } => {
                self.handle_plugin_setup_result(transport_name, result).await;
            }
            AppEvent::TestPushResult(result) => {
                match result {
                    Ok(true) => {
                        self.push_status = PushStatus::Ok;
                        self.log_push("Push configuration verified — test notification delivered.".to_string());
                    }
                    Ok(false) => {
                        self.push_status = PushStatus::Ok;
                        self.log_push("Push configuration saved. No registered devices yet to deliver test notification to.".to_string());
                    }
                    Err(e) => {
                        self.push_status = PushStatus::Error;
                        self.log_push_warn(format!("Push configuration saved, but test notification failed: {}", e));
                    }
                }
            }
            AppEvent::BindingSecretReceived(secret) => {
                let target = match self.config.push_selection {
                    Some(crate::common_config::PushSelection::Custom) => self.config.custom_push_relay.as_mut(),
                    _ => self.config.aptove_push_relay.as_mut(),
                };
                if let Some(pr) = target {
                    pr.binding_secret = Some(secret);
                    if let Err(e) = self.config.save() {
                        tracing::error!("Failed to save binding_secret to config: {}", e);
                    }
                }
            }
            AppEvent::RetryBridge => {
                if self.bridge_shutdown.is_none() && self.auto_retry && self.wizard.is_none() && !self.quit {
                    self.start_bridge();
                }
            }
            AppEvent::UpdateCheckResult(version) => {
                if let Some(v) = version {
                    self.update_available = Some(v.clone());
                    self.log_push(format!(
                        "Update available: v{} — press Ctrl+U to install.",
                        v
                    ));
                }
                // None = already up-to-date or no network; silently ignore.
            }
            AppEvent::UpdateProgress(msg) => {
                self.log_push(msg);
            }
            AppEvent::UpdateComplete(result) => {
                self.update_in_progress = false;
                match result {
                    Ok(version) => {
                        self.update_available = None;
                        self.log_push(format!(
                            "Updated to v{} — restart aptove to apply the update. \
                             Your .aptove/ config is preserved.",
                            version
                        ));
                    }
                    Err(e) => {
                        self.log_push_warn(format!("Update failed: {}", e));
                    }
                }
            }
            AppEvent::DiagnoseResult(result) => {
                match result {
                    Ok(text) => {
                        self.log_push("Diagnostics complete.".to_string());
                        self.popup = Some(PopupKind::DiagnoseResult {
                            output: text,
                            scroll: 0,
                            is_error: false,
                        });
                    }
                    Err(e) => {
                        self.log_push_warn(format!("Diagnostics failed: {}", e));
                        self.popup = Some(PopupKind::DiagnoseResult {
                            output: e,
                            scroll: 0,
                            is_error: true,
                        });
                    }
                }
            }
            AppEvent::AgentCommandUpdated(cmd) => {
                // iOS client updated the agent command — sync the in-memory config so
                // /agent and the wizard pre-fill show the current value.
                self.config.agent_command = Some(cmd);
            }
        }
    }

    async fn handle_key(&mut self, key: crossterm::event::KeyEvent) {
        // Ctrl+C always quits.
        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }

        match self.screen {
            Screen::Wizard => self.handle_wizard_key(key).await,
            Screen::Running => self.handle_running_key(key).await,
        }
    }

    async fn handle_wizard_key(&mut self, key: crossterm::event::KeyEvent) {
        let Some(ref mut wizard) = self.wizard else { return };

        match key.code {
            KeyCode::Esc => self.handle_wizard_escape().await,
            KeyCode::Up => wizard_move_up(wizard),
            KeyCode::Down => wizard_move_down(wizard),
            KeyCode::Left => wizard_move_cursor_left(wizard),
            KeyCode::Right => wizard_move_cursor_right(wizard),
            KeyCode::Home => wizard_home(wizard),
            KeyCode::End => wizard_end(wizard),
            KeyCode::Tab => wizard_next_field(wizard),
            KeyCode::Backspace => wizard_backspace(wizard),
            KeyCode::Delete => wizard_delete(wizard),
            KeyCode::Char(c) => wizard_type_char(wizard, c),
            KeyCode::Enter => self.handle_wizard_enter().await,
            _ => {}
        }
    }

    async fn handle_wizard_escape(&mut self) {
        let Some(ref wizard) = self.wizard else { return };
        let cancelable = wizard.cancelable;
        let came_through_push_menu = wizard.came_through_push_menu;
        match &wizard.step {
            WizardStep::PluginSetup { .. } => {
                // Back to transport picker.
                let ts_available = crate::tailscale::is_tailscale_available();
                let ts_installed = crate::tailscale::is_tailscale_installed();
                let statuses = compute_transport_statuses(&self.config, self.selected_transport.as_deref(), ts_available, ts_installed);
                if let Some(ref mut w) = self.wizard {
                    w.step = WizardStep::TransportPick { selected: 0, ts_available, ts_installed, statuses };
                }
            }
            WizardStep::PushSetup { .. } => {
                // Skip push setup.
                self.advance_past_push();
            }
            WizardStep::PushWizardMenu { .. } if !cancelable => {
                // First-run wizard: Esc goes back to transport picker.
                let ts_available = crate::tailscale::is_tailscale_available();
                let ts_installed = crate::tailscale::is_tailscale_installed();
                let statuses = compute_transport_statuses(&self.config, self.selected_transport.as_deref(), ts_available, ts_installed);
                if let Some(ref mut w) = self.wizard {
                    w.step = WizardStep::TransportPick { selected: 0, ts_available, ts_installed, statuses };
                }
            }
            WizardStep::PushWizardMenu { .. } => {
                // Cancelable (opened via /push): Esc cancels the wizard.
                self.wizard = None;
                self.screen = Screen::Running;
                self.needs_clear = true;
                self.agent_only_restart = false;
            }
            WizardStep::PushWizardAptoveForm { .. } | WizardStep::PushWizardSelfManagedForm { .. } => {
                // Back to push option menu.
                if let Some(ref mut w) = self.wizard {
                    w.step = WizardStep::PushWizardMenu { selected: 0 };
                }
            }
            WizardStep::KeepAlivePrompt { .. } if came_through_push_menu => {
                // Back to push menu, pre-selecting the current push choice.
                let sel = match self.config.push_selection {
                    Some(PushSelection::Aptove) => 1,
                    Some(PushSelection::Custom) => 2,
                    _ => 0,
                };
                // Reset so compute() re-shows PushWizardMenu on restart.
                self.config.push_selection = None;
                let _ = self.config.save();
                if let Some(ref mut w) = self.wizard {
                    w.step = WizardStep::PushWizardMenu { selected: sel };
                    w.came_through_push_menu = false;
                }
            }
            WizardStep::KeepAlivePrompt { .. } => {
                // Skip = keep default (off), mark as prompted so we don't re-ask.
                self.config.keep_alive = false;
                self.config.keep_alive_prompted = true;
                let _ = self.config.save();
                self.advance_to_qr_step();
            }
            WizardStep::TransportPick { .. } if !cancelable => {
                // Back to agent configuration, pre-filling the current command.
                let current = self.config.agent_command.clone().unwrap_or_default();
                if let Some(ref mut w) = self.wizard {
                    w.step = WizardStep::ConfigureAgent { input: TextInput::new(current) };
                }
            }
            _ if cancelable => {
                // Cancel wizard and return to running screen.
                self.wizard = None;
                self.screen = Screen::Running;
                self.needs_clear = true;
                self.agent_only_restart = false;
            }
            _ => {}
        }
    }

    async fn handle_wizard_enter(&mut self) {
        let step = self.wizard.as_ref().map(|w| w.step.clone());
        match step {
            Some(WizardStep::ConfigureAgent { ref input }) => {
                if input.is_empty() { return; }
                self.config.agent_command = Some(input.value.clone());
                let _ = self.config.save();
                self.advance_wizard_after_agent().await;
            }

            Some(WizardStep::TransportPick { selected, ts_available, .. }) => {
                let idx = selected;
                let plugins = transport::all();
                if let Some(plugin) = plugins.get(idx) {
                    let name = plugin.name().to_string();
                    self.handle_transport_pick(&name, ts_available).await;
                }
            }

            Some(WizardStep::PluginSetup { ref transport_name, ref fields, field_idx, .. }) => {
                let plugin = transport::get(transport_name.as_str());
                let n_fields = plugin.and_then(|p| p.wizard_fields()).map(|f| f.len()).unwrap_or(1);
                if field_idx < n_fields - 1 {
                    if let Some(ref mut w) = self.wizard {
                        if let WizardStep::PluginSetup { ref mut field_idx, .. } = w.step {
                            *field_idx += 1;
                        }
                    }
                } else {
                    // Validate non-empty fields.
                    let field_values: Vec<String> = fields.iter().map(|f| f.value.clone()).collect();
                    let has_empty = field_values.iter().any(|f| f.is_empty());
                    if has_empty {
                        if let Some(ref mut w) = self.wizard {
                            if let WizardStep::PluginSetup { ref mut error, .. } = w.step {
                                *error = Some("All fields are required.".to_string());
                            }
                        }
                        return;
                    }

                    let t_name = transport_name.clone();
                    if let Some(ref mut w) = self.wizard {
                        w.step = WizardStep::PluginLoading { transport_name: t_name.clone() };
                    }

                    let event_tx = self.event_tx.clone();
                    if let Some(plugin) = transport::get(t_name.as_str()) {
                        tokio::spawn(async move {
                            let result = plugin.run_setup(field_values).await;
                            let _ = event_tx.send(AppEvent::PluginSetupResult {
                                transport_name: t_name,
                                result,
                            }).await;
                        });
                    }
                }
            }

            Some(WizardStep::PushSetup { ref fields, field_idx, .. }) => {
                if field_idx < 3 {
                    if let Some(ref mut w) = self.wizard {
                        if let WizardStep::PushSetup { ref mut field_idx, .. } = w.step {
                            *field_idx += 1;
                        }
                    }
                } else {
                    // Submit push config.
                    let token_url     = fields[0].value.clone();
                    let push_url      = fields[1].value.clone();
                    let client_id     = fields[2].value.clone();
                    let client_secret = fields[3].value.clone();

                    if client_id.is_empty() || client_secret.is_empty() {
                        if let Some(ref mut w) = self.wizard {
                            if let WizardStep::PushSetup { ref mut error, .. } = w.step {
                                *error = Some("Client ID and secret are required.".to_string());
                            }
                        }
                        return;
                    }

                    let binding_secret = self.config.custom_push_relay.as_ref()
                        .filter(|p| p.client_id == client_id)
                        .and_then(|p| p.binding_secret.clone());
                    self.config.custom_push_relay = Some(PushRelayConfig {
                        url: push_url,
                        token_url,
                        client_id,
                        client_secret,
                        binding_secret,
                    });
                    self.config.push_selection = Some(PushSelection::Custom);
                    let _ = self.config.save();
                    self.fire_test_push();
                    self.advance_past_push();
                }
            }

            Some(WizardStep::PushWizardMenu { selected }) => {
                match selected {
                    0 => {
                        // No Push
                        self.config.push_selection = Some(PushSelection::None);
                        let _ = self.config.save();
                        if let Some(ref mut w) = self.wizard { w.came_through_push_menu = true; }
                        self.advance_to_keepalive();
                    }
                    1 => {
                        // Aptove Push Service
                        if let Some(ref mut w) = self.wizard {
                            w.step = WizardStep::PushWizardAptoveForm {
                                fields: Default::default(),
                                field_idx: 0,
                                error: None,
                            };
                        }
                    }
                    2 => {
                        // Self Managed
                        if let Some(ref mut w) = self.wizard {
                            w.step = WizardStep::PushWizardSelfManagedForm {
                                fields: Default::default(),
                                field_idx: 0,
                                error: None,
                            };
                        }
                    }
                    _ => {}
                }
            }

            Some(WizardStep::PushWizardAptoveForm { ref fields, field_idx, .. }) => {
                if field_idx < 1 {
                    if let Some(ref mut w) = self.wizard {
                        if let WizardStep::PushWizardAptoveForm { ref mut field_idx, .. } = w.step {
                            *field_idx = 1;
                        }
                    }
                } else {
                    let client_id     = fields[0].value.clone();
                    let client_secret = fields[1].value.clone();
                    if client_id.is_empty() || client_secret.is_empty() {
                        if let Some(ref mut w) = self.wizard {
                            if let WizardStep::PushWizardAptoveForm { ref mut error, .. } = w.step {
                                *error = Some("Client ID and secret are required.".to_string());
                            }
                        }
                        return;
                    }
                    let binding_secret = self.config.aptove_push_relay.as_ref()
                        .filter(|p| p.client_id == client_id)
                        .and_then(|p| p.binding_secret.clone());
                    self.config.aptove_push_relay = Some(PushRelayConfig {
                        url: "https://push.aptove.com".to_string(),
                        token_url: "https://token.aptove.com".to_string(),
                        client_id,
                        client_secret,
                        binding_secret,
                    });
                    self.config.push_selection = Some(PushSelection::Aptove);
                    let _ = self.config.save();
                    self.fire_test_push();
                    if let Some(ref mut w) = self.wizard { w.came_through_push_menu = true; }
                    self.advance_to_keepalive();
                }
            }

            Some(WizardStep::PushWizardSelfManagedForm { ref fields, field_idx, .. }) => {
                if field_idx < 3 {
                    if let Some(ref mut w) = self.wizard {
                        if let WizardStep::PushWizardSelfManagedForm { ref mut field_idx, .. } = w.step {
                            *field_idx += 1;
                        }
                    }
                } else {
                    let token_url     = fields[0].value.clone();
                    let push_url      = fields[1].value.clone();
                    let client_id     = fields[2].value.clone();
                    let client_secret = fields[3].value.clone();
                    if client_id.is_empty() || client_secret.is_empty() {
                        if let Some(ref mut w) = self.wizard {
                            if let WizardStep::PushWizardSelfManagedForm { ref mut error, .. } = w.step {
                                *error = Some("Client ID and secret are required.".to_string());
                            }
                        }
                        return;
                    }
                    let binding_secret = self.config.custom_push_relay.as_ref()
                        .filter(|p| p.client_id == client_id)
                        .and_then(|p| p.binding_secret.clone());
                    self.config.custom_push_relay = Some(PushRelayConfig {
                        url: push_url,
                        token_url,
                        client_id,
                        client_secret,
                        binding_secret,
                    });
                    self.config.push_selection = Some(PushSelection::Custom);
                    let _ = self.config.save();
                    self.fire_test_push();
                    if let Some(ref mut w) = self.wizard { w.came_through_push_menu = true; }
                    self.advance_to_keepalive();
                }
            }

            Some(WizardStep::KeepAlivePrompt { selected }) => {
                self.config.keep_alive = selected == 1;
                self.config.keep_alive_prompted = true;
                if self.config.keep_alive {
                    self.keepalive = keepawake::Builder::default()
                        .idle(true)
                        .sleep(true)
                        .create()
                        .ok();
                    if self.keepalive.is_some() {
                        self.log_push("Keep-alive enabled — idle sleep prevented. Screen can still lock normally.".to_string());
                    } else {
                        self.log_push_warn(
                            "Keep-alive guard creation failed — system may still sleep. \
                             On Linux, systemd-inhibit or a D-Bus session is required.".to_string(),
                        );
                    }
                }
                let _ = self.config.save();
                self.advance_to_qr_step();
            }

            _ => {}
        }
    }

    async fn advance_wizard_after_agent(&mut self) {
        // If the bridge is already running, hot-reload the agent command without
        // restarting the transport. All existing pool agents are killed; iOS
        // reconnects to the still-running bridge and gets a fresh agent.
        if let (Some(ref tx), Some(ref cmd)) = (self.agent_update_tx.clone(), self.config.agent_command.clone()) {
            let _ = tx.send(cmd.clone()).await;
            self.wizard = None;
            self.screen = Screen::Running;
            self.needs_clear = true;
            self.agent_only_restart = false;
            self.log_push(format!("Agent updated to: {}. Reconnecting clients will use the new agent.", cmd));
            return;
        }

        let enabled = self.config.enabled_transports();
        let enabled_count = enabled.len();
        if enabled_count == 1 {
            // Exactly one transport configured — use it automatically.
            let name = enabled[0].0.to_string();
            self.selected_transport = Some(name);
            self.advance_wizard_after_transport().await;
        } else if let Some(lt) = self.config.last_transport.clone() {
            // Multiple transports — reuse the last selection if it's still valid.
            if enabled.iter().any(|(n, _)| *n == lt.as_str()) {
                self.selected_transport = Some(lt);
                self.advance_wizard_after_transport().await;
            } else {
                self.show_transport_pick();
            }
        } else {
            // 0 or 2+ transports with no prior selection: user must pick.
            self.show_transport_pick();
        }
    }

    fn show_transport_pick(&mut self) {
        let ts_available = crate::tailscale::is_tailscale_available();
        let ts_installed = crate::tailscale::is_tailscale_installed();
        let active = if self.transport_name.is_empty() { None } else { Some(self.transport_name.as_str()) };
        let statuses = compute_transport_statuses(&self.config, active, ts_available, ts_installed);
        if let Some(ref mut w) = self.wizard {
            w.step = WizardStep::TransportPick { selected: 0, ts_available, ts_installed, statuses };
        }
    }

    /// Handle the user confirming a transport in the `TransportPick` step.
    async fn handle_transport_pick(&mut self, name: &str, ts_available: bool) {
        let plugin = transport::get(name);
        let already_ready = plugin
            .map(|p| p.is_configured(&self.config))
            .unwrap_or(false);

        if already_ready {
            self.selected_transport = Some(name.to_string());
            self.advance_after_transport_pick().await;
            return;
        }

        // Transport needs setup.
        match name {
            "local" => {
                let claimed = CommonConfig::claimed_local_ports();
                let port = (8765u16..).find(|p| !claimed.contains(p)).unwrap_or(8765);
                let tc = TransportConfig { enabled: true, port: Some(port), tls: Some(true), ..Default::default() };
                self.config.transports.insert("local".to_string(), tc);
                let _ = self.config.save();
                self.selected_transport = Some("local".to_string());
                self.advance_after_transport_pick().await;
            }
            "tailscale-serve" => {
                if !ts_available {
                    self.show_transport_pick();
                    return;
                }
                let claimed = CommonConfig::claimed_local_ports();
                let port = (8766u16..).find(|p| !claimed.contains(p)).unwrap_or(8766);
                let tc = TransportConfig { enabled: true, port: Some(port), tls: None, ..Default::default() };
                self.config.transports.insert("tailscale-serve".to_string(), tc);
                let _ = self.config.save();
                self.selected_transport = Some("tailscale-serve".to_string());
                self.advance_after_transport_pick().await;
            }
            other => {
                // Plugin transport — open the wizard form if it has fields.
                if let Some(plugin) = transport::get(other) {
                    if let Some(fields) = plugin.wizard_fields() {
                        let defaults: Vec<TextInput> = fields.iter().map(|f| TextInput::new(f.default_value.to_string())).collect();
                        if let Some(ref mut w) = self.wizard {
                            w.step = WizardStep::PluginSetup {
                                transport_name: other.to_string(),
                                fields: defaults,
                                field_idx: 0,
                                error: None,
                            };
                        }
                    }
                }
            }
        }
    }

    /// Called after a transport has been picked (and set up if needed).
    ///
    /// In reconnect mode: skip push setup, go straight to Done.
    /// In normal mode: continue with push setup check.
    async fn advance_after_transport_pick(&mut self) {
        // Persist the transport choice so next startup skips the picker.
        if let Some(ref t) = self.selected_transport {
            self.config.last_transport = Some(t.clone());
            let _ = self.config.save();
        }
        let reconnect = self.wizard.as_ref().map(|w| w.reconnect_mode).unwrap_or(false);
        if reconnect {
            self.finish_wizard();
        } else {
            self.advance_wizard_after_transport().await;
        }
    }

    async fn advance_wizard_after_transport(&mut self) {
        if self.config.push_selection.is_none() {
            if let Some(ref mut w) = self.wizard {
                w.step = WizardStep::PushWizardMenu { selected: 0 };
            }
        } else {
            self.advance_to_keepalive();
        }
    }

    fn advance_past_push(&mut self) {
        self.advance_to_keepalive();
    }

    fn advance_to_keepalive(&mut self) {
        if !self.config.keep_alive_prompted {
            if let Some(ref mut w) = self.wizard {
                w.step = WizardStep::KeepAlivePrompt { selected: 0 };
            }
        } else {
            self.advance_to_qr_step();
        }
    }

    fn advance_to_qr_step(&mut self) {
        // Close wizard and go to running screen.
        self.wizard = None;
        self.screen = Screen::Running;
        self.needs_clear = true;
        self.agent_only_restart = false;
        // Auto-open the standard /qr popup as soon as the bridge is ready.
        self.show_qr_on_ready = true;
        self.auto_retry = true;
        self.retry_count = 0;
        if self.bridge_shutdown.is_none() {
            self.start_bridge();
        }
    }

    /// Close the active popup and schedule a full clear before the next draw
    /// so no artifact cells from the popup linger on screen.
    fn close_popup(&mut self) {
        if matches!(self.popup, Some(PopupKind::QrCode { .. })) {
            self.qr_visible.store(false, Ordering::Relaxed);
        }
        self.popup = None;
        self.needs_clear = true;
    }

    /// Stop the running bridge and restart it with the current config.
    /// Used by `/rotate-token` and similar commands that change config without
    /// going through the wizard flow.
    fn trigger_restart(&mut self) {
        self.show_qr_on_ready = true;
        self.auto_retry = true;
        self.retry_count = 0;
        if let Some(tx) = self.bridge_shutdown.take() {
            let _ = tx.send(());
            self.transport_up = false;
            self.restart_pending = true;
        } else {
            self.restart_pending = false;
            self.start_bridge();
        }
    }

    fn finish_wizard(&mut self) {
        self.wizard = None;
        self.screen = Screen::Running;
        self.needs_clear = true;
        // Auto-show QR when the bridge comes up — except for agent-only restarts
        // where the pairing URL is unchanged and re-pairing is not needed.
        self.show_qr_on_ready = !self.agent_only_restart;
        self.agent_only_restart = false;
        // Re-enable auto-retry for the new transport configuration.
        self.auto_retry = true;
        self.retry_count = 0;

        if let Some(tx) = self.bridge_shutdown.take() {
            // Bridge is currently running — stop it and wait for BridgeStopped
            // before starting the new one (avoids the lock-file race condition).
            let _ = tx.send(());
            self.transport_up = false;
            self.restart_pending = true;
        } else {
            // Bridge already stopped (or never ran) — start immediately.
            self.restart_pending = false;
            self.start_bridge();
        }

        // Auto-open push config if the user hasn't made a push choice yet.
        if self.config.push_selection.is_none() {
            self.popup = Some(PopupKind::PushConfig {
                step: PushPopupStep::Menu { selected: 0, active: 0 },
            });
        }
    }

    async fn handle_plugin_setup_result(&mut self, transport_name: String, result: Result<TransportConfig, String>) {
        match result {
            Ok(tc) => {
                self.config.transports.insert(transport_name.clone(), tc);
                let _ = self.config.save();
                self.selected_transport = Some(transport_name.clone());
                self.advance_after_transport_pick().await;
            }
            Err(e) => {
                // Revert to plugin form with error.
                if let Some(plugin) = transport::get(transport_name.as_str()) {
                    if let Some(fields) = plugin.wizard_fields() {
                        let defaults: Vec<TextInput> = fields.iter().map(|f| TextInput::new(f.default_value.to_string())).collect();
                        if let Some(ref mut w) = self.wizard {
                            w.step = WizardStep::PluginSetup {
                                transport_name,
                                fields: defaults,
                                field_idx: 0,
                                error: Some(e),
                            };
                        }
                    }
                }
            }
        }
    }

    fn start_bridge(&mut self) {
        let transport = match self.selected_transport.clone() {
            Some(t) => t,
            None => {
                // Fallback: use the only enabled transport (should not happen normally).
                match self.config.enabled_transports().first().map(|(n, _)| n.to_string()) {
                    Some(t) => t,
                    None => {
                        self.log_push("No transport configured — cannot start bridge.".to_string());
                        return;
                    }
                }
            }
        };
        let config = self.config.clone();
        let event_tx = self.event_tx.clone();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        self.bridge_shutdown = Some(shutdown_tx);
        self.transport_name = transport.clone();
        self.transport_up = false;
        self.bridge_error = None;
        let qr_visible = Arc::clone(&self.qr_visible);
        let (agent_update_tx, agent_update_rx) = mpsc::channel::<String>(4);
        self.agent_update_tx = Some(agent_update_tx);

        tokio::spawn(async move {
            if let Err(e) = run_bridge(config, transport, event_tx.clone(), shutdown_rx, qr_visible, agent_update_rx).await {
                let _ = event_tx.send(AppEvent::Bridge(BridgeEvent::BridgeError {
                    message: e.to_string(),
                })).await;
                // run_bridge only sends BridgeStopped after its main loop. Early
                // errors (e.g. transport misconfiguration) exit via `?` before
                // reaching that point, so we send it here to unblock any pending
                // restart that finish_wizard() queued.
                let _ = event_tx.send(AppEvent::Bridge(BridgeEvent::BridgeStopped)).await;
            }
        });
    }

    fn handle_mouse(&mut self, mouse: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};

        // Left button down: start a drag selection (or check for URL clicks).
        if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
            let mut clicked_url = false;
            if let Some(ref popup) = self.popup {
                if let Some((label, value)) = copy_field_at(popup, mouse.column, mouse.row, self.term_area, &self.pairing_url) {
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        let _ = cb.set_text(&value);
                        self.copy_hint_msg = format!("Copied {}!", label);
                        self.copy_hint_ticks = 10;
                    }
                    clicked_url = true;
                } else if let Some(url) = url_at(popup, mouse.column, mouse.row, self.term_area) {
                    open::that(url).ok();
                    clicked_url = true;
                }
            } else if self.screen == Screen::Wizard {
                if let Some(ref wizard) = self.wizard {
                    if let Some(url) = wizard_url_at(&wizard.step, mouse.column, mouse.row, self.term_area) {
                        open::that(url).ok();
                        clicked_url = true;
                    }
                }
            }
            if !clicked_url && self.screen == Screen::Running && self.popup.is_none() {
                // Begin drag tracking; anchor stored as a log index so it survives scrolling.
                self.drag_start_idx = self.log_idx_at_row(mouse.row);
                self.hovered_log_row = Some(mouse.row);
            }
            return;
        }

        // Remaining handlers only apply when on the Running screen with no popup.
        if self.screen != Screen::Running || self.popup.is_some() {
            self.hovered_log_row = None;
            self.drag_start_idx = None;
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.log_scroll = self.log_scroll.saturating_add(3);
                self.auto_scroll = false;
                // Extend an in-progress drag selection to the top of the visible area.
                if self.drag_start_idx.is_some() {
                    self.hovered_log_row = Some(1);
                }
            }
            MouseEventKind::ScrollDown => {
                self.log_scroll = self.log_scroll.saturating_sub(3);
                if self.log_scroll == 0 {
                    self.auto_scroll = true;
                }
                // Extend an in-progress drag selection to the bottom of the visible area.
                if self.drag_start_idx.is_some() {
                    let log_bot = self.term_area.height.saturating_sub(5);
                    self.hovered_log_row = Some(log_bot);
                }
            }
            // Hover (no button held): track row for single-line highlight.
            MouseEventKind::Moved => {
                self.hovered_log_row = Some(mouse.row);
            }
            // Drag (left button held): extend the selection range.
            MouseEventKind::Drag(MouseButton::Left) => {
                self.hovered_log_row = Some(mouse.row);
            }
            // Left button released: copy single line or selected range by log index.
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(start_idx) = self.drag_start_idx.take() {
                    let end_row = self.hovered_log_row.unwrap_or(1);
                    let end_idx = self.log_idx_at_row(end_row).unwrap_or(start_idx);
                    let (top, bot) = (start_idx.min(end_idx), start_idx.max(end_idx));
                    self.copy_log_range_by_idx(top, bot);
                }
            }
            // Right-click or middle-click: copy the single line under the cursor.
            MouseEventKind::Down(MouseButton::Right | MouseButton::Middle) => {
                if let Some(idx) = self.log_idx_at_row(mouse.row) {
                    self.copy_log_range_by_idx(idx, idx);
                }
            }
            _ => {}
        }
    }

    /// Copy log lines by index range (inclusive). Works correctly across scroll positions.
    fn copy_log_range_by_idx(&mut self, top_idx: usize, bot_idx: usize) {
        let lines: Vec<String> = (top_idx..=bot_idx)
            .filter_map(|i| self.logs.get(i))
            .map(|r| format!("{} {} {}", r.timestamp, r.level.trim(), r.message))
            .collect();
        if lines.is_empty() { return; }
        let count = lines.len();
        let text = lines.join("\n");
        if let Ok(mut cb) = arboard::Clipboard::new() {
            if cb.set_text(text).is_ok() {
                self.copy_hint_msg = if count == 1 {
                    " Copied!".to_string()
                } else {
                    format!(" Copied {} lines!", count)
                };
                self.copy_hint_ticks = 10; // ~2 s at 200 ms/tick
            }
        }
    }

    /// Convert a terminal row to the index of the log entry rendered there,
    /// or `None` if the row is outside the log area.
    fn log_idx_at_row(&self, row: u16) -> Option<usize> {
        let log_area_top: u16 = 1;
        let log_area_bottom: u16 = self.term_area.height.saturating_sub(4);
        if row < log_area_top || row >= log_area_bottom { return None; }
        let line_idx = (row - log_area_top) as usize;
        let total = self.logs.len();
        let visible_height = (log_area_bottom - log_area_top) as usize;
        let start = if total > visible_height && visible_height > 0 {
            let max_offset = total - visible_height;
            max_offset - self.log_scroll.min(max_offset)
        } else { 0 };
        let idx = start + line_idx;
        if idx < total { Some(idx) } else { None }
    }

    /// Convert a log index to the terminal row it occupies in the current view,
    /// or `None` if the entry is scrolled out of the visible area.
    fn log_idx_to_screen_row(&self, idx: usize) -> Option<u16> {
        let log_area_top: u16 = 1;
        let log_area_bottom: u16 = self.term_area.height.saturating_sub(4);
        let total = self.logs.len();
        let visible_height = (log_area_bottom - log_area_top) as usize;
        let start = if total > visible_height && visible_height > 0 {
            let max_offset = total - visible_height;
            max_offset - self.log_scroll.min(max_offset)
        } else { 0 };
        if idx < start || idx >= start + visible_height { return None; }
        Some(log_area_top + (idx - start) as u16)
    }

    /// Return the index of the first log entry visible in the current view.
    fn first_visible_log_idx(&self) -> usize {
        let log_area_top: u16 = 1;
        let log_area_bottom: u16 = self.term_area.height.saturating_sub(4);
        let total = self.logs.len();
        let visible_height = (log_area_bottom - log_area_top) as usize;
        if total > visible_height && visible_height > 0 {
            let max_offset = total - visible_height;
            max_offset - self.log_scroll.min(max_offset)
        } else { 0 }
    }

    async fn handle_running_key(&mut self, key: crossterm::event::KeyEvent) {
        // Route to popup handler when a popup is open.
        if self.popup.is_some() {
            self.handle_popup_key(key).await;
            return;
        }

        let ac_open = !self.ac_matches.is_empty();

        match key.code {
            KeyCode::Esc => {
                self.input.clear();
                self.update_autocomplete();
            }

            // Up/Down: navigate autocomplete when open, scroll log otherwise.
            KeyCode::Up => {
                if ac_open {
                    self.ac_idx = self.ac_idx.saturating_sub(1);
                } else {
                    self.log_scroll = self.log_scroll.saturating_add(1);
                    self.auto_scroll = false;
                }
            }
            KeyCode::Down => {
                if ac_open {
                    self.ac_idx = (self.ac_idx + 1).min(self.ac_matches.len().saturating_sub(1));
                } else {
                    self.log_scroll = self.log_scroll.saturating_sub(1);
                    if self.log_scroll == 0 {
                        self.auto_scroll = true;
                    }
                }
            }

            // Tab: accept the selected suggestion (complete input, don't submit).
            KeyCode::Tab if ac_open => {
                let cmd = COMMANDS[self.ac_matches[self.ac_idx]].0.to_string();
                self.input = TextInput::new(cmd);
                self.update_autocomplete();
            }

            // Enter: accept selected suggestion + submit; or submit raw input.
            KeyCode::Enter => {
                let cmd = if ac_open {
                    COMMANDS[self.ac_matches[self.ac_idx]].0.to_string()
                } else {
                    self.input.value.trim().to_string()
                };
                self.input.clear();
                self.update_autocomplete();
                if !cmd.is_empty() {
                    self.handle_command(&cmd).await;
                }
            }

            KeyCode::Left => { self.input.move_left(); }
            KeyCode::Right => { self.input.move_right(); }
            KeyCode::Home => { self.input.home(); }
            KeyCode::End => { self.input.end(); }

            KeyCode::Backspace => {
                self.input.backspace();
                self.update_autocomplete();
            }

            KeyCode::Delete => {
                self.input.delete();
                self.update_autocomplete();
            }

            // Ctrl+U: check for / install update.
            // Guard must appear before the bare KeyCode::Char(c) arm or it is shadowed.
            // Uses ASCII control code 0x15 — layout-independent, never intercepted by OS.
            KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                self.trigger_update();
            }

            KeyCode::Char(c) => {
                self.input.insert_char(c);
                self.update_autocomplete();
            }

            KeyCode::PageUp => {
                self.log_scroll = self.log_scroll.saturating_add(10);
                self.auto_scroll = false;
            }
            KeyCode::PageDown => {
                self.log_scroll = self.log_scroll.saturating_sub(10);
                if self.log_scroll == 0 {
                    self.auto_scroll = true;
                }
            }

            _ => {}
        }
    }

    /// Recompute `ac_matches` from the current `input`.
    ///
    /// Shows all commands when the user has only typed `/`, then narrows
    /// as they type more. Clears when input is empty or lacks a `/` prefix.
    fn update_autocomplete(&mut self) {
        self.ac_matches.clear();
        self.ac_idx = 0;

        if !self.input.value.starts_with('/') {
            return;
        }

        let prefix = self.input.value.as_str();
        for (i, &(cmd, _)) in COMMANDS.iter().enumerate() {
            if cmd.starts_with(prefix) {
                self.ac_matches.push(i);
            }
        }

        // If only one exact match remains and input IS the command, clear
        // the list so it doesn't obscure the screen on a completed word.
        if self.ac_matches.len() == 1 && COMMANDS[self.ac_matches[0]].0 == prefix {
            self.ac_matches.clear();
        }
    }

    /// Show the appropriate update popup. If already downloading, logs a message.
    fn trigger_update(&mut self) {
        if self.update_in_progress {
            self.log_push("Update already in progress.".to_string());
            return;
        }
        match &self.update_available {
            None => {
                self.popup = Some(PopupKind::UpdateNotAvailable);
            }
            Some(v) => {
                self.popup = Some(PopupKind::UpdateConfirm { version: v.clone() });
            }
        }
    }

    /// Start the binary download after the user confirmed in the popup.
    fn confirm_update(&mut self) {
        let version = match &self.update_available {
            Some(v) => v.clone(),
            None => return,
        };
        let Some(tx) = &self.update_trigger_tx else { return };
        self.update_in_progress = true;
        let _ = tx.try_send(());
        self.log_push(format!("Starting update to v{}...", version));
    }

    async fn handle_command(&mut self, cmd: &str) {
        match cmd {
            "/qr" => {
                if !self.transport_up {
                    // Transport is down — show an error instead of a stale/empty QR.
                    self.popup = Some(PopupKind::TransportError);
                } else {
                    // Clear the stale timestamp so the popup shows no countdown
                    // until the fresh code arrives (avoids a brief "renewing…" flash).
                    self.pairing_received_at = None;
                    self.qr_visible.store(true, Ordering::Relaxed);
                    self.popup = Some(PopupKind::QrCode { text_mode: false });
                }
            }
            "/quit" | "/exit" => {
                self.quit = true;
                self.auto_retry = false;
            }
            "/transport" => {
                // Show transport picker; the running bridge stays up until the
                // user confirms a transport, then finish_wizard() stops the old
                // bridge and waits for BridgeStopped before starting the new one.
                self.auto_retry = false;
                let active = self.selected_transport.as_deref();
                let reconnect_wizard = WizardState::for_reconnect(&self.config, active);
                self.wizard = Some(reconnect_wizard);
                self.screen = Screen::Wizard;
                self.needs_clear = true;
            }
            "/push" => {
                let active = push_active_index(&self.config);
                self.popup = Some(PopupKind::PushConfig {
                    step: PushPopupStep::Menu { selected: active, active },
                });
            }
            "/keep-alive" => {
                self.toggle_keep_alive();
            }
            "/debug" => {
                self.toggle_debug_mode();
            }
            "/agent" => {
                // Open Configure Agent with the current command pre-filled.
                let current = self.config.agent_command.clone().unwrap_or_default();
                // Suppress QR auto-open: only the agent subprocess is restarted;
                // the pairing URL is unchanged so paired clients reconnect on their own.
                self.agent_only_restart = true;
                self.wizard = Some(WizardState {
                    step: WizardStep::ConfigureAgent { input: TextInput::new(current) },
                    reconnect_mode: false,
                    cancelable: true,
                    came_through_push_menu: false,
                });
                self.screen = Screen::Wizard;
                self.needs_clear = true;
            }
            "/rotate-token" => {
                self.popup = Some(PopupKind::RotateToken);
            }
            other => {
                self.log_push(format!("Unknown command: {other}  (type / for autocomplete)"));
            }
        }
    }

    fn fire_test_push(&mut self) {
        let push_cfg = match self.config.effective_push_relay() {
            Some(p) if !p.url.is_empty() && !p.client_id.is_empty() => p.clone(),
            _ => return,
        };
        let agent_id = Some(self.config.agent_id.clone()).filter(|s| !s.is_empty());
        let device_id = crate::device_id::get_device_id();
        let event_tx = self.event_tx.clone();
        let event_tx_bs = self.event_tx.clone();
        tokio::spawn(async move {
            use crate::push::PushRelayClient;
            let client = PushRelayClient::new(push_cfg.url.clone())
                .with_jwt_credentials(push_cfg.token_url.clone(), push_cfg.client_id.clone(), push_cfg.client_secret.clone())
                .with_agent_id(agent_id)
                .with_binding_secret(push_cfg.binding_secret.clone())
                .with_device_id(device_id)
                .with_binding_secret_callback(move |secret| {
                    let _ = event_tx_bs.try_send(AppEvent::BindingSecretReceived(secret));
                });
            let result = client.notify("test").await.map_err(|e| e.to_string());
            // Yield briefly so all trace-level logs emitted during the push operation
            // have time to reach the event channel before the result message is enqueued.
            // Without this, the result INFO line can appear mid-flood of trace records.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let _ = event_tx.send(AppEvent::TestPushResult(result)).await;
        });
        self.log_push("Verifying push configuration — sending a test notification...".to_string());
    }

    fn fire_diagnose(&mut self) {
        let agent_command = match self.config.agent_command.clone() {
            Some(cmd) if !cmd.is_empty() => cmd,
            _ => {
                self.popup = Some(PopupKind::DiagnoseResult {
                    output: "No agent command configured. Cannot run diagnostics.".into(),
                    scroll: 0,
                    is_error: true,
                });
                return;
            }
        };
        let event_tx = self.event_tx.clone();
        let config_dir = CommonConfig::config_dir();

        self.popup = Some(PopupKind::DiagnoseRunning);
        self.log_push("Starting diagnostics — spawning AI agent...".to_string());

        tokio::spawn(async move {
            let result = crate::diagnose::run_diagnose_session(agent_command, config_dir).await;
            let _ = event_tx.send(AppEvent::DiagnoseResult(result)).await;
        });
    }

    async fn handle_popup_key(&mut self, key: crossterm::event::KeyEvent) {
        match self.popup.clone() {
            Some(PopupKind::DebugMenu { selected }) => {
                match key.code {
                    KeyCode::Up => {
                        self.popup = Some(PopupKind::DebugMenu { selected: selected.saturating_sub(1) });
                    }
                    KeyCode::Down => {
                        self.popup = Some(PopupKind::DebugMenu { selected: (selected + 1).min(1) });
                    }
                    KeyCode::Enter => {
                        if selected == 0 {
                            self.close_popup();
                        } else {
                            self.fire_diagnose();
                        }
                    }
                    KeyCode::Esc => {
                        self.close_popup();
                    }
                    _ => {}
                }
            }
            Some(PopupKind::DiagnoseRunning) => {
                if key.code == KeyCode::Esc {
                    self.close_popup();
                }
            }
            Some(PopupKind::DiagnoseResult { scroll, output, is_error }) => {
                match key.code {
                    KeyCode::Up => {
                        self.popup = Some(PopupKind::DiagnoseResult {
                            output,
                            scroll: scroll.saturating_sub(1),
                            is_error,
                        });
                    }
                    KeyCode::Down => {
                        self.popup = Some(PopupKind::DiagnoseResult {
                            output,
                            scroll: scroll + 1,
                            is_error,
                        });
                    }
                    KeyCode::Esc | KeyCode::Char('q') => {
                        self.close_popup();
                    }
                    _ => {}
                }
            }
            Some(PopupKind::PushConfig { step }) => {
            self.handle_push_popup_key(key, step).await;
        }
        Some(PopupKind::QrCode { text_mode }) => {
            match key.code {
                KeyCode::Esc | KeyCode::Enter => self.close_popup(),
                // [T] from QR mode → text mode
                KeyCode::Char('t') | KeyCode::Char('T') if !text_mode => {
                    self.popup = Some(PopupKind::QrCode { text_mode: true });
                }
                // [Q] from text mode → QR mode
                KeyCode::Char('q') | KeyCode::Char('Q') if text_mode => {
                    self.popup = Some(PopupKind::QrCode { text_mode: false });
                }
                // Number keys 1–9: copy the Nth copyable field by keyboard in text mode
                KeyCode::Char(c) if text_mode && c.is_ascii_digit() && c != '0' => {
                    let idx = (c as usize).saturating_sub('1' as usize);
                    if let Some(url) = self.pairing_url.clone() {
                        let fields = crate::tui::widgets::qr_popup::parse_pairing_fields(&url);
                        let copyable: Vec<_> = fields.iter().filter(|f| f.copyable).collect();
                        if let Some(field) = copyable.get(idx) {
                            if let Ok(mut cb) = arboard::Clipboard::new() {
                                let _ = cb.set_text(&field.value);
                                self.copy_hint_msg = format!("Copied {}!", field.label);
                                self.copy_hint_ticks = 10;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Some(PopupKind::RotateToken) => {
            match key.code {
                KeyCode::Enter => {
                    self.close_popup();
                    self.config.auth_token = CommonConfig::generate_auth_token();
                    if let Err(e) = self.config.save() {
                        self.log_push_warn(format!("Failed to save rotated token: {e}"));
                    } else {
                        self.log_push("Auth token rotated — reconnecting all transports.".to_string());
                        self.trigger_restart();
                    }
                }
                KeyCode::Esc => {
                    self.close_popup();
                }
                _ => {}
            }
        }
        Some(PopupKind::UpdateNotAvailable) => {
            if key.code == KeyCode::Esc || key.code == KeyCode::Enter {
                self.close_popup();
            }
        }
        Some(PopupKind::UpdateConfirm { .. }) => {
            match key.code {
                KeyCode::Enter => {
                    self.close_popup();
                    self.confirm_update();
                }
                KeyCode::Esc => {
                    self.close_popup();
                }
                _ => {}
            }
        }
        _ => {
            if key.code == KeyCode::Esc || key.code == KeyCode::Enter {
                self.close_popup();
            }
        }
        }
    }

    async fn handle_push_popup_key(&mut self, key: crossterm::event::KeyEvent, step: PushPopupStep) {
        match step {
            PushPopupStep::Menu { selected, active } => match key.code {
                KeyCode::Up => {
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::Menu { selected: selected.saturating_sub(1), active },
                    });
                }
                KeyCode::Down => {
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::Menu { selected: (selected + 1).min(2), active },
                    });
                }
                KeyCode::Enter => match selected {
                    0 => {
                        // No Push — record the selection but keep credentials intact
                        // so the user can re-enable without re-entering them.
                        self.config.push_selection = Some(PushSelection::None);
                        let _ = self.config.save();
                        self.push_status = PushStatus::Disabled;
                        self.log_push("Push disabled. Messages are still buffered until the client reconnects.".to_string());
                        self.close_popup();
                    }
                    1 => {
                        // Aptove — pre-populate from aptove_push_relay if present
                        let (cid, csec) = match &self.config.aptove_push_relay {
                            Some(pr) => (TextInput::new(pr.client_id.clone()), TextInput::new(pr.client_secret.clone())),
                            None => (TextInput::default(), TextInput::default()),
                        };
                        self.popup = Some(PopupKind::PushConfig {
                            step: PushPopupStep::AptoveForm { fields: [cid, csec], field_idx: 0, error: None },
                        });
                    }
                    _ => {
                        // Self Managed — pre-populate from custom_push_relay if present.
                        // Field order: [token_url, push_url, client_id, client_secret] matching label order.
                        let (tu, pu, cid, csec) = match &self.config.custom_push_relay {
                            Some(pr) => (TextInput::new(pr.token_url.clone()), TextInput::new(pr.url.clone()), TextInput::new(pr.client_id.clone()), TextInput::new(pr.client_secret.clone())),
                            None => (TextInput::default(), TextInput::default(), TextInput::default(), TextInput::default()),
                        };
                        self.popup = Some(PopupKind::PushConfig {
                            step: PushPopupStep::SelfManagedForm { fields: [tu, pu, cid, csec], field_idx: 0, error: None },
                        });
                    }
                }
                KeyCode::Esc => { self.close_popup(); }
                _ => {}
            },

            PushPopupStep::AptoveForm { mut fields, field_idx, .. } => match key.code {
                KeyCode::Char(c) => {
                    fields[field_idx].insert_char(c);
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Backspace => {
                    fields[field_idx].backspace();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Delete => {
                    fields[field_idx].delete();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Left => {
                    fields[field_idx].move_left();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Right => {
                    fields[field_idx].move_right();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Home => {
                    fields[field_idx].home();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::End => {
                    fields[field_idx].end();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Up => {
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx: field_idx.saturating_sub(1), error: None },
                    });
                }
                KeyCode::Down => {
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::AptoveForm { fields, field_idx: (field_idx + 1).min(1), error: None },
                    });
                }
                KeyCode::Enter => {
                    if field_idx < 1 {
                        self.popup = Some(PopupKind::PushConfig {
                            step: PushPopupStep::AptoveForm { fields, field_idx: field_idx + 1, error: None },
                        });
                    } else {
                        let client_id = fields[0].value.trim().to_string();
                        let client_secret = fields[1].value.trim().to_string();
                        if client_id.is_empty() || client_secret.is_empty() {
                            self.popup = Some(PopupKind::PushConfig {
                                step: PushPopupStep::AptoveForm {
                                    fields, field_idx,
                                    error: Some("Client ID and Secret are required.".to_string()),
                                },
                            });
                        } else {
                            let binding_secret = self.config.aptove_push_relay.as_ref()
                                .filter(|p| p.client_id == client_id)
                                .and_then(|p| p.binding_secret.clone());
                            self.config.aptove_push_relay = Some(PushRelayConfig {
                                url: "https://push.aptove.com".to_string(),
                                token_url: "https://token.aptove.com".to_string(),
                                client_id,
                                client_secret,
                                binding_secret,
                            });
                            self.config.push_selection = Some(PushSelection::Aptove);
                            let _ = self.config.save();
                            self.log_push("Aptove push service configured.".to_string());
                            self.close_popup();
                            self.fire_test_push();
                        }
                    }
                }
                KeyCode::Esc => {
                    let active = push_active_index(&self.config);
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::Menu { selected: 1, active },
                    });
                }
                _ => {}
            },

            PushPopupStep::SelfManagedForm { mut fields, field_idx, .. } => match key.code {
                KeyCode::Char(c) => {
                    fields[field_idx].insert_char(c);
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Backspace => {
                    fields[field_idx].backspace();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Delete => {
                    fields[field_idx].delete();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Left => {
                    fields[field_idx].move_left();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Right => {
                    fields[field_idx].move_right();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Home => {
                    fields[field_idx].home();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::End => {
                    fields[field_idx].end();
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx, error: None },
                    });
                }
                KeyCode::Up => {
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx: field_idx.saturating_sub(1), error: None },
                    });
                }
                KeyCode::Down => {
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::SelfManagedForm { fields, field_idx: (field_idx + 1).min(3), error: None },
                    });
                }
                KeyCode::Enter => {
                    if field_idx < 3 {
                        self.popup = Some(PopupKind::PushConfig {
                            step: PushPopupStep::SelfManagedForm { fields, field_idx: field_idx + 1, error: None },
                        });
                    } else {
                        let token_url = fields[0].value.trim().to_string();
                        let push_url  = fields[1].value.trim().to_string();
                        let client_id = fields[2].value.trim().to_string();
                        let client_secret = fields[3].value.trim().to_string();
                        if push_url.is_empty() || token_url.is_empty() || client_id.is_empty() || client_secret.is_empty() {
                            self.popup = Some(PopupKind::PushConfig {
                                step: PushPopupStep::SelfManagedForm {
                                    fields, field_idx,
                                    error: Some("All fields are required.".to_string()),
                                },
                            });
                        } else {
                            let binding_secret = self.config.custom_push_relay.as_ref()
                                .filter(|p| p.client_id == client_id)
                                .and_then(|p| p.binding_secret.clone());
                            self.config.custom_push_relay = Some(PushRelayConfig {
                                url: push_url,
                                token_url,
                                client_id,
                                client_secret,
                                binding_secret,
                            });
                            self.config.push_selection = Some(PushSelection::Custom);
                            let _ = self.config.save();
                            self.log_push("Self-managed push service configured.".to_string());
                            self.close_popup();
                            self.fire_test_push();
                        }
                    }
                }
                KeyCode::Esc => {
                    let active = push_active_index(&self.config);
                    self.popup = Some(PopupKind::PushConfig {
                        step: PushPopupStep::Menu { selected: 2, active },
                    });
                }
                _ => {}
            },
        }
    }

    fn toggle_keep_alive(&mut self) {
        self.config.keep_alive = !self.config.keep_alive;
        if self.config.keep_alive {
            self.keepalive = keepawake::Builder::default()
                .display(true)
                .idle(true)
                .sleep(true)
                .create()
                .ok();
            if self.keepalive.is_some() {
                self.log_push("Keep-alive enabled — idle sleep prevented. Screen can still lock normally.".to_string());
            } else {
                self.log_push_warn(
                    "Keep-alive enabled but guard creation failed — system may still sleep. \
                     On Linux, systemd-inhibit or a D-Bus session is required. \
                     On Windows, check Group Policy power settings."
                    .to_string(),
                );
            }
        } else {
            self.keepalive = None;
            self.log_push("Keep-alive disabled — system may sleep normally.".to_string());
        }
        let _ = self.config.save();
    }

    fn toggle_debug_mode(&mut self) {
        self.config.debug_mode = !self.config.debug_mode;
        let level: u8 = if self.config.debug_mode { 4 } else { 3 };
        self.log_level_arc.store(level, Ordering::Relaxed);
        crate::file_log_layer::set_log_ai_message_content(self.config.debug_mode);
        let _ = self.config.save();
        if self.config.debug_mode {
            self.popup = Some(PopupKind::DebugMenu { selected: 0 });
        } else {
            self.log_push("DEBUG mode OFF — debug logs hidden, AI content no longer logged.".to_string());
        }
    }

    fn handle_bridge_event(&mut self, event: BridgeEvent) {
        match event {
            BridgeEvent::TransportUp { name, addr } => {
                self.transport_name = name.clone();
                self.transport_addr = addr.clone();
                self.transport_up = true;
                self.log_push(format!("Transport up: {} — {}", name, addr));
                // Clear transport error state and dismiss error popup on successful connect.
                if self.bridge_error.is_some() {
                    self.bridge_error = None;
                    if matches!(self.popup, Some(PopupKind::TransportError)) {
                        self.popup = None;
                        self.needs_clear = true;
                    }
                }
                if self.retry_count > 0 {
                    self.log_push(format!("Transport available after {} retries.", self.retry_count));
                }
                self.retry_count = 0;
            }
            BridgeEvent::TransportDown { name } => {
                self.transport_up = false;
                self.log_push_warn(format!("Transport down: {}", name));
            }
            BridgeEvent::ClientConnected { session_id } => {
                self.log_push(format!("Client connected (session {})", session_id));
            }
            BridgeEvent::ClientDisconnected { session_id } => {
                self.log_push(format!("Client disconnected (session {})", session_id));
            }
            BridgeEvent::PortConflictResolved { old_port, new_port } => {
                self.log_push_warn(format!(
                    "Port {} was in use — switched to {}. Re-scan the QR code on your phone to reconnect.",
                    old_port, new_port
                ));
                // Auto-open QR popup when PairingUrlReady arrives so the user
                // can re-pair immediately without typing /qr.
                self.show_qr_on_ready = true;
            }
            BridgeEvent::PairingCompleted => {
                self.log_push("Pairing completed.".to_string());
                // Close the QR popup automatically when the mobile app has paired.
                if matches!(self.popup, Some(PopupKind::QrCode { .. })) {
                    self.qr_visible.store(false, Ordering::Relaxed);
                    self.popup = None;
                    self.needs_clear = true;
                }
            }
            BridgeEvent::PairingUrlReady { url, transport } => {
                debug!("Pairing URL ready for transport: {}", transport);
                self.pairing_url = Some(url.clone());
                self.pairing_received_at = Some(std::time::Instant::now());
                // Pre-render QR string.
                if let Ok(qr) = crate::qr::render_qr_code(&url) {
                    self.qr_string = Some(qr);
                }
                // Auto-open QR popup after wizard completion so the user can
                // pair their mobile client immediately.
                if self.show_qr_on_ready {
                    self.show_qr_on_ready = false;
                    self.qr_visible.store(true, Ordering::Relaxed);
                    self.popup = Some(PopupKind::QrCode { text_mode: false });
                }
            }
            BridgeEvent::AgentSpawned { command } => {
                self.log_push(format!("Agent spawned: {}", command));
            }
            BridgeEvent::AgentExited => {
                self.log_push_warn("Agent process exited.".to_string());
            }
            BridgeEvent::TlsFingerprint { fingerprint } => {
                self.tls_fingerprint = Some(fingerprint.clone());
                self.log_push(format!("TLS fingerprint: {}", fingerprint));
            }
            BridgeEvent::PushRegistered => {
                self.log_push("Push token registered.".to_string());
            }
            BridgeEvent::PushNotified => {
                self.push_status = PushStatus::Ok;
            }
            BridgeEvent::PushFailed => {
                self.push_status = PushStatus::Error;
                self.log_push_warn("Push notification delivery failed.".to_string());
            }
            BridgeEvent::BridgeStopped => {
                // Clear the sender unconditionally. If the bridge died on its
                // own (e.g. transport error), this prevents finish_wizard() from
                // seeing a stale sender and waiting for a BridgeStopped that
                // will never arrive.
                self.bridge_shutdown = None;
                self.agent_update_tx = None;
                self.transport_up = false;
                self.log_push("Bridge stopped.".to_string());
                // If finish_wizard() asked us to restart after the old bridge
                // fully releases its lock, do it now.
                if self.restart_pending && self.wizard.is_none() {
                    self.restart_pending = false;
                    self.retry_count = 0;
                    self.start_bridge();
                } else if self.auto_retry && self.bridge_error.is_some() && self.wizard.is_none() && !self.quit {
                    if self.retry_count == 0 {
                        self.log_push_warn(format!(
                            "Transport unavailable — retrying every {}s...",
                            RETRY_INTERVAL_SECS
                        ));
                    }
                    self.retry_count += 1;
                    let tx = self.event_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(RETRY_INTERVAL_SECS)).await;
                        let _ = tx.send(AppEvent::RetryBridge).await;
                    });
                }
            }
            BridgeEvent::BridgeError { message } => {
                use crate::tui::events::LogRecord;
                let now = chrono::Local::now();
                self.logs.push(LogRecord {
                    timestamp: now.format("%H:%M:%S").to_string(),
                    level: "ERROR".to_string(),
                    message: message.to_string(),
                });
                if self.auto_scroll {
                    self.log_scroll = 0;
                }
                self.bridge_error = Some(message);
                // Don't auto-open QR for a failed transport.
                self.show_qr_on_ready = false;
                // If QR popup is open, replace it with the transport error notice.
                if matches!(self.popup, Some(PopupKind::QrCode { .. })) {
                    self.qr_visible.store(false, Ordering::Relaxed);
                    self.popup = Some(PopupKind::TransportError);
                    self.needs_clear = true;
                }
            }
        }
    }

    fn log_push(&mut self, msg: String) {
        use crate::tui::events::LogRecord;
        let now = chrono::Local::now();
        self.logs.push(LogRecord {
            timestamp: now.format("%H:%M:%S").to_string(),
            level: "INFO ".to_string(),
            message: msg,
        });
        if self.auto_scroll {
            self.log_scroll = 0;
        }
    }

    fn log_push_warn(&mut self, msg: String) {
        use crate::tui::events::LogRecord;
        let now = chrono::Local::now();
        self.logs.push(LogRecord {
            timestamp: now.format("%H:%M:%S").to_string(),
            level: "WARN ".to_string(),
            message: msg,
        });
        if self.auto_scroll {
            self.log_scroll = 0;
        }
    }

}


/// Returns 0 = No Push, 1 = Aptove, 2 = Self Managed.
fn push_active_index(config: &CommonConfig) -> usize {
    match &config.push_selection {
        Some(crate::common_config::PushSelection::Aptove) => 1,
        Some(crate::common_config::PushSelection::Custom) => 2,
        _ => 0,
    }
}

