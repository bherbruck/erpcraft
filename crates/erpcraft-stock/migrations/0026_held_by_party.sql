-- erpcraft:requires kernel 34
--
-- The party that holds a warehouse: own goods kept at someone else's
-- place (stock on consignment at a customer, goods sent to a processor
-- or a co-packer, a site run by a third party). The stock is still the
-- company's and is valued and posted as before; reports can tell it
-- apart. A party is a customer or a vendor, named by its type and id.
-- Neither table belongs to the stock ledger, so whether the party exists
-- is checked where the table is installed.

ALTER TABLE warehouse
    ADD COLUMN held_by_party_type text CHECK (held_by_party_type IN ('customer', 'vendor')),
    ADD COLUMN held_by_party_id uuid,
    ADD CONSTRAINT warehouse_held_by_party CHECK ((held_by_party_type IS NULL) = (held_by_party_id IS NULL));
CREATE INDEX warehouse_held_by_party ON warehouse (held_by_party_id) WHERE held_by_party_id IS NOT NULL;

CREATE FUNCTION stock_warehouse_held_by() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    found boolean;
BEGIN
    IF NEW.held_by_party_id IS NULL
        OR (TG_OP = 'UPDATE' AND NEW.held_by_party_id IS NOT DISTINCT FROM OLD.held_by_party_id
            AND NEW.held_by_party_type IS NOT DISTINCT FROM OLD.held_by_party_type) THEN
        RETURN NEW;
    END IF;
    IF to_regclass(NEW.held_by_party_type) IS NULL THEN
        RAISE EXCEPTION 'the party holding warehouse % is not a known %', NEW.code, NEW.held_by_party_type
            USING ERRCODE = 'check_violation';
    END IF;
    EXECUTE format('SELECT EXISTS (SELECT 1 FROM %I WHERE id = $1)', NEW.held_by_party_type)
        INTO found USING NEW.held_by_party_id;
    IF NOT found THEN
        RAISE EXCEPTION 'the party holding warehouse % is not a known %', NEW.code, NEW.held_by_party_type
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER stock_warehouse_held_by BEFORE INSERT OR UPDATE ON warehouse
    FOR EACH ROW EXECUTE FUNCTION stock_warehouse_held_by();

-- The reporting contract: columns added at the end.
CREATE OR REPLACE VIEW report_v1.warehouse WITH (security_barrier) AS
SELECT w.company_id,
       c.code AS company_code,
       w.id AS warehouse_id,
       w.code AS warehouse_code,
       w.name AS warehouse_name,
       w.site_id,
       s.code AS site_code,
       w.parent_id,
       p.code AS parent_code,
       w.transit,
       w.usable,
       w.pickable,
       w.active,
       w.custom,
       w.held_by_party_type,
       w.held_by_party_id
FROM warehouse w
JOIN company c ON c.id = w.company_id
LEFT JOIN site s ON s.id = w.site_id
LEFT JOIN warehouse p ON p.id = w.parent_id
WHERE w.company_id IN (SELECT company_id FROM report_visible_company);

CREATE OR REPLACE VIEW report_v1.stock_on_hand WITH (security_barrier) AS
SELECT l.company_id,
       c.code AS company_code,
       l.item_id,
       i.code AS item_code,
       i.name AS item_name,
       i.uom,
       l.warehouse_id,
       w.code AS warehouse_code,
       w.name AS warehouse_name,
       l.qty,
       l.value,
       l.last_cost,
       w.held_by_party_type,
       w.held_by_party_id
FROM stock_level l
JOIN company c ON c.id = l.company_id
JOIN item i ON i.id = l.item_id
JOIN warehouse w ON w.id = l.warehouse_id
WHERE (l.qty <> 0 OR l.value <> 0)
  AND l.company_id IN (SELECT company_id FROM report_visible_company);
