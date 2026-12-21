-- The line the goods of a shipment line were first ordered on: the line
-- its source line names (a delivery line's order line), or the source line
-- itself. Shipments are counted against it, so that the same goods are not
-- planned twice through an order and its delivery. Set when the shipment
-- is saved; rows from before keep their source line.

ALTER TABLE shipping_shipment_line ADD COLUMN origin_line_id uuid;

UPDATE shipping_shipment_line SET origin_line_id = source_line_id
WHERE source_line_id IS NOT NULL;

CREATE INDEX shipping_shipment_line_origin ON shipping_shipment_line (origin_line_id)
    WHERE origin_line_id IS NOT NULL;

-- The calls shipping made to a carrier's connection, by the key it gave
-- each: an answer is kept only when it comes for one of these, on the
-- connection and in the company it was made in, and (for a label) for the
-- booking it was asked for. A key is not guessable, and the connectors
-- module keeps a key once per connection.
CREATE TABLE shipping_carrier_call (
    key text PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    connection_id uuid NOT NULL,
    -- rate, label, pickup, tender or track.
    what text NOT NULL,
    -- The shipment, or for a tender the tender.
    record_id uuid NOT NULL,
    carrier_account_id uuid REFERENCES shipping_carrier_account (id),
    -- The booking a label or a pickup was asked for.
    booked_at timestamptz,
    -- The connectors module's call, once known.
    call_id uuid,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX shipping_carrier_call_record ON shipping_carrier_call (record_id);
