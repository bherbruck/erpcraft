-- Statistical quantities: amounts that are not money, kept beside the
-- general ledger with the same postings, dates and dimensions: unit-days,
-- units produced, headcount, floor area. They are KPI numerators and
-- denominators and allocation bases. They live in their own ledger, so
-- they never touch a balance, the trial balance or a money report.

CREATE TABLE statistical_account (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    -- What a quantity counts, such as unit-days, units, people, m2.
    unit text NOT NULL CHECK (unit <> ''),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code),
    UNIQUE (id, company_id)
);

CREATE FUNCTION gl_statistical_account_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND (NEW.company_id <> OLD.company_id OR NEW.unit <> OLD.unit)
        AND EXISTS (SELECT 1 FROM statistical_entry WHERE statistical_account_id = OLD.id) THEN
        RAISE EXCEPTION 'the company and unit of a statistical account with entries do not change'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;

CREATE TABLE statistical_entry (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    posting_id uuid NOT NULL REFERENCES posting (id),
    line_no integer NOT NULL,
    source_line_id uuid,
    statistical_account_id uuid NOT NULL,
    posting_date date NOT NULL,
    qty numeric(20, 6) NOT NULL CHECK (qty <> 0),
    memo text,
    dimension_set_id uuid,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (posting_id, line_no),
    FOREIGN KEY (statistical_account_id, company_id)
        REFERENCES statistical_account (id, company_id),
    FOREIGN KEY (dimension_set_id, company_id) REFERENCES dimension_set (id, company_id)
);
CREATE INDEX statistical_entry_account_date
    ON statistical_entry (company_id, statistical_account_id, posting_date);
CREATE INDEX statistical_entry_dimension_set ON statistical_entry (dimension_set_id)
    WHERE dimension_set_id IS NOT NULL;

CREATE TRIGGER statistical_account_check BEFORE UPDATE ON statistical_account
    FOR EACH ROW EXECUTE FUNCTION gl_statistical_account_check();

CREATE FUNCTION gl_statistical_entry_before_insert() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    pst posting%ROWTYPE;
BEGIN
    SELECT * INTO pst FROM posting WHERE id = NEW.posting_id;
    IF pst.company_id <> NEW.company_id OR pst.posting_date <> NEW.posting_date THEN
        RAISE EXCEPTION 'a statistical entry must carry the company and date of its posting'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER statistical_entry_before_insert BEFORE INSERT ON statistical_entry
    FOR EACH ROW EXECUTE FUNCTION gl_statistical_entry_before_insert();
CREATE TRIGGER statistical_entry_immutable BEFORE UPDATE OR DELETE ON statistical_entry
    FOR EACH ROW EXECUTE FUNCTION erp_immutable();
CREATE TRIGGER statistical_entry_no_truncate BEFORE TRUNCATE ON statistical_entry
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();

-- The statistical journal: a document of quantities stated by hand.
CREATE TABLE statistical_journal_line (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    statistical_account_id uuid NOT NULL REFERENCES statistical_account (id),
    qty numeric(20, 6) NOT NULL CHECK (qty <> 0),
    memo text,
    dimension_value_ids uuid[] NOT NULL DEFAULT '{}',
    UNIQUE (document_id, line_no)
);
CREATE TRIGGER statistical_journal_line_guard
    BEFORE INSERT OR UPDATE OR DELETE ON statistical_journal_line
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
