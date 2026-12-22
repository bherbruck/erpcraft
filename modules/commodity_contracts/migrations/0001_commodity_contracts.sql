-- Commodity contracts: purchase and sale contracts for a quantity of an
-- item over a delivery window, priced at once or later, the deliveries
-- applied to them, their pricings, amendments, settlements and the
-- accruals that hold delivered goods not yet settled. See "Commodity
-- contracts" in ARCHITECTURE.md. A silo-zone module: it names the
-- kernel's tables only. Parties, items, warehouses, accounts and the
-- documents it reads or drafts are kept by id, without foreign keys to
-- the modules that keep them.

-- The accounts a company's contracts settle and accrue to.
CREATE TABLE commodity_contract_settings (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL UNIQUE REFERENCES company (id),
    -- Purchases: the account a settlement without an order line is
    -- charged to, and the debit side of an accrual.
    purchase_account_id uuid,
    -- Purchases: what is owed for goods delivered and not yet invoiced.
    purchase_accrual_account_id uuid,
    -- Sales: the account a settlement without an order line credits, and
    -- the credit side of an accrual.
    sale_account_id uuid,
    -- Sales: what is due for goods delivered and not yet invoiced.
    sale_accrual_account_id uuid,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE commodity_contract (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    number text NOT NULL,
    direction text NOT NULL CHECK (direction IN ('purchase', 'sale')),
    -- The vendor of a purchase, the customer of a sale.
    party_id uuid NOT NULL,
    item_id uuid NOT NULL,
    -- In the item's stock unit.
    qty numeric(18, 6) NOT NULL CHECK (qty > 0),
    tolerance_percent numeric(9, 4) NOT NULL DEFAULT 0
        CHECK (tolerance_percent >= 0 AND tolerance_percent <= 100),
    delivery_from date NOT NULL,
    delivery_to date NOT NULL CHECK (delivery_to >= delivery_from),
    warehouse_id uuid,
    location text,
    pricing_type text NOT NULL CHECK (pricing_type IN
        ('flat', 'basis', 'hedge_to_arrive', 'price_later', 'minimum_price')),
    currency text NOT NULL,
    futures_symbol text,
    futures_month text CHECK (futures_month ~ '^[0-9]{4}-(0[1-9]|1[0-2])$'),
    futures_price numeric(18, 6),
    basis numeric(18, 6),
    price numeric(18, 6),
    min_price numeric(18, 6),
    provisional_price numeric(18, 6),
    payment_date date,
    -- An order the deliveries come in on, whose line a settlement invoices.
    order_id uuid,
    order_line_id uuid,
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'closed', 'cancelled')),
    version integer NOT NULL DEFAULT 1,
    note text,
    close_reason text,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    closed_at timestamptz,
    UNIQUE (company_id, number),
    CHECK ((order_id IS NULL) = (order_line_id IS NULL))
);

CREATE INDEX commodity_contract_match
    ON commodity_contract (company_id, direction, party_id, item_id, status);

-- One fixing of the price of part of a contract. A flat contract has one,
-- made with it.
CREATE TABLE commodity_pricing (
    id uuid PRIMARY KEY,
    contract_id uuid NOT NULL REFERENCES commodity_contract (id),
    company_id uuid NOT NULL REFERENCES company (id),
    seq integer NOT NULL,
    qty numeric(18, 6) NOT NULL CHECK (qty > 0),
    futures_price numeric(18, 6),
    basis numeric(18, 6),
    price numeric(18, 6) NOT NULL,
    priced_on date NOT NULL,
    note text,
    settled_qty numeric(18, 6) NOT NULL DEFAULT 0 CHECK (settled_qty >= 0 AND settled_qty <= qty),
    priced_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (contract_id, seq)
);

-- What a change to a contract changed, field by field, and why.
CREATE TABLE commodity_amendment (
    id uuid PRIMARY KEY,
    contract_id uuid NOT NULL REFERENCES commodity_contract (id),
    company_id uuid NOT NULL REFERENCES company (id),
    version integer NOT NULL,
    changes jsonb NOT NULL,
    reason text NOT NULL,
    amended_by uuid NOT NULL REFERENCES app_user (id),
    amended_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (contract_id, version)
);

-- A delivery, or part of one, counted against a contract.
CREATE TABLE commodity_application (
    id uuid PRIMARY KEY,
    contract_id uuid NOT NULL REFERENCES commodity_contract (id),
    company_id uuid NOT NULL REFERENCES company (id),
    source_type text NOT NULL
        CHECK (source_type IN ('purchase_receipt', 'sales_delivery', 'scale_ticket')),
    source_id uuid NOT NULL,
    -- The goods document behind it: the receipt or delivery itself, or
    -- the receipt a ticket made. One delivery is counted once, by either.
    goods_id uuid,
    qty numeric(18, 6) NOT NULL CHECK (qty > 0),
    delivered_on date NOT NULL,
    applied_by uuid NOT NULL REFERENCES app_user (id),
    applied_at timestamptz NOT NULL DEFAULT now(),
    unapplied_by uuid REFERENCES app_user (id),
    unapplied_at timestamptz
);

CREATE INDEX commodity_application_contract ON commodity_application (contract_id)
    WHERE unapplied_at IS NULL;
CREATE INDEX commodity_application_source ON commodity_application (source_type, source_id)
    WHERE unapplied_at IS NULL;
CREATE INDEX commodity_application_goods ON commodity_application (goods_id)
    WHERE unapplied_at IS NULL;

-- An invoice drafted for priced, delivered quantity.
CREATE TABLE commodity_settlement (
    id uuid PRIMARY KEY,
    contract_id uuid NOT NULL REFERENCES commodity_contract (id),
    company_id uuid NOT NULL REFERENCES company (id),
    seq integer NOT NULL,
    doc_type text NOT NULL,
    document_id uuid,
    qty numeric(18, 6) NOT NULL CHECK (qty > 0),
    amount numeric(18, 4) NOT NULL,
    payment_date date,
    -- [{pricing_id, qty, price}]
    lines jsonb NOT NULL,
    settled_by uuid NOT NULL REFERENCES app_user (id),
    settled_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (contract_id, seq)
);

-- The value of goods delivered and not yet settled, held by a journal
-- entry until the next accrual of the contract reverses it.
CREATE TABLE commodity_accrual (
    id uuid PRIMARY KEY,
    contract_id uuid NOT NULL REFERENCES commodity_contract (id),
    company_id uuid NOT NULL REFERENCES company (id),
    as_of date NOT NULL,
    qty numeric(18, 6) NOT NULL,
    priced_qty numeric(18, 6) NOT NULL,
    provisional_price numeric(18, 6),
    amount numeric(18, 4) NOT NULL,
    journal_entry_id uuid,
    status text NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'reversed')),
    reversed_on date,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX commodity_accrual_open ON commodity_accrual (contract_id)
    WHERE status = 'open';
