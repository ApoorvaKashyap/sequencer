# Sequencer

An intelligent personal time management and task scheduling system written in Rust, combining extended `todo.txt` syntax, SQLite persistence, a priority- and constraint-aware scheduling engine, an interactive `ratatui` TUI, and bidirectional Google Calendar sync.

## Quick Start

```bash
# Run unit tests (todo.txt parser + scheduling engine)
cargo test

# Add a task via CLI (auto-schedules immediately if enabled in config.toml)
cargo run -- add "(A) Write report +work @work due:2026-12-31 dur:2h30m split:yes window:09:00-17:00"

# List open tasks
cargo run -- list

# Preview & apply schedule changes from CLI
cargo run -- schedule

# View scheduled week in terminal
cargo run -- week

# Launch the interactive TUI (default)
cargo run
```

## TUI Keybindings

- `1` / `2` / `3` / `4`: Switch tabs (Week View, Tasks Queue, Settings, Reshuffle Preview)
- `s`: Generate a proposed schedule and open Reshuffle Preview
- `g`: Sync with Google Calendar (when enabled)
- `q`: Quit
- **Week View**: `h`/`l` or `Left`/`Right` to move days, `t` to jump to today
- **Tasks Queue**: `j`/`k` to select, `a` to add a new task, `d` to mark complete
- **Settings**: `j`/`k` to select, `+`/`-` to adjust values or toggle strictness/type, `n` to add a slot, `x` to delete a slot, `w` to save `config.toml`
- **Reshuffle Preview**: `j`/`k` to scroll, `Enter`/`y` to apply schedule, `Esc`/`n` to discard

## Google Calendar Setup

1. Create an OAuth 2.0 **Desktop App** credential in Google Cloud Console with the Google Calendar API enabled.
2. Save the downloaded JSON file as `credentials.json` in the project root.
3. Run `cargo run -- auth` and complete authorization in your browser (creates `token.json`).
4. Set `enabled = true` under `[google_calendar]` in `config.toml`.
