-- The cost object a movement is for: a job, a project, a batch, a work
-- order. It is the id of a dimension value of the general ledger,
-- which the stock ledger does not know; the document that moves the
-- goods checks it and states it on the movement's ledger lines too. A
-- reversing entry carries the cost object of the entry it reverses.
ALTER TABLE stock_entry ADD COLUMN cost_object_id uuid;
CREATE INDEX stock_entry_cost_object ON stock_entry (cost_object_id, posting_date)
    WHERE cost_object_id IS NOT NULL;

CREATE FUNCTION stock_entry_cost_object() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.reverses_id IS NOT NULL THEN
        SELECT cost_object_id INTO NEW.cost_object_id FROM stock_entry WHERE id = NEW.reverses_id;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_entry_cost_object BEFORE INSERT ON stock_entry
    FOR EACH ROW EXECUTE FUNCTION stock_entry_cost_object();
