-- Wires: "when this event happens, run that command", stored in the
-- database and edited by a person or an agent. A wire listens to one
-- outbox topic (a command's name, or an event a module publishes), may
-- ask a condition of the event, maps the event into the command's input,
-- and runs the command after the event's change committed, as a named
-- user (usually a service principal) through the command executor like
-- any other command, with the origin `wire:<id>`.
CREATE TABLE wire (
    id uuid PRIMARY KEY,
    code text NOT NULL UNIQUE CHECK (code ~ '^[a-z][a-z0-9_.-]{1,80}$'),
    description text,
    -- Only events of this company set the wire off; NULL: any company's.
    company_id uuid REFERENCES company (id),
    -- The outbox topic it listens to.
    topic text NOT NULL CHECK (topic <> ''),
    -- An expression over `event` that must be true for the wire to run.
    condition text,
    -- The command it runs.
    command text NOT NULL,
    -- The fixed part of the command's input; the mapping adds to it.
    input jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(input) = 'object'),
    -- Field of the input -> {"from": path} or {"expr": expression}.
    mapping jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(mapping) = 'object'),
    -- The user the command runs as, and the scopes of the credential that
    -- last set what the wire runs or as whom (NULL: none), which cap it.
    run_as uuid NOT NULL REFERENCES app_user (id),
    scopes jsonb,
    active boolean NOT NULL DEFAULT true,
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX wire_topic ON wire (topic) WHERE active;

-- One row per wire and event: the run log, and what makes a wire run once
-- per event however many servers deliver it. A failed run keeps the event
-- it was for, so that it can be retried after the event itself is gone.
CREATE TABLE wire_run (
    id uuid PRIMARY KEY,
    wire_id uuid NOT NULL REFERENCES wire (id) ON DELETE CASCADE,
    event_id uuid NOT NULL,
    topic text NOT NULL,
    company_id uuid,
    -- running: only ever seen inside the transaction that runs it.
    -- retrying: failed for a passing reason; the outbox tries again.
    -- failed: needs a person (wire.retry), with a queue item.
    -- refused: it would have set itself off again (a loop).
    -- skipped: its module is turned off, or its user may not act.
    status text NOT NULL CHECK (status IN ('running', 'ok', 'approval', 'retrying', 'failed',
                                           'refused', 'skipped')),
    attempts int NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    -- The command's input as the mapping made it.
    input jsonb,
    -- The event as the wire saw it, kept while the run may be retried.
    event jsonb,
    -- The wires that led to this event, oldest first.
    chain jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(chain) = 'array'),
    error text,
    -- Such as {"approval_request_id": ...} or {"replayed": true}.
    note jsonb,
    queue_item_id uuid,
    started_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz,
    UNIQUE (wire_id, event_id)
);
CREATE INDEX wire_run_started ON wire_run (started_at);
CREATE INDEX wire_run_open ON wire_run (status) WHERE status IN ('retrying', 'failed');

-- Silo-zone modules turned off for a company: their commands that change
-- something are refused for it, their records stay readable, and their
-- wires and subscribers pass its events by.
CREATE TABLE module_disabled (
    module text NOT NULL,
    company_id uuid NOT NULL REFERENCES company (id),
    disabled_by uuid REFERENCES app_user (id),
    disabled_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (module, company_id)
);
