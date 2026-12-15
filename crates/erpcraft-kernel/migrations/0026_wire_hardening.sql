-- Wires, hardened.
--
-- A run is claimed, not locked: the row says who runs it and until when,
-- so that no transaction stays open while the wire's command runs. A
-- claim that runs out (a server that stopped) is taken over; the
-- command's idempotency key keeps it from running twice.
ALTER TABLE wire_run ADD COLUMN claim uuid;
ALTER TABLE wire_run ADD COLUMN claimed_until timestamptz;
-- The first event of the chain of wires that led here: one change sets
-- off a bounded number of wire runs in all.
ALTER TABLE wire_run ADD COLUMN root_event_id uuid;
-- The records the event touched, as [resource, id] pairs: who may see the
-- run's event and input is decided by them.
ALTER TABLE wire_run ADD COLUMN subjects jsonb NOT NULL DEFAULT '[]'
    CHECK (jsonb_typeof(subjects) = 'array');
-- The command whose run wrote the event, for an event that touched no
-- record a reader can be checked against: who could run it may see it.
ALTER TABLE wire_run ADD COLUMN source_command text;
CREATE INDEX wire_run_root ON wire_run (root_event_id);
CREATE INDEX wire_run_event ON wire_run (event_id);

-- The cause of the command that asked for approval (a wire, or a
-- subscriber handling an event a wire caused), carried on to the event of
-- the approved run, so that a chain of wires does not start again there.
ALTER TABLE approval_request ADD COLUMN cause jsonb;
