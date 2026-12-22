-- A vendor invoice can be due on a date of its own, set when the invoice
-- is drafted: a deferred payment agreed with the vendor (a contract that
-- pays in the next tax year, a consignment paid when sold). The open item
-- the invoice posts is then due that day, whatever its terms say, and
-- earns no early-payment discount.
ALTER TABLE vendor_invoice ADD COLUMN due_date date;
