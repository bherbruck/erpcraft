-- Record types: kinds of records a company defines at runtime, without a
-- build (#15 layer 2). A type's fields are custom fields whose resource is
-- the type's name, so every record of every type shares one table, with
-- its values in one JSON object (`custom`), as custom fields of entities
-- are kept. No DDL runs from what a user enters, but for the expression
-- indexes of indexed fields, built by the custom field index job.

-- A record type's name is `x_<namespace>.<name>`: it can never be the name
-- of an entity or a document type, which have no dot.
ALTER TABLE custom_field DROP CONSTRAINT custom_field_resource_check;
ALTER TABLE custom_field ADD CONSTRAINT custom_field_resource_check CHECK (
    resource ~ '^[a-z][a-z0-9_]*$'
    OR resource ~ '^x_[a-z0-9_]{1,30}\.[a-z][a-z0-9_]{0,39}$'
);

CREATE TABLE record_type (
    id uuid PRIMARY KEY,
    name text NOT NULL UNIQUE CHECK (name ~ '^x_[a-z0-9_]{1,30}\.[a-z][a-z0-9_]{0,39}$'),
    namespace text NOT NULL CHECK (namespace ~ '^x_[a-z0-9_]{1,30}$'),
    label text NOT NULL CHECK (label <> ''),
    plural text,
    description text,
    -- company: every record belongs to one company; global: to none.
    scope text NOT NULL CHECK (scope IN ('company', 'global')),
    display_fields text[] NOT NULL DEFAULT '{}',
    search_fields text[] NOT NULL DEFAULT '{}',
    states jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(states) = 'array'),
    transitions jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(transitions) = 'array'),
    initial_state text,
    unique_rules jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(unique_rules) = 'array'),
    number_prefix text CHECK (number_prefix ~ '^[A-Z][A-Z0-9]{0,9}$'),
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK (NOT (scope = 'global' AND number_prefix IS NOT NULL))
);
CREATE INDEX record_type_namespace ON record_type (namespace);

CREATE TABLE custom_record (
    id uuid PRIMARY KEY,
    type text NOT NULL REFERENCES record_type (name),
    company_id uuid REFERENCES company (id),
    number text,
    state text,
    custom jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(custom) = 'object'),
    version integer NOT NULL DEFAULT 1,
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_by uuid REFERENCES app_user (id),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX custom_record_list ON custom_record (type, company_id, created_at);
CREATE UNIQUE INDEX custom_record_number ON custom_record (type, company_id, number)
    WHERE number IS NOT NULL;
