use std::future::Future;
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
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
    Frame, Terminal,
};
use tokio::sync::{mpsc, watch};
use tonic::transport::{Channel, Endpoint};

pub mod command {
    tonic::include_proto!("command");
}

use command::command_service_client::CommandServiceClient;
use command::{Command, CommandState, ErrorKind, GetCommandRequest, GetCommandsRequest, Payload, Progress, Queue, QueueType, Stage};

const ANTTP_ADDRESS: &str = "http://localhost:18887";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The limit on each request, including connecting.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How many commands are fetched at a time.
const PAGE_SIZE: u32 = 100;
/// How far `PgUp` and `PgDn` scroll the details window.
const DETAILS_PAGE_LINES: u16 = 10;

const UNRESOLVED_HELP: &str =
    "The write was paid for, or may have been, so it is kept on disk to be tried again.";

#[derive(Debug, PartialEq, Eq)]
enum ConnectionState {
    Connecting,
    Connected,
    Disconnected { error: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FilterMode {
    Default,   // Waiting or Running
    Waiting,
    Running,
    Completed,
    Aborted,
    Failed,
    All,
}

impl FilterMode {
    /// The states to ask AntTP for, where none means every command.
    fn states(self) -> &'static [CommandState] {
        match self {
            FilterMode::Default => &[CommandState::Waiting, CommandState::Running],
            FilterMode::Waiting => &[CommandState::Waiting],
            FilterMode::Running => &[CommandState::Running],
            FilterMode::Completed => &[CommandState::Completed],
            FilterMode::Aborted => &[CommandState::Aborted],
            FilterMode::Failed => &[CommandState::Failed],
            FilterMode::All => &[],
        }
    }

    fn matches(self, command: &Command) -> bool {
        let states = self.states();
        states.is_empty() || states.iter().any(|state| *state as i32 == command.state)
    }

    fn label(self) -> &'static str {
        match self {
            FilterMode::Default => "Default (W/R)",
            FilterMode::Waiting => "Waiting",
            FilterMode::Running => "Running",
            FilterMode::Completed => "Completed",
            FilterMode::Aborted => "Aborted",
            FilterMode::Failed => "Failed",
            FilterMode::All => "All",
        }
    }
}

/// What the monitor wants from AntTP: a page of the commands that match the filter, and the
/// command shown in the details window.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Query {
    filter: FilterMode,
    offset: u32,
    details_id: Option<String>,
}

impl Query {
    fn list_request(&self) -> GetCommandsRequest {
        GetCommandsRequest {
            limit: Some(PAGE_SIZE),
            offset: self.offset,
            state: self.filter.states().iter().map(|state| *state as i32).collect(),
            ..Default::default()
        }
    }
}

/// One page of the commands that match a filter.
#[derive(Debug, Default, PartialEq)]
struct Page {
    commands: Vec<Command>,
    /// How many commands match, across all pages.
    total: u64,
}

/// The command in the details window, as fetched by its ID.
#[derive(Debug, PartialEq)]
enum DetailsResult {
    Found(Box<Command>),
    NotFound,
    /// It couldn't be fetched, so the last known details are kept, as of when they were fetched.
    Failed(String),
}

/// AntTP's answer to a query, or the reason it couldn't be refreshed.
#[derive(Debug)]
struct Refresh {
    query: Query,
    page: Result<Page, String>,
    /// Only set when the query has a command for the details window, and the page was fetched.
    details: Option<DetailsResult>,
}

/// The row to select once the page being fetched has arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingRow {
    First,
    Last,
    /// The selected command if it is on the page, or else the first row.
    Selected,
    Row(usize),
}

/// The command shown in the details window, as last reported by AntTP.
struct CommandDetails {
    command: Command,
    last_seen_ms: u64,
    listed: bool,
    /// Why the command couldn't be fetched again, while the list could.
    refresh_error: Option<String>,
}

impl CommandDetails {
    fn new(command: Command, last_seen_ms: u64) -> CommandDetails {
        CommandDetails { command, last_seen_ms, listed: true, refresh_error: None }
    }

    fn is_current(&self) -> bool {
        self.listed && self.refresh_error.is_none()
    }

    /// The time to measure durations against, which stops once the command is no longer listed,
    /// or can't be fetched.
    fn as_of_ms(&self, now_ms: u64) -> u64 {
        if self.is_current() { now_ms } else { self.last_seen_ms }
    }
}

struct App {
    /// A page of the commands that match the filter, as last reported by AntTP.
    commands: Vec<Command>,
    /// How many commands match the filter, or `None` until AntTP has answered for it.
    total: Option<u64>,
    /// The position of the page shown in the filtered list.
    offset: u32,
    /// The position of the page being fetched, which is shown once it arrives.
    requested_offset: u32,
    pending_row: Option<PendingRow>,
    /// The selected row, which is derived from `selected_id` whenever the list changes.
    table_state: TableState,
    selected_id: Option<String>,
    filter_mode: FilterMode,
    details: Option<CommandDetails>,
    details_scroll: u16,
    connection: ConnectionState,
    last_refresh_ms: Option<u64>,
}

impl App {
    fn new() -> App {
        App {
            commands: Vec::new(),
            total: None,
            offset: 0,
            requested_offset: 0,
            pending_row: None,
            table_state: TableState::default(),
            selected_id: None,
            filter_mode: FilterMode::Default,
            details: None,
            details_scroll: 0,
            connection: ConnectionState::Connecting,
            last_refresh_ms: None,
        }
    }

    fn query(&self) -> Query {
        Query {
            filter: self.filter_mode,
            offset: self.requested_offset,
            details_id: self.details.as_ref().map(|details| details.command.id.clone()),
        }
    }

    /// Selects the given row, limited to the last one, or nothing if the list is empty.
    fn select_row(&mut self, row: usize) {
        let row = row.min(self.commands.len().saturating_sub(1));
        let id = self.commands.get(row).map(|c| c.id.clone());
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
        let row = self.commands.iter().position(|c| c.id == *id);
        self.select_row(row.unwrap_or(fallback_row));
    }

    fn select_pending(&mut self, row: PendingRow) {
        match row {
            PendingRow::First => self.select_row(0),
            PendingRow::Last => self.select_row(usize::MAX),
            PendingRow::Selected if self.selected_id.is_some() => self.sync_selection(0),
            PendingRow::Selected => self.select_row(0),
            PendingRow::Row(row) => self.select_row(row),
        }
    }

    /// Changes the filter, keeping the selected command if it is still shown, or else selecting
    /// the first row.
    fn set_filter(&mut self, filter_mode: FilterMode) {
        self.filter_mode = filter_mode;
        self.offset = 0;
        self.requested_offset = 0;
        self.total = None;
        // Shows the matching commands that are already known until AntTP answers
        self.commands.retain(|c| filter_mode.matches(c));
        match self.selected_id.as_ref().map(|id| self.commands.iter().position(|c| c.id == *id)) {
            Some(row) => self.table_state.select(row),
            None => self.select_row(0),
        }
        // The selected command is kept, as it may be on the first page of the new filter
        self.pending_row = Some(PendingRow::Selected);
    }

    fn has_next_page(&self) -> bool {
        self.total.is_some_and(|total| u64::from(self.offset) + u64::from(PAGE_SIZE) < total)
    }

    /// Fetches the page at `offset`, selecting `row` once it has arrived. Pages are counted from
    /// the one shown, rather than one still being fetched.
    fn go_to_page(&mut self, offset: u32, row: PendingRow) {
        self.requested_offset = offset;
        if offset == self.offset {
            self.pending_row = None;
            self.select_pending(row);
        } else {
            self.pending_row = Some(row);
        }
    }

    fn is_loading_page(&self) -> bool {
        self.requested_offset != self.offset
    }

    /// Moves down a row, onto the next page at the end of this one, and back to the start at the
    /// end of the list.
    fn next(&mut self) {
        match self.table_state.selected() {
            Some(i) if i + 1 < self.commands.len() => self.go_to_page(self.offset, PendingRow::Row(i + 1)),
            None => self.select_row(0),
            Some(_) if self.has_next_page() => self.go_to_page(self.offset + PAGE_SIZE, PendingRow::First),
            Some(_) => self.go_to_page(0, PendingRow::First),
        }
    }

    /// Moves up a row, onto the previous page at the start of this one, and on to the end of the
    /// list at the start.
    fn previous(&mut self) {
        match self.table_state.selected() {
            Some(i) if i > 0 => self.go_to_page(self.offset, PendingRow::Row(i - 1)),
            None => self.select_row(0),
            Some(_) if self.offset > 0 => {
                self.go_to_page(self.offset.saturating_sub(PAGE_SIZE), PendingRow::Last)
            }
            Some(_) => self.go_to_page(last_page_offset(self.total.unwrap_or(0)), PendingRow::Last),
        }
    }

    fn next_page(&mut self) {
        if self.has_next_page() {
            self.go_to_page(self.offset + PAGE_SIZE, PendingRow::First);
        }
    }

    fn previous_page(&mut self) {
        if self.offset > 0 {
            self.go_to_page(self.offset.saturating_sub(PAGE_SIZE), PendingRow::First);
        }
    }

    fn open_details(&mut self, now_ms: u64) {
        let last_seen_ms = self.as_of_ms(now_ms);
        let Some(command) = self.table_state.selected().and_then(|row| self.commands.get(row)) else {
            return;
        };
        self.details = Some(CommandDetails::new(command.clone(), last_seen_ms));
        self.details_scroll = 0;
    }

    /// Replaces the list with a page for the current query, keeping the selection on the same
    /// command.
    fn apply_page(&mut self, page: Page) {
        self.total = Some(page.total);
        if page.commands.is_empty() && self.requested_offset > 0 {
            // The list has shrunk, so this page is now past the end
            self.go_to_page(last_page_offset(page.total), PendingRow::Last);
            return;
        }
        self.offset = self.requested_offset;
        self.commands = page.commands;
        match self.pending_row.take() {
            Some(row) => self.select_pending(row),
            None => self.sync_selection(self.table_state.selected().unwrap_or(0)),
        }
    }

    /// Updates the list, details and connection state. If the refresh failed, the last known
    /// commands stay. Answers for an earlier filter, page or command are dropped.
    fn apply_refresh(&mut self, refresh: Refresh, now_ms: u64) {
        match refresh.page {
            Ok(page) => {
                self.connection = ConnectionState::Connected;
                self.last_refresh_ms = Some(now_ms);
                if refresh.query.filter == self.filter_mode && refresh.query.offset == self.requested_offset {
                    self.apply_page(page);
                }
            }
            Err(error) => self.connection = ConnectionState::Disconnected { error },
        }

        if let (Some(details), Some(result)) = (&mut self.details, refresh.details)
            && refresh.query.details_id.as_ref() == Some(&details.command.id)
        {
            match result {
                DetailsResult::Found(command) => *details = CommandDetails::new(*command, now_ms),
                DetailsResult::NotFound => {
                    details.listed = false;
                    details.refresh_error = None;
                }
                DetailsResult::Failed(error) => details.refresh_error = Some(error),
            }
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

    /// The commands shown, out of the total that match, e.g. `101-200 of 1234`.
    fn page_summary(&self) -> Option<String> {
        let total = self.total?;
        let offset = u64::from(self.offset);
        let mut summary = if self.commands.is_empty() {
            format!("0 of {total}")
        } else {
            format!("{}-{} of {total}", offset + 1, offset + self.commands.len() as u64)
        };
        // While out of date, the status line says why the page hasn't arrived
        if self.is_loading_page() && !self.is_out_of_date() {
            let requested = u64::from(self.requested_offset);
            let end = (requested + u64::from(PAGE_SIZE)).min(total);
            summary.push_str(&format!(" - loading {}-{end}", requested + 1));
        }
        Some(summary)
    }

    fn title(&self) -> String {
        let mut title = format!(" AntTP Monitor - Mode: {}", self.filter_mode.label());
        if let Some(summary) = self.page_summary() {
            title.push_str(&format!(" - {summary}"));
        }
        if self.is_out_of_date() {
            title.push_str(" - OUT OF DATE");
        }
        title.push(' ');
        title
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

/// The offset of the last page of a list of `total` commands.
fn last_page_offset(total: u64) -> u32 {
    let page_size = u64::from(PAGE_SIZE);
    (total.saturating_sub(1) / page_size * page_size).try_into().unwrap_or(u32::MAX)
}

async fn with_timeout<T>(
    request: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    timeout: Duration,
) -> Result<T, tonic::Status> {
    match tokio::time::timeout(timeout, request).await {
        Ok(result) => result.map(tonic::Response::into_inner),
        Err(_) => Err(tonic::Status::deadline_exceeded(format!(
            "no answer within {}s",
            timeout.as_secs_f32()
        ))),
    }
}

/// Fetches a page of commands, and the command in the details window.
async fn fetch(
    client: &mut CommandServiceClient<Channel>,
    query: &Query,
    request_timeout: Duration,
) -> Refresh {
    let page = with_timeout(client.get_commands(query.list_request()), request_timeout)
        .await
        .map(|list| Page { commands: list.items, total: list.total })
        .map_err(|status| describe_error(&status));
    let details = match &query.details_id {
        // The connection error is shown for the whole monitor instead
        _ if page.is_err() => None,
        None => None,
        Some(id) => {
            let request = client.get_command(GetCommandRequest { id: id.clone() });
            Some(match with_timeout(request, request_timeout).await {
                Ok(command) => DetailsResult::Found(Box::new(command)),
                Err(status) if status.code() == tonic::Code::NotFound => DetailsResult::NotFound,
                Err(status) => DetailsResult::Failed(describe_error(&status)),
            })
        }
    };
    Refresh { query: query.clone(), page, details }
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

/// Refreshes the latest query, one request at a time, until either channel is closed. A changed
/// query, e.g. for another filter or page, is fetched straight away.
async fn refresh_loop(
    endpoint: Endpoint,
    mut queries: watch::Receiver<Query>,
    results: mpsc::Sender<Refresh>,
) {
    // Connects when first used, and again after the connection is lost
    let channel = endpoint.connect_timeout(CONNECT_TIMEOUT).connect_lazy();
    let mut client = CommandServiceClient::new(channel);
    let mut failures = 0u32;
    loop {
        let query = queries.borrow_and_update().clone();
        let refresh = fetch(&mut client, &query, REQUEST_TIMEOUT).await;
        failures = if refresh.page.is_ok() { 0 } else { failures.saturating_add(1) };
        if results.send(refresh).await.is_err() {
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(refresh_delay(failures)) => {}
            changed = queries.changed() => if changed.is_err() { return },
        }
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

/// The name of a state, or its number if it was added to AntTP after this monitor.
fn state_name(value: i32) -> String {
    CommandState::try_from(value)
        .map_or_else(|_| format!("STATE {value}"), |state| state.as_str_name().to_string())
}

/// The name of a stage, or `None` if it has none, e.g. once completed.
fn stage_name(value: i32) -> Option<String> {
    match Stage::try_from(value) {
        Ok(Stage::Unspecified) => None,
        Ok(stage) => Some(stage.as_str_name().to_string()),
        Err(_) => Some(format!("STAGE {value}")),
    }
}

fn queue_type_name(value: i32) -> String {
    QueueType::try_from(value)
        .map_or_else(|_| format!("QUEUE {value}"), |queue_type| queue_type.as_str_name().to_string())
}

fn error_kind_name(value: i32) -> String {
    ErrorKind::try_from(value)
        .map_or_else(|_| format!("ERROR {value}"), |kind| kind.as_str_name().to_string())
}

/// The state and stage, e.g. `RUNNING / PAYING`.
fn format_state(command: &Command) -> String {
    match stage_name(command.stage) {
        Some(stage) => format!("{} / {stage}", state_name(command.state)),
        None => state_name(command.state),
    }
}

/// The queue type, and the lane where there is more than one of that type, e.g. `KEYED 2`.
fn format_queue(queue: Option<&Queue>) -> String {
    match queue {
        None => "-".to_string(),
        Some(queue) if queue.r#type == QueueType::Keyed as i32 => {
            format!("{} {}", queue_type_name(queue.r#type), queue.lane)
        }
        Some(queue) => queue_type_name(queue.r#type),
    }
}

/// The attempt, e.g. `3/6`, once a command has been retried.
fn format_attempt(command: &Command) -> String {
    match (command.attempt, command.max_attempts) {
        (0 | 1, _) => String::new(),
        (attempt, 0) => attempt.to_string(),
        (attempt, max_attempts) => format!("{attempt}/{max_attempts}"),
    }
}

/// The chunks stored, out of the total, e.g. `41/53`.
fn format_progress(progress: Option<&Progress>) -> String {
    match progress {
        Some(progress) if progress.total > 0 => format!("{}/{}", progress.stored, progress.total),
        _ => String::new(),
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{size:.1} {}", UNITS[unit]) }
}

/// The time until `at_ms`, e.g. `in 4.2 s`.
fn format_countdown(at_ms: u64, now_ms: u64) -> String {
    if at_ms <= now_ms {
        "now".to_string()
    } else {
        format!("in {:.1} s", (at_ms - now_ms) as f64 / 1000.0)
    }
}

/// Picks out commands that need attention. The state and stage say the same in words.
fn state_color(command: &Command) -> Option<Color> {
    if command.state == CommandState::Failed as i32 {
        return Some(Color::Red);
    }
    match Stage::try_from(command.stage) {
        Ok(Stage::Blocked | Stage::Retrying | Stage::CheckingPayment) => Some(Color::Yellow),
        _ => None,
    }
}

fn state_style(command: &Command) -> Style {
    state_color(command).map_or_else(Style::default, |color| Style::default().fg(color))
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

fn command_durations(command: &Command, now_ms: u64) -> (String, String, String) {
    compute_durations(Some(command.waiting_at), command.running_at, command.terminated_at, now_ms)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Column {
    Id,
    Name,
    Queue,
    State,
    Attempt,
    Progress,
    Waiting,
    Running,
    Finished,
}

const COLUMNS: [Column; 9] = [
    Column::Id,
    Column::Name,
    Column::Queue,
    Column::State,
    Column::Attempt,
    Column::Progress,
    Column::Waiting,
    Column::Running,
    Column::Finished,
];

/// The columns hidden on narrow terminals, least important first.
const OPTIONAL_COLUMNS: [Column; 4] = [Column::Attempt, Column::Progress, Column::Queue, Column::Finished];

/// The width the table needs besides its columns: the borders and the highlight symbol.
const TABLE_MARGIN: u16 = 2 + 3;

impl Column {
    fn title(self) -> &'static str {
        match self {
            Column::Id => "ID",
            Column::Name => "Name",
            Column::Queue => "Queue",
            Column::State => "State",
            Column::Attempt => "Attempt",
            Column::Progress => "Progress",
            Column::Waiting => "Waiting",
            Column::Running => "Running",
            Column::Finished => "Finished",
        }
    }

    fn width(self) -> u16 {
        match self {
            Column::Id => 10,
            Column::Name => 20,
            Column::Queue => 9,
            Column::State => 26, // RUNNING / CHECKING_PAYMENT
            Column::Attempt => 7,
            Column::Progress => 11,
            Column::Waiting | Column::Running | Column::Finished => 10,
        }
    }

    fn constraint(self) -> Constraint {
        match self {
            Column::Name => Constraint::Min(self.width()),
            _ => Constraint::Length(self.width()),
        }
    }

    fn text(self, command: &Command, durations: &(String, String, String)) -> String {
        match self {
            Column::Id => format_id(&command.id),
            Column::Name if command.restored => format!("↻ {}", command.name),
            Column::Name => command.name.clone(),
            Column::Queue => format_queue(command.queue.as_ref()),
            Column::State => format_state(command),
            Column::Attempt => format_attempt(command),
            Column::Progress => format_progress(command.progress.as_ref()),
            Column::Waiting => durations.0.clone(),
            Column::Running => durations.1.clone(),
            Column::Finished => durations.2.clone(),
        }
    }
}

fn table_width(columns: &[Column]) -> u16 {
    let spacing = columns.len().saturating_sub(1) as u16;
    columns.iter().map(|c| c.width()).sum::<u16>() + spacing + TABLE_MARGIN
}

/// The columns that fit in `width`, hiding the less important ones on narrow terminals.
fn visible_columns(width: u16) -> Vec<Column> {
    let mut columns = COLUMNS.to_vec();
    for optional in OPTIONAL_COLUMNS {
        if table_width(&columns) <= width {
            break;
        }
        columns.retain(|c| *c != optional);
    }
    columns
}

/// The lines of the details window, showing only what applies to the command.
fn details_lines(details: &CommandDetails, now_ms: u64) -> Vec<Line<'static>> {
    let command = &details.command;
    let as_of_ms = details.as_of_ms(now_ms);
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let field = |name: &str, value: String| {
        Line::from(vec![Span::styled(format!("{name}: "), bold), Span::raw(value)])
    };
    let mut lines = Vec::new();

    let notice = match &details.refresh_error {
        Some(error) => Some(format!(
            "Can't refresh this command: {error} - showing details from {}",
            format_local_time(details.last_seen_ms),
        )),
        None if !details.listed => Some("No longer listed by AntTP - showing last known details".to_string()),
        None => None,
    };
    if let Some(notice) = notice {
        lines.push(Line::styled(notice, Style::default().fg(Color::Yellow)));
        lines.push(Line::default());
    }
    lines.push(field("ID", command.id.clone()));
    lines.push(field("Name", command.name.clone()));
    lines.push(Line::from(vec![
        Span::styled("State: ", bold),
        Span::styled(format_state(command), state_style(command)),
    ]));
    lines.push(field("Queue", format_queue(command.queue.as_ref())));
    if command.updated_at > 0 {
        lines.push(field("Updated", format!(
            "{} ({} s ago)",
            format_local_time(command.updated_at),
            format_duration_ms(as_of_ms.saturating_sub(command.updated_at)),
        )));
    }
    if command.restored {
        lines.push(field("Restored", "yes, resumed from disk after a restart".to_string()));
    }

    let (waiting, running, finished) = command_durations(command, as_of_ms);
    lines.push(field("Waiting", format!("{waiting} s")));
    lines.push(field("Running", format!("{running} s")));
    lines.push(field("Finished", format!("{finished} s")));

    if !command.blocked_by.is_empty() {
        lines.push(field("Blocked by", command.blocked_by.join(", ")));
    }
    if command.attempt > 1 || command.next_attempt_at.is_some() {
        let mut retries = match command.max_attempts {
            0 => format!("attempt {}", command.attempt),
            max_attempts => format!("attempt {} of {max_attempts}", command.attempt),
        };
        if let Some(next_attempt_at) = command.next_attempt_at {
            retries.push_str(&format!(", next {}", format_countdown(next_attempt_at, as_of_ms)));
        }
        lines.push(field("Retries", retries));
    }
    let progress = format_progress(command.progress.as_ref());
    if !progress.is_empty() {
        lines.push(field("Progress", format!("{progress} chunks stored")));
    }
    if !command.batch_ids.is_empty() {
        lines.push(field("Payment batches", command.batch_ids.join(", ")));
    }

    if let Some(error) = command.error.as_ref().filter(|e| e.kind != 0 || !e.message.is_empty()) {
        let color = if error.kind == ErrorKind::Recoverable as i32 { Color::Yellow } else { Color::Red };
        let at = if error.at > 0 { format!(" at {}", format_local_time(error.at)) } else { String::new() };
        lines.push(Line::default());
        lines.push(Line::from(vec![
            Span::styled("Error: ", bold),
            Span::styled(format!("{}{at}", error_kind_name(error.kind)), Style::default().fg(color)),
        ]));
        lines.extend(error.message.lines().map(|line| Line::raw(format!("  {line}"))));
        if error.kind == ErrorKind::Unresolved as i32 {
            lines.push(Line::styled(format!("  {UNRESOLVED_HELP}"), Style::default().fg(Color::Yellow)));
        }
    }

    if let Some(payload) = command.payload.as_ref().filter(|p| **p != Payload::default()) {
        lines.push(Line::default());
        lines.push(Line::styled("Payload:", bold));
        let mut push = |name: &str, value: String| lines.push(Line::raw(format!("  {name}: {value}")));
        if let Some(address) = &payload.address {
            push("Address", address.clone());
        }
        if let Some(target) = &payload.target {
            push("Target", target.clone());
        }
        if let Some(size) = payload.size {
            push("Size", format!("{} ({size} bytes)", format_size(size)));
        }
        if let Some(chunks) = payload.chunks {
            push("Chunks", chunks.to_string());
        }
    }
    lines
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
    let mut app = App::new();
    let (queries, query) = watch::channel(app.query());
    let (sender, mut results) = mpsc::channel(1);
    tokio::spawn(refresh_loop(Endpoint::from_static(ANTTP_ADDRESS), query, sender));

    let res = run_app(&mut terminal, &mut app, &mut results, &queries);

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
    results: &mut mpsc::Receiver<Refresh>,
    queries: &watch::Sender<Query>,
) -> io::Result<()> {
    loop {
        // Never waits for AntTP, so that keys are always handled
        while let Ok(refresh) = results.try_recv() {
            app.apply_refresh(refresh, current_time_ms());
        }

        terminal.draw(|f| ui(f, app))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && !handle_key(app, key.code, current_time_ms())
        {
            return Ok(());
        }

        // Tells the refresh loop about a new filter, page or details window
        let query = app.query();
        queries.send_if_modified(|current| {
            let changed = *current != query;
            *current = query;
            changed
        });
    }
}

/// Handles a key, returning `false` to quit.
fn handle_key(app: &mut App, key: KeyCode, now_ms: u64) -> bool {
    if app.details.is_some() {
        match key {
            KeyCode::Enter | KeyCode::Left | KeyCode::Backspace | KeyCode::Esc => app.details = None,
            KeyCode::Down | KeyCode::Char('j') => app.details_scroll = app.details_scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => app.details_scroll = app.details_scroll.saturating_sub(1),
            KeyCode::PageDown => app.details_scroll = app.details_scroll.saturating_add(DETAILS_PAGE_LINES),
            KeyCode::PageUp => app.details_scroll = app.details_scroll.saturating_sub(DETAILS_PAGE_LINES),
            KeyCode::Home => app.details_scroll = 0,
            _ => {}
        }
        return true;
    }

    match key {
        KeyCode::Char('q') => return false,
        KeyCode::Down | KeyCode::Char('j') => app.next(),
        KeyCode::Up | KeyCode::Char('k') => app.previous(),
        KeyCode::PageDown => app.next_page(),
        KeyCode::PageUp => app.previous_page(),
        KeyCode::Enter => app.open_details(now_ms),
        KeyCode::Char('w') => app.set_filter(FilterMode::Waiting),
        KeyCode::Char('r') => app.set_filter(FilterMode::Running),
        KeyCode::Char('c') => app.set_filter(FilterMode::Completed),
        KeyCode::Char('b') => app.set_filter(FilterMode::Aborted),
        KeyCode::Char('f') => app.set_filter(FilterMode::Failed),
        KeyCode::Char('a') => app.set_filter(FilterMode::All),
        KeyCode::Char('d') => app.set_filter(FilterMode::Default),
        _ => {}
    }
    true
}

fn ui(f: &mut Frame, app: &mut App) {
    let rects = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)].as_ref())
        .split(f.area());

    let columns = visible_columns(rects[0].width);
    let selected_style = Style::default().add_modifier(Modifier::REVERSED);
    let normal_style = Style::default().bg(Color::Blue);
    let header_cells = columns
        .iter()
        .map(|c| Cell::from(c.title()).style(Style::default().fg(Color::Yellow)));
    let header = Row::new(header_cells)
        .style(normal_style)
        .height(1)
        .bottom_margin(1);

    let as_of_ms = app.as_of_ms(current_time_ms());
    let out_of_date = app.is_out_of_date();
    let rows: Vec<Row> = app.commands.iter().map(|item| {
        let durations = command_durations(item, as_of_ms);
        let cells = columns.iter().map(|c| Cell::from(c.text(item, &durations)));
        let mut style = state_style(item);
        if out_of_date {
            style = style.add_modifier(Modifier::DIM);
        }
        Row::new(cells).height(1).style(style)
    }).collect();

    let t = Table::new(rows, columns.iter().map(|c| c.constraint()))
        .header(header)
        .block(Block::default().borders(Borders::ALL).title(app.title()))
        .row_highlight_style(selected_style)
        .highlight_symbol(">> ");

    f.render_stateful_widget(t, rects[0], &mut app.table_state);
    f.render_widget(app.status_line(), rects[1]);

    if let Some(details) = &app.details {
        let block = Block::default()
            .title(" Command Details ")
            .title_bottom(" ↑/↓ PgUp/PgDn scroll - Enter close ")
            .borders(Borders::ALL)
            .style(Style::default().bg(Color::Black));
        let area = centered_rect(70, 70, f.area());
        let inner = block.inner(area);
        let paragraph = Paragraph::new(details_lines(details, as_of_ms)).wrap(Wrap { trim: false });
        // Scrolls by rows once wrapped, stopping when the last row is at the bottom
        let rows = paragraph.line_count(inner.width);
        let max_scroll = rows.saturating_sub(usize::from(inner.height));
        app.details_scroll = app.details_scroll.min(max_scroll.try_into().unwrap_or(u16::MAX));
        f.render_widget(Clear, area); //this clears out the background
        f.render_widget(block, area);
        f.render_widget(paragraph.scroll((app.details_scroll, 0)), inner);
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
    use command::CommandList;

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

    fn command(id: &str, state: CommandState) -> Command {
        Command {
            id: id.to_string(),
            name: format!("name-{id}"),
            state: state as i32,
            waiting_at: 1_000,
            ..Default::default()
        }
    }

    fn with_stage(mut command: Command, stage: Stage) -> Command {
        command.stage = stage as i32;
        command
    }

    /// What AntTP answers for a list request, given every command it has.
    fn list_commands(all: &[Command], request: &GetCommandsRequest) -> CommandList {
        let matching: Vec<&Command> = all
            .iter()
            .filter(|c| request.state.is_empty() || request.state.contains(&c.state))
            .collect();
        let limit = request.limit.unwrap_or(100);
        CommandList {
            items: matching.iter().skip(request.offset as usize).take(limit as usize).map(|c| (*c).clone()).collect(),
            total: matching.len() as u64,
            limit,
            offset: request.offset,
        }
    }

    /// What AntTP answers for the app's current query, given every command it has.
    fn answer(app: &App, all: &[Command]) -> Refresh {
        let query = app.query();
        let list = list_commands(all, &query.list_request());
        let details = query.details_id.as_ref().map(|id| {
            all.iter().find(|c| c.id == *id).cloned().map_or(DetailsResult::NotFound, |c| DetailsResult::Found(Box::new(c)))
        });
        Refresh { query, page: Ok(Page { commands: list.items, total: list.total }), details }
    }

    fn apply(app: &mut App, all: &[Command], now_ms: u64) {
        let refresh = answer(app, all);
        app.apply_refresh(refresh, now_ms);
    }

    fn fail(app: &mut App, error: &str, now_ms: u64) {
        let query = app.query();
        app.apply_refresh(Refresh { query, page: Err(error.to_string()), details: None }, now_ms);
    }

    fn app_with(filter_mode: FilterMode, all: &[Command]) -> App {
        let mut app = App::new();
        app.filter_mode = filter_mode;
        apply(&mut app, all, 1_000);
        app
    }

    fn ids(app: &App) -> Vec<&str> {
        app.commands.iter().map(|c| c.id.as_str()).collect()
    }

    fn assert_selected(app: &App, id: Option<&str>, row: Option<usize>) {
        assert_eq!(app.selected_id.as_deref(), id);
        assert_eq!(app.table_state.selected(), row);
    }

    fn render_width(app: &mut App, width: u16) -> String {
        render_size(app, width, 40)
    }

    fn render_size(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui(f, app)).unwrap();
        terminal.backend().to_string()
    }

    fn render(app: &mut App) -> String {
        render_width(app, 160)
    }

    #[test]
    fn test_filters_are_sent_to_anttp() {
        let states = |filter: FilterMode| Query { filter, offset: 200, details_id: None }.list_request();
        assert_eq!(states(FilterMode::Default).state, [CommandState::Waiting as i32, CommandState::Running as i32]);
        assert_eq!(states(FilterMode::Failed).state, [CommandState::Failed as i32]);
        assert_eq!(states(FilterMode::Aborted).state, [CommandState::Aborted as i32]);
        assert!(states(FilterMode::All).state.is_empty());
        let request = states(FilterMode::Waiting);
        assert_eq!((request.limit, request.offset), (Some(PAGE_SIZE), 200));
    }

    #[test]
    fn test_failed_filter_shows_only_failed_commands() {
        let app = app_with(FilterMode::Failed, &[
            command("a", CommandState::Running),
            command("b", CommandState::Failed),
            command("c", CommandState::Aborted),
            command("d", CommandState::Failed),
            command("e", CommandState::Completed),
            command("f", CommandState::Waiting),
        ]);
        assert_eq!(ids(&app), ["b", "d"]);
        assert!(FilterMode::Failed.matches(&command("b", CommandState::Failed)));
        assert!(!FilterMode::Failed.matches(&command("a", CommandState::Running)));
    }

    #[test]
    fn test_selection_wraps_and_handles_empty_list() {
        let mut app = app_with(FilterMode::All, &[command("a", CommandState::Running), command("b", CommandState::Running)]);
        assert_selected(&app, None, None);
        app.next();
        assert_selected(&app, Some("a"), Some(0));
        app.previous();
        assert_selected(&app, Some("b"), Some(1));
        app.next();
        assert_selected(&app, Some("a"), Some(0));

        let mut app = app_with(FilterMode::All, &[]);
        app.next();
        assert_selected(&app, None, None);
        app.previous();
        assert_selected(&app, None, None);
    }

    #[test]
    fn test_selection_follows_command_when_others_are_added_and_removed() {
        let mut app = app_with(FilterMode::Default, &[command("a", CommandState::Running), command("b", CommandState::Waiting)]);
        app.select_row(1);

        apply(&mut app, &[command("c", CommandState::Waiting), command("a", CommandState::Running), command("b", CommandState::Waiting)], 2_000);
        assert_selected(&app, Some("b"), Some(2));

        apply(&mut app, &[command("a", CommandState::Completed), command("b", CommandState::Running)], 3_000);
        assert_selected(&app, Some("b"), Some(0));
    }

    #[test]
    fn test_nearest_row_selected_when_command_leaves_the_list() {
        let mut app = app_with(FilterMode::Default, &[
            command("a", CommandState::Running),
            command("b", CommandState::Running),
            command("c", CommandState::Running),
        ]);
        app.select_row(1);

        // Filtered out, so the command now on the same row is selected
        apply(&mut app, &[command("a", CommandState::Running), command("b", CommandState::Completed), command("c", CommandState::Running)], 2_000);
        assert_selected(&app, Some("c"), Some(1));

        // It was on the last row, so the new last row is selected
        apply(&mut app, &[command("a", CommandState::Running)], 3_000);
        assert_selected(&app, Some("a"), Some(0));

        apply(&mut app, &[], 4_000);
        assert_selected(&app, None, None);
    }

    #[test]
    fn test_filter_change_keeps_selected_command_if_shown() {
        let all = [
            command("a", CommandState::Running),
            command("b", CommandState::Failed),
            command("c", CommandState::Running),
            command("d", CommandState::Failed),
        ];
        let mut app = app_with(FilterMode::All, &all);
        app.select_row(3);

        // The known commands are filtered straight away, until AntTP answers
        app.set_filter(FilterMode::Failed);
        assert_eq!(ids(&app), ["b", "d"]);
        assert_selected(&app, Some("d"), Some(1));
        apply(&mut app, &all, 2_000);
        assert_selected(&app, Some("d"), Some(1));

        app.set_filter(FilterMode::Running);
        apply(&mut app, &all, 3_000);
        assert_selected(&app, Some("a"), Some(0));
        app.set_filter(FilterMode::Aborted);
        apply(&mut app, &all, 4_000);
        assert_selected(&app, None, None);
        app.set_filter(FilterMode::All);
        apply(&mut app, &all, 5_000);
        assert_selected(&app, Some("a"), Some(0));
    }

    #[test]
    fn test_selected_command_found_on_first_page_of_new_filter() {
        let all = [command("a", CommandState::Running), command("b", CommandState::Failed), command("c", CommandState::Failed)];
        let mut app = app_with(FilterMode::Failed, &all);
        app.select_row(1);

        // Running has no known commands, so c is only found once AntTP answers for All
        app.set_filter(FilterMode::Running);
        assert_eq!(ids(&app), Vec::<&str>::new());
        app.set_filter(FilterMode::All);
        apply(&mut app, &all, 2_000);
        assert_selected(&app, Some("c"), Some(2));
    }

    #[test]
    fn test_answers_for_an_earlier_filter_are_dropped() {
        let all = [command("a", CommandState::Running), command("b", CommandState::Failed)];
        let mut app = app_with(FilterMode::All, &all);
        let late = answer(&app, &all);
        app.set_filter(FilterMode::Failed);
        app.apply_refresh(late, 2_000);
        assert_eq!(ids(&app), ["b"]);
        assert_eq!(app.total, None);
        assert!(!render(&mut app).contains(" of "));
    }

    fn many(count: usize) -> Vec<Command> {
        (0..count).map(|i| command(&format!("c{i:03}"), CommandState::Running)).collect()
    }

    #[test]
    fn test_paging_through_more_commands_than_fit_in_one_response() {
        let all = many(250);
        let mut app = app_with(FilterMode::All, &all);
        assert_eq!(app.commands.len(), 100);
        assert!(render(&mut app).contains("Mode: All - 1-100 of 250"));

        // Moving down from the last row fetches the next page
        app.select_row(99);
        app.next();
        assert_eq!(app.query().offset, 100);
        assert!(render(&mut app).contains("1-100 of 250 - loading 101-200"));
        apply(&mut app, &all, 2_000);
        assert_selected(&app, Some("c100"), Some(0));
        assert!(render(&mut app).contains("101-200 of 250"));

        // and moving up from the first row fetches the previous one
        app.previous();
        apply(&mut app, &all, 3_000);
        assert_selected(&app, Some("c099"), Some(99));

        // Moving up from the very first row goes to the end of the list, and back again
        app.select_row(0);
        app.previous();
        apply(&mut app, &all, 4_000);
        assert_selected(&app, Some("c249"), Some(49));
        assert!(render(&mut app).contains("201-250 of 250"));
        app.next();
        apply(&mut app, &all, 5_000);
        assert_selected(&app, Some("c000"), Some(0));

        // PgDn and PgUp move a page at a time, stopping at either end
        app.next_page();
        app.next_page(); // the page hasn't arrived yet, so this is the same request
        apply(&mut app, &all, 6_000);
        app.next_page();
        apply(&mut app, &all, 7_000);
        assert_eq!(app.offset, 200);
        app.next_page();
        assert_eq!(app.offset, 200);
        app.previous_page();
        apply(&mut app, &all, 8_000);
        assert_selected(&app, Some("c100"), Some(0));
    }

    #[test]
    fn test_page_past_the_end_moves_back_when_the_list_shrinks() {
        let mut app = app_with(FilterMode::All, &many(250));
        app.previous();
        app.select_row(0);
        app.previous();
        apply(&mut app, &many(250), 2_000);
        assert_eq!(app.offset, 200);

        let fewer = many(150);
        apply(&mut app, &fewer, 3_000);
        assert_eq!((app.offset, app.query().offset), (200, 100));
        apply(&mut app, &fewer, 4_000);
        assert_eq!(app.offset, 100);
        assert_selected(&app, Some("c149"), Some(49));
    }

    #[test]
    fn test_page_shown_is_kept_until_the_requested_one_arrives() {
        let all = many(250);
        let mut app = app_with(FilterMode::All, &all);
        app.select_row(0);
        app.next_page();
        fail(&mut app, "Connection refused", 2_000);

        // The title describes the rows shown, and moves are counted from them
        let screen = render(&mut app);
        assert!(screen.contains("Mode: All - 1-100 of 250 - OUT OF DATE"));
        assert!(!screen.contains("loading"));
        app.previous();
        assert_eq!(app.query().offset, 200); // the end of the list, rather than page 1 again
        app.next_page();
        assert_eq!(app.query().offset, 100); // the page after the one shown

        // A page that arrives late is dropped once another has been asked for
        let late = answer(&app, &all);
        app.previous();
        app.apply_refresh(late, 3_000);
        assert_eq!((app.offset, app.query().offset), (0, 200));
        assert_selected(&app, Some("c000"), Some(0));

        // Going back to the page shown cancels the one being fetched
        app.select_row(1);
        app.previous();
        assert_eq!((app.query().offset, app.pending_row), (0, None));
        assert_selected(&app, Some("c000"), Some(0));
    }

    #[test]
    fn test_last_page_offset() {
        assert_eq!(last_page_offset(0), 0);
        assert_eq!(last_page_offset(100), 0);
        assert_eq!(last_page_offset(101), 100);
        assert_eq!(last_page_offset(250), 200);
    }

    #[test]
    fn test_format_state_and_stage() {
        let running = with_stage(command("a", CommandState::Running), Stage::Paying);
        assert_eq!(format_state(&running), "RUNNING / PAYING");
        assert_eq!(format_state(&command("a", CommandState::Completed)), "COMPLETED");
        let blocked = with_stage(command("a", CommandState::Waiting), Stage::Blocked);
        assert_eq!(format_state(&blocked), "WAITING / BLOCKED");

        // Values added to AntTP later are shown as they are
        let mut unknown = command("a", CommandState::Aborted);
        unknown.stage = 99;
        assert_eq!(format_state(&unknown), "ABORTED / STAGE 99");
        unknown.state = 42;
        assert_eq!(format_state(&unknown), "STATE 42 / STAGE 99");
    }

    #[test]
    fn test_format_queue() {
        let queue = |queue_type: i32, lane: u32| format_queue(Some(&Queue { r#type: queue_type, lane }));
        assert_eq!(queue(QueueType::Keyed as i32, 2), "KEYED 2");
        assert_eq!(queue(QueueType::Bulk as i32, 0), "BULK");
        assert_eq!(queue(QueueType::Unordered as i32, 7), "UNORDERED");
        assert_eq!(queue(QueueType::Shared as i32, 0), "SHARED");
        assert_eq!(queue(9, 1), "QUEUE 9");
        assert_eq!(format_queue(None), "-");
    }

    #[test]
    fn test_format_attempt_progress_size_and_countdown() {
        let mut retried = command("a", CommandState::Running);
        assert_eq!(format_attempt(&retried), "");
        retried.attempt = 1;
        retried.max_attempts = 6;
        assert_eq!(format_attempt(&retried), "");
        retried.attempt = 3;
        assert_eq!(format_attempt(&retried), "3/6");
        retried.max_attempts = 0;
        assert_eq!(format_attempt(&retried), "3");

        assert_eq!(format_progress(Some(&Progress { stored: 41, total: 53 })), "41/53");
        assert_eq!(format_progress(Some(&Progress { stored: 0, total: 0 })), "");
        assert_eq!(format_progress(None), "");

        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KiB");
        assert_eq!(format_size(209_715_200), "200.0 MiB");

        assert_eq!(format_countdown(14_200, 10_000), "in 4.2 s");
        assert_eq!(format_countdown(10_000, 10_000), "now");
    }

    #[test]
    fn test_commands_needing_attention_stand_out() {
        let color = |state, stage| state_color(&with_stage(command("a", state), stage));
        assert_eq!(color(CommandState::Failed, Stage::Unspecified), Some(Color::Red));
        assert_eq!(color(CommandState::Waiting, Stage::Blocked), Some(Color::Yellow));
        assert_eq!(color(CommandState::Running, Stage::Retrying), Some(Color::Yellow));
        assert_eq!(color(CommandState::Running, Stage::CheckingPayment), Some(Color::Yellow));
        assert_eq!(color(CommandState::Running, Stage::Storing), None);
        assert_eq!(color(CommandState::Completed, Stage::Unspecified), None);
    }

    #[test]
    fn test_less_important_columns_hidden_on_narrow_terminals() {
        assert_eq!(visible_columns(200), COLUMNS);
        assert_eq!(visible_columns(table_width(&COLUMNS)), COLUMNS);
        let narrow = visible_columns(100);
        assert!(!narrow.contains(&Column::Attempt));
        assert!(!narrow.contains(&Column::Progress));
        assert!(narrow.contains(&Column::State) && narrow.contains(&Column::Waiting));
        let narrowest = visible_columns(40);
        assert_eq!(narrowest, [Column::Id, Column::Name, Column::State, Column::Waiting, Column::Running]);
    }

    fn busy_command() -> Command {
        Command {
            id: "2170abcdef".to_string(),
            name: "CreatePublicDataCommand".to_string(),
            state: CommandState::Running as i32,
            stage: Stage::Retrying as i32,
            queue: Some(Queue { r#type: QueueType::Keyed as i32, lane: 2 }),
            blocked_by: vec!["1111".to_string(), "2222".to_string()],
            attempt: 3,
            max_attempts: 6,
            next_attempt_at: Some(14_000),
            error: Some(command::Error {
                kind: ErrorKind::Unresolved as i32,
                message: "12 chunks not stored yet".to_string(),
                at: 9_000,
            }),
            restored: true,
            payload: Some(Payload {
                address: Some("ab12cd34".to_string()),
                target: None,
                size: Some(209_715_200),
                chunks: Some(53),
            }),
            progress: Some(Progress { stored: 41, total: 53 }),
            batch_ids: vec!["b1".to_string(), "b2".to_string()],
            waiting_at: 1_000,
            running_at: Some(2_000),
            terminated_at: None,
            updated_at: 9_000,
        }
    }

    #[test]
    fn test_list_shows_queue_stage_attempt_and_progress() {
        let mut app = app_with(FilterMode::Default, &[busy_command()]);
        let screen = render(&mut app);
        for header in ["Queue", "State", "Attempt", "Progress"] {
            assert!(screen.contains(header), "missing {header}");
        }
        assert!(screen.contains("↻ CreatePublicDataCommand"));
        assert!(screen.contains("KEYED 2"));
        assert!(screen.contains("RUNNING / RETRYING"));
        assert!(screen.contains("3/6"));
        assert!(screen.contains("41/53"));

        let screen = render_width(&mut app, 90);
        assert!(!screen.contains("Attempt") && !screen.contains("41/53"));
        assert!(screen.contains("RUNNING / RETRYING"));
    }

    #[test]
    fn test_details_show_every_new_field_that_applies() {
        let mut app = app_with(FilterMode::Default, &[busy_command()]);
        app.select_row(0);
        app.open_details(10_000);
        let text: Vec<String> = details_lines(app.details.as_ref().unwrap(), 10_000)
            .iter()
            .map(|line| line.to_string())
            .collect();
        let expected = [
            "ID: 2170abcdef".to_string(),
            "State: RUNNING / RETRYING".to_string(),
            "Queue: KEYED 2".to_string(),
            format!("Updated: {} (1.000 s ago)", format_local_time(9_000)),
            "Restored: yes, resumed from disk after a restart".to_string(),
            "Blocked by: 1111, 2222".to_string(),
            "Retries: attempt 3 of 6, next in 4.0 s".to_string(),
            "Progress: 41/53 chunks stored".to_string(),
            "Payment batches: b1, b2".to_string(),
            format!("Error: UNRESOLVED at {}", format_local_time(9_000)),
            "  12 chunks not stored yet".to_string(),
            format!("  {UNRESOLVED_HELP}"),
            "Payload:".to_string(),
            "  Address: ab12cd34".to_string(),
            "  Size: 200.0 MiB (209715200 bytes)".to_string(),
            "  Chunks: 53".to_string(),
        ];
        for line in &expected {
            assert!(text.contains(line), "missing {line:?} in {text:#?}");
        }
        assert!(!text.iter().any(|line| line.contains("Target")));
    }

    #[test]
    fn test_details_leave_out_what_does_not_apply() {
        let mut app = app_with(FilterMode::Default, &[command("a", CommandState::Waiting)]);
        app.select_row(0);
        app.open_details(1_000);
        let screen = render(&mut app);
        assert!(screen.contains("State: WAITING"));
        for absent in ["Restored", "Blocked by", "Retries", "Progress:", "Payment batches", "Error", "Payload", "Updated"] {
            assert!(!screen.contains(absent), "unexpected {absent}");
        }
    }

    #[test]
    fn test_details_scroll_and_close() {
        let mut app = app_with(FilterMode::Default, &[busy_command()]);
        assert!(handle_key(&mut app, KeyCode::Down, 1_000));
        assert!(handle_key(&mut app, KeyCode::Enter, 1_000));
        assert_eq!(app.query().details_id.as_deref(), Some("2170abcdef"));

        handle_key(&mut app, KeyCode::PageDown, 1_000);
        handle_key(&mut app, KeyCode::Up, 1_000);
        assert_eq!(app.details_scroll, DETAILS_PAGE_LINES - 1);
        let screen = render_size(&mut app, 100, 20);
        assert_eq!(app.details_scroll, DETAILS_PAGE_LINES - 1);
        assert!(!screen.contains("ID: 2170abcdef"));
        handle_key(&mut app, KeyCode::Home, 1_000);
        assert!(render_size(&mut app, 100, 20).contains("ID: 2170abcdef"));

        // q doesn't quit while the details are open
        assert!(handle_key(&mut app, KeyCode::Char('q'), 1_000));

        handle_key(&mut app, KeyCode::Esc, 1_000);
        assert_eq!(app.query().details_id, None);
        assert!(!handle_key(&mut app, KeyCode::Char('q'), 1_000));
    }

    #[test]
    fn test_details_scroll_to_the_end_of_a_long_wrapped_error() {
        let mut long = busy_command();
        let words: Vec<String> = (0..400).map(|i| format!("word{i}")).collect();
        long.error.as_mut().unwrap().message = format!("{} END-OF-ERROR", words.join(" "));
        let mut app = app_with(FilterMode::Default, &[long]);
        app.select_row(0);
        app.open_details(1_000);

        // Far more rows than lines, as the error wraps
        for _ in 0..100 {
            handle_key(&mut app, KeyCode::PageDown, 1_000);
        }
        let screen = render_width(&mut app, 100);
        let lines = details_lines(app.details.as_ref().unwrap(), 1_000).len() as u16;
        assert!(app.details_scroll > lines, "scroll {} stopped at the line count", app.details_scroll);
        assert!(screen.contains("END-OF-ERROR"));
        assert!(screen.contains("Chunks: 53")); // the last row is at the bottom
        let last_row = screen.lines().position(|l| l.contains("Chunks: 53")).unwrap();
        assert!(screen.lines().nth(last_row + 1).unwrap().contains("Enter close"));

        // and it doesn't scroll past it
        handle_key(&mut app, KeyCode::Down, 1_000);
        assert_eq!(render_width(&mut app, 100), screen);
    }

    #[test]
    fn test_details_marked_out_of_date_when_they_cannot_be_refreshed() {
        let all = [command("a", CommandState::Waiting)];
        let mut app = app_with(FilterMode::Default, &all);
        app.select_row(0);
        app.open_details(1_000);
        apply(&mut app, &all, 3_500);

        // The list is refreshed, but the command isn't
        let query = app.query();
        let page = Page { commands: all.to_vec(), total: 1 };
        let details = Some(DetailsResult::Failed("no answer within 5s".to_string()));
        app.apply_refresh(Refresh { query, page: Ok(page), details }, 9_000);
        let screen = render(&mut app);
        assert!(screen.contains(&format!(
            "Can't refresh this command: no answer within 5s - showing details from {}",
            format_local_time(3_500),
        )));
        assert!(screen.contains("Waiting: 2.500 s")); // stopped when last fetched
        assert!(!screen.contains("OUT OF DATE")); // the list itself is current

        apply(&mut app, &[command("a", CommandState::Running)], 10_000);
        let screen = render(&mut app);
        assert!(screen.contains("State: RUNNING"));
        assert!(!screen.contains("Can't refresh"));
    }

    #[test]
    fn test_details_follow_command_into_another_state() {
        let mut app = app_with(FilterMode::Default, &[command("a", CommandState::Running), command("b", CommandState::Running)]);
        app.select_row(0);
        app.open_details(1_000);

        let mut failed = command("a", CommandState::Failed);
        failed.error = Some(command::Error {
            kind: ErrorKind::Unrecoverable as i32,
            message: "out of funds".to_string(),
            at: 1_500,
        });
        apply(&mut app, &[failed, command("b", CommandState::Running)], 2_000);

        // The selection moves on, but the details stay on the same command
        assert_selected(&app, Some("b"), Some(0));
        let screen = render(&mut app);
        assert!(screen.contains("ID: a"));
        assert!(screen.contains("State: FAILED"));
        assert!(screen.contains("Error: UNRECOVERABLE"));
        assert!(screen.contains("out of funds"));
        assert!(!screen.contains("No longer listed"));
    }

    #[test]
    fn test_details_fetched_by_id_when_not_on_the_page() {
        let all = many(150);
        let mut app = app_with(FilterMode::All, &all);
        app.select_row(0);
        app.open_details(1_000);
        app.next_page();
        let mut updated = all.clone();
        updated[0].state = CommandState::Completed as i32;
        apply(&mut app, &updated, 2_000);
        assert_eq!(app.commands[0].id, "c100");
        assert!(render(&mut app).contains("State: COMPLETED"));
    }

    #[test]
    fn test_details_kept_when_command_is_no_longer_listed() {
        let mut app = app_with(FilterMode::Default, &[command("a", CommandState::Waiting)]);
        app.select_row(0);
        app.open_details(1_000);
        apply(&mut app, &[command("a", CommandState::Waiting)], 3_500);
        apply(&mut app, &[], 9_000);

        let screen = render(&mut app);
        assert!(screen.contains("State: WAITING"));
        assert!(screen.contains("Waiting: 2.500 s")); // stopped when last seen
        assert!(screen.contains("No longer listed by AntTP"));

        apply(&mut app, &[command("a", CommandState::Running)], 10_000);
        let screen = render(&mut app);
        assert!(screen.contains("State: RUNNING"));
        assert!(!screen.contains("No longer listed"));
    }

    #[test]
    fn test_starting_without_anttp_then_connecting() {
        let mut app = App::new();
        assert!(render(&mut app).contains("Connecting to http://localhost:18887"));

        fail(&mut app, "Connection refused", 1_000);
        let screen = render(&mut app);
        assert!(screen.contains("Can't connect to http://localhost:18887: Connection refused - retrying"));
        assert!(!screen.contains("OUT OF DATE")); // there is no list to be out of date

        apply(&mut app, &[command("a", CommandState::Running)], 2_000);
        let screen = render(&mut app);
        assert!(screen.contains("Connected to http://localhost:18887"));
        assert!(screen.contains("name-a"));
    }

    #[test]
    fn test_losing_connection_keeps_commands_and_stops_times_until_recovery() {
        let mut app = App::new();
        apply(&mut app, &[command("a", CommandState::Waiting), command("b", CommandState::Waiting)], 3_500);
        app.select_row(1);
        assert_eq!(app.as_of_ms(9_000), 9_000);

        fail(&mut app, "Connection refused", 5_000);
        fail(&mut app, "no answer within 5s", 7_000);
        assert_selected(&app, Some("b"), Some(1));
        assert_eq!(app.as_of_ms(9_000), 3_500);
        let screen = render(&mut app);
        assert!(screen.contains("Mode: Default (W/R) - 1-2 of 2 - OUT OF DATE"));
        assert!(screen.contains(&format!(
            "OUT OF DATE - last refreshed {}: no answer within 5s - retrying",
            format_local_time(3_500),
        )));
        assert!(screen.contains("name-a"));
        assert!(screen.contains("2.500")); // waiting time when last refreshed

        // Details opened while out of date are also as of the last refresh, and are kept
        app.open_details(9_000);
        assert_eq!(app.details.as_ref().unwrap().last_seen_ms, 3_500);
        fail(&mut app, "Connection refused", 9_500);
        let screen = render(&mut app);
        assert!(screen.contains("Waiting: 2.500 s"));
        assert!(!screen.contains("No longer listed"));

        apply(&mut app, &[command("b", CommandState::Running)], 10_000);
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

    struct TestService {
        commands: Vec<Command>,
    }

    #[tonic::async_trait]
    impl command::command_service_server::CommandService for TestService {
        async fn get_commands(
            &self,
            request: tonic::Request<GetCommandsRequest>,
        ) -> Result<tonic::Response<CommandList>, tonic::Status> {
            Ok(tonic::Response::new(list_commands(&self.commands, request.get_ref())))
        }

        async fn get_command(
            &self,
            request: tonic::Request<GetCommandRequest>,
        ) -> Result<tonic::Response<Command>, tonic::Status> {
            match self.commands.iter().find(|c| c.id == request.get_ref().id) {
                Some(command) => Ok(tonic::Response::new(command.clone())),
                None => Err(tonic::Status::not_found("command not found")),
            }
        }

        async fn get_queues(
            &self,
            _: tonic::Request<command::GetQueuesRequest>,
        ) -> Result<tonic::Response<command::QueueList>, tonic::Status> {
            Ok(tonic::Response::new(command::QueueList::default()))
        }
    }

    fn test_commands() -> Vec<Command> {
        vec![command("a", CommandState::Running), command("b", CommandState::Failed)]
    }

    /// Serves commands until the returned sender is used, which closes the connections.
    fn start_server(
        address: std::net::SocketAddr,
    ) -> (tokio::sync::oneshot::Sender<()>, tokio::task::JoinHandle<()>) {
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let service = command::command_service_server::CommandServiceServer::new(TestService { commands: test_commands() });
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
        results: &mut mpsc::Receiver<Refresh>,
        wanted: impl Fn(&Refresh) -> bool,
    ) -> Refresh {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let refresh = results.recv().await.unwrap();
                if wanted(&refresh) {
                    return refresh;
                }
            }
        })
        .await
        .expect("no matching refresh result")
    }

    fn free_address() -> std::net::SocketAddr {
        // Nothing listens on it once the listener is dropped
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
    }

    fn start_refresh_loop(
        address: std::net::SocketAddr,
    ) -> (watch::Sender<Query>, mpsc::Receiver<Refresh>) {
        let endpoint = Endpoint::from_shared(format!("http://{address}")).unwrap();
        let (queries, query) = watch::channel(App::new().query());
        let (sender, results) = mpsc::channel(1);
        tokio::spawn(refresh_loop(endpoint, query, sender));
        (queries, results)
    }

    #[tokio::test]
    async fn test_refresh_loop_connects_and_reconnects() {
        let address = free_address();
        let (_queries, mut results) = start_refresh_loop(address);

        let error = results.recv().await.unwrap().page.unwrap_err();
        assert!(error.to_lowercase().contains("refused"), "unexpected error: {error}");

        let (stop, server) = start_server(address);
        let page = next_result(&mut results, |r| r.page.is_ok()).await.page.unwrap();
        assert_eq!(page.commands[0].id, "a");

        stop.send(()).unwrap();
        server.await.unwrap();
        next_result(&mut results, |r| r.page.is_err()).await;

        let _server = start_server(address);
        next_result(&mut results, |r| r.page.is_ok()).await;
    }

    #[tokio::test]
    async fn test_refresh_loop_fetches_the_latest_filter_and_details() {
        let address = free_address();
        let _server = start_server(address);
        let (queries, mut results) = start_refresh_loop(address);
        let page = next_result(&mut results, |r| r.page.is_ok()).await.page.unwrap();
        assert_eq!(page.commands.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a"]);

        // A new query is fetched straight away, rather than after the usual wait
        let started = std::time::Instant::now();
        queries.send_replace(Query { filter: FilterMode::Failed, offset: 0, details_id: Some("a".to_string()) });
        let refresh = next_result(&mut results, |r| r.query.filter == FilterMode::Failed).await;
        assert!(started.elapsed() < refresh_delay(0));
        let page = refresh.page.unwrap();
        assert_eq!((page.commands[0].id.as_str(), page.total), ("b", 1));
        assert_eq!(refresh.details, Some(DetailsResult::Found(Box::new(command("a", CommandState::Running)))));

        queries.send_replace(Query { filter: FilterMode::All, offset: 0, details_id: Some("gone".to_string()) });
        let refresh = next_result(&mut results, |r| r.query.filter == FilterMode::All).await;
        assert_eq!(refresh.details, Some(DetailsResult::NotFound));
    }

    #[tokio::test]
    async fn test_refresh_times_out_when_anttp_does_not_answer() {
        // Connections are made, but never answered
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let channel = Endpoint::from_shared(format!("http://{address}")).unwrap().connect_lazy();
        let mut client = CommandServiceClient::new(channel);
        let query = Query { filter: FilterMode::Default, offset: 0, details_id: Some("a".to_string()) };
        let refresh = fetch(&mut client, &query, Duration::from_millis(200)).await;
        assert_eq!(refresh.page.unwrap_err(), "no answer within 0.2s");
        assert_eq!(refresh.details, None); // not fetched, as the list couldn't be
    }
}
