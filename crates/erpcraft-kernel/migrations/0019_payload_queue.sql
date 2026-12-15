-- Payloads: files received as they came (an import, a statement, a
-- partner's message), kept byte for byte with their hash. A payload
-- belongs to a channel a module declares (Module::payload_channels); there
-- is no store for anything else. The same bytes on the same channel are
-- one payload: per company, or per sender while no company is known.
CREATE TABLE payload (
    id uuid PRIMARY KEY,
    channel text NOT NULL,
    company_id uuid REFERENCES company (id),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    size int NOT NULL CHECK (size >= 0),
    content bytea NOT NULL CHECK (octet_length(content) = size),
    media_type text CHECK (char_length(media_type) <= 255),
    filename text CHECK (char_length(filename) <= 255),
    -- Free text: the transport's reference, the sender's name.
    source text CHECK (char_length(source) <= 255),
    received_by uuid NOT NULL REFERENCES app_user (id),
    received_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX payload_repeat_company ON payload (channel, company_id, sha256)
    WHERE company_id IS NOT NULL;
CREATE UNIQUE INDEX payload_repeat_sender ON payload (channel, received_by, sha256)
    WHERE company_id IS NULL;
CREATE INDEX payload_received ON payload (channel, received_at);

-- A payload never changes. It is deleted only by payload.purge, which
-- sets erpcraft.purge_payload for its transaction, and only when it
-- belongs to no company (nothing was done with it for anyone); a payload a
-- queue item points to is kept by the foreign key.
CREATE FUNCTION erp_payload_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('erpcraft.purge_payload', true) = 'on'
       AND OLD.company_id IS NULL THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'a payload never changes and is deleted only by payload.purge'
        USING ERRCODE = 'check_violation';
END $$;
CREATE TRIGGER payload_guard BEFORE UPDATE OR DELETE ON payload
    FOR EACH ROW EXECUTE FUNCTION erp_payload_guard();
CREATE TRIGGER payload_no_truncate BEFORE TRUNCATE ON payload
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();

-- Queue items: something a person must look at, in a queue a module
-- declares (Module::queues): a row that could not be imported, a message
-- nobody could route. A module opens an item under its own key; opening
-- it again reopens it with fresh findings.
CREATE TABLE queue_item (
    id uuid PRIMARY KEY,
    queue text NOT NULL,
    -- The module's key for what the item is about, such as a payload and
    -- a row in it.
    key text NOT NULL CHECK (key <> '' AND char_length(key) <= 500),
    company_id uuid REFERENCES company (id),
    state text NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'resolved', 'dismissed')),
    severity text NOT NULL CHECK (severity IN ('info', 'warning', 'error')),
    title text NOT NULL CHECK (title <> ''),
    -- [{severity, code, line, message}]
    findings jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(findings) = 'array'),
    -- Commands that may settle it, as suggestions: [{command, why, input}].
    resolve jsonb NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(resolve) = 'array'),
    subject_resource text,
    subject_id uuid,
    payload_id uuid REFERENCES payload (id),
    assigned_to uuid REFERENCES app_user (id),
    opened_by uuid NOT NULL REFERENCES app_user (id),
    opened_at timestamptz NOT NULL DEFAULT now(),
    closed_by uuid REFERENCES app_user (id),
    closed_at timestamptz,
    reason text,
    UNIQUE (queue, key),
    CHECK ((state = 'open') = (closed_at IS NULL))
);
CREATE INDEX queue_item_open ON queue_item (queue, company_id, opened_at) WHERE state = 'open';
CREATE INDEX queue_item_payload ON queue_item (payload_id) WHERE payload_id IS NOT NULL;
