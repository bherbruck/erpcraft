-- Connectors: connections to systems outside, actions defined as data, and
-- the calls made through them. See "Connectors" in ARCHITECTURE.md. A
-- silo-zone module: it names the kernel's tables only.

CREATE TABLE connector_connection (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    -- What the other system is, in a person's words.
    system text NOT NULL CHECK (system <> ''),
    -- Every action's path is added to it.
    base_url text NOT NULL,
    auth_kind text NOT NULL CHECK (auth_kind IN
        ('none', 'basic', 'bearer', 'api_key', 'oauth2_client_credentials')),
    -- What sign-in needs that is not secret: a user name, a header name, a
    -- token URL, a client id, a scope.
    auth_settings jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(auth_settings) = 'object'),
    -- Who looks after it.
    owner_id uuid REFERENCES app_user (id),
    -- A permission a caller needs besides connector:call.
    call_permission text,
    active boolean NOT NULL DEFAULT true,
    -- Requests sent in any minute, at most; none: no limit.
    rate_limit_per_minute integer CHECK (rate_limit_per_minute > 0),
    -- Failures in a row before it counts as failing.
    failure_threshold integer NOT NULL DEFAULT 3 CHECK (failure_threshold > 0),
    -- Health, kept as calls finish.
    last_success_at timestamptz,
    last_failure_at timestamptz,
    last_error text,
    consecutive_failures integer NOT NULL DEFAULT 0,
    failing_since timestamptz,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

-- The connection's credential, sealed by the kernel's secret store. Not an
-- entity: no generic read reaches it.
CREATE TABLE connector_secret (
    connection_id uuid PRIMARY KEY REFERENCES connector_connection (id) ON DELETE CASCADE,
    sealed text NOT NULL,
    updated_by uuid NOT NULL REFERENCES app_user (id),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE connector_action (
    id uuid PRIMARY KEY,
    connection_id uuid NOT NULL REFERENCES connector_connection (id) ON DELETE CASCADE,
    name text NOT NULL CHECK (name <> ''),
    description text,
    method text NOT NULL CHECK (method IN ('GET', 'HEAD', 'POST', 'PUT', 'PATCH', 'DELETE')),
    -- Added to the base URL; {field} is replaced by the input's field.
    path text NOT NULL,
    -- Header name to a template, as the path.
    headers jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(headers) = 'object'),
    -- Query parameter to where its value comes from: {from} or {expr}.
    query jsonb NOT NULL DEFAULT '{}' CHECK (jsonb_typeof(query) = 'object'),
    -- The JSON body, field path to where its value comes from; none: no body.
    body jsonb CHECK (body IS NULL OR jsonb_typeof(body) = 'object'),
    -- The result, field path to where its value comes from in the
    -- response; none: the response's body.
    response jsonb CHECK (response IS NULL OR jsonb_typeof(response) = 'object'),
    timeout_seconds integer NOT NULL DEFAULT 30 CHECK (timeout_seconds BETWEEN 1 AND 120),
    max_attempts integer NOT NULL DEFAULT 5 CHECK (max_attempts BETWEEN 1 AND 20),
    -- A header the call's id is sent in, so the other system can drop a
    -- repeat: then the action is retried whatever its method.
    idempotency_header text,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (connection_id, name)
);

CREATE TABLE connector_call (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    connection_id uuid NOT NULL REFERENCES connector_connection (id) ON DELETE CASCADE,
    action text NOT NULL,
    -- The caller's key: the same key on one connection is one call.
    key text,
    input jsonb NOT NULL,
    -- The request as rendered, without credentials.
    method text NOT NULL,
    url text NOT NULL,
    headers jsonb NOT NULL DEFAULT '{}',
    body jsonb,
    timeout_seconds integer NOT NULL,
    max_attempts integer NOT NULL,
    retryable boolean NOT NULL,
    idempotency_header text,
    response_mapping jsonb,
    status text NOT NULL DEFAULT 'queued' CHECK (status IN
        ('queued', 'sending', 'retrying', 'succeeded', 'failed')),
    attempts integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    -- While sending: until when the sender holds it.
    claimed_until timestamptz,
    sent_at timestamptz,
    status_code integer,
    result jsonb,
    error text,
    -- Why it failed, for what can put it right: 'credentials' when the
    -- other system refused them.
    error_kind text,
    requested_by uuid NOT NULL REFERENCES app_user (id),
    -- What set the call off, when a wire did: carried on by the events the
    -- call publishes, so a chain of wires stays bounded.
    cause jsonb,
    created_at timestamptz NOT NULL DEFAULT now(),
    finished_at timestamptz
);

CREATE UNIQUE INDEX connector_call_key ON connector_call (connection_id, key) WHERE key IS NOT NULL;
CREATE INDEX connector_call_due ON connector_call (next_attempt_at)
    WHERE status IN ('queued', 'retrying', 'sending');
CREATE INDEX connector_call_sent ON connector_call (connection_id, sent_at);
CREATE INDEX connector_call_company ON connector_call (company_id, created_at DESC);
