use anyhow::{Context, Result};
use jiff::civil::{Time, Weekday};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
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

fn default_database_path() -> String {
    default_data_dir()
        .join("sequencer.db")
        .to_string_lossy()
        .into_owned()
}

fn default_credentials_path() -> String {
    default_config_dir()
        .join("credentials.json")
        .to_string_lossy()
        .into_owned()
}

fn default_token_path() -> String {
    default_config_dir()
        .join("token.json")
        .to_string_lossy()
        .into_owned()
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
                database_path: default_database_path(),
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

/// Resolves the config path as a full path: `--config` if specified, `./config.toml` if present in CWD,
/// or `$XDG_CONFIG_HOME/sequencer/config.toml` (`$HOME/.config/sequencer/config.toml`).
pub fn resolve_config_path(explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit {
        return absolutize_path(Path::new(p));
    }
    if let Ok(cwd) = std::env::current_dir() {
        let local = cwd.join("config.toml");
        if local.exists() {
            return local;
        }
    }
    default_config_dir().join("config.toml")
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .unwrap_or_else(|_| std::env::temp_dir())
        .join(path)
}

fn join_optional_suffix(base: PathBuf, suffix: &str) -> PathBuf {
    if suffix.is_empty() {
        base
    } else {
        base.join(suffix)
    }
}

fn resolve_xdg_base_dir(
    primary: Option<OsString>,
    home: Option<OsString>,
    fallback_suffix: &str,
    cwd: Option<PathBuf>,
) -> PathBuf {
    if let Some(dir) = primary.filter(|v| !v.is_empty()) {
        let p = PathBuf::from(dir);
        if p.is_absolute() {
            return p;
        }
    }
    if let Some(h) = home.filter(|v| !v.is_empty()) {
        let hp = PathBuf::from(h);
        if hp.is_absolute() {
            return join_optional_suffix(hp, fallback_suffix);
        }
    }
    if let Some(c) = cwd.filter(|p| p.is_absolute()) {
        return join_optional_suffix(c, fallback_suffix);
    }
    join_optional_suffix(std::env::temp_dir(), fallback_suffix)
}

fn default_config_dir() -> PathBuf {
    resolve_xdg_base_dir(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("HOME"),
        ".config",
        std::env::current_dir().ok(),
    )
    .join("sequencer")
}

fn default_data_dir() -> PathBuf {
    resolve_xdg_base_dir(
        std::env::var_os("XDG_DATA_HOME"),
        std::env::var_os("HOME"),
        ".local/share",
        std::env::current_dir().ok(),
    )
    .join("sequencer")
}

impl AppConfig {
    /// Returns defaults with full absolute paths anchored to `config_path`'s directory and XDG data dir.
    pub fn default_for_path(config_path: &Path) -> Self {
        let mut cfg = Self::default();
        let abs_cfg = absolutize_path(config_path);
        if let Some(cfg_dir) = abs_cfg.parent() {
            cfg.google_calendar.credentials_path = cfg_dir
                .join("credentials.json")
                .to_string_lossy()
                .into_owned();
            cfg.google_calendar.token_path =
                cfg_dir.join("token.json").to_string_lossy().into_owned();
        }
        cfg.general.database_path = default_database_path();
        cfg
    }

    fn resolve_paths(&mut self, config_dir: &Path) {
        self.general.database_path =
            expand_and_absolutize_path(&self.general.database_path, config_dir, &|k| {
                std::env::var_os(k)
            });
        self.google_calendar.credentials_path =
            expand_and_absolutize_path(&self.google_calendar.credentials_path, config_dir, &|k| {
                std::env::var_os(k)
            });
        self.google_calendar.token_path =
            expand_and_absolutize_path(&self.google_calendar.token_path, config_dir, &|k| {
                std::env::var_os(k)
            });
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
        let abs_path = absolutize_path(path.as_ref());
        let config_dir = abs_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(default_config_dir);

        if !abs_path.exists() {
            if create_if_missing {
                let rendered = render_default_config_toml(&abs_path);
                let mut cfg: AppConfig = toml::from_str(&rendered)
                    .context("Failed to parse built-in config.toml.example template")?;
                cfg.resolve_paths(&config_dir);
                cfg.validate()?;
                if let Err(err) = write_file_atomic(&abs_path, rendered.as_bytes(), false) {
                    eprintln!(
                        "Warning: Could not create default config at '{}': {}",
                        abs_path.display(),
                        err
                    );
                }
                return Ok(cfg);
            }
            let cfg = Self::default_for_path(&abs_path);
            cfg.validate()?;
            return Ok(cfg);
        }
        let content = fs::read_to_string(&abs_path)
            .with_context(|| format!("Failed to read config file: {}", abs_path.display()))?;
        let mut config: AppConfig = toml::from_str(&content)
            .with_context(|| format!("Failed to parse TOML in: {}", abs_path.display()))?;
        config.resolve_paths(&config_dir);
        config
            .validate()
            .with_context(|| format!("Invalid configuration in: {}", abs_path.display()))?;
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

fn expand_and_absolutize_path(
    raw: &str,
    config_dir: &Path,
    get_env: &dyn Fn(&str) -> Option<OsString>,
) -> String {
    let trimmed = raw.trim();
    let expanded = expand_env_vars_in_path(trimmed, get_env);
    let path = PathBuf::from(&expanded);
    let full = if path.is_absolute() {
        path
    } else {
        let base = if config_dir.is_absolute() {
            config_dir.to_path_buf()
        } else {
            absolutize_path(config_dir)
        };
        base.join(path)
    };
    full.components()
        .collect::<PathBuf>()
        .to_string_lossy()
        .into_owned()
}

fn expand_env_vars_in_path(raw: &str, get_env: &dyn Fn(&str) -> Option<OsString>) -> String {
    let mut input = raw;
    let mut out = String::with_capacity(raw.len() + 32);

    if input == "~" || input.starts_with("~/") {
        let home_dir = resolve_xdg_base_dir(None, get_env("HOME"), "", None);
        out.push_str(&home_dir.to_string_lossy());
        input = &input[1..];
    }

    let bytes = input.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &input[i + 1..];
            let (var_name, consumed) = if let Some(braced) = rest.strip_prefix('{') {
                if let Some(end_brace) = braced.find('}') {
                    (&braced[..end_brace], 1 + end_brace + 1)
                } else {
                    out.push('$');
                    i += 1;
                    continue;
                }
            } else {
                let len = rest
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                    .count();
                if len == 0 {
                    out.push('$');
                    i += 1;
                    continue;
                }
                (&rest[..len], len)
            };

            if let Some(resolved) = resolve_env_var_for_path(var_name, get_env) {
                out.push_str(&resolved);
            } else {
                // Unknown unset variable: keep literal segment rather than dropping text
                out.push_str(&input[i..i + 1 + consumed]);
            }
            i += 1 + consumed;
        } else {
            let ch = input[i..].chars().next().expect("valid char boundary");
            out.push(ch);
            i += ch.len_utf8();
        }
    }

    out
}

fn resolve_env_var_for_path(
    name: &str,
    get_env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<String> {
    match name {
        "XDG_CONFIG_HOME" => Some(
            resolve_xdg_base_dir(
                get_env("XDG_CONFIG_HOME"),
                get_env("HOME"),
                ".config",
                std::env::current_dir().ok(),
            )
            .to_string_lossy()
            .into_owned(),
        ),
        "XDG_DATA_HOME" => Some(
            resolve_xdg_base_dir(
                get_env("XDG_DATA_HOME"),
                get_env("HOME"),
                ".local/share",
                std::env::current_dir().ok(),
            )
            .to_string_lossy()
            .into_owned(),
        ),
        "HOME" => Some(
            resolve_xdg_base_dir(None, get_env("HOME"), "", std::env::current_dir().ok())
                .to_string_lossy()
                .into_owned(),
        ),
        other => get_env(other)
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string_lossy().into_owned()),
    }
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
        assert!(Path::new(&cfg.general.database_path).is_absolute());
        assert!(Path::new(&cfg.google_calendar.credentials_path).is_absolute());
        assert!(Path::new(&cfg.google_calendar.token_path).is_absolute());
        assert!(!cfg.general.database_path.contains('$'));
        assert!(!cfg.google_calendar.credentials_path.contains('$'));
        assert!(!cfg.google_calendar.token_path.contains('$'));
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

    #[test]
    fn xdg_resolution_checks_env_existence_and_always_returns_full_paths() {
        let cwd = std::env::temp_dir().join("seq_cwd_fallback");

        // Uses valid absolute primary XDG env var when set
        let from_primary = resolve_xdg_base_dir(
            Some(OsString::from("/custom/xdg-config")),
            Some(OsString::from("/home/tester")),
            ".config",
            Some(cwd.clone()),
        );
        assert_eq!(from_primary, PathBuf::from("/custom/xdg-config"));

        // Ignores unset, empty, or relative primary XDG env var and falls back to HOME
        for invalid in [
            None,
            Some(OsString::from("")),
            Some(OsString::from("rel/cfg")),
        ] {
            let resolved = resolve_xdg_base_dir(
                invalid,
                Some(OsString::from("/home/tester")),
                ".config",
                Some(cwd.clone()),
            );
            assert_eq!(resolved, PathBuf::from("/home/tester/.config"));
            assert!(resolved.is_absolute());
        }

        // Ignores relative or empty HOME and falls back to cwd/suffix
        let from_cwd = resolve_xdg_base_dir(
            None,
            Some(OsString::from("relative-home")),
            ".local/share",
            Some(cwd.clone()),
        );
        assert_eq!(from_cwd, cwd.join(".local/share"));
        assert!(from_cwd.is_absolute());

        // Even when cwd is unavailable, still falls back to an absolute path in temp_dir
        let from_temp = resolve_xdg_base_dir(None, None, ".config", None);
        assert!(from_temp.is_absolute());
    }

    #[test]
    fn expand_and_absolutize_path_checks_env_and_eliminates_relative_paths() {
        let config_dir = std::env::temp_dir().join("seq_cfg_dir");

        let env_set = |name: &str| -> Option<OsString> {
            match name {
                "XDG_CONFIG_HOME" => Some(OsString::from("/custom/config")),
                "XDG_DATA_HOME" => Some(OsString::from("/custom/data")),
                "HOME" => Some(OsString::from("/home/tester")),
                _ => None,
            }
        };

        assert_eq!(
            expand_and_absolutize_path(
                "$XDG_CONFIG_HOME/sequencer/token.json",
                &config_dir,
                &env_set
            ),
            "/custom/config/sequencer/token.json"
        );
        assert_eq!(
            expand_and_absolutize_path(
                "${XDG_DATA_HOME}/sequencer/sequencer.db",
                &config_dir,
                &env_set
            ),
            "/custom/data/sequencer/sequencer.db"
        );
        assert_eq!(
            expand_and_absolutize_path(
                "~/.config/sequencer/credentials.json",
                &config_dir,
                &env_set
            ),
            "/home/tester/.config/sequencer/credentials.json"
        );

        // Unset XDG vars fall back to full paths rather than staying empty or relative
        let env_unset = |name: &str| -> Option<OsString> {
            match name {
                "HOME" => Some(OsString::from("/home/tester")),
                _ => None,
            }
        };
        let expanded_unset = expand_and_absolutize_path(
            "$XDG_CONFIG_HOME/sequencer/credentials.json",
            &config_dir,
            &env_unset,
        );
        assert_eq!(
            expanded_unset,
            "/home/tester/.config/sequencer/credentials.json"
        );

        // Relative paths in config files resolve to full paths relative to config_dir
        let rel_resolved = expand_and_absolutize_path("sequencer.db", &config_dir, &env_unset);
        assert_eq!(
            rel_resolved,
            config_dir.join("sequencer.db").to_string_lossy()
        );
        assert!(Path::new(&rel_resolved).is_absolute());

        // Default config and default config resolution always use full paths
        let defaults = AppConfig::default();
        assert!(Path::new(&defaults.general.database_path).is_absolute());
        assert!(Path::new(&defaults.google_calendar.credentials_path).is_absolute());
        assert!(Path::new(&defaults.google_calendar.token_path).is_absolute());
        assert!(resolve_config_path(None).is_absolute());
    }
}
