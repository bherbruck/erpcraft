-- A reminder or escalation whose crew or shift no longer exists is not
-- tried again every ten minutes forever: it stops, with a note on the
-- task, until the task goes to someone else. The column holds the crew or
-- shift it stopped for, so a reassignment starts it again by itself.
ALTER TABLE task ADD COLUMN remind_stopped_for uuid;
ALTER TABLE task ADD COLUMN escalate_stopped_for uuid;
