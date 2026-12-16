-- The general ledger's views of the reporting contract, version 1. Their
-- columns are declared in src/report_views.rs and must not change within
-- the version; see the kernel's src/report_view.rs.
--
-- The views need the reporting contract's own objects (kernel migration
-- 34). On a database whose kernel is behind its modules, the migrator
-- runs this script once the kernel has caught up (erpcraft_db::Migration).
-- erpcraft:requires kernel 34

-- Entity tables get their `custom` column after the migrations have run;
-- a view that shows it adds it first, the same way.
ALTER TABLE account ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';
ALTER TABLE fiscal_period ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';
ALTER TABLE dimension ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';
ALTER TABLE dimension_value ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';

CREATE VIEW report_v1.account WITH (security_barrier) AS
SELECT a.company_id,
       c.code AS company_code,
       a.id AS account_id,
       a.code AS account_code,
       a.name AS account_name,
       a.account_type,
       a.parent_id,
       p.code AS parent_code,
       a.is_group,
       a.is_bank,
       a.currency,
       a.active,
       a.custom
FROM account a
JOIN company c ON c.id = a.company_id
LEFT JOIN account p ON p.id = a.parent_id
WHERE a.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.fiscal_period WITH (security_barrier) AS
SELECT f.company_id,
       c.code AS company_code,
       f.id AS period_id,
       f.name AS period_name,
       f.start_date,
       f.end_date,
       f.status,
       f.custom
FROM fiscal_period f
JOIN company c ON c.id = f.company_id
WHERE f.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.dimension_value WITH (security_barrier) AS
SELECT v.company_id,
       c.code AS company_code,
       d.id AS dimension_id,
       d.code AS dimension_code,
       d.name AS dimension_name,
       v.id AS value_id,
       v.code AS value_code,
       v.name AS value_name,
       v.active,
       v.start_date,
       v.end_date,
       v.status,
       v.closed_on,
       v.custom
FROM dimension_value v
JOIN dimension d ON d.id = v.dimension_id
JOIN company c ON c.id = v.company_id
WHERE v.company_id IN (SELECT company_id FROM report_visible_company);

CREATE VIEW report_v1.gl_entry WITH (security_barrier) AS
SELECT e.company_id,
       c.code AS company_code,
       e.id AS entry_id,
       e.posting_id,
       e.line_no,
       e.posting_date,
       fp.id AS period_id,
       fp.name AS period_name,
       p.document_id,
       d.doc_type,
       d.number AS document_number,
       p.reverses_id AS reverses_posting_id,
       e.account_id,
       a.code AS account_code,
       a.name AS account_name,
       a.account_type,
       e.debit,
       e.credit,
       e.amount,
       e.currency,
       e.txn_debit,
       e.txn_credit,
       e.fx_rate,
       e.memo,
       e.dimension_set_id,
       COALESCE((
           SELECT jsonb_object_agg(dim.code, val.code)
           FROM dimension_set_value sv
           JOIN dimension dim ON dim.id = sv.dimension_id
           JOIN dimension_value val ON val.id = sv.value_id
           WHERE sv.set_id = e.dimension_set_id
       ), '{}'::jsonb) AS dimensions,
       e.created_at
FROM gl_entry e
JOIN company c ON c.id = e.company_id
JOIN account a ON a.id = e.account_id
JOIN posting p ON p.id = e.posting_id
LEFT JOIN document d ON d.id = p.document_id
LEFT JOIN LATERAL (
    SELECT f.id, f.name
    FROM fiscal_period f
    WHERE f.company_id = e.company_id
      AND e.posting_date BETWEEN f.start_date AND f.end_date
    ORDER BY f.start_date DESC
    LIMIT 1
) fp ON true
WHERE e.company_id IN (SELECT company_id FROM report_visible_company);

-- One row per fiscal period and posting account that has entries up to the
-- period's end: the balance before the period, its debits and credits, and
-- the balance at its end, in the company's currency.
CREATE VIEW report_v1.trial_balance WITH (security_barrier) AS
SELECT f.company_id,
       c.code AS company_code,
       f.id AS period_id,
       f.name AS period_name,
       f.start_date,
       f.end_date,
       a.id AS account_id,
       a.code AS account_code,
       a.name AS account_name,
       a.account_type,
       t.opening_balance,
       t.debit,
       t.credit,
       t.opening_balance + t.debit - t.credit AS closing_balance
FROM fiscal_period f
JOIN company c ON c.id = f.company_id
JOIN account a ON a.company_id = f.company_id AND NOT a.is_group
CROSS JOIN LATERAL (
    SELECT COALESCE(sum(g.debit - g.credit) FILTER (WHERE g.posting_date < f.start_date), 0)
               AS opening_balance,
           COALESCE(sum(g.debit) FILTER (WHERE g.posting_date >= f.start_date), 0) AS debit,
           COALESCE(sum(g.credit) FILTER (WHERE g.posting_date >= f.start_date), 0) AS credit,
           count(*) AS entries
    FROM gl_entry g
    WHERE g.account_id = a.id AND g.posting_date <= f.end_date
) t
WHERE t.entries > 0
  AND f.company_id IN (SELECT company_id FROM report_visible_company);

SELECT report_grant_select();
