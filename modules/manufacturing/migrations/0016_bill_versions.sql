-- Bills in force: a bill of materials holds from one day to another
-- (valid_from, valid_to, both days included; open on a side left empty)
-- and, optionally, at one site only. Versions of a bill form a chain: a
-- new version names the bill it supersedes, makes the same product, and
-- takes the next version number of the chain. Releasing a production
-- order takes the version of its bill's chain in force on the order's
-- date at its warehouse's site; a released order keeps the copy it took.
-- A bill with no dates and no site, as every bill before, is always in
-- force.

ALTER TABLE bom
    ADD COLUMN valid_from date,
    ADD COLUMN valid_to date,
    ADD COLUMN site_id uuid REFERENCES site (id),
    ADD COLUMN supersedes_id uuid REFERENCES bom (id),
    ADD COLUMN chain_id uuid,
    ADD COLUMN version integer NOT NULL DEFAULT 1 CHECK (version > 0),
    ADD CONSTRAINT bom_validity CHECK (valid_to IS NULL OR valid_from IS NULL OR valid_to >= valid_from);

UPDATE bom SET chain_id = id;
ALTER TABLE bom ALTER COLUMN chain_id SET NOT NULL;
CREATE UNIQUE INDEX bom_chain_version ON bom (chain_id, version);
CREATE INDEX bom_in_force ON bom (item_id) WHERE active;

-- A new bill starts a chain of its own; a version takes its chain from the
-- bill it supersedes, which must make the same product. Where a bill sits
-- in its chain never changes.
CREATE FUNCTION bom_version_chain() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    parent bom%ROWTYPE;
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF NEW.supersedes_id IS DISTINCT FROM OLD.supersedes_id
           OR NEW.chain_id <> OLD.chain_id OR NEW.version <> OLD.version THEN
            RAISE EXCEPTION 'which bill a version supersedes cannot change; create a new version instead'
                USING ERRCODE = 'check_violation';
        END IF;
        RETURN NEW;
    END IF;
    IF NEW.supersedes_id IS NULL THEN
        NEW.chain_id := NEW.id;
        NEW.version := 1;
        RETURN NEW;
    END IF;
    SELECT * INTO parent FROM bom WHERE id = NEW.supersedes_id FOR UPDATE;
    IF parent.item_id <> NEW.item_id THEN
        RAISE EXCEPTION 'a new version of a bill of materials makes the same product'
            USING ERRCODE = 'check_violation';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtextextended('bom_chain:' || parent.chain_id::text, 0));
    NEW.chain_id := parent.chain_id;
    SELECT max(version) + 1 INTO NEW.version FROM bom WHERE chain_id = parent.chain_id;
    RETURN NEW;
END $$;
CREATE TRIGGER bom_version_chain BEFORE INSERT OR UPDATE ON bom
    FOR EACH ROW EXECUTE FUNCTION bom_version_chain();
