-- Where the server may send requests a user names (a webhook's URL, a
-- person's chat webhook): an installation-wide list of hosts and address
-- ranges. Empty: any public address, as before. With entries: only those.
-- The operator's list in the environment (ERPCRAFT_EGRESS_ALLOW) adds to
-- this one; only the environment can open a private range.
CREATE TABLE egress_allow (
    -- A host name (`hooks.example.com`), a wildcard for its subdomains
    -- (`*.example.com`), or an address range in CIDR form
    -- (`203.0.113.0/24`). Lowercase, as checked when it was added.
    entry text PRIMARY KEY CHECK (entry <> ''),
    note text,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);
