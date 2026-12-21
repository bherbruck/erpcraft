-- Client secrets of identity providers, and the PKCE verifiers of
-- sign-ins under way, are sealed by the kernel's secret store. The plain
-- columns are kept, emptied at startup (Kernel::migrate seals what they
-- still hold), and written by nothing.
ALTER TABLE sso_provider_secret RENAME COLUMN client_secret TO client_secret_legacy;
ALTER TABLE sso_provider_secret ALTER COLUMN client_secret_legacy DROP NOT NULL;
ALTER TABLE sso_provider_secret ADD COLUMN client_secret_sealed text;
ALTER TABLE sso_provider_secret
    ADD CONSTRAINT sso_provider_secret_once
    CHECK (num_nonnulls(client_secret_legacy, client_secret_sealed) = 1);

ALTER TABLE sso_login_attempt RENAME COLUMN pkce_verifier TO pkce_verifier_legacy;
ALTER TABLE sso_login_attempt ALTER COLUMN pkce_verifier_legacy DROP NOT NULL;
ALTER TABLE sso_login_attempt ADD COLUMN pkce_verifier_sealed text;
ALTER TABLE sso_login_attempt
    ADD CONSTRAINT sso_login_attempt_verifier_once
    CHECK (num_nonnulls(pkce_verifier_legacy, pkce_verifier_sealed) = 1);
