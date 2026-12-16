-- The work-in-progress account a production report posted to. Closing the
-- order relieves work in progress from the accounts its reports used, so
-- that a change to the account rule for `wip` while the order is open does
-- not leave one account with a balance and the other overdrawn. Reports
-- posted before this column existed have none: closing resolves the rule
-- for them, as it did before.
ALTER TABLE production_report
    ADD COLUMN wip_account_id uuid REFERENCES account (id);
