-- Prices by where the goods go, and the freight inside a price. See
-- "Prices by ship-to and freight" in ARCHITECTURE.md.

-- A sales price list may be for one ship-to address of a customer (a
-- shipping address of party data): an order shipped there is priced by it
-- before the customer's own lists.
ALTER TABLE price_list DROP CONSTRAINT price_list_scope_type_check;
ALTER TABLE price_list ADD CONSTRAINT price_list_scope_type_check CHECK (
    scope_type IN ('ship_to', 'customer', 'customer_group', 'vendor', 'vendor_group'));
ALTER TABLE price_list DROP CONSTRAINT price_list_scope_side;
ALTER TABLE price_list ADD CONSTRAINT price_list_scope_side CHECK (
    scope_type IS NULL
    OR (side = 'sales' AND scope_type IN ('ship_to', 'customer', 'customer_group'))
    OR (side = 'purchase' AND scope_type IN ('vendor', 'vendor_group')));

CREATE OR REPLACE FUNCTION price_list_scope_check() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    found boolean;
BEGIN
    IF NEW.scope_type = 'ship_to' THEN
        -- Party data keeps the addresses; read when a list names one.
        EXECUTE 'SELECT EXISTS (SELECT 1 FROM party_address WHERE id = $1
                                AND party_type = ''customer'' AND kind = ''shipping'')'
            INTO found USING NEW.scope_id;
    ELSIF NEW.scope_type IN ('customer', 'vendor') THEN
        EXECUTE format('SELECT EXISTS (SELECT 1 FROM %I WHERE id = $1)', NEW.scope_type)
            INTO found USING NEW.scope_id;
    ELSIF NEW.scope_type IS NOT NULL THEN
        found := EXISTS (SELECT 1 FROM price_group
                         WHERE id = NEW.scope_id AND kind || '_group' = NEW.scope_type);
    ELSE
        found := true;
    END IF;
    IF NOT found THEN
        RAISE EXCEPTION 'the price list is for a % that does not exist',
            CASE NEW.scope_type WHEN 'ship_to' THEN 'shipping address of a customer'
                                ELSE NEW.scope_type END
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;

-- The freight in a price: per unit of the line, in the list's currency.
-- Included: the unit price is the delivered price and the freight is part
-- of it. Not included: the freight comes on top of the unit price, and the
-- price proposed is both together. Either way a document line keeps the
-- delivered price and the freight part of it apart.
ALTER TABLE price_list_line
    ADD COLUMN freight numeric(20, 6) CHECK (freight >= 0),
    ADD COLUMN freight_included boolean NOT NULL DEFAULT true,
    ADD CONSTRAINT price_list_line_freight CHECK (
        freight IS NULL OR (unit_price IS NOT NULL
                            AND (NOT freight_included OR freight <= unit_price)));

-- The freight part of a document line's unit price, per unit of the line,
-- beside the document as its proposal is: a sales order line keeps it, and
-- its invoices post that part of their revenue to the freight account.
CREATE TABLE line_freight (
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_id uuid NOT NULL,
    freight numeric(20, 6) NOT NULL CHECK (freight >= 0),
    PRIMARY KEY (document_id, line_id)
);
CREATE INDEX line_freight_line ON line_freight (line_id);
CREATE TRIGGER line_freight_guard BEFORE INSERT OR UPDATE OR DELETE ON line_freight
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
