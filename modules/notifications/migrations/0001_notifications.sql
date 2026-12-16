-- Notifications: telling a person something they should know, on the
-- channels they chose, never more often than they allow, and never what
-- they may not see.

-- One message to one person. The in-app inbox is this table; the other
-- channels are recorded in notification_delivery.
CREATE TABLE notification (
    id uuid PRIMARY KEY,
    user_id uuid NOT NULL REFERENCES app_user (id) ON DELETE CASCADE,
    company_id uuid REFERENCES company (id) ON DELETE CASCADE,
    -- The event that set it off (an outbox topic), or `notification.send`.
    topic text NOT NULL,
    -- event: about a change; security: about the person's own account,
    -- never held back.
    kind text NOT NULL DEFAULT 'event' CHECK (kind IN ('event', 'security')),
    priority text NOT NULL CHECK (priority IN ('low', 'normal', 'high', 'urgent')),
    title text NOT NULL CHECK (title <> ''),
    body text NOT NULL DEFAULT '',
    -- What it is about, only when the person may read it.
    resource text,
    record_id uuid,
    -- Where in the app to look: a path, never a credential.
    link text,
    -- Buttons: [{key, label, command, input}]. Run with notification.act,
    -- by the person it was sent to, once, until expires_at.
    actions jsonb NOT NULL DEFAULT '[]',
    actions_expire_at timestamptz,
    -- The outbox event it came from. Not a reference: events are cleaned
    -- up long before notifications are.
    event_id uuid,
    read_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    -- An event tells a person once, however often it is handed over.
    UNIQUE (event_id, user_id)
);
CREATE INDEX notification_inbox ON notification (user_id, created_at DESC);
CREATE INDEX notification_unread ON notification (user_id) WHERE read_at IS NULL;

-- Which buttons were used, and what they ran.
CREATE TABLE notification_action_run (
    notification_id uuid NOT NULL REFERENCES notification (id) ON DELETE CASCADE,
    action_key text NOT NULL,
    ran_at timestamptz NOT NULL DEFAULT now(),
    output jsonb,
    PRIMARY KEY (notification_id, action_key)
);

-- Where a person is reached on a channel that needs an address of its
-- own: a phone number, a chat webhook URL. Email uses the account's
-- address. A URL may itself be a credential, so this table is not an
-- entity and is written only by channel_binding.set, which is sensitive.
CREATE TABLE notification_channel_binding (
    user_id uuid NOT NULL REFERENCES app_user (id) ON DELETE CASCADE,
    channel text NOT NULL CHECK (channel IN ('sms', 'webhook', 'teams', 'slack')),
    address text NOT NULL CHECK (address <> ''),
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, channel)
);

-- A person's choices: channels with the lowest priority each carries
-- ({"email": {"min_priority": "high", "daily": false}}), quiet hours in
-- their time zone, when the daily summary goes out, and the most messages
-- a channel carries in an hour.
CREATE TABLE notification_preference (
    user_id uuid PRIMARY KEY REFERENCES app_user (id) ON DELETE CASCADE,
    channels jsonb NOT NULL,
    quiet_start time,
    quiet_end time,
    time_zone text NOT NULL DEFAULT 'UTC',
    summary_at time NOT NULL DEFAULT '08:00',
    hourly_cap integer NOT NULL DEFAULT 20 CHECK (hourly_cap BETWEEN 1 AND 1000),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((quiet_start IS NULL) = (quiet_end IS NULL))
);

-- The same, as a company's default for people who chose nothing.
CREATE TABLE notification_company_default (
    company_id uuid PRIMARY KEY REFERENCES company (id) ON DELETE CASCADE,
    channels jsonb NOT NULL,
    quiet_start time,
    quiet_end time,
    time_zone text NOT NULL DEFAULT 'UTC',
    summary_at time NOT NULL DEFAULT '08:00',
    hourly_cap integer NOT NULL DEFAULT 20 CHECK (hourly_cap BETWEEN 1 AND 1000),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((quiet_start IS NULL) = (quiet_end IS NULL))
);

-- Who hears about what: an event topic (or a prefix ending in `*`), a
-- record (with the records that link to it), or both; for one person, the
-- holders of a role, or the followers of the record the event is about (a
-- follower is a person with a subscription of their own to that record).
CREATE TABLE notification_subscription (
    id uuid PRIMARY KEY,
    -- Only events of this company; null for every company.
    company_id uuid REFERENCES company (id) ON DELETE CASCADE,
    topic text,
    resource text,
    record_id uuid,
    include_linked boolean NOT NULL DEFAULT false,
    user_id uuid REFERENCES app_user (id) ON DELETE CASCADE,
    role_id uuid REFERENCES role (id) ON DELETE CASCADE,
    followers boolean NOT NULL DEFAULT false,
    priority text NOT NULL DEFAULT 'normal'
        CHECK (priority IN ('low', 'normal', 'high', 'urgent')),
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (num_nonnulls(user_id, role_id) + followers::int = 1),
    CHECK (topic IS NOT NULL OR record_id IS NOT NULL),
    CHECK ((resource IS NULL) = (record_id IS NULL))
);
CREATE INDEX notification_subscription_record ON notification_subscription (record_id)
    WHERE record_id IS NOT NULL;
CREATE INDEX notification_subscription_user ON notification_subscription (user_id);

-- The delivery log: one row per notification and channel, which answers
-- "was this person told?". sent: handed to the channel; held: waiting for
-- quiet hours to end, the daily summary or room under the hourly cap;
-- summarized: went out inside the summary `summary_id`; failed: tried and
-- to be tried again at release_at; skipped: the channel could not carry it
-- (no address), with the reason. Nothing is dropped: held rows wait for a
-- summary however long it takes.
CREATE TABLE notification_delivery (
    id uuid PRIMARY KEY,
    notification_id uuid REFERENCES notification (id) ON DELETE CASCADE,
    user_id uuid NOT NULL REFERENCES app_user (id) ON DELETE CASCADE,
    channel text NOT NULL
        CHECK (channel IN ('in_app', 'email', 'sms', 'webhook', 'teams', 'slack')),
    status text NOT NULL
        CHECK (status IN ('sent', 'held', 'summarized', 'failed', 'skipped')),
    -- For held: quiet, daily or cap. For skipped and failed: why.
    reason text,
    -- A summary of held messages has no notification of its own.
    is_summary boolean NOT NULL DEFAULT false,
    summary_id uuid REFERENCES notification_delivery (id),
    attempts integer NOT NULL DEFAULT 0,
    status_code integer,
    duration_ms integer,
    release_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    sent_at timestamptz,
    CHECK (is_summary OR notification_id IS NOT NULL)
);
CREATE INDEX notification_delivery_of ON notification_delivery (notification_id);
CREATE INDEX notification_delivery_person ON notification_delivery (user_id, created_at DESC);
CREATE INDEX notification_delivery_due ON notification_delivery (release_at)
    WHERE status IN ('held', 'failed');
CREATE INDEX notification_delivery_sent ON notification_delivery (user_id, channel, sent_at)
    WHERE status = 'sent';
