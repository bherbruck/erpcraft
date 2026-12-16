-- Module routes (`Module::routes`): a company's binding of a signature
-- route, a route whose callers sign what they send instead of holding a
-- token. The secret checks the signature; what the caller sends runs as
-- the service principal `run_as`, capped by the scopes of the credential
-- that made the binding. The secret is shown once, when made, and never
-- read back by any command.
CREATE TABLE module_route_binding (
    id uuid PRIMARY KEY,
    module text NOT NULL CHECK (module <> ''),
    route text NOT NULL CHECK (route <> ''),
    -- NULL: for no one company.
    company_id uuid REFERENCES company (id),
    run_as uuid NOT NULL REFERENCES app_user (id),
    secret text NOT NULL CHECK (length(secret) >= 24),
    scopes jsonb,
    active boolean NOT NULL DEFAULT true,
    created_by uuid NOT NULL REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX module_route_binding_route ON module_route_binding (module, route) WHERE active;
