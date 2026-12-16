-- Handling unit movements: packing goods into a handling unit, unpacking
-- them, and moving a handling unit with everything in it. The HUs and lots
-- each line names are kept by the stock ledger's tables for document lines
-- (stock_line_hu, stock_line_lot).

CREATE TABLE stock_hu_movement (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    operation text NOT NULL CHECK (operation IN ('pack', 'unpack', 'move')),
    from_warehouse_id uuid NOT NULL REFERENCES warehouse (id),
    to_warehouse_id uuid NOT NULL REFERENCES warehouse (id),
    hu_id uuid REFERENCES stock_hu (id),
    CHECK ((operation = 'move') = (from_warehouse_id <> to_warehouse_id))
);

CREATE TABLE stock_hu_movement_line (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    item_id uuid NOT NULL REFERENCES item (id),
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    UNIQUE (document_id, line_no)
);

CREATE TRIGGER stock_hu_movement_guard BEFORE INSERT OR UPDATE OR DELETE ON stock_hu_movement
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
CREATE TRIGGER stock_hu_movement_line_guard BEFORE INSERT OR UPDATE OR DELETE ON stock_hu_movement_line
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
