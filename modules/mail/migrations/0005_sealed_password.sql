-- SMTP passwords are sealed by the kernel's secret store. The plain
-- column is kept, emptied at startup (Kernel::migrate seals what it still
-- holds), and written by nothing.
ALTER TABLE smtp_secret RENAME COLUMN password TO password_legacy;
ALTER TABLE smtp_secret ALTER COLUMN password_legacy DROP NOT NULL;
ALTER TABLE smtp_secret ADD COLUMN password_sealed text;
ALTER TABLE smtp_secret
    ADD CONSTRAINT smtp_secret_once CHECK (num_nonnulls(password_legacy, password_sealed) = 1);
