-- Where a ticket's gross came from, as its tare already says: weighed (read
-- from a scale, or reported by a scale's own system) or entered (typed by
-- a person). A typed weight is kept apart from a scale reading.
-- erpcraft:requires kernel 24

ALTER TABLE weighing_ticket
    ADD COLUMN gross_source text CHECK (gross_source IN ('weighed', 'entered'));

UPDATE weighing_ticket
   SET gross_source = CASE WHEN gross_scale_id IS NULL THEN 'entered' ELSE 'weighed' END
 WHERE gross IS NOT NULL;
