-- Netting: settling what a legal party owes the company (receivables of
-- its customer records) against what the company owes it (payables of its
-- vendor records), without money moving. A netting names open items of
-- one currency on both sides and how much of each it settles; the two
-- sides settle the same amount. Posting it settles the items in the
-- open-items ledger and moves the value between the receivables and
-- payables accounts in the general ledger; reversing it opens them again.

CREATE TABLE netting (
    document_id uuid PRIMARY KEY REFERENCES document (id) ON DELETE CASCADE,
    legal_party_id uuid NOT NULL REFERENCES legal_party (id),
    -- The currency of the items netted.
    currency text NOT NULL REFERENCES currency (code)
);
CREATE INDEX netting_legal_party ON netting (legal_party_id);

CREATE TABLE netting_line (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    line_no integer NOT NULL,
    open_item_id uuid NOT NULL REFERENCES open_item (id),
    -- In the item's currency, the way of the item: more than zero for a
    -- debt, less than zero for a credit.
    amount numeric(20, 4) NOT NULL CHECK (amount <> 0),
    UNIQUE (document_id, line_no),
    UNIQUE (document_id, open_item_id)
);
CREATE INDEX netting_line_item ON netting_line (open_item_id);

CREATE TRIGGER netting_guard BEFORE INSERT OR UPDATE OR DELETE ON netting
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
CREATE TRIGGER netting_line_guard BEFORE INSERT OR UPDATE OR DELETE ON netting_line
    FOR EACH ROW EXECUTE FUNCTION erp_document_child_guard();
