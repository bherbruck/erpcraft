-- Cost settlement: at the end of a period, the costs a cost object (a
-- dimension value) collected on chosen accounts go into the output it
-- produced in that period. The output is what the stock ledger received
-- for the cost object of the chosen items (or a statistical quantity);
-- the actual cost per unit less what the receipts were provisionally
-- valued at revalues the output still on hand, and the rest goes to a
-- variance account. One settlement per cost object and period.

CREATE TABLE cost_settlement (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    cost_object_id uuid REFERENCES dimension_value (id),
    period_from date,
    period_to date,
    CHECK (period_to >= period_from),
    -- actual: revalue the output on hand; standard: variance only.
    mode text NOT NULL DEFAULT 'actual' CHECK (mode IN ('actual', 'standard')),
    -- receipts: the output quantity is what the stock ledger received;
    -- statistics: the quantity on a statistical account.
    output_source text NOT NULL DEFAULT 'receipts' CHECK (output_source IN ('receipts', 'statistics')),
    statistical_account_id uuid REFERENCES statistical_account (id),
    -- Credited with the cost settled; the account rule cost_settlement when absent.
    settlement_account_id uuid REFERENCES account (id),
    -- Takes what is not revalued; the account rule cost_settlement_variance when absent.
    variance_account_id uuid REFERENCES account (id),
    -- The computation as posted, for the record.
    computed jsonb
);
CREATE INDEX cost_settlement_object ON cost_settlement (cost_object_id, period_from);

-- The accounts whose balance on the cost object is the cost to settle.
CREATE TABLE cost_settlement_pool (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    account_id uuid NOT NULL REFERENCES account (id),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, account_id)
);

-- The items that are the output, each with a weight: how many units of
-- output one of its units counts as (0 for a by-product that takes no cost).
CREATE TABLE cost_settlement_output (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    item_id uuid NOT NULL REFERENCES item (id),
    weight numeric(20, 6) NOT NULL DEFAULT 1 CHECK (weight >= 0),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, item_id)
);

CREATE TRIGGER cost_settlement_guard BEFORE INSERT OR UPDATE OR DELETE ON cost_settlement
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
CREATE TRIGGER cost_settlement_pool_guard BEFORE INSERT OR UPDATE OR DELETE ON cost_settlement_pool
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
CREATE TRIGGER cost_settlement_output_guard BEFORE INSERT OR UPDATE OR DELETE ON cost_settlement_output
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
