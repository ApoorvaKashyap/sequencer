use crate::scheduler::ScheduledSlot;
use crate::task::{Task, TaskSource, TimeWindow};
use anyhow::{Context, Result};
use jiff::civil::{Date, DateTime, Time};
use jiff::ZonedDateTime;
use sqlx::migrate::{Migration, MigrationSource, MigrationType, Migrator};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow};
use sqlx::{FromRow, QueryBuilder, Row, SqlSafeStr, Sqlite, SqlitePool};
use std::borrow::Cow;
use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration as StdDuration;

#[derive(Debug)]
struct EmbeddedMigrations;

impl MigrationSource<'static> for EmbeddedMigrations {
    fn resolve(
        self,
    ) -> Pin<
        Box<
            dyn Future<Output = std::result::Result<Vec<Migration>, sqlx::error::BoxDynError>>
                + Send
                + 'static,
        >,
    > {
        Box::pin(async move {
            Ok(vec![
                Migration::new(
                    1,
                    Cow::Borrowed("initial"),
                    MigrationType::Simple,
                    include_str!("../../migrations/001_initial.sql").into_sql_str(),
                    false,
                ),
                Migration::new(
                    2,
                    Cow::Borrowed("raw todo index"),
                    MigrationType::Simple,
                    include_str!("../../migrations/002_raw_todo_index.sql").into_sql_str(),
                    false,
                ),
            ])
        })
    }
}

/// Internal struct matching the SQLite `tasks` table row layout.
#[derive(Debug)]
struct TaskRow {
    id: String,
    description: String,
    priority: Option<String>,
    completed: i64,
    created_date: String,
    completed_date: Option<String>,
    due_date: Option<String>,
    duration_minutes: i64,
    is_splittable: i64,
    min_chunk_minutes: Option<i64>,
    preferred_window_start: Option<String>,
    preferred_window_end: Option<String>,
    projects: String,
    contexts: String,
    source: String,
    raw_todo_line: String,
}

impl<'r> FromRow<'r, SqliteRow> for TaskRow {
    fn from_row(row: &'r SqliteRow) -> std::result::Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            description: row.try_get("description")?,
            priority: row.try_get("priority")?,
            completed: row.try_get("completed")?,
            created_date: row.try_get("created_date")?,
            completed_date: row.try_get("completed_date")?,
            due_date: row.try_get("due_date")?,
            duration_minutes: row.try_get("duration_minutes")?,
            is_splittable: row.try_get("is_splittable")?,
            min_chunk_minutes: row.try_get("min_chunk_minutes")?,
            preferred_window_start: row.try_get("preferred_window_start")?,
            preferred_window_end: row.try_get("preferred_window_end")?,
            projects: row.try_get("projects")?,
            contexts: row.try_get("contexts")?,
            source: row.try_get("source")?,
            raw_todo_line: row.try_get("raw_todo_line")?,
        })
    }
}

impl TaskRow {
    fn into_task(self) -> Result<Task> {
        let priority = self.priority.and_then(|s| s.chars().next());
        let created_date = Date::strptime("%Y-%m-%d", &self.created_date)?;
        let completed_date = self
            .completed_date
            .as_deref()
            .map(|d| Date::strptime("%Y-%m-%d", d))
            .transpose()?;
        let due_date = self
            .due_date
            .as_deref()
            .map(|d| Date::strptime("%Y-%m-%d", d))
            .transpose()?;

        let preferred_window = match (self.preferred_window_start, self.preferred_window_end) {
            (Some(s), Some(e)) => Some(TimeWindow {
                start: Time::strptime("%H:%M", &s)?,
                end: Time::strptime("%H:%M", &e)?,
            }),
            _ => None,
        };

        let projects = if self.projects.is_empty() {
            Vec::new()
        } else {
            self.projects.split(',').map(String::from).collect()
        };

        let contexts = if self.contexts.is_empty() {
            Vec::new()
        } else {
            self.contexts.split(',').map(String::from).collect()
        };

        let duration_minutes = u32::try_from(self.duration_minutes).with_context(|| {
            format!("Invalid duration_minutes '{}' in DB", self.duration_minutes)
        })?;
        let min_chunk_minutes = self
            .min_chunk_minutes
            .map(|v| {
                u32::try_from(v).with_context(|| format!("Invalid min_chunk_minutes '{}' in DB", v))
            })
            .transpose()?;

        Ok(Task {
            id: self.id,
            description: self.description,
            priority,
            completed: self.completed != 0,
            created_date,
            completed_date,
            due_date,
            duration_minutes,
            is_splittable: self.is_splittable != 0,
            min_chunk_minutes,
            preferred_window,
            projects,
            contexts,
            source: TaskSource::from_str(&self.source),
            raw_todo_line: self.raw_todo_line,
        })
    }
}

#[derive(Debug)]
struct ScheduledSlotRow {
    id: String,
    task_id: String,
    start_time: String,
    end_time: String,
    chunk_index: i64,
    gcal_event_id: Option<String>,
    has_soft_warning: i64,
    warning_reason: Option<String>,
}

impl<'r> FromRow<'r, SqliteRow> for ScheduledSlotRow {
    fn from_row(row: &'r SqliteRow) -> std::result::Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            task_id: row.try_get("task_id")?,
            start_time: row.try_get("start_time")?,
            end_time: row.try_get("end_time")?,
            chunk_index: row.try_get("chunk_index")?,
            gcal_event_id: row.try_get("gcal_event_id")?,
            has_soft_warning: row.try_get("has_soft_warning")?,
            warning_reason: row.try_get("warning_reason")?,
        })
    }
}

impl ScheduledSlotRow {
    fn into_slot(self) -> Result<ScheduledSlot> {
        let start_time = DateTime::strptime("%Y-%m-%dT%H:%M:%S", &self.start_time)
            .with_context(|| format!("Invalid start_time '{}'", self.start_time))?;
        let end_time = DateTime::strptime("%Y-%m-%dT%H:%M:%S", &self.end_time)
            .with_context(|| format!("Invalid end_time '{}'", self.end_time))?;

        let chunk_index = u32::try_from(self.chunk_index)
            .with_context(|| format!("Invalid chunk_index '{}' in DB", self.chunk_index))?;

        Ok(ScheduledSlot {
            id: self.id,
            task_id: self.task_id,
            start_time,
            end_time,
            chunk_index,
            gcal_event_id: self.gcal_event_id,
            has_soft_warning: self.has_soft_warning != 0,
            warning_reason: self.warning_reason,
        })
    }
}

pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// Connects to SQLite (creating the file and parent directories if needed) and runs versioned migrations.
    pub async fn connect(db_path: &str) -> Result<Self> {
        let path = Path::new(db_path);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create database directory: {}", parent.display())
                })?;
            }
        }

        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(StdDuration::from_secs(5));

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await
            .with_context(|| format!("Failed to connect to SQLite database at {}", db_path))?;

        let migrator = Migrator::new(EmbeddedMigrations)
            .await
            .context("Failed to prepare embedded database migrations")?;
        migrator
            .run(&pool)
            .await
            .context("Failed to run database migrations")?;

        Ok(Self { pool })
    }

    pub async fn insert_task(&self, task: &Task) -> Result<()> {
        insert_task_exec(&self.pool, task).await
    }

    /// Inserts tasks not already present as open tasks (matched by `raw_todo_line`) in one transaction.
    pub async fn insert_new_imported_tasks(&self, tasks: &[Task]) -> Result<usize> {
        if tasks.is_empty() {
            return Ok(0);
        }

        let existing_rows: Vec<(String,)> =
            sqlx::query_as("SELECT raw_todo_line FROM tasks WHERE completed = 0")
                .fetch_all(&self.pool)
                .await
                .context("Failed to fetch existing open task lines")?;
        let mut seen: HashSet<String> = existing_rows.into_iter().map(|(s,)| s).collect();

        let mut tx = self
            .pool
            .begin()
            .await
            .context("Failed to start task import transaction")?;

        let mut inserted = 0usize;
        for task in tasks {
            if !seen.insert(task.raw_todo_line.clone()) {
                continue;
            }
            insert_task_exec(&mut *tx, task).await?;
            inserted += 1;
        }

        tx.commit()
            .await
            .context("Failed to commit imported tasks transaction")?;
        Ok(inserted)
    }

    pub async fn list_open_tasks(&self) -> Result<Vec<Task>> {
        let rows = sqlx::query_as::<_, TaskRow>(
            "SELECT * FROM tasks WHERE completed = 0 ORDER BY priority IS NULL, priority ASC, due_date IS NULL, due_date ASC",
        )
        .fetch_all(&self.pool)
        .await
        .context("Failed to fetch open tasks")?;

        rows.into_iter().map(TaskRow::into_task).collect()
    }

    pub async fn mark_task_completed(&self, task_id: &str) -> Result<()> {
        let today = ZonedDateTime::now().date().strftime("%Y-%m-%d").to_string();
        sqlx::query("UPDATE tasks SET completed = 1, completed_date = ? WHERE id = ?")
            .bind(today)
            .bind(task_id)
            .execute(&self.pool)
            .await
            .context("Failed to mark task completed")?;

        sqlx::query("DELETE FROM scheduled_slots WHERE task_id = ?")
            .bind(task_id)
            .execute(&self.pool)
            .await
            .context("Failed to remove scheduled slots for completed task")?;

        Ok(())
    }

    /// Permanently deletes a task and its cascaded `scheduled_slots` from SQLite.
    pub async fn delete_task(&self, task_id: &str) -> Result<()> {
        sqlx::query("DELETE FROM tasks WHERE id = ?")
            .bind(task_id)
            .execute(&self.pool)
            .await
            .context("Failed to delete task")?;

        Ok(())
    }

    pub async fn list_scheduled_slots(&self) -> Result<Vec<ScheduledSlot>> {
        let rows = sqlx::query_as::<_, ScheduledSlotRow>(
            "SELECT * FROM scheduled_slots ORDER BY start_time ASC",
        )
        .fetch_all(&self.pool)
        .await
        .context("Failed to fetch scheduled slots")?;

        rows.into_iter().map(ScheduledSlotRow::into_slot).collect()
    }

    /// Atomically replaces all stored scheduled slots with the newly approved schedule.
    pub async fn replace_scheduled_slots(&self, slots: &[ScheduledSlot]) -> Result<()> {
        let mut tx = self
            .pool
            .begin()
            .await
            .context("Failed to start transaction")?;

        sqlx::query("DELETE FROM scheduled_slots")
            .execute(&mut *tx)
            .await
            .context("Failed to clear old scheduled slots")?;

        for chunk in slots.chunks(100) {
            let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
                "INSERT INTO scheduled_slots (id, task_id, start_time, end_time, chunk_index, gcal_event_id, has_soft_warning, warning_reason) ",
            );
            qb.push_values(chunk, |mut b, slot| {
                b.push_bind(&slot.id)
                    .push_bind(&slot.task_id)
                    .push_bind(slot.start_time.strftime("%Y-%m-%dT%H:%M:%S").to_string())
                    .push_bind(slot.end_time.strftime("%Y-%m-%dT%H:%M:%S").to_string())
                    .push_bind(slot.chunk_index as i64)
                    .push_bind(&slot.gcal_event_id)
                    .push_bind(slot.has_soft_warning as i64)
                    .push_bind(&slot.warning_reason);
            });
            qb.build()
                .execute(&mut *tx)
                .await
                .context("Failed to insert scheduled slots batch")?;
        }

        tx.commit()
            .await
            .context("Failed to commit schedule transaction")?;
        Ok(())
    }

    /// Updates `start_time` and `end_time` for specific `scheduled_slots` (used when accepting GCal moves).
    pub async fn apply_gcal_slot_updates(
        &self,
        updates: &[(String, DateTime, DateTime)],
    ) -> Result<()> {
        if updates.is_empty() {
            return Ok(());
        }
        let mut tx = self
            .pool
            .begin()
            .await
            .context("Failed to start slot update transaction")?;

        for (slot_id, start_time, end_time) in updates {
            sqlx::query("UPDATE scheduled_slots SET start_time = ?, end_time = ? WHERE id = ?")
                .bind(start_time.strftime("%Y-%m-%dT%H:%M:%S").to_string())
                .bind(end_time.strftime("%Y-%m-%dT%H:%M:%S").to_string())
                .bind(slot_id)
                .execute(&mut *tx)
                .await
                .context("Failed to update scheduled slot times")?;
        }

        tx.commit()
            .await
            .context("Failed to commit slot update transaction")?;
        Ok(())
    }
}

async fn insert_task_exec<'e, E>(executor: E, task: &Task) -> Result<()>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let priority = task.priority.map(|c| c.to_string());
    let created_date = task.created_date.strftime("%Y-%m-%d").to_string();
    let completed_date = task
        .completed_date
        .map(|d| d.strftime("%Y-%m-%d").to_string());
    let due_date = task.due_date.map(|d| d.strftime("%Y-%m-%d").to_string());
    let win_start = task
        .preferred_window
        .map(|w| w.start.strftime("%H:%M").to_string());
    let win_end = task
        .preferred_window
        .map(|w| w.end.strftime("%H:%M").to_string());
    let projects = task.projects.join(",");
    let contexts = task.contexts.join(",");

    sqlx::query(
        r#"
        INSERT INTO tasks (
            id, description, priority, completed, created_date, completed_date,
            due_date, duration_minutes, is_splittable, min_chunk_minutes,
            preferred_window_start, preferred_window_end, projects, contexts,
            source, raw_todo_line
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&task.id)
    .bind(&task.description)
    .bind(priority)
    .bind(task.completed as i64)
    .bind(created_date)
    .bind(completed_date)
    .bind(due_date)
    .bind(task.duration_minutes as i64)
    .bind(task.is_splittable as i64)
    .bind(task.min_chunk_minutes.map(|v| v as i64))
    .bind(win_start)
    .bind(win_end)
    .bind(projects)
    .bind(contexts)
    .bind(task.source.as_str())
    .bind(&task.raw_todo_line)
    .execute(executor)
    .await
    .context("Failed to insert task")?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn enforces_foreign_keys_and_literal_filename() {
        let dir = std::env::temp_dir().join(format!("seq_db_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_file = dir.join("test?v=1#frag.db");
        let db = Database::connect(db_file.to_str().unwrap()).await.unwrap();

        let fk_enabled: (i64,) = sqlx::query_as("PRAGMA foreign_keys")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(fk_enabled.0, 1);

        let slot = ScheduledSlot {
            id: Uuid::new_v4().to_string(),
            task_id: "non-existent-task".to_string(),
            start_time: DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T09:00:00").unwrap(),
            end_time: DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T10:00:00").unwrap(),
            chunk_index: 0,
            gcal_event_id: None,
            has_soft_warning: false,
            warning_reason: None,
        };
        assert!(db.replace_scheduled_slots(&[slot]).await.is_err());

        // End-to-end task -> schedule -> complete lifecycle
        let task =
            Task::parse_todo_line("(A) Ship release +core @work dur:1h", TaskSource::Cli).unwrap();
        db.insert_task(&task).await.unwrap();
        let open = db.list_open_tasks().await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].id, task.id);

        let valid_slot = ScheduledSlot {
            id: Uuid::new_v4().to_string(),
            task_id: task.id.clone(),
            start_time: DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T09:00:00").unwrap(),
            end_time: DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T10:00:00").unwrap(),
            chunk_index: 0,
            gcal_event_id: None,
            has_soft_warning: false,
            warning_reason: None,
        };
        db.replace_scheduled_slots(&[valid_slot]).await.unwrap();
        assert_eq!(db.list_scheduled_slots().await.unwrap().len(), 1);

        db.mark_task_completed(&task.id).await.unwrap();
        assert!(db.list_open_tasks().await.unwrap().is_empty());
        assert!(db.list_scheduled_slots().await.unwrap().is_empty());

        // Deduplicated batch task import + multi-chunk slot batch insert (> 100 rows)
        let imp1 = Task::parse_todo_line("(B) Imported one dur:30m", TaskSource::Gcal).unwrap();
        let imp2 = Task::parse_todo_line("(B) Imported one dur:30m", TaskSource::Gcal).unwrap();
        let imp3 = Task::parse_todo_line("(C) Imported two dur:30m", TaskSource::Gcal).unwrap();
        let inserted = db
            .insert_new_imported_tasks(&[imp1.clone(), imp2, imp3.clone()])
            .await
            .unwrap();
        assert_eq!(inserted, 2);
        let inserted_again = db
            .insert_new_imported_tasks(std::slice::from_ref(&imp1))
            .await
            .unwrap();
        assert_eq!(inserted_again, 0);

        let many_slots: Vec<ScheduledSlot> = (0..105)
            .map(|idx| ScheduledSlot {
                id: Uuid::new_v4().to_string(),
                task_id: imp1.id.clone(),
                start_time: DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T09:00:00").unwrap(),
                end_time: DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-08T09:30:00").unwrap(),
                chunk_index: idx,
                gcal_event_id: None,
                has_soft_warning: false,
                warning_reason: None,
            })
            .collect();
        db.replace_scheduled_slots(&many_slots).await.unwrap();
        assert_eq!(db.list_scheduled_slots().await.unwrap().len(), 105);

        let first_slot = db
            .list_scheduled_slots()
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let new_start = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-09T11:00:00").unwrap();
        let new_end = DateTime::strptime("%Y-%m-%dT%H:%M:%S", "2026-12-09T11:30:00").unwrap();
        db.apply_gcal_slot_updates(&[(first_slot.id.clone(), new_start, new_end)])
            .await
            .unwrap();
        let updated = db
            .list_scheduled_slots()
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.id == first_slot.id)
            .unwrap();
        assert_eq!(updated.start_time, new_start);
        assert_eq!(updated.end_time, new_end);

        db.delete_task(&imp1.id).await.unwrap();
        assert!(db.list_scheduled_slots().await.unwrap().is_empty());
        assert_eq!(db.list_open_tasks().await.unwrap().len(), 1);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
