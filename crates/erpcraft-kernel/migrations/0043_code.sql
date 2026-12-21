-- Codes (#5): a scanned text linked to the record it names, so that
-- `scan.resolve` can find the record. The text is kept as it is read
-- (trimmed); a GTIN is kept as its 14 digits.
--
-- One text may name several records: a box and what is in it, or the same
-- label in two companies. `scan.resolve` shows each only to those who may
-- read it, so that linking a text never tells whether someone else linked
-- it too. Linking the same text to the same record again changes nothing.
--
-- A code names a record of an entity, a document type, a record type or a
-- module's own table, by resource name and id, and optionally one numbered
-- line of it (an operation of an order). Its company is the record's,
-- copied when it is linked; none for a record of no one company.

CREATE TABLE code (
    id uuid PRIMARY KEY,
    value text NOT NULL CHECK (value <> '' AND value = btrim(value) AND char_length(value) <= 512),
    -- How it is printed or read: code128, gs1_128, qr, datamatrix, gtin,
    -- sscc, code39, other.
    symbology text NOT NULL CHECK (symbology ~ '^[a-z][a-z0-9_]{0,31}$'),
    resource text NOT NULL CHECK (resource ~ '^[a-z][a-z0-9_]{0,62}$'),
    record_id uuid NOT NULL,
    line_no integer CHECK (line_no > 0),
    company_id uuid REFERENCES company (id),
    note text CHECK (char_length(note) <= 500),
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX code_target ON code (value, resource, record_id, COALESCE(line_no, 0));
CREATE INDEX code_record ON code (resource, record_id);
