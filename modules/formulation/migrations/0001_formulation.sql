-- Formulation: what was worked out and saved. A silo-zone module: it
-- names the kernel's tables only. Specifications, items and bills of
-- materials are kept by id, without a reference: this module reaches them
-- through their commands.

-- One formulation saved as a bill of materials: the problem as it was
-- read (limits, costs, property values), the mix found, and the bill
-- written.
CREATE TABLE formulation_run (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    spec_id uuid,
    item_id uuid,
    bom_id uuid,
    bom_code text,
    -- The cost of one unit of the mix, in the company's currency.
    unit_cost numeric(20, 6),
    -- The problem and the result, as formulation.solve returned it.
    result jsonb NOT NULL,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX formulation_run_company ON formulation_run (company_id, created_at);
CREATE INDEX formulation_run_spec ON formulation_run (spec_id) WHERE spec_id IS NOT NULL;
