-- Imports: a file of rows (CSV, XLSX, JSON lines) turned into commands,
-- one per row or per group of rows, run as the person who started the
-- import, through the executor like any other command. See
-- `crate::import`.

-- A mapping kept for the next file of the same shape: which command, which
-- column goes where. `mapping` is checked by the kernel when written.
CREATE TABLE import_mapping (
    id uuid PRIMARY KEY,
    code text NOT NULL UNIQUE CHECK (code ~ '^[a-z][a-z0-9_.-]{0,62}$'),
    name text NOT NULL CHECK (name <> ''),
    mapping jsonb NOT NULL CHECK (jsonb_typeof(mapping) = 'object'),
    created_at timestamptz NOT NULL DEFAULT now()
);

-- One import of one file. The file is a payload (channel import, or a
-- channel a module declares);
-- the rows are read from it again whenever work resumes, so nothing of
-- the file is copied here. `next_unit` is how far the current phase got:
-- work that stops (a pause, a restart) resumes from there. A worker holds
-- the job while `lease_until` is in the future.
CREATE TABLE import_job (
    id uuid PRIMARY KEY,
    company_id uuid REFERENCES company (id),
    payload_id uuid NOT NULL REFERENCES payload (id),
    format text NOT NULL CHECK (format IN ('csv', 'xlsx', 'jsonl')),
    sheet text,
    delimiter text CHECK (length(delimiter) = 1),
    mapping jsonb NOT NULL CHECK (jsonb_typeof(mapping) = 'object'),
    mapping_id uuid REFERENCES import_mapping (id) ON DELETE SET NULL,
    state text NOT NULL DEFAULT 'ready'
        CHECK (state IN ('ready', 'checking', 'checked', 'running', 'paused', 'done',
                         'cancelled', 'failed')),
    -- What the job does while checking or running, and what it returns to
    -- when a paused job is resumed.
    phase text CHECK (phase IN ('check', 'run')),
    failed_only boolean NOT NULL DEFAULT false,
    row_count integer NOT NULL CHECK (row_count >= 0),
    unit_count integer NOT NULL CHECK (unit_count >= 0),
    next_unit integer NOT NULL DEFAULT 0 CHECK (next_unit >= 0),
    -- Each start of the run phase counts one up; with the unit it makes
    -- the idempotency key of the unit's commands, so work resumed after a
    -- restart replays what had committed instead of running it twice.
    run_no integer NOT NULL DEFAULT 0,
    error text,
    -- Whose rights the rows run with: the person who started it, capped by
    -- the scopes of the credential they used, and the person a shared
    -- device acted for.
    run_as uuid NOT NULL REFERENCES app_user (id),
    scopes jsonb,
    acting_user_id uuid REFERENCES app_user (id),
    lease_token uuid,
    lease_until timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    started_at timestamptz,
    finished_at timestamptz
);
CREATE INDEX import_job_work ON import_job (created_at)
    WHERE state IN ('checking', 'running');
CREATE INDEX import_job_by_user ON import_job (run_as, created_at DESC);

-- What became of each unit (a row, or the rows of one group), in the last
-- check and the last run.
CREATE TABLE import_row (
    job_id uuid NOT NULL REFERENCES import_job (id) ON DELETE CASCADE,
    unit integer NOT NULL CHECK (unit >= 0),
    -- The lines of the file the unit was made of, counted from 1 with the
    -- header as line 1.
    lines integer[] NOT NULL,
    checked text CHECK (checked IN ('new', 'existing', 'update', 'approval', 'failed')),
    check_errors jsonb,
    outcome text CHECK (outcome IN ('created', 'existing', 'updated', 'approval', 'failed')),
    errors jsonb,
    record_id uuid,
    PRIMARY KEY (job_id, unit)
);
