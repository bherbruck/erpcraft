-- Workforce: crews, shift patterns, who works which shift, and clock
-- events. See "Workforce" in ARCHITECTURE.md. A silo-zone module: it
-- names the kernel's tables only. No pay and no personnel records: a
-- person is a user, and nothing more is kept about them here.

-- A crew: people who work together, with a lead.
CREATE TABLE crew (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    lead_id uuid REFERENCES app_user (id),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

CREATE TABLE crew_member (
    id uuid PRIMARY KEY,
    crew_id uuid NOT NULL REFERENCES crew (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    user_id uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (crew_id, user_id)
);

CREATE INDEX crew_member_user ON crew_member (user_id);

-- A shift pattern: a named set of shifts read in one time zone, for a
-- whole company or for one site or work center (named by code: this
-- module knows no other module's records).
CREATE TABLE shift_pattern (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    time_zone text NOT NULL DEFAULT 'UTC',
    site_code text,
    work_center_code text,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

-- One shift of a pattern: the days it starts on and its hours, local to
-- the pattern's time zone. An end at or before the start is on the next
-- day: the shift crosses midnight (an end equal to the start is 24 hours).
CREATE TABLE shift (
    id uuid PRIMARY KEY,
    shift_pattern_id uuid NOT NULL REFERENCES shift_pattern (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    name text NOT NULL CHECK (name <> ''),
    days text[] NOT NULL DEFAULT ARRAY['mon', 'tue', 'wed', 'thu', 'fri']
        CHECK (cardinality(days) > 0
               AND days <@ ARRAY['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun']),
    start_time text NOT NULL CHECK (start_time ~ '^([01][0-9]|2[0-3]):[0-5][0-9]$'),
    end_time text NOT NULL CHECK (end_time ~ '^([01][0-9]|2[0-3]):[0-5][0-9]$'),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (shift_pattern_id, name)
);

-- A person or a crew works a shift on the days from valid_from to
-- valid_to (the day a shift starts on is the one that counts).
CREATE TABLE shift_assignment (
    id uuid PRIMARY KEY,
    shift_id uuid NOT NULL REFERENCES shift (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    user_id uuid REFERENCES app_user (id),
    crew_id uuid REFERENCES crew (id) ON DELETE CASCADE,
    valid_from date NOT NULL,
    valid_to date,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (num_nonnulls(user_id, crew_id) = 1),
    CHECK (valid_to IS NULL OR valid_to >= valid_from)
);

CREATE INDEX shift_assignment_shift ON shift_assignment (shift_id);
CREATE INDEX shift_assignment_user ON shift_assignment (user_id) WHERE user_id IS NOT NULL;
CREATE INDEX shift_assignment_crew ON shift_assignment (crew_id) WHERE crew_id IS NOT NULL;

-- A row of a crew, a pattern or a shift is of its parent's company, and
-- a crew a shift goes to is of the shift's company.
CREATE FUNCTION workforce_company() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    parent uuid;
BEGIN
    IF TG_TABLE_NAME = 'crew_member' THEN
        SELECT company_id INTO parent FROM crew WHERE id = NEW.crew_id;
    ELSIF TG_TABLE_NAME = 'shift' THEN
        SELECT company_id INTO parent FROM shift_pattern WHERE id = NEW.shift_pattern_id;
    ELSE
        SELECT company_id INTO parent FROM shift WHERE id = NEW.shift_id;
        IF NEW.crew_id IS NOT NULL
           AND (SELECT company_id FROM crew WHERE id = NEW.crew_id) IS DISTINCT FROM parent THEN
            RAISE EXCEPTION 'a shift goes to a crew of its own company'
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    IF NEW.company_id IS NULL THEN
        NEW.company_id := parent;
    ELSIF NEW.company_id IS DISTINCT FROM parent THEN
        RAISE EXCEPTION 'a % is of its parent''s company', TG_TABLE_NAME
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER crew_member_company BEFORE INSERT OR UPDATE ON crew_member
    FOR EACH ROW EXECUTE FUNCTION workforce_company();
CREATE TRIGGER shift_company BEFORE INSERT OR UPDATE ON shift
    FOR EACH ROW EXECUTE FUNCTION workforce_company();
CREATE TRIGGER shift_assignment_company BEFORE INSERT OR UPDATE ON shift_assignment
    FOR EACH ROW EXECUTE FUNCTION workforce_company();

-- A person checked in or out at a station. Kept as it happened: never
-- changed, never removed. A wrong one is set right by another event.
CREATE TABLE clock_event (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    user_id uuid NOT NULL REFERENCES app_user (id),
    direction text NOT NULL CHECK (direction IN ('in', 'out')),
    station text CHECK (station <> '' AND length(station) <= 200),
    at timestamptz NOT NULL DEFAULT now(),
    -- Who recorded it: the user (a device), and the person at it.
    recorded_by uuid NOT NULL REFERENCES app_user (id),
    acting_user_id uuid REFERENCES app_user (id),
    note text CHECK (length(note) <= 2000)
);

CREATE INDEX clock_event_user ON clock_event (company_id, user_id, at DESC);
CREATE TRIGGER clock_event_immutable BEFORE UPDATE OR DELETE ON clock_event
    FOR EACH ROW EXECUTE FUNCTION erp_immutable();
CREATE TRIGGER clock_event_no_truncate BEFORE TRUNCATE ON clock_event
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();
