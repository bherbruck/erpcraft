-- Hedging: futures and options contracts, their daily quotes, trades in
-- them, and marking them to market at a period's end. See "Hedging" in
-- ARCHITECTURE.md. A silo-zone module: it names the kernel's tables only;
-- brokers, items and accounts are kept by id, and the journal entries it
-- posts go through published commands.

-- The accounts a mark to market posts to.
CREATE TABLE hedging_settings (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL UNIQUE REFERENCES company (id),
    -- The balance sheet side: what open positions are worth.
    derivative_account_id uuid,
    -- The income statement side: gains and losses on them.
    gain_loss_account_id uuid,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- One futures month of a commodity on an exchange, or an option on it.
CREATE TABLE futures_contract (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    symbol text NOT NULL CHECK (symbol <> ''),
    name text,
    exchange text,
    kind text NOT NULL DEFAULT 'future' CHECK (kind IN ('future', 'option')),
    month text NOT NULL CHECK (month ~ '^[0-9]{4}-(0[1-9]|1[0-2])$'),
    option_type text CHECK (option_type IN ('call', 'put')),
    strike numeric(18, 6),
    -- How much of the commodity one contract is, in `uom`.
    unit_size numeric(18, 6) NOT NULL CHECK (unit_size > 0),
    uom text,
    currency text NOT NULL,
    item_id uuid,
    last_trade_date date,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now(),
    CHECK ((kind = 'option') = (option_type IS NOT NULL AND strike IS NOT NULL))
);

CREATE UNIQUE INDEX futures_contract_key ON futures_contract
    (company_id, symbol, month, kind, COALESCE(option_type, ''), COALESCE(strike, -1));

-- A settlement price of a day. `source` and `source_key` say where it came
-- from, so a source sending it again changes nothing.
CREATE TABLE futures_quote (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    futures_contract_id uuid NOT NULL REFERENCES futures_contract (id),
    quote_date date NOT NULL,
    price numeric(18, 6) NOT NULL,
    source text NOT NULL,
    source_key text NOT NULL,
    recorded_by uuid NOT NULL REFERENCES app_user (id),
    recorded_at timestamptz NOT NULL DEFAULT now(),
    revised_at timestamptz,
    UNIQUE (futures_contract_id, quote_date),
    UNIQUE (company_id, source, source_key)
);

-- A trade: lots bought or sold at a price, through a broker's account.
CREATE TABLE hedge_trade (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    futures_contract_id uuid NOT NULL REFERENCES futures_contract (id),
    side text NOT NULL CHECK (side IN ('buy', 'sell')),
    lots numeric(18, 6) NOT NULL CHECK (lots > 0),
    price numeric(18, 6) NOT NULL,
    trade_date date NOT NULL,
    broker_id uuid,
    account_ref text,
    external_ref text,
    note text,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX hedge_trade_external ON hedge_trade (company_id, external_ref)
    WHERE external_ref IS NOT NULL;
CREATE INDEX hedge_trade_contract ON hedge_trade (futures_contract_id, trade_date);

-- A mark to market at a period's end, and its journal entry.
CREATE TABLE hedge_mark (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    period_end date NOT NULL,
    status text NOT NULL DEFAULT 'posted' CHECK (status IN ('posted', 'reversed')),
    -- [{currency, amount, journal_entry_id}]
    journals jsonb NOT NULL DEFAULT '[]',
    reversed_on date,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX hedge_mark_standing ON hedge_mark (company_id) WHERE status = 'posted';

CREATE TABLE hedge_mark_line (
    id uuid PRIMARY KEY,
    mark_id uuid NOT NULL REFERENCES hedge_mark (id) ON DELETE CASCADE,
    company_id uuid NOT NULL REFERENCES company (id),
    futures_contract_id uuid NOT NULL REFERENCES futures_contract (id),
    net_lots numeric(18, 6) NOT NULL,
    quote_date date NOT NULL,
    quote_price numeric(18, 6) NOT NULL,
    currency text NOT NULL,
    -- What the trades gained (above zero) or lost at the quote.
    value numeric(18, 4) NOT NULL
);
