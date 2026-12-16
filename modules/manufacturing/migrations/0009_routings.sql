-- Versioned routings. A bill of materials may have routings: numbered
-- versions, each valid between two dates, listing operations in sequence
-- at work centers (by code, since bills are shared by companies), with a
-- setup time per order, a run time per unit, a crew, and optionally a
-- second work center that may do the operation instead (alternate) or at
-- the same time (parallel).
--
-- An order released on a day when one of its bill's routings is valid is
-- tracked by operation (manufacturing 10). A bill without such a routing
-- keeps the one-step flow: its `bom_operation` rows, if any, are absorbed
-- at standard when the order is completed, as before.
CREATE TABLE routing (
    id uuid PRIMARY KEY,
    bom_id uuid NOT NULL REFERENCES bom (id) ON DELETE CASCADE,
    version integer NOT NULL CHECK (version > 0),
    name text,
    valid_from date NOT NULL,
    valid_to date,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (bom_id, version),
    CHECK (valid_to IS NULL OR valid_to >= valid_from)
);

-- Two active routings of one bill may not be valid on the same day: which
-- one an order follows would be a guess.
CREATE FUNCTION routing_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.bom_id <> OLD.bom_id THEN
        RAISE EXCEPTION 'a routing cannot move to another bill of materials'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.active THEN
        PERFORM pg_advisory_xact_lock(hashtextextended('routing:' || NEW.bom_id::text, 0));
        IF EXISTS (
            SELECT 1 FROM routing r
            WHERE r.bom_id = NEW.bom_id AND r.id <> NEW.id AND r.active
              AND daterange(r.valid_from, r.valid_to, '[]')
                  && daterange(NEW.valid_from, NEW.valid_to, '[]')) THEN
            RAISE EXCEPTION 'another active routing of this bill of materials is valid on some of these days'
                USING ERRCODE = 'check_violation';
        END IF;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER routing_check BEFORE INSERT OR UPDATE ON routing
    FOR EACH ROW EXECUTE FUNCTION routing_check();

CREATE TABLE routing_operation (
    id uuid PRIMARY KEY,
    routing_id uuid NOT NULL REFERENCES routing (id) ON DELETE CASCADE,
    seq integer NOT NULL CHECK (seq > 0),
    work_center_code text NOT NULL CHECK (work_center_code <> ''),
    -- Another work center that may do it: instead (alternate) or beside
    -- the first, sharing the load (parallel).
    alternate_work_center_code text CHECK (alternate_work_center_code <> ''),
    alternate_kind text CHECK (alternate_kind IN ('alternate', 'parallel')),
    description text,
    -- Hours once per order, and per unit of the bill's output unit.
    setup_hours numeric(20, 6) NOT NULL DEFAULT 0 CHECK (setup_hours >= 0),
    run_hours numeric(20, 6) NOT NULL DEFAULT 0 CHECK (run_hours >= 0),
    -- People working the operation at once.
    crew_size numeric(10, 2) NOT NULL DEFAULT 1 CHECK (crew_size > 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (routing_id, seq),
    CHECK ((alternate_work_center_code IS NULL) = (alternate_kind IS NULL))
);

-- The operation that consumes a component (its seq in the routing; the
-- first operation when none), and whether reports take it by themselves
-- (backflush, in proportion to the quantity reported) or only as named.
ALTER TABLE bom_line
    ADD COLUMN operation_seq integer CHECK (operation_seq > 0),
    ADD COLUMN issue_method text NOT NULL DEFAULT 'backflush'
        CHECK (issue_method IN ('backflush', 'manual'));
