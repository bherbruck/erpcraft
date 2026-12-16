-- The cost object a line is for (a job, a project, a batch): the id of a
-- general-ledger dimension value. It goes on the line's stock movement and
-- on its general-ledger entries. On a transfer it is the cost object the
-- goods arrive for.
ALTER TABLE stock_adjustment_line ADD COLUMN cost_object_id uuid REFERENCES dimension_value (id);
ALTER TABLE stock_transfer_line ADD COLUMN cost_object_id uuid REFERENCES dimension_value (id);
