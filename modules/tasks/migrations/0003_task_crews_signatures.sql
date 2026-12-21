-- Tasks for a crew or for whoever is on a shift, and signatures.
--
-- signature.attachment_id references the kernel attachment table (kernel 24).
-- erpcraft:requires kernel 24
--
-- A crew and a shift are kept by another module (a workforce module),
-- asked by command name: the ids are kept here without a reference, and a
-- task whose crew or shift is gone reaches nobody until it is reassigned.
ALTER TABLE task
    ADD COLUMN assignee_crew_id uuid,
    ADD COLUMN assignee_shift_id uuid;

-- A task goes to exactly one of a person, a role, a crew and a shift.
DO $$
DECLARE
    name text;
BEGIN
    FOR name IN
        SELECT conname FROM pg_constraint
        WHERE conrelid = 'task'::regclass AND contype = 'c'
          AND pg_get_constraintdef(oid) LIKE '%assignee_id IS NOT NULL%'
    LOOP
        EXECUTE format('ALTER TABLE task DROP CONSTRAINT %I', name);
    END LOOP;
END $$;
ALTER TABLE task ADD CONSTRAINT task_one_assignee
    CHECK (num_nonnulls(assignee_id, assignee_role_id, assignee_crew_id, assignee_shift_id) = 1);

CREATE INDEX task_crew ON task (assignee_crew_id) WHERE assignee_crew_id IS NOT NULL;
CREATE INDEX task_shift ON task (assignee_shift_id) WHERE assignee_shift_id IS NOT NULL;

-- A signature a task was completed with: the person who signed (never a
-- program), the name they typed, the image they drew (an attachment on the
-- task's record) and when. Kept as it was made: never changed, never
-- removed.
CREATE TABLE task_signature (
    id uuid PRIMARY KEY,
    task_id uuid NOT NULL REFERENCES task (id),
    company_id uuid NOT NULL REFERENCES company (id),
    -- The person who signed: the person at the device, or the user.
    signer_id uuid NOT NULL REFERENCES app_user (id),
    -- The device they signed on, when they signed at one.
    device_id uuid REFERENCES app_user (id),
    typed_name text NOT NULL CHECK (typed_name <> '' AND length(typed_name) <= 200),
    attachment_id uuid NOT NULL REFERENCES attachment (id),
    -- What the signature says, as the task asked for it ("received in
    -- good order").
    meaning text,
    resource text NOT NULL,
    record_id uuid NOT NULL,
    signed_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX task_signature_task ON task_signature (task_id);
CREATE INDEX task_signature_record ON task_signature (resource, record_id);
CREATE TRIGGER task_signature_immutable BEFORE UPDATE OR DELETE ON task_signature
    FOR EACH ROW EXECUTE FUNCTION erp_immutable();
CREATE TRIGGER task_signature_no_truncate BEFORE TRUNCATE ON task_signature
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();
