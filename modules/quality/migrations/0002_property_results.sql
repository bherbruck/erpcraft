-- A characteristic may set an item property: when an inspection by its
-- plan passes, the mean of the characteristic's latest results is
-- recorded as the inspected item's value of that property (by the
-- property's code, through item_property.record when a module that keeps
-- item properties is installed). Kept as a code, not a reference: this
-- module names no other module's tables.
ALTER TABLE inspection_characteristic
    ADD COLUMN property_code text CHECK (property_code <> '');
