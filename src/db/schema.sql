CREATE TABLE rule_runs (
    id INTEGER PRIMARY KEY,
    rule_name TEXT NOT NULL,
    revision TEXT NOT NULL,
    source TEXT NOT NULL CHECK (source IN ('watch', 'startup', 'cron', 'trigger', 'cli')),
    watch_event TEXT CHECK (watch_event IN ('new', 'edit', 'delete')),
    state TEXT NOT NULL CHECK (state IN ('running', 'completed', 'failed', 'interrupted')),
    started_at INTEGER NOT NULL DEFAULT (unixepoch()),
    finished_at INTEGER,
    completed_files INTEGER NOT NULL DEFAULT 0,
    ignored_files INTEGER NOT NULL DEFAULT 0,
    skipped_files INTEGER NOT NULL DEFAULT 0,
    blocked_files INTEGER NOT NULL DEFAULT 0,
    reason TEXT,
    CHECK ((source = 'watch') = (watch_event IS NOT NULL))
);
CREATE INDEX rule_runs_schedule ON rule_runs (rule_name, source, state, started_at DESC);

CREATE TABLE file_runs (
    id INTEGER PRIMARY KEY,
    first_rule_run_id INTEGER NOT NULL REFERENCES rule_runs(id),
    last_rule_run_id INTEGER NOT NULL REFERENCES rule_runs(id),
    rule_name TEXT NOT NULL,
    revision TEXT NOT NULL,
    source TEXT NOT NULL,
    path BLOB NOT NULL,
    path_display TEXT NOT NULL,
    size INTEGER,
    mtime_ns TEXT,
    current_path BLOB NOT NULL,
    current_path_display TEXT NOT NULL,
    current_size INTEGER,
    current_mtime_ns TEXT,
    state TEXT NOT NULL CHECK (state IN (
        'pending', 'running', 'completed', 'terminated', 'ignored',
        'retryable', 'failed', 'interrupted', 'stale'
    )),
    next_step INTEGER NOT NULL DEFAULT 0,
    task_count INTEGER NOT NULL CHECK (task_count > 0),
    ran_task INTEGER NOT NULL DEFAULT 0,
    started_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    reason TEXT,
    CHECK ((size IS NULL) = (mtime_ns IS NULL)),
    CHECK ((current_size IS NULL) = (current_mtime_ns IS NULL)),
    CHECK (next_step BETWEEN 0 AND task_count)
);
CREATE INDEX file_runs_version ON file_runs (rule_name, path, size, mtime_ns, id DESC)
    WHERE source <> 'cli';
CREATE INDEX file_runs_pending ON file_runs (state, rule_name)
    WHERE state IN ('pending', 'running', 'retryable', 'interrupted');

CREATE TABLE task_runs (
    id INTEGER PRIMARY KEY,
    file_run_id INTEGER NOT NULL REFERENCES file_runs(id),
    rule_run_id INTEGER NOT NULL REFERENCES rule_runs(id),
    step INTEGER NOT NULL CHECK (step > 0),
    kind TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN (
        'running', 'passed', 'terminated', 'skipped', 'retryable', 'failed', 'interrupted'
    )),
    started_at INTEGER NOT NULL DEFAULT (unixepoch()),
    finished_at INTEGER,
    reason TEXT
);
CREATE INDEX task_runs_file ON task_runs (file_run_id, step, id);
CREATE UNIQUE INDEX task_runs_active ON task_runs (file_run_id) WHERE state = 'running';

CREATE TABLE produced_files (
    path BLOB NOT NULL,
    size INTEGER NOT NULL,
    mtime_ns TEXT NOT NULL,
    file_run_id INTEGER NOT NULL REFERENCES file_runs(id),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    PRIMARY KEY (path, size, mtime_ns)
) WITHOUT ROWID;
