-- A call to another module's command (drafting an invoice, posting or
-- reversing a journal entry) made once. The called command commits on its
-- own, before the command that makes the call; when that one then fails
-- and rolls back, what the call made stays. The step is recorded before
-- the call, in a transaction of its own, under a scope a retry works out
-- again, so the retry finds what was made and reuses it (or puts it
-- right) whoever runs it and whatever it was asked with.
-- No foreign keys: the row is written while the calling command holds its
-- locks on the contract.
CREATE TABLE commodity_step (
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
