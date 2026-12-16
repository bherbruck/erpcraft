-- Comments: one conversation on any record. See "Tasks and comments" in
-- ARCHITECTURE.md. A silo-zone module: it names the kernel's tables only.

CREATE TABLE comment (
    id uuid PRIMARY KEY,
    -- The record: an entity or a document type and an id. Whoever may
    -- read the record reads its comments.
    resource text NOT NULL,
    record_id uuid NOT NULL,
    -- The record's company, when it has one.
    company_id uuid REFERENCES company (id),
    -- The comment this one answers.
    parent_id uuid REFERENCES comment (id),
    -- The person who wrote it, and the device they wrote it at.
    author_id uuid NOT NULL REFERENCES app_user (id),
    device_id uuid REFERENCES app_user (id),
    body text NOT NULL CHECK (body <> '' AND length(body) <= 10000),
    -- The users it mentions.
    mentions uuid[] NOT NULL DEFAULT '{}',
    -- A question waits for an answer until it is marked resolved.
    question boolean NOT NULL DEFAULT false,
    resolved_by uuid REFERENCES app_user (id),
    resolved_at timestamptz,
    -- The task made from it, when the tasks module made one.
    task_id uuid,
    -- Removed comments are kept, hidden.
    removed_by uuid REFERENCES app_user (id),
    removed_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX comment_record ON comment (resource, record_id, created_at);
CREATE INDEX comment_mentions ON comment USING gin (mentions);

-- Who hears of new comments on a record.
CREATE TABLE comment_follower (
    resource text NOT NULL,
    record_id uuid NOT NULL,
    user_id uuid NOT NULL REFERENCES app_user (id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (resource, record_id, user_id)
);
