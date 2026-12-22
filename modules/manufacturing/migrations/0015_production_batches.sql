-- Batch reports: what one batch of a production order not tracked by
-- operation really consumed and made.
--
-- An order may take several batches before it is finished. Each batch is
-- a document of its own (`production_batch`), so the lots it consumed are
-- linked to the lots it made and to no other batch's. Posting one takes
-- the actual quantity of each input out of stock (named, or backflushed
-- in proportion to the output), receives the actual quantity of each
-- output, splits the batch's cost over its outputs by the order's basis,
-- and posts what the inputs were worth beyond or short of the bill as a
-- material usage variance.

CREATE TABLE production_batch (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    order_id uuid NOT NULL REFERENCES document (id),
    -- The cost object the batch's movements are for; the order's when
    -- left out.
    cost_object_id uuid REFERENCES dimension_value (id),
    -- Consume the order's components not named in proportion to the
    -- output.
    backflush boolean NOT NULL DEFAULT true,
    -- The order is completed with this batch.
    finish boolean NOT NULL DEFAULT false,
    -- Filled in when posted.
    output_fraction numeric(20, 12),
    material_cost numeric(20, 6),
    absorbed_cost numeric(20, 6),
    usage_variance numeric(20, 6),
    provisional_value numeric(20, 6)
);
CREATE INDEX production_batch_order ON production_batch (order_id);
CREATE INDEX production_batch_cost_object ON production_batch (cost_object_id)
    WHERE cost_object_id IS NOT NULL;
CREATE TRIGGER production_batch_guard BEFORE INSERT OR UPDATE OR DELETE ON production_batch
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();

CREATE TABLE production_batch_input (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    item_id uuid NOT NULL REFERENCES item (id),
    -- The order's component line, if the item is one.
    component_id uuid REFERENCES production_order_component (id),
    -- In stock units; null on a draft: the backflushed quantity.
    qty numeric(20, 6) CHECK (qty > 0),
    lots jsonb NOT NULL DEFAULT '[]',
    hu_id uuid REFERENCES stock_hu (id),
    -- Named on the batch; otherwise backflushed when it was posted.
    explicit boolean NOT NULL DEFAULT true,
    -- Filled in when posted: what the bill expected for the batch's
    -- output, what the input left stock for, and the usage variance.
    expected_qty numeric(20, 6),
    value numeric(20, 6),
    usage_variance numeric(20, 6),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, item_id)
);
CREATE INDEX production_batch_input_component ON production_batch_input (component_id)
    WHERE component_id IS NOT NULL;
CREATE TRIGGER production_batch_input_guard
    BEFORE INSERT OR UPDATE OR DELETE ON production_batch_input
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();

CREATE TABLE production_batch_output (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    item_id uuid NOT NULL REFERENCES item (id),
    -- main for the order's product.
    kind text NOT NULL CHECK (kind IN ('main', 'co_product', 'by_product')),
    -- In stock units.
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    lots jsonb NOT NULL DEFAULT '[]',
    hu_id uuid REFERENCES stock_hu (id),
    -- Received at this cost per stock unit, to be settled later, instead
    -- of a share of the batch's cost.
    provisional_unit_cost numeric(20, 6) CHECK (provisional_unit_cost >= 0),
    -- Filled in when posted: what it was received at.
    value numeric(20, 6),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, item_id)
);
CREATE INDEX production_batch_output_item ON production_batch_output (item_id);
CREATE TRIGGER production_batch_output_guard
    BEFORE INSERT OR UPDATE OR DELETE ON production_batch_output
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
