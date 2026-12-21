-- Push: the key a device token's digest is made with, one for the
-- installation, random and sealed by the kernel's secret store, so the
-- digest says nothing to someone who reads only the database.
CREATE TABLE notification_push_key (
    id integer PRIMARY KEY CHECK (id = 1),
    key_sealed text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now()
);
