-- The delivery log: how long the last attempt took, who asked for a
-- delivery to be sent again, and every attempt with the endpoint's answer.

ALTER TABLE webhook_delivery
    -- How long the endpoint took to answer, or to fail, at the last
    -- attempt.
    ADD COLUMN duration_ms integer,
    -- The last time a person asked for it to be sent again, and who.
    ADD COLUMN redelivered_at timestamptz,
    ADD COLUMN redelivered_by uuid REFERENCES app_user (id);

-- One row per attempt, kept as long as the event: what was answered, and
-- how long it took. `manual` marks an attempt a person asked for.
CREATE TABLE webhook_attempt (
    id uuid PRIMARY KEY,
    event_id uuid NOT NULL REFERENCES outbox_event (id) ON DELETE CASCADE,
    webhook_id uuid NOT NULL REFERENCES webhook (id) ON DELETE CASCADE,
    attempted_at timestamptz NOT NULL DEFAULT now(),
    status_code integer,
    error text,
    duration_ms integer NOT NULL,
    manual boolean NOT NULL DEFAULT false
);
CREATE INDEX webhook_attempt_delivery ON webhook_attempt (webhook_id, event_id, attempted_at);
