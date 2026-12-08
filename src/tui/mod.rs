use crate::calendar::{
    detect_gcal_conflicts, CalendarConflict, CalendarSyncState, GoogleCalendarClient,
};
use crate::config::{AppConfig, SlotType, Strictness, TimeSlotConfig};
use crate::db::Database;
use crate::scheduler::{DiffKind, ScheduleDiff, ScheduleProposal, ScheduledSlot, Scheduler};
use crate::task::{sanitize_terminal_text, Task, TaskSource};
use anyhow::Result;
use crossterm::cursor::Show;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use jiff::civil::Date;
use jiff::{SignedDuration, ZonedDateTime};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Tabs, Wrap};
use ratatui::{Frame, Terminal};
use std::collections::{HashMap, HashSet};
use std::io;
use std::time::Duration as StdDuration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Week = 0,
    Tasks = 1,
    Settings = 2,
    Preview = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Normal,
    AddingTask,
    EditingSlot,
    ResolvingConflicts,
    ConfirmingDelete,
}

#[derive(Debug, Clone)]
struct SlotEditorState {
    slot_idx: usize,
    field_idx: usize,
    fields: [String; 4], // [name, days, HH:MM-HH:MM, context_filter]
}

const DEFAULT_STATUS_MESSAGE: &str =
    "Ready. [1-4] tabs | [a] add | [s] schedule | [r] reload DB | [g] sync GCal | [q] quit";
const STATUS_REVERT_DURATION: StdDuration = StdDuration::from_secs(2);

struct AppState {
    db: Database,
    config: AppConfig,
    config_path: String,
    active_tab: ActiveTab,
    input_mode: InputMode,
    input_buffer: String,
    status_message: String,
    status_updated_at: Option<tokio::time::Instant>,
    dirty: bool,

    // Cached data from SQLite & Google Calendar
    tasks: Vec<Task>,
    slots: Vec<ScheduledSlot>,
    gcal_client: Option<GoogleCalendarClient>,
    gcal_state: CalendarSyncState,
    pending_conflicts: Vec<CalendarConflict>,
    pending_delete: Option<(String, String)>, // (task_id, description)
    proposal: Option<ScheduleProposal>,
    proposal_deferred_ids: HashSet<String>,
    selected_diff_idx: usize,
    slot_editor: Option<SlotEditorState>,

    // View state
    week_start_date: Date,
    selected_day_offset: usize,
    task_list_state: ListState,
    settings_index: usize,
    preview_scroll: u16,
    should_quit: bool,
}

impl AppState {
    async fn new(db: Database, config: AppConfig, config_path: String) -> Result<Self> {
        let gcal_client = config
            .google_calendar
            .enabled
            .then(|| GoogleCalendarClient::new(config.google_calendar.clone()));
        let mut state = Self {
            db,
            config,
            config_path,
            active_tab: ActiveTab::Week,
            input_mode: InputMode::Normal,
            input_buffer: String::new(),
            status_message: DEFAULT_STATUS_MESSAGE.to_string(),
            status_updated_at: None,
            dirty: true,
            tasks: Vec::new(),
            slots: Vec::new(),
            gcal_client,
            gcal_state: CalendarSyncState::default(),
            pending_conflicts: Vec::new(),
            pending_delete: None,
            proposal: None,
            proposal_deferred_ids: HashSet::new(),
            selected_diff_idx: 0,
            slot_editor: None,
            week_start_date: ZonedDateTime::now().date(),
            selected_day_offset: 0,
            task_list_state: ListState::default(),
            settings_index: 0,
            preview_scroll: 0,
            should_quit: false,
        };
        state.refresh_data().await?;
        if state.config.google_calendar.enabled {
            state.sync_google_calendar().await;
        }
        Ok(state)
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = msg.into();
        self.status_updated_at = Some(tokio::time::Instant::now());
        self.dirty = true;
    }

    fn maybe_revert_status(&mut self, now: tokio::time::Instant) {
        if let Some(updated_at) = self.status_updated_at {
            if now.duration_since(updated_at) >= STATUS_REVERT_DURATION {
                self.status_message = DEFAULT_STATUS_MESSAGE.to_string();
                self.status_updated_at = None;
                self.dirty = true;
            }
        }
    }

    async fn refresh_data(&mut self) -> Result<()> {
        self.tasks = self.db.list_open_tasks().await?;
        self.slots = self.db.list_scheduled_slots().await?;
        if self.tasks.is_empty() {
            self.task_list_state.select(None);
        } else {
            let current = self.task_list_state.selected().unwrap_or(0);
            self.task_list_state
                .select(Some(current.min(self.tasks.len() - 1)));
        }
        self.dirty = true;
        Ok(())
    }

    async fn sync_google_calendar(&mut self) {
        if !self.config.google_calendar.enabled {
            self.set_status("Google Calendar is disabled in config.toml (set enabled = true).");
            return;
        }
        let client = self
            .gcal_client
            .get_or_insert_with(|| GoogleCalendarClient::new(self.config.google_calendar.clone()));
        match client.pull_calendar_state(14).await {
            Ok(state) => {
                let imported = self
                    .db
                    .insert_new_imported_tasks(&state.imported_tasks)
                    .await
                    .unwrap_or(0);
                let ext_count = state.protected_blocks.len();
                self.gcal_state = state;
                let _ = self.refresh_data().await;
                let conflicts =
                    detect_gcal_conflicts(&self.tasks, &self.slots, &self.gcal_state.owned_events);
                if !conflicts.is_empty() {
                    let count = conflicts.len();
                    self.pending_conflicts = conflicts;
                    self.input_mode = InputMode::ResolvingConflicts;
                    self.set_status(format!(
                        "{} GCal move conflict(s) detected. Press [g] to accept GCal or [l] to keep local.",
                        count
                    ));
                } else {
                    self.set_status(format!(
                        "GCal synced: {} protected event(s), {} new task(s) imported.",
                        ext_count, imported
                    ));
                }
            }
            Err(err) => {
                self.set_status(format!("GCal sync failed (offline): {}", err));
            }
        }
    }

    async fn generate_proposal(&mut self) -> Result<()> {
        self.refresh_data().await?;
        self.proposal_deferred_ids.clear();
        self.rebuild_proposal();
        Ok(())
    }

    fn rebuild_proposal(&mut self) {
        let active_tasks: Vec<Task> = self
            .tasks
            .iter()
            .filter(|t| !self.proposal_deferred_ids.contains(&t.id))
            .cloned()
            .collect();
        let scheduler = Scheduler::new(&self.config);
        let mut proposal = scheduler.propose_schedule(
            &active_tasks,
            &self.slots,
            &self.gcal_state.protected_blocks,
            ZonedDateTime::now().datetime(),
        );

        for task in &self.tasks {
            if self.proposal_deferred_ids.contains(&task.id) {
                let old_slots: Vec<String> = self
                    .slots
                    .iter()
                    .filter(|s| s.task_id == task.id)
                    .map(|s| {
                        format!(
                            "{} {}-{}",
                            s.start_time.strftime("%a %m-%d"),
                            s.start_time.strftime("%H:%M"),
                            s.end_time.strftime("%H:%M")
                        )
                    })
                    .collect();
                proposal.diffs.push(ScheduleDiff {
                    task_id: task.id.clone(),
                    task_description: task.description.clone(),
                    kind: DiffKind::Deferred,
                    old_summary: (!old_slots.is_empty()).then(|| old_slots.join(", ")),
                    new_summary: None,
                    reason: "Manually deferred by user in Reshuffle Preview".to_string(),
                });
            }
        }

        let diff_count = proposal.diffs.len();
        let warn_count = proposal.warnings.len();
        self.selected_diff_idx = self.selected_diff_idx.min(diff_count.saturating_sub(1));
        self.proposal = Some(proposal);
        self.preview_scroll = 0;
        self.active_tab = ActiveTab::Preview;
        self.set_status(format!(
            "Proposed {} change(s), {} warning(s). [Enter]/[y] apply | [d] defer | [u] undo defer | [Esc]/[n] discard.",
            diff_count, warn_count
        ));
    }

    async fn apply_proposal(&mut self) -> Result<()> {
        if let Some(proposal) = self.proposal.take() {
            let mut push_err: Option<String> = None;
            let final_slots = if self.config.google_calendar.enabled {
                let client = self.gcal_client.get_or_insert_with(|| {
                    GoogleCalendarClient::new(self.config.google_calendar.clone())
                });
                match client
                    .push_schedule(&self.tasks, &proposal.slots, &self.gcal_state.owned_events)
                    .await
                {
                    Ok(synced) => synced,
                    Err(err) => {
                        push_err = Some(err.to_string());
                        proposal.slots
                    }
                }
            } else {
                proposal.slots
            };

            self.proposal_deferred_ids.clear();
            self.db.replace_scheduled_slots(&final_slots).await?;
            self.refresh_data().await?;
            self.active_tab = ActiveTab::Week;
            if let Some(err) = push_err {
                self.set_status(format!("Saved locally, but GCal push failed: {}", err));
            } else if self.config.google_calendar.enabled {
                self.sync_google_calendar().await;
                self.set_status("Schedule applied to SQLite and synced to Google Calendar.");
            } else {
                self.set_status("Schedule applied and saved to SQLite.");
            }
        } else {
            self.set_status("No pending proposal. Press [s] to generate one.");
        }
        Ok(())
    }

    fn settings_row_count(&self) -> usize {
        4 + self.config.time_slots.len()
    }
}

const MAX_TASK_INPUT_CHARS: usize = 512;

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, Show);
    }
}

/// Launches the full-screen interactive `ratatui` interface.
pub async fn run_tui(db: Database, config: AppConfig, config_path: String) -> Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let _guard = TerminalGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = AppState::new(db, config, config_path).await?;
    event_loop(&mut terminal, &mut app).await
}

async fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut AppState,
) -> Result<()> {
    while !app.should_quit {
        app.maybe_revert_status(tokio::time::Instant::now());
        if app.dirty {
            terminal.draw(|f| draw_ui(f, app))?;
            app.dirty = false;
        }

        let poll_timeout = match app.status_updated_at {
            Some(updated_at) => STATUS_REVERT_DURATION
                .saturating_sub(updated_at.elapsed())
                .min(StdDuration::from_millis(200))
                .max(StdDuration::from_millis(10)),
            None => StdDuration::from_millis(500),
        };

        if event::poll(poll_timeout)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    handle_key_event(app, key).await?;
                    app.dirty = true;
                }
                Event::Resize(_, _) => {
                    app.dirty = true;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

async fn handle_key_event(app: &mut AppState, key: KeyEvent) -> Result<()> {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        if matches!(
            key.code,
            KeyCode::Char('c') | KeyCode::Char('C') | KeyCode::Char('d') | KeyCode::Char('D')
        ) {
            app.should_quit = true;
        }
        return Ok(());
    }

    let code = key.code;

    // Modal input handling for adding a todo.txt task
    if app.input_mode == InputMode::AddingTask {
        match code {
            KeyCode::Esc => {
                app.input_mode = InputMode::Normal;
                app.input_buffer.clear();
                app.set_status("Cancelled adding task.");
            }
            KeyCode::Enter => {
                let line = app.input_buffer.trim().to_string();
                if !line.is_empty() {
                    match Task::parse_todo_line(&line, TaskSource::Tui) {
                        Ok(task) => {
                            app.db.insert_task(&task).await?;
                            app.refresh_data().await?;
                            app.set_status(format!(
                                "Queued '{}'. Add more or press [s] to schedule.",
                                task.description
                            ));
                        }
                        Err(err) => {
                            app.set_status(format!("Parse error: {}", err));
                        }
                    }
                }
                app.input_buffer.clear();
                app.input_mode = InputMode::Normal;
            }
            KeyCode::Backspace => {
                app.input_buffer.pop();
            }
            KeyCode::Char(c)
                if !c.is_control() && app.input_buffer.chars().count() < MAX_TASK_INPUT_CHARS =>
            {
                app.input_buffer.push(c);
            }
            _ => {}
        }
        return Ok(());
    }

    // Modal confirmation for deleting a task
    if app.input_mode == InputMode::ConfirmingDelete {
        match code {
            KeyCode::Char('y') | KeyCode::Enter => {
                if let Some((task_id, desc)) = app.pending_delete.take() {
                    app.db.delete_task(&task_id).await?;
                    app.proposal_deferred_ids.remove(&task_id);
                    app.input_mode = InputMode::Normal;
                    finish_task_removal(app, "Deleted", &desc).await?;
                } else {
                    app.input_mode = InputMode::Normal;
                }
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                app.pending_delete = None;
                app.input_mode = InputMode::Normal;
                app.set_status("Cancelled task deletion.");
            }
            _ => {}
        }
        return Ok(());
    }

    // Modal input handling for editing a recurring time slot
    if app.input_mode == InputMode::EditingSlot {
        if let Some(mut editor) = app.slot_editor.take() {
            let mut keep_open = true;
            match code {
                KeyCode::Esc => {
                    keep_open = false;
                    app.set_status("Cancelled slot edit.");
                }
                KeyCode::Tab | KeyCode::Down => {
                    editor.field_idx = (editor.field_idx + 1) % 4;
                }
                KeyCode::BackTab | KeyCode::Up => {
                    editor.field_idx = (editor.field_idx + 3) % 4;
                }
                KeyCode::Backspace => {
                    editor.fields[editor.field_idx].pop();
                }
                KeyCode::Char(c)
                    if !c.is_control() && editor.fields[editor.field_idx].chars().count() < 64 =>
                {
                    editor.fields[editor.field_idx].push(c);
                }
                KeyCode::Enter => {
                    let name = editor.fields[0].trim().to_string();
                    let days = editor.fields[1].trim().to_string();
                    let time_range = editor.fields[2].trim().to_string();
                    let ctx = editor.fields[3].trim().trim_start_matches('@').to_string();

                    if name.is_empty() {
                        app.set_status("Slot name cannot be empty.");
                    } else if let Some((start, end)) = time_range.split_once('-') {
                        if let Some(existing) = app.config.time_slots.get(editor.slot_idx) {
                            let candidate = TimeSlotConfig {
                                name,
                                days,
                                start: start.trim().to_string(),
                                end: end.trim().to_string(),
                                slot_type: existing.slot_type.clone(),
                                context_filter: (!ctx.is_empty()).then_some(ctx),
                                strictness: existing.strictness.clone(),
                            };
                            match candidate
                                .time_bounds()
                                .and_then(|_| candidate.active_weekdays())
                            {
                                Ok(_) => {
                                    let slot_name = candidate.name.clone();
                                    app.config.time_slots[editor.slot_idx] = candidate;
                                    keep_open = false;
                                    app.set_status(format!(
                                        "Updated slot '{}'. Press [w] to save config.toml.",
                                        slot_name
                                    ));
                                }
                                Err(err) => {
                                    app.set_status(format!("Invalid slot: {}", err));
                                }
                            }
                        } else {
                            keep_open = false;
                        }
                    } else {
                        app.set_status("Time range must be HH:MM-HH:MM.");
                    }
                }
                _ => {}
            }
            if keep_open {
                app.slot_editor = Some(editor);
            } else {
                app.input_mode = InputMode::Normal;
            }
        } else {
            app.input_mode = InputMode::Normal;
        }
        return Ok(());
    }

    // Modal handling for Google Calendar move conflicts
    if app.input_mode == InputMode::ResolvingConflicts {
        match code {
            KeyCode::Char('g') | KeyCode::Enter => {
                let updates: Vec<_> = app
                    .pending_conflicts
                    .drain(..)
                    .map(|c| (c.slot_id, c.gcal_start, c.gcal_end))
                    .collect();
                let count = updates.len();
                app.db.apply_gcal_slot_updates(&updates).await?;
                app.refresh_data().await?;
                app.input_mode = InputMode::Normal;
                app.set_status(format!(
                    "Accepted {} Google Calendar move(s) into local SQLite.",
                    count
                ));
            }
            KeyCode::Char('l') | KeyCode::Esc => {
                app.pending_conflicts.clear();
                app.input_mode = InputMode::Normal;
                app.set_status("Kept local schedule; next push will update Google Calendar.");
            }
            _ => {}
        }
        return Ok(());
    }

    // Modal confirmation for deleting a task
    if app.input_mode == InputMode::ConfirmingDelete {
        match code {
            KeyCode::Char('y') | KeyCode::Enter => {
                if let Some((task_id, desc)) = app.pending_delete.take() {
                    app.db.delete_task(&task_id).await?;
                    app.proposal_deferred_ids.remove(&task_id);
                    app.input_mode = InputMode::Normal;
                    finish_task_removal(app, "Deleted", &desc).await?;
                } else {
                    app.input_mode = InputMode::Normal;
                }
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                app.pending_delete = None;
                app.input_mode = InputMode::Normal;
                app.set_status("Cancelled task deletion.");
            }
            _ => {}
        }
        return Ok(());
    }

    // Global navigation keys
    match code {
        KeyCode::Char('q') => {
            app.should_quit = true;
            return Ok(());
        }
        KeyCode::Char('1') => {
            app.active_tab = ActiveTab::Week;
            return Ok(());
        }
        KeyCode::Char('2') => {
            app.active_tab = ActiveTab::Tasks;
            return Ok(());
        }
        KeyCode::Char('3') => {
            app.active_tab = ActiveTab::Settings;
            return Ok(());
        }
        KeyCode::Char('4') => {
            app.active_tab = ActiveTab::Preview;
            return Ok(());
        }
        KeyCode::Char('s') => {
            app.generate_proposal().await?;
            return Ok(());
        }
        KeyCode::Char('r') => {
            app.refresh_data().await?;
            app.set_status("Reloaded tasks and schedule from SQLite.");
            return Ok(());
        }
        KeyCode::Char('g') => {
            app.sync_google_calendar().await;
            return Ok(());
        }
        _ => {}
    }

    // Tab-specific controls
    match app.active_tab {
        ActiveTab::Week => match code {
            KeyCode::Left | KeyCode::Char('h') => {
                if app.selected_day_offset > 0 {
                    app.selected_day_offset -= 1;
                } else {
                    app.week_start_date = app
                        .week_start_date
                        .saturating_sub(SignedDuration::from_hours(24));
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if app.selected_day_offset < 6 {
                    app.selected_day_offset += 1;
                } else {
                    app.week_start_date = app
                        .week_start_date
                        .saturating_add(SignedDuration::from_hours(24));
                }
            }
            KeyCode::Char('t') => {
                app.week_start_date = ZonedDateTime::now().date();
                app.selected_day_offset = 0;
                app.set_status("Jumped back to today.");
            }
            KeyCode::Char('a') => {
                app.input_mode = InputMode::AddingTask;
                app.input_buffer.clear();
            }
            _ => {}
        },
        ActiveTab::Tasks => match code {
            KeyCode::Down | KeyCode::Char('j') => {
                if !app.tasks.is_empty() {
                    let next = app
                        .task_list_state
                        .selected()
                        .map(|i| (i + 1).min(app.tasks.len() - 1))
                        .unwrap_or(0);
                    app.task_list_state.select(Some(next));
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if !app.tasks.is_empty() {
                    let prev = app
                        .task_list_state
                        .selected()
                        .map(|i| i.saturating_sub(1))
                        .unwrap_or(0);
                    app.task_list_state.select(Some(prev));
                }
            }
            KeyCode::Char('a') => {
                app.input_mode = InputMode::AddingTask;
                app.input_buffer.clear();
            }
            KeyCode::Char('d') => {
                if let Some(idx) = app.task_list_state.selected() {
                    if let Some(task) = app.tasks.get(idx).cloned() {
                        app.db.mark_task_completed(&task.id).await?;
                        app.proposal_deferred_ids.remove(&task.id);
                        finish_task_removal(app, "Completed", &task.description).await?;
                    }
                }
            }
            KeyCode::Char('x') | KeyCode::Delete => {
                if let Some(idx) = app.task_list_state.selected() {
                    if let Some(task) = app.tasks.get(idx) {
                        app.pending_delete = Some((task.id.clone(), task.description.clone()));
                        app.input_mode = InputMode::ConfirmingDelete;
                        app.set_status(
                            "Confirm task deletion ([y]/[Enter] delete, [n]/[Esc] cancel).",
                        );
                    }
                }
            }
            _ => {}
        },
        ActiveTab::Settings => match code {
            KeyCode::Down | KeyCode::Char('j') => {
                let max_idx = app.settings_row_count().saturating_sub(1);
                app.settings_index = (app.settings_index + 1).min(max_idx);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.settings_index = app.settings_index.saturating_sub(1);
            }
            KeyCode::Char('+') | KeyCode::Right => match app.settings_index {
                0 => {
                    app.config.general.default_min_chunk_minutes = app
                        .config
                        .general
                        .default_min_chunk_minutes
                        .saturating_add(5)
                        .min(24 * 60);
                }
                1 => {
                    app.config.general.default_buffer_minutes = app
                        .config
                        .general
                        .default_buffer_minutes
                        .saturating_add(5)
                        .min(24 * 60);
                }
                2 => {
                    app.config.general.auto_schedule_on_cli =
                        !app.config.general.auto_schedule_on_cli
                }
                3 => {
                    app.config.google_calendar.import_calendar_tasks =
                        !app.config.google_calendar.import_calendar_tasks;
                }
                i => {
                    if let Some(slot) = app.config.time_slots.get_mut(i - 4) {
                        slot.strictness = match slot.strictness {
                            Strictness::Hard => Strictness::Soft,
                            Strictness::Soft => Strictness::Hard,
                        };
                    }
                }
            },
            KeyCode::Char('-') | KeyCode::Left => match app.settings_index {
                0 => {
                    app.config.general.default_min_chunk_minutes = app
                        .config
                        .general
                        .default_min_chunk_minutes
                        .saturating_sub(5)
                        .max(5);
                }
                1 => {
                    app.config.general.default_buffer_minutes =
                        app.config.general.default_buffer_minutes.saturating_sub(5);
                }
                2 => {
                    app.config.general.auto_schedule_on_cli =
                        !app.config.general.auto_schedule_on_cli
                }
                3 => {
                    app.config.google_calendar.import_calendar_tasks =
                        !app.config.google_calendar.import_calendar_tasks;
                }
                i => {
                    if let Some(slot) = app.config.time_slots.get_mut(i - 4) {
                        slot.slot_type = match slot.slot_type {
                            SlotType::Blocked => SlotType::Available,
                            SlotType::Available => SlotType::Context,
                            SlotType::Context => SlotType::Blocked,
                        };
                    }
                }
            },
            KeyCode::Char('e') => {
                if app.settings_index >= 4 {
                    let slot_idx = app.settings_index - 4;
                    if let Some(slot) = app.config.time_slots.get(slot_idx) {
                        app.slot_editor = Some(SlotEditorState {
                            slot_idx,
                            field_idx: 0,
                            fields: [
                                slot.name.clone(),
                                slot.days.clone(),
                                format!("{}-{}", slot.start, slot.end),
                                slot.context_filter.clone().unwrap_or_default(),
                            ],
                        });
                        app.input_mode = InputMode::EditingSlot;
                    }
                }
            }
            KeyCode::Char('n') => {
                app.config.time_slots.push(TimeSlotConfig {
                    name: format!("slot_{}", app.config.time_slots.len() + 1),
                    days: "Mon-Fri".to_string(),
                    start: "18:00".to_string(),
                    end: "20:00".to_string(),
                    slot_type: SlotType::Available,
                    context_filter: None,
                    strictness: Strictness::Soft,
                });
                app.set_status("Added new time slot. Press [e] to edit or [w] to save.");
            }
            KeyCode::Char('x') => {
                if app.settings_index >= 4 {
                    let slot_idx = app.settings_index - 4;
                    if slot_idx < app.config.time_slots.len() {
                        let removed = app.config.time_slots.remove(slot_idx);
                        app.settings_index = app
                            .settings_index
                            .min(app.settings_row_count().saturating_sub(1));
                        app.set_status(format!(
                            "Removed slot '{}'. Press [w] to save config.toml.",
                            removed.name
                        ));
                    }
                }
            }
            KeyCode::Char('w') => {
                app.config.save(&app.config_path)?;
                app.set_status(format!("Saved settings to '{}'.", app.config_path));
            }
            _ => {}
        },
        ActiveTab::Preview => match code {
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(ref prop) = app.proposal {
                    if !prop.diffs.is_empty() {
                        app.selected_diff_idx =
                            (app.selected_diff_idx + 1).min(prop.diffs.len() - 1);
                    }
                }
                app.preview_scroll = app.preview_scroll.saturating_add(1);
            }
            KeyCode::Up | KeyCode::Char('k') => {
                app.selected_diff_idx = app.selected_diff_idx.saturating_sub(1);
                app.preview_scroll = app.preview_scroll.saturating_sub(1);
            }
            KeyCode::Char('d') => {
                let target_id = app
                    .proposal
                    .as_ref()
                    .and_then(|p| p.diffs.get(app.selected_diff_idx))
                    .filter(|d| d.kind != DiffKind::Deferred)
                    .map(|d| d.task_id.clone());
                if let Some(task_id) = target_id {
                    app.proposal_deferred_ids.insert(task_id);
                    app.rebuild_proposal();
                }
            }
            KeyCode::Char('u') => {
                if !app.proposal_deferred_ids.is_empty() {
                    app.proposal_deferred_ids.clear();
                    app.rebuild_proposal();
                }
            }
            KeyCode::Enter | KeyCode::Char('y') => {
                app.apply_proposal().await?;
            }
            KeyCode::Esc | KeyCode::Char('n') => {
                app.proposal = None;
                app.proposal_deferred_ids.clear();
                app.active_tab = ActiveTab::Week;
                app.set_status("Discarded proposed schedule.");
            }
            _ => {}
        },
    }

    Ok(())
}

async fn finish_task_removal(app: &mut AppState, verb: &str, description: &str) -> Result<()> {
    app.refresh_data().await?;
    if app.tasks.is_empty() {
        app.set_status(format!("{} '{}'.", verb, description));
    } else {
        app.generate_proposal().await?;
        app.set_status(format!(
            "{} '{}'. Review reshuffle proposal ([Enter]/[y] apply, [Esc]/[n] discard).",
            verb, description
        ));
    }
    Ok(())
}

fn draw_ui(f: &mut Frame, app: &mut AppState) {
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(3),
        ])
        .split(f.area());

    // 1. Header tabs
    let titles = [
        "[1] Week View",
        "[2] Tasks Queue",
        "[3] Settings",
        "[4] Reshuffle Preview",
    ];
    let tabs = Tabs::new(titles)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Sequencer — Personal Time Planner "),
        )
        .select(app.active_tab as usize)
        .style(Style::default().fg(Color::Gray))
        .highlight_style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        );
    f.render_widget(tabs, layout[0]);

    // 2. Active screen body
    match app.active_tab {
        ActiveTab::Week => draw_week_view(f, app, layout[1]),
        ActiveTab::Tasks => draw_tasks_view(f, app, layout[1]),
        ActiveTab::Settings => draw_settings_view(f, app, layout[1]),
        ActiveTab::Preview => draw_preview_view(f, app, layout[1]),
    }

    // 3. Status bar
    let clean_status = sanitize_terminal_text(&app.status_message);
    let status = Paragraph::new(clean_status)
        .style(Style::default().fg(Color::Yellow))
        .block(Block::default().borders(Borders::ALL).title(" Status "));
    f.render_widget(status, layout[2]);

    // 4. Modal overlays
    match app.input_mode {
        InputMode::Normal => {}
        InputMode::AddingTask => {
            let popup = centered_rect(72, 24, f.area());
            f.render_widget(Clear, popup);
            let prompt = Paragraph::new(vec![
                Line::from(Span::styled(
                    "Enter extended todo.txt line (Enter to queue, Esc to cancel):",
                    Style::default().fg(Color::Gray),
                )),
                Line::from(Span::styled(
                    "Example: (A) Write report +work @work due:2026-12-31 dur:2h split:yes",
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    format!("> {}_", app.input_buffer),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
            ])
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(" Add Task "),
            );
            f.render_widget(prompt, popup);
        }
        InputMode::EditingSlot => {
            if let Some(ref editor) = app.slot_editor {
                let popup = centered_rect(66, 36, f.area());
                f.render_widget(Clear, popup);
                let labels = [
                    "Name",
                    "Days (e.g. Mon-Fri, Mon,Wed)",
                    "Time (HH:MM-HH:MM)",
                    "Context (optional, e.g. work)",
                ];
                let mut lines = vec![
                    Line::from(Span::styled(
                        "Tab/Up/Down to switch field | Enter to apply | Esc to cancel",
                        Style::default().fg(Color::Gray),
                    )),
                    Line::from(""),
                ];
                for (i, label) in labels.iter().enumerate() {
                    let active = i == editor.field_idx;
                    let style = if active {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    };
                    let cursor = if active { "_" } else { "" };
                    lines.push(Line::from(Span::styled(
                        format!(
                            "{}{}: {}{}",
                            if active { "> " } else { "  " },
                            label,
                            editor.fields[i],
                            cursor
                        ),
                        style,
                    )));
                }
                let widget = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Cyan))
                        .title(" Edit Time Slot "),
                );
                f.render_widget(widget, popup);
            }
        }
        InputMode::ResolvingConflicts => {
            let popup = centered_rect(76, 50, f.area());
            f.render_widget(Clear, popup);
            let mut lines = vec![
                Line::from(Span::styled(
                    "Sequencer-owned event(s) were moved in Google Calendar:",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            for c in &app.pending_conflicts {
                lines.push(Line::from(Span::styled(
                    format!("• {}", sanitize_terminal_text(&c.task_description)),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(Span::styled(
                    format!(
                        "    Local: {} - {}",
                        c.local_start.strftime("%a %m-%d %H:%M"),
                        c.local_end.strftime("%H:%M")
                    ),
                    Style::default().fg(Color::DarkGray),
                )));
                lines.push(Line::from(Span::styled(
                    format!(
                        "    GCal : {} - {}",
                        c.gcal_start.strftime("%a %m-%d %H:%M"),
                        c.gcal_end.strftime("%H:%M")
                    ),
                    Style::default().fg(Color::Green),
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Press [g] to accept Google Calendar times, or [l]/[Esc] to keep local schedule.",
                Style::default().fg(Color::Cyan),
            )));
            let widget = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(" Google Calendar Conflict Resolution "),
            );
            f.render_widget(widget, popup);
        }
        InputMode::ConfirmingDelete => {
            if let Some((_, ref desc)) = app.pending_delete {
                let popup = centered_rect(64, 26, f.area());
                f.render_widget(Clear, popup);
                let lines = vec![
                    Line::from(Span::styled(
                        "Permanently delete this task and its scheduled slots?",
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        format!("  {}", sanitize_terminal_text(desc)),
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Press [y] or [Enter] to confirm delete, [n] or [Esc] to cancel.",
                        Style::default().fg(Color::Cyan),
                    )),
                ];
                let widget = Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Red))
                        .title(" Confirm Delete "),
                );
                f.render_widget(widget, popup);
            }
        }
    }
}

fn draw_week_view(f: &mut Frame, app: &AppState, area: Rect) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Ratio(1, 7); 7])
        .split(area);

    let task_map: HashMap<&str, &Task> = app.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut chunk_counts: HashMap<&str, usize> = HashMap::new();
    for s in &app.slots {
        *chunk_counts.entry(s.task_id.as_str()).or_insert(0) += 1;
    }

    let today = ZonedDateTime::now().date();
    for day_idx in 0..7 {
        let day = app
            .week_start_date
            .saturating_add(SignedDuration::from_hours((day_idx as i64) * 24));
        let is_selected = day_idx == app.selected_day_offset;
        let is_today = day == today;

        let mut day_items: Vec<ListItem> = Vec::new();

        // External protected calendar events
        for ext in app
            .gcal_state
            .protected_blocks
            .iter()
            .filter(|b| b.start_time.date() == day)
        {
            let time_line = Line::from(Span::styled(
                format!(
                    "{}-{} [EXT]",
                    ext.start_time.strftime("%H:%M"),
                    ext.end_time.strftime("%H:%M")
                ),
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ));
            let title_line = Line::from(Span::styled(
                sanitize_terminal_text(&ext.title),
                Style::default().fg(Color::Gray),
            ));
            day_items.push(ListItem::new(vec![time_line, title_line, Line::from("")]));
        }

        // Sequencer scheduled task blocks
        for slot in app.slots.iter().filter(|s| s.start_time.date() == day) {
            let task = task_map.get(slot.task_id.as_str());
            let prio_str = task
                .and_then(|t| t.priority)
                .map(|p| format!("({}) ", p))
                .unwrap_or_default();
            let title = task
                .map(|t| t.description.as_str())
                .unwrap_or("(unknown task)");
            let total_chunks = chunk_counts
                .get(slot.task_id.as_str())
                .copied()
                .unwrap_or(1);
            let chunk_suffix = if total_chunks > 1 {
                format!(" [{}/{}]", slot.chunk_index + 1, total_chunks)
            } else {
                String::new()
            };

            let time_color = if slot.has_soft_warning {
                Color::Yellow
            } else {
                Color::Green
            };
            let time_line = Line::from(Span::styled(
                format!(
                    "{}-{}{}",
                    slot.start_time.strftime("%H:%M"),
                    slot.end_time.strftime("%H:%M"),
                    if slot.has_soft_warning { " !" } else { "" }
                ),
                Style::default().fg(time_color).add_modifier(Modifier::BOLD),
            ));
            let title_line = Line::from(Span::styled(
                format!(
                    "{}{}{}",
                    prio_str,
                    sanitize_terminal_text(title),
                    chunk_suffix
                ),
                Style::default().fg(Color::White),
            ));
            day_items.push(ListItem::new(vec![time_line, title_line, Line::from("")]));
        }

        if day_items.is_empty() {
            day_items.push(ListItem::new(Line::from(Span::styled(
                "  (free)",
                Style::default().fg(Color::DarkGray),
            ))));
        }

        let header = if is_today {
            format!(" {}* ", day.strftime("%a %m/%d"))
        } else {
            format!(" {} ", day.strftime("%a %m/%d"))
        };

        let border_style = if is_selected {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };

        let list = List::new(day_items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(header),
        );
        f.render_widget(list, cols[day_idx]);
    }
}

fn draw_tasks_view(f: &mut Frame, app: &mut AppState, area: Rect) {
    let scheduled_ids: std::collections::HashSet<&str> =
        app.slots.iter().map(|s| s.task_id.as_str()).collect();

    let items: Vec<ListItem> = app
        .tasks
        .iter()
        .map(|t| {
            let status_badge = if scheduled_ids.contains(t.id.as_str()) {
                Span::styled("[scheduled] ", Style::default().fg(Color::Green))
            } else {
                Span::styled("[queued]    ", Style::default().fg(Color::Yellow))
            };
            let line = Line::from(vec![
                status_badge,
                Span::raw(sanitize_terminal_text(&t.to_todo_line())),
            ]);
            ListItem::new(line)
        })
        .collect();

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Open Tasks ([a] add, [d] complete, [x] delete, [s] schedule) "),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol(">> ");

    f.render_stateful_widget(list, area, &mut app.task_list_state);
}

fn draw_settings_view(f: &mut Frame, app: &AppState, area: Rect) {
    let mut rows: Vec<String> = vec![
        format!(
            "Min chunk size (minutes): {}   ([+]/[-])",
            app.config.general.default_min_chunk_minutes
        ),
        format!(
            "Buffer between tasks (minutes): {}   ([+]/[-])",
            app.config.general.default_buffer_minutes
        ),
        format!(
            "Auto-schedule on CLI add: {}   ([+]/[-])",
            app.config.general.auto_schedule_on_cli
        ),
        format!(
            "Import GCal todo.txt tasks: {}   ([+]/[-])",
            app.config.google_calendar.import_calendar_tasks
        ),
    ];

    for slot in &app.config.time_slots {
        let ctx = slot
            .context_filter
            .as_deref()
            .map(|c| format!(" @{}", c))
            .unwrap_or_default();
        rows.push(format!(
            "Slot '{}' | {} {}-{} | {:?}{} | {:?}   ([+] strict, [-] type, [e] edit, [x] del)",
            sanitize_terminal_text(&slot.name),
            slot.days,
            slot.start,
            slot.end,
            slot.slot_type,
            ctx,
            slot.strictness
        ));
    }

    let items: Vec<ListItem> = rows
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let style = if i == app.settings_index {
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            let prefix = if i == app.settings_index {
                ">> "
            } else {
                "   "
            };
            ListItem::new(Line::from(Span::styled(
                format!("{}{}", prefix, text),
                style,
            )))
        })
        .collect();

    let list = List::new(items).block(Block::default().borders(Borders::ALL).title(
        " Settings ([j]/[k] nav, [+]/[-] toggle, [e] edit slot, [n] new, [x] del, [w] save) ",
    ));
    f.render_widget(list, area);
}

fn draw_preview_view(f: &mut Frame, app: &AppState, area: Rect) {
    let mut lines: Vec<Line> = Vec::new();

    match &app.proposal {
        None => {
            lines.push(Line::from(Span::styled(
                "No reshuffle proposal generated yet. Press [s] from any tab to run the scheduler.",
                Style::default().fg(Color::Gray),
            )));
        }
        Some(prop) => {
            if prop.diffs.is_empty() {
                lines.push(Line::from(Span::styled(
                    "Schedule is already optimal — no changes needed.",
                    Style::default().fg(Color::Green),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "Proposed Schedule Diff ([j]/[k] select, [d] defer task, [u] undo defer, [Enter]/[y] apply, [Esc]/[n] discard):",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(""));

                for (idx, diff) in prop.diffs.iter().enumerate() {
                    let is_selected = idx == app.selected_diff_idx;
                    let prefix = if is_selected { ">> " } else { "   " };
                    let (badge, color) = match diff.kind {
                        DiffKind::Added => ("[+]", Color::Green),
                        DiffKind::Moved => ("[~]", Color::Yellow),
                        DiffKind::ResizedOrSplit => ("[/]", Color::Magenta),
                        DiffKind::Deferred => ("[-]", Color::Red),
                    };
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("{}{} ", prefix, badge),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            sanitize_terminal_text(&diff.task_description),
                            if is_selected {
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD)
                            } else {
                                Style::default().add_modifier(Modifier::BOLD)
                            },
                        ),
                    ]));
                    if let Some(ref old_s) = diff.old_summary {
                        lines.push(Line::from(Span::styled(
                            format!("    Old: {}", sanitize_terminal_text(old_s)),
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                    if let Some(ref new_s) = diff.new_summary {
                        lines.push(Line::from(Span::styled(
                            format!("    New: {}", sanitize_terminal_text(new_s)),
                            Style::default().fg(Color::Green),
                        )));
                    }
                    lines.push(Line::from(Span::styled(
                        format!("    Why: {}", sanitize_terminal_text(&diff.reason)),
                        Style::default().fg(Color::Gray),
                    )));
                    lines.push(Line::from(""));
                }
            }

            if !prop.warnings.is_empty() {
                lines.push(Line::from(Span::styled(
                    "Warnings:",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
                for w in &prop.warnings {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  ! [{}] {}",
                            sanitize_terminal_text(&w.task_description),
                            sanitize_terminal_text(&w.message)
                        ),
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }
        }
    }

    let para = Paragraph::new(lines)
        .scroll((app.preview_scroll, 0))
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Reshuffle Preview ([j]/[k] nav, [d] defer, [u] undo defer, [Enter]/[y] apply, [Esc]/[n] discard) "),
        );
    f.render_widget(para, area);
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);

    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[tokio::test]
    async fn status_bar_reverts_to_default_after_two_seconds() {
        let dir = std::env::temp_dir().join(format!("seq_tui_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tui.db");
        let db = Database::connect(db_path.to_str().unwrap()).await.unwrap();

        let mut app = AppState::new(db, AppConfig::default(), "config.toml".to_string())
            .await
            .unwrap();
        assert_eq!(app.status_message, DEFAULT_STATUS_MESSAGE);

        app.set_status("Task queued!");
        app.dirty = false;
        let updated_at = app.status_updated_at.unwrap();

        app.maybe_revert_status(updated_at + StdDuration::from_millis(1999));
        assert_eq!(app.status_message, "Task queued!");
        assert!(!app.dirty);

        app.maybe_revert_status(updated_at + StdDuration::from_secs(2));
        assert_eq!(app.status_message, DEFAULT_STATUS_MESSAGE);
        assert!(app.status_updated_at.is_none());
        assert!(app.dirty);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn preview_supports_interactive_deferral_and_undo() {
        let dir = std::env::temp_dir().join(format!("seq_tui_def_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tui.db");
        let db = Database::connect(db_path.to_str().unwrap()).await.unwrap();

        let t1 = Task::parse_todo_line("(A) First task dur:1h", TaskSource::Tui).unwrap();
        let t2 = Task::parse_todo_line("(B) Second task dur:1h", TaskSource::Tui).unwrap();
        db.insert_task(&t1).await.unwrap();
        db.insert_task(&t2).await.unwrap();

        let mut app = AppState::new(db, AppConfig::default(), "config.toml".to_string())
            .await
            .unwrap();
        app.generate_proposal().await.unwrap();
        assert_eq!(app.proposal.as_ref().unwrap().slots.len(), 2);

        app.selected_diff_idx = 0;
        handle_key_event(&mut app, press(KeyCode::Char('d')))
            .await
            .unwrap();
        assert_eq!(app.proposal_deferred_ids.len(), 1);
        assert_eq!(app.proposal.as_ref().unwrap().slots.len(), 1);
        assert!(app
            .proposal
            .as_ref()
            .unwrap()
            .diffs
            .iter()
            .any(|d| d.kind == DiffKind::Deferred));

        handle_key_event(&mut app, press(KeyCode::Char('u')))
            .await
            .unwrap();
        assert!(app.proposal_deferred_ids.is_empty());
        assert_eq!(app.proposal.as_ref().unwrap().slots.len(), 2);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn settings_slot_editor_updates_and_validates_slot() {
        let dir = std::env::temp_dir().join(format!("seq_tui_slot_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tui.db");
        let db = Database::connect(db_path.to_str().unwrap()).await.unwrap();

        let mut cfg = AppConfig::default();
        cfg.time_slots.push(TimeSlotConfig {
            name: "work".to_string(),
            days: "Mon-Fri".to_string(),
            start: "09:00".to_string(),
            end: "17:00".to_string(),
            slot_type: SlotType::Context,
            context_filter: Some("work".to_string()),
            strictness: Strictness::Soft,
        });

        let mut app = AppState::new(
            db,
            cfg,
            dir.join("config.toml").to_string_lossy().into_owned(),
        )
        .await
        .unwrap();
        app.active_tab = ActiveTab::Settings;
        app.settings_index = 4; // first slot row

        handle_key_event(&mut app, press(KeyCode::Char('e')))
            .await
            .unwrap();
        assert_eq!(app.input_mode, InputMode::EditingSlot);

        // Switch to time field (index 2), clear, type new range 10:00-18:00, and apply
        handle_key_event(&mut app, press(KeyCode::Tab))
            .await
            .unwrap();
        handle_key_event(&mut app, press(KeyCode::Tab))
            .await
            .unwrap();
        for _ in 0..11 {
            handle_key_event(&mut app, press(KeyCode::Backspace))
                .await
                .unwrap();
        }
        for ch in "10:00-18:00".chars() {
            handle_key_event(&mut app, press(KeyCode::Char(ch)))
                .await
                .unwrap();
        }
        handle_key_event(&mut app, press(KeyCode::Enter))
            .await
            .unwrap();

        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.config.time_slots[0].start, "10:00");
        assert_eq!(app.config.time_slots[0].end, "18:00");

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn task_delete_requires_confirmation_and_cascades() {
        let dir = std::env::temp_dir().join(format!("seq_tui_del_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tui.db");
        let db = Database::connect(db_path.to_str().unwrap()).await.unwrap();

        let t1 = Task::parse_todo_line("(A) Keep task dur:1h", TaskSource::Tui).unwrap();
        let t2 = Task::parse_todo_line("(B) Delete me dur:1h", TaskSource::Tui).unwrap();
        db.insert_task(&t1).await.unwrap();
        db.insert_task(&t2).await.unwrap();

        let mut app = AppState::new(db, AppConfig::default(), "config.toml".to_string())
            .await
            .unwrap();
        app.active_tab = ActiveTab::Tasks;
        app.task_list_state.select(Some(1));

        // Pressing 'x' opens confirmation dialog without deleting yet
        handle_key_event(&mut app, press(KeyCode::Char('x')))
            .await
            .unwrap();
        assert_eq!(app.input_mode, InputMode::ConfirmingDelete);
        assert_eq!(app.tasks.len(), 2);

        // Pressing 'n' cancels deletion
        handle_key_event(&mut app, press(KeyCode::Char('n')))
            .await
            .unwrap();
        assert_eq!(app.input_mode, InputMode::Normal);
        assert!(app.pending_delete.is_none());
        assert_eq!(app.tasks.len(), 2);

        // Pressing 'x' then 'y' deletes the task and opens reshuffle preview for remaining task
        handle_key_event(&mut app, press(KeyCode::Char('x')))
            .await
            .unwrap();
        handle_key_event(&mut app, press(KeyCode::Char('y')))
            .await
            .unwrap();
        assert_eq!(app.input_mode, InputMode::Normal);
        assert_eq!(app.tasks.len(), 1);
        assert_eq!(app.tasks[0].id, t1.id);
        assert_eq!(app.active_tab, ActiveTab::Preview);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn respects_ctrl_c_and_ctrl_d_across_modes() {
        let dir = std::env::temp_dir().join(format!("seq_tui_ctrl_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("tui.db");
        let db = Database::connect(db_path.to_str().unwrap()).await.unwrap();

        let t1 = Task::parse_todo_line("(A) Task one dur:1h", TaskSource::Tui).unwrap();
        db.insert_task(&t1).await.unwrap();

        let mut app = AppState::new(db, AppConfig::default(), "config.toml".to_string())
            .await
            .unwrap();

        // Ctrl+C quits even when inside AddingTask modal without typing 'c'
        app.input_mode = InputMode::AddingTask;
        handle_key_event(&mut app, ctrl('c')).await.unwrap();
        assert!(app.should_quit);
        assert!(app.input_buffer.is_empty());

        // Ctrl+D quits from Tasks tab without accidentally marking the task complete
        app.should_quit = false;
        app.input_mode = InputMode::Normal;
        app.active_tab = ActiveTab::Tasks;
        app.task_list_state.select(Some(0));
        handle_key_event(&mut app, ctrl('d')).await.unwrap();
        assert!(app.should_quit);
        assert_eq!(app.db.list_open_tasks().await.unwrap().len(), 1);

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
