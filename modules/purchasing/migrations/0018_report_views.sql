-- Purchasing views of the reporting contract, version 1: one row per line
-- of purchase orders, receipts and vendor invoices, with the document's
-- header. Their columns are declared in src/report_views.rs and must not
-- change within the version; see the kernel's src/report_view.rs.
--
-- The views need the reporting contract's own objects (kernel migration
-- 34). On a database whose kernel is behind its modules, the migrator
-- runs this script once the kernel has caught up (erpcraft_db::Migration).
-- erpcraft:requires kernel 34

ALTER TABLE vendor ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';

CREATE VIEW report_v1.purchase_order_line WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       h.vendor_id,
       v.code AS vendor_code,
       v.name AS vendor_name,
       h.currency,
       h.expected_date,
       l.id AS line_id,
       l.line_no,
       l.item_id,
       i.code AS item_code,
       i.name AS item_name,
       l.charge_id,
       ch.code AS charge_code,
       l.description,
       l.warehouse_id,
       w.code AS warehouse_code,
       l.qty,
       l.uom,
       l.factor,
       l.unit_price,
       l.discount_percent,
       l.discount_amount,
       d.custom,
       COALESCE(d.line_custom -> 'lines' -> (l.id::text), '{}'::jsonb) AS line_custom
FROM purchase_order_line l
JOIN purchase_order h ON h.document_id = l.document_id
JOIN document d ON d.id = l.document_id
JOIN company c ON c.id = d.company_id
LEFT JOIN vendor v ON v.id = h.vendor_id
LEFT JOIN item i ON i.id = l.item_id
LEFT JOIN charge ch ON ch.id = l.charge_id
LEFT JOIN warehouse w ON w.id = l.warehouse_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.purchase_receipt_line WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       h.purchase_order_id,
       od.number AS purchase_order_number,
       oh.vendor_id,
       v.code AS vendor_code,
       v.name AS vendor_name,
       l.id AS line_id,
       l.line_no,
       l.order_line_id,
       ol.item_id,
       i.code AS item_code,
       i.name AS item_name,
       ol.warehouse_id,
       w.code AS warehouse_code,
       l.qty,
       ol.uom,
       l.value,
       l.cost_object_id,
       d.custom,
       COALESCE(d.line_custom -> 'lines' -> (l.id::text), '{}'::jsonb) AS line_custom
FROM purchase_receipt_line l
JOIN purchase_receipt h ON h.document_id = l.document_id
JOIN document d ON d.id = l.document_id
JOIN company c ON c.id = d.company_id
LEFT JOIN purchase_order oh ON oh.document_id = h.purchase_order_id
LEFT JOIN document od ON od.id = h.purchase_order_id
LEFT JOIN vendor v ON v.id = oh.vendor_id
LEFT JOIN purchase_order_line ol ON ol.id = l.order_line_id
LEFT JOIN item i ON i.id = ol.item_id
LEFT JOIN warehouse w ON w.id = ol.warehouse_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.vendor_invoice_line WITH (security_barrier) AS
SELECT d.company_id,
       c.code AS company_code,
       d.id AS document_id,
       d.number AS document_number,
       d.status,
       d.doc_date,
       h.vendor_id,
       v.code AS vendor_code,
       v.name AS vendor_name,
       h.vendor_reference,
       h.currency,
       h.fx_rate,
       h.purchase_order_id,
       od.number AS purchase_order_number,
       l.id AS line_id,
       l.line_no,
       l.order_line_id,
       ol.item_id,
       i.code AS item_code,
       i.name AS item_name,
       l.charge_id,
       ch.code AS charge_code,
       l.account_id,
       a.code AS account_code,
       l.description,
       l.qty,
       l.unit_price,
       l.discount_percent,
       l.discount_amount,
       l.net_amount,
       l.tax_code_id,
       tc.code AS tax_code,
       l.tax_amount,
       d.custom,
       COALESCE(d.line_custom -> 'lines' -> (l.id::text), '{}'::jsonb) AS line_custom
FROM vendor_invoice_line l
JOIN vendor_invoice h ON h.document_id = l.document_id
JOIN document d ON d.id = l.document_id
JOIN company c ON c.id = d.company_id
LEFT JOIN vendor v ON v.id = h.vendor_id
LEFT JOIN document od ON od.id = h.purchase_order_id
LEFT JOIN purchase_order_line ol ON ol.id = l.order_line_id
LEFT JOIN item i ON i.id = ol.item_id
LEFT JOIN charge ch ON ch.id = l.charge_id
LEFT JOIN account a ON a.id = l.account_id
LEFT JOIN tax_code tc ON tc.id = l.tax_code_id
WHERE d.company_id IN (SELECT company_id FROM report_visible_company);

SELECT report_grant_select();
