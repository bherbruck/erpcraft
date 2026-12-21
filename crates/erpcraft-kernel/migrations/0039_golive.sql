-- Going live with imports: undoing a run, duplicate suggestions, and
-- practice companies. See `crate::import`.

-- An import can be undone: `undoing` while its rows are taken back,
-- `undone` once they are.
ALTER TABLE import_job DROP CONSTRAINT import_job_state_check;
ALTER TABLE import_job ADD CONSTRAINT import_job_state_check
    CHECK (state IN ('ready', 'checking', 'checked', 'running', 'paused', 'done',
                     'cancelled', 'failed', 'stopped', 'undoing', 'undone'));
ALTER TABLE import_job DROP CONSTRAINT import_job_phase_check;
ALTER TABLE import_job ADD CONSTRAINT import_job_phase_check
    CHECK (phase IN ('check', 'run', 'undo'));
DROP INDEX import_job_work;
CREATE INDEX import_job_work ON import_job (created_at)
    WHERE state IN ('checking', 'running', 'undoing');

-- What a run did to each unit's record, kept so that it can be undone:
-- `made` once a run created the record (whatever later runs did to it);
-- `resource`, the entity or document type it is of; for a record a run
-- changed, `before`, the record as it was before the first change, the
-- fields the change sent (`changed`), and the version the last change
-- left it at (`after_version`): a record changed since is not restored.
ALTER TABLE import_row ADD COLUMN made boolean NOT NULL DEFAULT false;
ALTER TABLE import_row ADD COLUMN resource text;
ALTER TABLE import_row ADD COLUMN before jsonb;
ALTER TABLE import_row ADD COLUMN changed jsonb;
ALTER TABLE import_row ADD COLUMN after_version text;
-- What undoing the unit came to, and why it failed.
ALTER TABLE import_row ADD COLUMN undo text CHECK (undo IN ('undone', 'failed'));
ALTER TABLE import_row ADD COLUMN undo_errors jsonb;
-- What the last check found the unit may duplicate: records that exist
-- and other units of the file, with the reasons. Suggestions only.
ALTER TABLE import_row ADD COLUMN duplicates jsonb;

-- A practice company: one to rehearse a cutover in, which
-- `import.practice_wipe` empties so that the rehearsal can be repeated.
-- It is marked when it is created and never afterwards: a company in use
-- cannot become one that may be wiped.
ALTER TABLE company ADD COLUMN practice boolean NOT NULL DEFAULT false;

CREATE FUNCTION erp_company_practice_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.practice IS DISTINCT FROM OLD.practice THEN
        RAISE EXCEPTION 'whether a company is a practice company is set when it is created'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER company_practice_guard BEFORE UPDATE ON company
    FOR EACH ROW EXECUTE FUNCTION erp_company_practice_guard();
