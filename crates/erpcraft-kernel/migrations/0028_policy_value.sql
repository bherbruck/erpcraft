-- Policies that set a value: a tolerance, a default, a price adjustment.
-- A value point's rules have effect 'value' and say the value in `value`,
-- an expression over facts and user; the condition says when the rule
-- applies, as for any rule. No existing row changes: none has effect
-- 'value', and every one keeps `value` NULL.
ALTER TABLE policy_rule DROP CONSTRAINT policy_rule_effect_check;
ALTER TABLE policy_rule ADD CONSTRAINT policy_rule_effect_check
    CHECK (effect IN ('allow', 'refuse', 'approve', 'value'));
ALTER TABLE policy_rule ADD COLUMN value text CHECK (value <> '');
ALTER TABLE policy_rule ADD CONSTRAINT policy_rule_value
    CHECK ((effect = 'value') = (value IS NOT NULL));
