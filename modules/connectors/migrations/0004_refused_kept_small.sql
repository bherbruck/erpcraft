-- Connectors: a request that did not verify is kept small and counted. See
-- "Connectors" in ARCHITECTURE.md.

-- Refused requests are kept at most so many per connection an hour (with
-- the first 4 KiB of the body); the ones past that only add to this count
-- on the newest one kept.
ALTER TABLE connector_event ADD COLUMN more_refused integer NOT NULL DEFAULT 0;
