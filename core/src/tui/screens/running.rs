use ratatui::{
    layout::{Constraint, Direction, Layout},
    Frame,
};

use crate::tui::{
    events::LogRecord,
    widgets::{
        input_bar::{render_input_bar, AutocompleteState},
        log_panel::render_log_panel,
        status_bar::{render_status_bar, PushStatus, TransportState},
    },
};


pub struct RunningState<'a> {
    pub transport_name: String,
    pub transport_addr: String,
    pub transport_up: bool,
    pub push_status: PushStatus,
    pub keep_alive: bool,
    pub debug_mode: bool,
    pub cwd: String,
    /// Brief message shown in the log indicator row (e.g. "✓ Copied!").
    pub copy_hint: Option<&'a str>,
    /// New version string when an update is available (e.g. "1.4.1"), else None.
    pub update_available: Option<&'a str>,
}

pub fn render_running(
    frame: &mut Frame,
    state: &RunningState<'_>,
    logs: &[LogRecord],
    log_scroll: usize,
    log_highlight: Option<(u16, u16)>,
    input: &crate::tui::text_input::TextInput,
    version: &str,
    autocomplete: Option<&AutocompleteState<'_>>,
) {
    let area = frame.area();

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),    // log panel
            Constraint::Length(3), // input bar
            Constraint::Length(1), // status bar
        ])
        .split(area);

    let transports = vec![TransportState {
        name: state.transport_name.clone(),
        addr: state.transport_addr.clone(),
        up: state.transport_up,
    }];
    render_log_panel(frame, chunks[0], logs, log_scroll, log_highlight, state.copy_hint);
    render_input_bar(frame, chunks[1], input, "Type / for commands", autocomplete);
    render_status_bar(frame, chunks[2], version, &transports, &state.push_status, state.keep_alive, state.debug_mode, &state.cwd, state.update_available);
}
