-- Notices: short plain-text messages to a person with an account, such as
-- a notification, sent through the company's SMTP server. Not a relay:
-- the address is always the person's own, read from their account when
-- the notice is queued. The text is kept until it is sent or given up and
-- then removed after a while; its SHA-256 stays, as the audit log keeps it.
CREATE TABLE mail_notice (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    user_id uuid NOT NULL REFERENCES app_user (id),
    to_address text NOT NULL,
    subject text NOT NULL CHECK (subject <> ''),
    -- Null once purged.
    body text,
    body_sha256 text NOT NULL,
    status text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'sent', 'failed')),
    attempts integer NOT NULL DEFAULT 0,
    last_error text,
    message_id text NOT NULL UNIQUE,
    sent_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    sent_at timestamptz,
    purged_at timestamptz
);
-- For the hourly limit per company, and the purge.
CREATE INDEX mail_notice_company_recent ON mail_notice (company_id, created_at);
CREATE INDEX mail_notice_unpurged ON mail_notice (created_at) WHERE body IS NOT NULL;
