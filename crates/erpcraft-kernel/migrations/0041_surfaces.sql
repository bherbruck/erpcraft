-- Forms, role home pages, and the token in the audit log.
--
-- Nothing here changes an existing row: the audit columns are added
-- without a default, and the other tables are new.

-- ------------------------------------------------------------ audit token

-- The stored token a command came in through: its id and the name it was
-- given when made (an app, a device, a sign-in), and the same for the
-- credential of the person a device acted for. The name is copied, so the
-- entry still says it after the token is revoked and deleted; the id is
-- not a foreign key for the same reason. NULL for rows written before, and
-- for work with no token (schedules, wires, the server's own).
ALTER TABLE audit_log
    ADD COLUMN token_id uuid,
    ADD COLUMN token_name text,
    ADD COLUMN acting_token_id uuid,
    ADD COLUMN acting_token_name text;
CREATE INDEX audit_log_token ON audit_log (token_id, at) WHERE token_id IS NOT NULL;

-- ------------------------------------------------------------------ forms

-- A short form for one job that runs exactly one command: its fields, each
-- filling one input of the command, values fixed in advance, and when each
-- field shows. Checked against the command's input schema when saved and
-- again whenever it is opened or sent.
CREATE TABLE form_def (
    id uuid PRIMARY KEY,
    -- A lowercase code, unique: what a bundle or a home page names.
    name text NOT NULL UNIQUE CHECK (name ~ '^[a-z][a-z0-9_.]*$'),
    title text NOT NULL CHECK (title <> ''),
    command text NOT NULL,
    -- {fields: [...], fixed: {...}, submit_label}.
    definition jsonb NOT NULL CHECK (jsonb_typeof(definition) = 'object'),
    -- The roles whose holders see it. Empty: everyone who may run the
    -- command.
    shared_with uuid[] NOT NULL DEFAULT '{}',
    created_by uuid NOT NULL REFERENCES app_user (id),
    updated_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX form_def_shared ON form_def USING gin (shared_with);

-- ------------------------------------------------------------- home pages

-- What someone holding a role sees first: blocks that each point at
-- something that exists (a saved view, a count from one, a form, a command,
-- text). One page per role.
CREATE TABLE home_page (
    role_id uuid PRIMARY KEY REFERENCES role (id) ON DELETE CASCADE,
    title text NOT NULL CHECK (title <> ''),
    blocks jsonb NOT NULL CHECK (jsonb_typeof(blocks) = 'array'),
    updated_by uuid NOT NULL REFERENCES app_user (id),
    updated_at timestamptz NOT NULL DEFAULT now()
);
