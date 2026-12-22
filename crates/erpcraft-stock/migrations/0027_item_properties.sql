-- Item properties: typed numeric measures of an item (a content, a
-- strength, a density, a share of one substance), defined once and valued
-- per item over time. Shared by all companies, as items are.
--
-- A value is kept with where it came from (a person, an inspection, an
-- import) and the day it holds from. The value of a property on a day is
-- the latest one recorded on or before it: values are added, never
-- changed, so what a recipe was worked out with can be told again.

CREATE TABLE item_property (
    id uuid PRIMARY KEY,
    code text NOT NULL UNIQUE CHECK (code <> '' AND code = btrim(code)),
    name text NOT NULL CHECK (name <> ''),
    -- What a value counts: %, g/kg, MPa. Text only; values are not
    -- converted between units.
    unit text CHECK (unit <> ''),
    description text,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE item_property_value (
    id uuid PRIMARY KEY,
    item_id uuid NOT NULL REFERENCES item (id),
    property_id uuid NOT NULL REFERENCES item_property (id),
    value numeric(20, 6) NOT NULL,
    -- The day it holds from.
    as_of date NOT NULL,
    -- Where it came from: manual, inspection, import or a word of the
    -- caller's; and that record's id, if it has one.
    source text NOT NULL DEFAULT 'manual' CHECK (source <> ''),
    source_ref text CHECK (source_ref <> ''),
    note text,
    recorded_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX item_property_value_latest
    ON item_property_value (item_id, property_id, as_of DESC, created_at DESC);
-- One value per property from one source record: a source that sends
-- again does not count twice.
CREATE UNIQUE INDEX item_property_value_once
    ON item_property_value (item_id, property_id, source, source_ref)
    WHERE source_ref IS NOT NULL;

CREATE FUNCTION item_property_value_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'a recorded property value is kept as recorded: record a new value instead'
        USING ERRCODE = 'check_violation';
END $$;
CREATE TRIGGER item_property_value_immutable BEFORE UPDATE ON item_property_value
    FOR EACH ROW EXECUTE FUNCTION item_property_value_immutable();
