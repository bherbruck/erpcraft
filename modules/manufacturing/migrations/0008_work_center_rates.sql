-- Work centers that cost their own time, and reasons for scrap.
--
-- A work center already has an activity (what an hour of the simple
-- routing costs) and hours per day. Orders tracked by operation (see
-- manufacturing 9 and 10) cost a work center's time at its own dated
-- rates instead: labor per person-hour, machine per machine hour, and
-- overhead per hour of either. A rate holds from its date until the next
-- one, so a report is costed at the rate of the day the work was done.

ALTER TABLE work_center
    -- Units it can process an hour, where that is known: for planning.
    ADD COLUMN capacity_qty_per_hour numeric(20, 6) CHECK (capacity_qty_per_hour > 0),
    -- A calendar or shift pattern it works by, kept as a reference for
    -- the system that owns calendars.
    ADD COLUMN calendar_code text CHECK (calendar_code <> '');

CREATE TABLE work_center_rate (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    work_center_id uuid NOT NULL REFERENCES work_center (id) ON DELETE CASCADE,
    -- Holds from this day until the next rate's.
    valid_from date NOT NULL,
    -- In the company's accounting currency.
    labor_rate numeric(20, 6) NOT NULL DEFAULT 0 CHECK (labor_rate >= 0),
    machine_rate numeric(20, 6) NOT NULL DEFAULT 0 CHECK (machine_rate >= 0),
    overhead_rate numeric(20, 6) NOT NULL DEFAULT 0 CHECK (overhead_rate >= 0),
    -- What overhead is charged per hour of: person-hours or machine hours.
    overhead_basis text NOT NULL DEFAULT 'labor' CHECK (overhead_basis IN ('labor', 'machine')),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (work_center_id, valid_from)
);

CREATE FUNCTION work_center_rate_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM work_center
                   WHERE id = NEW.work_center_id AND company_id = NEW.company_id) THEN
        RAISE EXCEPTION 'the work center of a rate must belong to its company'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER work_center_rate_check BEFORE INSERT OR UPDATE ON work_center_rate
    FOR EACH ROW EXECUTE FUNCTION work_center_rate_check();

-- Why goods were scrapped. Shared by the companies, as activities are.
CREATE TABLE scrap_reason (
    id uuid PRIMARY KEY,
    code text NOT NULL UNIQUE CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);
