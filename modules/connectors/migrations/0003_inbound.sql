-- Connectors: events another system sends in. See "Connectors" in
-- ARCHITECTURE.md.

-- How a connection takes events: how a request is checked (an HMAC of the
-- body, an HMAC that also covers the time, or a token in a header) with a
-- secret sealed by the kernel's secret store; where the event's own id is
-- read; and the one command it runs, as a service principal, capped by
-- the scopes of whoever set it up.
CREATE TABLE connector_inbound (
    connection_id uuid PRIMARY KEY REFERENCES connector_connection (id) ON DELETE CASCADE,
    verify text NOT NULL CHECK (verify IN ('hmac_sha256', 'hmac_sha256_timestamped', 'token')),
    -- The header the signature or the token is in.
    signature_header text NOT NULL,
    -- Before the signature in the header: 'sha256='.
    signature_prefix text NOT NULL DEFAULT '',
    -- For hmac_sha256_timestamped: the header with the time, and how far
    -- from now it may be.
    timestamp_header text,
    tolerance_seconds integer NOT NULL DEFAULT 300 CHECK (tolerance_seconds BETWEEN 10 AND 3600),
    secret_sealed text NOT NULL,
    -- Where the event's id is: 'body.id', 'headers.x-event-id'.
    event_id_from text,
    command text NOT NULL,
    -- The command's fixed input, and the mapping from the event onto it.
    input jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(input) = 'object'),
    mapping jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(mapping) = 'object'),
    run_as uuid NOT NULL REFERENCES app_user (id),
    scopes jsonb,
    active boolean NOT NULL DEFAULT true,
    created_by uuid NOT NULL REFERENCES app_user (id),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((verify = 'hmac_sha256_timestamped') = (timestamp_header IS NOT NULL))
);

-- Every request that reached a connection's inbound URL, as it came,
-- refused ones too: what was sent, whether it verified, and what it ran.
CREATE TABLE connector_event (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    connection_id uuid NOT NULL REFERENCES connector_connection (id) ON DELETE CASCADE,
    -- The sender's id for the event, when the connection says where it is.
    event_id text,
    -- received: verified, waiting to run; running; done: its command ran;
    -- failed: its command was refused (a delivery again runs it again);
    -- refused: the signature or token did not verify, or was stale or
    -- seen before; duplicate: an event id already taken.
    status text NOT NULL CHECK (status IN
        ('received', 'running', 'done', 'failed', 'refused', 'duplicate')),
    -- Why it was refused or failed, in plain words.
    error text,
    -- The request: headers (signature and token headers left out), query,
    -- the body as text (at most 1 MiB), and where it came from.
    headers jsonb NOT NULL DEFAULT '{}',
    query jsonb NOT NULL DEFAULT '[]',
    body text NOT NULL DEFAULT '',
    address text,
    -- The command run, its input and what it answered.
    command text,
    input jsonb,
    output jsonb,
    attempts integer NOT NULL DEFAULT 0,
    -- The first event of this id, for a duplicate.
    duplicate_of uuid REFERENCES connector_event (id) ON DELETE SET NULL,
    received_at timestamptz NOT NULL DEFAULT now(),
    -- When its command last started: a run left 'running' this long ago
    -- by a server that stopped is taken up again by the next delivery.
    started_at timestamptz,
    finished_at timestamptz
);
-- One event of an id per connection runs.
CREATE UNIQUE INDEX connector_event_once ON connector_event (connection_id, event_id)
    WHERE event_id IS NOT NULL AND status NOT IN ('refused', 'duplicate');
CREATE INDEX connector_event_connection ON connector_event (connection_id, received_at DESC);
CREATE INDEX connector_event_received ON connector_event (received_at);

-- A timestamped signature is taken once: its digest is kept until twice
-- the tolerance has passed.
CREATE TABLE connector_inbound_nonce (
    connection_id uuid NOT NULL REFERENCES connector_connection (id) ON DELETE CASCADE,
    digest text NOT NULL,
    seen_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (connection_id, digest)
);
CREATE INDEX connector_inbound_nonce_seen ON connector_inbound_nonce (seen_at);
