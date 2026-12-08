use anyhow::{Context, Result};
use jiff::civil::{Time, Weekday};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub general: GeneralConfig,
    pub google_calendar: GoogleCalendarConfig,
    #[serde(default)]
    pub time_slots: Vec<TimeSlotConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    pub database_path: String,
    pub default_min_chunk_minutes: u32,
    pub default_buffer_minutes: u32,
    pub auto_schedule_on_cli: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleCalendarConfig {
    pub enabled: bool,
    pub target_calendar_id: String,
    #[serde(default)]
    pub read_calendar_ids: Vec<String>,
    #[serde(default = "default_credentials_path")]
    pub credentials_path: String,
    #[serde(default = "default_token_path")]
    pub token_path: String,
    pub ownership_marker: String,
    #[serde(default)]
    pub import_calendar_tasks: bool,
}

fn default_credentials_path() -> String {
    "credentials.json".to_string()
}

fn default_token_path() -> String {
    "token.json".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SlotType {
    Blocked,
    Available,
    Context,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Strictness {
    Hard,
    Soft,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimeSlotConfig {
    pub name: String,
    pub days: String,
    pub start: String,
    pub end: String,
    pub slot_type: SlotType,
    pub context_filter: Option<String>,
    pub strictness: Strictness,
}

impl TimeSlotConfig {
    /// Parses the `start` and `end` HH:MM strings into `Time`.
    pub fn time_bounds(&self) -> Result<(Time, Time)> {
        let start = Time::strptime("%H:%M", &self.start).with_context(|| {
            format!(
                "Invalid start time '{}' in slot '{}'",
                self.start, self.name
            )
        })?;
        let end = Time::strptime("%H:%M", &self.end)
            .with_context(|| format!("Invalid end time '{}' in slot '{}'", self.end, self.name))?;
        Ok((start, end))
    }

    /// Expands day patterns like "Mon-Fri", "Mon-Sun", or "Mon,Wed,Fri" into `Weekday`s.
    pub fn active_weekdays(&self) -> Result<Vec<Weekday>> {
        let trimmed = self.days.trim();
        if let Some((start_str, end_str)) = trimmed.split_once('-') {
            let start_day = parse_weekday(start_str)?;
            let end_day = parse_weekday(end_str)?;
            let mut days = Vec::new();
            let mut current = start_day;
            loop {
                days.push(current);
                if current == end_day {
                    break;
                }
                current = current.next();
            }
            Ok(days)
        } else {
            trimmed
                .split(',')
                .map(|part| parse_weekday(part.trim()))
                .collect()
        }
    }
}

fn parse_weekday(s: &str) -> Result<Weekday> {
    match s.to_lowercase().as_str() {
        "mon" | "monday" => Ok(Weekday::Monday),
        "tue" | "tuesday" => Ok(Weekday::Tuesday),
        "wed" | "wednesday" => Ok(Weekday::Wednesday),
        "thu" | "thursday" => Ok(Weekday::Thursday),
        "fri" | "friday" => Ok(Weekday::Friday),
        "sat" | "saturday" => Ok(Weekday::Saturday),
        "sun" | "sunday" => Ok(Weekday::Sunday),
        _ => anyhow::bail!("Unknown weekday: '{}'", s),
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            general: GeneralConfig {
                database_path: "sequencer.db".to_string(),
                default_min_chunk_minutes: 15,
                default_buffer_minutes: 5,
                auto_schedule_on_cli: true,
            },
            google_calendar: GoogleCalendarConfig {
                enabled: false,
                target_calendar_id: "primary".to_string(),
                read_calendar_ids: vec!["primary".to_string()],
                credentials_path: default_credentials_path(),
                token_path: default_token_path(),
                ownership_marker: "[sequencer]".to_string(),
                import_calendar_tasks: false,
            },
            time_slots: Vec::new(),
        }
    }
}

/// Resolves the config path: `--config` if specified, `./config.toml` if present in CWD,
/// or `$XDG_CONFIG_HOME/sequencer/config.toml` (`~/.config/sequencer/config.toml`).
pub fn resolve_config_path(explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit {
        return PathBuf::from(p);
    }
    let local = PathBuf::from("config.toml");
    if local.exists() {
        return local;
    }
    if let Some(cfg_dir) = xdg_config_dir() {
        return cfg_dir.join("sequencer").join("config.toml");
    }
    local
}

fn xdg_config_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".config"))
}

fn xdg_data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".local").join("share"))
}

impl AppConfig {
    /// Returns defaults anchored to XDG directories when `config_path` is outside CWD.
    pub fn default_for_path(config_path: &Path) -> Self {
        let mut cfg = Self::default();
        let is_cwd_relative = config_path
            .parent()
            .map(|p| p.as_os_str().is_empty() || p == Path::new("."))
            .unwrap_or(true);
        if !is_cwd_relative {
            if let Some(cfg_dir) = config_path.parent() {
                cfg.google_calendar.credentials_path = cfg_dir
                    .join("credentials.json")
                    .to_string_lossy()
                    .into_owned();
                cfg.google_calendar.token_path =
                    cfg_dir.join("token.json").to_string_lossy().into_owned();
            }
            if let Some(data_dir) = xdg_data_dir() {
                cfg.general.database_path = data_dir
                    .join("sequencer")
                    .join("sequencer.db")
                    .to_string_lossy()
                    .into_owned();
            }
        }
        cfg
    }

    /// Validates configuration constraints (such as recurring time slot syntax) so errors fail fast.
    pub fn validate(&self) -> Result<()> {
        if self.general.default_min_chunk_minutes < 5 {
            anyhow::bail!(
                "default_min_chunk_minutes must be at least 5 (got {})",
                self.general.default_min_chunk_minutes
            );
        }
        for slot in &self.time_slots {
            slot.time_bounds()?;
            slot.active_weekdays()?;
        }
        Ok(())
    }

    /// Loads configuration from `path`, or creates a default `config.toml` there when
    /// `create_if_missing` is `true` and the file does not exist yet.
    pub fn load_or_create<P: AsRef<Path>>(path: P, create_if_missing: bool) -> Result<Self> {
        let path_ref = path.as_ref();
        if !path_ref.exists() {
            if create_if_missing {
                let rendered = render_default_config_toml(path_ref);
                let cfg: AppConfig = toml::from_str(&rendered)
                    .context("Failed to parse built-in config.toml.example template")?;
                cfg.validate()?;
                if let Err(err) = write_file_atomic(path_ref, rendered.as_bytes(), false) {
                    eprintln!(
                        "Warning: Could not create default config at '{}': {}",
                        path_ref.display(),
                        err
                    );
                }
                return Ok(cfg);
            }
            let cfg = Self::default_for_path(path_ref);
            cfg.validate()?;
            return Ok(cfg);
        }
        let content = fs::read_to_string(path_ref)
            .with_context(|| format!("Failed to read config file: {}", path_ref.display()))?;
        let config: AppConfig = toml::from_str(&content)
            .with_context(|| format!("Failed to parse TOML in: {}", path_ref.display()))?;
        config
            .validate()
            .with_context(|| format!("Invalid configuration in: {}", path_ref.display()))?;
        Ok(config)
    }

    /// Saves the current configuration back to disk atomically (used by the TUI Settings screen).
    pub fn save<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        self.validate()?;
        let content = toml::to_string_pretty(self).context("Failed to serialize config")?;
        write_file_atomic(path.as_ref(), content.as_bytes(), false).with_context(|| {
            format!(
                "Failed to write config file: {}",
                path_ref_display(path.as_ref())
            )
        })?;
        Ok(())
    }
}

/// Atomically writes `data` to `path` via a sibling temporary file and optional `0600` permissions.
pub(crate) fn write_file_atomic(
    path: &Path,
    data: &[u8],
    restrict_permissions: bool,
) -> Result<()> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.exists() {
        fs::create_dir_all(parent)?;
    }

    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = parent.join(format!(".{}.tmp.{}", file_name, Uuid::new_v4()));

    let write_res = (|| -> Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if restrict_permissions {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = restrict_permissions;

        let mut file = opts.open(&tmp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    Ok(())
}

fn path_ref_display(p: &Path) -> std::path::Display<'_> {
    p.display()
}

fn render_default_config_toml(config_path: &Path) -> String {
    let defaults = AppConfig::default_for_path(config_path);
    let template = include_str!("../config.toml.example");
    let db_val = toml::Value::String(defaults.general.database_path).to_string();
    let cred_val = toml::Value::String(defaults.google_calendar.credentials_path).to_string();
    let tok_val = toml::Value::String(defaults.google_calendar.token_path).to_string();

    let mut out = String::with_capacity(template.len() + 128);
    for line in template.lines() {
        if line.starts_with("database_path = ") {
            out.push_str("database_path = ");
            out.push_str(&db_val);
        } else if line.starts_with("credentials_path = ") {
            out.push_str("credentials_path = ");
            out.push_str(&cred_val);
        } else if line.starts_with("token_path = ") {
            out.push_str("token_path = ");
            out.push_str(&tok_val);
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_time_slot_bounds_on_validate() {
        let mut cfg = AppConfig::default();
        cfg.time_slots.push(TimeSlotConfig {
            name: "broken".to_string(),
            days: "Mon-Fri".to_string(),
            start: "25:00".to_string(),
            end: "17:00".to_string(),
            slot_type: SlotType::Blocked,
            context_filter: None,
            strictness: Strictness::Hard,
        });
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn write_file_atomic_sets_restricted_permissions_on_unix() {
        let dir = std::env::temp_dir().join(format!("seq_test_{}", Uuid::new_v4()));
        let path = dir.join("token.json");
        write_file_atomic(&path, b"{\"access_token\":\"secret\"}", true).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_invalid_weekdays_on_validate() {
        let mut cfg = AppConfig::default();
        cfg.time_slots.push(TimeSlotConfig {
            name: "broken_days".to_string(),
            days: "Mon-Funday".to_string(),
            start: "09:00".to_string(),
            end: "17:00".to_string(),
            slot_type: SlotType::Blocked,
            context_filter: None,
            strictness: Strictness::Hard,
        });
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn loads_example_config_cleanly() {
        let cfg = AppConfig::load_or_create("config.toml.example", false).unwrap();
        assert!(!cfg.time_slots.is_empty());
        assert!(!cfg.google_calendar.import_calendar_tasks);
    }

    #[test]
    fn load_or_create_writes_default_config_with_resolved_paths() {
        let dir = std::env::temp_dir().join(format!("seq_cfg_{}", Uuid::new_v4()));
        let cfg_path = dir.join("sequencer").join("config.toml");

        let cfg = AppConfig::load_or_create(&cfg_path, true).unwrap();
        assert!(cfg_path.exists());
        assert_eq!(cfg.time_slots.len(), 3);
        assert_eq!(
            cfg.google_calendar.credentials_path,
            dir.join("sequencer")
                .join("credentials.json")
                .to_string_lossy()
        );

        // Should not overwrite existing file on subsequent loads
        let mut custom = cfg.clone();
        custom.general.default_buffer_minutes = 15;
        custom.save(&cfg_path).unwrap();
        let reloaded = AppConfig::load_or_create(&cfg_path, true).unwrap();
        assert_eq!(reloaded.general.default_buffer_minutes, 15);

        let _ = fs::remove_dir_all(&dir);
    }
}
