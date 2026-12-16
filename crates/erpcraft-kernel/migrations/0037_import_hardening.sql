-- Imports, hardened.
--
-- `stopped`: the import stopped on its own because the person it runs as
-- can no longer run it (signed out for good, deactivated, or without
-- import:run any more); `error` says why. Check or run it again to go on.
ALTER TABLE import_job DROP CONSTRAINT import_job_state_check;
ALTER TABLE import_job ADD CONSTRAINT import_job_state_check
    CHECK (state IN ('ready', 'checking', 'checked', 'running', 'paused', 'done',
                     'cancelled', 'failed', 'stopped'));

-- A unit whose command committed but one of whose `then` commands failed:
-- the first `then` command still to run, and what the unit's command did
-- (`created`, `updated`, `existing`). Running the unit again runs only the
-- `then` commands from there, on `record_id`, and never its command again.
ALTER TABLE import_row ADD COLUMN then_from integer CHECK (then_from >= 0);
ALTER TABLE import_row ADD COLUMN then_status text
    CHECK (then_status IN ('created', 'updated', 'existing'));
