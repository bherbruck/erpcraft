-- Quality-adjusted receipts: a receipt line can carry what was measured
-- (the quantity weighed and the attributes read). Its quantity is then
-- what is paid for and booked to stock, and its adjustments say why.

ALTER TABLE purchase_receipt_line
    ADD COLUMN measured_qty numeric(20, 6) CHECK (measured_qty > 0),
    ADD COLUMN measures jsonb,
    ADD COLUMN agreement_ref text;

-- What the discount schedules (and the handling shrink of the company's
-- policy) made of a line's measures, worked out when the receipt is
-- saved. The amount, in the order's currency, is part of what the goods
-- are received for and what the vendor invoice drafted from the order
-- charges.
CREATE TABLE purchase_receipt_adjustment (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_id uuid NOT NULL REFERENCES purchase_receipt_line (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    -- schedule (a discount schedule) or handling (the company's policy).
    kind text NOT NULL CHECK (kind IN ('schedule', 'handling')),
    schedule_id uuid REFERENCES discount_schedule (id),
    attribute text,
    measured numeric(20, 6),
    shrink_percent numeric(9, 4) NOT NULL DEFAULT 0,
    shrink_qty numeric(20, 6) NOT NULL DEFAULT 0,
    price_adjustment numeric(20, 6) NOT NULL DEFAULT 0,
    amount numeric(20, 4) NOT NULL DEFAULT 0,
    charge_id uuid REFERENCES charge (id)
);

CREATE INDEX purchase_receipt_adjustment_document ON purchase_receipt_adjustment (document_id);
CREATE INDEX purchase_receipt_adjustment_line ON purchase_receipt_adjustment (line_id);

CREATE TRIGGER purchase_receipt_adjustment_guard
    BEFORE INSERT OR UPDATE OR DELETE ON purchase_receipt_adjustment
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
