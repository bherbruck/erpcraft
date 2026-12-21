//! Holds by holder, and goods received on hold (stock migration 24).
//!
//! A lot, a handling unit, or an item in one warehouse (loose goods) can
//! be held by several holders at once, each a row of `stock_hold`: a
//! person (the `manual` holder, which [`crate::lot_status`]'s
//! `stock_lot.set_status` and `stock_hu.set_status` act as), an open
//! inspection, a count, a recall. Each holder places and releases its own
//! hold; a lot or HU is on hold while any holder remains, and a release
//! takes off only the holder that releases. A rejected lot or HU stays
//! rejected whatever its holders. Loose goods held count as blocked and are
//! asked about like a held lot.
//!
//! Every hold and release locks what it holds (the lot's or HU's row, or
//! an advisory lock for loose goods), so that two holders placing and
//! releasing at once see each other.
//!
//! An item may also say that goods of it received in some movements (a
//! purchase receipt, production output, a customer return) start held,
//! in the posting's own transaction ([`apply_receive_holds`], called by
//! [`crate::post`]): the lots and HUs the goods go into are held by the
//! rule's holder, and loose goods of an untracked item, which have nothing
//! to carry a hold, are received into the rule's quarantine warehouse (one
//! that is not usable) instead.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, EntityMeta, Error, FieldMeta, FieldType, JsonSchema, PgConnection,
    Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::StockLine;

/// The holder a person is, through the status commands.
pub const MANUAL: &str = "manual";

/// Place and release holds of loose goods (an item in a warehouse).
pub const LOOSE: &str = "stock_hold:loose";
/// Say which goods start held when they are received.
pub const CONFIGURE: &str = "stock_receive_hold:write";

/// What a hold is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Lot(Uuid),
    Hu(Uuid),
    /// Loose goods: everything of the item in the warehouse.
    Loose {
        item_id: Uuid,
        warehouse_id: Uuid,
    },
}

impl Target {
    fn noun(self) -> &'static str {
        match self {
            Target::Lot(_) => "lot",
            Target::Hu(_) => "handling unit",
            Target::Loose { .. } => "item in the warehouse",
        }
    }

    /// The permission that places and releases holds on it.
    pub fn permission(self) -> &'static str {
        match self {
            Target::Lot(_) => "stock_lot:set_status",
            Target::Hu(_) => "stock_hu:set_status",
            Target::Loose { .. } => LOOSE,
        }
    }

    /// The condition on `stock_hold` that picks its rows, from `$1` (and
    /// `$2` for loose goods).
    fn condition(self) -> &'static str {
        match self {
            Target::Lot(_) => "lot_id = $1",
            Target::Hu(_) => "hu_id = $1",
            Target::Loose { .. } => "item_id = $1 AND warehouse_id = $2",
        }
    }

    fn ids(self) -> (Uuid, Option<Uuid>) {
        match self {
            Target::Lot(id) | Target::Hu(id) => (id, None),
            Target::Loose {
                item_id,
                warehouse_id,
            } => (item_id, Some(warehouse_id)),
        }
    }
}

/// Who holds: a word and the id of the holder's record (empty for none).
#[derive(Debug, Clone, Copy)]
pub struct Holder<'a> {
    pub kind: &'a str,
    pub id: &'a str,
}

/// One open hold.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct HolderView {
    pub holder_type: String,
    /// The holder's record; empty for none.
    pub holder_id: String,
    pub reason: String,
    pub held_by: Option<Uuid>,
    pub held_at: DateTime<Utc>,
}

/// What is held, locked: its company, its code for messages and its
/// status (for loose goods: hold while held, else released).
pub(crate) struct Locked {
    pub company_id: Uuid,
    pub code: String,
    pub status: String,
}

/// Lock what a hold is on and read it; `None` when there is no such lot,
/// HU, item or warehouse. A lot or HU is locked FOR UPDATE, as the status
/// commands and the ledger lock it; loose goods by an advisory lock on the
/// item and warehouse.
pub(crate) async fn lock(conn: &mut PgConnection, target: Target) -> Result<Option<Locked>> {
    let row: Option<(Uuid, String, String)> = match target {
        Target::Lot(id) => {
            sqlx::query_as(
                "SELECT company_id, code, status FROM stock_lot WHERE id = $1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?
        }
        Target::Hu(id) => {
            sqlx::query_as("SELECT company_id, code, status FROM stock_hu WHERE id = $1 FOR UPDATE")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?
        }
        Target::Loose {
            item_id,
            warehouse_id,
        } => {
            sqlx::query(
                "SELECT pg_advisory_xact_lock(hashtextextended('stock_hold:' || $1 || $2, 0))",
            )
            .bind(item_id.to_string())
            .bind(warehouse_id.to_string())
            .execute(&mut *conn)
            .await?;
            let found: Option<(Uuid, String)> = sqlx::query_as(
                "SELECT w.company_id, i.code || ' in ' || w.code FROM item i, warehouse w
                 WHERE i.id = $1 AND w.id = $2",
            )
            .bind(item_id)
            .bind(warehouse_id)
            .fetch_optional(&mut *conn)
            .await?;
            match found {
                None => None,
                Some((company, code)) => {
                    let held = !holders(&mut *conn, target).await?.is_empty();
                    Some((company, code, if held { "hold" } else { "released" }.into()))
                }
            }
        }
    };
    Ok(row.map(|(company_id, code, status)| Locked {
        company_id,
        code,
        status,
    }))
}

/// The open holds on something, oldest first.
pub async fn holders(conn: &mut PgConnection, target: Target) -> Result<Vec<HolderView>> {
    let (first, second) = target.ids();
    Ok(sqlx::query_as(&format!(
        "SELECT holder_type, holder_id, reason, held_by, held_at FROM stock_hold
         WHERE {} AND released_at IS NULL ORDER BY held_at, id",
        target.condition()
    ))
    .bind(first)
    .bind(second)
    .fetch_all(&mut *conn)
    .await?)
}

/// Change the status of a lot or HU and record why.
pub(crate) async fn change_status(
    conn: &mut PgConnection,
    target: Target,
    company_id: Uuid,
    from: &str,
    to: &str,
    reason: &str,
    user: Option<Uuid>,
) -> Result<()> {
    let (table, lot_id, hu_id) = match target {
        Target::Lot(id) => ("stock_lot", Some(id), None),
        Target::Hu(id) => ("stock_hu", None, Some(id)),
        Target::Loose { .. } => return Ok(()),
    };
    let reason: String = reason.chars().take(2000).collect();
    sqlx::query(&format!(
        "UPDATE {table} SET status = $2, status_reason = $3, status_changed_at = now()
         WHERE id = $1"
    ))
    .bind(lot_id.or(hu_id))
    .bind(to)
    .bind(&reason)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO stock_status_change (id, company_id, lot_id, hu_id, from_status, to_status,
             reason, user_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(new_id())
    .bind(company_id)
    .bind(lot_id)
    .bind(hu_id)
    .bind(from)
    .bind(to)
    .bind(&reason)
    .bind(user)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Add the holder's row on something locked. Whether it was added (false:
/// the holder holds it already).
pub(crate) async fn add_holder(
    conn: &mut PgConnection,
    target: Target,
    company_id: Uuid,
    holder: Holder<'_>,
    reason: &str,
    user: Option<Uuid>,
) -> Result<bool> {
    let (lot_id, hu_id, item_id, warehouse_id) = match target {
        Target::Lot(id) => (Some(id), None, None, None),
        Target::Hu(id) => (None, Some(id), None, None),
        Target::Loose {
            item_id,
            warehouse_id,
        } => (None, None, Some(item_id), Some(warehouse_id)),
    };
    let reason: String = reason.chars().take(2000).collect();
    let added = sqlx::query(
        "INSERT INTO stock_hold (id, company_id, lot_id, hu_id, item_id, warehouse_id,
             holder_type, holder_id, reason, held_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         ON CONFLICT DO NOTHING",
    )
    .bind(new_id())
    .bind(company_id)
    .bind(lot_id)
    .bind(hu_id)
    .bind(item_id)
    .bind(warehouse_id)
    .bind(holder.kind)
    .bind(holder.id)
    .bind(&reason)
    .bind(user)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(added > 0)
}

/// Take the holder's row off something locked. Whether there was one.
pub(crate) async fn remove_holder(
    conn: &mut PgConnection,
    target: Target,
    holder: Holder<'_>,
    reason: Option<&str>,
    user: Option<Uuid>,
) -> Result<bool> {
    let (first, second) = target.ids();
    let done = sqlx::query(&format!(
        "UPDATE stock_hold SET released_at = now(), released_by = $5, release_reason = $6
         WHERE {} AND holder_type = $3 AND holder_id = $4 AND released_at IS NULL",
        target.condition()
    ))
    .bind(first)
    .bind(second)
    .bind(holder.kind)
    .bind(holder.id)
    .bind(user)
    .bind(reason.map(|r| r.chars().take(2000).collect::<String>()))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(done > 0)
}

/// What a hold or a release changed.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub company_id: Uuid,
    /// The status now: released, hold or rejected.
    pub status: String,
    /// Whether anything changed.
    pub changed: bool,
}

/// Hold something by a holder, in the caller's transaction: the lot or HU
/// goes on hold if it was released. Holding it again by the same holder
/// changes nothing. `Ok(None)` when there is no such thing; the caller
/// checks who may hold it.
pub async fn place(
    conn: &mut PgConnection,
    target: Target,
    holder: Holder<'_>,
    reason: &str,
    user: Option<Uuid>,
) -> Result<Option<Outcome>> {
    let Some(locked) = lock(&mut *conn, target).await? else {
        return Ok(None);
    };
    place_locked(conn, target, &locked, holder, reason, user)
        .await
        .map(Some)
}

pub(crate) async fn place_locked(
    conn: &mut PgConnection,
    target: Target,
    locked: &Locked,
    holder: Holder<'_>,
    reason: &str,
    user: Option<Uuid>,
) -> Result<Outcome> {
    let added = add_holder(&mut *conn, target, locked.company_id, holder, reason, user).await?;
    let mut status = locked.status.clone();
    if status == "released" {
        change_status(
            &mut *conn,
            target,
            locked.company_id,
            "released",
            "hold",
            reason,
            user,
        )
        .await?;
        status = "hold".into();
    }
    Ok(Outcome {
        company_id: locked.company_id,
        status,
        changed: added,
    })
}

/// Release a holder's hold, in the caller's transaction: the lot or HU is
/// released once no holder remains (a rejected one stays rejected). A
/// holder that holds nothing changes nothing.
pub async fn release(
    conn: &mut PgConnection,
    target: Target,
    holder: Holder<'_>,
    reason: Option<&str>,
    user: Option<Uuid>,
) -> Result<Option<Outcome>> {
    let Some(locked) = lock(&mut *conn, target).await? else {
        return Ok(None);
    };
    release_locked(conn, target, &locked, holder, reason, user)
        .await
        .map(Some)
}

pub(crate) async fn release_locked(
    conn: &mut PgConnection,
    target: Target,
    locked: &Locked,
    holder: Holder<'_>,
    reason: Option<&str>,
    user: Option<Uuid>,
) -> Result<Outcome> {
    let removed = remove_holder(&mut *conn, target, holder, reason, user).await?;
    let remaining = holders(&mut *conn, target).await?;
    let mut status = locked.status.clone();
    if matches!(target, Target::Loose { .. }) {
        status = if remaining.is_empty() {
            "released"
        } else {
            "hold"
        }
        .into();
    } else if removed && status == "hold" && remaining.is_empty() {
        let why = reason
            .map(str::to_owned)
            .unwrap_or_else(|| format!("released by {}", holder.kind.replace('_', " ")));
        change_status(
            &mut *conn,
            target,
            locked.company_id,
            "hold",
            "released",
            &why,
            user,
        )
        .await?;
        status = "released".into();
    }
    Ok(Outcome {
        company_id: locked.company_id,
        status,
        changed: removed,
    })
}

// ------------------------------------------------------- receive on hold

/// A rule that goods of an item received in some movements start held.
#[derive(Debug, Clone, sqlx::FromRow)]
struct ReceiveRule {
    holder_type: String,
    holder_id: String,
    reason: String,
    quarantine_warehouse_id: Option<Uuid>,
}

/// Hold what a posting brings in, as the item's receive rules say for
/// `context`: before the entries are written, loose goods of an untracked
/// item go to the quarantine warehouse instead (a changed copy of the
/// lines is returned); after, [`hold_received`] holds lots and HUs.
pub(crate) async fn redirect_received(
    conn: &mut PgConnection,
    company_id: Uuid,
    lines: &[StockLine],
    context: &str,
) -> Result<Option<Vec<StockLine>>> {
    let mut changed: Option<Vec<StockLine>> = None;
    for (n, line) in lines.iter().enumerate() {
        if !line.qty.is_sign_positive() || line.hu_id.is_some() || !line.lots.is_empty() {
            continue;
        }
        let rules = rules_for(&mut *conn, company_id, line.item_id, context).await?;
        let Some(rule) = rules.first() else { continue };
        let quarantine = rules
            .iter()
            .find_map(|r| r.quarantine_warehouse_id)
            .ok_or_else(|| {
                Error::validation(format!(
                    "line {}: goods of this item start held when received ({}), and loose goods \
                     of an untracked item can only be held in a quarantine warehouse, which the \
                     rule does not name",
                    n + 1,
                    rule.reason
                ))
            })?;
        let lines = changed.get_or_insert_with(|| lines.to_vec());
        lines[n].warehouse_id = quarantine;
    }
    Ok(changed)
}

async fn rules_for(
    conn: &mut PgConnection,
    company_id: Uuid,
    item_id: Uuid,
    context: &str,
) -> Result<Vec<ReceiveRule>> {
    Ok(sqlx::query_as(
        "SELECT holder_type, holder_id, reason, quarantine_warehouse_id FROM stock_receive_hold
         WHERE company_id = $1 AND item_id = $2 AND $3 = ANY (contexts)
         ORDER BY holder_type, holder_id",
    )
    .bind(company_id)
    .bind(item_id)
    .bind(context)
    .fetch_all(&mut *conn)
    .await?)
}

/// Hold the lots and HUs goods were received into, as the item's receive
/// rules say for `context`. Called by [`crate::post`] after the entries.
pub(crate) async fn hold_received(
    conn: &mut PgConnection,
    company_id: Uuid,
    lines: &[StockLine],
    context: &str,
    user: Option<Uuid>,
) -> Result<()> {
    let any: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM stock_receive_hold
                         WHERE company_id = $1 AND item_id = ANY ($2) AND $3 = ANY (contexts))",
    )
    .bind(company_id)
    .bind(lines.iter().map(|l| l.item_id).collect::<Vec<_>>())
    .bind(context)
    .fetch_one(&mut *conn)
    .await?;
    if !any {
        return Ok(());
    }
    let mut targets = vec![];
    for line in lines.iter().filter(|l| l.qty.is_sign_positive()) {
        let rules = rules_for(&mut *conn, company_id, line.item_id, context).await?;
        if rules.is_empty() {
            continue;
        }
        let mut on: Vec<Target> = line.lots.iter().map(|l| Target::Lot(l.lot_id)).collect();
        if on.is_empty()
            && let Some(hu) = line.hu_id
        {
            on.push(Target::Hu(hu));
        }
        for target in on {
            for rule in &rules {
                targets.push((target, rule.clone()));
            }
        }
    }
    // One order for every posting, so that two lock the same rows one way.
    targets.sort_by_key(|(t, r)| (t.ids().0, r.holder_type.clone(), r.holder_id.clone()));
    for (target, rule) in targets {
        let holder = Holder {
            kind: &rule.holder_type,
            id: &rule.holder_id,
        };
        place(&mut *conn, target, holder, &rule.reason, user).await?;
    }
    Ok(())
}

// ------------------------------------------------------------- entities

pub(crate) fn entities() -> Vec<EntityMeta> {
    let company = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .required()
            .immutable()
    };
    vec![
        EntityMeta::new("stock_hold", "Stock hold")
            .field(company())
            .field(FieldMeta::new(
                "lot_id",
                "Lot",
                FieldType::link("stock_lot"),
            ))
            .field(FieldMeta::new(
                "hu_id",
                "Handling unit",
                FieldType::link("stock_hu"),
            ))
            .field(FieldMeta::new("item_id", "Item", FieldType::link("item")))
            .field(FieldMeta::new(
                "warehouse_id",
                "Warehouse",
                FieldType::link("warehouse"),
            ))
            .field(
                FieldMeta::new("holder_type", "Holder", FieldType::Text)
                    .help("Who holds it: manual for a person, or the kind of record that does."),
            )
            .field(FieldMeta::new(
                "holder_id",
                "Holder record",
                FieldType::Text,
            ))
            .field(FieldMeta::new("reason", "Why", FieldType::Text))
            .field(FieldMeta::new(
                "held_by",
                "Held by",
                FieldType::link("user"),
            ))
            .field(FieldMeta::new("held_at", "Held", FieldType::Timestamp))
            .field(FieldMeta::new(
                "release_reason",
                "Why released",
                FieldType::Text,
            ))
            .field(FieldMeta::new(
                "released_by",
                "Released by",
                FieldType::link("user"),
            ))
            .field(
                FieldMeta::new("released_at", "Released", FieldType::Timestamp)
                    .help("Empty while the hold is open."),
            )
            .order_by(&["held_at", "id"])
            .read_only()
            .company_field("company_id"),
        EntityMeta::new("stock_receive_hold", "Received on hold")
            .field(company())
            .field(FieldMeta::new("item_id", "Item", FieldType::link("item")))
            .field(FieldMeta::new("holder_type", "Holder", FieldType::Text))
            .field(FieldMeta::new(
                "holder_id",
                "Holder record",
                FieldType::Text,
            ))
            .field(FieldMeta::new("reason", "Why", FieldType::Text))
            .field(FieldMeta::new(
                "quarantine_warehouse_id",
                "Quarantine warehouse",
                FieldType::link("warehouse"),
            ))
            .field(FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly())
            .order_by(&["created_at", "id"])
            .read_only()
            .company_field("company_id"),
    ]
}

// ------------------------------------------------------------- commands

fn check_holder(kind: &str, id: &str) -> Result<()> {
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
    if kind == MANUAL {
        return Err(Error::field(
            "holder_type",
            "a person holds through stock_lot.set_status or stock_hu.set_status",
        ));
    }
    if id.len() > 200 || id.chars().any(char::is_control) {
        return Err(Error::field(
            "holder_id",
            "at most 200 printable characters",
        ));
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HoldInput {
    /// The lot or serial number held.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "stock_lot", "key": "id" }))]
    lot_id: Option<Uuid>,
    /// The handling unit held, with everything in it.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "stock_hu", "key": "id" }))]
    hu_id: Option<Uuid>,
    /// For loose goods: the item held, with warehouse_id.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Option<Uuid>,
    /// For loose goods: the warehouse the item is held in.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    warehouse_id: Option<Uuid>,
    /// Who holds: a lowercase word naming the kind of record (an
    /// inspection, a count, a recall); not manual.
    holder_type: String,
    /// The holder's record; empty when left out.
    holder_id: Option<String>,
    /// Placing: why it is held. Releasing: why it may go, kept with the
    /// hold.
    reason: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct HoldOutput {
    lot_id: Option<Uuid>,
    hu_id: Option<Uuid>,
    item_id: Option<Uuid>,
    warehouse_id: Option<Uuid>,
    /// The status now: released, hold or rejected (for loose goods, hold
    /// while any holder remains).
    status: String,
    /// The holders that hold it now.
    holders: Vec<HolderView>,
}

impl HoldInput {
    fn target(&self) -> Result<Target> {
        match (self.lot_id, self.hu_id, self.item_id, self.warehouse_id) {
            (Some(lot), None, None, None) => Ok(Target::Lot(lot)),
            (None, Some(hu), None, None) => Ok(Target::Hu(hu)),
            (None, None, Some(item_id), Some(warehouse_id)) => Ok(Target::Loose {
                item_id,
                warehouse_id,
            }),
            _ => Err(Error::field(
                "lot_id",
                "name one lot, one handling unit, or an item and a warehouse",
            )),
        }
    }
}

/// The target, locked, for a caller who may hold it; not found otherwise.
async fn locked_for(ctx: &mut Ctx<'_>, target: Target) -> Result<Locked> {
    let found = lock(&mut *ctx.conn, target).await?;
    match found {
        Some(locked) if ctx.actor.can(target.permission(), locked.company_id) => Ok(locked),
        _ => Err(Error::not_found(target.noun())),
    }
}

async fn output(
    ctx: &mut Ctx<'_>,
    input: &HoldInput,
    target: Target,
    status: String,
) -> Result<HoldOutput> {
    let holders = holders(&mut *ctx.conn, target).await?;
    if let Target::Lot(id) | Target::Hu(id) = target {
        ctx.touch(
            if matches!(target, Target::Lot(_)) {
                "stock_lot"
            } else {
                "stock_hu"
            },
            id,
        );
    }
    Ok(HoldOutput {
        lot_id: input.lot_id,
        hu_id: input.hu_id,
        item_id: input.item_id,
        warehouse_id: input.warehouse_id,
        status,
        holders,
    })
}

fn person(ctx: &Ctx<'_>) -> Uuid {
    ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id)
}

pub(crate) struct Place;

#[async_trait]
impl Command for Place {
    type Input = HoldInput;
    type Output = HoldOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hold.place",
            "Hold a lot, a handling unit, or an item in a warehouse (loose goods) by a holder: \
             a kind of record and its id, such as an inspection. A lot or handling unit goes on \
             hold (a rejected one stays rejected) and stays on hold while any holder remains; \
             each holder releases only its own hold (stock_hold.release). Held goods do not \
             count as available and are not delivered or consumed unless the policy \
             stock.status_issue allows it. Holding again by the same holder changes nothing. \
             Takes stock_lot:set_status, stock_hu:set_status or, for loose goods, \
             stock_hold:loose.",
        )
        .label("Hold")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: HoldInput) -> Result<HoldOutput> {
        let target = input.target()?;
        let holder_id = input.holder_id.clone().unwrap_or_default();
        check_holder(&input.holder_type, &holder_id)?;
        let reason = input
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .ok_or_else(|| Error::field("reason", "say why it is held"))?
            .to_owned();
        let locked = locked_for(ctx, target).await?;
        let holder = Holder {
            kind: &input.holder_type,
            id: &holder_id,
        };
        let user = Some(person(ctx));
        let done = place_locked(&mut *ctx.conn, target, &locked, holder, &reason, user).await?;
        if !done.changed {
            ctx.no_change();
        }
        output(ctx, &input, target, done.status).await
    }
}

pub(crate) struct Release;

#[async_trait]
impl Command for Release {
    type Input = HoldInput;
    type Output = HoldOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hold.release",
            "Release one holder's hold of a lot, a handling unit, or an item in a warehouse: \
             only that holder's, so that other holders (a person, another inspection) still \
             hold it. A lot or handling unit on hold is released once no holder remains; a \
             rejected one stays rejected. Releasing a holder that holds nothing changes \
             nothing. Takes the permission stock_hold.place takes.",
        )
        .label("Release hold")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: HoldInput) -> Result<HoldOutput> {
        let target = input.target()?;
        let holder_id = input.holder_id.clone().unwrap_or_default();
        check_holder(&input.holder_type, &holder_id)?;
        let reason = input
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
        let locked = locked_for(ctx, target).await?;
        let holder = Holder {
            kind: &input.holder_type,
            id: &holder_id,
        };
        let user = Some(person(ctx));
        let done = release_locked(
            &mut *ctx.conn,
            target,
            &locked,
            holder,
            reason.as_deref(),
            user,
        )
        .await?;
        if !done.changed {
            ctx.no_change();
        }
        output(ctx, &input, target, done.status).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReceiveHoldInput {
    /// The company whose receipts it applies to.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The item whose goods start held.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Uuid,
    /// Who holds them: a lowercase word naming the kind of record; not
    /// manual.
    holder_type: String,
    /// The holder's record; empty when left out.
    holder_id: Option<String>,
    /// Setting: why they are held, kept with each hold.
    reason: Option<String>,
    /// Setting: the movements whose incoming goods start held, such as
    /// purchase_receipt, production (output) or sales_return.
    contexts: Option<Vec<String>>,
    /// Setting: where loose goods of an untracked item are received
    /// instead, a warehouse that is not usable. Required for an untracked
    /// item.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    quarantine_warehouse_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ReceiveHoldOutput {
    company_id: Uuid,
    item_id: Uuid,
    holder_type: String,
    holder_id: String,
    /// Whether the rule is in force now.
    active: bool,
}

pub(crate) struct SetReceiveHold;

#[async_trait]
impl Command for SetReceiveHold {
    type Input = ReceiveHoldInput;
    type Output = ReceiveHoldOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_receive_hold.set",
            "Say that goods of an item received in some movements (purchase_receipt, \
             production output, sales_return, ...) start held by a holder, in the posting's own \
             transaction: the lots and handling units they go into are held \
             (stock_hold.release takes the hold off). Loose goods of an untracked item are \
             received into the quarantine warehouse instead, which must not be usable; an \
             untracked item needs one. Setting the same holder again replaces its rule. Takes \
             stock_receive_hold:write.",
        )
        .permission(CONFIGURE)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReceiveHoldInput) -> Result<ReceiveHoldOutput> {
        ctx.require(CONFIGURE, input.company_id)?;
        let holder_id = input.holder_id.unwrap_or_default();
        check_holder(&input.holder_type, &holder_id)?;
        let reason = input
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .ok_or_else(|| Error::field("reason", "say why the goods are held"))?
            .chars()
            .take(2000)
            .collect::<String>();
        let contexts = input.contexts.unwrap_or_default();
        if contexts.is_empty()
            || contexts.len() > 20
            || !contexts.iter().all(|c| {
                !c.is_empty()
                    && c.len() <= 63
                    && c.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            })
        {
            return Err(Error::field(
                "contexts",
                "name 1 to 20 movements, such as purchase_receipt or production",
            ));
        }
        let tracking: Option<String> =
            sqlx::query_scalar("SELECT tracking FROM item WHERE id = $1")
                .bind(input.item_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let tracking = tracking.ok_or_else(|| Error::field("item_id", "no such item"))?;
        if let Some(quarantine) = input.quarantine_warehouse_id {
            let found: Option<(Uuid, bool, bool)> =
                sqlx::query_as("SELECT company_id, usable, transit FROM warehouse WHERE id = $1")
                    .bind(quarantine)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            match found {
                Some((company, usable, transit)) if company == input.company_id => {
                    if usable || transit {
                        return Err(Error::field(
                            "quarantine_warehouse_id",
                            "a quarantine warehouse is one that is not usable and holds no goods \
                             in transit",
                        ));
                    }
                }
                _ => {
                    return Err(Error::field(
                        "quarantine_warehouse_id",
                        "no such warehouse of the company",
                    ));
                }
            }
        } else if tracking == "none" {
            return Err(Error::field(
                "quarantine_warehouse_id",
                "loose goods of an untracked item have nothing to carry a hold: name the \
                 quarantine warehouse (one that is not usable) they are received into",
            ));
        }
        sqlx::query(
            "INSERT INTO stock_receive_hold (id, company_id, item_id, holder_type, holder_id,
                 reason, contexts, quarantine_warehouse_id, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (company_id, item_id, holder_type, holder_id) DO UPDATE
             SET reason = EXCLUDED.reason, contexts = EXCLUDED.contexts,
                 quarantine_warehouse_id = EXCLUDED.quarantine_warehouse_id",
        )
        .bind(new_id())
        .bind(input.company_id)
        .bind(input.item_id)
        .bind(&input.holder_type)
        .bind(&holder_id)
        .bind(&reason)
        .bind(&contexts)
        .bind(input.quarantine_warehouse_id)
        .bind(person(ctx))
        .execute(&mut *ctx.conn)
        .await?;
        Ok(ReceiveHoldOutput {
            company_id: input.company_id,
            item_id: input.item_id,
            holder_type: input.holder_type,
            holder_id,
            active: true,
        })
    }
}

pub(crate) struct ClearReceiveHold;

#[async_trait]
impl Command for ClearReceiveHold {
    type Input = ReceiveHoldInput;
    type Output = ReceiveHoldOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_receive_hold.clear",
            "Stop holding goods of an item when they are received, for one holder. Holds \
             already placed stay until released. Clearing a rule that is not there changes \
             nothing. Takes stock_receive_hold:write.",
        )
        .permission(CONFIGURE)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReceiveHoldInput) -> Result<ReceiveHoldOutput> {
        ctx.require(CONFIGURE, input.company_id)?;
        let holder_id = input.holder_id.unwrap_or_default();
        check_holder(&input.holder_type, &holder_id)?;
        let gone = sqlx::query(
            "DELETE FROM stock_receive_hold
             WHERE company_id = $1 AND item_id = $2 AND holder_type = $3 AND holder_id = $4",
        )
        .bind(input.company_id)
        .bind(input.item_id)
        .bind(&input.holder_type)
        .bind(&holder_id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if gone == 0 {
            ctx.no_change();
        }
        Ok(ReceiveHoldOutput {
            company_id: input.company_id,
            item_id: input.item_id,
            holder_type: input.holder_type,
            holder_id,
            active: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_holder_is_a_word_and_not_a_person() {
        assert!(check_holder("inspection", "abc").is_ok());
        assert!(check_holder("count_2", "").is_ok());
        assert!(check_holder("manual", "").is_err());
        assert!(check_holder("Inspection", "").is_err());
        assert!(check_holder("", "").is_err());
        assert!(check_holder("a-b", "").is_err());
        assert!(check_holder("x", &"y".repeat(201)).is_err());
    }
}
