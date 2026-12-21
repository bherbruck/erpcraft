-- Amending an approved sales order (sales_order.amend).
--
-- A line can carry its own requested date, besides the order's: the day
-- the customer asks for that line's goods. Left out, the order's applies.
--
-- Every amendment of an approved order is kept, numbered per order, with
-- what changed and the order's body before and after it. The rows are
-- written once and never changed.

ALTER TABLE sales_order_line ADD COLUMN requested_date date;

CREATE TABLE sales_order_amendment (
    id uuid PRIMARY KEY,
    document_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    amendment_no integer NOT NULL CHECK (amendment_no > 0),
    version_before integer NOT NULL,
    version_after integer NOT NULL CHECK (version_after > version_before),
    -- Where the amendment came from: manual, edi, intercompany and so on.
    source text NOT NULL CHECK (source ~ '^[a-z_]{1,30}$'),
    reason text,
    changes jsonb NOT NULL,
    before jsonb NOT NULL,
    after jsonb NOT NULL,
    amended_by uuid NOT NULL REFERENCES app_user (id),
    amended_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (document_id, amendment_no)
);

CREATE FUNCTION sales_order_amendment_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'an amendment of a sales order is kept as it was made'
        USING ERRCODE = 'check_violation';
END $$;
CREATE TRIGGER sales_order_amendment_guard BEFORE UPDATE ON sales_order_amendment
    FOR EACH ROW EXECUTE FUNCTION sales_order_amendment_guard();
