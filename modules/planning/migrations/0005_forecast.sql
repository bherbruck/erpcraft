-- Dated forecasts (ARCHITECTURE.md, "Time-phased planning (MRP)",
-- "Forecasts").
--
-- A forecast version is one set of dated quantities a company expects to
-- need (demand) or to have come in (supply), per item and warehouse or
-- site: a scenario. Another module or system usually generates it and
-- replaces its entries in bulk; planning does not know where they came
-- from. A version is a draft until it is made active, and active until
-- it is archived. MRP and stock availability read the active versions
-- beside the orders: demand less what sales orders already consume,
-- supply as receipts planned.
CREATE TABLE forecast_version (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    -- The scenario's name, for people.
    name text NOT NULL CHECK (name <> ''),
    status text NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'active', 'archived')),
    -- What generated it, as its generator names itself; empty for one
    -- kept by hand. One version per company and source is active.
    source_system text CHECK (source_system <> ''),
    -- How far before and after its own dates a sales order consumes a
    -- demand entry, in days. A sales order dated within an entry's
    -- period always consumes it.
    consume_back_days int NOT NULL DEFAULT 0 CHECK (consume_back_days BETWEEN 0 AND 366),
    consume_forward_days int NOT NULL DEFAULT 0 CHECK (consume_forward_days BETWEEN 0 AND 366),
    note text CHECK (note <> ''),
    entry_count int NOT NULL DEFAULT 0,
    loaded_at timestamptz,
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);
CREATE UNIQUE INDEX forecast_version_active
    ON forecast_version (company_id, COALESCE(source_system, ''))
    WHERE status = 'active';

CREATE TABLE forecast_entry (
    id uuid PRIMARY KEY,
    version_id uuid NOT NULL REFERENCES forecast_version (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    -- The generator's own key for the entry: a reload with the same key
    -- changes the entry in place and keeps its id.
    source_key text NOT NULL CHECK (source_key <> '' AND length(source_key) <= 200),
    item_id uuid NOT NULL REFERENCES item (id),
    -- Where: a warehouse, or a site when the generator knows no
    -- warehouse (planning places it at a warehouse of the site).
    warehouse_id uuid REFERENCES warehouse (id),
    site_id uuid REFERENCES site (id),
    -- The first day of the period (or the day), and its last day.
    date date NOT NULL,
    period_end date NOT NULL,
    -- In the item's stock unit.
    qty numeric(20, 6) NOT NULL CHECK (qty >= 0),
    kind text NOT NULL CHECK (kind IN ('supply', 'demand')),
    -- What it is for or from, when the generator says.
    cost_object_id uuid REFERENCES dimension_value (id),
    party_type text CHECK (party_type IN ('customer', 'vendor')),
    party_id uuid,
    note text CHECK (note <> ''),
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (version_id, source_key),
    CHECK (warehouse_id IS NOT NULL OR site_id IS NOT NULL),
    CHECK (period_end >= date AND period_end < date + 366),
    CHECK ((party_type IS NULL) = (party_id IS NULL))
);
CREATE INDEX forecast_entry_item ON forecast_entry (item_id, date);
CREATE INDEX forecast_entry_version_date ON forecast_entry (version_id, date);

-- The warehouse an entry is planned at: its own, else a top-level,
-- usable, active warehouse of its site, the one with a reorder rule for
-- the item first, then by code. None when the site has none.
CREATE FUNCTION forecast_warehouse(company uuid, item uuid, warehouse uuid, site uuid)
RETURNS uuid LANGUAGE sql STABLE AS $$
    SELECT COALESCE(warehouse, (
        SELECT w.id FROM warehouse w
        LEFT JOIN reorder_rule r ON r.warehouse_id = w.id AND r.item_id = item
        WHERE w.site_id = site AND w.company_id = company AND w.parent_id IS NULL
          AND NOT w.transit AND w.usable AND w.active
        ORDER BY r.id IS NULL, w.code, w.id
        LIMIT 1))
$$;
