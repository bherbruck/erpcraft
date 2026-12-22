-- A call to another module's command (posting or reversing a journal
-- entry of a mark) made once. The called command commits on its own,
-- before the mark; when the mark then fails and rolls back, what the call
-- made stays. The step is recorded before the call, in a transaction of
-- its own, under a scope a retry works out again, so the retry finds what
-- was made and reuses it (or reverses it) whoever runs it and whatever it
-- was asked with.
-- No foreign keys: the row is written while the mark holds its locks.
CREATE TABLE hedge_step (
    scope text PRIMARY KEY,
    -- The idempotency key of the call is made from it.
    nonce uuid NOT NULL,
    command text NOT NULL,
    input jsonb NOT NULL,
    -- What the call returned; null while it runs, or when its outcome
    -- was not recorded.
    output jsonb,
    created_at timestamptz NOT NULL DEFAULT now()
);
