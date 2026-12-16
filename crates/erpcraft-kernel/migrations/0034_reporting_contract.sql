-- The reporting contract, version 1: a schema of stable views for
-- reporting tools, a role that may read only them, and which database
-- roles may see which companies. See src/report_view.rs and
-- docs/reporting.md.

CREATE SCHEMA report_v1;
COMMENT ON SCHEMA report_v1 IS
    'erpcraft reporting contract, version 1: stable views for reporting tools. '
    'Columns are never renamed, retyped or removed within a version.';

-- Which database roles may read which companies through the report views.
-- A row without a company gives every company. A login role sees the
-- companies granted to it and to every role whose rights it has (USAGE:
-- a member of a NOINHERIT role that has not SET ROLE to it does not).
CREATE TABLE report_access (
    role_name text NOT NULL CHECK (length(role_name) BETWEEN 1 AND 63),
    company_id uuid REFERENCES company (id) ON DELETE CASCADE,
    created_by uuid,
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX report_access_once ON report_access
    (role_name, COALESCE(company_id, '00000000-0000-0000-0000-000000000000'::uuid));

-- The companies the current database role may see in the report views.
-- `current_user` in a view is the role running the query, not the view's
-- owner; the view itself reads report_access with its owner's rights, so
-- the reading role needs no access to it. A role named in report_access
-- that no longer exists matches nobody.
CREATE VIEW report_visible_company WITH (security_barrier) AS
SELECT c.id AS company_id
FROM company c
WHERE EXISTS (
    SELECT 1
    FROM report_access a
    JOIN pg_roles r ON r.rolname = a.role_name
    WHERE (a.company_id IS NULL OR a.company_id = c.id)
      AND pg_has_role(current_user, r.oid, 'USAGE')
);

-- Entity tables get their `custom` column after the migrations have run
-- (custom_field::add_columns); a view that shows it adds it first, the
-- same way.
ALTER TABLE company ADD COLUMN IF NOT EXISTS custom jsonb NOT NULL DEFAULT '{}';

CREATE VIEW report_v1.company WITH (security_barrier) AS
SELECT c.id AS company_id,
       c.code AS company_code,
       c.name AS company_name,
       c.base_currency,
       c.custom
FROM company c
WHERE c.id IN (SELECT company_id FROM report_visible_company);

-- Give erpcraft_report SELECT on every view of the report schemas, when
-- the role exists. Every migration that adds report views ends with it, so
-- the grant does not depend on which user created them.
CREATE FUNCTION report_grant_select() RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    schema_name text;
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'erpcraft_report') THEN
        RETURN;
    END IF;
    FOR schema_name IN
        SELECT nspname FROM pg_namespace WHERE nspname ~ '^report_v[0-9]+$'
    LOOP
        EXECUTE format('GRANT USAGE ON SCHEMA %I TO erpcraft_report', schema_name);
        EXECUTE format('GRANT SELECT ON ALL TABLES IN SCHEMA %I TO erpcraft_report', schema_name);
    END LOOP;
END $$;

-- The reading role. Roles belong to the whole database server, so it may
-- exist already (another database, an operator, a parallel migration).
-- A migrating user that may not create roles leaves it to the operator:
-- deploy/reporting/report_role.sql does the same as a superuser.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'erpcraft_report') THEN
        BEGIN
            CREATE ROLE erpcraft_report NOLOGIN;
        EXCEPTION
            WHEN insufficient_privilege THEN
                RAISE NOTICE 'erpcraft: the role erpcraft_report was not created (the migrating user may not create roles); run deploy/reporting/report_role.sql as a superuser';
            WHEN duplicate_object OR unique_violation THEN
                NULL;
        END;
    END IF;
END $$;

SELECT report_grant_select();
