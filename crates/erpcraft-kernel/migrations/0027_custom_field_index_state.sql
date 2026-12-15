-- How the expression index of an indexed custom field is getting on.
--
-- A build that fails (a stored value that does not cast to the field's
-- kind, a lack of disk) is not tried again at once: the job waits longer
-- after each failure, and the definition shows why it failed, so that
-- whoever manages fields can put it right. A change to the definition
-- clears this and tries again.
ALTER TABLE custom_field
    -- Why the last build failed; NULL once one succeeds.
    ADD COLUMN index_error text,
    -- Builds that failed in a row.
    ADD COLUMN index_failures integer NOT NULL DEFAULT 0 CHECK (index_failures >= 0),
    -- Not before then is the index built again.
    ADD COLUMN index_retry_at timestamptz;
