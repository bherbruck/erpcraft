-- Bundles: a stable code on policy rules, and forms and home pages as
-- kinds of bundle item.
--
-- Nothing here changes an existing row: the code is added without a
-- default (NULL for every rule there is), and the kinds only widen.

-- A rule's code, unique per company (or among the rules of every
-- company): what a bundle matches a rule by, so that a rule whose
-- condition changed is updated in place rather than added again.
ALTER TABLE policy_rule ADD COLUMN code text
    CHECK (code ~ '^[a-z][a-z0-9_.-]*$' AND length(code) <= 100);
CREATE UNIQUE INDEX policy_rule_code ON policy_rule (code, company_id) NULLS NOT DISTINCT
    WHERE code IS NOT NULL;

ALTER TABLE bundle_item DROP CONSTRAINT bundle_item_kind_check;
ALTER TABLE bundle_item ADD CONSTRAINT bundle_item_kind_check CHECK (kind IN (
    'record_type', 'custom_field', 'saved_view', 'wire', 'policy_rule', 'schedule', 'form',
    'home_page'));
