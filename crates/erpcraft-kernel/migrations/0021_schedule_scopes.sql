-- The scopes of the credential that last set what a schedule runs, when
-- or as whom: its runs are capped by them, as an approved request is by
-- its requester's. NULL: the credential had no scopes.
ALTER TABLE scheduled_command ADD COLUMN scopes jsonb;
