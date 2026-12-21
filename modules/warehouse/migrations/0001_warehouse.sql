-- Warehouse work (#21): location details, put away, waves and their
-- tasks. See "Warehouse work" in ARCHITECTURE.md. A silo-zone module: it
-- names the kernel's tables only. A stock location, an item, an order or
-- a handling unit is kept here by its id (and the codes a person scans,
-- copied when a task is made); this module never reads their tables and
-- moves no stock itself: it runs the stock commands that do.

-- What the stock ledger does not say about a location: its kind, how
-- much it holds, where it is on the floor and in the walking route.
CREATE TABLE location_detail (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    location_id uuid NOT NULL,
    kind text NOT NULL DEFAULT 'storage'
        CHECK (kind IN ('storage', 'pick', 'bulk', 'staging', 'dock', 'component_bin')),
    capacity numeric CHECK (capacity IS NULL OR capacity >= 0),
    map_x numeric,
    map_y numeric,
    floor text,
    walk_seq integer,
    photo_attachment_id uuid,
    note text,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (location_id)
);

CREATE INDEX location_detail_company ON location_detail (company_id);

-- Where an item (or any item) goes first when it is put away.
CREATE TABLE putaway_rule (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    item_id uuid,
    location_id uuid NOT NULL,
    priority integer NOT NULL DEFAULT 100,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX putaway_rule_company ON putaway_rule (company_id, item_id);

-- A put away done: what went where, where it was suggested to go, and
-- the stock document that moved it.
CREATE TABLE putaway (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    item_id uuid,
    hu_id uuid,
    qty numeric,
    lots jsonb NOT NULL DEFAULT '[]',
    from_location_id uuid NOT NULL,
    to_location_id uuid NOT NULL,
    suggested_location_id uuid,
    moved_by_id uuid,
    done_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX putaway_company ON putaway (company_id, created_at);

-- Orders released to be picked together.
CREATE TABLE pick_wave (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    status text NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'picked', 'delivered', 'cancelled')),
    order_ids jsonb NOT NULL DEFAULT '[]',
    deliveries jsonb NOT NULL DEFAULT '[]',
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    delivered_at timestamptz,
    UNIQUE (company_id, code)
);

-- One walk to one shelf: take a quantity of an item (of one lot) from a
-- location to another. A pick takes it to its order's staging handling
-- unit; a replenishment fills a picking location or a bin.
CREATE TABLE warehouse_task (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    kind text NOT NULL CHECK (kind IN ('pick', 'replenish')),
    wave_id uuid REFERENCES pick_wave (id) ON DELETE CASCADE,
    seq integer NOT NULL DEFAULT 0,
    order_id uuid,
    order_number text,
    order_line_id uuid,
    item_id uuid NOT NULL,
    item_code text NOT NULL,
    lot text,
    expiry_date date,
    from_location_id uuid NOT NULL,
    from_location_code text NOT NULL,
    to_location_id uuid NOT NULL,
    to_location_code text NOT NULL,
    rule_id uuid,
    card_id uuid,
    qty numeric NOT NULL CHECK (qty > 0),
    qty_done numeric NOT NULL DEFAULT 0 CHECK (qty_done >= 0),
    qty_short numeric NOT NULL DEFAULT 0 CHECK (qty_short >= 0),
    status text NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'done', 'short', 'cancelled')),
    claimed_by uuid REFERENCES app_user (id),
    claimed_at timestamptz,
    confirmations jsonb NOT NULL DEFAULT '[]',
    count_id uuid,
    done_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK (qty_done + qty_short <= qty)
);

CREATE INDEX warehouse_task_wave ON warehouse_task (wave_id, seq);
CREATE INDEX warehouse_task_open ON warehouse_task (company_id, item_id, from_location_id)
    WHERE status = 'open';
CREATE INDEX warehouse_task_line ON warehouse_task (order_line_id);

-- The handling unit an order's picked goods wait in, per wave and place.
CREATE TABLE pick_stage (
    wave_id uuid NOT NULL REFERENCES pick_wave (id) ON DELETE CASCADE,
    order_id uuid NOT NULL,
    location_id uuid NOT NULL,
    hu_id uuid NOT NULL,
    hu_code text NOT NULL,
    PRIMARY KEY (wave_id, order_id, location_id)
);
