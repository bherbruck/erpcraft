-- Tasks: work a person needs to do. See "Tasks and comments" in
-- ARCHITECTURE.md. A silo-zone module: it names the kernel's tables only.

CREATE TABLE task_template (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    -- The steps start one after the other (each when the one before is
    -- done), or all at once.
    ordered boolean NOT NULL DEFAULT false,
    -- The tasks it starts, in order: [{title, assign_to, ...}].
    steps jsonb NOT NULL CHECK (jsonb_typeof(steps) = 'array'),
    -- Who a step without its own assignee goes to.
    assign_to jsonb,
    -- The record every run is about, for a template that repeats on one
    -- record (a check of one machine every week).
    resource text,
    record_id uuid,
    -- Repeats: a cron expression read in the time zone, through the
    -- kernel's scheduler. next_run_at is kept by task_template.run_due.
    cron text,
    time_zone text NOT NULL DEFAULT 'UTC',
    next_run_at timestamptz,
    active boolean NOT NULL DEFAULT true,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code),
    CHECK ((resource IS NULL) = (record_id IS NULL))
);

CREATE INDEX task_template_due ON task_template (company_id, next_run_at)
    WHERE active AND next_run_at IS NOT NULL;

CREATE TABLE task (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    title text NOT NULL CHECK (title <> '' AND length(title) <= 500),
    instructions text,
    -- The record the task is about: an entity or a document type and an
    -- id. Whoever may not read it does not see the task.
    resource text,
    record_id uuid,
    -- One person, or whoever holds a role in a company.
    assignee_id uuid REFERENCES app_user (id),
    assignee_role_id uuid REFERENCES role (id),
    assignee_role_company_id uuid REFERENCES company (id),
    claimed_by uuid REFERENCES app_user (id),
    claimed_at timestamptz,
    state text NOT NULL
        CHECK (state IN ('open', 'claimed', 'done', 'blocked', 'declined', 'cancelled')),
    priority text NOT NULL DEFAULT 'normal'
        CHECK (priority IN ('low', 'normal', 'high', 'urgent')),
    due_at timestamptz,
    snoozed_until timestamptz,
    -- Closes itself when this command runs on the record (or in the
    -- company, for a task about no record), and/or when the record
    -- reaches this state.
    close_command text,
    close_state text,
    -- What completing it takes: {kind: photo | reading | form, ...}.
    requires jsonb,
    -- What it was completed with.
    result jsonb,
    -- Only a person completes it, never a program alone.
    requires_person boolean NOT NULL DEFAULT false,
    -- Escalation, while nobody has claimed it: remind the assignee after
    -- so many minutes, then tell the lead.
    remind_after_minutes integer CHECK (remind_after_minutes > 0),
    escalate_after_minutes integer CHECK (escalate_after_minutes > 0),
    lead_id uuid REFERENCES app_user (id),
    lead_role_id uuid REFERENCES role (id),
    reminded_at timestamptz,
    escalated_at timestamptz,
    -- When it last became open: the escalation clock.
    opened_at timestamptz NOT NULL DEFAULT now(),
    -- A run of a template (a checklist): the tasks it started.
    template_id uuid REFERENCES task_template (id),
    run_id uuid,
    position integer,
    -- In an ordered checklist: blocked until this task is done.
    waiting_on uuid REFERENCES task (id),
    -- Why it is blocked or declined.
    reason text,
    done_by uuid REFERENCES app_user (id),
    done_at timestamptz,
    -- The outbox event that satisfied it, when it closed itself.
    satisfied_by_event uuid,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((resource IS NULL) = (record_id IS NULL)),
    CHECK (assignee_id IS NOT NULL OR assignee_role_id IS NOT NULL),
    CHECK (close_state IS NULL OR record_id IS NOT NULL),
    CHECK ((state = 'claimed') <= (claimed_by IS NOT NULL))
);

CREATE INDEX task_company_state ON task (company_id, state);
CREATE INDEX task_record ON task (record_id) WHERE record_id IS NOT NULL;
CREATE INDEX task_assignee ON task (assignee_id) WHERE assignee_id IS NOT NULL;
CREATE INDEX task_role ON task (assignee_role_id) WHERE assignee_role_id IS NOT NULL;
CREATE INDEX task_claimed ON task (claimed_by) WHERE claimed_by IS NOT NULL;
CREATE INDEX task_waiting ON task (waiting_on) WHERE waiting_on IS NOT NULL;
CREATE INDEX task_closes ON task (close_command)
    WHERE state IN ('open', 'claimed', 'blocked')
      AND (close_command IS NOT NULL OR close_state IS NOT NULL);

-- The items of a task's checklist, ticked one by one.
CREATE TABLE task_step (
    id uuid PRIMARY KEY,
    task_id uuid NOT NULL REFERENCES task (id) ON DELETE CASCADE,
    position integer NOT NULL,
    title text NOT NULL CHECK (title <> ''),
    done_by uuid REFERENCES app_user (id),
    done_at timestamptz,
    UNIQUE (task_id, position)
);

-- What happened to a task, oldest first.
CREATE TABLE task_event (
    id uuid PRIMARY KEY,
    task_id uuid NOT NULL REFERENCES task (id) ON DELETE CASCADE,
    at timestamptz NOT NULL DEFAULT now(),
    -- Who: the user, and the person at the device when a device acted.
    user_id uuid REFERENCES app_user (id),
    acting_user_id uuid REFERENCES app_user (id),
    kind text NOT NULL,
    detail jsonb NOT NULL DEFAULT '{}'
);

CREATE INDEX task_event_task ON task_event (task_id, at);
