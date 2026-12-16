-- The cost object a production order runs for (a job, a batch, a
-- project): the id of a general-ledger dimension value. It goes on the
-- components consumed, the product made and all their ledger entries.
ALTER TABLE production_order ADD COLUMN cost_object_id uuid REFERENCES dimension_value (id);
