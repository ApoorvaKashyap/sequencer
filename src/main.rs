mod calendar;
mod cli;
mod config;
mod db;
mod scheduler;
mod task;
mod tui;

use anyhow::Result;
use calendar::{detect_gcal_conflicts, CalendarSyncState, GoogleCalendarClient};
use clap::Parser;
use cli::{Cli, Commands};
use config::{resolve_config_path, AppConfig};
use db::Database;
use jiff::ZonedDateTime;
use scheduler::{DiffKind, ScheduleProposal, Scheduler};
use std::collections::HashMap;
use std::io::{self, Write};
use task::{sanitize_terminal_text, Task, TaskSource};

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let config_path = resolve_config_path(cli.config.as_deref());
    let config_path_str = config_path.to_string_lossy().into_owned();
    if matches!(cli.command, Some(Commands::InitConfig)) {
        AppConfig::load_or_create(&config_path, true)?;
        println!("Config ready at '{}'.", config_path_str);
        return Ok(());
    }
    let config = AppConfig::load_or_create(&config_path, cli.config.is_none())?;
    let db = Database::connect(&config.general.database_path).await?;

    match cli.command.unwrap_or(Commands::Tui) {
        Commands::Add { task } => {
            let parsed = Task::parse_todo_line(&task, TaskSource::Cli)?;
            db.insert_task(&parsed).await?;
            println!(
                "Added task: {}",
                sanitize_terminal_text(&parsed.to_todo_line())
            );

            if config.general.auto_schedule_on_cli {
                run_cli_schedule(&config, &db, true).await?;
            }
        }
        Commands::List => {
            let tasks = db.list_open_tasks().await?;
            if tasks.is_empty() {
                println!("No open tasks found. Add one with: sequencer add \"(A) My task dur:1h\"");
            } else {
                for (idx, t) in tasks.iter().enumerate() {
                    println!(
                        "{:>2}. {}",
                        idx + 1,
                        sanitize_terminal_text(&t.to_todo_line())
                    );
                }
            }
        }
        Commands::Schedule { yes } => {
            run_cli_schedule(&config, &db, yes).await?;
        }
        Commands::Week => {
            let tasks = db.list_open_tasks().await?;
            let slots = db.list_scheduled_slots().await?;
            let task_map: HashMap<&str, &Task> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();

            if slots.is_empty() {
                println!("No tasks scheduled yet. Run `sequencer schedule` to generate a plan.");
            } else {
                let mut current_day = None;
                for slot in &slots {
                    let day = slot.start_time.date();
                    if current_day != Some(day) {
                        println!("\n=== {} ===", day.strftime("%A, %Y-%m-%d"));
                        current_day = Some(day);
                    }
                    let title = task_map
                        .get(slot.task_id.as_str())
                        .map(|t| t.description.as_str())
                        .unwrap_or("(unknown task)");
                    let warn_tag = if slot.has_soft_warning { " [WARN]" } else { "" };
                    println!(
                        "  {} - {}  {}{}",
                        slot.start_time.strftime("%H:%M"),
                        slot.end_time.strftime("%H:%M"),
                        sanitize_terminal_text(title),
                        warn_tag
                    );
                }
            }
        }
        Commands::Done { index } => {
            let (target, remaining_after) = select_open_task(&db, index).await?;
            db.mark_task_completed(&target.id).await?;
            println!(
                "Marked completed: {}",
                sanitize_terminal_text(&target.description)
            );
            if config.general.auto_schedule_on_cli && remaining_after {
                run_cli_schedule(&config, &db, false).await?;
            }
        }
        Commands::Delete { index, yes } => {
            let (target, remaining_after) = select_open_task(&db, index).await?;
            let clean_desc = sanitize_terminal_text(&target.description);
            if yes
                || confirm_prompt(&format!(
                    "Permanently delete task '{}'? [y/N]: ",
                    clean_desc
                ))?
            {
                db.delete_task(&target.id).await?;
                println!("Deleted task: {}", clean_desc);
                if config.general.auto_schedule_on_cli && remaining_after {
                    run_cli_schedule(&config, &db, false).await?;
                }
            } else {
                println!("Deletion cancelled.");
            }
        }
        Commands::Auth => {
            let client = GoogleCalendarClient::new(config.google_calendar.clone());
            client.authenticate_interactive().await?;
        }
        Commands::Sync => {
            if !config.google_calendar.enabled {
                println!(
                    "Google Calendar sync is disabled in '{}'. Set `enabled = true` under [google_calendar].",
                    config_path_str
                );
            } else {
                let client = GoogleCalendarClient::new(config.google_calendar.clone());
                let state = client.pull_calendar_state(14).await?;
                let imported = db.insert_new_imported_tasks(&state.imported_tasks).await?;
                println!(
                    "Google Calendar sync complete: {} protected event(s), {} Sequencer event(s), {} new todo.txt task(s) imported.",
                    state.protected_blocks.len(),
                    state.owned_events.len(),
                    imported
                );
            }
        }
        Commands::InitConfig => unreachable!("handled prior to database initialization"),
        Commands::Tui => {
            tui::run_tui(db, config, config_path_str).await?;
        }
    }

    Ok(())
}

async fn run_cli_schedule(config: &AppConfig, db: &Database, auto_apply: bool) -> Result<()> {
    let gcal_client = config
        .google_calendar
        .enabled
        .then(|| GoogleCalendarClient::new(config.google_calendar.clone()));
    let sync_state = pull_gcal_if_enabled(gcal_client.as_ref(), db).await;
    let tasks = db.list_open_tasks().await?;
    let existing = db.list_scheduled_slots().await?;

    if !sync_state.owned_events.is_empty() {
        let conflicts = detect_gcal_conflicts(&tasks, &existing, &sync_state.owned_events);
        if !conflicts.is_empty() {
            println!(
                "Notice: {} event(s) were moved in Google Calendar. Applying will overwrite them unless resolved in the TUI.",
                conflicts.len()
            );
        }
    }

    let proposal = Scheduler::new(config).propose_schedule(
        &tasks,
        &existing,
        &sync_state.protected_blocks,
        ZonedDateTime::now().datetime(),
    );

    print_proposal(&proposal);

    if proposal.diffs.is_empty() {
        println!("Schedule is already up to date.");
    } else if auto_apply || confirm_prompt("\nApply these schedule changes? [y/N]: ")? {
        let final_slots =
            push_gcal_if_enabled(gcal_client.as_ref(), &tasks, &proposal.slots, &sync_state).await;
        db.replace_scheduled_slots(&final_slots).await?;
        println!("Schedule saved to SQLite.");
    } else {
        println!("Changes discarded.");
    }
    Ok(())
}

async fn pull_gcal_if_enabled(
    client: Option<&GoogleCalendarClient>,
    db: &Database,
) -> CalendarSyncState {
    let Some(client) = client else {
        return CalendarSyncState::default();
    };
    match client.pull_calendar_state(14).await {
        Ok(state) => {
            let _ = db.insert_new_imported_tasks(&state.imported_tasks).await;
            state
        }
        Err(err) => {
            eprintln!(
                "Warning: Google Calendar pull failed ({}). Continuing offline.",
                err
            );
            CalendarSyncState::default()
        }
    }
}

async fn push_gcal_if_enabled(
    client: Option<&GoogleCalendarClient>,
    tasks: &[Task],
    slots: &[scheduler::ScheduledSlot],
    sync_state: &CalendarSyncState,
) -> Vec<scheduler::ScheduledSlot> {
    let Some(client) = client else {
        return slots.to_vec();
    };
    match client
        .push_schedule(tasks, slots, &sync_state.owned_events)
        .await
    {
        Ok(updated) => {
            println!("Synced {} block(s) to Google Calendar.", updated.len());
            updated
        }
        Err(err) => {
            eprintln!(
                "Warning: Google Calendar push failed ({}). Schedule saved locally.",
                err
            );
            slots.to_vec()
        }
    }
}

fn print_proposal(proposal: &ScheduleProposal) {
    if !proposal.diffs.is_empty() {
        println!("\nProposed Schedule Changes:");
        for diff in &proposal.diffs {
            let tag = match diff.kind {
                DiffKind::Added => "[+]",
                DiffKind::Moved => "[~]",
                DiffKind::ResizedOrSplit => "[/]",
                DiffKind::Deferred => "[-]",
            };
            println!(
                "  {} {}",
                tag,
                sanitize_terminal_text(&diff.task_description)
            );
            if let Some(ref old_s) = diff.old_summary {
                println!("      Old: {}", sanitize_terminal_text(old_s));
            }
            if let Some(ref new_s) = diff.new_summary {
                println!("      New: {}", sanitize_terminal_text(new_s));
            }
            println!("      Why: {}", sanitize_terminal_text(&diff.reason));
        }
    }

    if !proposal.warnings.is_empty() {
        println!("\nWarnings:");
        for w in &proposal.warnings {
            println!(
                "  ! [{}] {}",
                sanitize_terminal_text(&w.task_description),
                sanitize_terminal_text(&w.message)
            );
        }
    }
}

async fn select_open_task(db: &Database, index: usize) -> Result<(Task, bool)> {
    let tasks = db.list_open_tasks().await?;
    if index == 0 || index > tasks.len() {
        anyhow::bail!("Invalid task index {}. Run `sequencer list` first.", index);
    }
    let has_others = tasks.len() > 1;
    let target = tasks.into_iter().nth(index - 1).expect("validated index");
    Ok((target, has_others))
}

fn confirm_prompt(prompt: &str) -> Result<bool> {
    print!("{}", prompt);
    io::stdout().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    Ok(matches!(input.trim().to_lowercase().as_str(), "y" | "yes"))
}
