-- Orders tracked by operation: operations as rows beside the order,
-- progress reports, and work in progress posted per report.
--
-- Releasing an order whose bill has a routing valid on the order's date
-- copies the routing onto the order (`production_order_step`), with the
-- quantity to make, the times for it, the rates of each work center then
-- in force and a status. The order stays locked; the steps sit beside it,
-- as recorded time does, and change only through commands.
--
-- A `production_report` is a document per operation and shift: good and
-- scrapped quantities, people's and machines' time, components consumed
-- and, at the last operation, output received. Posting it moves the
-- components and the time into work in progress and the output out of
-- it. Closing the order posts what is left in work in progress to the
-- variances.

ALTER TABLE production_order
    -- The routing the order follows; none for an order not tracked by
    -- operation.
    ADD COLUMN routing_id uuid REFERENCES routing (id);

-- For a tracked order: the operation consuming each component, how it is
-- issued, and what a unit of it was worth when the order was released.
ALTER TABLE production_order_component
    ADD COLUMN operation_seq integer,
    ADD COLUMN issue_method text CHECK (issue_method IN ('backflush', 'manual')),
    ADD COLUMN planned_unit_cost numeric(20, 6);

CREATE TABLE production_order_step (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    seq integer NOT NULL,
    work_center_id uuid NOT NULL REFERENCES work_center (id),
    alternate_work_center_id uuid REFERENCES work_center (id),
    alternate_kind text CHECK (alternate_kind IN ('alternate', 'parallel')),
    description text,
    -- In the product's stock unit.
    planned_qty numeric(20, 6) NOT NULL CHECK (planned_qty > 0),
    setup_hours numeric(20, 6) NOT NULL CHECK (setup_hours >= 0),
    -- Per stock unit of the product.
    run_hours numeric(20, 12) NOT NULL CHECK (run_hours >= 0),
    crew_size numeric(10, 2) NOT NULL CHECK (crew_size > 0),
    -- Setup plus run time for the planned quantity.
    planned_hours numeric(20, 6) NOT NULL CHECK (planned_hours >= 0),
    -- The work center's rates when the order was released.
    labor_rate numeric(20, 6) NOT NULL,
    machine_rate numeric(20, 6) NOT NULL,
    overhead_rate numeric(20, 6) NOT NULL,
    overhead_basis text NOT NULL CHECK (overhead_basis IN ('labor', 'machine')),
    planned_start date NOT NULL,
    planned_end date NOT NULL CHECK (planned_end >= planned_start),
    status text NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'ready', 'in_progress', 'done', 'skipped')),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, seq)
);
CREATE INDEX production_order_step_center ON production_order_step (work_center_id);
CREATE INDEX production_order_step_alternate ON production_order_step (alternate_work_center_id)
    WHERE alternate_work_center_id IS NOT NULL;

CREATE TABLE production_report (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    order_id uuid NOT NULL REFERENCES document (id),
    step_id uuid NOT NULL REFERENCES production_order_step (id),
    -- Where it was done: the step's work center or its alternate.
    work_center_id uuid NOT NULL REFERENCES work_center (id),
    shift text CHECK (shift <> ''),
    good_qty numeric(20, 6) NOT NULL DEFAULT 0 CHECK (good_qty >= 0),
    scrap_qty numeric(20, 6) NOT NULL DEFAULT 0 CHECK (scrap_qty >= 0),
    scrap_reason_id uuid REFERENCES scrap_reason (id),
    -- Elapsed hours, people working them, and machine hours.
    hours numeric(20, 6) NOT NULL DEFAULT 0 CHECK (hours >= 0),
    crew_size numeric(10, 2) NOT NULL DEFAULT 1 CHECK (crew_size > 0),
    machine_hours numeric(20, 6) NOT NULL DEFAULT 0 CHECK (machine_hours >= 0),
    -- Take the step's backflushed components in proportion.
    backflush boolean NOT NULL DEFAULT true,
    -- Receive the good quantity into stock; at the last step when null.
    receive_output boolean,
    -- The step is done with this report.
    finish boolean NOT NULL DEFAULT false,
    -- Lots of the output received.
    output_lots jsonb NOT NULL DEFAULT '[]',
    -- Filled in when posted: what went into and out of work in progress.
    labor_hours numeric(20, 6),
    labor_cost numeric(20, 6),
    machine_cost numeric(20, 6),
    overhead_cost numeric(20, 6),
    material_cost numeric(20, 6),
    output_qty numeric(20, 6),
    output_value numeric(20, 6),
    CHECK (scrap_qty = 0 OR scrap_reason_id IS NOT NULL)
);
CREATE INDEX production_report_order ON production_report (order_id);
CREATE INDEX production_report_step ON production_report (step_id);
CREATE INDEX production_report_center ON production_report (work_center_id);
CREATE TRIGGER production_report_guard BEFORE INSERT OR UPDATE OR DELETE ON production_report
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();

-- Components a report consumes: named on the draft (`explicit`), or
-- backflushed when it is posted.
CREATE TABLE production_report_component (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    component_id uuid NOT NULL REFERENCES production_order_component (id),
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    lots jsonb NOT NULL DEFAULT '[]',
    explicit boolean NOT NULL DEFAULT true,
    -- What it left stock for, once posted.
    value numeric(20, 6),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, component_id)
);
CREATE INDEX production_report_component_of ON production_report_component (component_id);
CREATE TRIGGER production_report_component_guard
    BEFORE INSERT OR UPDATE OR DELETE ON production_report_component
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
