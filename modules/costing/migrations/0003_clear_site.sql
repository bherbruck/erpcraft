-- A cost version line may clear an item's standard at a site rather than
-- set one: the site then takes the company's standard, and its stock is
-- revalued to it. A site standard otherwise stays until a version sets
-- another, so a version giving only the company's standard of an item
-- leaves its site standards as they are.

ALTER TABLE cost_version_line
    ADD COLUMN clear_site boolean NOT NULL DEFAULT false,
    ADD CONSTRAINT cost_version_line_clear_site CHECK (NOT clear_site OR site_id IS NOT NULL);
