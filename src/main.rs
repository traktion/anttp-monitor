use std::io;
use std::time::{Duration, Instant};
use anyhow::Result;
use chrono::Utc;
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
use tonic::transport::Channel;

pub mod command {
    tonic::include_proto!("command");
}

use command::command_service_client::CommandServiceClient;
use command::{Command, GetCommandsRequest};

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
    client: Option<CommandServiceClient<Channel>>,
    last_tick: Instant,
}

impl App {
    fn new(client: Option<CommandServiceClient<Channel>>) -> App {
        App {
            commands: Vec::new(),
            table_state: TableState::default(),
            selected_id: None,
            filter_mode: FilterMode::Default,
            details: None,
            client,
            last_tick: Instant::now(),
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
        self.details = self.commands.iter().find(|c| c.id == *id).map(|c| CommandDetails {
            command: c.clone(),
            last_seen_ms: now_ms,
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

    async fn refresh_commands(&mut self) -> Result<()> {
        if let Some(client) = &mut self.client {
            let request = tonic::Request::new(GetCommandsRequest {});
            let response = client.get_commands(request).await?;
            self.apply_commands(response.into_inner().commands, current_time_ms());
        }
        Ok(())
    }
}

fn current_time_ms() -> u64 {
    Utc::now().timestamp_millis() as u64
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
    let client = CommandServiceClient::connect("http://localhost:18887").await.ok();
    let mut app = App::new(client);

    let res = run_app(&mut terminal, &mut app).await;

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

async fn run_app<B: Backend>(terminal: &mut Terminal<B>, app: &mut App) -> io::Result<()> {
    let tick_rate = Duration::from_millis(1000);
    loop {
        if app.last_tick.elapsed() >= tick_rate {
            let _ = app.refresh_commands().await;
            app.last_tick = Instant::now();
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
        .constraints([Constraint::Min(0)].as_ref())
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
    let now_ms = current_time_ms();
    let rows: Vec<Row> = filtered.iter().map(|item| {
        let (wait_str, run_str, finished_str) = compute_durations(
            if item.waiting_at > 0 { Some(item.waiting_at) } else { None },
            item.running_at,
            item.terminated_at,
            now_ms,
        );
        let cells = vec![
            Cell::from(format_id(&item.id)),
            Cell::from(item.name.clone()),
            Cell::from(item.state.clone()),
            Cell::from(wait_str),
            Cell::from(run_str),
            Cell::from(finished_str),
        ];
        Row::new(cells).height(1)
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
        " AntTP Monitor - Mode: {} ",
        match app.filter_mode {
            FilterMode::Default => "Default (W/R)",
            FilterMode::Waiting => "Waiting",
            FilterMode::Running => "Running",
            FilterMode::Completed => "Completed",
            FilterMode::Aborted => "Aborted",
            FilterMode::Failed => "Failed",
            FilterMode::All => "All",
        }
    )))
    .row_highlight_style(selected_style)
    .highlight_symbol(">> ");

    f.render_stateful_widget(t, rects[0], &mut app.table_state);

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
            details.as_of_ms(now_ms),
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
        let mut app = App::new(None);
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
}
