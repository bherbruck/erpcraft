-- The stock ledger's views of the reporting contract, version 1. Their
-- columns are declared in src/report_views.rs and must not change within
-- the version; see the kernel's src/report_view.rs.
--
-- The views need the reporting contract's own objects (kernel migration
-- 34). On a database whose kernel is behind its modules, the migrator
-- runs this script once the kernel has caught up (erpcraft_db::Migration).
-- erpcraft:requires kernel 34

-- Entity tables get their `custom` column after the migrations have run;
-- a view that shows it adds it first, the same way.
ALTER TABLE item ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';
ALTER TABLE warehouse ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';
ALTER TABLE stock_lot ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';

-- Items belong to no company: a role that may see a company sees them.
CREATE VIEW report_v1.item WITH (security_barrier) AS
SELECT i.id AS item_id,
       i.code AS item_code,
       i.name AS item_name,
       i.uom,
       i.tracking,
       i.weight,
       i.shelf_life_days,
       i.active,
       i.custom
FROM item i
WHERE EXISTS (SELECT 1 FROM report_visible_company);

CREATE VIEW report_v1.warehouse WITH (security_barrier) AS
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
       w.custom
FROM warehouse w
JOIN company c ON c.id = w.company_id
LEFT JOIN site s ON s.id = w.site_id
LEFT JOIN warehouse p ON p.id = w.parent_id
WHERE w.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.stock_on_hand WITH (security_barrier) AS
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
       l.last_cost
FROM stock_level l
JOIN company c ON c.id = l.company_id
JOIN item i ON i.id = l.item_id
JOIN warehouse w ON w.id = l.warehouse_id
WHERE (l.qty <> 0 OR l.value <> 0)
  AND l.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.stock_on_hand_lot WITH (security_barrier) AS
SELECT l.company_id,
       c.code AS company_code,
       l.item_id,
       i.code AS item_code,
       i.name AS item_name,
       i.uom,
       l.warehouse_id,
       w.code AS warehouse_code,
       l.lot_id,
       lot.code AS lot_code,
       lot.status AS lot_status,
       lot.expiry_date,
       lot.manufactured_date,
       l.qty,
       lot.custom AS lot_custom
FROM stock_lot_level l
JOIN company c ON c.id = l.company_id
JOIN item i ON i.id = l.item_id
JOIN warehouse w ON w.id = l.warehouse_id
JOIN stock_lot lot ON lot.id = l.lot_id
WHERE l.qty <> 0
  AND l.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.stock_on_hand_hu WITH (security_barrier) AS
SELECT l.company_id,
       c.code AS company_code,
       l.hu_id,
       hu.code AS hu_code,
       hu.kind AS hu_kind,
       hu.status AS hu_status,
       hu.parent_id AS parent_hu_id,
       parent.code AS parent_hu_code,
       l.item_id,
       i.code AS item_code,
       i.name AS item_name,
       i.uom,
       l.warehouse_id,
       w.code AS warehouse_code,
       l.lot_id,
       lot.code AS lot_code,
       l.qty
FROM stock_hu_level l
JOIN company c ON c.id = l.company_id
JOIN stock_hu hu ON hu.id = l.hu_id
LEFT JOIN stock_hu parent ON parent.id = hu.parent_id
JOIN item i ON i.id = l.item_id
JOIN warehouse w ON w.id = l.warehouse_id
LEFT JOIN stock_lot lot ON lot.id = l.lot_id
WHERE l.qty <> 0
  AND l.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.stock_movement WITH (security_barrier) AS
SELECT e.company_id,
       c.code AS company_code,
       e.id AS entry_id,
       e.posting_id,
       e.line_no,
       e.posting_date,
       p.document_id,
       d.doc_type,
       d.number AS document_number,
       e.item_id,
       i.code AS item_code,
       i.name AS item_name,
       i.uom,
       e.warehouse_id,
       w.code AS warehouse_code,
       e.qty,
       e.value,
       e.unit_cost,
       e.qty_after,
       e.value_after,
       e.variance,
       e.revaluation,
       e.hu_id,
       hu.code AS hu_code,
       e.cost_object_id,
       e.reverses_id AS reverses_entry_id,
       COALESCE((
           SELECT jsonb_agg(jsonb_build_object('lot_id', el.lot_id, 'lot_code', lot.code,
                                               'qty', el.qty) ORDER BY lot.code)
           FROM stock_entry_lot el
           JOIN stock_lot lot ON lot.id = el.lot_id
           WHERE el.entry_id = e.id
       ), '[]'::jsonb) AS lots,
       e.created_at
FROM stock_entry e
JOIN company c ON c.id = e.company_id
JOIN item i ON i.id = e.item_id
JOIN warehouse w ON w.id = e.warehouse_id
JOIN posting p ON p.id = e.posting_id
LEFT JOIN document d ON d.id = p.document_id
LEFT JOIN stock_hu hu ON hu.id = e.hu_id
WHERE e.company_id IN (SELECT company_id FROM report_visible_company);

SELECT report_grant_select();
