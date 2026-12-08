-- Core tasks table storing parsed todo.txt tasks and scheduling metadata
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY NOT NULL,
    description TEXT NOT NULL,
    priority TEXT,                      -- 'A' through 'Z', NULL if unprioritized
    completed INTEGER NOT NULL DEFAULT 0,
    created_date TEXT NOT NULL,         -- YYYY-MM-DD
    completed_date TEXT,                -- YYYY-MM-DD
    due_date TEXT,                      -- YYYY-MM-DD
    duration_minutes INTEGER NOT NULL DEFAULT 30,
    is_splittable INTEGER NOT NULL DEFAULT 1,
    min_chunk_minutes INTEGER,          -- Overrides global default if set
    preferred_window_start TEXT,        -- HH:MM
    preferred_window_end TEXT,          -- HH:MM
    projects TEXT NOT NULL DEFAULT '',  -- Comma-separated +project tags
    contexts TEXT NOT NULL DEFAULT '',  -- Comma-separated @context tags
    source TEXT NOT NULL DEFAULT 'cli', -- 'cli', 'tui', or 'gcal'
    raw_todo_line TEXT NOT NULL
);

-- Scheduled time blocks mapped to tasks (supports split tasks via chunk_index)
CREATE TABLE IF NOT EXISTS scheduled_slots (
    id TEXT PRIMARY KEY NOT NULL,
    task_id TEXT NOT NULL,
    start_time TEXT NOT NULL,           -- YYYY-MM-DDTHH:MM:SS
    end_time TEXT NOT NULL,             -- YYYY-MM-DDTHH:MM:SS
    chunk_index INTEGER NOT NULL DEFAULT 0,
    gcal_event_id TEXT,
    has_soft_warning INTEGER NOT NULL DEFAULT 0,
    warning_reason TEXT,
    FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE CASCADE
);

-- Index for fast lookup of scheduled blocks by time range or task
CREATE INDEX IF NOT EXISTS idx_scheduled_slots_task_id ON scheduled_slots(task_id);
CREATE INDEX IF NOT EXISTS idx_scheduled_slots_start_time ON scheduled_slots(start_time);
