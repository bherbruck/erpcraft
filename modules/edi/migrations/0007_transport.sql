-- Phase 5: SFTP. How files travel to and from a partner, unattended.
--
-- A transport is a mailbox: a host, the account on it, the host key it
-- must show, and where files come in and go out. One transport may carry
-- several partners (a VAN's mailbox carries every partner on that VAN).
-- What a file read from it says is taken only from a partner of that
-- transport.
CREATE TABLE edi_transport (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code ~ '^[A-Za-z0-9_.-]{1,40}$'),
    name text NOT NULL CHECK (name <> ''),
    kind text NOT NULL CHECK (kind IN ('manual', 'sftp')),
    host text CHECK (host <> ''),
    port integer NOT NULL DEFAULT 22 CHECK (port BETWEEN 1 AND 65535),
    username text CHECK (username <> ''),
    -- The SHA-256 fingerprint of the host key, as OpenSSH writes it
    -- (SHA256:<base64>). A host that shows another key is refused.
    host_key_sha256 text CHECK (host_key_sha256 ~ '^SHA256:[A-Za-z0-9+/]{43}=?$'),
    inbound_dir text NOT NULL DEFAULT '.' CHECK (inbound_dir <> ''),
    outbound_dir text NOT NULL DEFAULT '.' CHECK (outbound_dir <> ''),
    -- Which files of the inbound directory are ours to read: a glob with
    -- * and ?. A mailbox shared with others usually names a prefix.
    inbound_pattern text NOT NULL DEFAULT '*' CHECK (inbound_pattern <> ''),
    -- The name a file is written under: {control} (the interchange control
    -- number), {partner} (its code), {id} (the interchange's id).
    outbound_name text NOT NULL DEFAULT '{partner}_{control}.edi' CHECK (outbound_name <> ''),
    -- What becomes of a file once it is stored: deleted, renamed with
    -- `.processed` after its name, or left where it is (a mailbox that
    -- removes what was read by itself).
    after_read text NOT NULL DEFAULT 'delete' CHECK (after_read IN ('delete', 'rename', 'leave')),
    poll_minutes integer NOT NULL DEFAULT 15 CHECK (poll_minutes BETWEEN 1 AND 1440),
    -- Whom the poller and the sender act as: their permissions, their name
    -- in the audit log. Without one, nothing runs by itself.
    run_as_user_id uuid REFERENCES app_user (id),
    active boolean NOT NULL DEFAULT true,
    last_polled_at timestamptz,
    last_error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code),
    CHECK (kind = 'manual' OR (host IS NOT NULL AND username IS NOT NULL
                               AND host_key_sha256 IS NOT NULL))
);

-- The password or private key of a transport: not an entity, never read
-- back by any command.
CREATE TABLE edi_transport_secret (
    transport_id uuid PRIMARY KEY REFERENCES edi_transport (id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('password', 'private_key')),
    secret text NOT NULL CHECK (secret <> ''),
    updated_at timestamptz NOT NULL DEFAULT now()
);

ALTER TABLE edi_partner ADD COLUMN transport_id uuid REFERENCES edi_transport (id);

CREATE FUNCTION edi_partner_transport_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.transport_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM edi_transport t WHERE t.id = NEW.transport_id AND t.company_id = NEW.company_id
    ) THEN
        RAISE EXCEPTION 'the transport must be one of the company''s'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER edi_partner_transport BEFORE INSERT OR UPDATE OF transport_id, company_id
    ON edi_partner FOR EACH ROW EXECUTE FUNCTION edi_partner_transport_check();

-- Which transport carried an interchange, and for one to send, how its
-- delivery goes: tried `attempts` times, next at `next_attempt_at`.
ALTER TABLE edi_interchange DROP CONSTRAINT edi_interchange_transport_check;
ALTER TABLE edi_interchange ADD CONSTRAINT edi_interchange_transport_check
    CHECK (transport IN ('manual', 'sftp'));
ALTER TABLE edi_interchange
    ADD COLUMN transport_id uuid REFERENCES edi_transport (id),
    ADD COLUMN attempts integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    ADD COLUMN next_attempt_at timestamptz,
    ADD COLUMN last_error text;
CREATE INDEX edi_interchange_to_send ON edi_interchange (next_attempt_at)
    WHERE direction = 'out' AND state = 'ready';
