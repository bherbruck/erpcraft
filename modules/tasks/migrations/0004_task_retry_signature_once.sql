-- A reminder or escalation whose people could not be learnt (crews and
-- shifts could not be asked about) is not taken as sent: it is tried again
-- from this time.
ALTER TABLE task ADD COLUMN remind_retry_at timestamptz;
ALTER TABLE task ADD COLUMN escalate_retry_at timestamptz;

-- An image is the drawing of one signature only.
CREATE UNIQUE INDEX task_signature_attachment ON task_signature (attachment_id);
