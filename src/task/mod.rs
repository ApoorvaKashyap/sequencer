use chrono::{Local, NaiveDate, NaiveTime};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Maximum allowed task duration in minutes (30 days) to prevent arithmetic overflow and grid exhaustion.
const MAX_DURATION_MINUTES: u32 = 30 * 24 * 60;

/// Strips terminal control and escape characters so untrusted text cannot inject ANSI/OSC sequences.
pub fn sanitize_terminal_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            out.push(' ');
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("Task description cannot be empty")]
    EmptyDescription,
    #[error("Invalid duration format '{0}' (expected e.g. 90m, 2h, 1h30m)")]
    InvalidDuration(String),
    #[error("Invalid date format '{0}' (expected YYYY-MM-DD)")]
    InvalidDate(String),
    #[error("Invalid time window '{0}' (expected HH:MM-HH:MM)")]
    InvalidTimeWindow(String),
    #[error("Invalid boolean value '{0}' for split (expected yes/no or true/false)")]
    InvalidBool(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeWindow {
    pub start: NaiveTime,
    pub end: NaiveTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskSource {
    Cli,
    Tui,
    Gcal,
}

impl TaskSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskSource::Cli => "cli",
            TaskSource::Tui => "tui",
            TaskSource::Gcal => "gcal",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "tui" => TaskSource::Tui,
            "gcal" => TaskSource::Gcal,
            _ => TaskSource::Cli,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub description: String,
    pub priority: Option<char>, // 'A'..'Z'
    pub completed: bool,
    pub created_date: NaiveDate,
    pub completed_date: Option<NaiveDate>,
    pub due_date: Option<NaiveDate>,
    pub duration_minutes: u32,
    pub is_splittable: bool,
    pub min_chunk_minutes: Option<u32>,
    pub preferred_window: Option<TimeWindow>,
    pub projects: Vec<String>,
    pub contexts: Vec<String>,
    pub source: TaskSource,
    pub raw_todo_line: String,
}

impl Task {
    /// Parses an extended todo.txt line into a `Task`.
    ///
    /// Example input:
    /// `(A) Write report +work @office due:2026-12-31 dur:3h split:yes window:09:00-17:00`
    pub fn parse_todo_line(input: &str, source: TaskSource) -> Result<Self, ParseError> {
        let sanitized = sanitize_terminal_text(input);
        let raw_todo_line = sanitized.trim().to_string();
        if raw_todo_line.is_empty() {
            return Err(ParseError::EmptyDescription);
        }

        let mut tokens = raw_todo_line.split_whitespace().peekable();

        // 1. Optional completion marker: "x"
        let mut completed = false;
        if tokens.peek() == Some(&"x") {
            completed = true;
            tokens.next();
        }

        // 2. Optional priority: "(A)" through "(Z)"
        let mut priority = None;
        if let Some(&token) = tokens.peek() {
            let bytes = token.as_bytes();
            if bytes.len() == 3
                && bytes[0] == b'('
                && bytes[2] == b')'
                && bytes[1].is_ascii_uppercase()
            {
                priority = Some(bytes[1] as char);
                tokens.next();
            }
        }

        // 3. Optional dates (completed_date and/or created_date)
        let today = Local::now().date_naive();
        let mut completed_date = None;
        let mut created_date = today;

        if completed {
            if let Some(&tok) = tokens.peek() {
                if let Ok(d) = NaiveDate::parse_from_str(tok, "%Y-%m-%d") {
                    completed_date = Some(d);
                    tokens.next();
                }
            }
        }
        if let Some(&tok) = tokens.peek() {
            if let Ok(d) = NaiveDate::parse_from_str(tok, "%Y-%m-%d") {
                created_date = d;
                tokens.next();
            }
        }

        // 4. Parse remaining tokens for description, +projects, @contexts, and key:value tags
        let mut desc_parts = Vec::new();
        let mut projects = Vec::new();
        let mut contexts = Vec::new();
        let mut due_date = None;
        let mut duration_minutes = 30;
        let mut is_splittable = true;
        let mut min_chunk_minutes = None;
        let mut preferred_window = None;

        for token in tokens {
            if let Some(proj) = token.strip_prefix('+') {
                if !proj.is_empty() {
                    projects.push(proj.to_string());
                    continue;
                }
            } else if let Some(ctx) = token.strip_prefix('@') {
                if !ctx.is_empty() {
                    contexts.push(ctx.to_string());
                    continue;
                }
            } else if let Some((key, val)) = token.split_once(':') {
                match key {
                    "due" => {
                        let d = NaiveDate::parse_from_str(val, "%Y-%m-%d")
                            .map_err(|_| ParseError::InvalidDate(val.to_string()))?;
                        due_date = Some(d);
                        continue;
                    }
                    "dur" => {
                        duration_minutes = parse_duration(val)?;
                        continue;
                    }
                    "minchunk" => {
                        min_chunk_minutes = Some(parse_duration(val)?);
                        continue;
                    }
                    "split" => {
                        is_splittable = parse_bool(val)?;
                        continue;
                    }
                    "window" => {
                        preferred_window = Some(parse_window(val)?);
                        continue;
                    }
                    _ => {}
                }
            }

            desc_parts.push(token);
        }

        let description = desc_parts.join(" ");
        if description.is_empty() {
            return Err(ParseError::EmptyDescription);
        }

        Ok(Self {
            id: Uuid::new_v4().to_string(),
            description,
            priority,
            completed,
            created_date,
            completed_date,
            due_date,
            duration_minutes,
            is_splittable,
            min_chunk_minutes,
            preferred_window,
            projects,
            contexts,
            source,
            raw_todo_line,
        })
    }

    /// Formats the task back into an extended todo.txt string.
    pub fn to_todo_line(&self) -> String {
        let mut parts = Vec::new();
        if self.completed {
            parts.push("x".to_string());
        }
        if let Some(p) = self.priority {
            parts.push(format!("({})", p));
        }
        if let Some(cd) = self.completed_date {
            parts.push(cd.format("%Y-%m-%d").to_string());
        }
        parts.push(self.created_date.format("%Y-%m-%d").to_string());
        parts.push(self.description.clone());

        for p in &self.projects {
            parts.push(format!("+{}", p));
        }
        for c in &self.contexts {
            parts.push(format!("@{}", c));
        }
        if let Some(due) = self.due_date {
            parts.push(format!("due:{}", due.format("%Y-%m-%d")));
        }
        parts.push(format!("dur:{}m", self.duration_minutes));
        if !self.is_splittable {
            parts.push("split:no".to_string());
        }
        if let Some(min_c) = self.min_chunk_minutes {
            parts.push(format!("minchunk:{}m", min_c));
        }
        if let Some(win) = self.preferred_window {
            parts.push(format!(
                "window:{}-{}",
                win.start.format("%H:%M"),
                win.end.format("%H:%M")
            ));
        }

        parts.join(" ")
    }
}

/// Parses durations like "30m", "2h", or "1h30m" into total minutes.
fn parse_duration(s: &str) -> Result<u32, ParseError> {
    let s = s.trim().to_lowercase();
    if s.is_empty() {
        return Err(ParseError::InvalidDuration(s));
    }

    let mut total_minutes: u32 = 0;
    let mut num_buf = String::new();

    for ch in s.chars() {
        if ch.is_ascii_digit() {
            num_buf.push(ch);
        } else if ch == 'h' || ch == 'm' {
            let val: u32 = num_buf
                .parse()
                .map_err(|_| ParseError::InvalidDuration(s.clone()))?;
            num_buf.clear();
            let add_mins = if ch == 'h' {
                val.checked_mul(60)
                    .ok_or_else(|| ParseError::InvalidDuration(s.clone()))?
            } else {
                val
            };
            total_minutes = total_minutes
                .checked_add(add_mins)
                .ok_or_else(|| ParseError::InvalidDuration(s.clone()))?;
        } else {
            return Err(ParseError::InvalidDuration(s));
        }
    }

    if !num_buf.is_empty() || total_minutes == 0 || total_minutes > MAX_DURATION_MINUTES {
        return Err(ParseError::InvalidDuration(s));
    }

    Ok(total_minutes)
}

fn parse_bool(s: &str) -> Result<bool, ParseError> {
    match s.to_lowercase().as_str() {
        "yes" | "true" | "1" => Ok(true),
        "no" | "false" | "0" => Ok(false),
        _ => Err(ParseError::InvalidBool(s.to_string())),
    }
}

fn parse_window(s: &str) -> Result<TimeWindow, ParseError> {
    let (start_s, end_s) = s
        .split_once('-')
        .ok_or_else(|| ParseError::InvalidTimeWindow(s.to_string()))?;
    let start = NaiveTime::parse_from_str(start_s, "%H:%M")
        .map_err(|_| ParseError::InvalidTimeWindow(s.to_string()))?;
    let end = NaiveTime::parse_from_str(end_s, "%H:%M")
        .map_err(|_| ParseError::InvalidTimeWindow(s.to_string()))?;
    Ok(TimeWindow { start, end })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_extended_todo_line() {
        let line =
            "(A) Write report +work @office due:2026-12-31 dur:2h30m split:yes window:09:00-17:00";
        let task = Task::parse_todo_line(line, TaskSource::Cli).unwrap();

        assert_eq!(task.priority, Some('A'));
        assert_eq!(task.description, "Write report");
        assert_eq!(task.projects, vec!["work"]);
        assert_eq!(task.contexts, vec!["office"]);
        assert_eq!(
            task.due_date,
            Some(NaiveDate::from_ymd_opt(2026, 12, 31).unwrap())
        );
        assert_eq!(task.duration_minutes, 150);
        assert!(task.is_splittable);
        assert_eq!(
            task.preferred_window,
            Some(TimeWindow {
                start: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
                end: NaiveTime::from_hms_opt(17, 0, 0).unwrap(),
            })
        );
    }

    #[test]
    fn rejects_invalid_duration() {
        let line = "Fix bug dur:abc";
        let err = Task::parse_todo_line(line, TaskSource::Cli).unwrap_err();
        assert!(matches!(err, ParseError::InvalidDuration(_)));
    }

    #[test]
    fn rejects_overflow_and_excessive_duration() {
        let overflow_line = "Fix bug dur:100000000h";
        let err = Task::parse_todo_line(overflow_line, TaskSource::Cli).unwrap_err();
        assert!(matches!(err, ParseError::InvalidDuration(_)));

        let huge_line = "Fix bug dur:1000h";
        let err = Task::parse_todo_line(huge_line, TaskSource::Cli).unwrap_err();
        assert!(matches!(err, ParseError::InvalidDuration(_)));
    }

    #[test]
    fn strips_terminal_control_characters_on_parse() {
        let line = "(A) Review\x1b[31m report\x07 +work\n";
        let task = Task::parse_todo_line(line, TaskSource::Gcal).unwrap();
        assert!(!task.description.chars().any(char::is_control));
        assert!(!task.raw_todo_line.chars().any(char::is_control));
        assert_eq!(task.description, "Review[31m report");
    }
}
