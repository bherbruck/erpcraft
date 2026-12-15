-- Schedules: a command run at the times a cron expression names, in a time
-- zone, as a named user (usually a service principal). Every run goes
-- through the command executor like any other command, so it is
-- authorised, capped by the client policy and audited as that user's,
-- with the origin `schedule:<id>`.
--
-- A module's default schedules (Module::schedules) are installed with
-- `module` set, inactive and without a user to run as: nothing runs until
-- a person picks one.
CREATE TABLE scheduled_command (
    id uuid PRIMARY KEY,
    code text NOT NULL UNIQUE CHECK (code ~ '^[a-z][a-z0-9_.-]{1,80}$'),
    description text,
    -- The module whose default it was installed from.
    module text,
    company_id uuid REFERENCES company (id),
    command text NOT NULL,
    input jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(input) = 'object'),
    cron text NOT NULL,
    time_zone text NOT NULL DEFAULT 'UTC',
    run_as uuid REFERENCES app_user (id),
    active boolean NOT NULL DEFAULT false,
    -- The due time the next run is for. Times missed while nothing ran
    -- are not run one by one: the next run counts them (schedule_run.missed).
    next_run_at timestamptz,
    last_run_at timestamptz,
    last_outcome text CHECK (last_outcome IN ('ok', 'error', 'approval', 'skipped')),
    last_error text,
    -- NULL for a module's default installed at startup.
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK (NOT active OR (run_as IS NOT NULL AND next_run_at IS NOT NULL))
);
CREATE INDEX scheduled_command_due ON scheduled_command (next_run_at) WHERE active;

-- One row per run. Kept for a while (maintenance::Retention), not for
-- ever: the audit log is the record of what the command did.
CREATE TABLE schedule_run (
    id uuid PRIMARY KEY,
    schedule_id uuid NOT NULL REFERENCES scheduled_command (id) ON DELETE CASCADE,
    -- The due time this run was for.
    scheduled_for timestamptz NOT NULL,
    started_at timestamptz NOT NULL,
    finished_at timestamptz,
    outcome text NOT NULL CHECK (outcome IN ('ok', 'error', 'approval', 'skipped')),
    -- Further due times that had passed and were folded into this run.
    missed int NOT NULL DEFAULT 0 CHECK (missed >= 0),
    error text,
    -- Such as {"approval_request_id": ...} or {"replayed": true}.
    audit_note jsonb,
    UNIQUE (schedule_id, scheduled_for)
);
CREATE INDEX schedule_run_started ON schedule_run (started_at);
