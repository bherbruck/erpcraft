-- Sending outside the app moves out of the outbox subscriber: the
-- subscriber stores a notification and queues each send; the release job
-- sends them, many at once, with short timeouts.

-- How to check again, before a held or retried message goes out, that the
-- reader may still see it: the published query (approval.get, task.get,
-- comment.get) and its input. A notification about a record is checked by
-- its resource and record_id.
ALTER TABLE notification
    ADD COLUMN check_command text,
    ADD COLUMN check_input jsonb;
CREATE INDEX notification_company ON notification (company_id);
-- For the retention job.
CREATE INDEX notification_created ON notification (created_at);

-- queued: waiting for the release job to send it now. attempted_at: when
-- it was last tried, which counts toward the hourly cap even if it failed.
ALTER TABLE notification_delivery DROP CONSTRAINT notification_delivery_status_check;
ALTER TABLE notification_delivery ADD CONSTRAINT notification_delivery_status_check
    CHECK (status IN ('queued', 'sent', 'held', 'summarized', 'failed', 'skipped'));
ALTER TABLE notification_delivery ADD COLUMN attempted_at timestamptz;
-- A summary may be removed by the retention job before what it carried.
ALTER TABLE notification_delivery DROP CONSTRAINT notification_delivery_summary_id_fkey;
ALTER TABLE notification_delivery ADD CONSTRAINT notification_delivery_summary_id_fkey
    FOREIGN KEY (summary_id) REFERENCES notification_delivery (id) ON DELETE SET NULL;
DROP INDEX notification_delivery_due;
CREATE INDEX notification_delivery_due ON notification_delivery (release_at)
    WHERE status IN ('queued', 'held', 'failed');
CREATE INDEX notification_delivery_summary ON notification_delivery (summary_id)
    WHERE summary_id IS NOT NULL;
CREATE INDEX notification_delivery_created ON notification_delivery (created_at);

-- An address that keeps failing is suspended, and its owner told in the
-- app, until they set it again.
ALTER TABLE notification_channel_binding
    ADD COLUMN failures integer NOT NULL DEFAULT 0,
    ADD COLUMN suspended_at timestamptz;

-- The subscription stays when the person who made it is removed.
ALTER TABLE notification_subscription ALTER COLUMN created_by DROP NOT NULL;
ALTER TABLE notification_subscription DROP CONSTRAINT notification_subscription_created_by_fkey;
ALTER TABLE notification_subscription ADD CONSTRAINT notification_subscription_created_by_fkey
    FOREIGN KEY (created_by) REFERENCES app_user (id) ON DELETE SET NULL;
CREATE INDEX notification_subscription_company ON notification_subscription (company_id);

-- Each notification.send, for the limit per sender.
CREATE TABLE notification_send (
    id uuid PRIMARY KEY,
    sent_by uuid NOT NULL REFERENCES app_user (id) ON DELETE CASCADE,
    recipients integer NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX notification_send_recent ON notification_send (sent_by, created_at);
