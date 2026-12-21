-- Bundles that update and come off again, file fields, gallery views.

-- A custom field can hold a file: the id of an attachment.
ALTER TABLE custom_field DROP CONSTRAINT custom_field_kind_check;
ALTER TABLE custom_field ADD CONSTRAINT custom_field_kind_check CHECK (kind IN (
    'text', 'number', 'money', 'date', 'choice', 'yes_no', 'link', 'computed', 'file'));

-- A file can be attached to a record of a record type, named by its type
-- (`x_<namespace>.<name>`), as custom fields name it.
ALTER TABLE attachment DROP CONSTRAINT attachment_resource_check;
ALTER TABLE attachment ADD CONSTRAINT attachment_resource_check CHECK (
    resource ~ '^[a-z][a-z0-9_]{0,62}$'
    OR resource ~ '^x_[a-z0-9_]{1,30}\.[a-z][a-z0-9_]{0,39}$'
);

-- A view can lay its records out as a gallery of pictures.
ALTER TABLE saved_view DROP CONSTRAINT saved_view_view_type_check;
ALTER TABLE saved_view ADD CONSTRAINT saved_view_view_type_check
    CHECK (view_type IN ('table', 'board', 'calendar', 'gallery'));

-- A record type a bundle took away is archived: its records stay and are
-- read as before, and no record of it is made, changed or deleted.
ALTER TABLE record_type ADD COLUMN archived_at timestamptz;
ALTER TABLE record_type ADD COLUMN archived_by uuid REFERENCES app_user (id);

-- Where a bundle is installed: for one company, or (company NULL) for the
-- whole installation.
CREATE TABLE bundle_install (
    name text NOT NULL CHECK (name ~ '^[a-z][a-z0-9_.-]{0,80}$'),
    company_id uuid REFERENCES company (id),
    version text NOT NULL CHECK (version <> ''),
    digest text NOT NULL,
    installed_by uuid REFERENCES app_user (id),
    installed_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (name, company_id)
);

-- What a bundle wrote, item by item: the definition as it was installed
-- (in the form bundles compare items in) and its hash. An update compares
-- it with the item as it is now and as the new version has it, so that
-- what the company changed since is kept.
CREATE TABLE bundle_item (
    bundle text NOT NULL,
    kind text NOT NULL CHECK (kind IN (
        'record_type', 'custom_field', 'saved_view', 'wire', 'policy_rule', 'schedule')),
    key text NOT NULL CHECK (key <> ''),
    -- The company the item is of; NULL for an item of the installation.
    company_id uuid REFERENCES company (id),
    -- The row the item is, where it has an id of its own.
    target_id uuid,
    version text NOT NULL,
    installed jsonb NOT NULL CHECK (jsonb_typeof(installed) = 'object'),
    installed_hash text NOT NULL,
    installed_by uuid REFERENCES app_user (id),
    installed_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (bundle, kind, key, company_id)
);
CREATE INDEX bundle_item_target ON bundle_item (target_id) WHERE target_id IS NOT NULL;
