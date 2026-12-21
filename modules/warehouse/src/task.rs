//! Working tasks: `pick.claim`, `pick.confirm`, `replenish.confirm`,
//! `pick.short`, `warehouse_task.unclaim` and `warehouse_task.cancel`.
//!
//! A task is confirmed by scanning: the location, the item, the lot when
//! the task names one (and, for a replenishment, the location it goes
//! to). A scan that does not match is refused with what was expected,
//! and nothing moves. A confirmed pick moves the goods into a handling
//! unit of its order in the order line's warehouse, made at the first
//! pick (`stock_hu.create`); from a location inside that warehouse with a
//! posted stock transfer, or packed where they are when the goods are in
//! that warehouse itself (`stock_hu.pack`). A replenishment moves them
//! with a stock transfer. So stock by location follows the confirmed
//! scans, and the ledger's own checks (holds, lots, levels) apply.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, NaiveDate, Result, Uuid, async_trait,
    schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::ask::{self, Locations, uuid};
use crate::moves::{self, Owner};
use crate::pick::{self, Need, Planned};
use crate::{SUPERVISE, WORK};

/// A task as a person working it sees it.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct TaskView {
    pub id: Uuid,
    pub company_id: Uuid,
    /// pick or replenish.
    pub kind: String,
    pub wave_id: Option<Uuid>,
    /// Its place in the walk.
    pub seq: i32,
    pub status: String,
    pub order_id: Option<Uuid>,
    pub order_number: Option<String>,
    pub order_line_id: Option<Uuid>,
    pub item_id: Uuid,
    /// What to scan for the item.
    pub item_code: String,
    /// What to scan for the lot; none for an item without lots.
    pub lot: Option<String>,
    pub expiry_date: Option<NaiveDate>,
    pub from_location_id: Uuid,
    /// What to scan for the location.
    pub from_location_code: String,
    pub to_location_id: Uuid,
    pub to_location_code: String,
    pub qty: Decimal,
    pub qty_done: Decimal,
    pub qty_short: Decimal,
    pub claimed_by: Option<Uuid>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub count_id: Option<Uuid>,
    /// Where to go, on the floor map, when the location has details.
    pub map_x: Option<Decimal>,
    pub map_y: Option<Decimal>,
    pub floor: Option<String>,
    pub photo_attachment_id: Option<Uuid>,
}

const COLUMNS: &str = "t.id, t.company_id, t.kind, t.wave_id, t.seq, t.status, t.order_id, \
    t.order_number, t.order_line_id, t.item_id, t.item_code, t.lot, t.expiry_date, \
    t.from_location_id, t.from_location_code, t.to_location_id, t.to_location_code, \
    trim_scale(t.qty) AS qty, trim_scale(t.qty_done) AS qty_done, \
    trim_scale(t.qty_short) AS qty_short, t.claimed_by, t.claimed_at, t.count_id, \
    d.map_x, d.map_y, d.floor, d.photo_attachment_id";

const JOIN: &str =
    "warehouse_task t LEFT JOIN location_detail d ON d.location_id = t.from_location_id";

pub(crate) async fn of_wave(ctx: &mut Ctx<'_>, wave: Uuid) -> Result<Vec<TaskView>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM {JOIN} WHERE t.wave_id = $1 ORDER BY t.seq, t.created_at"
    ))
    .bind(wave)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

pub(crate) async fn view(ctx: &mut Ctx<'_>, id: Uuid) -> Result<TaskView> {
    Ok(
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM {JOIN} WHERE t.id = $1"))
            .bind(id)
            .fetch_one(&mut *ctx.conn)
            .await?,
    )
}

/// A task the caller may work, locked. Missing and forbidden answer the
/// same.
async fn lock(ctx: &mut Ctx<'_>, id: Uuid) -> Result<TaskView> {
    lock_as(ctx, id, &[WORK]).await
}

/// A task the caller holds any of these rights on, locked.
async fn lock_as(ctx: &mut Ctx<'_>, id: Uuid, rights: &[&str]) -> Result<TaskView> {
    let company: Option<Uuid> =
        sqlx::query_scalar("SELECT company_id FROM warehouse_task WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    match company {
        Some(company) if rights.iter().any(|r| ctx.actor.can(r, company)) => view(ctx, id).await,
        _ => Err(Error::not_found("task")),
    }
}

/// What is left to do of a task.
fn left(task: &TaskView) -> Decimal {
    task.qty - task.qty_done - task.qty_short
}

/// The next open task of a person, in walking order: of a wave, or of
/// any.
async fn next(ctx: &mut Ctx<'_>, company: Uuid, wave: Option<Uuid>) -> Result<Option<TaskView>> {
    let me = ask::person(ctx);
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM {JOIN}
         WHERE t.company_id = $1 AND t.status = 'open' AND t.claimed_by = $2
           AND ($3::uuid IS NULL OR t.wave_id = $3)
         ORDER BY t.wave_id NULLS LAST, t.seq, t.created_at LIMIT 1"
    ))
    .bind(company)
    .bind(me)
    .bind(wave)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

// ------------------------------------------------------------------ claim

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaimInput {
    /// One task to claim.
    id: Option<Uuid>,
    /// Or a whole wave: every open task of it nobody has claimed.
    wave_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct ClaimOutput {
    /// The tasks the caller now holds, in walking order.
    tasks: Vec<TaskView>,
    /// The first of them: where to go now.
    next: Option<TaskView>,
}

pub struct Claim;

#[async_trait]
impl Command for Claim {
    type Input = ClaimInput;
    type Output = ClaimOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "pick.claim",
            "Claim a task, or every open task of a wave nobody holds, to work it: the answer \
             lists them in walking order, with where each is on the floor map, and the next \
             one. A task someone else holds is refused.",
        )
        .permission(WORK)
        .resource("warehouse_task")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ClaimInput) -> Result<ClaimOutput> {
        let me = ask::person(ctx);
        let (company, wave, ids) = match (input.id, input.wave_id) {
            (Some(id), None) => {
                let task = lock(ctx, id).await?;
                if task.status != "open" {
                    return Err(Error::state(format!("the task is {}", task.status)));
                }
                if task.claimed_by.is_some_and(|by| by != me) {
                    return Err(Error::state("someone else holds this task"));
                }
                (task.company_id, task.wave_id, vec![id])
            }
            (None, Some(wave)) => {
                let row: Option<(Uuid, String)> = sqlx::query_as(
                    "SELECT company_id, status FROM pick_wave WHERE id = $1 FOR UPDATE",
                )
                .bind(wave)
                .fetch_optional(&mut *ctx.conn)
                .await?;
                let Some((company, status)) = row.filter(|(c, _)| ctx.actor.can(WORK, *c)) else {
                    return Err(Error::not_found("pick wave"));
                };
                if status != "open" {
                    return Err(Error::state(format!("the wave is {status}")));
                }
                let ids: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM warehouse_task
                     WHERE wave_id = $1 AND status = 'open'
                       AND (claimed_by IS NULL OR claimed_by = $2)
                     ORDER BY seq FOR UPDATE",
                )
                .bind(wave)
                .bind(me)
                .fetch_all(&mut *ctx.conn)
                .await?;
                if ids.is_empty() {
                    return Err(Error::state("no task of this wave is left to claim"));
                }
                (company, Some(wave), ids)
            }
            _ => {
                return Err(Error::validation("give either id or wave_id"));
            }
        };
        sqlx::query(
            "UPDATE warehouse_task SET claimed_by = $2, claimed_at = now()
             WHERE id = ANY ($1) AND claimed_by IS DISTINCT FROM $2",
        )
        .bind(&ids)
        .bind(me)
        .execute(&mut *ctx.conn)
        .await?;
        let mut tasks = vec![];
        for id in ids {
            ctx.touch("warehouse_task", id);
            tasks.push(view(ctx, id).await?);
        }
        let next = next(ctx, company, wave).await?;
        Ok(ClaimOutput { tasks, next })
    }
}

// ---------------------------------------------------------------- confirm

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmInput {
    /// The task.
    id: Uuid,
    /// What was scanned at the location: its code.
    location: String,
    /// What was scanned on the goods: the item's code.
    item: String,
    /// The lot or serial number scanned, for a task that names one.
    lot: Option<String>,
    /// For a replenishment: what was scanned at the location the goods
    /// went to.
    to_location: Option<String>,
    /// How much was taken; what is left of the task when omitted.
    qty: Option<Decimal>,
}

#[derive(Serialize, JsonSchema)]
pub struct ConfirmOutput {
    task: TaskView,
    /// The stock document that moved the goods (none in a preview).
    moved_by: Option<Uuid>,
    /// The caller's next task, in walking order.
    next: Option<TaskView>,
}

/// A scan that does not match, with what was expected.
fn wrong(field: &str, what: &str, expected: &str, scanned: &str) -> Error {
    Error::field(
        field,
        format!(
            "is not the {what} of this task: expected {expected}, scanned {}",
            scanned.trim()
        ),
    )
}

/// Check what was scanned against the task; `taking`: goods are taken, so
/// a replenishment's location to fill is scanned too.
fn check_scans(task: &TaskView, input: &ConfirmInput, taking: bool) -> Result<()> {
    if !ask::is(
        &input.location,
        &task.from_location_code,
        task.from_location_id,
    ) {
        return Err(wrong(
            "location",
            "location",
            &task.from_location_code,
            &input.location,
        ));
    }
    if !ask::is(&input.item, &task.item_code, task.item_id) {
        return Err(wrong("item", "item", &task.item_code, &input.item));
    }
    if let Some(lot) = &task.lot {
        match &input.lot {
            Some(scanned) if scanned.trim().eq_ignore_ascii_case(lot) => {}
            Some(scanned) => return Err(wrong("lot", "lot", lot, scanned)),
            None => {
                return Err(Error::field(
                    "lot",
                    format!("must be scanned: expected {lot}"),
                ));
            }
        }
    }
    if task.kind == "replenish" && taking {
        match &input.to_location {
            Some(to) if ask::is(to, &task.to_location_code, task.to_location_id) => {}
            Some(to) => {
                return Err(wrong(
                    "to_location",
                    "location to fill",
                    &task.to_location_code,
                    to,
                ));
            }
            None => {
                return Err(Error::field(
                    "to_location",
                    format!("must be scanned: expected {}", task.to_location_code),
                ));
            }
        }
    }
    Ok(())
}

/// Take the task as the caller's, or refuse when someone else holds it.
async fn hold(ctx: &mut Ctx<'_>, task: &TaskView) -> Result<()> {
    let me = ask::person(ctx);
    match task.claimed_by {
        Some(by) if by != me => Err(Error::state("someone else holds this task")),
        Some(_) => Ok(()),
        None => {
            sqlx::query(
                "UPDATE warehouse_task SET claimed_by = $2, claimed_at = now() WHERE id = $1",
            )
            .bind(task.id)
            .bind(me)
            .execute(&mut *ctx.conn)
            .await?;
            Ok(())
        }
    }
}

/// The handling unit a pick's order waits in at its warehouse, made at
/// the first pick.
async fn stage(ctx: &mut Ctx<'_>, task: &TaskView) -> Result<Option<Uuid>> {
    let (Some(wave), Some(order)) = (task.wave_id, task.order_id) else {
        return Ok(None);
    };
    let found: Option<Uuid> = sqlx::query_scalar(
        "SELECT hu_id FROM pick_stage WHERE wave_id = $1 AND order_id = $2 AND location_id = $3",
    )
    .bind(wave)
    .bind(order)
    .bind(task.to_location_id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    if found.is_some() {
        return Ok(found);
    }
    let Some(hu) = ask::act(
        ctx,
        "stock_hu.create",
        json!({ "company_id": task.company_id, "warehouse_id": task.to_location_id,
                "kind": "tote" }),
        format!("warehouse:stage:{wave}:{order}:{}", task.to_location_id),
    )
    .await?
    else {
        return Ok(None);
    };
    let id = uuid(&hu["id"]).ok_or_else(|| Error::internal("a handling unit without an id"))?;
    // Committed at once, like the unit itself: a retry by anyone finds it
    // and makes no other.
    sqlx::query(
        "INSERT INTO pick_stage (wave_id, order_id, location_id, hu_id, hu_code)
         VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING",
    )
    .bind(wave)
    .bind(order)
    .bind(task.to_location_id)
    .bind(id)
    .bind(hu["code"].as_str().unwrap_or_default())
    .execute(ctx.kernel.pool())
    .await?;
    Ok(Some(id))
}

/// Move `qty` of a task, as it was scanned, and record it. The stock
/// document that moved it.
///
/// The move is written pending and committed before it runs (see
/// `moves`), so that a request that fails after the goods moved leaves it
/// for the next request on the task to finish, by whoever sends it.
async fn take(ctx: &mut Ctx<'_>, task: &TaskView, qty: Decimal) -> Result<Option<Uuid>> {
    // What was free when the task was made may since be held.
    ask::check_takeable(
        ctx,
        task.company_id,
        task.item_id,
        task.lot.as_deref(),
        task.from_location_id,
        &task.from_location_code,
        qty,
    )
    .await?;
    let lines = vec![ask::goods(task.item_id, qty, task.lot.as_deref())];
    let hu = if task.kind == "pick" {
        stage(ctx, task).await?
    } else {
        None
    };
    let planned = if task.kind == "pick" && task.from_location_id == task.to_location_id {
        match hu {
            Some(hu) => {
                let before =
                    moves::held(ctx, task.company_id, hu, task.item_id, task.lot.as_deref())
                        .await?;
                Some((
                    "pack",
                    json!({ "hu_id": hu, "lines": lines, "item_id": task.item_id,
                            "lot": task.lot, "qty": qty.normalize().to_string(),
                            "before": before.normalize().to_string() }),
                ))
            }
            None => None,
        }
    } else {
        Some((
            "transfer",
            ask::transfer_input(task.from_location_id, task.to_location_id, lines, hu),
        ))
    };
    let mv = match planned {
        Some((kind, input)) => {
            moves::begin(
                ctx,
                task.company_id,
                Owner::Task(task.id),
                kind,
                input,
                Some(qty),
            )
            .await?
        }
        None => None,
    };
    let moved = match mv {
        Some(mut mv) => {
            let moved = moves::run(ctx, &mut mv, false).await?;
            record(ctx, task.id, qty, moved, Some(&mv)).await?;
            moved
        }
        None => {
            record(ctx, task.id, qty, None, None).await?;
            None
        }
    };
    Ok(moved)
}

/// Record `qty` of a task taken, and its move done.
async fn record(
    ctx: &mut Ctx<'_>,
    task: Uuid,
    qty: Decimal,
    moved: Option<Uuid>,
    mv: Option<&moves::Move>,
) -> Result<()> {
    let entry = json!({ "qty": qty.normalize().to_string(), "at": Utc::now(),
                        "by": ask::person(ctx), "moved_by": moved,
                        "move_id": mv.map(|m| m.id) });
    sqlx::query(
        "UPDATE warehouse_task SET qty_done = qty_done + $2,
             confirmations = confirmations || jsonb_build_array($3::jsonb)
         WHERE id = $1",
    )
    .bind(task)
    .bind(qty)
    .bind(entry)
    .execute(&mut *ctx.conn)
    .await?;
    if let Some(mv) = mv {
        moves::finish(ctx, mv, moved).await?;
    }
    Ok(())
}

/// Finish the moves an earlier request on the task began and did not
/// record. Whether there were any, and the last document that moved.
async fn resume(ctx: &mut Ctx<'_>, task: Uuid) -> Result<(bool, Option<Uuid>)> {
    if ctx.is_trial() {
        return Ok((false, None));
    }
    let pending = moves::pending(ctx, Owner::Task(task)).await?;
    let any = !pending.is_empty();
    let mut last = None;
    for mut mv in pending {
        let moved = moves::run(ctx, &mut mv, true).await?;
        record(ctx, task, mv.qty.unwrap_or_default(), moved, Some(&mv)).await?;
        last = moved.or(last);
    }
    Ok((any, last))
}

/// Close a task whose quantity is all done or short, and what closes with
/// it (see [`closed`]).
async fn settle(ctx: &mut Ctx<'_>, id: Uuid) -> Result<TaskView> {
    sqlx::query(
        "UPDATE warehouse_task
         SET status = CASE WHEN qty_short > 0 THEN 'short' ELSE 'done' END, done_at = now()
         WHERE id = $1 AND status = 'open' AND qty_done + qty_short >= qty",
    )
    .bind(id)
    .execute(&mut *ctx.conn)
    .await?;
    ctx.touch("warehouse_task", id);
    let task = view(ctx, id).await?;
    if task.status != "open" {
        closed(ctx, &task).await?;
    }
    Ok(task)
}

/// After a task closed (done, short or cancelled): a kanban card whose
/// tasks are all closed is full again; a wave with no open task left is
/// picked, or cancelled when every task of it was.
async fn closed(ctx: &mut Ctx<'_>, task: &TaskView) -> Result<()> {
    if let Some(card) = card_of(ctx, task.id).await? {
        let full = sqlx::query(
            "UPDATE kanban_card SET status = 'full', task_id = NULL
             WHERE id = $1 AND status = 'empty'
               AND NOT EXISTS (SELECT 1 FROM warehouse_task
                               WHERE card_id = $1 AND status = 'open')",
        )
        .bind(card)
        .execute(&mut *ctx.conn)
        .await?;
        if full.rows_affected() > 0 {
            ctx.touch("kanban_card", card);
        }
    }
    let Some(wave) = task.wave_id else {
        return Ok(());
    };
    let (open, working): (bool, bool) = sqlx::query_as(
        "SELECT bool_or(status = 'open'), bool_or(status <> 'cancelled')
         FROM warehouse_task WHERE wave_id = $1",
    )
    .bind(wave)
    .fetch_one(&mut *ctx.conn)
    .await
    .map(|(o, w): (Option<bool>, Option<bool>)| (o.unwrap_or(false), w.unwrap_or(false)))?;
    if open {
        return Ok(());
    }
    let to = if working { "picked" } else { "cancelled" };
    let changed = sqlx::query("UPDATE pick_wave SET status = $2 WHERE id = $1 AND status = 'open'")
        .bind(wave)
        .bind(to)
        .execute(&mut *ctx.conn)
        .await?;
    if changed.rows_affected() > 0 {
        ctx.touch("pick_wave", wave);
        if working {
            let short: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM warehouse_task
                                WHERE wave_id = $1 AND (qty_short > 0 OR status = 'cancelled'))",
            )
            .bind(wave)
            .fetch_one(&mut *ctx.conn)
            .await?;
            ctx.publish(
                "warehouse.wave_picked",
                serde_json::to_value(WavePicked {
                    company_id: task.company_id,
                    wave_id: wave,
                    short,
                })
                .map_err(Error::internal)?,
            )
            .await?;
        }
    }
    Ok(())
}

async fn card_of(ctx: &mut Ctx<'_>, task: Uuid) -> Result<Option<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT card_id FROM warehouse_task WHERE id = $1")
            .bind(task)
            .fetch_one(&mut *ctx.conn)
            .await?,
    )
}

async fn confirm(ctx: &mut Ctx<'_>, input: ConfirmInput, kind: &str) -> Result<ConfirmOutput> {
    let task = lock(ctx, input.id).await?;
    if task.kind != kind {
        return Err(Error::not_found("task"));
    }
    // A move an earlier request made and did not record is this request's:
    // it is finished, and nothing more is taken.
    let (resumed, moved) = resume(ctx, task.id).await?;
    if resumed {
        let task = settle(ctx, task.id).await?;
        let next = next(ctx, task.company_id, task.wave_id).await?;
        return Ok(ConfirmOutput {
            task,
            moved_by: moved,
            next,
        });
    }
    if task.status != "open" {
        return Err(Error::state(format!("the task is {}", task.status)));
    }
    hold(ctx, &task).await?;
    check_scans(&task, &input, true)?;
    let qty = input.qty.unwrap_or_else(|| left(&task));
    if qty <= Decimal::ZERO || qty > left(&task) {
        return Err(Error::field(
            "qty",
            format!("must be above zero and at most {}", left(&task).normalize()),
        ));
    }
    let moved = take(ctx, &task, qty).await?;
    let task = settle(ctx, task.id).await?;
    let next = next(ctx, task.company_id, task.wave_id).await?;
    Ok(ConfirmOutput {
        task,
        moved_by: moved,
        next,
    })
}

pub struct ConfirmPick;

#[async_trait]
impl Command for ConfirmPick {
    type Input = ConfirmInput;
    type Output = ConfirmOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "pick.confirm",
            "Confirm a pick by what was scanned: the location, the item, and the lot when the \
             task names one. A scan that does not match is refused with what was expected, and \
             nothing moves. The goods go into the order's handling unit in the order line's \
             warehouse (made at the first pick) with a posted stock transfer, or packed in \
             place. Less than the task leaves the rest open; for what is not there, use \
             pick.short.",
        )
        .permission(WORK)
        .resource("warehouse_task")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ConfirmInput) -> Result<ConfirmOutput> {
        confirm(ctx, input, "pick").await
    }
}

pub struct ConfirmReplenish;

#[async_trait]
impl Command for ConfirmReplenish {
    type Input = ConfirmInput;
    type Output = ConfirmOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "replenish.confirm",
            "Confirm a replenishment by what was scanned: the location taken from, the item, \
             the lot when the task names one, and the location filled (to_location). A scan \
             that does not match is refused with what was expected. The goods move with a \
             posted stock transfer. A kanban card the task was for is full again.",
        )
        .permission(WORK)
        .resource("warehouse_task")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ConfirmInput) -> Result<ConfirmOutput> {
        confirm(ctx, input, "replenish").await
    }
}

// ------------------------------------------------------------------ short

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShortInput {
    /// The task.
    id: Uuid,
    /// What was scanned at the location: its code.
    location: String,
    /// How much was found there and taken; zero when none.
    found: Decimal,
    /// What was scanned on the goods found; needed when some were.
    item: Option<String>,
    /// The lot scanned on the goods found, for a task that names one;
    /// needed when some were found.
    lot: Option<String>,
    /// For a replenishment with goods found: what was scanned at the
    /// location they went to.
    to_location: Option<String>,
    /// Start a stock count of the item at the location.
    #[serde(default)]
    count: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct ShortOutput {
    task: TaskView,
    /// What was missing.
    short: Decimal,
    /// New tasks for what was missing, from other locations, if any have
    /// it.
    alternatives: Vec<TaskView>,
    /// What no other location has.
    unfound: Decimal,
    /// The stock count started, when asked for.
    count_id: Option<Uuid>,
    next: Option<TaskView>,
}

/// The event `warehouse.wave_picked`.
#[derive(Serialize, JsonSchema)]
pub struct WavePicked {
    company_id: Uuid,
    wave_id: Uuid,
    /// Whether some of it was short.
    short: bool,
}

/// The event `warehouse.pick_short`.
#[derive(Serialize, JsonSchema)]
pub struct PickShort {
    company_id: Uuid,
    task_id: Uuid,
    wave_id: Option<Uuid>,
    order_id: Option<Uuid>,
    item_id: Uuid,
    location_id: Uuid,
    lot: Option<String>,
    found: Decimal,
    short: Decimal,
    /// What other locations were sent for instead.
    found_elsewhere: Decimal,
    count_id: Option<Uuid>,
}

pub struct Short;

#[async_trait]
impl Command for Short {
    type Input = ShortInput;
    type Output = ShortOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "pick.short",
            "Record a short pick or replenishment: what was found at the location (scanned: \
             the item and the lot the task names; taken as by pick.confirm or \
             replenish.confirm) and that the rest is not there, or may not be taken. For a \
             pick, the rest is sent for from other locations that have it free, as new tasks \
             of the wave; with count true a stock count of the item at the location is \
             started. Publishes warehouse.pick_short.",
        )
        .permission(WORK)
        .resource("warehouse_task")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ShortInput) -> Result<ShortOutput> {
        let task = lock(ctx, input.id).await?;
        // A move an earlier request made and did not record is what was
        // found: it is finished, and nothing more is taken.
        let (resumed, _) = resume(ctx, task.id).await?;
        let task = if resumed {
            view(ctx, task.id).await?
        } else {
            task
        };
        if task.status != "open" {
            return Err(Error::state(format!("the task is {}", task.status)));
        }
        hold(ctx, &task).await?;
        if resumed && left(&task) <= Decimal::ZERO {
            let done = settle(ctx, task.id).await?;
            let next = next(ctx, done.company_id, done.wave_id).await?;
            return Ok(ShortOutput {
                task: done,
                short: Decimal::ZERO,
                alternatives: vec![],
                unfound: Decimal::ZERO,
                count_id: None,
                next,
            });
        }
        let found = if resumed { Decimal::ZERO } else { input.found };
        if found < Decimal::ZERO || found >= left(&task) {
            return Err(Error::field(
                "found",
                format!(
                    "must be at least zero and below {}; when all of it was there, confirm it",
                    left(&task).normalize()
                ),
            ));
        }
        let taking = found > Decimal::ZERO;
        if taking && input.item.is_none() {
            return Err(Error::field("item", "must be scanned on the goods found"));
        }
        let scans = ConfirmInput {
            id: task.id,
            location: input.location.clone(),
            item: input.item.clone().unwrap_or_else(|| task.item_code.clone()),
            // The lot is scanned on goods found; with none found there is
            // nothing to scan it on.
            lot: if taking {
                input.lot.clone()
            } else {
                task.lot.clone()
            },
            to_location: input.to_location.clone(),
            qty: None,
        };
        check_scans(&task, &scans, taking)?;
        if taking {
            take(ctx, &task, found).await?;
        }
        let short = left(&task) - found;
        sqlx::query("UPDATE warehouse_task SET qty_short = $2 WHERE id = $1")
            .bind(task.id)
            .bind(short)
            .execute(&mut *ctx.conn)
            .await?;
        let count_id = if input.count {
            let id = ask::count(
                ctx,
                task.company_id,
                task.from_location_id,
                task.item_id,
                &format!("warehouse:short:{}:count", task.id),
            )
            .await?;
            sqlx::query("UPDATE warehouse_task SET count_id = $2 WHERE id = $1")
                .bind(task.id)
                .bind(id)
                .execute(&mut *ctx.conn)
                .await?;
            id
        } else {
            None
        };
        // The rest, from elsewhere, as new tasks of the wave.
        let mut alternatives = vec![];
        let mut elsewhere = Decimal::ZERO;
        if let (Some(wave), Some(order), Some(line)) =
            (task.wave_id, task.order_id, task.order_line_id)
        {
            ask::allocating(ctx, task.company_id).await?;
            let locations = Locations::load(ctx, task.company_id).await?;
            let item = ask::item(ctx, task.item_id).await?;
            let places = pick::places(&locations, task.to_location_id);
            let (stock, free) = pick::sources(
                ctx,
                task.company_id,
                &item,
                &places,
                &[order],
                Some(task.from_location_id),
            )
            .await?;
            let taken = pick::allocate(
                short,
                &stock,
                &free,
                &mut Default::default(),
                &mut Default::default(),
            );
            elsewhere = taken.iter().map(|(_, q)| *q).sum();
            if !taken.is_empty() {
                let seq: i32 = sqlx::query_scalar(
                    "SELECT COALESCE(max(seq), 0) FROM warehouse_task WHERE wave_id = $1",
                )
                .bind(wave)
                .fetch_one(&mut *ctx.conn)
                .await?;
                let needs = vec![(
                    Need {
                        order_id: order,
                        order_number: task.order_number.clone().unwrap_or_default(),
                        line_id: line,
                        warehouse: task.to_location_id,
                        qty: short,
                    },
                    item.id,
                )];
                let planned = taken
                    .into_iter()
                    .map(|(stock, qty)| Planned {
                        need_index: 0,
                        stock,
                        qty,
                    })
                    .collect();
                let items = [(item.id, item)].into_iter().collect();
                let ids = pick::write_tasks(
                    ctx,
                    task.company_id,
                    wave,
                    seq,
                    &locations,
                    &items,
                    &needs,
                    planned,
                )
                .await?;
                let me = ask::person(ctx);
                sqlx::query(
                    "UPDATE warehouse_task SET claimed_by = $2, claimed_at = now()
                     WHERE id = ANY ($1)",
                )
                .bind(&ids)
                .bind(me)
                .execute(&mut *ctx.conn)
                .await?;
                for id in ids {
                    alternatives.push(view(ctx, id).await?);
                }
            }
        }
        ctx.publish(
            "warehouse.pick_short",
            serde_json::to_value(PickShort {
                company_id: task.company_id,
                task_id: task.id,
                wave_id: task.wave_id,
                order_id: task.order_id,
                item_id: task.item_id,
                location_id: task.from_location_id,
                lot: task.lot.clone(),
                found: found.normalize(),
                short: short.normalize(),
                found_elsewhere: elsewhere.normalize(),
                count_id,
            })
            .map_err(Error::internal)?,
        )
        .await?;
        let done = settle(ctx, task.id).await?;
        let next = next(ctx, done.company_id, done.wave_id).await?;
        Ok(ShortOutput {
            task: done,
            short: short.normalize(),
            alternatives,
            unfound: (short - elsewhere).normalize(),
            count_id,
            next,
        })
    }
}

// ------------------------------------------------------ unclaim and cancel

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnclaimInput {
    /// The task.
    id: Uuid,
}

pub struct Unclaim;

#[async_trait]
impl Command for Unclaim {
    type Input = UnclaimInput;
    type Output = TaskView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "warehouse_task.unclaim",
            "Give a claimed task back, open for anyone to claim: one's own, or with \
             warehouse_task:supervise anyone's (a person who went home, a device left \
             behind). What was already taken of it stays taken.",
        )
        .permission(WORK)
        .resource("warehouse_task")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UnclaimInput) -> Result<TaskView> {
        let task = lock_as(ctx, input.id, &[WORK, SUPERVISE]).await?;
        if task.status != "open" {
            return Err(Error::state(format!("the task is {}", task.status)));
        }
        let me = ask::person(ctx);
        match task.claimed_by {
            None => {
                ctx.no_change();
                return Ok(task);
            }
            Some(by) if by != me && !ctx.actor.can(SUPERVISE, task.company_id) => {
                return Err(Error::state("someone else holds this task"));
            }
            Some(_) => {}
        }
        sqlx::query("UPDATE warehouse_task SET claimed_by = NULL, claimed_at = NULL WHERE id = $1")
            .bind(task.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("warehouse_task", task.id);
        view(ctx, task.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelInput {
    /// The task.
    id: Uuid,
    /// Why it is cancelled.
    reason: String,
}

pub struct Cancel;

#[async_trait]
impl Command for Cancel {
    type Input = CancelInput;
    type Output = TaskView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "warehouse_task.cancel",
            "Cancel an open pick or replenishment task that is not to be done, with why. What \
             was already taken of it stays taken (and is delivered with its wave); the rest \
             is no longer sent for, so a release may send for it again. A wave whose other \
             tasks are closed is picked; one whose tasks are all cancelled is cancelled. A \
             kanban card whose tasks are all closed is full again.",
        )
        .permission(SUPERVISE)
        .resource("warehouse_task")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CancelInput) -> Result<TaskView> {
        let reason = input.reason.trim();
        if reason.is_empty() {
            return Err(Error::field("reason", "must say why"));
        }
        let task = lock_as(ctx, input.id, &[SUPERVISE]).await?;
        // What an earlier request moved is recorded first.
        resume(ctx, task.id).await?;
        let task = view(ctx, task.id).await?;
        if task.status != "open" {
            return Err(Error::state(format!("the task is {}", task.status)));
        }
        sqlx::query(
            "UPDATE warehouse_task SET status = 'cancelled', done_at = now(), cancelled_by = $2,
                 cancel_reason = $3
             WHERE id = $1",
        )
        .bind(task.id)
        .bind(ask::person(ctx))
        .bind(reason)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("warehouse_task", task.id);
        let task = view(ctx, task.id).await?;
        closed(ctx, &task).await?;
        Ok(task)
    }
}
