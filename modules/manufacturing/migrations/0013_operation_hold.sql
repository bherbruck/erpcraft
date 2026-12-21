-- Holding an operation: a step of a tracked order can be put on hold
-- (status `blocked`), by a person or by a quality module whose first-piece
-- inspection failed, and takes no report until it is released. The status
-- it had is kept and comes back on release. Every hold is kept with who
-- placed and who released it, and why.
--
-- A step can be held by several holders at once: a person (the "manual"
-- holder) and records of other modules (an inspection), each placing and
-- releasing its own hold. The step stays blocked while any holder remains.

DO $$
DECLARE
    name text;
BEGIN
    SELECT conname INTO name FROM pg_constraint
    WHERE conrelid = 'production_order_step'::regclass AND contype = 'c'
      AND pg_get_constraintdef(oid) LIKE '%skipped%';
    EXECUTE format('ALTER TABLE production_order_step DROP CONSTRAINT %I', name);
END;
$$;

ALTER TABLE production_order_step
    ADD CONSTRAINT production_order_step_status_check
        CHECK (status IN ('pending', 'ready', 'in_progress', 'done', 'skipped', 'blocked')),
    -- The status a blocked step had, which it returns to when released.
    ADD COLUMN held_status text CHECK (held_status IN ('pending', 'ready', 'in_progress')),
    ADD CONSTRAINT production_order_step_held CHECK ((status = 'blocked') = (held_status IS NOT NULL));

-- A blocked step leaves `blocked` only by being released, which clears
-- `held_status` in the same change: whatever else would move it on (a
-- report posted on it, a start, a finish) is refused.
CREATE FUNCTION production_step_blocked() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.status = 'blocked' AND NEW.status <> 'blocked' AND NEW.held_status IS NOT NULL THEN
        RAISE EXCEPTION 'operation % is on hold: it takes nothing until it is released (production_order.release_operation)',
            OLD.seq;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER production_order_step_blocked BEFORE UPDATE ON production_order_step
    FOR EACH ROW EXECUTE FUNCTION production_step_blocked();

CREATE TABLE production_step_hold (
    id uuid PRIMARY KEY,
    step_id uuid NOT NULL REFERENCES production_order_step (id) ON DELETE CASCADE,
    order_id uuid NOT NULL REFERENCES document (id) ON DELETE CASCADE,
    -- Who holds it: manual for a person, or a word for the kind of record
    -- and its id.
    holder_type text NOT NULL DEFAULT 'manual' CHECK (holder_type ~ '^[a-z][a-z0-9_]{0,62}$'),
    holder_id text NOT NULL DEFAULT '' CHECK (length(holder_id) <= 200),
    reason text NOT NULL CHECK (reason <> ''),
    held_by uuid NOT NULL REFERENCES app_user (id),
    held_at timestamptz NOT NULL DEFAULT now(),
    release_reason text,
    released_by uuid REFERENCES app_user (id),
    released_at timestamptz
);
CREATE INDEX production_step_hold_step ON production_step_hold (step_id);
-- At most one open hold of a step per holder.
CREATE UNIQUE INDEX production_step_hold_open ON production_step_hold (step_id, holder_type, holder_id)
    WHERE released_at IS NULL;
