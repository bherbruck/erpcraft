-- The acting person, carried where batch 2 left them out: approval
-- requests, idempotency keys, and the link from an event to its command.
--
-- No existing row changes meaning: a request or a key written before
-- this names no person (NULL), as a caller who named no one does, and
-- keeps working as it did.

-- ------------------------------------------------------ approval requests

-- The person a shared device acted for when it asked, and the scopes of
-- the person's credential. The approved run is again the device acting
-- for that person, capped by both credentials; and neither the device nor
-- the person decides the request.
ALTER TABLE approval_request ADD COLUMN acting_user_id uuid REFERENCES app_user (id);
ALTER TABLE approval_request ADD COLUMN acting_scopes jsonb;

-- -------------------------------------------------------- idempotency keys

-- A key belongs to the caller: the device and the person at it. Two
-- people at one device do not share keys, so one cannot replay what the
-- other ran. A key written before names no person, as one written by a
-- device alone, and replays as it did.
ALTER TABLE idempotency_key
    ADD COLUMN acting_user_id uuid REFERENCES app_user (id) ON DELETE CASCADE;
ALTER TABLE idempotency_key DROP CONSTRAINT idempotency_key_pkey;
ALTER TABLE idempotency_key ADD CONSTRAINT idempotency_key_caller
    UNIQUE NULLS NOT DISTINCT (user_id, acting_user_id, key);

-- ------------------------------------------------- events and their audit

-- An event takes the audit record written before it in the transaction,
-- and the link is then used up: an event written after it (by the command
-- that approved another, once the approved run is on record) waits for the
-- next audit record, its own command's, instead of taking the run's.
CREATE OR REPLACE FUNCTION erp_outbox_audit_link() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    audit text := current_setting('erpcraft.audit_id', true);
BEGIN
    IF NEW.audit_id IS NULL THEN
        IF audit IS NOT NULL AND audit <> '' THEN
            NEW.audit_id := audit::uuid;
            PERFORM set_config('erpcraft.audit_id', '', true);
        ELSE
            PERFORM set_config('erpcraft.unlinked_events',
                concat_ws(',', nullif(current_setting('erpcraft.unlinked_events', true), ''),
                          NEW.id::text),
                true);
        END IF;
    END IF;
    RETURN NEW;
END $$;
