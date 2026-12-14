-- Phase 6: AS2 (RFC 4130). A transport of kind `as2` is one partner's AS2
-- connection: its URL, the two AS2 identifiers, the partner's
-- certificate (pinned: the signature of what it sends must verify against
-- it, and nothing is fetched to validate it), what we sign, encrypt and
-- compress with, and how the receipt comes back.
ALTER TABLE edi_transport DROP CONSTRAINT edi_transport_kind_check;
ALTER TABLE edi_transport ADD CONSTRAINT edi_transport_kind_check
    CHECK (kind IN ('manual', 'sftp', 'as2'));
ALTER TABLE edi_transport DROP CONSTRAINT edi_transport_check;
ALTER TABLE edi_transport ADD CONSTRAINT edi_transport_check
    CHECK (kind <> 'sftp' OR (host IS NOT NULL AND username IS NOT NULL
                              AND host_key_sha256 IS NOT NULL));

ALTER TABLE edi_transport
    -- Where we POST: an https address, public unless the installation
    -- allows private ones.
    ADD COLUMN as2_url text CHECK (as2_url ~ '^https?://'),
    -- AS2-From of what we send, AS2-To of what the partner sends us.
    ADD COLUMN our_as2_id text CHECK (char_length(our_as2_id) BETWEEN 1 AND 128),
    ADD COLUMN their_as2_id text CHECK (char_length(their_as2_id) BETWEEN 1 AND 128),
    -- The partner's certificates, PEM, one or more (more while it rolls
    -- one over): what it sends must be signed by one of them, and we
    -- encrypt for the one valid longest.
    ADD COLUMN their_certificate text,
    -- sha256, sha384, sha512 (sha1 only with allow_legacy); null: we do
    -- not sign, and the partner need not.
    ADD COLUMN sign_algorithm text CHECK (sign_algorithm IN ('sha1', 'sha256', 'sha384', 'sha512')),
    -- aes128-cbc, aes192-cbc, aes256-cbc; null: we do not encrypt, and the
    -- partner need not.
    ADD COLUMN encrypt_algorithm text
        CHECK (encrypt_algorithm IN ('aes128-cbc', 'aes192-cbc', 'aes256-cbc')),
    ADD COLUMN compress boolean NOT NULL DEFAULT false,
    -- How the partner's receipt (MDN) comes back: in the HTTP response
    -- (sync), posted to us later (async), or not asked for (none).
    ADD COLUMN mdn text NOT NULL DEFAULT 'sync' CHECK (mdn IN ('sync', 'async', 'none')),
    -- Our address for an asynchronous receipt: the public URL of
    -- POST /edi/as2 on this server.
    ADD COLUMN mdn_url text CHECK (mdn_url ~ '^https?://'),
    -- SHA-1 signatures and digests accepted from the partner. 3DES is not
    -- supported at all.
    ADD COLUMN allow_legacy boolean NOT NULL DEFAULT false,
    -- erpcraft's AS2 is not on Drummond's list: always false, so that a
    -- guide that asks for certified software can be warned about.
    ADD COLUMN certified boolean NOT NULL DEFAULT false CHECK (NOT certified);

ALTER TABLE edi_transport ADD CONSTRAINT edi_transport_as2_check
    CHECK (kind <> 'as2' OR (as2_url IS NOT NULL AND our_as2_id IS NOT NULL
                             AND their_as2_id IS NOT NULL AND their_certificate IS NOT NULL
                             AND (mdn <> 'async' OR mdn_url IS NOT NULL)));

-- The two AS2 identifiers name one transport, whatever the company: a
-- message is taken for the transport they name and no other.
CREATE UNIQUE INDEX edi_transport_as2_ids ON edi_transport (their_as2_id, our_as2_id)
    WHERE kind = 'as2';

-- Our keys for a transport: the newest signs and is what the partner
-- encrypts for; every one not retired decrypts, so a partner that has not
-- taken the new certificate yet still reaches us. The private key is
-- returned by nothing.
CREATE TABLE edi_as2_key (
    id uuid PRIMARY KEY,
    transport_id uuid NOT NULL REFERENCES edi_transport (id) ON DELETE CASCADE,
    certificate text NOT NULL CHECK (certificate LIKE '-----BEGIN CERTIFICATE-----%'),
    private_key text NOT NULL CHECK (private_key <> ''),
    fingerprint text NOT NULL,
    not_after timestamptz NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    retired_at timestamptz
);
CREATE INDEX edi_as2_key_transport ON edi_as2_key (transport_id, created_at);

-- Every AS2 message, both ways, with the receipt: what proves delivery.
CREATE TABLE edi_as2_message (
    id uuid PRIMARY KEY,
    transport_id uuid NOT NULL REFERENCES edi_transport (id),
    direction text NOT NULL CHECK (direction IN ('in', 'out')),
    -- As the Message-ID header gave it, with its angle brackets.
    message_id text NOT NULL CHECK (char_length(message_id) BETWEEN 3 AND 998),
    interchange_id uuid REFERENCES edi_interchange (id),
    -- The MIC: what we expect back for one we sent, what we returned for
    -- one received. `value, algorithm`.
    mic text,
    -- out: pending (sent, waiting for an async receipt), received (a
    -- receipt that says processed and whose MIC matches), failed (the
    -- receipt says it was not, or does not match, or the POST failed),
    -- not_requested. in: sent (our receipt went back), failed (we refused
    -- the message), not_requested.
    mdn_state text NOT NULL CHECK (mdn_state IN ('pending', 'received', 'failed', 'sent',
                                                 'not_requested')),
    -- The receipt as it came or went, Content-Type and body.
    mdn_content_type text,
    mdn bytea,
    error text,
    created_at timestamptz NOT NULL DEFAULT now(),
    receipt_at timestamptz,
    UNIQUE (transport_id, direction, message_id)
);
CREATE INDEX edi_as2_message_interchange ON edi_as2_message (interchange_id);

ALTER TABLE edi_interchange DROP CONSTRAINT edi_interchange_transport_check;
ALTER TABLE edi_interchange ADD CONSTRAINT edi_interchange_transport_check
    CHECK (transport IN ('manual', 'sftp', 'as2'));
