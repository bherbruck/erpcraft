-- When an idempotency key may be forgotten, for a caller whose client
-- policy keeps its keys longer or shorter than the installation does.
-- NULL: after the installation's retention, counted from created_at, as
-- for every key written before this column existed.
ALTER TABLE idempotency_key ADD COLUMN expires_at timestamptz;
CREATE INDEX idempotency_key_expires ON idempotency_key (expires_at)
    WHERE expires_at IS NOT NULL;
