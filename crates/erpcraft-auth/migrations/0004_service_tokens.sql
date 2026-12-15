-- Tokens of service principals: who issued a token, which token it
-- replaced when it was rotated, and when it was last used (at most once an
-- hour, so that using a token does not write on every request).
ALTER TABLE api_token
    ADD COLUMN rotated_from uuid REFERENCES api_token (id) ON DELETE SET NULL,
    ADD COLUMN issued_by uuid REFERENCES app_user (id),
    ADD COLUMN last_used_at timestamptz;

-- Two more kinds of event: a token issued, rotated or revoked ('token'),
-- and a client refused for where it called from ('client_refused').
ALTER TABLE auth_event DROP CONSTRAINT auth_event_kind_check;
ALTER TABLE auth_event ADD CONSTRAINT auth_event_kind_check
    CHECK (kind IN ('password', 'sso', 'sso_provider', 'sso_identity', 'token', 'client_refused'));
