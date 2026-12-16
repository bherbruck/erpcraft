-- A cost version may give an item a standard at one site besides (or
-- instead of) the company's: a line names the site. Activating it writes
-- the site's standard (stock's item_site_standard), and stock in that
-- site's warehouses is revalued to it.

ALTER TABLE cost_version_line ADD COLUMN site_id uuid REFERENCES site (id);
ALTER TABLE cost_version_line DROP CONSTRAINT cost_version_line_document_id_item_id_key;
ALTER TABLE cost_version_line ADD CONSTRAINT cost_version_line_item_site
    UNIQUE NULLS NOT DISTINCT (document_id, item_id, site_id);
