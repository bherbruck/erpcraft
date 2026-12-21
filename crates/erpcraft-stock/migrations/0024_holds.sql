-- Holds by holder, and goods received on hold.
--
-- 1. A lot, a handling unit, or an item in one warehouse (loose goods) can
--    be held by several holders at once: a person (the "manual" holder,
--    which stock_lot.set_status and stock_hu.set_status act as), an open
--    inspection, a count, a recall. Each holder is one row of stock_hold,
--    placed and released on its own; a lot or HU is on hold while any
--    holder remains, and a release takes off only its own holder. A lot or
--    HU that is rejected stays rejected whatever its holders.
--    Lots and HUs already on hold get one manual holder, so that releasing
--    them by hand works as before.
-- 2. An item may say that goods of it received in some movements (a
--    purchase receipt, production output, a customer return) start held,
--    in the posting's own transaction: stock_receive_hold. Lots and HUs
--    the goods go into are held by the rule's holder; loose goods of an
--    untracked item, which have nothing to carry a hold, go to the rule's
--    quarantine warehouse instead, which is not usable.
-- 3. What is blocked counts loose holds: the item in that warehouse.

-- 1.
CREATE TABLE stock_hold (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    lot_id uuid REFERENCES stock_lot (id),
    hu_id uuid REFERENCES stock_hu (id),
    -- Loose goods: the item in the warehouse.
    item_id uuid REFERENCES item (id),
    warehouse_id uuid REFERENCES warehouse (id),
    -- Who holds it: a word ("manual", "inspection", "count") and the id of
    -- the holder's record, "" when there is none.
    holder_type text NOT NULL CHECK (holder_type ~ '^[a-z][a-z0-9_]{0,62}$'),
    holder_id text NOT NULL DEFAULT '' CHECK (length(holder_id) <= 200),
    reason text NOT NULL CHECK (btrim(reason) <> ''),
    held_by uuid,
    held_at timestamptz NOT NULL DEFAULT now(),
    release_reason text,
    released_by uuid,
    released_at timestamptz,
    CHECK (num_nonnulls(lot_id, hu_id, item_id) = 1),
    CHECK ((item_id IS NULL) = (warehouse_id IS NULL))
);
-- One open row per holder of a thing.
CREATE UNIQUE INDEX stock_hold_open_lot ON stock_hold (lot_id, holder_type, holder_id)
    WHERE lot_id IS NOT NULL AND released_at IS NULL;
CREATE UNIQUE INDEX stock_hold_open_hu ON stock_hold (hu_id, holder_type, holder_id)
    WHERE hu_id IS NOT NULL AND released_at IS NULL;
CREATE UNIQUE INDEX stock_hold_open_loose ON stock_hold (item_id, warehouse_id, holder_type, holder_id)
    WHERE item_id IS NOT NULL AND released_at IS NULL;
CREATE INDEX stock_hold_company ON stock_hold (company_id, held_at);

INSERT INTO stock_hold (id, company_id, lot_id, holder_type, holder_id, reason, held_at)
SELECT gen_random_uuid(), company_id, id, 'manual', '',
       COALESCE(NULLIF(btrim(status_reason), ''), 'on hold'), COALESCE(status_changed_at, now())
FROM stock_lot WHERE status = 'hold';
INSERT INTO stock_hold (id, company_id, hu_id, holder_type, holder_id, reason, held_at)
SELECT gen_random_uuid(), company_id, id, 'manual', '',
       COALESCE(NULLIF(btrim(status_reason), ''), 'on hold'), COALESCE(status_changed_at, now())
FROM stock_hu WHERE status = 'hold';

-- A lot or HU made on hold (an item whose new lots start on hold) is held
-- by hand until released.
CREATE FUNCTION stock_hold_new() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status = 'hold' THEN
        IF TG_TABLE_NAME = 'stock_lot' THEN
            INSERT INTO stock_hold (id, company_id, lot_id, holder_type, reason)
            VALUES (gen_random_uuid(), NEW.company_id, NEW.id, 'manual',
                    COALESCE(NULLIF(btrim(NEW.status_reason), ''), 'on hold'))
            ON CONFLICT DO NOTHING;
        ELSE
            INSERT INTO stock_hold (id, company_id, hu_id, holder_type, reason)
            VALUES (gen_random_uuid(), NEW.company_id, NEW.id, 'manual',
                    COALESCE(NULLIF(btrim(NEW.status_reason), ''), 'on hold'))
            ON CONFLICT DO NOTHING;
        END IF;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER stock_lot_hold_new AFTER INSERT ON stock_lot
    FOR EACH ROW EXECUTE FUNCTION stock_hold_new();
CREATE TRIGGER stock_hu_hold_new AFTER INSERT ON stock_hu
    FOR EACH ROW EXECUTE FUNCTION stock_hold_new();

-- 2.
CREATE TABLE stock_receive_hold (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    item_id uuid NOT NULL REFERENCES item (id),
    holder_type text NOT NULL CHECK (holder_type ~ '^[a-z][a-z0-9_]{0,62}$' AND holder_type <> 'manual'),
    holder_id text NOT NULL DEFAULT '' CHECK (length(holder_id) <= 200),
    reason text NOT NULL CHECK (btrim(reason) <> ''),
    -- The movements whose incoming goods start held: purchase_receipt,
    -- production, sales_return, ...
    contexts text[] NOT NULL CHECK (cardinality(contexts) > 0),
    -- Where loose goods of an untracked item are received instead.
    quarantine_warehouse_id uuid REFERENCES warehouse (id),
    created_by uuid,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, item_id, holder_type, holder_id)
);

-- 3. As of stock 17, and goods of an item held loose in the warehouse.
CREATE OR REPLACE FUNCTION stock_blocked_qty(itm uuid, wh uuid) RETURNS numeric
    LANGUAGE sql STABLE AS $$
    SELECT CASE WHEN NOT w.usable
                  OR EXISTS (SELECT 1 FROM stock_hold s
                             WHERE s.item_id = itm AND s.warehouse_id = wh
                               AND s.released_at IS NULL)
                THEN COALESCE((SELECT greatest(qty, 0) FROM stock_level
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
