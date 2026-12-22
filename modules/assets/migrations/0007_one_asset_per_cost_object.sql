-- 1. One asset under construction per cost object: two would each move
--    the same costs onto their construction accounts. The commands check
--    it; the index holds it against two at once.
-- 2. The units of production source of a depreciated asset (where its
--    months' units come from) changes by a revision of its estimate, like
--    its method and life, and not by editing the asset.

DO $$
DECLARE
    taken text;
BEGIN
    SELECT string_agg(codes, '; ') INTO taken
    FROM (SELECT string_agg(code, ', ' ORDER BY code) AS codes
          FROM asset WHERE status = 'under_construction'
          GROUP BY cost_object_id HAVING count(*) > 1) dup;
    IF taken IS NOT NULL THEN
        RAISE EXCEPTION 'assets under construction share a cost object (%): give each its own cost object, or dispose of all but one, before upgrading', taken
            USING ERRCODE = 'check_violation';
    END IF;
END $$;

CREATE UNIQUE INDEX asset_constructing_cost_object ON asset (cost_object_id)
    WHERE status = 'under_construction';

CREATE OR REPLACE FUNCTION asset_check() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    cls asset_class%ROWTYPE;
BEGIN
    SELECT * INTO cls FROM asset_class WHERE id = NEW.class_id;
    IF cls.company_id IS DISTINCT FROM NEW.company_id THEN
        RAISE EXCEPTION 'the asset class must be one of the asset''s company'
            USING ERRCODE = 'check_violation';
    END IF;
    IF TG_OP = 'INSERT' THEN
        IF NEW.method IS NULL THEN
            NEW.method := cls.method;
            NEW.declining_rate := COALESCE(NEW.declining_rate, cls.declining_rate);
        END IF;
        NEW.useful_life_months := COALESCE(NEW.useful_life_months, cls.useful_life_months);
        RETURN NEW;
    END IF;
    IF current_setting('erpcraft.asset_rewrite', true) = NEW.id::text THEN
        RETURN NEW;
    END IF;
    IF OLD.cost IS NOT NULL AND NEW.cost IS DISTINCT FROM OLD.cost THEN
        RAISE EXCEPTION 'the asset''s cost was capitalised and does not change'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (OLD.cost IS NOT NULL OR OLD.status = 'under_construction')
       AND NEW.class_id <> OLD.class_id THEN
        RAISE EXCEPTION 'a capitalised asset changes its class by a transfer, which moves its balances'
            USING ERRCODE = 'check_violation';
    END IF;
    IF OLD.status = 'under_construction' AND NEW.cost_object_id IS DISTINCT FROM OLD.cost_object_id THEN
        RAISE EXCEPTION 'an asset under construction keeps its cost object'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.method, NEW.declining_rate, NEW.useful_life_months, NEW.salvage_value,
        NEW.in_service_date, NEW.opening_accumulated, NEW.opening_through, NEW.total_units,
        NEW.units_source, NEW.units_account_id, NEW.units_value_id)
       IS DISTINCT FROM
       (OLD.method, OLD.declining_rate, OLD.useful_life_months, OLD.salvage_value,
        OLD.in_service_date, OLD.opening_accumulated, OLD.opening_through, OLD.total_units,
        OLD.units_source, OLD.units_account_id, OLD.units_value_id)
       AND EXISTS (SELECT 1 FROM asset_depreciation WHERE asset_id = NEW.id AND NOT reversed) THEN
        RAISE EXCEPTION 'the asset has been depreciated: its method, life, rate, salvage value, units, where its units come from and its dates no longer change; revise the estimate instead'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
