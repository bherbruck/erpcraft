-- One legal party behind several records: a business that is both a
-- customer and a vendor of the company is kept as a customer record and a
-- vendor record, each with its own terms, accounts and documents. A legal
-- party groups them, so that what the company owes it and what it owes
-- the company can be seen together and netted (see netting).
--
-- A record belongs to at most one legal party. Customers and vendors are
-- shared by all companies, and so are legal parties.

CREATE TABLE legal_party (
    id uuid PRIMARY KEY,
    code text NOT NULL UNIQUE CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE legal_party_member (
    id uuid PRIMARY KEY,
    legal_party_id uuid NOT NULL REFERENCES legal_party (id) ON DELETE CASCADE,
    party_type text NOT NULL CHECK (party_type IN ('customer', 'vendor')),
    party_id uuid NOT NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (party_type, party_id)
);
CREATE INDEX legal_party_member_of ON legal_party_member (legal_party_id);
-- The record exists, and a member stays the record it was made for.
CREATE TRIGGER legal_party_member_check BEFORE INSERT OR UPDATE ON legal_party_member
    FOR EACH ROW EXECUTE FUNCTION party_check();

-- A record that is deleted leaves its legal party.
CREATE FUNCTION legal_party_forget() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM legal_party_member WHERE party_type = TG_ARGV[0] AND party_id = OLD.id;
    RETURN OLD;
END $$;
CREATE TRIGGER legal_party_forget AFTER DELETE ON customer
    FOR EACH ROW EXECUTE FUNCTION legal_party_forget('customer');
CREATE TRIGGER legal_party_forget AFTER DELETE ON vendor
    FOR EACH ROW EXECUTE FUNCTION legal_party_forget('vendor');
