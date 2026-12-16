-- Levies per unit: a tax of an amount per unit of measure (per litre, per
-- kilogram, per container, per head) rather than a percent of the net
-- amount. A code's basis says which. A per-unit code charges its unit
-- amount, in its own currency, for every unit of its unit of measure on
-- the line; the line's quantity is converted to that unit through the
-- item's units. As a component of a group it stacks with percent taxes,
-- and a compounding percent component after it is charged on the levy too.

ALTER TABLE tax_code
    ADD COLUMN basis text NOT NULL DEFAULT 'percent' CHECK (basis IN ('percent', 'per_unit')),
    -- The unit of measure the levy is per, as items name their units.
    ADD COLUMN unit text CHECK (unit <> '' AND unit = btrim(unit)),
    -- The levy per one of that unit.
    ADD COLUMN unit_amount numeric(20, 6) CHECK (unit_amount >= 0),
    -- The currency of the unit amount.
    ADD COLUMN unit_currency text REFERENCES currency (code),
    ADD CONSTRAINT tax_code_basis CHECK (
        (basis = 'percent' AND unit IS NULL AND unit_amount IS NULL AND unit_currency IS NULL)
        OR (basis = 'per_unit' AND unit IS NOT NULL AND unit_amount IS NOT NULL
            AND unit_currency IS NOT NULL AND rate = 0));

-- What a levy per unit was charged on: the quantity in the code's unit and
-- the amount per unit, as they were. Reported beside the base, so that a
-- return of a levy per unit can be filed from the record. Below zero on a
-- credit and a reversal.
ALTER TABLE tax_entry
    ADD COLUMN quantity numeric(20, 6),
    ADD COLUMN unit text,
    ADD COLUMN unit_amount numeric(20, 6);

-- A reversal takes back the quantity of what it reverses.
CREATE FUNCTION tax_entry_quantity() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    orig tax_entry%ROWTYPE;
BEGIN
    IF NEW.reverses_id IS NOT NULL THEN
        SELECT * INTO orig FROM tax_entry WHERE id = NEW.reverses_id;
        NEW.quantity := -orig.quantity;
        NEW.unit := orig.unit;
        NEW.unit_amount := orig.unit_amount;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER tax_entry_quantity BEFORE INSERT ON tax_entry
    FOR EACH ROW EXECUTE FUNCTION tax_entry_quantity();
