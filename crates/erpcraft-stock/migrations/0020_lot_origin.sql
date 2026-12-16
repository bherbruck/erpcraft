-- Lot continuity across companies.
--
-- A lot is per company. When goods go from one company of the database to
-- another (an intercompany sale), the receiving company's lot names the
-- shipping company's lot it is: origin_lot_id, with origin_company_id.
-- Traces follow the link for a reader who may read both companies' stock.
-- The link is set once, by whatever records the receipt (the
-- intercompany module), and never moved to another lot.

ALTER TABLE stock_lot
    ADD COLUMN origin_lot_id uuid REFERENCES stock_lot (id),
    ADD COLUMN origin_company_id uuid REFERENCES company (id),
    ADD CONSTRAINT stock_lot_origin_both
        CHECK ((origin_lot_id IS NULL) = (origin_company_id IS NULL));
CREATE INDEX stock_lot_origin ON stock_lot (origin_lot_id) WHERE origin_lot_id IS NOT NULL;

CREATE FUNCTION stock_lot_origin_check() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    origin stock_lot%ROWTYPE;
BEGIN
    IF TG_OP = 'UPDATE' AND OLD.origin_lot_id IS NOT NULL
       AND NEW.origin_lot_id IS DISTINCT FROM OLD.origin_lot_id THEN
        RAISE EXCEPTION 'a lot''s origin in another company is set once'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.origin_lot_id IS NOT NULL THEN
        SELECT * INTO origin FROM stock_lot WHERE id = NEW.origin_lot_id;
        IF origin.company_id = NEW.company_id OR origin.company_id <> NEW.origin_company_id
           OR origin.item_id <> NEW.item_id THEN
            RAISE EXCEPTION 'a lot''s origin is a lot of the same item in the other company it came from'
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_lot_origin_check BEFORE INSERT OR UPDATE OF origin_lot_id, origin_company_id
    ON stock_lot FOR EACH ROW EXECUTE FUNCTION stock_lot_origin_check();
