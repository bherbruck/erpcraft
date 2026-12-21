-- Warehouse work, safer retries and closing work: moves written before
-- they run, waves handed over to deliveries that are not yet posted, and
-- tasks taken back or cancelled. See "Warehouse work" in ARCHITECTURE.md.

-- A movement this module asks the stock ledger for, written and committed
-- before it runs, in a transaction of its own. Each stock command runs in
-- its own transaction too, so a request that fails after the stock moved
-- leaves the move pending here; whoever works the task or the put away
-- next finishes it instead of moving the goods again. What the move takes
-- (the goods, the date, the document it made) is fixed here, so the move
-- is the same whoever resumes it.
--
-- task_id and putaway_id are not foreign keys: the row is written from
-- another connection while the command holds the task locked.
CREATE TABLE warehouse_move (
    id uuid PRIMARY KEY,
    company_id uuid NOT NULL REFERENCES company (id),
    task_id uuid,
    putaway_id uuid,
    kind text NOT NULL CHECK (kind IN ('transfer', 'pack', 'hu_move')),
    input jsonb NOT NULL,
    qty numeric,
    document_id uuid,
    status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'done')),
    created_by uuid REFERENCES app_user (id),
    created_at timestamptz NOT NULL DEFAULT now(),
    done_at timestamptz
);

CREATE INDEX warehouse_move_task ON warehouse_move (task_id) WHERE status = 'pending';
CREATE INDEX warehouse_move_putaway ON warehouse_move (putaway_id) WHERE status = 'pending';

-- A put away is written pending with its move, and done when it moved.
ALTER TABLE putaway ADD COLUMN status text NOT NULL DEFAULT 'done'
    CHECK (status IN ('pending', 'done'));

-- handed_over: deliveries are drafted and not all posted yet; what was
-- picked still counts as sent for until they post.
ALTER TABLE pick_wave DROP CONSTRAINT pick_wave_status_check;
ALTER TABLE pick_wave ADD CONSTRAINT pick_wave_status_check
    CHECK (status IN ('open', 'picked', 'handed_over', 'delivered', 'cancelled'));

-- Why a task was cancelled, and by whom.
ALTER TABLE warehouse_task ADD COLUMN cancelled_by uuid REFERENCES app_user (id);
ALTER TABLE warehouse_task ADD COLUMN cancel_reason text;
