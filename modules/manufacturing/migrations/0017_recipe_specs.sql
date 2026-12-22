-- erpcraft:requires stock 27
--
-- Recipe specifications: what a mix of ingredients must come to. A
-- specification is for one product and a batch size; it limits the
-- properties of the mixed result (each the average of the ingredients'
-- values weighted by how much of each goes in) and how much of each
-- ingredient may go in, as a share of the batch or as a quantity. A
-- formulation works a least-cost recipe out against it; a bill of
-- materials made to it names it. Shared by all companies, as bills are.
--
-- Quantities and shares are in the stock units of the product and its
-- ingredients, which a mix assumes to be of one measure (all by weight,
-- or all by volume).

CREATE TABLE recipe_spec (
    id uuid PRIMARY KEY,
    -- The product it is for.
    item_id uuid NOT NULL REFERENCES item (id),
    code text NOT NULL UNIQUE CHECK (code <> ''),
    name text NOT NULL CHECK (name <> ''),
    -- How much one batch makes, in the product's stock unit.
    batch_size numeric(20, 6) NOT NULL DEFAULT 1 CHECK (batch_size > 0),
    active boolean NOT NULL DEFAULT true,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- A limit on a property of the mixed result.
CREATE TABLE recipe_spec_property (
    id uuid PRIMARY KEY,
    spec_id uuid NOT NULL REFERENCES recipe_spec (id) ON DELETE CASCADE,
    property_id uuid NOT NULL REFERENCES item_property (id),
    min_value numeric(20, 6),
    max_value numeric(20, 6),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (spec_id, property_id),
    CHECK (min_value IS NOT NULL OR max_value IS NOT NULL),
    CHECK (min_value IS NULL OR max_value IS NULL OR min_value <= max_value)
);

-- A limit on an ingredient: its share of the batch (0.25 for a quarter)
-- and its quantity in one batch.
CREATE TABLE recipe_spec_ingredient (
    id uuid PRIMARY KEY,
    spec_id uuid NOT NULL REFERENCES recipe_spec (id) ON DELETE CASCADE,
    item_id uuid NOT NULL REFERENCES item (id),
    min_share numeric(9, 6) CHECK (min_share BETWEEN 0 AND 1),
    max_share numeric(9, 6) CHECK (max_share BETWEEN 0 AND 1),
    min_qty numeric(20, 6) CHECK (min_qty >= 0),
    max_qty numeric(20, 6) CHECK (max_qty >= 0),
    created_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (spec_id, item_id),
    CHECK (min_share IS NULL OR max_share IS NULL OR min_share <= max_share),
    CHECK (min_qty IS NULL OR max_qty IS NULL OR min_qty <= max_qty)
);

CREATE FUNCTION recipe_spec_ingredient_check() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'UPDATE' AND NEW.spec_id <> OLD.spec_id THEN
        RAISE EXCEPTION 'an ingredient limit cannot move to another specification'
            USING ERRCODE = 'check_violation';
    END IF;
    IF NEW.item_id = (SELECT item_id FROM recipe_spec WHERE id = NEW.spec_id FOR SHARE) THEN
        RAISE EXCEPTION 'a specification cannot list its own product as an ingredient'
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER recipe_spec_ingredient_check BEFORE INSERT OR UPDATE ON recipe_spec_ingredient
    FOR EACH ROW EXECUTE FUNCTION recipe_spec_ingredient_check();

-- The specification a bill was made to.
ALTER TABLE bom ADD COLUMN spec_id uuid REFERENCES recipe_spec (id);
