-- Bundles: a set of definitions (record types, custom fields, saved
-- views, wires, policy rules, schedules, number series) applied as one.
-- What was applied, where and by whom; the definitions themselves are
-- written by their own commands.
CREATE TABLE bundle_applied (
    id uuid PRIMARY KEY,
    name text NOT NULL CHECK (name ~ '^[a-z][a-z0-9_.-]{0,80}$'),
    version text NOT NULL CHECK (version <> ''),
    company_id uuid REFERENCES company (id),
    digest text NOT NULL,
    summary jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(summary) = 'object'),
    applied_by uuid REFERENCES app_user (id),
    applied_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX bundle_applied_name ON bundle_applied (name, company_id, applied_at);
