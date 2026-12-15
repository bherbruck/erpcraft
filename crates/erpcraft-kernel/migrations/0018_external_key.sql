-- External keys: the id another system knows a record by, so that a
-- client can refer to records by its own ids ({"$external": ...} in any
-- input) and create a record once however often it sends it
-- ("$external_key" on a create).
--
-- The systems are data, not code: an installation names the systems it
-- exchanges records with.
CREATE TABLE external_system (
    id uuid PRIMARY KEY,
    code text NOT NULL UNIQUE CHECK (code ~ '^[a-z][a-z0-9_.-]{1,62}$'),
    name text NOT NULL CHECK (name <> ''),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- One key of one record. A record of an entity or a document, by its
-- resource (the entity's name or the document's type). company_id is the
-- record's company, or NULL for a record shared by all companies (an item,
-- a customer). A key is never changed: it is bound once and stays while
-- its record exists. Deleting the record (a draft document, a record of an
-- entity) forgets its keys; nothing else deletes one.
CREATE TABLE external_key (
    id uuid PRIMARY KEY,
    company_id uuid REFERENCES company (id),
    system text NOT NULL REFERENCES external_system (code),
    resource text NOT NULL CHECK (resource <> ''),
    external_id text NOT NULL CHECK (length(external_id) BETWEEN 1 AND 200),
    record_id uuid NOT NULL,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (company_id, system, resource, external_id)
);
CREATE INDEX external_key_record ON external_key (resource, record_id);

CREATE FUNCTION erp_external_key_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('erpcraft.forget_key', true) = 'on' THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'an external key is never changed, and is forgotten only with its record'
        USING ERRCODE = 'check_violation';
END $$;
CREATE TRIGGER external_key_guard BEFORE UPDATE OR DELETE ON external_key
    FOR EACH ROW EXECUTE FUNCTION erp_external_key_guard();
CREATE TRIGGER external_key_no_truncate BEFORE TRUNCATE ON external_key
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();
