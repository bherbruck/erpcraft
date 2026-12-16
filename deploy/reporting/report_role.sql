-- erpcraft reporting contract: create the reading role and give it the
-- report views, for a database whose migrating user may not create roles.
-- Run once per erpcraft database, as a superuser or a role with CREATEROLE,
-- after the server has migrated it:
--
--   psql "postgres://<admin>@<db host>/<database>" -f deploy/reporting/report_role.sql
--
-- It is safe to run again. Then create a login per reporting tool, give it
-- erpcraft_report, and list the companies it may see (docs/reporting.md):
--
--   CREATE ROLE bi_reader LOGIN PASSWORD '...' IN ROLE erpcraft_report;
--   -- then, as an erpcraft user with report_access:manage:
--   --   report_access.grant {"role_name": "bi_reader", "company_id": "..."}
--
-- Everything here is plain SQL run as the role running the script. It calls
-- no function of the erpcraft schema: those belong to the application's
-- user, who could change what they do, and this script runs with more
-- rights than that user has. Names resolve in pg_catalog only.
SET search_path = pg_catalog, pg_temp;

-- Nobody but a schema's owner creates objects in `public`. Postgres 14 and
-- older let every role create there; a role that may log in could then
-- plant a table or a function that the application, or this script, later
-- picks up by name. Postgres 15 and later already start that way.
REVOKE CREATE ON SCHEMA public FROM PUBLIC;

DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'erpcraft_report') THEN
        CREATE ROLE erpcraft_report NOLOGIN;
    END IF;
END $$;

-- Usage on every report_vN schema and select on its views.
DO $$
DECLARE
    schema_name text;
BEGIN
    FOR schema_name IN
        SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname ~ '^report_v[0-9]+$'
    LOOP
        EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA %I TO erpcraft_report', schema_name);
        EXECUTE pg_catalog.format(
            'GRANT SELECT ON ALL TABLES IN SCHEMA %I TO erpcraft_report', schema_name);
    END LOOP;
END $$;

-- Views a later migration adds are granted by that migration, as long as
-- the role exists by then.
