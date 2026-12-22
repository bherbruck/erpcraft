-- Assets that are built up before they are used, depreciation by units
-- of production, changes of estimate, transfers between classes, and
-- disposals of part of a group of units.
--
-- 1. An asset under construction collects what is posted on its cost
--    object (a dimension value) until it goes into service at that value.
-- 2. Units of production: an estimate of the units an asset will give,
--    and each month's units from statistics, stated by hand, or the days
--    in service times the quantity.
-- 3. A revision changes the estimate from a month on, without restating
--    what was depreciated; disposing of part of a group is one too.
-- 4. A transfer moves an asset to another class and its balances to that
--    class's accounts.

ALTER TABLE asset_class DROP CONSTRAINT asset_class_method_check;
ALTER TABLE asset_class DROP CONSTRAINT asset_class_check1;
ALTER TABLE asset_class
    ADD CONSTRAINT asset_class_method_check
        CHECK (method IN ('straight_line', 'declining_balance', 'units_of_production', 'none')),
    ADD CONSTRAINT asset_class_life_check
        CHECK (method IN ('none', 'units_of_production') OR useful_life_months IS NOT NULL);

ALTER TABLE asset DROP CONSTRAINT asset_method_check;
ALTER TABLE asset DROP CONSTRAINT asset_check1;
ALTER TABLE asset DROP CONSTRAINT asset_status_check;
ALTER TABLE asset DROP CONSTRAINT asset_check4;
ALTER TABLE asset
    -- How many units the asset is (a group bought or raised together); a
    -- disposal of some of them takes their share. Set by the commands.
    ADD COLUMN quantity numeric(20, 6) CHECK (quantity > 0),
    -- Units of production: the units the asset is expected to give over
    -- its life, from where they come each month, and for statistics the
    -- statistical account and the dimension value (the cost object when
    -- not given) to read.
    ADD COLUMN total_units numeric(20, 6) CHECK (total_units > 0),
    ADD COLUMN units_source text CHECK (units_source IN ('stated', 'statistic', 'days')),
    ADD COLUMN units_account_id uuid REFERENCES statistical_account (id),
    ADD COLUMN units_value_id uuid REFERENCES dimension_value (id),
    -- Under construction: the cost object its costs are collected on, and
    -- from when.
    ADD COLUMN cost_object_id uuid REFERENCES dimension_value (id),
    ADD COLUMN construction_from date,
    ADD CONSTRAINT asset_method_check
        CHECK (method IN ('straight_line', 'declining_balance', 'units_of_production', 'none')),
    ADD CONSTRAINT asset_life_check
        CHECK (method IN ('none', 'units_of_production') OR useful_life_months IS NOT NULL),
    ADD CONSTRAINT asset_status_check
        CHECK (status IN ('planned', 'under_construction', 'in_service', 'fully_depreciated',
                          'disposed')),
    ADD CONSTRAINT asset_state_check
        CHECK (status IN ('planned', 'under_construction')
               OR (cost IS NOT NULL AND in_service_date IS NOT NULL)
               OR (status = 'disposed' AND (cost IS NOT NULL OR construction_from IS NOT NULL))),
    ADD CONSTRAINT asset_construction_check
        CHECK (status <> 'under_construction'
               OR (cost IS NULL AND cost_object_id IS NOT NULL AND construction_from IS NOT NULL)),
    ADD CONSTRAINT asset_units_check
        CHECK (units_source IS DISTINCT FROM 'statistic' OR units_account_id IS NOT NULL);
CREATE INDEX asset_cost_object ON asset (cost_object_id) WHERE cost_object_id IS NOT NULL;

-- The asset's commands may rewrite what is otherwise fixed (its cost, its
-- class) by naming the asset in the setting erpcraft.asset_rewrite for
-- the transaction: a transfer moves it to another class, reversing a
-- completion takes it back under construction. Nothing else can.
CREATE OR REPLACE FUNCTION asset_check() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    cls asset_class%ROWTYPE;
BEGIN
    SELECT * INTO cls FROM asset_class WHERE id = NEW.class_id;
    IF cls.company_id IS DISTINCT FROM NEW.company_id THEN
        RAISE EXCEPTION 'the asset class must be one of the asset''s company'
            USING ERRCODE = 'check_violation';
    END IF;
    IF TG_OP = 'INSERT' THEN
        IF NEW.method IS NULL THEN
            NEW.method := cls.method;
            NEW.declining_rate := COALESCE(NEW.declining_rate, cls.declining_rate);
        END IF;
        NEW.useful_life_months := COALESCE(NEW.useful_life_months, cls.useful_life_months);
        RETURN NEW;
    END IF;
    IF current_setting('erpcraft.asset_rewrite', true) = NEW.id::text THEN
        RETURN NEW;
    END IF;
    IF OLD.cost IS NOT NULL AND NEW.cost IS DISTINCT FROM OLD.cost THEN
        RAISE EXCEPTION 'the asset''s cost was capitalised and does not change'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (OLD.cost IS NOT NULL OR OLD.status = 'under_construction')
       AND NEW.class_id <> OLD.class_id THEN
        RAISE EXCEPTION 'a capitalised asset changes its class by a transfer, which moves its balances'
            USING ERRCODE = 'check_violation';
    END IF;
    IF OLD.status = 'under_construction' AND NEW.cost_object_id IS DISTINCT FROM OLD.cost_object_id THEN
        RAISE EXCEPTION 'an asset under construction keeps its cost object'
            USING ERRCODE = 'check_violation';
    END IF;
    IF (NEW.method, NEW.declining_rate, NEW.useful_life_months, NEW.salvage_value,
        NEW.in_service_date, NEW.opening_accumulated, NEW.opening_through, NEW.total_units)
       IS DISTINCT FROM
       (OLD.method, OLD.declining_rate, OLD.useful_life_months, OLD.salvage_value,
        OLD.in_service_date, OLD.opening_accumulated, OLD.opening_through, OLD.total_units)
       AND EXISTS (SELECT 1 FROM asset_depreciation WHERE asset_id = NEW.id AND NOT reversed) THEN
        RAISE EXCEPTION 'the asset has been depreciated: its method, life, rate, salvage value, units and dates no longer change; revise the estimate instead'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;

-- The accounts whose costs on an asset's cost object are moved onto its
-- construction account, per class. A class without any moves the costs on
-- every expense account.
CREATE TABLE asset_cost_source (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    class_id uuid NOT NULL REFERENCES asset_class (id),
    account_id uuid NOT NULL REFERENCES account (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (class_id, account_id)
);
CREATE FUNCTION asset_cost_source_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM asset_class WHERE id = NEW.class_id AND company_id = NEW.company_id)
       OR NOT EXISTS (SELECT 1 FROM account WHERE id = NEW.account_id AND company_id = NEW.company_id) THEN
        RAISE EXCEPTION 'the class and the account must be of the row''s company'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER asset_cost_source_check BEFORE INSERT OR UPDATE ON asset_cost_source
    FOR EACH ROW EXECUTE FUNCTION asset_cost_source_check();

-- A construction run: the costs collected on the cost objects of assets
-- under construction up to its date, moved onto their construction
-- accounts (kind period); or one asset's last costs and its completion,
-- when it goes into service (kind completion).
CREATE TABLE construction_run (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    kind text NOT NULL DEFAULT 'period' CHECK (kind IN ('period', 'completion')),
    asset_id uuid REFERENCES asset (id),
    CHECK ((kind = 'completion') = (asset_id IS NOT NULL))
);
CREATE TRIGGER construction_run_guard BEFORE INSERT OR UPDATE OR DELETE ON construction_run
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();

-- What a run moved, one line per asset and account: amount is what left
-- the account for the construction account (below zero: came back).
-- A completion's line on the asset's cost account is its value.
CREATE TABLE construction_run_line (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    asset_id uuid NOT NULL REFERENCES asset (id),
    kind text NOT NULL CHECK (kind IN ('cost', 'completion')),
    account_id uuid NOT NULL REFERENCES account (id),
    construction_account_id uuid NOT NULL REFERENCES account (id),
    amount numeric(20, 4) NOT NULL CHECK (amount <> 0),
    UNIQUE (document_id, line_no)
);
CREATE INDEX construction_run_line_asset ON construction_run_line (asset_id);
CREATE TRIGGER construction_run_line_guard BEFORE INSERT OR UPDATE OR DELETE ON construction_run_line
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();

-- Each asset's sweeps, in order: sweeps go forward, so that the costs up
-- to a day are moved once. A reversal marks them.
CREATE TABLE asset_cost_sweep (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    asset_id uuid NOT NULL REFERENCES asset (id),
    document_id uuid NOT NULL REFERENCES document (id),
    through date NOT NULL,
    amount numeric(20, 4) NOT NULL,
    reversed boolean NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (document_id, asset_id)
);
CREATE INDEX asset_cost_sweep_asset ON asset_cost_sweep (asset_id, through) WHERE NOT reversed;

-- A change of estimate from a month on: the plan from then is worked out
-- from what is left (cost_basis less accumulated_basis) over what is left
-- (remaining life, or remaining units). Nothing before it is restated. A
-- disposal of part of a group is one too, made by the disposal.
CREATE TABLE asset_revision (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    asset_id uuid NOT NULL REFERENCES asset (id),
    revision_no integer NOT NULL CHECK (revision_no > 0),
    from_month date NOT NULL CHECK (extract(day FROM from_month) = 1),
    kind text NOT NULL CHECK (kind IN ('estimate', 'partial_disposal')),
    document_id uuid REFERENCES document (id),
    reason text,
    method text NOT NULL
        CHECK (method IN ('straight_line', 'declining_balance', 'units_of_production', 'none')),
    declining_rate numeric(7, 4) CHECK (declining_rate > 0 AND declining_rate <= 100),
    remaining_life_months integer CHECK (remaining_life_months BETWEEN 0 AND 1200),
    remaining_units numeric(20, 6) CHECK (remaining_units >= 0),
    salvage_value numeric(20, 4) NOT NULL CHECK (salvage_value >= 0),
    cost_basis numeric(20, 4) NOT NULL CHECK (cost_basis >= 0),
    accumulated_basis numeric(20, 4) NOT NULL CHECK (accumulated_basis >= 0),
    quantity numeric(20, 6) CHECK (quantity > 0),
    reversed boolean NOT NULL DEFAULT false,
    created_by uuid,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (asset_id, revision_no),
    CHECK (salvage_value + accumulated_basis <= cost_basis),
    CHECK (method <> 'declining_balance' OR declining_rate IS NOT NULL)
);
CREATE INDEX asset_revision_document ON asset_revision (document_id) WHERE document_id IS NOT NULL;

-- Units stated by hand for a month, for units of production.
CREATE TABLE asset_usage (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    asset_id uuid NOT NULL REFERENCES asset (id),
    month date NOT NULL CHECK (extract(day FROM month) = 1),
    units numeric(20, 6) NOT NULL CHECK (units >= 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (asset_id, month)
);

-- Moving an asset to another class, with its balances.
CREATE TABLE asset_transfer (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    asset_id uuid NOT NULL REFERENCES asset (id),
    to_class_id uuid NOT NULL REFERENCES asset_class (id),
    -- Set when posted.
    from_class_id uuid REFERENCES asset_class (id),
    cost numeric(20, 4),
    accumulated numeric(20, 4),
    construction numeric(20, 4)
);
CREATE INDEX asset_transfer_asset ON asset_transfer (asset_id);
CREATE TRIGGER asset_transfer_guard BEFORE INSERT OR UPDATE OR DELETE ON asset_transfer
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();

-- A disposal of some of the units of a group (quantity), and the customer
-- a sales invoice for the proceeds is drafted to. The invoice is another
-- module's document: no foreign key, so that this module does not depend
-- on it.
ALTER TABLE asset_disposal
    ADD COLUMN quantity numeric(20, 6) CHECK (quantity > 0),
    ADD COLUMN partial boolean NOT NULL DEFAULT false,
    ADD COLUMN customer_id uuid,
    ADD COLUMN tax_code_id uuid,
    ADD COLUMN sales_invoice_id uuid,
    ADD CONSTRAINT asset_disposal_customer_check
        CHECK (customer_id IS NULL OR proceeds > 0);

-- An asset with sweeps or revisions is in the books.
CREATE OR REPLACE FUNCTION asset_delete_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.source_entry_id IS NOT NULL THEN
        RAISE EXCEPTION 'an asset capitalised from a ledger line cannot be deleted; dispose of it instead'
            USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (SELECT 1 FROM asset_depreciation WHERE asset_id = OLD.id)
       OR EXISTS (SELECT 1 FROM depreciation_run_line WHERE asset_id = OLD.id) THEN
        RAISE EXCEPTION 'the asset has been depreciated, even if that was reversed; dispose of it instead'
            USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (SELECT 1 FROM asset_disposal WHERE asset_id = OLD.id)
       OR EXISTS (SELECT 1 FROM asset_transfer WHERE asset_id = OLD.id) THEN
        RAISE EXCEPTION 'a disposal or transfer names the asset; delete it first, or dispose of the asset'
            USING ERRCODE = 'check_violation';
    END IF;
    IF EXISTS (SELECT 1 FROM asset_cost_sweep WHERE asset_id = OLD.id)
       OR EXISTS (SELECT 1 FROM construction_run WHERE asset_id = OLD.id) THEN
        RAISE EXCEPTION 'costs have been moved onto the asset, even if that was reversed; dispose of it instead'
            USING ERRCODE = 'check_violation';
    END IF;
    DELETE FROM asset_usage WHERE asset_id = OLD.id;
    RETURN OLD;
END $$;
