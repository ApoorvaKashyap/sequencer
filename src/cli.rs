use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "sequencer",
    version,
    about = "Intelligent personal planner and task scheduler"
)]
pub struct Cli {
    /// Path to configuration file (defaults to ./config.toml if present, else XDG config dir)
    #[arg(short, long)]
    pub config: Option<String>,

    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Add a new task using extended todo.txt syntax (schedules immediately via CLI)
    Add {
        /// Task string, e.g. "(A) Write report +work @office dur:2h due:2026-12-31"
        task: String,
    },
    /// List all open tasks currently stored in SQLite
    List,
    /// Run the scheduler, preview reshuffle diffs, and optionally apply them
    Schedule {
        /// Apply the proposed schedule without prompting for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Show the current scheduled week in the terminal
    Week,
    /// Mark a task as completed by its list index (1-based)
    Done {
        /// Task number shown in `sequencer list`
        index: usize,
    },
    /// Permanently delete a task by its list index (1-based)
    Delete {
        /// Task number shown in `sequencer list`
        index: usize,
        /// Delete without prompting for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Authenticate with Google Calendar via OAuth2 (saves token.json)
    Auth,
    /// Pull protected events and todo.txt tasks from Google Calendar
    Sync,
    /// Initialize default config.toml if it does not exist yet
    InitConfig,
    /// Launch the interactive TUI (default when no subcommand is given)
    Tui,
}
