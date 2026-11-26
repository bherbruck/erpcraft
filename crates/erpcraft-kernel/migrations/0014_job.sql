-- Background jobs (Module::jobs): when each last ran, so that a job runs
-- no more often than it asks, and on one server at a time (the row is
-- locked while it runs).
CREATE TABLE job_run (
    name text PRIMARY KEY CHECK (name ~ '^[a-z][a-z0-9_.]*$'),
    last_started_at timestamptz,
    last_finished_at timestamptz,
    last_error text,
    runs bigint NOT NULL DEFAULT 0
);
