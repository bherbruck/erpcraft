-- Channel addresses (a chat webhook URL may itself be a credential) are
-- sealed by the kernel's secret store. The plain column is kept, emptied
-- at startup (Kernel::migrate seals what it still holds), and written by
-- nothing.
ALTER TABLE notification_channel_binding RENAME COLUMN address TO address_legacy;
ALTER TABLE notification_channel_binding ALTER COLUMN address_legacy DROP NOT NULL;
ALTER TABLE notification_channel_binding ADD COLUMN address_sealed text;
ALTER TABLE notification_channel_binding
    ADD CONSTRAINT notification_channel_binding_address_once
    CHECK (num_nonnulls(address_legacy, address_sealed) = 1);
