-- Party views of the reporting contract, version 1: customers and vendors,
-- and the open receivables and payables with their age. Here because this
-- module comes after sales and purchasing, which keep customers and
-- vendors. Their columns are declared in src/report_views.rs and must not
-- change within the version; see the kernel's src/report_view.rs.
--
-- The views need the reporting contract's own objects (kernel migration
-- 34). On a database whose kernel is behind its modules, the migrator
-- runs this script once the kernel has caught up (erpcraft_db::Migration).
-- erpcraft:requires kernel 34

ALTER TABLE customer ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';
ALTER TABLE vendor ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';

-- Parties belong to no company: a role that may see a company sees them.
CREATE VIEW report_v1.party WITH (security_barrier) AS
SELECT p.party_type,
       p.party_id,
       p.party_code,
       p.party_name,
       pp.legal_name,
       pp.trading_name,
       p.active,
       p.custom
FROM (
    SELECT 'customer'::text AS party_type, id AS party_id, code AS party_code,
           name AS party_name, active, custom
    FROM customer
    UNION ALL
    SELECT 'vendor'::text, id, code, name, active, custom
    FROM vendor
) p
LEFT JOIN party_profile pp ON pp.party_type = p.party_type AND pp.party_id = p.party_id
WHERE EXISTS (SELECT 1 FROM report_visible_company);

-- Open items as of today: what is still owed, and how far past due.
CREATE VIEW report_v1.open_item WITH (security_barrier) AS
SELECT o.company_id,
       c.code AS company_code,
       o.id AS open_item_id,
       o.kind,
       o.party_type,
       o.party_id,
       COALESCE(cu.code, v.code) AS party_code,
       COALESCE(cu.name, v.name) AS party_name,
       o.account_id,
       a.code AS account_code,
       o.posting_id,
       p.document_id,
       d.doc_type,
       d.number AS document_number,
       o.doc_date,
       o.due_date,
       o.currency,
       o.amount,
       o.settled,
       o.amount - o.settled AS open_amount,
       o.txn_amount,
       o.txn_settled,
       o.txn_amount - o.txn_settled AS txn_open_amount,
       age.days_overdue,
       CASE
           WHEN age.days_overdue <= 0 THEN 'not_due'
           WHEN age.days_overdue <= 30 THEN '1_30'
           WHEN age.days_overdue <= 60 THEN '31_60'
           WHEN age.days_overdue <= 90 THEN '61_90'
           ELSE 'over_90'
       END AS aging_bucket
FROM open_item o
JOIN company c ON c.id = o.company_id
JOIN account a ON a.id = o.account_id
JOIN posting p ON p.id = o.posting_id
LEFT JOIN document d ON d.id = p.document_id
LEFT JOIN customer cu ON o.party_type = 'customer' AND cu.id = o.party_id
LEFT JOIN vendor v ON o.party_type = 'vendor' AND v.id = o.party_id
CROSS JOIN LATERAL (
    SELECT (current_date - COALESCE(o.due_date, o.doc_date))::integer AS days_overdue
) age
WHERE o.amount <> o.settled
  AND o.company_id IN (SELECT company_id FROM report_visible_company);

SELECT report_grant_select();
