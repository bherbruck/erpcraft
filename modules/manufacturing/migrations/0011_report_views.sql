-- Manufacturing views of the reporting contract, version 1. The columns
-- are declared in src/report_views.rs and must not change within the
-- version; see the kernel's src/report_view.rs.
--
-- The views need the reporting contract's own objects (kernel migration
-- 34). On a database whose kernel is behind its modules, the migrator
-- runs this script once the kernel has caught up (erpcraft_db::Migration).
-- erpcraft:requires kernel 34

CREATE VIEW report_v1.production_order WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       h.due_date,
       h.bom_id,
       b.code AS bom_code,
       b.item_id,
       i.code AS item_code,
       i.name AS item_name,
       h.qty,
       h.uom,
       h.factor,
       h.warehouse_id,
       w.code AS warehouse_code,
       h.cost_object_id,
       d.custom
FROM production_order h
JOIN document d ON d.id = h.document_id
JOIN company c ON c.id = d.company_id
LEFT JOIN bom b ON b.id = h.bom_id
LEFT JOIN item i ON i.id = b.item_id
LEFT JOIN warehouse w ON w.id = h.warehouse_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);

SELECT report_grant_select();
