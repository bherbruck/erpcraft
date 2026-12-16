-- Where a lot came from, beyond the stock it was made of.
--
-- A lot can be filled from many sources over a time window: a bulk tank
-- filled from many deliveries in a day, a bin filled from many production
-- batches, a blend of several lots. stock_lot_source links a lot to each
-- of them. A source is a record of this database (its entity or document
-- type and id: a vendor, a delivery, another lot of the company) or a key
-- of something kept elsewhere (a supplier's batch number, a machine). Each
-- may say how much of the lot it gave, or what share, and over which
-- window. stock.trace_source follows these links, with lot-transforming
-- documents, from a source to everything it reached and back.

CREATE TABLE stock_lot_source (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    lot_id uuid NOT NULL REFERENCES stock_lot (id),
    -- What kind of source: an entity or document type of this database
    -- when source_id is given, any name for something kept elsewhere.
    source_type text NOT NULL CHECK (source_type ~ '^[a-z][a-z0-9_]{0,62}$'),
    source_id uuid,
    source_key text CHECK (source_key IS NULL OR (source_key <> '' AND length(source_key) <= 200)),
    qty numeric(20, 6) CHECK (qty IS NULL OR qty > 0),
    share numeric(9, 6) CHECK (share IS NULL OR (share > 0 AND share <= 1)),
    valid_from timestamptz,
    valid_to timestamptz,
    note text CHECK (note IS NULL OR length(note) <= 500),
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((source_id IS NULL) <> (source_key IS NULL)),
    CHECK (valid_to IS NULL OR valid_from IS NULL OR valid_to >= valid_from),
    -- Recording the same source again changes nothing.
    UNIQUE NULLS NOT DISTINCT (lot_id, source_type, source_id, source_key, valid_from)
);
CREATE INDEX stock_lot_source_lot ON stock_lot_source (lot_id);
CREATE INDEX stock_lot_source_record ON stock_lot_source (source_type, source_id)
    WHERE source_id IS NOT NULL;
CREATE INDEX stock_lot_source_key ON stock_lot_source (source_type, source_key)
    WHERE source_key IS NOT NULL;

CREATE FUNCTION stock_lot_source_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        RAISE EXCEPTION 'a lot''s source is recorded or removed, not changed'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM stock_lot WHERE id = NEW.lot_id AND company_id = NEW.company_id) THEN
        RAISE EXCEPTION 'the lot belongs to another company' USING ERRCODE = 'check_violation';
    END IF;
    -- A lot blended into another is a lot of the same company, and not
    -- the lot itself.
    IF NEW.source_type = 'stock_lot' THEN
        IF NEW.source_id IS NULL OR NEW.source_id = NEW.lot_id
           OR NOT EXISTS (SELECT 1 FROM stock_lot WHERE id = NEW.source_id
                          AND company_id = NEW.company_id) THEN
            RAISE EXCEPTION 'a lot that went into another is a different lot of the same company'
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_lot_source_check BEFORE INSERT OR UPDATE ON stock_lot_source
    FOR EACH ROW EXECUTE FUNCTION stock_lot_source_check();
