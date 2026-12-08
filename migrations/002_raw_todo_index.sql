-- Partial index to accelerate deduplication lookups when importing external tasks
CREATE INDEX IF NOT EXISTS idx_tasks_open_raw_todo_line
    ON tasks(raw_todo_line)
    WHERE completed = 0;
