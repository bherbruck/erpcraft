-- Replenishment, two-bin and kanban cards, and supplies kept only as a
-- level. See "Warehouse work" in ARCHITECTURE.md.

-- Keep a picking location or a bin between a low and a full mark,
-- filled from another location.
CREATE TABLE replenishment_rule (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    item_id uuid NOT NULL,
    location_id uuid NOT NULL,
    from_location_id uuid NOT NULL,
    min_qty numeric NOT NULL CHECK (min_qty >= 0),
    max_qty numeric NOT NULL,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (max_qty > min_qty),
    CHECK (location_id <> from_location_id)
);

CREATE INDEX replenishment_rule_company ON replenishment_rule (company_id);

-- A card on a bin: scanned when the bin is empty, it orders the bin's
-- quantity again, from another location or from a vendor.
CREATE TABLE kanban_card (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    item_id uuid NOT NULL,
    location_id uuid NOT NULL,
    qty numeric NOT NULL CHECK (qty > 0),
    source text NOT NULL DEFAULT 'transfer' CHECK (source IN ('transfer', 'purchase')),
    from_location_id uuid,
    vendor_id uuid,
    unit_price numeric,
    status text NOT NULL DEFAULT 'full' CHECK (status IN ('full', 'empty')),
    emptied_at timestamptz,
    times_emptied integer NOT NULL DEFAULT 0,
    order_id uuid,
    task_id uuid,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code),
    CHECK (source <> 'transfer' OR from_location_id IS NOT NULL),
    CHECK (source <> 'purchase' OR vendor_id IS NOT NULL)
);

-- Supplies not kept in stock (gloves, tape, cleaning cloths): only
-- whether there is enough.
CREATE TABLE supply_item (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    place text,
    level text NOT NULL DEFAULT 'enough' CHECK (level IN ('enough', 'low', 'out')),
    level_changed_at timestamptz,
    level_changed_by uuid REFERENCES app_user (id),
    note text,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);
