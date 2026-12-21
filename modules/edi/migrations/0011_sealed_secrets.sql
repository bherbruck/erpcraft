-- Transport passwords and keys, and our AS2 private keys, are sealed by
-- the kernel's secret store. The plain columns are kept, emptied at
-- startup (Kernel::migrate seals what they still hold), and written by
-- nothing.
ALTER TABLE edi_transport_secret RENAME COLUMN secret TO secret_legacy;
ALTER TABLE edi_transport_secret ALTER COLUMN secret_legacy DROP NOT NULL;
ALTER TABLE edi_transport_secret ADD COLUMN secret_sealed text;
ALTER TABLE edi_transport_secret
    ADD CONSTRAINT edi_transport_secret_once
    CHECK (num_nonnulls(secret_legacy, secret_sealed) = 1);

ALTER TABLE edi_as2_key RENAME COLUMN private_key TO private_key_legacy;
ALTER TABLE edi_as2_key ALTER COLUMN private_key_legacy DROP NOT NULL;
ALTER TABLE edi_as2_key ADD COLUMN private_key_sealed text;
ALTER TABLE edi_as2_key
    ADD CONSTRAINT edi_as2_key_private_key_once
    CHECK (num_nonnulls(private_key_legacy, private_key_sealed) = 1);
