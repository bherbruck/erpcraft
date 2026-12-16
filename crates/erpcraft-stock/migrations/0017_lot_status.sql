-- Stock status, usable locations and shelf life.
--
-- A lot, like a handling unit (stock 16), is released, on hold or
-- rejected. Its status changes only by a command that records why, in
-- stock_status_change. Goods of a lot or HU that is not released, and
-- goods in a warehouse that is not usable, do not count as available and
-- may not be issued unless the company's policy (stock.status_issue)
-- allows it; the stock module asks it in `post`.
--
-- An item may give its lots a shelf life, from which a new lot's expiry
-- date is set when none is given, and may have its new lots start on hold.

ALTER TABLE stock_lot
    ADD COLUMN status text NOT NULL DEFAULT 'released'
        CHECK (status IN ('released', 'hold', 'rejected')),
    ADD COLUMN status_reason text,
    ADD COLUMN status_changed_at timestamptz;
CREATE INDEX stock_lot_not_released ON stock_lot (item_id) WHERE status <> 'released';

ALTER TABLE item
    ADD COLUMN shelf_life_days integer CHECK (shelf_life_days > 0),
    ADD COLUMN new_lot_status text NOT NULL DEFAULT 'released'
        CHECK (new_lot_status IN ('released', 'hold'));

ALTER TABLE warehouse
    -- Goods here count as available and may be issued (a quality hold
    -- cage: not usable).
    ADD COLUMN usable boolean NOT NULL DEFAULT true,
    -- Goods here are proposed for picking (bulk reserve: usable, not
    -- pickable).
    ADD COLUMN pickable boolean NOT NULL DEFAULT true;

-- A new lot: its expiry from the item's shelf life when none is given,
-- counted from when it was made or else from today; its status as the
-- item says.
CREATE FUNCTION stock_lot_defaults() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    itm item%ROWTYPE;
BEGIN
    SELECT * INTO itm FROM item WHERE id = NEW.item_id;
    IF NEW.expiry_date IS NULL AND itm.shelf_life_days IS NOT NULL THEN
        NEW.expiry_date := COALESCE(NEW.manufactured_date, current_date) + itm.shelf_life_days;
    END IF;
    IF itm.new_lot_status = 'hold' AND NEW.status = 'released' THEN
        NEW.status := 'hold';
        NEW.status_reason := COALESCE(NEW.status_reason, 'new lots of the item start on hold');
        NEW.status_changed_at := now();
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_lot_defaults BEFORE INSERT ON stock_lot
    FOR EACH ROW EXECUTE FUNCTION stock_lot_defaults();

-- Every change of status of a lot or an HU, with its reason. Never edited.
CREATE TABLE stock_status_change (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    lot_id uuid REFERENCES stock_lot (id),
    hu_id uuid REFERENCES stock_hu (id),
    from_status text NOT NULL,
    to_status text NOT NULL CHECK (to_status IN ('released', 'hold', 'rejected')),
    reason text NOT NULL CHECK (btrim(reason) <> ''),
    user_id uuid,
    changed_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((lot_id IS NULL) <> (hu_id IS NULL))
);
CREATE INDEX stock_status_change_lot ON stock_status_change (lot_id, changed_at) WHERE lot_id IS NOT NULL;
CREATE INDEX stock_status_change_hu ON stock_status_change (hu_id, changed_at) WHERE hu_id IS NOT NULL;
CREATE TRIGGER stock_status_change_immutable BEFORE UPDATE OR DELETE ON stock_status_change
    FOR EACH ROW EXECUTE FUNCTION erp_immutable();

-- Whether an HU and every HU it sits in are released: goods in a case on
-- a pallet on hold are on hold.
CREATE FUNCTION stock_hu_released(hu uuid) RETURNS boolean
    LANGUAGE sql STABLE AS $$
    WITH RECURSIVE up AS (
        SELECT id, parent_id, status, 1 AS depth FROM stock_hu WHERE id = hu
        UNION ALL
        SELECT h.id, h.parent_id, h.status, up.depth + 1
        FROM stock_hu h JOIN up ON h.id = up.parent_id WHERE up.depth < 20
    )
    SELECT COALESCE(bool_and(status = 'released'), true) FROM up
$$;

-- What of an item in a warehouse may not be used: everything in a
-- warehouse that is not usable; otherwise the goods of lots that are not
-- released, and the goods in HUs that are not released (of released lots,
-- so that nothing counts twice).
CREATE FUNCTION stock_blocked_qty(itm uuid, wh uuid) RETURNS numeric
    LANGUAGE sql STABLE AS $$
    SELECT CASE WHEN NOT w.usable THEN COALESCE((SELECT greatest(qty, 0) FROM stock_level
                                                 WHERE item_id = itm AND warehouse_id = wh), 0)
           ELSE COALESCE((SELECT sum(v.qty) FROM stock_lot_level v JOIN stock_lot l ON l.id = v.lot_id
                          WHERE v.item_id = itm AND v.warehouse_id = wh AND v.qty > 0
                            AND l.status <> 'released'), 0)
              + COALESCE((SELECT sum(v.qty) FROM stock_hu_level v
                          JOIN stock_hu h ON h.id = v.hu_id
                          LEFT JOIN stock_lot l ON l.id = v.lot_id
                          WHERE v.item_id = itm AND v.warehouse_id = wh AND v.qty > 0
                            AND NOT stock_hu_released(h.id)
                            AND (l.id IS NULL OR l.status = 'released')), 0)
           END
    FROM warehouse w WHERE w.id = wh
$$;
