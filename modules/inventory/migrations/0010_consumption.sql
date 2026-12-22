-- Stock consumption: goods issued from stock and used up for a purpose,
-- each line for its own cost object (a job, a project, a batch, a work
-- order) and charged to an expense account or an account that collects
-- the cost of something being built. The value leaves stock at the cost
-- the stock ledger gives it.
--
-- A document may carry the key of what it was drafted from (a daily
-- record kept elsewhere): one document per key and company, so that a
-- system drafting the same record twice gets a refusal, not two issues.

CREATE TABLE stock_consumption (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    -- The account lines without their own are charged to.
    account_id uuid REFERENCES account (id),
    source_key text CHECK (source_key IS NULL OR (source_key <> '' AND length(source_key) <= 200))
);
CREATE UNIQUE INDEX stock_consumption_source ON stock_consumption (company_id, source_key)
    WHERE source_key IS NOT NULL;

CREATE TABLE stock_consumption_line (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    item_id uuid NOT NULL REFERENCES item (id),
    warehouse_id uuid NOT NULL REFERENCES warehouse (id),
    -- In stock units; always an issue.
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    uom text CHECK (uom <> ''),
    factor numeric(20, 6) NOT NULL DEFAULT 1 CHECK (factor > 0),
    cost_object_id uuid REFERENCES dimension_value (id),
    -- The account the line is charged to; the document's when absent.
    account_id uuid REFERENCES account (id),
    UNIQUE (document_id, line_no)
);
CREATE INDEX stock_consumption_line_cost_object ON stock_consumption_line (cost_object_id)
    WHERE cost_object_id IS NOT NULL;

CREATE TRIGGER stock_consumption_guard BEFORE INSERT OR UPDATE OR DELETE ON stock_consumption
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
CREATE TRIGGER stock_consumption_line_guard BEFORE INSERT OR UPDATE OR DELETE ON stock_consumption_line
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
