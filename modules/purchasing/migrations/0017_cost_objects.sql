-- The cost object goods are received for (a job, a project, a batch): the
-- id of a general-ledger dimension value. It goes on the line's stock
-- movement and on its stock-value ledger entries.
ALTER TABLE purchase_receipt_line ADD COLUMN cost_object_id uuid REFERENCES dimension_value (id);
