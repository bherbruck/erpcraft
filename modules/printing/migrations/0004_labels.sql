-- Labels (#5): templates for labels in ZPL or PDF, label printers, and
-- print jobs sent to them with retry.

CREATE TABLE label_template (
    id uuid PRIMARY KEY,
    -- What it labels: an entity, a document type, a record type or a
    -- module's resource, such as item or stock_hu. Checked when saved.
    resource text NOT NULL CHECK (resource ~ '^[a-z][a-z0-9_]{0,62}$'),
    name text NOT NULL CHECK (name <> ''),
    -- Only for this company's records. Null: for every company's.
    company_id uuid REFERENCES company (id),
    format text NOT NULL CHECK (format IN ('zpl', 'pdf')),
    -- ZPL, or the PDF label's lines, with MiniJinja tags.
    body text NOT NULL CHECK (body <> ''),
    -- The PDF label's size; ZPL sets its own.
    width_mm numeric(8, 2) CHECK (width_mm BETWEEN 10 AND 1000),
    height_mm numeric(8, 2) CHECK (height_mm BETWEEN 10 AND 1000),
    is_default boolean NOT NULL DEFAULT false,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX label_template_default
    ON label_template (resource, format, company_id) NULLS NOT DISTINCT
    WHERE is_default;

CREATE TABLE label_printer (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    name text NOT NULL CHECK (name <> ''),
    -- How it is reached: zpl_tcp, spool, or a driver an installation adds.
    kind text NOT NULL CHECK (kind ~ '^[a-z][a-z0-9_]{0,31}$'),
    host text CHECK (char_length(host) <= 253),
    port integer CHECK (port BETWEEN 1 AND 65535),
    -- Where it stands, for people choosing one: a dock, a line, a desk.
    location text,
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE print_job (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    printer_id uuid NOT NULL REFERENCES label_printer (id),
    template_id uuid REFERENCES label_template (id),
    -- The record printed, if any.
    resource text CHECK (resource ~ '^[a-z][a-z0-9_]{0,62}$'),
    record_id uuid,
    content_type text NOT NULL CHECK (content_type IN ('zpl', 'pdf')),
    data bytea NOT NULL,
    copies integer NOT NULL DEFAULT 1 CHECK (copies BETWEEN 1 AND 999),
    status text NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'sent', 'failed', 'cancelled')),
    attempts integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL DEFAULT now(),
    last_error text,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    sent_at timestamptz
);
CREATE INDEX print_job_due ON print_job (next_attempt_at) WHERE status = 'queued';
CREATE INDEX print_job_printer ON print_job (printer_id, created_at);
