-- Forecast bounds (ARCHITECTURE.md, "Forecasts").
--
-- Entries are dated within the years 1900 to 9999, so that planning's
-- consumption windows (a year at most either side) stay on the calendar.
-- Notes are at most 2000 characters. An entry belongs to a version of its
-- own company: the key says so, not only the code that writes it.
ALTER TABLE forecast_entry
    ADD CONSTRAINT forecast_entry_years
        CHECK (date >= DATE '1900-01-01' AND period_end <= DATE '9999-12-31'),
    ADD CONSTRAINT forecast_entry_note_length CHECK (length(note) <= 2000);
ALTER TABLE forecast_version
    ADD CONSTRAINT forecast_version_note_length CHECK (length(note) <= 2000),
    ADD CONSTRAINT forecast_version_id_company UNIQUE (id, company_id);
ALTER TABLE forecast_entry
    DROP CONSTRAINT forecast_entry_version_id_fkey,
    ADD CONSTRAINT forecast_entry_version_company
        FOREIGN KEY (version_id, company_id)
        REFERENCES forecast_version (id, company_id) ON DELETE CASCADE;
