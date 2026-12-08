use crate::config::{write_file_atomic, GoogleCalendarConfig};
use crate::scheduler::{ProtectedBlock, ScheduledSlot};
use crate::task::{sanitize_terminal_text, Task, TaskSource};
use anyhow::{anyhow, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jiff::civil::DateTime;
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{SignedDuration, Timestamp};
use reqwest::header::RETRY_AFTER;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;
use url::Url;
use uuid::Uuid;

const GCAL_API_BASE: &str = "https://www.googleapis.com/calendar/v3";
const OAUTH_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const OAUTH_SCOPE: &str = "https://www.googleapis.com/auth/calendar";
const OAUTH_CALLBACK_TIMEOUT_SECS: u64 = 300;
const OAUTH_READ_TIMEOUT_SECS: u64 = 5;
const MAX_OAUTH_REQUEST_BYTES: usize = 16 * 1024;
const MAX_GCAL_PAGES: usize = 100;
const MAX_HTTP_ATTEMPTS: usize = 3;
const GCAL_CONCURRENCY: usize = 4;

/// Result of pulling Google Calendar events for the planning horizon.
#[derive(Debug, Default, Clone)]
pub struct CalendarSyncState {
    /// External busy events that Sequencer must respect and schedule around.
    pub protected_blocks: Vec<ProtectedBlock>,
    /// Newly discovered tasks written in todo.txt syntax inside Google Calendar.
    pub imported_tasks: Vec<Task>,
    /// Existing Sequencer-owned events mapped by `gcal_event_id`.
    pub owned_events: HashMap<String, OwnedGcalEvent>,
}

#[derive(Debug, Clone)]
pub struct OwnedGcalEvent {
    pub event_id: String,
    pub task_id: Option<String>,
    pub start_time: DateTime,
    pub end_time: DateTime,
}

/// Represents a slot whose time in Google Calendar differs from the local SQLite schedule.
#[derive(Debug, Clone)]
pub struct CalendarConflict {
    pub slot_id: String,
    pub task_description: String,
    pub local_start: DateTime,
    pub local_end: DateTime,
    pub gcal_start: DateTime,
    pub gcal_end: DateTime,
}

/// Detects Sequencer-owned events moved in Google Calendar relative to local `scheduled_slots`.
pub fn detect_gcal_conflicts(
    tasks: &[Task],
    local_slots: &[ScheduledSlot],
    owned_events: &HashMap<String, OwnedGcalEvent>,
) -> Vec<CalendarConflict> {
    let task_map: HashMap<&str, &str> = tasks
        .iter()
        .map(|t| (t.id.as_str(), t.description.as_str()))
        .collect();
    let mut conflicts = Vec::new();

    for slot in local_slots {
        let Some(ref ev_id) = slot.gcal_event_id else {
            continue;
        };
        let Some(ev) = owned_events.get(ev_id) else {
            continue;
        };
        if ev.start_time != slot.start_time || ev.end_time != slot.end_time {
            let desc = task_map
                .get(slot.task_id.as_str())
                .copied()
                .unwrap_or("(unknown task)");
            conflicts.push(CalendarConflict {
                slot_id: slot.id.clone(),
                task_description: desc.to_string(),
                local_start: slot.start_time,
                local_end: slot.end_time,
                gcal_start: ev.start_time,
                gcal_end: ev.end_time,
            });
        }
    }

    conflicts
}

#[derive(Debug, Deserialize)]
struct CredentialsFile {
    installed: Option<OAuthClientSecret>,
    web: Option<OAuthClientSecret>,
}

#[derive(Debug, Deserialize)]
struct OAuthClientSecret {
    client_id: String,
    client_secret: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    refresh_token: Option<String>,
    expires_at_utc: Timestamp,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: i64,
    refresh_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarListResponse {
    #[serde(default)]
    items: Vec<CalendarListEntry>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CalendarListEntry {
    id: String,
    #[serde(default)]
    primary: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventsListResponse {
    #[serde(default)]
    items: Vec<GcalEvent>,
    #[serde(default)]
    next_page_token: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcalExtendedProperties {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    private: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcalEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start: Option<GcalDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end: Option<GcalDateTime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    extended_properties: Option<GcalExtendedProperties>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GcalDateTime {
    #[serde(skip_serializing_if = "Option::is_none")]
    date_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date: Option<String>,
}

pub struct GoogleCalendarClient {
    config: GoogleCalendarConfig,
    http: Client,
    api_base: String,
    token_url: String,
    cached_token: Mutex<Option<StoredToken>>,
}

impl GoogleCalendarClient {
    pub fn new(config: GoogleCalendarConfig) -> Self {
        Self::with_endpoints(config, GCAL_API_BASE, OAUTH_TOKEN_URL)
    }

    pub(crate) fn with_endpoints(
        config: GoogleCalendarConfig,
        api_base: &str,
        token_url: &str,
    ) -> Self {
        let http = Client::builder()
            .connect_timeout(StdDuration::from_secs(10))
            .timeout(StdDuration::from_secs(30))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            config,
            http,
            api_base: api_base.trim_end_matches('/').to_string(),
            token_url: token_url.to_string(),
            cached_token: Mutex::new(None),
        }
    }

    fn load_client_secret(&self) -> Result<OAuthClientSecret> {
        let content = fs::read_to_string(&self.config.credentials_path).with_context(|| {
            format!(
                "Could not read Google OAuth credentials at '{}'. Download Desktop App OAuth JSON from Google Cloud Console.",
                self.config.credentials_path
            )
        })?;
        let parsed: CredentialsFile = serde_json::from_str(&content)
            .context("Failed to parse Google OAuth credentials JSON")?;
        if let Some(installed) = parsed.installed {
            return Ok(installed);
        }
        if parsed.web.is_some() {
            anyhow::bail!(
                "Google OAuth credentials in '{}' are for a 'web' application; Desktop App ('installed') credentials are required for loopback OAuth.",
                self.config.credentials_path
            );
        }
        anyhow::bail!("Credentials JSON must contain an 'installed' Desktop App object")
    }

    /// Runs an interactive OAuth2 loopback flow (with CSRF state & PKCE) and caches `token.json` with 0600 permissions.
    pub async fn authenticate_interactive(&self) -> Result<()> {
        let secret = self.load_client_secret()?;
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("Failed to bind local OAuth callback listener")?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://127.0.0.1:{}", port);

        let oauth_state = generate_random_token();
        let code_verifier = generate_random_token();
        let code_challenge = pkce_s256_challenge(&code_verifier);

        let mut auth_url = Url::parse(OAUTH_AUTH_URL)?;
        auth_url
            .query_pairs_mut()
            .append_pair("client_id", &secret.client_id)
            .append_pair("redirect_uri", &redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", OAUTH_SCOPE)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("state", &oauth_state)
            .append_pair("code_challenge", &code_challenge)
            .append_pair("code_challenge_method", "S256");

        println!("\n=== Google Calendar Authorization ===");
        println!("Open this URL in your browser to authorize Sequencer:\n");
        println!("  {}\n", auth_url);
        println!("Waiting for OAuth callback on {} ...", redirect_uri);

        let code = receive_oauth_callback(&listener, &oauth_state).await?;

        self.exchange_code_and_store_token(&secret, &code, &redirect_uri, &code_verifier)
            .await?;
        println!("Saved OAuth token to '{}'.", self.config.token_path);
        Ok(())
    }

    async fn exchange_code_and_store_token(
        &self,
        secret: &OAuthClientSecret,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
    ) -> Result<()> {
        let token_res = send_with_retry(false, || {
            self.http.post(&self.token_url).form(&[
                ("code", code),
                ("client_id", secret.client_id.as_str()),
                ("client_secret", secret.client_secret.as_str()),
                ("redirect_uri", redirect_uri),
                ("code_verifier", code_verifier),
                ("grant_type", "authorization_code"),
            ])
        })
        .await?
        .error_for_status()?
        .json::<TokenResponse>()
        .await?;

        let stored = StoredToken {
            access_token: token_res.access_token,
            refresh_token: token_res.refresh_token,
            expires_at_utc: Timestamp::now() + SignedDuration::from_secs(token_res.expires_in - 60),
        };

        let serialized = serde_json::to_vec_pretty(&stored)?;
        write_file_atomic(Path::new(&self.config.token_path), &serialized, true)?;
        *self.cached_token.lock().await = Some(stored);
        Ok(())
    }

    /// Returns a valid Bearer access token (from in-memory cache or disk), refreshing automatically if expired.
    async fn valid_access_token(&self) -> Result<String> {
        let mut cache_guard = self.cached_token.lock().await;
        let mut token = match cache_guard.as_ref() {
            Some(cached) => cached.clone(),
            None => {
                if !Path::new(&self.config.token_path).exists() {
                    anyhow::bail!(
                        "No OAuth token found at '{}'. Run `sequencer auth` first.",
                        self.config.token_path
                    );
                }
                let content = fs::read_to_string(&self.config.token_path)?;
                let loaded: StoredToken = serde_json::from_str(&content)?;
                *cache_guard = Some(loaded.clone());
                loaded
            }
        };

        if Timestamp::now() < token.expires_at_utc {
            return Ok(token.access_token);
        }

        let refresh_token = token.refresh_token.clone().ok_or_else(|| {
            anyhow!("Token expired and no refresh_token is stored. Re-run `sequencer auth`.")
        })?;
        let secret = self.load_client_secret()?;

        let refreshed = send_with_retry(false, || {
            self.http.post(&self.token_url).form(&[
                ("client_id", secret.client_id.as_str()),
                ("client_secret", secret.client_secret.as_str()),
                ("refresh_token", refresh_token.as_str()),
                ("grant_type", "refresh_token"),
            ])
        })
        .await?
        .error_for_status()?
        .json::<TokenResponse>()
        .await?;

        token.access_token = refreshed.access_token;
        token.expires_at_utc =
            Timestamp::now() + SignedDuration::from_secs(refreshed.expires_in - 60);
        if refreshed.refresh_token.is_some() {
            token.refresh_token = refreshed.refresh_token;
        }

        let serialized = serde_json::to_vec_pretty(&token)?;
        write_file_atomic(Path::new(&self.config.token_path), &serialized, true)?;
        *cache_guard = Some(token.clone());
        Ok(token.access_token)
    }

    /// Pulls events over the next `horizon_days` across configured (or all) calendars.
    pub async fn pull_calendar_state(&self, horizon_days: i64) -> Result<CalendarSyncState> {
        let access_token = self.valid_access_token().await?;

        let calendars: Vec<(String, bool)> = if self.config.read_calendar_ids.is_empty() {
            self.list_all_calendars(&access_token)
                .await?
                .into_iter()
                .map(|c| {
                    let is_target = c.id == self.config.target_calendar_id
                        || (self.config.target_calendar_id == "primary"
                            && c.primary.unwrap_or(false));
                    (c.id, is_target)
                })
                .collect()
        } else {
            self.config
                .read_calendar_ids
                .iter()
                .map(|id| (id.clone(), id == &self.config.target_calendar_id))
                .collect()
        };

        let now_utc = Timestamp::now();
        let time_min = now_utc.to_string();
        let time_max = (now_utc + SignedDuration::from_hours(horizon_days * 24)).to_string();

        let mut state = CalendarSyncState::default();

        if calendars.len() <= 1 {
            for (cal_id, is_target_calendar) in calendars {
                let items = fetch_calendar_events(
                    &self.http,
                    &self.api_base,
                    &access_token,
                    &cal_id,
                    &time_min,
                    &time_max,
                )
                .await?;
                for ev in items {
                    classify_event(&self.config, is_target_calendar, ev, &mut state);
                }
            }
        } else {
            let sem = Arc::new(Semaphore::new(GCAL_CONCURRENCY));
            let mut set = JoinSet::new();
            for (cal_id, is_target_calendar) in calendars {
                let sem = sem.clone();
                let http = self.http.clone();
                let api_base = self.api_base.clone();
                let access_token = access_token.clone();
                let time_min = time_min.clone();
                let time_max = time_max.clone();
                set.spawn(async move {
                    let _permit = sem.acquire_owned().await?;
                    let items = fetch_calendar_events(
                        &http,
                        &api_base,
                        &access_token,
                        &cal_id,
                        &time_min,
                        &time_max,
                    )
                    .await?;
                    Ok::<_, anyhow::Error>((is_target_calendar, items))
                });
            }

            while let Some(joined) = set.join_next().await {
                let (is_target_calendar, items) = joined??;
                for ev in items {
                    classify_event(&self.config, is_target_calendar, ev, &mut state);
                }
            }
        }

        Ok(state)
    }

    /// Reconciles scheduled slots against `target_calendar_id`, reusing unchanged events,
    /// creating missing ones concurrently before deleting stale ones, and rolling back newly created events on failure.
    pub async fn push_schedule(
        &self,
        tasks: &[Task],
        slots: &[ScheduledSlot],
        existing_owned: &HashMap<String, OwnedGcalEvent>,
    ) -> Result<Vec<ScheduledSlot>> {
        let access_token = self.valid_access_token().await?;
        let encoded_cal = encode_path_segment(&self.config.target_calendar_id);
        let create_url = format!("{}/calendars/{}/events", self.api_base, encoded_cal);

        let task_map: HashMap<&str, &Task> = tasks.iter().map(|t| (t.id.as_str(), t)).collect();
        let mut remaining_owned: HashMap<&str, &OwnedGcalEvent> = existing_owned
            .iter()
            .map(|(id, ev)| (id.as_str(), ev))
            .collect();

        let mut updated_slots = slots.to_vec();
        let mut to_create: Vec<(usize, GcalEvent)> = Vec::new();

        for (idx, slot) in slots.iter().enumerate() {
            // Reuse matching existing owned event to avoid unnecessary churn and partial-sync gaps.
            if let Some(matched_id) = remaining_owned
                .values()
                .find(|ev| {
                    ev.task_id.as_deref() == Some(slot.task_id.as_str())
                        && ev.start_time == slot.start_time
                        && ev.end_time == slot.end_time
                })
                .map(|ev| ev.event_id.clone())
            {
                remaining_owned.remove(matched_id.as_str());
                updated_slots[idx].gcal_event_id = Some(matched_id);
            } else {
                let body = build_gcal_event_body(
                    &self.config,
                    slot,
                    task_map.get(slot.task_id.as_str()).copied(),
                );
                to_create.push((idx, body));
            }
        }

        let mut newly_created_ids: Vec<String> = Vec::with_capacity(to_create.len());
        let mut first_err: Option<anyhow::Error> = None;

        if to_create.len() <= 1 {
            for (idx, body) in to_create {
                match create_gcal_event(&self.http, &create_url, &access_token, &body).await {
                    Ok(ev) => {
                        if let Some(ref id) = ev.id {
                            newly_created_ids.push(id.clone());
                        }
                        updated_slots[idx].gcal_event_id = ev.id;
                    }
                    Err(err) => {
                        first_err = Some(err);
                        break;
                    }
                }
            }
        } else {
            let sem = Arc::new(Semaphore::new(GCAL_CONCURRENCY));
            let mut set = JoinSet::new();
            for (idx, body) in to_create {
                let sem = sem.clone();
                let http = self.http.clone();
                let create_url = create_url.clone();
                let access_token = access_token.clone();
                set.spawn(async move {
                    let _permit = sem.acquire_owned().await?;
                    let ev = create_gcal_event(&http, &create_url, &access_token, &body).await?;
                    Ok::<_, anyhow::Error>((idx, ev))
                });
            }

            while let Some(joined) = set.join_next().await {
                match joined {
                    Ok(Ok((idx, ev))) => {
                        if let Some(ref id) = ev.id {
                            newly_created_ids.push(id.clone());
                        }
                        updated_slots[idx].gcal_event_id = ev.id;
                    }
                    Ok(Err(err)) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                    Err(join_err) => {
                        if first_err.is_none() {
                            first_err = Some(join_err.into());
                        }
                    }
                }
            }
        }

        if let Some(err) = first_err {
            for new_id in &newly_created_ids {
                let _ = delete_gcal_event(
                    &self.http,
                    &self.api_base,
                    &encoded_cal,
                    new_id,
                    &access_token,
                )
                .await;
            }
            return Err(err).context("Failed to create scheduled event in Google Calendar");
        }

        if remaining_owned.len() <= 1 {
            for stale_event_id in remaining_owned.keys() {
                delete_gcal_event(
                    &self.http,
                    &self.api_base,
                    &encoded_cal,
                    stale_event_id,
                    &access_token,
                )
                .await?;
            }
        } else {
            let sem = Arc::new(Semaphore::new(GCAL_CONCURRENCY));
            let mut set = JoinSet::new();
            for stale_event_id in remaining_owned.keys() {
                let sem = sem.clone();
                let http = self.http.clone();
                let api_base = self.api_base.clone();
                let encoded_cal = encoded_cal.clone();
                let event_id = (*stale_event_id).to_string();
                let access_token = access_token.clone();
                set.spawn(async move {
                    let _permit = sem.acquire_owned().await?;
                    delete_gcal_event(&http, &api_base, &encoded_cal, &event_id, &access_token)
                        .await
                });
            }
            while let Some(joined) = set.join_next().await {
                joined??;
            }
        }

        Ok(updated_slots)
    }

    async fn list_all_calendars(&self, access_token: &str) -> Result<Vec<CalendarListEntry>> {
        let url = format!("{}/users/me/calendarList", self.api_base);
        let mut all_entries = Vec::new();
        let mut page_token: Option<String> = None;

        for _page in 0..MAX_GCAL_PAGES {
            let res = send_with_retry(true, || {
                let mut req = self.http.get(&url).bearer_auth(access_token);
                if let Some(ref token) = page_token {
                    req = req.query(&[("pageToken", token.as_str())]);
                }
                req
            })
            .await?
            .error_for_status()?
            .json::<CalendarListResponse>()
            .await?;

            all_entries.extend(res.items);
            page_token = res.next_page_token.filter(|t| !t.is_empty());
            if page_token.is_none() {
                break;
            }
        }

        Ok(all_entries)
    }
}

async fn fetch_calendar_events(
    http: &Client,
    api_base: &str,
    access_token: &str,
    cal_id: &str,
    time_min: &str,
    time_max: &str,
) -> Result<Vec<GcalEvent>> {
    let encoded_cal = encode_path_segment(cal_id);
    let url = format!("{}/calendars/{}/events", api_base, encoded_cal);
    let mut items = Vec::new();
    let mut page_token: Option<String> = None;

    for _page in 0..MAX_GCAL_PAGES {
        let res = send_with_retry(true, || {
            let mut req = http.get(&url).bearer_auth(access_token).query(&[
                ("timeMin", time_min),
                ("timeMax", time_max),
                ("singleEvents", "true"),
                ("orderBy", "startTime"),
            ]);
            if let Some(ref token) = page_token {
                req = req.query(&[("pageToken", token.as_str())]);
            }
            req
        })
        .await?
        .error_for_status()?
        .json::<EventsListResponse>()
        .await?;

        items.extend(res.items);
        page_token = res.next_page_token.filter(|t| !t.is_empty());
        if page_token.is_none() {
            break;
        }
    }

    Ok(items)
}

async fn create_gcal_event(
    http: &Client,
    create_url: &str,
    access_token: &str,
    body: &GcalEvent,
) -> Result<GcalEvent> {
    let resp = send_with_retry(false, || {
        http.post(create_url).bearer_auth(access_token).json(body)
    })
    .await?
    .error_for_status()?;
    Ok(resp.json::<GcalEvent>().await?)
}

async fn delete_gcal_event(
    http: &Client,
    api_base: &str,
    encoded_cal: &str,
    event_id: &str,
    access_token: &str,
) -> Result<()> {
    let encoded_event = encode_path_segment(event_id);
    let del_url = format!(
        "{}/calendars/{}/events/{}",
        api_base, encoded_cal, encoded_event
    );
    let resp = send_with_retry(true, || http.delete(&del_url).bearer_auth(access_token))
        .await
        .with_context(|| format!("Failed to delete owned GCal event '{}'", event_id))?;

    let status = resp.status();
    if !status.is_success() && status != StatusCode::NOT_FOUND && status != StatusCode::GONE {
        resp.error_for_status()?;
    }
    Ok(())
}

fn build_gcal_event_body(
    config: &GoogleCalendarConfig,
    slot: &ScheduledSlot,
    task: Option<&Task>,
) -> GcalEvent {
    let summary = task
        .map(|t| {
            let prio = t.priority.map(|p| format!("({}) ", p)).unwrap_or_default();
            format!("{}{}", prio, t.description)
        })
        .unwrap_or_else(|| "Sequencer Task".to_string());

    let todo_line = task.map(|t| t.to_todo_line()).unwrap_or_default();
    let description = format!(
        "{}\n{}\ntask_id:{}",
        todo_line, config.ownership_marker, slot.task_id
    );

    let mut private_props = HashMap::new();
    private_props.insert("sequencer_owned".to_string(), "true".to_string());
    private_props.insert("sequencer_task_id".to_string(), slot.task_id.clone());

    GcalEvent {
        id: None,
        status: None,
        summary: Some(summary),
        description: Some(description),
        start: Some(GcalDateTime {
            date_time: Some(local_naive_to_rfc3339(slot.start_time)),
            date: None,
        }),
        end: Some(GcalDateTime {
            date_time: Some(local_naive_to_rfc3339(slot.end_time)),
            date: None,
        }),
        extended_properties: Some(GcalExtendedProperties {
            private: private_props,
        }),
    }
}

async fn send_with_retry<F>(idempotent: bool, mut make_req: F) -> Result<Response>
where
    F: FnMut() -> RequestBuilder,
{
    let mut backoff_ms = 250u64;
    for attempt in 0..MAX_HTTP_ATTEMPTS {
        let is_last = attempt + 1 >= MAX_HTTP_ATTEMPTS;
        match make_req().send().await {
            Ok(resp) => {
                let status = resp.status();
                let should_retry_status = status == StatusCode::TOO_MANY_REQUESTS
                    || (idempotent && status.is_server_error())
                    || (!idempotent && status == StatusCode::SERVICE_UNAVAILABLE);

                if !should_retry_status || is_last {
                    return Ok(resp);
                }

                let wait_secs = resp
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.trim().parse::<u64>().ok())
                    .map(|secs| StdDuration::from_secs(secs.min(10)));
                tokio::time::sleep(
                    wait_secs.unwrap_or_else(|| StdDuration::from_millis(backoff_ms)),
                )
                .await;
            }
            Err(err) => {
                if !idempotent || is_last {
                    return Err(err.into());
                }
                tokio::time::sleep(StdDuration::from_millis(backoff_ms)).await;
            }
        }
        backoff_ms = (backoff_ms * 2).min(4_000);
    }
    unreachable!("MAX_HTTP_ATTEMPTS is always >= 1")
}

fn encode_path_segment(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn generate_random_token() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    URL_SAFE_NO_PAD.encode(bytes)
}

fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn receive_oauth_callback(listener: &TcpListener, expected_state: &str) -> Result<String> {
    let deadline =
        tokio::time::Instant::now() + StdDuration::from_secs(OAUTH_CALLBACK_TIMEOUT_SECS);

    loop {
        let (mut socket, _) = tokio::time::timeout_at(deadline, listener.accept())
            .await
            .context("Timed out waiting for OAuth callback")??;

        let mut buf = Vec::with_capacity(2048);
        let mut chunk = [0u8; 1024];
        let read_res =
            tokio::time::timeout(StdDuration::from_secs(OAUTH_READ_TIMEOUT_SECS), async {
                loop {
                    let n = socket.read(&mut chunk).await?;
                    if n == 0 {
                        break;
                    }
                    let take = n.min(MAX_OAUTH_REQUEST_BYTES.saturating_sub(buf.len()));
                    buf.extend_from_slice(&chunk[..take]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n")
                        || buf.len() >= MAX_OAUTH_REQUEST_BYTES
                    {
                        break;
                    }
                }
                Ok::<(), std::io::Error>(())
            })
            .await;

        if read_res.is_err() || matches!(read_res, Ok(Err(_))) {
            continue;
        }

        let request = String::from_utf8_lossy(&buf);
        let Some(req_path) = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
        else {
            continue;
        };

        if !req_path.starts_with('/') {
            continue;
        }

        let Ok(parsed_cb) = Url::parse(&format!("http://127.0.0.1{}", req_path)) else {
            continue;
        };

        if parsed_cb.path() != "/" {
            let not_found =
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(not_found.as_bytes()).await;
            continue;
        }

        let mut code: Option<String> = None;
        let mut state: Option<String> = None;
        let mut oauth_error: Option<String> = None;

        for (k, v) in parsed_cb.query_pairs() {
            match k.as_ref() {
                "code" => code = Some(v.into_owned()),
                "state" => state = Some(v.into_owned()),
                "error" => oauth_error = Some(v.into_owned()),
                _ => {}
            }
        }

        if let Some(err) = oauth_error {
            let body =
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
                <html><body><h2>Authorization denied or failed.</h2>\
                <p>You can close this tab and return to your terminal.</p></body></html>";
            let _ = socket.write_all(body.as_bytes()).await;
            anyhow::bail!(
                "OAuth authorization failed: {}",
                sanitize_terminal_text(&err)
            );
        }

        let Some(received_state) = state else {
            let body =
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
                <html><body><h2>Missing OAuth state parameter.</h2></body></html>";
            let _ = socket.write_all(body.as_bytes()).await;
            anyhow::bail!("OAuth callback missing state parameter");
        };

        if !constant_time_eq(received_state.as_bytes(), expected_state.as_bytes()) {
            let body =
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
                <html><body><h2>Invalid OAuth state parameter.</h2></body></html>";
            let _ = socket.write_all(body.as_bytes()).await;
            anyhow::bail!("OAuth state mismatch (possible CSRF attempt)");
        }

        let Some(auth_code) = code else {
            let body =
                "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
                <html><body><h2>Authorization code missing from callback.</h2></body></html>";
            let _ = socket.write_all(body.as_bytes()).await;
            anyhow::bail!("Authorization code missing from OAuth callback");
        };

        let response = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n\
            <html><body><h2>Sequencer authorized!</h2>\
            <p>You can close this tab and return to your terminal.</p></body></html>";
        let _ = socket.write_all(response.as_bytes()).await;
        return Ok(auth_code);
    }
}

fn classify_event(
    config: &GoogleCalendarConfig,
    is_target_calendar: bool,
    ev: GcalEvent,
    state: &mut CalendarSyncState,
) {
    if ev.status.as_deref() == Some("cancelled") {
        return;
    }

    let Some((start_naive, end_naive, elapsed_minutes)) = parse_event_times(&ev) else {
        return;
    };

    let desc = ev.description.clone().unwrap_or_default();
    let summary = ev
        .summary
        .clone()
        .unwrap_or_else(|| "(No title)".to_string());

    let private_props = ev.extended_properties.as_ref().map(|ep| &ep.private);
    let is_owned_by_prop = is_target_calendar
        && private_props
            .and_then(|p| p.get("sequencer_owned"))
            .map(String::as_str)
            == Some("true");

    if is_owned_by_prop {
        if let Some(event_id) = ev.id {
            let task_id = private_props
                .and_then(|p| p.get("sequencer_task_id"))
                .cloned()
                .or_else(|| extract_task_id(&desc));
            state.owned_events.insert(
                event_id.clone(),
                OwnedGcalEvent {
                    event_id,
                    task_id,
                    start_time: start_naive,
                    end_time: end_naive,
                },
            );
        }
        return;
    }

    if config.import_calendar_tasks && is_target_calendar && looks_like_todo_txt(&summary, &desc) {
        let candidate_line = if looks_like_todo_txt_line(&desc) {
            desc.lines().next().unwrap_or(&summary).trim().to_string()
        } else {
            summary.clone()
        };

        if let Ok(mut task) = Task::parse_todo_line(&candidate_line, TaskSource::Gcal) {
            if !candidate_line.contains("dur:") {
                let mins = elapsed_minutes.clamp(15, 30 * 24 * 60) as u32;
                task.duration_minutes = mins;
            }
            state.imported_tasks.push(task);
            return;
        }
    }

    state.protected_blocks.push(ProtectedBlock {
        title: sanitize_terminal_text(&summary),
        start_time: start_naive,
        end_time: end_naive,
    });
}

fn parse_event_times(ev: &GcalEvent) -> Option<(DateTime, DateTime, i64)> {
    let start_str = ev.start.as_ref()?.date_time.as_deref()?;
    let end_str = ev.end.as_ref()?.date_time.as_deref()?;

    let start_ts: Timestamp = start_str.parse().ok()?;
    let end_ts: Timestamp = end_str.parse().ok()?;
    let elapsed_minutes = start_ts.duration_until(end_ts).as_mins();

    let tz = TimeZone::system();
    let start_dt = start_ts.to_zoned_datetime(tz.clone()).datetime();
    let end_dt = end_ts.to_zoned_datetime(tz).datetime();

    Some((start_dt, end_dt, elapsed_minutes))
}

fn local_naive_to_rfc3339(dt: DateTime) -> String {
    let tz = TimeZone::system();
    for step in 0..=36 {
        let candidate = dt + SignedDuration::from_mins(step * 5);
        if !matches!(
            tz.to_ambiguous_timestamp(candidate).offset(),
            AmbiguousOffset::Gap { .. }
        ) {
            if let Ok(zdt) = tz.to_ambiguous_zoned_datetime(candidate).compatible() {
                return zdt.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string();
            }
        }
    }
    tz.to_ambiguous_zoned_datetime(dt)
        .compatible()
        .map(|zdt| zdt.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string())
        .unwrap_or_else(|_| Timestamp::now().to_string())
}

fn extract_task_id(desc: &str) -> Option<String> {
    desc.lines()
        .find_map(|l| l.trim().strip_prefix("task_id:"))
        .map(|s| s.trim().to_string())
}

fn looks_like_todo_txt(summary: &str, desc: &str) -> bool {
    looks_like_todo_txt_line(summary) || looks_like_todo_txt_line(desc)
}

fn looks_like_todo_txt_line(text: &str) -> bool {
    let first = text.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return false;
    }
    let has_priority = first.starts_with('(')
        && first.len() >= 4
        && first.as_bytes()[2] == b')'
        && first.as_bytes()[1].is_ascii_uppercase();
    let has_tags = first.split_whitespace().any(|tok| {
        tok.starts_with("dur:")
            || tok.starts_with("due:")
            || tok.starts_with("split:")
            || tok.starts_with("window:")
            || (tok.starts_with('+') && tok.len() > 1)
            || (tok.starts_with('@') && tok.len() > 1)
    });
    has_priority || has_tags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_gcal_config(import_tasks: bool) -> GoogleCalendarConfig {
        GoogleCalendarConfig {
            enabled: true,
            target_calendar_id: "primary".to_string(),
            read_calendar_ids: vec!["primary".to_string()],
            credentials_path: "credentials.json".to_string(),
            token_path: "token.json".to_string(),
            ownership_marker: "[sequencer]".to_string(),
            import_calendar_tasks: import_tasks,
        }
    }

    fn make_event(
        id: &str,
        summary: &str,
        description: &str,
        private_props: Option<HashMap<String, String>>,
    ) -> GcalEvent {
        GcalEvent {
            id: Some(id.to_string()),
            status: Some("confirmed".to_string()),
            summary: Some(summary.to_string()),
            description: Some(description.to_string()),
            start: Some(GcalDateTime {
                date_time: Some("2026-12-08T10:00:00Z".to_string()),
                date: None,
            }),
            end: Some(GcalDateTime {
                date_time: Some("2026-12-08T11:00:00Z".to_string()),
                date: None,
            }),
            extended_properties: private_props.map(|p| GcalExtendedProperties { private: p }),
        }
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = pkce_s256_challenge(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn rejects_spoofed_marker_without_private_extended_property() {
        let cfg = sample_gcal_config(false);
        let mut state = CalendarSyncState::default();
        let ev = make_event(
            "ext_invite_1",
            "Phishing Invite\x1b[31m @zoom",
            "Join call\n[sequencer]\ntask_id:fake",
            None,
        );

        classify_event(&cfg, true, ev, &mut state);

        assert!(state.owned_events.is_empty());
        assert!(state.imported_tasks.is_empty());
        assert_eq!(state.protected_blocks.len(), 1);
        assert_eq!(state.protected_blocks[0].title, "Phishing Invite[31m @zoom");
    }

    #[test]
    fn ignores_owned_property_on_non_target_calendar() {
        let cfg = sample_gcal_config(true);
        let mut state = CalendarSyncState::default();
        let mut props = HashMap::new();
        props.insert("sequencer_owned".to_string(), "true".to_string());
        let ev = make_event("shared_1", "(A) Shared event @work", "", Some(props));

        classify_event(&cfg, false, ev, &mut state);

        assert!(state.owned_events.is_empty());
        assert!(state.imported_tasks.is_empty());
        assert_eq!(state.protected_blocks.len(), 1);
    }

    #[test]
    fn accepts_owned_event_only_on_target_calendar_with_private_prop() {
        let cfg = sample_gcal_config(false);
        let mut state = CalendarSyncState::default();
        let mut props = HashMap::new();
        props.insert("sequencer_owned".to_string(), "true".to_string());
        props.insert("sequencer_task_id".to_string(), "task-123".to_string());
        let ev = make_event("owned_1", "(A) My task", "[sequencer]", Some(props));

        classify_event(&cfg, true, ev, &mut state);

        assert_eq!(state.owned_events.len(), 1);
        assert_eq!(
            state.owned_events["owned_1"].task_id.as_deref(),
            Some("task-123")
        );
        assert!(state.protected_blocks.is_empty());
    }

    #[test]
    fn rejects_web_only_oauth_credentials() {
        let dir = std::env::temp_dir().join(format!("seq_cred_{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let cred_path = dir.join("credentials.json");
        fs::write(
            &cred_path,
            r#"{"web":{"client_id":"cid","client_secret":"csec"}}"#,
        )
        .unwrap();

        let mut cfg = sample_gcal_config(false);
        cfg.credentials_path = cred_path.to_string_lossy().into_owned();
        let client = GoogleCalendarClient::new(cfg);

        let err = client.load_client_secret().unwrap_err();
        assert!(err.to_string().contains("Desktop App"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pull_paginates_and_retries_429() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            for step in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");

                let (status, headers, body) = match step {
                    0 => ("429 Too Many Requests", "Retry-After: 0\r\n", String::new()),
                    1 => {
                        assert!(!first_line.contains("pageToken=p2"));
                        (
                            "200 OK",
                            "Content-Type: application/json\r\n",
                            r#"{"items":[{"id":"m1","status":"confirmed","summary":"Meeting 1","start":{"dateTime":"2026-12-08T10:00:00Z"},"end":{"dateTime":"2026-12-08T11:00:00Z"}}],"nextPageToken":"p2"}"#.to_string(),
                        )
                    }
                    _ => {
                        assert!(first_line.contains("pageToken=p2"));
                        (
                            "200 OK",
                            "Content-Type: application/json\r\n",
                            r#"{"items":[{"id":"m2","status":"confirmed","summary":"Meeting 2","start":{"dateTime":"2026-12-08T12:00:00Z"},"end":{"dateTime":"2026-12-08T13:00:00Z"}}]}"#.to_string(),
                        )
                    }
                };

                let resp = format!(
                    "HTTP/1.1 {}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    headers,
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let dir = std::env::temp_dir().join(format!("seq_pull_{}", Uuid::new_v4()));
        let token_path = dir.join("token.json");
        let stored = StoredToken {
            access_token: "test-access".to_string(),
            refresh_token: None,
            expires_at_utc: Timestamp::now() + SignedDuration::from_hours(1),
        };
        write_file_atomic(&token_path, &serde_json::to_vec(&stored).unwrap(), true).unwrap();

        let mut cfg = sample_gcal_config(false);
        cfg.token_path = token_path.to_string_lossy().into_owned();
        let base_url = format!("http://{}", addr);
        let client = GoogleCalendarClient::with_endpoints(cfg, &base_url, &base_url);

        let state = client.pull_calendar_state(7).await.unwrap();
        server.await.unwrap();

        assert_eq!(state.protected_blocks.len(), 2);
        assert_eq!(state.protected_blocks[0].title, "Meeting 1");
        assert_eq!(state.protected_blocks[1].title, "Meeting 2");

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn push_reconciles_reusing_unchanged_and_deleting_stale() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut ops = Vec::new();
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("").to_string();
                ops.push(first_line.clone());

                let (status, body) = if first_line.starts_with("POST ") {
                    (
                        "200 OK",
                        r#"{"id":"new_ev_2","status":"confirmed"}"#.to_string(),
                    )
                } else if first_line.starts_with("DELETE ") {
                    ("204 No Content", String::new())
                } else {
                    ("400 Bad Request", String::new())
                };
                let resp = format!(
                    "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            ops
        });

        let dir = std::env::temp_dir().join(format!("seq_push_{}", Uuid::new_v4()));
        let token_path = dir.join("token.json");
        let stored = StoredToken {
            access_token: "test-access".to_string(),
            refresh_token: None,
            expires_at_utc: Timestamp::now() + SignedDuration::from_hours(1),
        };
        write_file_atomic(&token_path, &serde_json::to_vec(&stored).unwrap(), true).unwrap();

        let mut cfg = sample_gcal_config(false);
        cfg.token_path = token_path.to_string_lossy().into_owned();
        let base_url = format!("http://{}", addr);
        let client = GoogleCalendarClient::with_endpoints(cfg, &base_url, &base_url);

        let t1 = Task::parse_todo_line("(A) Keep me dur:1h", TaskSource::Cli).unwrap();
        let t2 = Task::parse_todo_line("(B) Create me dur:1h", TaskSource::Cli).unwrap();
        let s1_start = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T09:00:00").unwrap();
        let s1_end = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T10:00:00").unwrap();
        let s2_start = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T10:00:00").unwrap();
        let s2_end = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T11:00:00").unwrap();

        let mut existing_owned = HashMap::new();
        existing_owned.insert(
            "keep_ev_1".to_string(),
            OwnedGcalEvent {
                event_id: "keep_ev_1".to_string(),
                task_id: Some(t1.id.clone()),
                start_time: s1_start,
                end_time: s1_end,
            },
        );
        existing_owned.insert(
            "stale_ev_99".to_string(),
            OwnedGcalEvent {
                event_id: "stale_ev_99".to_string(),
                task_id: Some("old-task".to_string()),
                start_time: s2_start,
                end_time: s2_end,
            },
        );

        let desired = vec![
            ScheduledSlot {
                id: "slot-1".to_string(),
                task_id: t1.id.clone(),
                start_time: s1_start,
                end_time: s1_end,
                chunk_index: 0,
                gcal_event_id: None,
                has_soft_warning: false,
                warning_reason: None,
            },
            ScheduledSlot {
                id: "slot-2".to_string(),
                task_id: t2.id.clone(),
                start_time: s2_start,
                end_time: s2_end,
                chunk_index: 0,
                gcal_event_id: None,
                has_soft_warning: false,
                warning_reason: None,
            },
        ];

        let updated = client
            .push_schedule(&[t1, t2], &desired, &existing_owned)
            .await
            .unwrap();
        let ops = server.await.unwrap();

        assert_eq!(updated[0].gcal_event_id.as_deref(), Some("keep_ev_1"));
        assert_eq!(updated[1].gcal_event_id.as_deref(), Some("new_ev_2"));
        assert!(ops[0].starts_with("POST /calendars/primary/events "));
        assert!(ops[1].starts_with("DELETE /calendars/primary/events/stale_ev_99 "));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn oauth_callback_ignores_favicon_and_validates_state() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();

        let client_task = tokio::spawn(async move {
            use tokio::net::TcpStream;

            // 1. Browser favicon probe should be ignored (404) without aborting callback
            let mut s1 = TcpStream::connect(addr).await.unwrap();
            s1.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let mut r1 = [0u8; 256];
            let n1 = s1.read(&mut r1).await.unwrap();
            assert!(String::from_utf8_lossy(&r1[..n1]).contains("404 Not Found"));

            // 2. Valid OAuth callback with matching state
            let mut s2 = TcpStream::connect(addr).await.unwrap();
            s2.write_all(
                b"GET /?code=auth_code_xyz&state=expected_nonce HTTP/1.1\r\nHost: localhost\r\n\r\n",
            )
            .await
            .unwrap();
            let mut r2 = [0u8; 512];
            let n2 = s2.read(&mut r2).await.unwrap();
            assert!(String::from_utf8_lossy(&r2[..n2]).contains("200 OK"));
        });

        let code = receive_oauth_callback(&listener, "expected_nonce")
            .await
            .unwrap();
        client_task.await.unwrap();
        assert_eq!(code, "auth_code_xyz");
    }

    #[test]
    fn detects_gcal_moved_owned_events() {
        let task = Task::parse_todo_line("(A) Write spec dur:1h", TaskSource::Cli).unwrap();
        let local_start = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T09:00:00").unwrap();
        let local_end = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T10:00:00").unwrap();
        let gcal_start = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T14:00:00").unwrap();
        let gcal_end = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T15:00:00").unwrap();

        let slot = ScheduledSlot {
            id: "slot-1".to_string(),
            task_id: task.id.clone(),
            start_time: local_start,
            end_time: local_end,
            chunk_index: 0,
            gcal_event_id: Some("ev-1".to_string()),
            has_soft_warning: false,
            warning_reason: None,
        };

        let mut owned = HashMap::new();
        owned.insert(
            "ev-1".to_string(),
            OwnedGcalEvent {
                event_id: "ev-1".to_string(),
                task_id: Some(task.id.clone()),
                start_time: gcal_start,
                end_time: gcal_end,
            },
        );

        let conflicts = detect_gcal_conflicts(&[task], &[slot], &owned);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].slot_id, "slot-1");
        assert_eq!(conflicts[0].gcal_start, gcal_start);
        assert_eq!(conflicts[0].gcal_end, gcal_end);
    }
}
