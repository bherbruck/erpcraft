-- Custom fields and saved views.
--
-- A custom field is a field a company adds to an entity, to a document's
-- header, or to the lines of one collection of a document, without a
-- build. Its definition lives here; its values live in a `custom` JSON
-- object on the record: the column `custom` of the entity's table (the
-- kernel adds it to every entity table when it migrates, see
-- `custom_field::add_columns`), `document.custom` for a header, and
-- `document.line_custom` for lines, by collection and line id. Fields
-- people filter on get an expression index, built by the kernel outside
-- any transaction; no other DDL runs from what a user enters.

CREATE TABLE custom_field (
    id uuid PRIMARY KEY,
    -- The entity or document type the field belongs to.
    resource text NOT NULL CHECK (resource ~ '^[a-z][a-z0-9_]*$'),
    -- For a field of a document's lines: the collection. NULL for a field
    -- of a record or of a document's header.
    collection text CHECK (collection ~ '^[a-z][a-z0-9_]*$'),
    name text NOT NULL CHECK (name ~ '^[a-z][a-z0-9_]{0,39}$'),
    label text NOT NULL CHECK (label <> ''),
    kind text NOT NULL CHECK (kind IN (
        'text', 'number', 'money', 'date', 'choice', 'yes_no', 'link', 'computed')),
    -- What the kind needs: choices, a unit, decimal places, a currency, the
    -- target of a link, the expression of a computed field.
    settings jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(settings) = 'object'),
    required boolean NOT NULL DEFAULT false,
    default_value jsonb,
    help text,
    -- A condition over `record` (and `document`, for a line) that a value
    -- must meet when it is written.
    validation text,
    validation_message text,
    -- Beyond the record's own permission: who may read or change the field.
    read_permission text,
    write_permission text,
    -- Lists filter and sort by it often: keep an expression index for it.
    indexed boolean NOT NULL DEFAULT false,
    position integer NOT NULL DEFAULT 0,
    -- A removed field is hidden: its values stay on the records.
    hidden boolean NOT NULL DEFAULT false,
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
-- A name is taken for good on its resource, hidden or not, so that the
-- values a hidden field left behind are never read as another field's.
CREATE UNIQUE INDEX custom_field_name ON custom_field (resource, coalesce(collection, ''), name);

-- Every server keeps the definitions in memory and reloads them when this
-- number changes. It comes from a sequence, so a number is never used
-- twice, even by a change that was rolled back.
CREATE SEQUENCE custom_field_generation;
CREATE TABLE custom_field_state (
    only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    generation bigint NOT NULL
);
INSERT INTO custom_field_state (generation) VALUES (nextval('custom_field_generation'));

CREATE FUNCTION erp_custom_field_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE custom_field_state SET generation = nextval('custom_field_generation');
    RETURN NULL;
END $$;
CREATE TRIGGER custom_field_changed AFTER INSERT OR UPDATE OR DELETE ON custom_field
    FOR EACH STATEMENT EXECUTE FUNCTION erp_custom_field_changed();

-- The values of a document's custom fields: of its header, and of its
-- lines as {collection: {line id: {field: value}}}. Adding a column with
-- a constant default rewrites no row.
ALTER TABLE document
    ADD COLUMN custom jsonb NOT NULL DEFAULT '{}',
    ADD COLUMN line_custom jsonb NOT NULL DEFAULT '{}';

-- A list as someone arranged it: its columns, filters, sort and grouping,
-- shown as a table, as a board by state or as a calendar by date. Private
-- to its owner unless shared with roles.
CREATE TABLE saved_view (
    id uuid PRIMARY KEY,
    resource text NOT NULL,
    name text NOT NULL CHECK (name <> ''),
    owner_id uuid NOT NULL REFERENCES app_user (id) ON DELETE CASCADE,
    view_type text NOT NULL CHECK (view_type IN ('table', 'board', 'calendar')),
    -- Columns, filters, condition, sort, grouping and the field a board or
    -- a calendar is laid out by.
    definition jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(definition) = 'object'),
    -- The roles whose holders see the view too. Empty: private.
    shared_with uuid[] NOT NULL DEFAULT '{}',
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (owner_id, resource, name)
);
CREATE INDEX saved_view_resource ON saved_view (resource);
CREATE INDEX saved_view_shared ON saved_view USING gin (shared_with);

-- The view a list opens with: a person's own choice, or one set for
-- everyone holding a role. A person's own wins.
CREATE TABLE saved_view_default (
    id uuid PRIMARY KEY,
    resource text NOT NULL,
    user_id uuid REFERENCES app_user (id) ON DELETE CASCADE,
    role_id uuid REFERENCES role (id) ON DELETE CASCADE,
    view_id uuid NOT NULL REFERENCES saved_view (id) ON DELETE CASCADE,
    CHECK ((user_id IS NULL) <> (role_id IS NULL)),
    UNIQUE NULLS NOT DISTINCT (resource, user_id, role_id)
);
