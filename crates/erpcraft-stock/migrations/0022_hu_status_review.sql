-- Handling units and lot status, after review.
--
-- 1. What HUs hold of an item (and lot) in a warehouse is never more than
--    is on hand there. Packing is a pair of entries in one warehouse,
--    loose out and into the HU in; where a company lets stock go below
--    zero for such movements, the pair could otherwise put goods in an HU
--    that are not there. Checked on every entry into an HU.
-- 2. An HU put in another takes that one's row FOR SHARE, so that the
--    parent cannot move, or change status, while it is being nested.
-- 3. A new lot without a manufacturing date takes its default expiry from
--    the posting date of its first receipt, not from the day it was
--    entered: the lot row is made before the receipt posts, so the date is
--    set as its first goods come in.

-- 1. Entries into an HU, untracked items: what the HUs hold of the item in
-- the warehouse is at most what is on hand there.
CREATE OR REPLACE FUNCTION stock_entry_hu_after() RETURNS trigger LANGUAGE plpgsql AS $$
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
        IF NEW.qty > 0 THEN
            SELECT COALESCE(sum(qty), 0) INTO packed FROM stock_hu_level
                WHERE item_id = NEW.item_id AND warehouse_id = NEW.warehouse_id AND qty > 0;
            IF packed > greatest(NEW.qty_after, 0) THEN
                SELECT * INTO i FROM item WHERE id = NEW.item_id;
                SELECT * INTO wh FROM warehouse WHERE id = NEW.warehouse_id;
                RAISE EXCEPTION 'only % % of item % are on hand in warehouse %: handling units cannot hold more',
                    trim_scale(greatest(NEW.qty_after, 0)), i.uom, i.code, wh.code
                    USING ERRCODE = 'check_violation';
            END IF;
        END IF;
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

-- 1. The same per lot: what the HUs hold of the lot in the warehouse is at
-- most what is on hand of it there (the lot level, updated before this
-- trigger runs).
CREATE OR REPLACE FUNCTION stock_entry_lot_hu_after() RETURNS trigger LANGUAGE plpgsql AS $$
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
        IF NEW.qty > 0 THEN
            SELECT COALESCE(sum(qty), 0) INTO packed FROM stock_hu_level
                WHERE lot_id = NEW.lot_id AND warehouse_id = e.warehouse_id AND qty > 0;
            SELECT COALESCE(qty, 0) INTO here FROM stock_lot_level
                WHERE lot_id = NEW.lot_id AND warehouse_id = e.warehouse_id;
            IF packed > greatest(COALESCE(here, 0), 0) THEN
                SELECT * INTO l FROM stock_lot WHERE id = NEW.lot_id;
                SELECT * INTO wh FROM warehouse WHERE id = e.warehouse_id;
                RAISE EXCEPTION 'only % of lot % are on hand in warehouse %: handling units cannot hold more',
                    trim_scale(greatest(COALESCE(here, 0), 0)), l.code, wh.code
                    USING ERRCODE = 'check_violation';
            END IF;
        END IF;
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

-- 2. As of stock 16, the parent now taken FOR SHARE when it changes.
CREATE OR REPLACE FUNCTION stock_hu_before() RETURNS trigger LANGUAGE plpgsql AS $$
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
        -- The parent does not move or change while this one goes into it.
        SELECT * INTO p FROM stock_hu WHERE id = NEW.parent_id FOR SHARE;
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

-- 3. A new lot: its expiry from its manufacturing date when it has one;
-- else it is set from its first receipt's posting date, below. Its status
-- as the item says.
CREATE OR REPLACE FUNCTION stock_lot_defaults() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    itm item%ROWTYPE;
BEGIN
    SELECT * INTO itm FROM item WHERE id = NEW.item_id;
    IF NEW.expiry_date IS NULL AND itm.shelf_life_days IS NOT NULL
       AND NEW.manufactured_date IS NOT NULL THEN
        NEW.expiry_date := NEW.manufactured_date + itm.shelf_life_days;
    END IF;
    IF itm.new_lot_status = 'hold' AND NEW.status = 'released' THEN
        NEW.status := 'hold';
        NEW.status_reason := COALESCE(NEW.status_reason, 'new lots of the item start on hold');
        NEW.status_changed_at := now();
    END IF;
    RETURN NEW;
END $$;

-- 3. The first goods of a lot with no expiry date, of an item with a shelf
-- life: the expiry counts from the posting date.
CREATE FUNCTION stock_entry_lot_default_expiry() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    e stock_entry%ROWTYPE;
    shelf integer;
BEGIN
    IF NEW.qty <= 0 THEN
        RETURN NEW;
    END IF;
    SELECT i.shelf_life_days INTO shelf FROM stock_lot l JOIN item i ON i.id = l.item_id
        WHERE l.id = NEW.lot_id AND l.expiry_date IS NULL;
    IF shelf IS NULL
       OR EXISTS (SELECT 1 FROM stock_entry_lot WHERE lot_id = NEW.lot_id) THEN
        RETURN NEW;
    END IF;
    SELECT * INTO e FROM stock_entry WHERE id = NEW.entry_id;
    UPDATE stock_lot SET expiry_date = e.posting_date + shelf
        WHERE id = NEW.lot_id AND expiry_date IS NULL;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_entry_lot_default_expiry BEFORE INSERT ON stock_entry_lot
    FOR EACH ROW EXECUTE FUNCTION stock_entry_lot_default_expiry();
