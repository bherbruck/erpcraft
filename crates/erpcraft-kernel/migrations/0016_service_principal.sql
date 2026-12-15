-- Service principals: users that are programs, not people. A service
-- principal is a row of app_user like any user, so roles, attributes,
-- permission rules and the audit log apply to it unchanged. It signs in
-- only with tokens, it is never an administrator, and it belongs to a
-- person: it stops working the moment its owner is deactivated.
--
-- Every existing user is a person, and the checks below hold for all of
-- them, so the upgrade changes no row.
ALTER TABLE app_user
    ADD COLUMN kind text NOT NULL DEFAULT 'person' CHECK (kind IN ('person', 'service')),
    ADD COLUMN code text UNIQUE CHECK (code ~ '^[a-z][a-z0-9_.-]{1,62}$'),
    ADD COLUMN owner_id uuid REFERENCES app_user (id),
    ADD CONSTRAINT app_user_kind_shape CHECK (
        (kind = 'person' AND owner_id IS NULL AND code IS NULL) OR
        (kind = 'service' AND owner_id IS NOT NULL AND code IS NOT NULL AND NOT is_admin));
CREATE INDEX app_user_owner ON app_user (owner_id) WHERE owner_id IS NOT NULL;

-- The owner of a service principal is a person: a principal owning a
-- principal would outlive the person who answers for it. A user does not
-- change kind.
CREATE FUNCTION erp_app_user_kind() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.kind <> OLD.kind THEN
        RAISE EXCEPTION 'a user does not change between person and service principal'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.owner_id IS NOT NULL AND NOT EXISTS (
        SELECT 1 FROM app_user o WHERE o.id = NEW.owner_id AND o.kind = 'person'
    ) THEN
        RAISE EXCEPTION 'the owner of a service principal must be a person'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER app_user_kind BEFORE INSERT OR UPDATE OF kind, owner_id ON app_user
    FOR EACH ROW EXECUTE FUNCTION erp_app_user_kind();

-- What a client may do beyond its rights: which commands it may run at
-- all, and how much and from where. NULL in a column: no limit of that
-- kind. A policy may be set for a person too; only signing in with tokens
-- alone is particular to service principals.
CREATE TABLE client_policy (
    user_id uuid PRIMARY KEY REFERENCES app_user (id) ON DELETE CASCADE,
    -- Command names or patterns: 'sales_order.create', 'item.*',
    -- '*.create'. meta.describe is always allowed.
    allowed_commands text[],
    -- The external systems it may bind keys in. NULL: none.
    key_systems text[],
    requests_per_minute int CHECK (requests_per_minute BETWEEN 1 AND 100000),
    burst int CHECK (burst BETWEEN 1 AND 100000),
    max_concurrent int CHECK (max_concurrent BETWEEN 1 AND 1000),
    -- The addresses it may call from. NULL: any address.
    allowed_cidrs cidr[],
    -- The most records one page of a list returns to it.
    max_page_size int CHECK (max_page_size BETWEEN 1 AND 500),
    -- How long its idempotency keys are kept, when not the default.
    idempotency_hours int CHECK (idempotency_hours BETWEEN 1 AND 9600),
    updated_by uuid REFERENCES app_user (id),
    updated_at timestamptz NOT NULL DEFAULT now()
);
