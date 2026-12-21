-- Quality: inspection plans and their characteristics, inspections and
-- their results, nonconformances and their dispositions. See "Quality"
-- in ARCHITECTURE.md. A silo-zone module: it names the kernel's tables
-- only. Items, lots, handling units, warehouses, orders and documents of
-- other modules are kept by id, without a reference: this module reaches
-- them through their commands.

-- What a company's quality work runs as when nobody runs it by hand: the
-- inspections opened when goods come in, and the holds they place.
CREATE TABLE quality_settings (
    company_id uuid PRIMARY KEY REFERENCES company (id),
    run_as_id uuid REFERENCES app_user (id),
    -- The account a scrap disposition's stock adjustment is offset to.
    scrap_account_id uuid,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

-- What to inspect of an item, and when: at receipt, on the first piece of
-- an operation, in process or on the finished goods.
CREATE TABLE inspection_plan (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    item_id uuid NOT NULL,
    stage text NOT NULL CHECK (stage IN ('receipt', 'first_piece', 'in_process', 'final')),
    -- For first_piece and in_process: the operation (its sequence number
    -- on the routing); every operation when null.
    operation_seq integer,
    sample_size integer NOT NULL DEFAULT 1 CHECK (sample_size BETWEEN 1 AND 1000),
    -- Hold the goods (or the operation, for a first piece) while the
    -- inspection is open.
    hold boolean NOT NULL DEFAULT true,
    -- Completing an inspection takes a person's signature, through a task.
    sign_off boolean NOT NULL DEFAULT false,
    signer_role_id uuid REFERENCES role (id),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code),
    CHECK (operation_seq IS NULL OR stage IN ('first_piece', 'in_process')),
    CHECK (NOT sign_off OR signer_role_id IS NOT NULL)
);
CREATE INDEX inspection_plan_item ON inspection_plan (company_id, item_id, stage) WHERE active;

-- One thing a plan checks: a measure against its nominal and tolerances,
-- or an attribute that passes or fails.
CREATE TABLE inspection_characteristic (
    id uuid PRIMARY KEY,
    plan_id uuid NOT NULL REFERENCES inspection_plan (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    position integer NOT NULL DEFAULT 1,
    name text NOT NULL CHECK (name <> ''),
    kind text NOT NULL DEFAULT 'measure' CHECK (kind IN ('measure', 'attribute')),
    nominal numeric(20, 6),
    -- How far below and above the nominal a measure may be.
    tolerance_minus numeric(20, 6) CHECK (tolerance_minus >= 0),
    tolerance_plus numeric(20, 6) CHECK (tolerance_plus >= 0),
    unit text,
    method text,
    -- Samples to measure; the plan's sample size when null.
    sample_size integer CHECK (sample_size BETWEEN 1 AND 1000),
    required boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (plan_id, name),
    CHECK (kind = 'attribute' OR nominal IS NOT NULL)
);

-- The plan's company, filled in from it.
CREATE FUNCTION quality_characteristic_company() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT company_id INTO NEW.company_id FROM inspection_plan WHERE id = NEW.plan_id;
    RETURN NEW;
END;
$$;
CREATE TRIGGER inspection_characteristic_company
    BEFORE INSERT OR UPDATE ON inspection_characteristic
    FOR EACH ROW EXECUTE FUNCTION quality_characteristic_company();

-- One inspection of goods or of an operation, by a plan. Changed only by
-- the module's commands.
CREATE TABLE inspection (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    plan_id uuid NOT NULL REFERENCES inspection_plan (id),
    item_id uuid NOT NULL,
    stage text NOT NULL CHECK (stage IN ('receipt', 'first_piece', 'in_process', 'final')),
    status text NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'awaiting_signature', 'passed', 'failed', 'cancelled')),
    -- What brought it about: a document (a receipt, a production report)
    -- by its type and id.
    source_type text,
    source_id uuid,
    -- For an operation: the production order and the operation's line.
    order_id uuid,
    line_no integer,
    -- The goods: where they are, their lot or handling unit, how many.
    warehouse_id uuid,
    lot_id uuid,
    lot_code text,
    hu_id uuid,
    qty numeric(20, 6) CHECK (qty > 0),
    -- What this inspection put on hold, to take off again.
    held_lot boolean NOT NULL DEFAULT false,
    held_hu boolean NOT NULL DEFAULT false,
    held_step boolean NOT NULL DEFAULT false,
    -- The inspection whose failure this one inspects again, after rework.
    reinspects_id uuid REFERENCES inspection (id),
    -- The signature task, and who signed it.
    task_id uuid,
    signed_by uuid REFERENCES app_user (id),
    note text,
    opened_by uuid NOT NULL REFERENCES app_user (id),
    opened_at timestamptz NOT NULL DEFAULT now(),
    decided_by uuid REFERENCES app_user (id),
    decided_at timestamptz,
    CHECK ((order_id IS NULL) = (line_no IS NULL))
);
CREATE INDEX inspection_open ON inspection (company_id, status)
    WHERE status IN ('open', 'awaiting_signature');
CREATE INDEX inspection_lot ON inspection (lot_id) WHERE lot_id IS NOT NULL;
CREATE INDEX inspection_hu ON inspection (hu_id) WHERE hu_id IS NOT NULL;
CREATE INDEX inspection_order ON inspection (order_id, line_no) WHERE order_id IS NOT NULL;
CREATE INDEX inspection_task ON inspection (task_id) WHERE task_id IS NOT NULL;
-- One inspection per plan for what one document brought in.
CREATE UNIQUE INDEX inspection_once ON inspection (
    plan_id, source_id,
    COALESCE(lot_id, '00000000-0000-0000-0000-000000000000'),
    COALESCE(hu_id, '00000000-0000-0000-0000-000000000000'),
    COALESCE(line_no, 0))
    WHERE source_id IS NOT NULL AND reinspects_id IS NULL AND status <> 'cancelled';

-- What was found, per characteristic and sample. Kept as recorded: a
-- wrong value is set right by recording the sample again, and the latest
-- counts.
CREATE TABLE inspection_result (
    id uuid PRIMARY KEY,
    inspection_id uuid NOT NULL REFERENCES inspection (id),
    company_id uuid NOT NULL REFERENCES company (id),
    characteristic_id uuid NOT NULL REFERENCES inspection_characteristic (id),
    sample_no integer NOT NULL CHECK (sample_no BETWEEN 1 AND 1000),
    value numeric(20, 6),
    passed boolean NOT NULL,
    note text,
    recorded_by uuid NOT NULL REFERENCES app_user (id),
    acting_user_id uuid REFERENCES app_user (id),
    recorded_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
CREATE INDEX inspection_result_of ON inspection_result (inspection_id, characteristic_id, sample_no);
CREATE TRIGGER inspection_result_immutable BEFORE UPDATE OR DELETE ON inspection_result
    FOR EACH ROW EXECUTE FUNCTION erp_immutable();
CREATE TRIGGER inspection_result_no_truncate BEFORE TRUNCATE ON inspection_result
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();

-- Goods (or an operation) that do not conform: from a failed inspection,
-- or raised by hand. Closed once dispositions cover its quantity.
CREATE TABLE nonconformance (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    inspection_id uuid REFERENCES inspection (id),
    item_id uuid NOT NULL,
    source_type text,
    source_id uuid,
    order_id uuid,
    line_no integer,
    warehouse_id uuid,
    lot_id uuid,
    lot_code text,
    hu_id uuid,
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    description text NOT NULL CHECK (description <> ''),
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed')),
    held_lot boolean NOT NULL DEFAULT false,
    held_hu boolean NOT NULL DEFAULT false,
    held_step boolean NOT NULL DEFAULT false,
    raised_by uuid NOT NULL REFERENCES app_user (id),
    raised_at timestamptz NOT NULL DEFAULT now(),
    closed_at timestamptz
);
CREATE INDEX nonconformance_open ON nonconformance (company_id) WHERE status = 'open';
CREATE INDEX nonconformance_lot ON nonconformance (lot_id) WHERE lot_id IS NOT NULL;
CREATE INDEX nonconformance_inspection ON nonconformance (inspection_id)
    WHERE inspection_id IS NOT NULL;

-- What was decided for part or all of a nonconformance, and the document
-- or inspection that carried it out. Kept as decided.
CREATE TABLE disposition (
    id uuid PRIMARY KEY,
    nonconformance_id uuid NOT NULL REFERENCES nonconformance (id),
    company_id uuid NOT NULL REFERENCES company (id),
    kind text NOT NULL CHECK (kind IN ('use_as_is', 'rework', 'return_to_vendor', 'scrap')),
    qty numeric(20, 6) NOT NULL CHECK (qty > 0),
    reason text NOT NULL CHECK (reason <> ''),
    -- The stock adjustment or purchase return it posted or drafted.
    document_id uuid,
    -- The inspection that checks the reworked goods.
    reinspection_id uuid REFERENCES inspection (id),
    decided_by uuid NOT NULL REFERENCES app_user (id),
    acting_user_id uuid REFERENCES app_user (id),
    decided_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX disposition_of ON disposition (nonconformance_id);
CREATE TRIGGER disposition_immutable BEFORE UPDATE OR DELETE ON disposition
    FOR EACH ROW EXECUTE FUNCTION erp_immutable();
CREATE TRIGGER disposition_no_truncate BEFORE TRUNCATE ON disposition
    FOR EACH STATEMENT EXECUTE FUNCTION erp_immutable();
