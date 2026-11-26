-- A price list line may be for one unit of the item (a box, a carton): its
-- price is per that unit and its quantity break in it. Empty: the stock
-- unit, as before. See "Prices per unit" in ARCHITECTURE.md.
ALTER TABLE price_list_line ADD COLUMN uom text CHECK (uom <> '' AND uom = btrim(uom));
ALTER TABLE price_list_line DROP CONSTRAINT price_list_line_once;
ALTER TABLE price_list_line ADD CONSTRAINT price_list_line_once UNIQUE NULLS NOT DISTINCT
    (price_list_id, item_id, item_group_id, uom, min_qty);

CREATE FUNCTION price_list_line_unit_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.uom IS NOT NULL AND NEW.item_id IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM item_uom WHERE item_id = NEW.item_id AND uom = NEW.uom) THEN
        RAISE EXCEPTION 'the unit % is not one of the item''s units; leave it empty for the stock unit',
            NEW.uom USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER price_list_line_unit_check BEFORE INSERT OR UPDATE ON price_list_line
    FOR EACH ROW EXECUTE FUNCTION price_list_line_unit_check();
