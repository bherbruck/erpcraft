-- Where a command came from: 'api', 'mcp', 'approval', 'subscriber',
-- 'batch:<index>' or 'schedule:<id>'. Rows written before this column
-- existed keep NULL: nobody knows where they came from. Adding a column
-- updates no row, so the immutability trigger does not fire.
ALTER TABLE audit_log ADD COLUMN origin text;
