-- Webhook secrets are sealed by the kernel's secret store. The plain
-- column is kept, emptied at startup (Kernel::migrate seals what it still
-- holds), and written by nothing.
ALTER TABLE webhook_secret RENAME COLUMN secret TO secret_legacy;
ALTER TABLE webhook_secret ALTER COLUMN secret_legacy DROP NOT NULL;
ALTER TABLE webhook_secret ADD COLUMN secret_sealed text;
ALTER TABLE webhook_secret
    ADD CONSTRAINT webhook_secret_once CHECK (num_nonnulls(secret_legacy, secret_sealed) = 1);
