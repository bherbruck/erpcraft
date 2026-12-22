-- Discount schedules (quality-adjusted receipts): what a measured
-- attribute of goods received (a reading from a scale ticket or a lab)
-- does to the quantity paid for and to the price. A schedule is data,
-- not code: one attribute, a table of steps, and whom it is for.

CREATE TABLE discount_schedule (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    -- The attribute measured, by its key: lower case, digits and _.
    attribute text NOT NULL CHECK (attribute ~ '^[a-z][a-z0-9_]{0,62}$'),
    -- stepped: the step the value falls in gives its shrink and price
    -- adjustment as they are. linear: they are per increment of the value
    -- beyond the step's start (basis over) or below its end (basis under).
    method text NOT NULL DEFAULT 'stepped' CHECK (method IN ('stepped', 'linear')),
    basis text NOT NULL DEFAULT 'over' CHECK (basis IN ('over', 'under')),
    -- For linear: the size of one increment ("per point" is 1).
    increment numeric(20, 6) NOT NULL DEFAULT 1 CHECK (increment > 0),
    -- For linear: how a part of an increment counts: exact, up (a part
    -- counts as a whole) or down (a part does not count).
    rounding text NOT NULL DEFAULT 'exact' CHECK (rounding IN ('exact', 'up', 'down')),
    -- Whom it is for; empty for everyone. The most specific schedule of an
    -- attribute applies: an agreement before a vendor and item, before an
    -- item, before a vendor, before one for everyone.
    item_id uuid REFERENCES item (id),
    vendor_id uuid REFERENCES vendor (id),
    -- An agreement the goods are delivered on (a contract), by its
    -- reference: its number or id, as the module that keeps it names it.
    agreement_ref text CHECK (agreement_ref <> ''),
    -- The charge its price adjustments are reported as.
    charge_id uuid REFERENCES charge (id),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

CREATE INDEX discount_schedule_attribute ON discount_schedule (company_id, attribute)
    WHERE active;

-- A step of a schedule: values above from_value (when given) and at most
-- to_value (when given).
CREATE TABLE discount_schedule_step (
    id uuid PRIMARY KEY,
    schedule_id uuid NOT NULL REFERENCES discount_schedule (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    from_value numeric(20, 6),
    to_value numeric(20, 6),
    -- Percent of the quantity measured that is not paid for (shrink).
    shrink_percent numeric(9, 4) NOT NULL DEFAULT 0
        CHECK (shrink_percent >= 0 AND shrink_percent <= 100),
    -- Added to the price per unit of the order line: below zero a
    -- discount, above zero a premium.
    price_adjustment numeric(20, 6) NOT NULL DEFAULT 0,
    -- Goods measured in this step are not accepted.
    refuse boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (from_value IS NULL OR to_value IS NULL OR from_value < to_value)
);

CREATE INDEX discount_schedule_step_schedule ON discount_schedule_step (schedule_id);

-- A step is of its schedule's company.
CREATE FUNCTION discount_schedule_step_company() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    parent uuid;
BEGIN
    SELECT company_id INTO parent FROM discount_schedule WHERE id = NEW.schedule_id;
    IF NEW.company_id IS NULL THEN
        NEW.company_id := parent;
    ELSIF NEW.company_id IS DISTINCT FROM parent THEN
        RAISE EXCEPTION 'a step is of its schedule''s company' USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER discount_schedule_step_company BEFORE INSERT OR UPDATE ON discount_schedule_step
    FOR EACH ROW EXECUTE FUNCTION discount_schedule_step_company();
