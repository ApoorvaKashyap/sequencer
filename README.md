# Sequencer

An intelligent personal time management and task scheduling system written in Rust, combining extended `todo.txt` syntax, SQLite persistence, a priority- and constraint-aware scheduling engine, an interactive `ratatui` TUI, and bidirectional Google Calendar sync.

## Installation

### Prebuilt Linux Packages
Download the `.deb`, `.rpm`, or Arch `.pkg.tar.zst` package from the GitHub Releases page (or CI artifacts):

- **Debian / Ubuntu (`.deb`):**
  ```bash
  sudo apt install ./sequencer_*.deb
  ```
- **Fedora / RHEL (`.rpm`):**
  ```bash
  sudo dnf install ./sequencer-*.rpm
  ```
- **Arch Linux (`.pkg.tar.zst`):**
  ```bash
  sudo pacman -U ./sequencer-*.pkg.tar.zst
  ```
  Or build locally from source with `makepkg`:
  ```bash
  cd packaging/arch && makepkg -si
  ```

Packages install the binary to `/usr/bin/sequencer` and documentation/sample config to `/usr/share/doc/sequencer/`. When installed via `sudo` (`.deb`, `.rpm`, or Arch), the post-install hook also initializes `~/.config/sequencer/config.toml` if it does not already exist.

### From Source (Cargo)
```bash
cargo install --path .
```

## Post-Install Setup

When invoked outside a directory containing `./config.toml`, `sequencer` automatically uses XDG paths and creates `~/.config/sequencer/config.toml` on first run if missing:
- **Config:** `$XDG_CONFIG_HOME/sequencer/config.toml` (`~/.config/sequencer/config.toml`)
- **Database:** `$XDG_DATA_HOME/sequencer/sequencer.db` (`~/.local/share/sequencer/sequencer.db`)

Default `sleep`, `work`, and `gym` time slots are pre-populated automatically; edit `~/.config/sequencer/config.toml` or use the TUI Settings tab (`3`) to customize them.

If running directly from the cloned repository, you can also keep a local config:
```bash
cp config.toml.example config.toml
```

## Quick Start

```bash
# Add a task via CLI (auto-schedules immediately if enabled in config.toml)
sequencer add "(A) Write report +work @work due:2026-12-31 dur:2h30m split:yes window:09:00-17:00"

# List open tasks (1-based indices)
sequencer list

# Preview & apply schedule changes from CLI
sequencer schedule

# View scheduled week in terminal
sequencer week

# Mark a task completed or permanently delete it (with confirmation)
sequencer done 1
sequencer delete 1

# Launch the interactive TUI (default when no subcommand is given)
sequencer
```

*(When running from source without installing, replace `sequencer` with `cargo run --`.)*

## TUI Keybindings

- `1` / `2` / `3` / `4`: Switch tabs (Week View, Tasks Queue, Settings, Reshuffle Preview)
- `s`: Reload DB and generate a proposed schedule in Reshuffle Preview
- `r`: Reload tasks and schedule from SQLite
- `g`: Sync with Google Calendar (when enabled)
- `q`, `Ctrl+C`, `Ctrl+D`: Quit
- **Week View**: `h`/`l` or `Left`/`Right` to move days, `t` to jump to today, `a` to add a task
- **Tasks Queue**: `j`/`k` to select, `a` to add a task, `d` to mark complete, `x` or `Delete` to permanently delete (with confirmation)
- **Settings**: `j`/`k` to select, `+`/`-` to adjust values or toggle strictness/type/import, `e` to edit a slot's name/days/times/context, `n` to add a slot, `x` to delete a slot, `w` to save `config.toml`
- **Reshuffle Preview**: `j`/`k` to select/scroll diffs, `d` to defer the selected task, `u` to undo deferrals, `Enter`/`y` to apply schedule, `Esc`/`n` to discard
- **GCal Conflict Modal**: `g`/`Enter` to accept Google Calendar move times, `l`/`Esc` to keep the local schedule

## Google Calendar Setup (Optional)

1. Create an OAuth 2.0 **Desktop App** credential in Google Cloud Console with the **Google Calendar API** enabled.
2. Save the downloaded JSON file to the `credentials_path` configured in `config.toml` (e.g., `~/.config/sequencer/credentials.json` or `./credentials.json` in the repo root).
3. Run `sequencer auth` and complete authorization in your browser (creates `token.json` with `0600` permissions on Unix).
4. Set `enabled = true` under `[google_calendar]` in `config.toml`.
5. Run `sequencer sync` to verify calendar connectivity.

## Development

```bash
cargo test --locked
```
