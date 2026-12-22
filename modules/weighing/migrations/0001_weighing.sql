-- Weighing: scales, the vehicles weighed on them with their stored tare,
-- and scale tickets (one vehicle's load weighed in and out, with what was
-- measured of it). See "Weighing" in ARCHITECTURE.md. A silo-zone module:
-- it names the kernel's tables only. Sites, parties, items, warehouses and
-- connections of other modules are kept as plain ids; every table is
-- prefixed with weighing_.
-- erpcraft:requires kernel 24

-- What a company decides once for all its weighing.
CREATE TABLE weighing_settings (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL UNIQUE REFERENCES company (id),
    -- How many days a vehicle's stored tare may be used after it was
    -- weighed; no limit when empty.
    stored_tare_days integer CHECK (stored_tare_days >= 0),
    created_at timestamptz NOT NULL DEFAULT now()
);

-- A scale, at a site, with what it can weigh and, optionally, the
-- connection (connectors module) and action its weight is read through.
CREATE TABLE weighing_scale (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    site_id uuid,
    capacity numeric(20, 4) CHECK (capacity > 0),
    weight_uom text NOT NULL DEFAULT 'kg'
        CHECK (weight_uom IN ('kg', 'g', 't', 'lb', 'oz', 'ton')),
    -- The smallest step it reads in, for what is shown; nothing is rounded
    -- by it.
    division numeric(20, 4) CHECK (division > 0),
    connection_id uuid,
    read_action text,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

-- A vehicle (a truck, a trailer, a container) and its stored tare: its
-- weight empty, to weigh it once when it comes in loaded.
CREATE TABLE weighing_vehicle (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text,
    -- Its owner or carrier, by id.
    party_id uuid,
    tare numeric(20, 4) CHECK (tare > 0),
    tare_uom text NOT NULL DEFAULT 'kg'
        CHECK (tare_uom IN ('kg', 'g', 't', 'lb', 'oz', 'ton')),
    tare_at timestamptz,
    tare_scale_id uuid REFERENCES weighing_scale (id),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

-- A scale ticket: one load weighed. The first weighing opens it (gross for
-- goods coming in, tare for goods going out); the second, or a stored
-- tare, completes it. Weights are set by the weighing commands only.
CREATE TABLE weighing_ticket (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    direction text NOT NULL CHECK (direction IN ('in', 'out', 'transfer')),
    scale_id uuid NOT NULL REFERENCES weighing_scale (id),
    vehicle_id uuid REFERENCES weighing_vehicle (id),
    party_entity text CHECK (party_entity IN ('customer', 'vendor')),
    party_id uuid,
    item_id uuid,
    warehouse_id uuid,
    weight_uom text NOT NULL CHECK (weight_uom IN ('kg', 'g', 't', 'lb', 'oz', 'ton')),
    gross numeric(20, 4) CHECK (gross > 0),
    gross_at timestamptz,
    gross_scale_id uuid REFERENCES weighing_scale (id),
    tare numeric(20, 4) CHECK (tare > 0),
    tare_at timestamptz,
    tare_scale_id uuid REFERENCES weighing_scale (id),
    -- weighed (on a scale), stored (the vehicle's stored tare) or entered.
    tare_source text CHECK (tare_source IN ('weighed', 'stored', 'entered')),
    net numeric(20, 4),
    reference text,
    notes text,
    -- The system the ticket came from and its id there.
    source_system text,
    external_id text,
    -- The ticket this one corrects (voided by the correction).
    corrects_id uuid REFERENCES document (id),
    void_reason text,
    voided_at timestamptz,
    CHECK (gross IS NULL OR tare IS NULL OR gross >= tare),
    CHECK ((external_id IS NULL) = (source_system IS NULL))
);

CREATE INDEX weighing_ticket_company ON weighing_ticket (company_id, direction);
CREATE INDEX weighing_ticket_vehicle ON weighing_ticket (vehicle_id) WHERE vehicle_id IS NOT NULL;
CREATE INDEX weighing_ticket_party ON weighing_ticket (party_id) WHERE party_id IS NOT NULL;
-- A ticket of a source system is received once, unless voided.
CREATE UNIQUE INDEX weighing_ticket_source ON weighing_ticket (company_id, source_system, external_id)
    WHERE external_id IS NOT NULL AND voided_at IS NULL;

-- What was measured of a ticket's load: a number, or a text (a grade).
CREATE TABLE weighing_reading (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    attribute text NOT NULL CHECK (attribute ~ '^[a-z][a-z0-9_]{0,62}$'),
    value numeric(20, 6),
    text_value text,
    uom text,
    CHECK (value IS NOT NULL OR text_value IS NOT NULL),
    UNIQUE (document_id, attribute)
);
