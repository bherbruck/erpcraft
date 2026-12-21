-- Connectors: actions that answer inline, and connections that are test
-- doubles. See "Connectors" in ARCHITECTURE.md.

-- An inline action is a read: connection.call sends it in the command and
-- returns the answer, instead of queueing it. Only GET and HEAD, which
-- change nothing on the other side, may be inline: a run that is rolled
-- back after sending (a preview never sends) has then done no harm.
ALTER TABLE connector_action ADD COLUMN inline boolean NOT NULL DEFAULT false;
ALTER TABLE connector_action ADD CONSTRAINT connector_action_inline_reads
    CHECK (NOT inline OR method IN ('GET', 'HEAD'));
-- What a test double of the connection answers for this action:
-- {"status": 200, "body": ..., "headers": {...}}. Shipped in manifests.
ALTER TABLE connector_action ADD COLUMN example jsonb
    CHECK (example IS NULL OR jsonb_typeof(example) = 'object');

-- A test double sends nothing: each call is answered from its action's
-- example, so a manifest can be tried end to end before the real system
-- is reached.
ALTER TABLE connector_connection ADD COLUMN test_double boolean NOT NULL DEFAULT false;

-- The call was answered inside the command that made it.
ALTER TABLE connector_call ADD COLUMN inline boolean NOT NULL DEFAULT false;
