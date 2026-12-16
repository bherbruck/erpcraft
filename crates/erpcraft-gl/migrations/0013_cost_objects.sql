-- Cost objects: dimension values with a life (a job, a project, a batch, a
-- work order, a site under construction), dated dimension rules, and which
-- accounts require or refuse which dimensions over time.

-- 1. Dimension rules hold from one day to another. A location that is
--    linked to a new job, batch or project from a date on gets a second
--    rule from that date; postings dated before it still take the first.
--    Without dates a rule holds always, as before. Rules of one dimension
--    and scope cannot overlap in time.
ALTER TABLE dimension_rule
    ADD COLUMN valid_from date,
    ADD COLUMN valid_to date,
    ADD CONSTRAINT dimension_rule_dates
        CHECK (valid_from IS NULL OR valid_to IS NULL OR valid_from <= valid_to);
ALTER TABLE dimension_rule DROP CONSTRAINT dimension_rule_once;

CREATE FUNCTION gl_dimension_rule_overlap() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- Two writers of the same dimension and scope wait for each other.
    PERFORM pg_advisory_xact_lock(hashtextextended(
        'dimension_rule:' || NEW.company_id || ':' || NEW.dimension_id || ':'
            || COALESCE(NEW.scope_type, '') || ':' || COALESCE(NEW.scope_id::text, ''), 0));
    IF EXISTS (SELECT 1 FROM dimension_rule r
               WHERE r.id <> NEW.id
                 AND r.company_id = NEW.company_id
                 AND r.dimension_id = NEW.dimension_id
                 AND r.scope_type IS NOT DISTINCT FROM NEW.scope_type
                 AND r.scope_id IS NOT DISTINCT FROM NEW.scope_id
                 AND daterange(r.valid_from, r.valid_to, '[]')
                     && daterange(NEW.valid_from, NEW.valid_to, '[]')) THEN
        RAISE EXCEPTION 'another dimension rule of this dimension and scope holds on some of the same days'
            USING ERRCODE = 'unique_violation';
    END IF;
    RETURN NEW;
END $$;
-- Named to run after dimension_rule_check, which sets the dimension.
CREATE TRIGGER dimension_rule_overlap BEFORE INSERT OR UPDATE ON dimension_rule
    FOR EACH ROW EXECUTE FUNCTION gl_dimension_rule_overlap();
CREATE INDEX dimension_rule_company_dimension ON dimension_rule (company_id, dimension_id);

-- 2. The life of a dimension value. Postings dated before its start, after
--    its end, or after the day it was closed on are asked of the policy
--    gl.dimension_value_dates, which refuses them unless a rule allows (or
--    sends them for approval).
ALTER TABLE dimension_value
    ADD COLUMN start_date date,
    ADD COLUMN end_date date,
    ADD COLUMN status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
    ADD COLUMN closed_on date,
    ADD CONSTRAINT dimension_value_dates
        CHECK (start_date IS NULL OR end_date IS NULL OR start_date <= end_date),
    ADD CONSTRAINT dimension_value_closed CHECK ((status = 'closed') = (closed_on IS NOT NULL));

-- 3. Which dimensions an account requires or refuses, from one day to
--    another: for one account, or for every account of a type. The rule of
--    the account itself comes before the rule of its type; `allowed` on an
--    account lifts a requirement or refusal of its type.
CREATE TABLE dimension_requirement (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    dimension_id uuid NOT NULL REFERENCES dimension (id),
    account_id uuid REFERENCES account (id),
    account_type text CHECK (account_type IN ('asset', 'liability', 'equity', 'income', 'expense')),
    requirement text NOT NULL CHECK (requirement IN ('required', 'allowed', 'refused')),
    valid_from date,
    valid_to date,
    created_at timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT dimension_requirement_target CHECK ((account_id IS NULL) <> (account_type IS NULL)),
    CONSTRAINT dimension_requirement_dates
        CHECK (valid_from IS NULL OR valid_to IS NULL OR valid_from <= valid_to)
);
CREATE INDEX dimension_requirement_company ON dimension_requirement (company_id);

CREATE FUNCTION gl_dimension_requirement_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM dimension
                   WHERE id = NEW.dimension_id AND company_id = NEW.company_id) THEN
        RAISE EXCEPTION 'the dimension of a requirement must belong to the requirement''s company'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.account_id IS NOT NULL AND NOT EXISTS (
            SELECT 1 FROM account WHERE id = NEW.account_id AND company_id = NEW.company_id) THEN
        RAISE EXCEPTION 'the account of a requirement must belong to the requirement''s company'
            USING ERRCODE = 'check_violation';
    END IF;
    PERFORM pg_advisory_xact_lock(hashtextextended(
        'dimension_requirement:' || NEW.company_id || ':' || NEW.dimension_id || ':'
            || COALESCE(NEW.account_id::text, NEW.account_type), 0));
    IF EXISTS (SELECT 1 FROM dimension_requirement r
               WHERE r.id <> NEW.id
                 AND r.company_id = NEW.company_id
                 AND r.dimension_id = NEW.dimension_id
                 AND r.account_id IS NOT DISTINCT FROM NEW.account_id
                 AND r.account_type IS NOT DISTINCT FROM NEW.account_type
                 AND daterange(r.valid_from, r.valid_to, '[]')
                     && daterange(NEW.valid_from, NEW.valid_to, '[]')) THEN
        RAISE EXCEPTION 'another requirement of this dimension and account holds on some of the same days'
            USING ERRCODE = 'unique_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER dimension_requirement_check BEFORE INSERT OR UPDATE ON dimension_requirement
    FOR EACH ROW EXECUTE FUNCTION gl_dimension_requirement_check();
