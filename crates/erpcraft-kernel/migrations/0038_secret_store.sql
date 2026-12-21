-- The secret store (crate::secret): data keys wrapped by the master key,
-- one series per company and one for the installation (company_id NULL).
-- A sealed value names the version of the data key that sealed it; a
-- master key rotation rewraps these rows and touches no value.
CREATE TABLE secret_key (
    id uuid PRIMARY KEY,
    company_id uuid REFERENCES company (id) ON DELETE CASCADE,
    version integer NOT NULL CHECK (version > 0),
    -- Which master key wraps it: 'development', or 'k-' and a digest of
    -- the key. Never the key.
    master_key_id text NOT NULL CHECK (master_key_id <> ''),
    -- AES-256-GCM: nonce, ciphertext and tag.
    wrapped bytea NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    rewrapped_at timestamptz
);
CREATE UNIQUE INDEX secret_key_version
    ON secret_key ((COALESCE(company_id, '00000000-0000-0000-0000-000000000000'::uuid)), version);

-- Module route secrets are sealed. The plain column is kept, emptied at
-- startup by the kernel (Kernel::migrate seals what it still holds), and
-- written by nothing.
ALTER TABLE module_route_binding RENAME COLUMN secret TO secret_legacy;
ALTER TABLE module_route_binding ALTER COLUMN secret_legacy DROP NOT NULL;
ALTER TABLE module_route_binding ADD COLUMN secret_sealed text;
ALTER TABLE module_route_binding
    ADD CONSTRAINT module_route_binding_secret_once
    CHECK (num_nonnulls(secret_legacy, secret_sealed) = 1);
-- A ciphertext says nothing of the value: one secret per active binding
-- of a route is checked by module_route.bind, which opens the route's
-- other secrets under a lock on the route.
DROP INDEX module_route_binding_secret;
