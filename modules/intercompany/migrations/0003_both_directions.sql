-- Intercompany both ways, and changes carried over.
--
-- A rule can also mirror the buyer's approved purchase orders to the
-- vendor that stands for the seller as draft sales orders in the selling
-- company, made as a user of the seller, from the seller's warehouse. And
-- an amendment of either document of a mirrored pair (sales_order.amend,
-- purchase_order.amend) is carried over to the other, as a user of the
-- other company: its draft is updated, an approved one amended. What was
-- carried, or why not, is kept with the pair.

ALTER TABLE intercompany_rule
    ADD COLUMN mirror_purchase_orders boolean NOT NULL DEFAULT false,
    ADD COLUMN seller_run_as_user_id uuid REFERENCES app_user (id),
    ADD COLUMN seller_warehouse_id uuid REFERENCES warehouse (id),
    ADD COLUMN carry_amendments boolean NOT NULL DEFAULT true;

CREATE OR REPLACE FUNCTION intercompany_rule_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM intercompany_party WHERE party_type = 'customer'
                   AND party_id = NEW.customer_id AND company_id = NEW.buyer_company_id) THEN
        RAISE EXCEPTION 'the customer of an intercompany rule must stand for the buying company'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM intercompany_party WHERE party_type = 'vendor'
                   AND party_id = NEW.vendor_id AND company_id = NEW.company_id) THEN
        RAISE EXCEPTION 'the vendor of an intercompany rule must stand for the selling company'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.warehouse_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM warehouse WHERE id = NEW.warehouse_id AND company_id = NEW.buyer_company_id) THEN
        RAISE EXCEPTION 'the warehouse of an intercompany rule must be the buying company''s'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.account_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM account WHERE id = NEW.account_id AND company_id = NEW.buyer_company_id) THEN
        RAISE EXCEPTION 'the account of an intercompany rule must be the buying company''s'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.seller_warehouse_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM warehouse WHERE id = NEW.seller_warehouse_id AND company_id = NEW.company_id) THEN
        RAISE EXCEPTION 'the seller''s warehouse of an intercompany rule must be the selling company''s'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.mirror_purchase_orders AND NEW.seller_run_as_user_id IS NULL THEN
        RAISE EXCEPTION 'a rule that mirrors purchase orders names the seller''s user they are drafted as'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;

-- One rule per buyer and vendor for purchase orders, as one per seller and
-- customer for sales.
CREATE UNIQUE INDEX intercompany_rule_vendor ON intercompany_rule (buyer_company_id, vendor_id)
    WHERE mirror_purchase_orders AND active;

ALTER TABLE intercompany_document
    ADD COLUMN carried_status text CHECK (carried_status IN ('carried', 'refused')),
    ADD COLUMN carried_message text,
    ADD COLUMN carried_at timestamptz;
