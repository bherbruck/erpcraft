-- Change events: what a command changed, field by field, with the value
-- before and after (see crates/erpcraft-kernel/src/changes.rs).
--
-- Nothing here changes an existing row: both columns are added without a
-- default and stay NULL for what was written before.

-- Every change a command made: [{resource, id, changes: {field: {before,
-- after}}}]. Shown, like the input, only to holders of audit:read.
ALTER TABLE audit_log ADD COLUMN changes jsonb;

-- The changes of fields some readers may not read, kept beside the event
-- rather than in its payload: a webhook sends the payload as is, and a
-- wire adds those its user may read.
ALTER TABLE outbox_event ADD COLUMN restricted_changes jsonb;
