-- Handling units: a pallet, a case, a tote or any container that goods
-- are packed in and moved as one, known by a code (a GS1 SSCC-18 or a
-- free licence plate number). An HU has one place at a time, may sit in
-- another HU (a case on a pallet), and has a status like a lot's.
--
-- What an HU holds is not entered: it is what the stock entries that name
-- it moved in and out, kept by trigger in stock_hu_level as lot levels
-- are. HUs carry no value: the value stays per item and warehouse, so
-- costing does not change. Packing is an entry pair in one warehouse
-- (loose out, into the HU in, at the same value); moving an HU is a
-- transfer of everything in it and in the HUs inside it.
--
-- The invariants, enforced here:
-- - what an HU holds of an item (and lot) in a warehouse never goes below
--   zero;
-- - goods packed in HUs are not issued as loose goods: an issue that names
--   no HU leaves at least what HUs hold of the item (or lot) in the
--   warehouse;
-- - an HU's goods are all in the HU's warehouse, and an HU is in the
--   warehouse of the HU it sits in (checked at commit, so a move can take
--   everything out before it brings it in);
-- - an HU never sits inside itself, at any depth;
-- - an SSCC carries a correct GS1 check digit.

-- A GS1 key (GTIN, SSCC, GLN, ...) whose last digit is its check digit.
CREATE FUNCTION gs1_check_digit_ok(key text) RETURNS boolean
    LANGUAGE plpgsql IMMUTABLE STRICT AS $$
DECLARE
    total integer := 0;
    n integer := length(key);
    i integer;
BEGIN
    IF key !~ '^[0-9]{2,}$' THEN
        RETURN false;
    END IF;
    -- From the right, the digit before the check digit weighs 3, the one
    -- before that 1, and so on.
    FOR i IN 1 .. n - 1 LOOP
        total := total + substr(key, n - i, 1)::integer * CASE WHEN i % 2 = 1 THEN 3 ELSE 1 END;
    END LOOP;
    RETURN (10 - total % 10) % 10 = substr(key, n, 1)::integer;
END $$;

-- How a company numbers its HUs.
CREATE TABLE stock_hu_setting (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL UNIQUE REFERENCES company (id),
    -- The GS1 company prefix, for SSCCs; none: the company makes no SSCCs.
    gs1_company_prefix text CHECK (gs1_company_prefix ~ '^[0-9]{6,12}$'),
    -- The SSCC's first digit, chosen by the company (0-9).
    extension_digit smallint NOT NULL DEFAULT 0 CHECK (extension_digit BETWEEN 0 AND 9),
    -- For licence plate numbers that are not SSCCs.
    lpn_prefix text NOT NULL DEFAULT 'HU' CHECK (lpn_prefix ~ '^[A-Za-z0-9-]{0,16}$'),
    -- The next serial number given out; one counter for both kinds.
    next_serial bigint NOT NULL DEFAULT 1 CHECK (next_serial > 0),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE stock_hu (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> '' AND code = btrim(code) AND length(code) <= 64),
    -- The code is a GS1 SSCC-18.
    sscc boolean NOT NULL DEFAULT false,
    -- pallet, case, tote, container, ...: the company's words.
    kind text NOT NULL DEFAULT 'pallet' CHECK (kind ~ '^[a-z][a-z0-9_]{0,31}$'),
    parent_id uuid REFERENCES stock_hu (id),
    warehouse_id uuid NOT NULL REFERENCES warehouse (id),
    status text NOT NULL DEFAULT 'released' CHECK (status IN ('released', 'hold', 'rejected')),
    status_reason text,
    status_changed_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code),
    CHECK (NOT sscc OR (code ~ '^[0-9]{18}$' AND gs1_check_digit_ok(code))),
    CHECK (parent_id IS NULL OR parent_id <> id)
);
CREATE INDEX stock_hu_parent ON stock_hu (parent_id) WHERE parent_id IS NOT NULL;
CREATE INDEX stock_hu_warehouse ON stock_hu (warehouse_id);
CREATE INDEX stock_hu_code_trgm ON stock_hu USING gin (code gin_trgm_ops);

-- The code, company and kind of number never change; the parent is in the
-- company and never below the HU itself.
CREATE FUNCTION stock_hu_before() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    wh warehouse%ROWTYPE;
    p stock_hu%ROWTYPE;
    up uuid;
    depth integer := 0;
BEGIN
    IF TG_OP = 'UPDATE' AND (NEW.code <> OLD.code OR NEW.company_id <> OLD.company_id
                             OR NEW.sscc <> OLD.sscc) THEN
        RAISE EXCEPTION 'a handling unit''s code and company do not change'
            USING ERRCODE = 'check_violation';
    END IF;
    SELECT * INTO wh FROM warehouse WHERE id = NEW.warehouse_id;
    IF wh.company_id <> NEW.company_id THEN
        RAISE EXCEPTION 'warehouse % belongs to another company', wh.code
            USING ERRCODE = 'check_violation';
    END IF;
    IF wh.transit THEN
        RAISE EXCEPTION 'a handling unit is not kept in warehouse %, which holds goods in transit', wh.code
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.parent_id IS NOT NULL AND (TG_OP = 'INSERT' OR NEW.parent_id IS DISTINCT FROM OLD.parent_id) THEN
        SELECT * INTO p FROM stock_hu WHERE id = NEW.parent_id;
        IF p.company_id <> NEW.company_id THEN
            RAISE EXCEPTION 'handling unit % belongs to another company', p.code
                USING ERRCODE = 'check_violation';
        END IF;
        up := NEW.parent_id;
        WHILE up IS NOT NULL LOOP
            IF up = NEW.id THEN
                RAISE EXCEPTION 'handling unit % cannot sit inside itself', NEW.code
                    USING ERRCODE = 'check_violation';
            END IF;
            depth := depth + 1;
            IF depth > 16 THEN
                RAISE EXCEPTION 'handling units nest at most 16 deep' USING ERRCODE = 'check_violation';
            END IF;
            SELECT parent_id INTO up FROM stock_hu WHERE id = up;
        END LOOP;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_hu_before BEFORE INSERT OR UPDATE ON stock_hu
    FOR EACH ROW EXECUTE FUNCTION stock_hu_before();
CREATE TRIGGER stock_hu_no_delete BEFORE DELETE ON stock_hu
    FOR EACH ROW EXECUTE FUNCTION erp_immutable();

-- What an HU holds: the running total of the stock entries that name it,
-- per item, lot (none for an untracked item) and warehouse.
CREATE TABLE stock_hu_level (
    hu_id uuid NOT NULL REFERENCES stock_hu (id),
    item_id uuid NOT NULL REFERENCES item (id),
    lot_id uuid REFERENCES stock_lot (id),
    warehouse_id uuid NOT NULL REFERENCES warehouse (id),
    company_id uuid NOT NULL REFERENCES company (id),
    qty numeric(20, 6) NOT NULL DEFAULT 0 CHECK (qty >= 0)
);
CREATE UNIQUE INDEX stock_hu_level_key ON stock_hu_level
    (hu_id, item_id, warehouse_id, COALESCE(lot_id, '00000000-0000-0000-0000-000000000000'::uuid));
CREATE INDEX stock_hu_level_item ON stock_hu_level (item_id, warehouse_id) WHERE qty > 0;
CREATE INDEX stock_hu_level_lot ON stock_hu_level (lot_id, warehouse_id) WHERE qty > 0;

CREATE FUNCTION stock_hu_level_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'INSERT' AND NEW.qty = 0 THEN
        RETURN NEW;
    END IF;
    IF pg_trigger_depth() < 2 THEN
        RAISE EXCEPTION 'handling unit contents change only through stock entries'
            USING ERRCODE = 'check_violation';
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_hu_level_guard BEFORE INSERT OR UPDATE OR DELETE ON stock_hu_level
    FOR EACH ROW EXECUTE FUNCTION stock_hu_level_guard();
CREATE TRIGGER stock_hu_level_no_truncate BEFORE TRUNCATE ON stock_hu_level
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();

ALTER TABLE stock_entry ADD COLUMN hu_id uuid REFERENCES stock_hu (id);
CREATE INDEX stock_entry_hu ON stock_entry (hu_id) WHERE hu_id IS NOT NULL;

-- Add `delta` of an item (and lot) to what an HU holds in a warehouse.
CREATE FUNCTION stock_hu_add(hu uuid, itm uuid, lot uuid, wh uuid, company uuid, delta numeric)
    RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    have numeric;
    h stock_hu%ROWTYPE;
    i item%ROWTYPE;
BEGIN
    INSERT INTO stock_hu_level (hu_id, item_id, lot_id, warehouse_id, company_id)
        VALUES (hu, itm, lot, wh, company) ON CONFLICT DO NOTHING;
    SELECT qty INTO have FROM stock_hu_level
        WHERE hu_id = hu AND item_id = itm AND warehouse_id = wh
          AND lot_id IS NOT DISTINCT FROM lot
        FOR UPDATE;
    IF have + delta < 0 THEN
        SELECT * INTO h FROM stock_hu WHERE id = hu;
        SELECT * INTO i FROM item WHERE id = itm;
        RAISE EXCEPTION 'handling unit % holds only % % of item %',
            h.code, trim_scale(have), i.uom,
            i.code || COALESCE(', lot ' || (SELECT code FROM stock_lot WHERE id = lot), '')
            USING ERRCODE = 'check_violation';
    END IF;
    UPDATE stock_hu_level SET qty = have + delta
        WHERE hu_id = hu AND item_id = itm AND warehouse_id = wh
          AND lot_id IS NOT DISTINCT FROM lot;
END $$;

-- Before an entry: a reversal names the HU of the entry it reverses; an
-- HU named is the company's, and goods come into it where it is. An
-- empty HU standing alone goes where its first goods arrive.
CREATE FUNCTION stock_entry_hu_before() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    h stock_hu%ROWTYPE;
    wh warehouse%ROWTYPE;
BEGIN
    IF NEW.reverses_id IS NOT NULL THEN
        SELECT hu_id INTO NEW.hu_id FROM stock_entry WHERE id = NEW.reverses_id;
    END IF;
    IF NEW.hu_id IS NULL THEN
        RETURN NEW;
    END IF;
    SELECT * INTO h FROM stock_hu WHERE id = NEW.hu_id FOR UPDATE;
    IF h.company_id <> NEW.company_id THEN
        RAISE EXCEPTION 'handling unit % belongs to another company', h.code
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.qty = 0 THEN
        RAISE EXCEPTION 'a cost adjustment names no handling unit' USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.qty > 0 AND h.warehouse_id <> NEW.warehouse_id THEN
        IF h.parent_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM stock_hu_level WHERE hu_id = h.id AND qty > 0)
           AND NOT EXISTS (SELECT 1 FROM stock_hu WHERE parent_id = h.id) THEN
            UPDATE stock_hu SET warehouse_id = NEW.warehouse_id WHERE id = h.id;
        ELSE
            SELECT * INTO wh FROM warehouse WHERE id = h.warehouse_id;
            RAISE EXCEPTION 'handling unit % is in warehouse %: goods come into it there', h.code, wh.code
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_entry_hu_before BEFORE INSERT ON stock_entry
    FOR EACH ROW EXECUTE FUNCTION stock_entry_hu_before();

-- After an entry of an untracked item: what the HU holds; or, for loose
-- goods going out, that the HUs keep theirs. Tracked items are followed
-- per lot, below.
CREATE FUNCTION stock_entry_hu_after() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    tracked boolean;
    packed numeric;
    i item%ROWTYPE;
    wh warehouse%ROWTYPE;
BEGIN
    IF NEW.qty = 0 THEN
        RETURN NULL;
    END IF;
    SELECT tracking <> 'none' INTO tracked FROM item WHERE id = NEW.item_id;
    IF tracked THEN
        RETURN NULL;
    END IF;
    IF NEW.hu_id IS NOT NULL THEN
        PERFORM stock_hu_add(NEW.hu_id, NEW.item_id, NULL, NEW.warehouse_id, NEW.company_id, NEW.qty);
    ELSIF NEW.qty < 0 THEN
        SELECT COALESCE(sum(qty), 0) INTO packed FROM stock_hu_level
            WHERE item_id = NEW.item_id AND warehouse_id = NEW.warehouse_id AND qty > 0;
        IF packed > 0 AND NEW.qty_after < packed THEN
            SELECT * INTO i FROM item WHERE id = NEW.item_id;
            SELECT * INTO wh FROM warehouse WHERE id = NEW.warehouse_id;
            RAISE EXCEPTION 'only % % of item % in warehouse % are not packed in handling units: name the handling unit',
                trim_scale(greatest(NEW.qty_after - NEW.qty - packed, 0)), i.uom, i.code, wh.code
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER stock_entry_hu_after AFTER INSERT ON stock_entry
    FOR EACH ROW EXECUTE FUNCTION stock_entry_hu_after();

-- After a lot of an entry: what the HU holds of the lot; or, for loose
-- goods of the lot going out, that the HUs keep theirs.
CREATE FUNCTION stock_entry_lot_hu_after() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    e stock_entry%ROWTYPE;
    packed numeric;
    here numeric;
    l stock_lot%ROWTYPE;
    wh warehouse%ROWTYPE;
BEGIN
    SELECT * INTO e FROM stock_entry WHERE id = NEW.entry_id;
    IF e.hu_id IS NOT NULL THEN
        PERFORM stock_hu_add(e.hu_id, e.item_id, NEW.lot_id, e.warehouse_id, e.company_id, NEW.qty);
    ELSIF NEW.qty < 0 THEN
        SELECT COALESCE(sum(qty), 0) INTO packed FROM stock_hu_level
            WHERE lot_id = NEW.lot_id AND warehouse_id = e.warehouse_id AND qty > 0;
        IF packed > 0 THEN
            SELECT qty INTO here FROM stock_lot_level
                WHERE lot_id = NEW.lot_id AND warehouse_id = e.warehouse_id;
            IF here < packed THEN
                SELECT * INTO l FROM stock_lot WHERE id = NEW.lot_id;
                SELECT * INTO wh FROM warehouse WHERE id = e.warehouse_id;
                RAISE EXCEPTION 'only % of lot % in warehouse % are not packed in handling units: name the handling unit',
                    trim_scale(greatest(here - NEW.qty - packed, 0)), l.code, wh.code
                    USING ERRCODE = 'check_violation';
            END IF;
        END IF;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER stock_entry_lot_hu_after AFTER INSERT ON stock_entry_lot
    FOR EACH ROW EXECUTE FUNCTION stock_entry_lot_hu_after();

-- At commit: an HU's goods are where the HU is, and an HU is where the HU
-- it sits in is.
CREATE FUNCTION stock_hu_in_place(hu uuid) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    h stock_hu%ROWTYPE;
    p stock_hu%ROWTYPE;
    wh warehouse%ROWTYPE;
BEGIN
    SELECT * INTO h FROM stock_hu WHERE id = hu;
    IF EXISTS (SELECT 1 FROM stock_hu_level
               WHERE hu_id = hu AND qty > 0 AND warehouse_id <> h.warehouse_id) THEN
        SELECT * INTO wh FROM warehouse WHERE id = h.warehouse_id;
        RAISE EXCEPTION 'handling unit % is in warehouse %, and so is everything in it', h.code, wh.code
            USING ERRCODE = 'check_violation';
    END IF;
    IF h.parent_id IS NOT NULL THEN
        SELECT * INTO p FROM stock_hu WHERE id = h.parent_id;
        IF p.warehouse_id <> h.warehouse_id THEN
            RAISE EXCEPTION 'handling unit % sits in handling unit %, so it is where that one is', h.code, p.code
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    IF EXISTS (SELECT 1 FROM stock_hu WHERE parent_id = hu AND warehouse_id <> h.warehouse_id) THEN
        RAISE EXCEPTION 'the handling units inside % move with it', h.code
            USING ERRCODE = 'check_violation';
    END IF;
END $$;

CREATE FUNCTION stock_hu_place_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_TABLE_NAME = 'stock_hu' THEN
        PERFORM stock_hu_in_place(NEW.id);
    ELSIF NEW.qty > 0 THEN
        PERFORM stock_hu_in_place(NEW.hu_id);
    END IF;
    RETURN NULL;
END $$;
CREATE CONSTRAINT TRIGGER stock_hu_place_check AFTER INSERT OR UPDATE ON stock_hu
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION stock_hu_place_check();
CREATE CONSTRAINT TRIGGER stock_hu_level_place_check AFTER INSERT OR UPDATE ON stock_hu_level
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION stock_hu_place_check();

-- The HU each document line names, for every document type that moves
-- stock: the HU the line's goods come out of or go into. A transfer may
-- name a second one, the HU the goods arrive in. Guarded like the
-- document's own lines.
CREATE TABLE stock_line_hu (
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_id uuid NOT NULL,
    hu_id uuid REFERENCES stock_hu (id),
    to_hu_id uuid REFERENCES stock_hu (id),
    PRIMARY KEY (document_id, line_id),
    CHECK (hu_id IS NOT NULL OR to_hu_id IS NOT NULL)
);
CREATE INDEX stock_line_hu_hu ON stock_line_hu (hu_id);
CREATE TRIGGER stock_line_hu_guard BEFORE INSERT OR UPDATE OR DELETE ON stock_line_hu
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
