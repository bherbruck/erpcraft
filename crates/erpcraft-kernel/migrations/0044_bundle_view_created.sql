-- Whether a bundle made the row it recorded, rather than taking over one
-- that was already here (a saved view of the same list and name that the
-- caller owned). Removing the bundle deletes only a view it made.
--
-- Nothing here changes an existing row: the column is added without a
-- default and stays NULL for what was recorded before, which removal reads
-- as "not made by the bundle", so such a view is kept.
ALTER TABLE bundle_item ADD COLUMN created boolean;
