-- Secondary outputs of a bill: co-products and by-products.
--
-- A bill makes its product and may list other outputs of the same run.
-- A co-product shares the run's cost with the product, by the bill's
-- cost-split basis: physical quantity, relative sales value (quantity
-- times a price per stock unit) or a fixed share in percent (the product
-- takes what the co-products leave). A by-product carries no share: it is
-- received at zero, or at a fixed credit value per stock unit that is
-- taken off the cost the others share.
--
-- A bill may also have no components at all (a collect step: output is
-- received at zero, at the activities' cost or at a stated provisional
-- cost, to be settled later).
--
-- What a material usage beyond or short of the bill is worth either goes
-- to the account for material_usage_variance (`expense`) or stays in the
-- outputs' cost (`absorb`).

ALTER TABLE bom
    ADD COLUMN cost_split text NOT NULL DEFAULT 'quantity'
        CHECK (cost_split IN ('quantity', 'sales_value', 'fixed_share')),
    -- The product's price per stock unit, for the sales value split.
    ADD COLUMN sales_price numeric(20, 6) CHECK (sales_price >= 0),
    ADD COLUMN usage_variance text NOT NULL DEFAULT 'expense'
        CHECK (usage_variance IN ('expense', 'absorb'));

CREATE TABLE bom_output (
    id uuid PRIMARY KEY,
    bom_id uuid NOT NULL REFERENCES bom (id) ON DELETE CASCADE,
    item_id uuid NOT NULL REFERENCES item (id),
    kind text NOT NULL DEFAULT 'co_product' CHECK (kind IN ('co_product', 'by_product')),
    -- Made by one run of the bill.
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    uom text CHECK (uom <> ''),
    factor numeric(20, 6) NOT NULL DEFAULT 1 CHECK (factor > 0),
    -- For the fixed share split: percent of the run's cost.
    cost_share numeric(9, 4) CHECK (cost_share >= 0 AND cost_share <= 100),
    -- For the sales value split: price per stock unit.
    sales_price numeric(20, 6) CHECK (sales_price >= 0),
    -- For a by-product: what a stock unit of it is received at, taken off
    -- the cost the others share. Zero when left out.
    credit_value numeric(20, 6) CHECK (credit_value >= 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (bom_id, item_id),
    CHECK (kind = 'co_product' OR cost_share IS NULL),
    CHECK (kind = 'by_product' OR credit_value IS NULL)
);

CREATE FUNCTION bom_output_line_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.bom_id <> OLD.bom_id THEN
        RAISE EXCEPTION 'an output cannot move to another bill of materials'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.item_id = (SELECT item_id FROM bom WHERE id = NEW.bom_id FOR SHARE) THEN
        RAISE EXCEPTION 'the product of a bill of materials is its main output, not a secondary one'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.uom = (SELECT uom FROM item WHERE id = NEW.item_id) THEN
        NEW.uom := NULL;
    END IF;
    NEW.factor := mfg_unit_factor(NEW.item_id, NEW.uom, NEW.qty);
    IF NEW.kind = 'co_product' AND (
        SELECT COALESCE(sum(cost_share), 0) FROM bom_output
        WHERE bom_id = NEW.bom_id AND id <> NEW.id) + COALESCE(NEW.cost_share, 0) > 100 THEN
        RAISE EXCEPTION 'the co-products of a bill share at most 100 percent of its cost'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER bom_output_line_check BEFORE INSERT OR UPDATE ON bom_output
    FOR EACH ROW EXECUTE FUNCTION bom_output_line_check();

-- What a released order was told by its bill, as it was then.
ALTER TABLE production_order
    ADD COLUMN cost_split text CHECK (cost_split IN ('quantity', 'sales_value', 'fixed_share')),
    ADD COLUMN sales_price numeric(20, 6),
    ADD COLUMN usage_variance text CHECK (usage_variance IN ('expense', 'absorb'));

-- The secondary outputs of a released order, scaled to its quantity.
CREATE TABLE production_order_output (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    item_id uuid NOT NULL REFERENCES item (id),
    kind text NOT NULL CHECK (kind IN ('co_product', 'by_product')),
    -- Planned, in stock units.
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    cost_share numeric(9, 4),
    sales_price numeric(20, 6),
    credit_value numeric(20, 6),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, item_id)
);
CREATE TRIGGER production_order_output_guard
    BEFORE INSERT OR UPDATE OR DELETE ON production_order_output
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
