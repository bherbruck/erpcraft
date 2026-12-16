//! Stock status and usable locations (stock migration 17).
//!
//! A lot or a handling unit is released, on hold or rejected; its status
//! changes only with [`SetLotStatus`] or [`SetHuStatus`], which record why
//! in `stock_status_change`. A warehouse (or location) is usable or not, and
//! pickable or not. Goods of a lot or HU that is not released, or in a
//! warehouse that is not usable, are left out of what is available, and
//! may not be issued unless the company's policy ([`STATUS_ISSUE`]) allows
//! it, with approval if it says so. Expired lots of an item with a shelf life
//! (`item.shelf_life_days`) may not be delivered by default either; for
//! other items expiry is left to `stock.lot_issue`, as before.
//!
//! Movements that only put goods somewhere else (transfers, packing and
//! moving handling units), write them off or count them (adjustments), and
//! returns to a vendor are not asked as issues: that is how held goods are
//! taken to a quality cage, scrapped or sent back. But goods moved must not
//! shed their status on the way, since a lot's status goes with its goods
//! and a handling unit's does not ([`ask_leaving`], [`ask_renest`]): goods
//! that leave a handling unit on hold or rejected (unpacked, split off,
//! transferred out loose, or the unit taken out of the one on hold it sat
//! in) go only into a unit at least as strictly held, and goods leave a
//! warehouse that is not usable for a usable one only, unless the policy
//! allows it, asked with the context `unpack`, `pack`, `move`, `nest` or
//! `transfer`. The hold is not carried onto the goods: loose goods of an
//! untracked item have nothing to carry it.

use chrono::NaiveDate;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decision, Error, JsonSchema, PgConnection, PolicyPoint, Result,
    async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::StockLine;

/// The policy point asked for goods going out that are held, rejected,
/// expired (for a delivery) or in a warehouse that is not usable.
pub const STATUS_ISSUE: &str = "stock.status_issue";

/// What moves goods without using them up: not asked.
const NOT_ASKED: &[&str] = &[
    "transfer",
    "adjustment",
    "hu_movement",
    "purchase_return",
    "count",
];

pub(crate) fn policy() -> PolicyPoint {
    PolicyPoint::new(
        STATUS_ISSUE,
        "Asked when goods going out (a delivery, production, any issue but transfers, \
         packing, adjustments and returns to a vendor) are of a lot or handling unit on hold \
         or rejected, are in a warehouse that is not usable, or, for a delivery, are of an \
         expired lot of an item with a shelf life: may they go? Unless configured otherwise they may not. A company that \
         reworks held goods allows `facts.why == 'hold' && facts.context == 'production'`, \
         perhaps with approval; one that ships short-dated goods to some customers allows \
         `facts.why == 'expired'` for them. Also asked when goods leave a handling unit on hold \
         or rejected for one held less strictly or none (context unpack, pack, move, nest or \
         transfer), or leave a warehouse that is not usable for a usable one (why unusable, \
         context transfer or move).",
    )
    .text(
        "why",
        "What stands in the way: hold, rejected, unusable or expired",
    )
    .text(
        "context",
        "What takes the goods out: sales_delivery, production, ...; for goods leaving a \
         handling unit not released, or a warehouse not usable, without being used: unpack, \
         pack, move, nest or transfer",
    )
    .text("item_code", "Code of the item")
    .text("warehouse_code", "Code of the warehouse")
    .boolean("warehouse_usable", "Whether the warehouse is usable")
    .text(
        "lot",
        "The lot or serial number; empty for an untracked item",
    )
    .text(
        "lot_status",
        "released, hold or rejected; released without a lot",
    )
    .boolean(
        "expired",
        "Whether the lot's expiry date is before the movement's date",
    )
    .text("hu", "Code of the handling unit; empty for loose goods")
    .text(
        "to_hu",
        "Goods moved without being used: code of the handling unit they go into; empty for \
         loose goods",
    )
    .text(
        "to_hu_status",
        "Goods moved without being used: the status of the handling unit they go into, as \
         hu_status; empty otherwise",
    )
    .text(
        "to_warehouse_code",
        "Goods moved without being used: code of the warehouse they go to; empty otherwise",
    )
    .text(
        "hu_status",
        "released, hold or rejected: the worst of the handling unit's and those it sits in; \
         released without one",
    )
    .refuse_by_default()
    .refusal("these goods are not released for use")
}

/// Ask [`STATUS_ISSUE`] for every line going out whose goods are held,
/// rejected, expired (a delivery) or in a warehouse that is not usable.
/// Called by [`crate::post`].
pub(crate) async fn ask_issue(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    posting_date: NaiveDate,
    lines: &[StockLine],
    context: &str,
) -> Result<()> {
    if NOT_ASKED.contains(&context) {
        return Ok(());
    }
    let mut policy = None;
    for line in lines.iter().filter(|l| l.qty.is_sign_negative()) {
        // An item with a shelf life opts in to refusing expired lots on
        // delivery; others are left to stock.lot_issue, as before.
        let (item_code, warehouse_code, usable, dated): (String, String, bool, bool) =
            match sqlx::query_as(
                "SELECT i.code, w.code, w.usable, i.shelf_life_days IS NOT NULL
             FROM item i, warehouse w WHERE i.id = $1 AND w.id = $2",
            )
            .bind(line.item_id)
            .bind(line.warehouse_id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            {
                Some(row) => row,
                // Left to the ledger to refuse.
                None => continue,
            };
        let (hu, hu_status) = match line.hu_id {
            None => (String::new(), "released".to_string()),
            Some(hu_id) => hu_status_of(&mut *ctx.conn, hu_id)
                .await?
                .unwrap_or_default(),
        };
        let lots = lot_statuses(&mut *ctx.conn, &line.lots).await?;
        // One ask per lot, or one for the line without lots.
        let asks: Vec<(String, String, bool)> = if lots.is_empty() {
            vec![(String::new(), "released".into(), false)]
        } else {
            lots.into_iter()
                .map(|(code, status, expiry)| {
                    (code, status, expiry.is_some_and(|e| e < posting_date))
                })
                .collect()
        };
        for (lot, lot_status, expired) in asks {
            let why = if lot_status == "rejected" || hu_status == "rejected" {
                "rejected"
            } else if lot_status == "hold" || hu_status == "hold" {
                "hold"
            } else if !usable {
                "unusable"
            } else if expired && dated && context == "sales_delivery" {
                "expired"
            } else {
                continue;
            };
            let facts = json!({
                "why": why,
                "context": context,
                "item_code": item_code,
                "warehouse_code": warehouse_code,
                "warehouse_usable": usable,
                "lot": lot,
                "lot_status": lot_status,
                "expired": expired,
                "hu": hu,
                "hu_status": hu_status,
                "to_hu": "",
                "to_hu_status": "",
                "to_warehouse_code": "",
            });
            let policy = match &mut policy {
                Some(policy) => policy,
                None => policy.insert(ctx.policy(STATUS_ISSUE, company_id).await?),
            };
            if let Decision::Refused(refusal) = policy.evaluate(facts)? {
                let what = match (lot.is_empty(), hu.is_empty()) {
                    (false, _) => format!("lot {lot} of item {item_code}"),
                    (true, false) => format!("item {item_code} in handling unit {hu}"),
                    (true, true) => format!("item {item_code}"),
                };
                let reason = match why {
                    "unusable" => format!("warehouse {warehouse_code} is not usable"),
                    "expired" => "it has expired".into(),
                    other if lot_status == other => format!("the lot is {}", shown(other)),
                    other => format!("handling unit {hu} is {}", shown(other)),
                };
                return Err(Error::validation(refusal.message.unwrap_or_else(|| {
                    format!("{what} may not go out of warehouse {warehouse_code}: {reason}")
                })));
            }
        }
    }
    Ok(())
}

/// The rank of a status: the higher, the more strictly held.
fn rank(status: &str) -> u8 {
    match status {
        "rejected" => 2,
        "hold" => 1,
        _ => 0,
    }
}

/// The worse of two statuses.
fn worst<'a>(a: &'a str, b: &'a str) -> &'a str {
    if rank(b) > rank(a) { b } else { a }
}

/// An HU's code and its status as the goods in it see it: the worst of its
/// own and of every HU it sits in. Its row is locked as the ledger locks it
/// for an entry that names it (FOR UPDATE), and the HUs it sits in FOR
/// SHARE, from the inside out, so that no status or nesting changes before
/// the transaction ends. `None` when there is no such HU.
pub(crate) async fn hu_status_of(
    conn: &mut PgConnection,
    hu_id: Uuid,
) -> Result<Option<(String, String)>> {
    let mut found: Option<(String, String)> = None;
    let mut at = Some(hu_id);
    let mut depth = 0;
    while let Some(id) = at {
        let lock = if depth == 0 { "UPDATE" } else { "SHARE" };
        let row: Option<(String, String, Option<Uuid>)> = sqlx::query_as(&format!(
            "SELECT code, status, parent_id FROM stock_hu WHERE id = $1 FOR {lock}"
        ))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((code, status, parent)) = row else {
            break;
        };
        found = Some(match found {
            None => (code, status),
            Some((first, seen)) => {
                let w = worst(&seen, &status).to_string();
                (first, w)
            }
        });
        at = parent;
        depth += 1;
        if depth > 20 {
            break;
        }
    }
    Ok(found)
}

/// The code, status and expiry of each lot, locked FOR SHARE (a serial
/// number FOR UPDATE, as the ledger takes it) so that no status changes
/// before the transaction ends; ordered by code.
async fn lot_statuses(
    conn: &mut PgConnection,
    lots: &[crate::LotQty],
) -> Result<Vec<(String, String, Option<NaiveDate>)>> {
    if lots.is_empty() {
        return Ok(vec![]);
    }
    let ids: Vec<Uuid> = lots.iter().map(|l| l.lot_id).collect();
    sqlx::query(
        "SELECT 1 FROM stock_lot l JOIN item i ON i.id = l.item_id
         WHERE l.id = ANY ($1) AND i.tracking = 'serial' ORDER BY l.id FOR UPDATE OF l",
    )
    .bind(&ids)
    .execute(&mut *conn)
    .await?;
    sqlx::query("SELECT 1 FROM stock_lot WHERE id = ANY ($1) ORDER BY id FOR SHARE")
        .bind(&ids)
        .execute(&mut *conn)
        .await?;
    Ok(sqlx::query_as(
        "SELECT code, status, expiry_date FROM stock_lot WHERE id = ANY ($1) ORDER BY code",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?)
}

/// Goods of one line moved without being used: from a warehouse (and an
/// HU, or loose) to a warehouse (and an HU, or loose).
#[derive(Debug, Clone, Copy)]
pub struct Leaving<'a> {
    pub item_id: Uuid,
    pub from_warehouse_id: Uuid,
    pub to_warehouse_id: Uuid,
    pub hu_id: Option<Uuid>,
    pub to_hu_id: Option<Uuid>,
    pub lots: &'a [crate::LotQty],
}

/// Ask [`STATUS_ISSUE`] for goods moved without being used that would shed
/// a status on the way: out of an HU on hold or rejected into one held less
/// strictly or none, or out of a warehouse that is not usable into a usable
/// one (loose or into a released HU). `context` says what moves them
/// (`unpack`, `pack`, `move`, `transfer`). Call it before the movement is
/// posted.
pub async fn ask_leaving(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    moves: &[Leaving<'_>],
    context: &str,
) -> Result<()> {
    let mut policy = None;
    for m in moves {
        let (from_hu, from_status) = match m.hu_id {
            None => (String::new(), "released".to_string()),
            Some(id) => hu_status_of(&mut *ctx.conn, id).await?.unwrap_or_default(),
        };
        let (to_hu, to_status) = match m.to_hu_id {
            None => (String::new(), "released".to_string()),
            Some(id) => hu_status_of(&mut *ctx.conn, id).await?.unwrap_or_default(),
        };
        let places: Option<(String, String, bool, String, bool)> = sqlx::query_as(
            "SELECT i.code, w.code, w.usable, t.code, t.usable
             FROM item i, warehouse w, warehouse t WHERE i.id = $1 AND w.id = $2 AND t.id = $3",
        )
        .bind(m.item_id)
        .bind(m.from_warehouse_id)
        .bind(m.to_warehouse_id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        // Left to the ledger to refuse.
        let Some((item_code, warehouse_code, usable, to_warehouse_code, to_usable)) = places else {
            continue;
        };
        let why = if rank(&to_status) < rank(&from_status) {
            from_status.clone()
        } else if !usable && to_usable && to_status == "released" {
            "unusable".to_string()
        } else {
            continue;
        };
        let lots = lot_statuses(&mut *ctx.conn, m.lots).await?;
        let asks: Vec<(String, String)> = if lots.is_empty() {
            vec![(String::new(), "released".into())]
        } else {
            lots.into_iter()
                .map(|(code, status, _)| (code, status))
                .collect()
        };
        for (lot, lot_status) in asks {
            let facts = json!({
                "why": why,
                "context": context,
                "item_code": item_code,
                "warehouse_code": warehouse_code,
                "warehouse_usable": usable,
                "lot": lot,
                "lot_status": lot_status,
                "expired": false,
                "hu": from_hu,
                "hu_status": from_status,
                "to_hu": to_hu,
                "to_hu_status": to_status,
                "to_warehouse_code": to_warehouse_code,
            });
            let policy = match &mut policy {
                Some(policy) => policy,
                None => policy.insert(ctx.policy(STATUS_ISSUE, company_id).await?),
            };
            if let Decision::Refused(refusal) = policy.evaluate(facts)? {
                let what = if lot.is_empty() {
                    format!("item {item_code}")
                } else {
                    format!("lot {lot} of item {item_code}")
                };
                let message = if why == "unusable" {
                    format!(
                        "{what} may not go from warehouse {warehouse_code}, which is not usable, \
                         to warehouse {to_warehouse_code}, which is"
                    )
                } else {
                    format!(
                        "{what} may not leave handling unit {from_hu}, which is {}, but into a \
                         handling unit held as strictly",
                        shown(&from_status)
                    )
                };
                return Err(Error::validation(refusal.message.unwrap_or(message)));
            }
        }
    }
    Ok(())
}

/// Ask [`STATUS_ISSUE`] before HU `hu_id` is put in `new_parent` (or taken
/// out of the one it is in, `None`) when that would hold what is in it,
/// and in the HUs inside it, less strictly than now: taken off a pallet on
/// hold, say. `context` is `nest`, `pack` (a merge) or `move`. An HU that
/// holds nothing at any depth is not asked about.
pub async fn ask_renest(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    hu_id: Uuid,
    new_parent: Option<Uuid>,
    context: &str,
) -> Result<()> {
    let Some((code, now)) = hu_status_of(&mut *ctx.conn, hu_id).await? else {
        return Ok(());
    };
    let own: String = sqlx::query_scalar("SELECT status FROM stock_hu WHERE id = $1")
        .bind(hu_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
    let (to_hu, parent_status) = match new_parent {
        None => (String::new(), "released".to_string()),
        Some(id) => hu_status_of(&mut *ctx.conn, id).await?.unwrap_or_default(),
    };
    let then = worst(&own, &parent_status).to_string();
    if rank(&then) >= rank(&now) {
        return Ok(());
    }
    let tree = crate::hu::tree(&mut *ctx.conn, hu_id).await?;
    let held: Vec<(String, String, String, String, bool)> = sqlx::query_as(
        "SELECT DISTINCT i.code, COALESCE(l.code, ''), COALESCE(l.status, 'released'), w.code,
                w.usable
         FROM stock_hu_level v JOIN item i ON i.id = v.item_id
         JOIN warehouse w ON w.id = v.warehouse_id
         LEFT JOIN stock_lot l ON l.id = v.lot_id
         WHERE v.hu_id = ANY ($1) AND v.qty > 0 ORDER BY 1, 2",
    )
    .bind(&tree)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut policy = None;
    for (item_code, lot, lot_status, warehouse_code, usable) in held {
        let facts = json!({
            "why": now,
            "context": context,
            "item_code": item_code,
            "warehouse_code": warehouse_code,
            "warehouse_usable": usable,
            "lot": lot,
            "lot_status": lot_status,
            "expired": false,
            "hu": code,
            "hu_status": now,
            "to_hu": to_hu,
            "to_hu_status": then,
            "to_warehouse_code": warehouse_code,
        });
        let policy = match &mut policy {
            Some(policy) => policy,
            None => policy.insert(ctx.policy(STATUS_ISSUE, company_id).await?),
        };
        if let Decision::Refused(refusal) = policy.evaluate(facts)? {
            return Err(Error::validation(refusal.message.unwrap_or_else(|| {
                format!(
                    "handling unit {code} holds goods that are {} with it: it goes only into a \
                     handling unit held as strictly",
                    shown(&now)
                )
            })));
        }
    }
    Ok(())
}

fn shown(status: &str) -> &'static str {
    match status {
        "hold" => "on hold",
        "rejected" => "rejected",
        _ => "released",
    }
}

// ------------------------------------------------------------- commands

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Status {
    Released,
    Hold,
    Rejected,
}

impl Status {
    fn text(self) -> &'static str {
        match self {
            Status::Released => "released",
            Status::Hold => "hold",
            Status::Rejected => "rejected",
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct StatusOutput {
    id: Uuid,
    code: String,
    /// The status before.
    from_status: String,
    status: String,
    reason: String,
}

/// Change the status of one row of `table` (`stock_lot` or `stock_hu`),
/// locked, and record it.
async fn set_status(
    ctx: &mut Ctx<'_>,
    table: &'static str,
    id: Uuid,
    status: Status,
    reason: &str,
) -> Result<StatusOutput> {
    let (resource, noun) = match table {
        "stock_lot" => ("stock_lot", "lot"),
        _ => ("stock_hu", "handling unit"),
    };
    let reason = reason.trim();
    if reason.is_empty() {
        return Err(Error::validation("say why the status changes").with_field("reason"));
    }
    let row: Option<(Uuid, String, String)> = sqlx::query_as(&format!(
        "SELECT company_id, code, status FROM {table} WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    let Some((company_id, code, from)) =
        row.filter(|(company, _, _)| ctx.actor.can(&format!("{resource}:set_status"), *company))
    else {
        return Err(Error::not_found(noun));
    };
    if from == status.text() {
        ctx.no_change();
        return Ok(StatusOutput {
            id,
            code,
            from_status: from.clone(),
            status: from,
            reason: reason.into(),
        });
    }
    sqlx::query(&format!(
        "UPDATE {table} SET status = $2, status_reason = $3, status_changed_at = now() WHERE id = $1"
    ))
    .bind(id)
    .bind(status.text())
    .bind(reason)
    .execute(&mut *ctx.conn)
    .await?;
    let (lot_id, hu_id) = match table {
        "stock_lot" => (Some(id), None),
        _ => (None, Some(id)),
    };
    sqlx::query(
        "INSERT INTO stock_status_change (id, company_id, lot_id, hu_id, from_status, to_status,
             reason, user_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(new_id())
    .bind(company_id)
    .bind(lot_id)
    .bind(hu_id)
    .bind(&from)
    .bind(status.text())
    .bind(reason)
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?;
    ctx.touch(resource, id);
    Ok(StatusOutput {
        id,
        code,
        from_status: from,
        status: status.text().into(),
        reason: reason.into(),
    })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetLotStatusInput {
    /// The lot or serial number (its id).
    lot_id: Uuid,
    /// released, hold or rejected.
    status: Status,
    /// Why: a test result, a complaint, a release by quality. Kept with
    /// the change.
    reason: String,
}

pub(crate) struct SetLotStatus;

#[async_trait]
impl Command for SetLotStatus {
    type Input = SetLotStatusInput;
    type Output = StatusOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_lot.set_status",
            "Release a lot, put it on hold or reject it, saying why; every change is kept with \
             its reason and who made it. Goods of a lot on hold or rejected do not count as \
             available and may not be delivered or consumed unless the company's policy \
             stock.status_issue allows it; they can still be moved, written off and returned.",
        )
        .permission("stock_lot:set_status")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetLotStatusInput) -> Result<StatusOutput> {
        set_status(ctx, "stock_lot", input.lot_id, input.status, &input.reason).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetHuStatusInput {
    /// The handling unit.
    hu_id: Uuid,
    /// released, hold or rejected.
    status: Status,
    /// Why: kept with the change.
    reason: String,
}

pub(crate) struct SetHuStatus;

#[async_trait]
impl Command for SetHuStatus {
    type Input = SetHuStatusInput;
    type Output = StatusOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hu.set_status",
            "Release a handling unit, put it on hold or reject it, saying why; every change is \
             kept with its reason and who made it. Everything in it, and in the handling units \
             inside it, is then held as well: left out of what is available, and not delivered \
             or consumed unless the company's policy stock.status_issue allows it.",
        )
        .permission("stock_hu:set_status")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetHuStatusInput) -> Result<StatusOutput> {
        set_status(ctx, "stock_hu", input.hu_id, input.status, &input.reason).await
    }
}

/// What of an item in a warehouse may not be used now: everything in a
/// warehouse that is not usable, else the goods of lots and HUs not
/// released.
pub async fn blocked(
    conn: &mut PgConnection,
    item_id: Uuid,
    warehouse_id: Uuid,
) -> Result<erpcraft_kernel::Decimal> {
    Ok(
        sqlx::query_scalar("SELECT COALESCE(stock_blocked_qty($1, $2), 0)")
            .bind(item_id)
            .bind(warehouse_id)
            .fetch_one(&mut *conn)
            .await?,
    )
}
