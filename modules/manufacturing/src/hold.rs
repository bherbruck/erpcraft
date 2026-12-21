//! Holding an operation (manufacturing migration 13).
//!
//! An operation of a released order tracked by operation can be put on
//! hold, saying why: its status becomes `blocked`, and the status it had
//! is kept. A blocked operation is not started, finished or skipped, and
//! a report on it is not posted (the database refuses to move it on).
//! Releasing it puts back the status it had; one that was pending becomes
//! ready if the operation before it has passed something on, or there is
//! none. A quality module holds the operation of a first piece that is
//! being inspected or failed, through these commands, by name. Every hold
//! is kept with who placed and released it, and why.
//!
//! An operation can be held by several holders at once: a person (the
//! `manual` holder, the default) and records of other modules (an
//! inspection, named by `holder_type` and `holder_id`). Each releases only
//! its own hold, and the operation stays blocked while any remains, so
//! that a person's release does not lift a quality hold or the other way
//! round. Releasing every hold at once (`all`) takes
//! `production_order:release_all_holds`. The step's row is locked for
//! every hold and release, so holders placing and releasing at once see
//! each other.

use chrono::{DateTime, Utc};
use erpcraft_kernel::document;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::PRODUCTION_ORDER;
use crate::operations::{self, lock_step};

const PERMISSION: &str = "production_order:hold";
/// Release every hold of an operation, whoever placed it.
const RELEASE_ALL: &str = "production_order:release_all_holds";
/// The holder a person is.
const MANUAL: &str = "manual";

/// The holder named in an input: manual when left out.
fn holder(kind: Option<String>, id: Option<String>) -> Result<(String, String)> {
    let kind = kind.unwrap_or_else(|| MANUAL.to_owned());
    let id = id.unwrap_or_default();
    let word = !kind.is_empty()
        && kind.len() <= 63
        && kind.starts_with(|c: char| c.is_ascii_lowercase())
        && kind
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !word {
        return Err(Error::field(
            "holder_type",
            "a lowercase word of letters, digits and underscores",
        ));
    }
    if id.len() > 200 || id.chars().any(char::is_control) || (kind == MANUAL && !id.is_empty()) {
        return Err(Error::field(
            "holder_id",
            "at most 200 printable characters, and none for a manual hold",
        ));
    }
    Ok((kind, id))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HoldInput {
    /// Production order id.
    id: Uuid,
    /// The operation: its line number among the order's operations.
    line_no: i32,
    /// Why: kept with the hold.
    reason: String,
    /// Who holds it: manual (a person, the default) or a word naming the
    /// kind of record that does, such as an inspection.
    holder_type: Option<String>,
    /// The holder's record; none for a manual hold.
    holder_id: Option<String>,
}

/// One open hold of an operation.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct StepHold {
    holder_type: String,
    holder_id: String,
    reason: String,
    held_by: Uuid,
    held_at: DateTime<Utc>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct HoldOutput {
    order_id: Uuid,
    line_no: i32,
    seq: i32,
    /// The operation's status now: blocked while held.
    status: String,
    /// While held: the status it returns to when released.
    held_status: Option<String>,
    /// The first open hold: why, by whom and since when; absent when not
    /// held.
    reason: Option<String>,
    held_by: Option<Uuid>,
    held_at: Option<DateTime<Utc>>,
    /// Every open hold, by holder, oldest first.
    holds: Vec<StepHold>,
}

fn clean(text: &str) -> Option<String> {
    let text: String = text
        .chars()
        .filter(|c| !c.is_control())
        .take(2000)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

async fn output(ctx: &mut Ctx<'_>, order_id: Uuid, line_no: i32) -> Result<HoldOutput> {
    let (step_id, seq, status, held_status): (Uuid, i32, String, Option<String>) = sqlx::query_as(
        "SELECT id, seq, status, held_status FROM production_order_step
             WHERE document_id = $1 AND line_no = $2",
    )
    .bind(order_id)
    .bind(line_no)
    .fetch_one(&mut *ctx.conn)
    .await?;
    let holds = open_holds(ctx, step_id).await?;
    let first = holds.first();
    Ok(HoldOutput {
        order_id,
        line_no,
        seq,
        status,
        held_status,
        reason: first.map(|h| h.reason.clone()),
        held_by: first.map(|h| h.held_by),
        held_at: first.map(|h| h.held_at),
        holds,
    })
}

async fn open_holds(ctx: &mut Ctx<'_>, step_id: Uuid) -> Result<Vec<StepHold>> {
    Ok(sqlx::query_as(
        "SELECT holder_type, holder_id, reason, held_by, held_at FROM production_step_hold
         WHERE step_id = $1 AND released_at IS NULL ORDER BY held_at, id",
    )
    .bind(step_id)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

/// The released order and the step, locked.
async fn locked(
    ctx: &mut Ctx<'_>,
    id: Uuid,
    line_no: i32,
    action: &str,
) -> Result<(Uuid, operations::Step)> {
    let doc = document::lock(ctx, PRODUCTION_ORDER, id, action).await?;
    if doc.status != "released" {
        return Err(Error::state(format!(
            "operations are held on a released production order, not a {} one",
            doc.status
        )));
    }
    let step = lock_step(&mut *ctx.conn, doc.id, line_no)
        .await?
        .ok_or_else(|| {
            Error::field(
                "line_no",
                "the order has no operation with this line number",
            )
        })?;
    ctx.touch("document", doc.id);
    Ok((doc.id, step))
}

pub(crate) struct HoldOperation;

#[async_trait]
impl Command for HoldOperation {
    type Input = HoldInput;
    type Output = HoldOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.hold_operation",
            "Put an operation of a released production order on hold, saying why: it becomes \
             blocked, and takes no report, start, finish or skip until every holder has \
             released it. A person holds as the manual holder (the default); a record of \
             another module names itself with holder_type and holder_id. An operation that is \
             done or skipped is not held. Holding again by the same holder changes nothing.",
        )
        .label("Hold operation")
        .from_states(&["released"])
        .permission(PERMISSION)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: HoldInput) -> Result<HoldOutput> {
        let reason = clean(&input.reason).ok_or_else(|| Error::field("reason", "say why"))?;
        let (kind, id) = holder(input.holder_type, input.holder_id)?;
        let (order, step) = locked(ctx, input.id, input.line_no, "hold").await?;
        match step.status.as_str() {
            "blocked" | "pending" | "ready" | "in_progress" => {}
            other => {
                return Err(Error::state(format!(
                    "operation {} is {other} and is not held",
                    step.seq
                )));
            }
        }
        let added = sqlx::query(
            "INSERT INTO production_step_hold (id, step_id, order_id, holder_type, holder_id,
                 reason, held_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT DO NOTHING",
        )
        .bind(new_id())
        .bind(step.id)
        .bind(order)
        .bind(&kind)
        .bind(&id)
        .bind(&reason)
        .bind(ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id))
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if step.status != "blocked" {
            sqlx::query(
                "UPDATE production_order_step SET held_status = status, status = 'blocked',
                    updated_at = now()
                 WHERE id = $1",
            )
            .bind(step.id)
            .execute(&mut *ctx.conn)
            .await?;
        } else if added == 0 {
            ctx.no_change();
        }
        output(ctx, order, input.line_no).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseInput {
    /// Production order id.
    id: Uuid,
    /// The operation: its line number among the order's operations.
    line_no: i32,
    /// Why it may go on: kept with the hold.
    reason: Option<String>,
    /// The holder whose hold is released: manual (a person, the default)
    /// or the kind of record that placed it.
    holder_type: Option<String>,
    /// The holder's record; none for a manual hold.
    holder_id: Option<String>,
    /// Release every hold, whoever placed it. Takes
    /// production_order:release_all_holds.
    all: Option<bool>,
}

pub(crate) struct ReleaseOperation;

#[async_trait]
impl Command for ReleaseOperation {
    type Input = ReleaseInput;
    type Output = HoldOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.release_operation",
            "Release one holder's hold of an operation: a person's (manual, the default) or \
             the named holder's; other holders' holds stay. Once no hold remains the operation \
             returns to the status it had (one that was pending becomes ready if the operation \
             before it has passed something on, or there is none) and takes reports again. \
             all releases every hold, and takes production_order:release_all_holds. Releasing \
             a holder that holds nothing changes nothing.",
        )
        .label("Release operation")
        .from_states(&["released"])
        .permission(PERMISSION)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReleaseInput) -> Result<HoldOutput> {
        let (kind, id) = holder(input.holder_type, input.holder_id)?;
        let all = input.all.unwrap_or(false);
        let (order, step) = locked(ctx, input.id, input.line_no, "release").await?;
        if all {
            let company: Uuid = sqlx::query_scalar("SELECT company_id FROM document WHERE id = $1")
                .bind(order)
                .fetch_one(&mut *ctx.conn)
                .await?;
            ctx.require(RELEASE_ALL, company)?;
        }
        let released = sqlx::query(
            "UPDATE production_step_hold SET released_by = $4, released_at = now(),
                release_reason = $5
             WHERE step_id = $1 AND released_at IS NULL
               AND ($6 OR (holder_type = $2 AND holder_id = $3))",
        )
        .bind(step.id)
        .bind(&kind)
        .bind(&id)
        .bind(ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id))
        .bind(input.reason.as_deref().and_then(clean))
        .bind(all)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        let remaining = open_holds(ctx, step.id).await?;
        if step.status != "blocked" || !remaining.is_empty() {
            if released == 0 {
                ctx.no_change();
            }
            return output(ctx, order, input.line_no).await;
        }
        let held: String =
            sqlx::query_scalar("SELECT held_status FROM production_order_step WHERE id = $1")
                .bind(step.id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let back = if held == "pending" {
            match operations::previous_step(&mut *ctx.conn, order, step.seq).await? {
                None => "ready".to_owned(),
                Some(before)
                    if before.status == "done"
                        || operations::passed_on_from(&mut *ctx.conn, before.id).await?
                            > Decimal::ZERO =>
                {
                    "ready".to_owned()
                }
                Some(_) => held,
            }
        } else {
            held
        };
        sqlx::query(
            "UPDATE production_order_step SET status = $2, held_status = NULL, updated_at = now()
             WHERE id = $1",
        )
        .bind(step.id)
        .bind(&back)
        .execute(&mut *ctx.conn)
        .await?;
        output(ctx, order, input.line_no).await
    }
}
