-- Attachments, the acting person, and live updates.
--
-- Nothing here changes an existing row: columns are added without a
-- default, and the triggers apply to rows written from now on.

-- --------------------------------------------------------- acting person

-- The person a shared device (a service principal) acted for, when it
-- named one. user_id stays the device: it is who signed in. NULL for every
-- row written before this column existed, and for a caller that named no
-- one. Adding a column updates no row, so the immutability trigger does
-- not fire.
ALTER TABLE audit_log ADD COLUMN acting_user_id uuid REFERENCES app_user (id);
CREATE INDEX audit_log_acting ON audit_log (acting_user_id, at)
    WHERE acting_user_id IS NOT NULL;

-- A client whose policy says so changes nothing unless it names the person
-- it acts for. NULL: no such requirement.
ALTER TABLE client_policy ADD COLUMN require_acting_person boolean;

-- ---------------------------------------------------------- live updates

-- The audit record of the command that wrote an event, for the records it
-- touched (audit_subject): a live update is shown only to someone who may
-- read one of them. NULL for events written before, and for events of no
-- command.
ALTER TABLE outbox_event ADD COLUMN audit_id uuid;

-- The link is made here, not by every writer of events. A command writes
-- its audit record and then its event, in one transaction: the audit
-- record's id is remembered for the transaction, and an event written
-- after it takes it. An event a module publishes while the command runs,
-- before the audit record exists, is remembered instead, and linked when
-- the audit record is written. Both settings are local to the transaction.
CREATE FUNCTION erp_outbox_audit_link() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    audit text := current_setting('erpcraft.audit_id', true);
BEGIN
    IF NEW.audit_id IS NULL THEN
        IF audit IS NOT NULL AND audit <> '' THEN
            NEW.audit_id := audit::uuid;
        ELSE
            PERFORM set_config('erpcraft.unlinked_events',
                concat_ws(',', nullif(current_setting('erpcraft.unlinked_events', true), ''),
                          NEW.id::text),
                true);
        END IF;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER outbox_event_audit_link BEFORE INSERT ON outbox_event
    FOR EACH ROW EXECUTE FUNCTION erp_outbox_audit_link();

CREATE FUNCTION erp_audit_outbox_link() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    waiting text := current_setting('erpcraft.unlinked_events', true);
BEGIN
    IF NEW.outcome = 'ok' THEN
        PERFORM set_config('erpcraft.audit_id', NEW.id::text, true);
        IF waiting IS NOT NULL AND waiting <> '' THEN
            UPDATE outbox_event SET audit_id = NEW.id
            WHERE id = ANY (string_to_array(waiting, ',')::uuid[]) AND audit_id IS NULL;
            PERFORM set_config('erpcraft.unlinked_events', '', true);
        END IF;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER audit_log_outbox_link AFTER INSERT ON audit_log
    FOR EACH ROW EXECUTE FUNCTION erp_audit_outbox_link();

-- ----------------------------------------------------------- attachments

-- A file on a record of an entity or a document: a photo, a drawing, a
-- program. The bytes are a payload on the channel 'attachment' (a name
-- no module can declare, as a module's channels are named
-- '<module>.<name>'), kept once per company however many records show
-- them. A link is never changed but to remove it; removing hides it.
CREATE TABLE attachment (
    id uuid PRIMARY KEY,
    -- An entity name or a document type.
    resource text NOT NULL CHECK (resource ~ '^[a-z][a-z0-9_]{0,62}$'),
    record_id uuid NOT NULL,
    -- The record's company when it was attached; NULL for a record shared
    -- by all companies.
    company_id uuid REFERENCES company (id),
    -- NULL once the bytes were purged, which only a removed link allows.
    payload_id uuid REFERENCES payload (id),
    name text NOT NULL CHECK (name <> '' AND char_length(name) <= 255),
    -- What the file is, in the caller's words: photo, drawing, program.
    kind text CHECK (kind ~ '^[a-z][a-z0-9_]{0,39}$'),
    -- As the caller gave it for this link: the same bytes are kept once.
    media_type text CHECK (char_length(media_type) <= 255),
    added_by uuid NOT NULL REFERENCES app_user (id),
    added_at timestamptz NOT NULL DEFAULT now(),
    removed_by uuid REFERENCES app_user (id),
    removed_at timestamptz,
    CHECK ((removed_at IS NULL) = (removed_by IS NULL)),
    CHECK (payload_id IS NOT NULL OR removed_at IS NOT NULL)
);
CREATE INDEX attachment_record ON attachment (resource, record_id, added_at);
CREATE INDEX attachment_payload ON attachment (payload_id) WHERE payload_id IS NOT NULL;

-- A link is removed once, and its bytes are let go of once it is removed
-- (by attachment.purge, which sets erpcraft.purge_payload). Nothing else
-- about it changes, and it is never deleted: the record's history keeps it.
CREATE FUNCTION erp_attachment_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE'
       AND (NEW.id, NEW.resource, NEW.record_id, NEW.company_id, NEW.name, NEW.kind,
            NEW.media_type, NEW.added_by, NEW.added_at)
           IS NOT DISTINCT FROM
           (OLD.id, OLD.resource, OLD.record_id, OLD.company_id, OLD.name, OLD.kind,
            OLD.media_type, OLD.added_by, OLD.added_at)
       AND (
            (OLD.removed_at IS NULL AND NEW.removed_at IS NOT NULL
             AND NEW.payload_id IS NOT DISTINCT FROM OLD.payload_id)
         OR (OLD.removed_at IS NOT NULL AND NEW.removed_at = OLD.removed_at
             AND NEW.removed_by = OLD.removed_by AND NEW.payload_id IS NULL
             AND current_setting('erpcraft.purge_payload', true) = 'on')
       ) THEN
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'an attachment is only ever removed, and its bytes let go of once removed'
        USING ERRCODE = 'check_violation';
END $$;
CREATE TRIGGER attachment_guard BEFORE UPDATE OR DELETE ON attachment
    FOR EACH ROW EXECUTE FUNCTION erp_attachment_guard();
CREATE TRIGGER attachment_no_truncate BEFORE TRUNCATE ON attachment
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();

-- The payload guard as before, and one more way out: the bytes of
-- attachments, by attachment.purge, once no link shows them. The foreign
-- key from attachment keeps any payload a link still points to.
CREATE OR REPLACE FUNCTION erp_payload_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('erpcraft.purge_payload', true) = 'on'
       AND (OLD.company_id IS NULL OR OLD.channel = 'attachment') THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'a payload never changes and is deleted only by payload.purge'
        USING ERRCODE = 'check_violation';
END $$;
