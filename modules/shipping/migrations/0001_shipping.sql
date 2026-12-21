-- Shipping: shipments out and in, their packages, carriers and their
-- accounts, loads with stops and tenders, and what the carriers say on
-- the way. See "Shipping" in ARCHITECTURE.md. A silo-zone module: it names
-- the kernel's tables only. Items, parties, warehouses, handling units and
-- connections of other modules are kept as plain ids; every table is
-- prefixed with shipping_ so that no other module's text names one.
-- erpcraft:requires kernel 24

-- What a company decides once for all its shipments.
CREATE TABLE shipping_settings (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL UNIQUE REFERENCES company (id),
    -- Shipping posts the drafts it ships (a delivery) through their own
    -- posting command, after it commits, as the person who shipped.
    post_on_ship boolean NOT NULL DEFAULT false,
    -- Who counts what a carrier says it delivered: a role of the company.
    receiving_role_id uuid REFERENCES role (id),
    -- A label printer of the printing module, by id.
    label_printer_id uuid,
    -- Days an arrival may be late before the documents that need it are
    -- blocked; 0 blocks as soon as it is expected after it was promised.
    late_tolerance_days integer NOT NULL DEFAULT 0 CHECK (late_tolerance_days >= 0),
    created_at timestamptz NOT NULL DEFAULT now()
);

-- A kind of box, crate, pallet or tote, with its size and its own weight.
CREATE TABLE shipping_package_type (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    length numeric(18, 4) CHECK (length > 0),
    width numeric(18, 4) CHECK (width > 0),
    height numeric(18, 4) CHECK (height > 0),
    dim_uom text NOT NULL DEFAULT 'cm',
    tare_weight numeric(18, 4) NOT NULL DEFAULT 0 CHECK (tare_weight >= 0),
    max_weight numeric(18, 4) CHECK (max_weight > 0),
    weight_uom text NOT NULL DEFAULT 'kg',
    -- Floor positions of a vehicle one takes: 1 for a pallet, 0 for a
    -- parcel that rides on top of others.
    floor_positions numeric(9, 3) NOT NULL DEFAULT 0 CHECK (floor_positions >= 0),
    -- How many may stand on one another on one position.
    stack_limit integer NOT NULL DEFAULT 1 CHECK (stack_limit >= 1),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

-- A carrier the company ships with, and how to reach it: a connection of
-- the connectors module and the names of its actions.
CREATE TABLE shipping_carrier_account (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    -- The carrier's own code, such as its standard alpha code.
    carrier_code text,
    mode text NOT NULL DEFAULT 'parcel' CHECK (mode IN
        ('parcel', 'less_than_truckload', 'truckload', 'courier', 'own_fleet', 'pickup')),
    account_number text,
    -- The vendor the carrier bills as, by id.
    vendor_id uuid,
    connection_id uuid,
    rate_action text,
    label_action text,
    pickup_action text,
    tender_action text,
    track_action text,
    default_service text,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

-- A kind of vehicle or trailer and what it holds.
CREATE TABLE shipping_vehicle_type (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    code text NOT NULL CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    floor_positions numeric(9, 3) CHECK (floor_positions > 0),
    max_weight numeric(18, 4) CHECK (max_weight > 0),
    weight_uom text NOT NULL DEFAULT 'kg',
    max_volume numeric(18, 4) CHECK (max_volume > 0),
    volume_uom text NOT NULL DEFAULT 'm3',
    temperature_controlled boolean NOT NULL DEFAULT false,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (company_id, code)
);

-- A shipment: goods going out, or coming in. Its header; the document is
-- the kernel's.
CREATE TABLE shipping_shipment (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    direction text NOT NULL CHECK (direction IN ('outbound', 'inbound')),
    carrier_account_id uuid REFERENCES shipping_carrier_account (id),
    service text,
    -- Who it goes to or comes from, by id, and what kind of record that
    -- is (the name of its entity).
    party_id uuid,
    party_entity text,
    ship_to text,
    ship_from text,
    -- The warehouse it leaves or reaches, by id.
    warehouse_id uuid,
    reference text,
    -- When it is expected to arrive; and what was first promised.
    expected_date date,
    promised_date date,
    tracking_number text,
    -- Before it is packed: what a planner expects it to take.
    planned_positions numeric(9, 3),
    planned_weight numeric(18, 4),
    planned_volume numeric(18, 4),
    freight_amount numeric(18, 4),
    freight_currency text,
    -- Where freight goes, decided when it ships: invoice, expense or none.
    freight_to text CHECK (freight_to IN ('invoice', 'expense', 'none')),
    freight_billed_document_id uuid,
    -- The load it travels on, and its stop.
    load_id uuid,
    stop_no integer,
    booked_by uuid REFERENCES app_user (id),
    booked_at timestamptz,
    -- The carrier was asked for a label and has not answered yet.
    label_pending boolean NOT NULL DEFAULT false,
    label_error text,
    pickup_confirmation text,
    shipped_by uuid REFERENCES app_user (id),
    shipped_at timestamptz,
    delivered_at timestamptz,
    received_at timestamptz,
    notes text
);

CREATE INDEX shipping_shipment_load ON shipping_shipment (load_id) WHERE load_id IS NOT NULL;
CREATE INDEX shipping_shipment_tracking ON shipping_shipment (tracking_number)
    WHERE tracking_number IS NOT NULL;

-- What a shipment carries: a line of a source document (an order, a
-- delivery), or goods of no document.
CREATE TABLE shipping_shipment_line (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    source_document_id uuid REFERENCES document (id),
    source_line_id uuid,
    item_id uuid,
    description text,
    qty numeric(18, 6) NOT NULL CHECK (qty > 0),
    uom text,
    UNIQUE (document_id, line_no)
);

CREATE INDEX shipping_shipment_line_source ON shipping_shipment_line (source_line_id)
    WHERE source_line_id IS NOT NULL;
CREATE INDEX shipping_shipment_line_item ON shipping_shipment_line (item_id)
    WHERE item_id IS NOT NULL;

CREATE TABLE shipping_package (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    package_no integer NOT NULL CHECK (package_no > 0),
    package_type_id uuid REFERENCES shipping_package_type (id),
    -- The handling unit it is, by id.
    hu_id uuid,
    weight numeric(18, 4) CHECK (weight > 0),
    weight_uom text,
    -- scale, manual, or computed from its contents.
    weight_source text CHECK (weight_source IN ('scale', 'manual', 'computed')),
    weighed_at timestamptz,
    -- What the scale was: a device or station.
    scale text,
    length numeric(18, 4),
    width numeric(18, 4),
    height numeric(18, 4),
    dim_uom text,
    -- Overrides the package type's.
    floor_positions numeric(9, 3),
    stack_limit integer,
    tracking_number text,
    label_attachment_id uuid REFERENCES attachment (id),
    -- Scanned onto its load's vehicle.
    loaded_at timestamptz,
    UNIQUE (document_id, package_no)
);

CREATE INDEX shipping_package_hu ON shipping_package (hu_id) WHERE hu_id IS NOT NULL;

-- Which lines, and how much of each, a package holds. Several lines of
-- several orders may share one package.
CREATE TABLE shipping_package_content (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    package_no integer NOT NULL,
    line_no integer NOT NULL,
    qty numeric(18, 6) NOT NULL CHECK (qty > 0),
    FOREIGN KEY (document_id, package_no) REFERENCES shipping_package (document_id, package_no)
        ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED,
    FOREIGN KEY (document_id, line_no) REFERENCES shipping_shipment_line (document_id, line_no)
        ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED
);

-- What a carrier quoted for a shipment.
CREATE TABLE shipping_rate (
    id uuid PRIMARY KEY,
    shipment_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    carrier_account_id uuid NOT NULL REFERENCES shipping_carrier_account (id),
    service text NOT NULL,
    amount numeric(18, 4) NOT NULL,
    currency text,
    transit_days integer,
    delivery_date date,
    quoted_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX shipping_rate_shipment ON shipping_rate (shipment_id);

-- A load: one trip of one vehicle, with its stops and the shipments it
-- carries.
CREATE TABLE shipping_load (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    carrier_account_id uuid REFERENCES shipping_carrier_account (id),
    vehicle_type_id uuid REFERENCES shipping_vehicle_type (id),
    planned_date date,
    -- The dock door it is loaded at: a station's name.
    dock text,
    trailer_number text,
    seal_number text,
    temperature_min numeric(9, 3),
    temperature_max numeric(9, 3),
    -- The rate agreed in the accepted tender.
    rate numeric(18, 4),
    currency text,
    carrier_reference text,
    dispatched_by uuid REFERENCES app_user (id),
    dispatched_at timestamptz,
    completed_at timestamptz,
    notes text
);

CREATE TABLE shipping_load_stop (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    stop_no integer NOT NULL CHECK (stop_no > 0),
    kind text NOT NULL DEFAULT 'delivery' CHECK (kind IN ('pickup', 'delivery')),
    party_id uuid,
    party_entity text,
    address text,
    appointment_from timestamptz,
    appointment_to timestamptz,
    reference text,
    arrived_at timestamptz,
    departed_at timestamptz,
    UNIQUE (document_id, stop_no)
);

-- Which shipments a load carries, at which stop. A shipment is on one
-- load at most.
CREATE TABLE shipping_load_shipment (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    shipment_id uuid NOT NULL UNIQUE REFERENCES shipping_shipment (document_id),
    stop_no integer NOT NULL,
    FOREIGN KEY (document_id, stop_no) REFERENCES shipping_load_stop (document_id, stop_no)
        DEFERRABLE INITIALLY DEFERRED
);

-- A load offered to a carrier, and its answer.
CREATE TABLE shipping_tender (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    load_id uuid NOT NULL REFERENCES shipping_load (document_id) ON DELETE CASCADE,
    carrier_account_id uuid NOT NULL REFERENCES shipping_carrier_account (id),
    status text NOT NULL DEFAULT 'sent' CHECK (status IN
        ('sent', 'accepted', 'rejected', 'superseded', 'withdrawn')),
    rate numeric(18, 4),
    currency text,
    respond_by timestamptz,
    -- Sent through the carrier's connection, or kept for a person to send.
    channel text NOT NULL CHECK (channel IN ('connection', 'manual')),
    carrier_reference text,
    reason text,
    sent_by uuid NOT NULL REFERENCES app_user (id),
    sent_at timestamptz NOT NULL DEFAULT now(),
    responded_by uuid REFERENCES app_user (id),
    responded_at timestamptz
);

CREATE INDEX shipping_tender_load ON shipping_tender (load_id, sent_at DESC);
CREATE UNIQUE INDEX shipping_tender_live ON shipping_tender (load_id)
    WHERE status IN ('sent', 'accepted');

-- What a carrier, a driver or a person said happened on the way.
CREATE TABLE shipping_tracking_event (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    shipment_id uuid REFERENCES shipping_shipment (document_id) ON DELETE CASCADE,
    load_id uuid REFERENCES shipping_load (document_id) ON DELETE CASCADE,
    -- picked_up, in_transit, out_for_delivery, delayed, exception,
    -- delivered, arrived, departed, temperature, note.
    status text NOT NULL,
    code text,
    description text,
    location text,
    occurred_at timestamptz NOT NULL,
    expected_date date,
    temperature numeric(9, 3),
    -- carrier, person, driver, device.
    source text NOT NULL DEFAULT 'person',
    -- The carrier's own id for the event: the same event twice is kept once.
    external_id text,
    recorded_by uuid NOT NULL REFERENCES app_user (id),
    recorded_at timestamptz NOT NULL DEFAULT now(),
    CHECK (shipment_id IS NOT NULL OR load_id IS NOT NULL)
);

CREATE INDEX shipping_tracking_shipment ON shipping_tracking_event (shipment_id, occurred_at);
CREATE INDEX shipping_tracking_load ON shipping_tracking_event (load_id, occurred_at);
CREATE UNIQUE INDEX shipping_tracking_external
    ON shipping_tracking_event (shipment_id, external_id)
    WHERE external_id IS NOT NULL AND shipment_id IS NOT NULL;

-- Damage, shortage or the wrong goods found on an arrival.
CREATE TABLE shipping_exception (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    shipment_id uuid NOT NULL REFERENCES shipping_shipment (document_id) ON DELETE CASCADE,
    kind text NOT NULL CHECK (kind IN ('damaged', 'short', 'wrong')),
    item_id uuid,
    qty numeric(18, 6) NOT NULL CHECK (qty > 0),
    -- The source document the goods were for, such as a purchase order.
    source_document_id uuid REFERENCES document (id),
    note text,
    photo_ids uuid[] NOT NULL DEFAULT '{}',
    -- The return drafted for it.
    return_document_id uuid REFERENCES document (id),
    return_error text,
    reported_by uuid NOT NULL REFERENCES app_user (id),
    reported_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX shipping_exception_shipment ON shipping_exception (shipment_id);
