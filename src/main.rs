use std::io;
use std::time::Duration;
use anyhow::Result;
use chrono::{Local, TimeZone, Utc};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::{Backend, CrosstermBackend},
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
    Frame, Terminal,
};
use tokio::sync::mpsc;
use tonic::transport::{Channel, Endpoint};

pub mod command {
    tonic::include_proto!("command");
}

use command::command_service_client::CommandServiceClient;
use command::{Command, GetCommandsRequest};

const ANTTP_ADDRESS: &str = "http://localhost:18887";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The limit on a whole refresh, including connecting.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The command list, or the reason it couldn't be refreshed.
type RefreshResult = Result<Vec<Command>, String>;

#[derive(Debug, PartialEq, Eq)]
enum ConnectionState {
    Connecting,
    Connected,
    Disconnected { error: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FilterMode {
    Default,   // Waiting or Running
    Waiting,
    Running,
    Completed,
    Aborted,
    Failed,
    All,
}

/// The command shown in the details window, as last reported by AntTP.
struct CommandDetails {
    command: Command,
    last_seen_ms: u64,
    listed: bool,
}

impl CommandDetails {
    /// The time to measure durations against, which stops once the command is no longer listed.
    fn as_of_ms(&self, now_ms: u64) -> u64 {
        if self.listed { now_ms } else { self.last_seen_ms }
    }
}

struct App {
    commands: Vec<Command>,
    /// The selected row, which is derived from `selected_id` whenever the list changes.
    table_state: TableState,
    selected_id: Option<String>,
    filter_mode: FilterMode,
    details: Option<CommandDetails>,
    connection: ConnectionState,
    last_refresh_ms: Option<u64>,
}

impl App {
    fn new() -> App {
        App {
            commands: Vec::new(),
            table_state: TableState::default(),
            selected_id: None,
            filter_mode: FilterMode::Default,
            details: None,
            connection: ConnectionState::Connecting,
            last_refresh_ms: None,
        }
    }

    fn filtered_commands(&self) -> Vec<&Command> {
        self.commands
            .iter()
            .filter(|c| {
                let state = c.state.to_ascii_lowercase();
                match self.filter_mode {
                    FilterMode::Default => state == "waiting" || state == "running",
                    FilterMode::Waiting => state == "waiting",
                    FilterMode::Running => state == "running",
                    FilterMode::Completed => state == "completed",
                    FilterMode::Aborted => state == "aborted",
                    FilterMode::Failed => state == "failed",
                    FilterMode::All => true,
                }
            })
            .collect()
    }

    /// Selects the given row, limited to the last one, or nothing if the list is empty.
    fn select_row(&mut self, row: usize) {
        let filtered = self.filtered_commands();
        let row = row.min(filtered.len().saturating_sub(1));
        let id = filtered.get(row).map(|c| c.id.clone());
        self.table_state.select(id.as_ref().map(|_| row));
        self.selected_id = id;
    }

    /// Moves the selected row to wherever the selected command now is. If it has left the list,
    /// `fallback_row` is selected instead.
    fn sync_selection(&mut self, fallback_row: usize) {
        let Some(id) = &self.selected_id else {
            self.table_state.select(None);
            return;
        };
        let row = self.filtered_commands().iter().position(|c| c.id == *id);
        self.select_row(row.unwrap_or(fallback_row));
    }

    /// Changes the filter, keeping the selected command if it is still shown, or else selecting
    /// the first row.
    fn set_filter(&mut self, filter_mode: FilterMode) {
        self.filter_mode = filter_mode;
        if self.selected_id.is_some() {
            self.sync_selection(0);
        } else {
            self.select_row(0);
        }
    }

    fn next(&mut self) {
        let count = self.filtered_commands().len();
        let i = match self.table_state.selected() {
            Some(i) => {
                if i + 1 >= count {
                    0
                } else {
                    i + 1
                }
            }
            None => 0,
        };
        self.select_row(i);
    }

    fn previous(&mut self) {
        let count = self.filtered_commands().len();
        let i = match self.table_state.selected() {
            Some(i) => {
                if i == 0 {
                    count.saturating_sub(1)
                } else {
                    i - 1
                }
            }
            None => 0,
        };
        self.select_row(i);
    }

    fn open_details(&mut self, now_ms: u64) {
        let Some(id) = &self.selected_id else { return };
        let last_seen_ms = self.as_of_ms(now_ms);
        self.details = self.commands.iter().find(|c| c.id == *id).map(|c| CommandDetails {
            command: c.clone(),
            last_seen_ms,
            listed: true,
        });
    }

    /// Replaces the command list, keeping the selection and details on the same commands.
    fn apply_commands(&mut self, commands: Vec<Command>, now_ms: u64) {
        self.commands = commands;
        self.sync_selection(self.table_state.selected().unwrap_or(0));

        // Uses the full list, so that the details stay open when the command is filtered out
        if let Some(details) = &mut self.details {
            match self.commands.iter().find(|c| c.id == details.command.id) {
                Some(command) => {
                    details.command = command.clone();
                    details.last_seen_ms = now_ms;
                    details.listed = true;
                }
                None => details.listed = false,
            }
        }
    }

    /// Updates the list and connection state. If the refresh failed, the last known commands stay.
    fn apply_refresh(&mut self, result: RefreshResult, now_ms: u64) {
        match result {
            Ok(commands) => {
                self.connection = ConnectionState::Connected;
                self.last_refresh_ms = Some(now_ms);
                self.apply_commands(commands, now_ms);
            }
            Err(error) => self.connection = ConnectionState::Disconnected { error },
        }
    }

    fn is_out_of_date(&self) -> bool {
        self.last_refresh_ms.is_some() && self.connection != ConnectionState::Connected
    }

    /// The time to measure durations against, which stops while the list is out of date.
    fn as_of_ms(&self, now_ms: u64) -> u64 {
        match self.last_refresh_ms {
            Some(last_refresh_ms) if self.is_out_of_date() => last_refresh_ms,
            _ => now_ms,
        }
    }

    fn status_line(&self) -> Paragraph<'static> {
        let (text, color) = match (&self.connection, self.last_refresh_ms) {
            (ConnectionState::Connecting, _) => {
                (format!("Connecting to {ANTTP_ADDRESS}..."), Color::Yellow)
            }
            (ConnectionState::Connected, _) => {
                (format!("Connected to {ANTTP_ADDRESS}"), Color::Green)
            }
            (ConnectionState::Disconnected { error }, None) => {
                (format!("Can't connect to {ANTTP_ADDRESS}: {error} - retrying"), Color::Red)
            }
            (ConnectionState::Disconnected { error }, Some(last_refresh_ms)) => (
                format!(
                    "OUT OF DATE - last refreshed {}: {error} - retrying",
                    format_local_time(last_refresh_ms),
                ),
                Color::Red,
            ),
        };
        Paragraph::new(format!(" {text}")).style(Style::default().fg(color))
    }
}

async fn fetch_commands(
    client: &mut CommandServiceClient<Channel>,
    request_timeout: Duration,
) -> RefreshResult {
    let request = client.get_commands(GetCommandsRequest {});
    match tokio::time::timeout(request_timeout, request).await {
        Ok(Ok(response)) => Ok(response.into_inner().commands),
        Ok(Err(status)) => Err(describe_error(&status)),
        Err(_) => Err(format!("no answer within {}s", request_timeout.as_secs_f32())),
    }
}

/// The underlying cause of an error, as tonic's own message is often just "transport error".
fn describe_error(status: &tonic::Status) -> String {
    let mut cause = std::error::Error::source(status);
    while let Some(source) = cause.and_then(|c| c.source()) {
        cause = Some(source);
    }
    match cause {
        Some(cause) => cause.to_string(),
        None if status.message().is_empty() => status.code().to_string(),
        None => status.message().to_string(),
    }
}

/// The wait before the next refresh, which gets longer after each consecutive failure.
fn refresh_delay(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 | 1 => 1,
        2 => 2,
        3 => 4,
        _ => 5,
    })
}

/// Refreshes the commands, one request at a time, until the receiver is dropped.
async fn refresh_loop(endpoint: Endpoint, results: mpsc::Sender<RefreshResult>) {
    // Connects when first used, and again after the connection is lost
    let channel = endpoint.connect_timeout(CONNECT_TIMEOUT).connect_lazy();
    let mut client = CommandServiceClient::new(channel);
    let mut failures = 0u32;
    loop {
        let result = fetch_commands(&mut client, REQUEST_TIMEOUT).await;
        failures = if result.is_ok() { 0 } else { failures.saturating_add(1) };
        if results.send(result).await.is_err() {
            return;
        }
        tokio::time::sleep(refresh_delay(failures)).await;
    }
}

fn current_time_ms() -> u64 {
    Utc::now().timestamp_millis() as u64
}

fn format_local_time(ms: u64) -> String {
    match Local.timestamp_millis_opt(ms as i64).single() {
        Some(time) => time.format("%H:%M:%S").to_string(),
        None => "-".to_string(),
    }
}

fn format_id(id: &str) -> String {
    if id.len() <= 6 {
        id.to_string()
    } else {
        format!("{}..{}", &id[..3], &id[id.len() - 3..])
    }
}

fn format_duration_ms(ms: u64) -> String {
    let secs = ms as f64 / 1000.0;
    format!("{secs:.3}")
}

fn compute_durations(waiting_at: Option<u64>, running_at: Option<u64>, terminated_at: Option<u64>, now_ms: u64) -> (String, String, String) {
    // Waiting duration
    let waiting_str = match waiting_at.filter(|w| *w > 0) {
        Some(w) => {
            // A command can finish without running, e.g. when it is aborted
            let end = running_at
                .filter(|r| *r > 0)
                .or(terminated_at.filter(|t| *t > 0))
                .unwrap_or(now_ms);
            let dur = end.saturating_sub(w);
            format_duration_ms(dur)
        }
        None => "-".to_string(),
    };

    // Running duration
    let running_str = match running_at.filter(|r| *r > 0) {
        Some(r) => {
            let end = terminated_at.filter(|t| *t > 0).unwrap_or(now_ms);
            let dur = end.saturating_sub(r);
            format_duration_ms(dur)
        }
        None => "-".to_string(),
    };

    // Finished ago (completed, aborted or failed)
    let finished_str = match terminated_at.filter(|t| *t > 0) {
        Some(t) => {
            let dur = now_ms.saturating_sub(t);
            format_duration_ms(dur)
        }
        None => "-".to_string(),
    };

    (waiting_str, running_str, finished_str)
}

#[tokio::main]
async fn main() -> Result<()> {
    // setup terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // create app and run it
    let (sender, mut results) = mpsc::channel(1);
    tokio::spawn(refresh_loop(Endpoint::from_static(ANTTP_ADDRESS), sender));
    let mut app = App::new();

    let res = run_app(&mut terminal, &mut app, &mut results);

    // restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    if let Err(err) = res {
        println!("{:?}", err)
    }

    Ok(())
}

fn run_app<B: Backend>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    results: &mut mpsc::Receiver<RefreshResult>,
) -> io::Result<()> {
    loop {
        // Never waits for AntTP, so that keys are always handled
        while let Ok(result) = results.try_recv() {
            app.apply_refresh(result, current_time_ms());
        }

        terminal.draw(|f| ui(f, app))?;

        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if app.details.is_some() {
                    match key.code {
                        KeyCode::Enter | KeyCode::Left | KeyCode::Backspace => {
                            app.details = None;
                        }
                        _ => {}
                    }
                    continue;
                }

                match key.code {
                    KeyCode::Char('q') => return Ok(()),
                    KeyCode::Down | KeyCode::Char('j') => app.next(),
                    KeyCode::Up | KeyCode::Char('k') => app.previous(),
                    KeyCode::Enter => app.open_details(current_time_ms()),
                    KeyCode::Char('w') => app.set_filter(FilterMode::Waiting),
                    KeyCode::Char('r') => app.set_filter(FilterMode::Running),
                    KeyCode::Char('c') => app.set_filter(FilterMode::Completed),
                    KeyCode::Char('b') => app.set_filter(FilterMode::Aborted),
                    KeyCode::Char('f') => app.set_filter(FilterMode::Failed),
                    KeyCode::Char('a') => app.set_filter(FilterMode::All),
                    KeyCode::Char('d') => app.set_filter(FilterMode::Default),
                    _ => {}
                }
            }
        }
    }
}

fn ui(f: &mut Frame, app: &mut App) {
    let rects = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)].as_ref())
        .split(f.area());

    let selected_style = Style::default().add_modifier(Modifier::REVERSED);
    let normal_style = Style::default().bg(Color::Blue);
    let header_cells = ["ID", "Name", "State", "Waiting", "Running", "Finished"]
        .iter()
        .map(|h| Cell::from(*h).style(Style::default().fg(Color::Yellow)));
    let header = Row::new(header_cells)
        .style(normal_style)
        .height(1)
        .bottom_margin(1);

    let filtered = app.filtered_commands();
    let as_of_ms = app.as_of_ms(current_time_ms());
    let out_of_date = app.is_out_of_date();
    let rows: Vec<Row> = filtered.iter().map(|item| {
        let (wait_str, run_str, finished_str) = compute_durations(
            if item.waiting_at > 0 { Some(item.waiting_at) } else { None },
            item.running_at,
            item.terminated_at,
            as_of_ms,
        );
        let cells = vec![
            Cell::from(format_id(&item.id)),
            Cell::from(item.name.clone()),
            Cell::from(item.state.clone()),
            Cell::from(wait_str),
            Cell::from(run_str),
            Cell::from(finished_str),
        ];
        let style = if out_of_date {
            Style::default().add_modifier(Modifier::DIM)
        } else {
            Style::default()
        };
        Row::new(cells).height(1).style(style)
    }).collect();

    let t = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Min(20),
            Constraint::Length(10),
            Constraint::Length(12),
            Constraint::Length(12),
            Constraint::Length(18),
        ],
    )
    .header(header)
    .block(Block::default().borders(Borders::ALL).title(format!(
        " AntTP Monitor - Mode: {}{} ",
        match app.filter_mode {
            FilterMode::Default => "Default (W/R)",
            FilterMode::Waiting => "Waiting",
            FilterMode::Running => "Running",
            FilterMode::Completed => "Completed",
            FilterMode::Aborted => "Aborted",
            FilterMode::Failed => "Failed",
            FilterMode::All => "All",
        },
        if out_of_date { " - OUT OF DATE" } else { "" },
    )))
    .row_highlight_style(selected_style)
    .highlight_symbol(">> ");

    f.render_stateful_widget(t, rects[0], &mut app.table_state);
    f.render_widget(app.status_line(), rects[1]);

    if let Some(details) = &app.details {
        let cmd = &details.command;
        let block = Block::default()
            .title(" Command Details ")
            .borders(Borders::ALL)
            .style(Style::default().bg(Color::Black));
        let area = centered_rect(60, 60, f.area());
        f.render_widget(Clear, area); //this clears out the background
        f.render_widget(block, area);

        let details_layout = Layout::default()
            .direction(Direction::Vertical)
            .margin(2)
            .constraints(
                [
                    Constraint::Length(1), // ID
                    Constraint::Length(1), // Name
                    Constraint::Length(1), // State
                    Constraint::Length(1), // Waiting
                    Constraint::Length(1), // Running
                    Constraint::Length(1), // Finished
                    Constraint::Length(1), // No longer listed notice
                    Constraint::Length(1), // Properties Header
                    Constraint::Min(0),    // Properties list
                ]
                .as_ref(),
            )
            .split(area);

        f.render_widget(Paragraph::new(format!("ID: {}", cmd.id)), details_layout[0]);
        f.render_widget(
            Paragraph::new(format!("Name: {}", cmd.name)),
            details_layout[1],
        );
        f.render_widget(
            Paragraph::new(format!("State: {}", cmd.state)),
            details_layout[2],
        );
        let (wait_str, run_str, finished_str) = compute_durations(
            if cmd.waiting_at > 0 { Some(cmd.waiting_at) } else { None },
            cmd.running_at,
            cmd.terminated_at,
            details.as_of_ms(as_of_ms),
        );
        f.render_widget(
            Paragraph::new(format!("Waiting: {} s", wait_str)),
            details_layout[3],
        );
        f.render_widget(
            Paragraph::new(format!("Running: {} s", run_str)),
            details_layout[4],
        );
        f.render_widget(
            Paragraph::new(format!("Finished: {} s", finished_str)),
            details_layout[5],
        );
        if !details.listed {
            f.render_widget(
                Paragraph::new("No longer listed by AntTP - showing last known details")
                    .style(Style::default().fg(Color::Yellow)),
                details_layout[6],
            );
        }

        f.render_widget(
            Paragraph::new("Properties:").style(Style::default().add_modifier(Modifier::BOLD)),
            details_layout[7],
        );

        let props_text: Vec<String> = cmd
            .properties
            .iter()
            .map(|p| format!("{}: {}", p.name, p.value))
            .collect();
        let props_paragraph = Paragraph::new(props_text.join("\n")).wrap(Wrap { trim: true });
        f.render_widget(props_paragraph, details_layout[8]);
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints(
            [
                Constraint::Percentage((100 - percent_y) / 2),
                Constraint::Percentage(percent_y),
                Constraint::Percentage((100 - percent_y) / 2),
            ]
            .as_ref(),
        )
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints(
            [
                Constraint::Percentage((100 - percent_x) / 2),
                Constraint::Percentage(percent_x),
                Constraint::Percentage((100 - percent_x) / 2),
            ]
            .as_ref(),
        )
        .split(popup_layout[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_id() {
        assert_eq!(format_id("123456789"), "123..789");
        assert_eq!(format_id("123"), "123");
        assert_eq!(format_id("123456"), "123456");
    }

    #[test]
    fn test_compute_durations_examples() {
        // Example 1
        let now = 1_770_846_698u64; // current time (ms epoch)
        let waiting_at = Some(1_770_836_575u64);
        let running_at = None;
        let terminated_at = None;
        let (w, r, c) = compute_durations(waiting_at, running_at, terminated_at, now);
        assert_eq!(w, "10.123");
        assert_eq!(r, "-");
        assert_eq!(c, "-");

        // Example 2
        let now = 1_770_840_000u64;
        let waiting_at = Some(1_770_810_000u64);
        let running_at = Some(1_770_820_000u64);
        let terminated_at = None;
        let (w, r, c) = compute_durations(waiting_at, running_at, terminated_at, now);
        assert_eq!(w, "10.000");
        assert_eq!(r, "20.000");
        assert_eq!(c, "-");

        // Example 3
        let now = 1_770_850_000u64;
        let waiting_at = Some(1_770_810_000u64);
        let running_at = Some(1_770_820_000u64);
        let terminated_at = Some(1_770_830_000u64);
        let (w, r, c) = compute_durations(waiting_at, running_at, terminated_at, now);
        assert_eq!(w, "10.000");
        assert_eq!(r, "10.000");
        assert_eq!(c, "20.000");
    }

    #[test]
    fn test_waiting_stops_when_command_finishes_without_running() {
        let (w, r, f) = compute_durations(Some(10_000), None, Some(12_500), 60_000);
        assert_eq!(w, "2.500");
        assert_eq!(r, "-");
        assert_eq!(f, "47.500");
    }

    fn command(id: &str, state: &str) -> Command {
        Command {
            id: id.to_string(),
            name: format!("name-{id}"),
            state: state.to_string(),
            waiting_at: 1_000,
            ..Default::default()
        }
    }

    fn app_with(filter_mode: FilterMode, commands: Vec<Command>) -> App {
        let mut app = App::new();
        app.filter_mode = filter_mode;
        app.apply_commands(commands, 1_000);
        app
    }

    fn assert_selected(app: &App, id: Option<&str>, row: Option<usize>) {
        assert_eq!(app.selected_id.as_deref(), id);
        assert_eq!(app.table_state.selected(), row);
    }

    fn render(app: &mut App) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn test_failed_filter_shows_only_failed_commands() {
        let app = app_with(FilterMode::Failed, vec![
            command("a", "RUNNING"),
            command("b", "FAILED"),
            command("c", "ABORTED"),
            command("d", "failed"),
            command("e", "COMPLETED"),
            command("f", "WAITING"),
        ]);
        let ids: Vec<&str> = app.filtered_commands().iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["b", "d"]);
    }

    #[test]
    fn test_selection_wraps_and_handles_empty_list() {
        let mut app = app_with(FilterMode::All, vec![command("a", "RUNNING"), command("b", "RUNNING")]);
        assert_selected(&app, None, None);
        app.next();
        assert_selected(&app, Some("a"), Some(0));
        app.previous();
        assert_selected(&app, Some("b"), Some(1));
        app.next();
        assert_selected(&app, Some("a"), Some(0));

        let mut app = app_with(FilterMode::All, vec![]);
        app.next();
        assert_selected(&app, None, None);
        app.previous();
        assert_selected(&app, None, None);
    }

    #[test]
    fn test_selection_follows_command_when_others_are_added_and_removed() {
        let mut app = app_with(FilterMode::Default, vec![command("a", "RUNNING"), command("b", "WAITING")]);
        app.select_row(1);

        app.apply_commands(vec![command("c", "WAITING"), command("a", "RUNNING"), command("b", "WAITING")], 2_000);
        assert_selected(&app, Some("b"), Some(2));

        app.apply_commands(vec![command("a", "COMPLETED"), command("b", "RUNNING")], 3_000);
        assert_selected(&app, Some("b"), Some(0));
    }

    #[test]
    fn test_nearest_row_selected_when_command_leaves_the_list() {
        let mut app = app_with(FilterMode::Default, vec![
            command("a", "RUNNING"),
            command("b", "RUNNING"),
            command("c", "RUNNING"),
        ]);
        app.select_row(1);

        // Filtered out, so the command now on the same row is selected
        app.apply_commands(vec![command("a", "RUNNING"), command("b", "COMPLETED"), command("c", "RUNNING")], 2_000);
        assert_selected(&app, Some("c"), Some(1));

        // It was on the last row, so the new last row is selected
        app.apply_commands(vec![command("a", "RUNNING")], 3_000);
        assert_selected(&app, Some("a"), Some(0));

        app.apply_commands(vec![], 4_000);
        assert_selected(&app, None, None);
    }

    #[test]
    fn test_filter_change_keeps_selected_command_if_shown() {
        let mut app = app_with(FilterMode::All, vec![
            command("a", "RUNNING"),
            command("b", "FAILED"),
            command("c", "RUNNING"),
            command("d", "FAILED"),
        ]);
        app.select_row(3);
        app.set_filter(FilterMode::Failed);
        assert_selected(&app, Some("d"), Some(1));
        app.set_filter(FilterMode::Running);
        assert_selected(&app, Some("a"), Some(0));
        app.set_filter(FilterMode::Aborted);
        assert_selected(&app, None, None);
        app.set_filter(FilterMode::All);
        assert_selected(&app, Some("a"), Some(0));
    }

    #[test]
    fn test_details_follow_command_into_another_state() {
        let mut app = app_with(FilterMode::Default, vec![command("a", "RUNNING"), command("b", "RUNNING")]);
        app.select_row(0);
        app.open_details(1_000);

        let mut failed = command("a", "FAILED");
        failed.properties.push(command::Property {
            name: "error".to_string(),
            value: "out of funds".to_string(),
        });
        app.apply_commands(vec![failed, command("b", "RUNNING")], 2_000);

        // The selection moves on, but the details stay on the same command
        assert_selected(&app, Some("b"), Some(0));
        let screen = render(&mut app);
        assert!(screen.contains("ID: a"));
        assert!(screen.contains("State: FAILED"));
        assert!(screen.contains("error: out of funds"));
        assert!(!screen.contains("No longer listed"));
    }

    #[test]
    fn test_details_kept_when_command_is_no_longer_listed() {
        let mut app = app_with(FilterMode::Default, vec![command("a", "WAITING")]);
        app.select_row(0);
        app.open_details(1_000);
        app.apply_commands(vec![command("a", "WAITING")], 3_500);
        app.apply_commands(vec![], 9_000);

        let screen = render(&mut app);
        assert!(screen.contains("State: WAITING"));
        assert!(screen.contains("Waiting: 2.500 s")); // stopped when last seen
        assert!(screen.contains("No longer listed by AntTP"));

        app.apply_commands(vec![command("a", "RUNNING")], 10_000);
        let screen = render(&mut app);
        assert!(screen.contains("State: RUNNING"));
        assert!(!screen.contains("No longer listed"));
    }

    #[test]
    fn test_starting_without_anttp_then_connecting() {
        let mut app = App::new();
        assert!(render(&mut app).contains("Connecting to http://localhost:18887"));

        app.apply_refresh(Err("Connection refused".to_string()), 1_000);
        let screen = render(&mut app);
        assert!(screen.contains("Can't connect to http://localhost:18887: Connection refused - retrying"));
        assert!(!screen.contains("OUT OF DATE")); // there is no list to be out of date

        app.apply_refresh(Ok(vec![command("a", "RUNNING")]), 2_000);
        let screen = render(&mut app);
        assert!(screen.contains("Connected to http://localhost:18887"));
        assert!(screen.contains("name-a"));
    }

    #[test]
    fn test_losing_connection_keeps_commands_and_stops_times_until_recovery() {
        let mut app = App::new();
        app.apply_refresh(Ok(vec![command("a", "WAITING"), command("b", "WAITING")]), 3_500);
        app.select_row(1);
        assert_eq!(app.as_of_ms(9_000), 9_000);

        app.apply_refresh(Err("Connection refused".to_string()), 5_000);
        app.apply_refresh(Err("no answer within 5s".to_string()), 7_000);
        assert_selected(&app, Some("b"), Some(1));
        assert_eq!(app.as_of_ms(9_000), 3_500);
        let screen = render(&mut app);
        assert!(screen.contains("Mode: Default (W/R) - OUT OF DATE"));
        assert!(screen.contains(&format!(
            "OUT OF DATE - last refreshed {}: no answer within 5s - retrying",
            format_local_time(3_500),
        )));
        assert!(screen.contains("name-a"));
        assert!(screen.contains("2.500")); // waiting time when last refreshed

        // Details opened while out of date are also as of the last refresh
        app.open_details(9_000);
        assert_eq!(app.details.as_ref().unwrap().last_seen_ms, 3_500);
        assert!(render(&mut app).contains("Waiting: 2.500 s"));

        app.apply_refresh(Ok(vec![command("b", "RUNNING")]), 10_000);
        assert_selected(&app, Some("b"), Some(0));
        assert_eq!(app.as_of_ms(11_000), 11_000);
        let screen = render(&mut app);
        assert!(screen.contains("Connected to"));
        assert!(screen.contains("State: RUNNING"));
        assert!(!screen.contains("OUT OF DATE"));
    }

    #[test]
    fn test_refresh_delay_increases_to_a_limit() {
        let delays: Vec<u64> = (0..6).map(|f| refresh_delay(f).as_secs()).collect();
        assert_eq!(delays, [1, 1, 2, 4, 5, 5]);
        assert_eq!(refresh_delay(u32::MAX).as_secs(), 5);
    }

    struct TestService;

    #[tonic::async_trait]
    impl command::command_service_server::CommandService for TestService {
        async fn get_commands(
            &self,
            _: tonic::Request<GetCommandsRequest>,
        ) -> Result<tonic::Response<command::CommandList>, tonic::Status> {
            Ok(tonic::Response::new(command::CommandList { commands: vec![command("a", "RUNNING")] }))
        }
    }

    /// Serves commands until the returned sender is used, which closes the connections.
    fn start_server(
        address: std::net::SocketAddr,
    ) -> (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = command::command_service_server::CommandServiceServer::new(TestService);
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(service)
                .serve_with_shutdown(address, async { let _ = stopped.await; })
                .await
                .unwrap();
        });
        (stop, server)
    }

    async fn next_result(
        results: &mut mpsc::Receiver<RefreshResult>,
        wanted: fn(&RefreshResult) -> bool,
    ) -> RefreshResult {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let result = results.recv().await.unwrap();
                if wanted(&result) {
                    return result;
                }
            }
        })
        .await
        .expect("no matching refresh result")
    }

    #[tokio::test]
    async fn test_refresh_loop_connects_and_reconnects() {
        // Finds a free port, which nothing listens on once the listener is dropped
        let address = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let endpoint = Endpoint::from_shared(format!("http://{address}")).unwrap();
        let (sender, mut results) = mpsc::channel(1);
        tokio::spawn(refresh_loop(endpoint, sender));

        let error = results.recv().await.unwrap().unwrap_err();
        assert!(error.to_lowercase().contains("refused"), "unexpected error: {error}");

        let (stop, server) = start_server(address);
        let commands = next_result(&mut results, Result::is_ok).await.unwrap();
        assert_eq!(commands[0].id, "a");

        stop.send(()).unwrap();
        server.await.unwrap();
        next_result(&mut results, Result::is_err).await.unwrap_err();

        let _server = start_server(address);
        next_result(&mut results, Result::is_ok).await.unwrap();
    }

    #[tokio::test]
    async fn test_refresh_times_out_when_anttp_does_not_answer() {
        // Connections are made, but never answered
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let channel = Endpoint::from_shared(format!("http://{address}")).unwrap().connect_lazy();
        let mut client = CommandServiceClient::new(channel);
        let error = fetch_commands(&mut client, Duration::from_millis(200)).await.unwrap_err();
        assert_eq!(error, "no answer within 0.2s");
    }
}
