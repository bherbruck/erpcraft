-- Push: a person's devices, each with the token a push gateway knows it
-- by, sealed by the kernel's secret store. Messages go through the
-- operator's HTTP push gateway, as text messages go through the SMS one.
CREATE TABLE notification_push_device (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES app_user (id) ON DELETE CASCADE,
    -- ios, android, web or another word the gateway understands.
    platform text NOT NULL CHECK (platform <> ''),
    label text,
    token_sealed text NOT NULL,
    -- A keyed digest of the token, so one device is registered once.
    token_digest text NOT NULL,
    -- The last characters of the token, to recognise it.
    hint text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    last_sent_at timestamptz,
    -- The gateway said the device is gone: nothing more is sent to it.
    disabled_at timestamptz,
    disabled_reason text,
    UNIQUE (user_id, token_digest)
);
CREATE INDEX notification_push_device_user ON notification_push_device (user_id)
    WHERE disabled_at IS NULL;

ALTER TABLE notification_delivery DROP CONSTRAINT notification_delivery_channel_check;
ALTER TABLE notification_delivery ADD CONSTRAINT notification_delivery_channel_check
    CHECK (channel IN ('in_app', 'email', 'sms', 'webhook', 'teams', 'slack', 'push'));
