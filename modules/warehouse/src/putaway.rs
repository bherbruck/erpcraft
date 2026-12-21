//! Put away: `putaway.suggest` says where goods that came in should go,
//! `putaway.confirm` moves them there, confirmed by scanning the location.
//!
//! A suggestion comes, in this order, from the put-away rules for the
//! item (lowest priority number first), from the locations that already
//! hold the item, and from empty locations, each with room for the
//! quantity (capacity less what is in it, of every item; no capacity is
//! no limit), along the walking route. Only locations with none inside
//! them, active and usable, never staging or dock places. The person may
//! scan another location: what was suggested is kept beside what was done.

use std::collections::HashMap;

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, Uuid, async_trait, new_id,
    schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ask::{self, Item, Location, Locations, uuid};
use crate::moves::{self, Owner};
use crate::{PUT_AWAY, READ};

/// The most suggestions given.
const MAX_SUGGESTIONS: usize = 10;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Suggestion {
    location_id: Uuid,
    /// What to scan there.
    code: String,
    /// rule, holds_item or empty.
    reason: String,
    /// Room left before the goods; none when it has no capacity set.
    room: Option<Decimal>,
}

#[derive(Serialize, JsonSchema)]
pub struct SuggestOutput {
    item_id: Uuid,
    item_code: String,
    /// The handling unit scanned, if one was.
    hu_id: Option<Uuid>,
    qty: Decimal,
    /// The first is the suggestion; the others are where else it fits.
    suggestions: Vec<Suggestion>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuggestInput {
    /// The company the goods are the company's.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The item to put away; or give `code`, or `hu_id`.
    item_id: Option<Uuid>,
    /// What was scanned on the goods: an item's code, or a handling
    /// unit's code (SSCC or licence plate).
    code: Option<String>,
    /// The handling unit to put away, whole.
    hu_id: Option<Uuid>,
    /// How much; what the handling unit holds of the item, or 1, when
    /// omitted.
    qty: Option<Decimal>,
    /// Where the goods are now: the receiving place. Suggestions are
    /// inside the same warehouse.
    from_location_id: Option<Uuid>,
    /// Look only inside this warehouse.
    warehouse_id: Option<Uuid>,
}

/// What is to be put away: the item, the handling unit, the quantity and
/// where it is.
struct Goods {
    item: Item,
    hu: Option<Uuid>,
    at: Option<Uuid>,
    qty: Decimal,
}

async fn goods(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    item_id: Option<Uuid>,
    code: Option<&str>,
    hu_id: Option<Uuid>,
    qty: Option<Decimal>,
) -> Result<Goods> {
    let hu = match (hu_id, code) {
        (Some(id), _) => Some(ask::hu(ctx, company, &id.to_string()).await?),
        (None, Some(code)) if item_id.is_none() => match ask::scanned_item(ctx, code).await? {
            Some(item) => {
                return Ok(Goods {
                    item,
                    hu: None,
                    at: None,
                    qty: qty.unwrap_or(Decimal::ONE),
                });
            }
            None => Some(ask::hu(ctx, company, code).await.map_err(|_| {
                Error::field("code", "names no item or handling unit you may read")
            })?),
        },
        _ => None,
    };
    if let Some((hu, at, found)) = hu {
        // The item it holds most of.
        let mut by_item: HashMap<Uuid, Decimal> = HashMap::new();
        for row in found["contents"].as_array().into_iter().flatten() {
            if let Some(item) = uuid(&row["item_id"]) {
                *by_item.entry(item).or_default() += ask::dec(&row["qty"]);
            }
        }
        let (item, held) = by_item
            .into_iter()
            .max_by(|a, b| a.1.cmp(&b.1))
            .ok_or_else(|| Error::validation("the handling unit holds nothing"))?;
        return Ok(Goods {
            item: ask::item(ctx, item).await?,
            hu: Some(hu),
            at: Some(at),
            qty: qty.unwrap_or(held),
        });
    }
    let item = item_id.ok_or_else(|| Error::validation("give item_id, code or hu_id"))?;
    Ok(Goods {
        item: ask::item(ctx, item).await?,
        hu: None,
        at: None,
        qty: qty.unwrap_or(Decimal::ONE),
    })
}

/// Where goods of `item` should go, best first.
async fn suggest(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    locations: &Locations,
    item: Uuid,
    qty: Decimal,
    from: Option<Uuid>,
    within: Option<Uuid>,
) -> Result<Vec<Suggestion>> {
    let scope = within.or_else(|| from.map(|f| locations.root(f)));
    let candidates: Vec<&Location> = match scope {
        Some(scope) => locations.below(scope),
        None => locations.by_id.values().collect(),
    };
    let candidates: Vec<&Location> = candidates
        .into_iter()
        .filter(|l| {
            l.active
                && l.usable
                && !l.transit
                && !l.waiting_place()
                && Some(l.id) != from
                && !locations.has_children(l.id)
        })
        .collect();
    // What is in each location, of every item, and of this one.
    let mut filled: HashMap<Uuid, Decimal> = HashMap::new();
    let mut holds: HashMap<Uuid, Decimal> = HashMap::new();
    for (it, location, on, _) in ask::on_hand(ctx, company, None).await? {
        *filled.entry(location).or_default() += on;
        if it == item && on > Decimal::ZERO {
            *holds.entry(location).or_default() += on;
        }
    }
    let room = |l: &Location| {
        l.capacity
            .map(|c| c - filled.get(&l.id).copied().unwrap_or_default())
    };
    let fits = |l: &Location| room(l).is_none_or(|r| r >= qty);
    let mut out: Vec<Suggestion> = vec![];
    let push = |l: &Location, reason: &str, out: &mut Vec<Suggestion>| {
        if !out.iter().any(|s| s.location_id == l.id) && fits(l) {
            out.push(Suggestion {
                location_id: l.id,
                code: l.code.clone(),
                reason: reason.into(),
                room: room(l).map(|r| r.normalize()),
            });
        }
    };
    let rules: Vec<Uuid> = sqlx::query_scalar(
        "SELECT location_id FROM putaway_rule
         WHERE company_id = $1 AND active AND (item_id = $2 OR item_id IS NULL)
         ORDER BY item_id IS NULL, priority, created_at",
    )
    .bind(company)
    .bind(item)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for id in rules {
        if let Some(l) = candidates.iter().find(|l| l.id == id) {
            push(l, "rule", &mut out);
        }
    }
    let mut walk = candidates.clone();
    walk.sort_by(|a, b| a.walk().cmp(&b.walk()));
    for l in walk.iter().filter(|l| holds.contains_key(&l.id)) {
        push(l, "holds_item", &mut out);
    }
    for l in walk
        .iter()
        .filter(|l| filled.get(&l.id).copied().unwrap_or_default() <= Decimal::ZERO)
    {
        push(l, "empty", &mut out);
    }
    out.truncate(MAX_SUGGESTIONS);
    Ok(out)
}

pub struct Suggest;

#[async_trait]
impl Command for Suggest {
    type Input = SuggestInput;
    type Output = SuggestOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "putaway.suggest",
            "Say where goods that came in should go: by the put-away rules for the item, then \
             the locations that already hold it, then empty ones, each with room for the \
             quantity, along the walking route; inside the warehouse they are in. Scan an item \
             or a handling unit (code), or name it. The first suggestion is the one to take; \
             the person may choose another with putaway.confirm.",
        )
        .permission(READ)
        .resource("putaway")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SuggestInput) -> Result<SuggestOutput> {
        let company = input.company_id;
        ctx.require(READ, company)?;
        let goods = goods(
            ctx,
            company,
            input.item_id,
            input.code.as_deref(),
            input.hu_id,
            input.qty,
        )
        .await?;
        let locations = Locations::load(ctx, company).await?;
        let from = input.from_location_id.or(goods.at);
        let suggestions = suggest(
            ctx,
            company,
            &locations,
            goods.item.id,
            goods.qty,
            from,
            input.warehouse_id,
        )
        .await?;
        Ok(SuggestOutput {
            item_id: goods.item.id,
            item_code: goods.item.code,
            hu_id: goods.hu,
            qty: goods.qty.normalize(),
            suggestions,
        })
    }
}

// ---------------------------------------------------------------- confirm

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmInput {
    /// The company the goods are the company's.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// What was scanned at the location the goods were put: its code.
    location: String,
    /// A handling unit put away whole: its code or id. Everything in it
    /// moves with it.
    hu: Option<String>,
    /// Or loose goods: the item.
    item_id: Option<Uuid>,
    /// What was scanned on the loose goods: the item's code; checked
    /// against item_id when both are given.
    item: Option<String>,
    /// How much of the loose goods.
    qty: Option<Decimal>,
    /// For an item with lots: the lot.
    lot: Option<String>,
    /// Where the loose goods are now.
    from_location_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct ConfirmOutput {
    /// The put away as recorded.
    id: Uuid,
    to_location_id: Uuid,
    to_location_code: String,
    /// What was suggested first, when it was another location.
    suggested_location_id: Option<Uuid>,
    /// Whether the goods went where they were suggested to.
    as_suggested: bool,
    /// The stock document that moved them (none in a preview).
    moved_by: Option<Uuid>,
}

pub struct Confirm;

#[async_trait]
impl Command for Confirm {
    type Input = ConfirmInput;
    type Output = ConfirmOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "putaway.confirm",
            "Put goods away where the location scanned says: a handling unit whole (moved with \
             stock_hu.move, with what is inside it) or loose goods from where they are (a \
             posted stock transfer). Any location of the company may be scanned; what was \
             suggested is kept beside it.",
        )
        .permission(PUT_AWAY)
        .resource("putaway")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ConfirmInput) -> Result<ConfirmOutput> {
        let company = input.company_id;
        ctx.require(PUT_AWAY, company)?;
        let locations = Locations::load(ctx, company).await?;
        let to = locations
            .scanned(&input.location)
            .ok_or_else(|| {
                Error::field(
                    "location",
                    format!("names no location: {}", input.location.trim()),
                )
            })?
            .clone();
        if !to.active {
            return Err(Error::field(
                "location",
                format!("{} is not in use", to.code),
            ));
        }
        // What goes, and from where.
        let (item, hu, qty, lots, from, line) = match &input.hu {
            Some(hu) => {
                let (hu_id, _, _) = ask::hu(ctx, company, hu).await?;
                // A put away of it an earlier request began is finished
                // first; when it went here, it is this one.
                if let Some(done) = resume(ctx, &locations, company, Some(hu_id), None).await?
                    && done.to_location_id == to.id
                {
                    return Ok(done);
                }
                let (hu_id, at, _) = ask::hu(ctx, company, hu).await?;
                let g = goods(ctx, company, None, None, Some(hu_id), None).await?;
                if at == to.id {
                    return Err(Error::field(
                        "location",
                        "the handling unit is there already",
                    ));
                }
                (g.item, Some(hu_id), g.qty, json!([]), at, None)
            }
            None => {
                let item_id = match (input.item_id, &input.item) {
                    (Some(id), _) => id,
                    (None, Some(code)) => {
                        ask::scanned_item(ctx, code)
                            .await?
                            .ok_or_else(|| Error::field("item", "names no item"))?
                            .id
                    }
                    (None, None) => {
                        return Err(Error::validation("give hu, or item_id or item"));
                    }
                };
                let item = ask::item(ctx, item_id).await?;
                if let Some(scanned) = &input.item
                    && !ask::is(scanned, &item.code, item.id)
                {
                    return Err(Error::field(
                        "item",
                        format!(
                            "is not the item: expected {}, scanned {}",
                            item.code,
                            scanned.trim()
                        ),
                    ));
                }
                let qty = input
                    .qty
                    .filter(|q| *q > Decimal::ZERO)
                    .ok_or_else(|| Error::field("qty", "must be above zero"))?;
                let from = input
                    .from_location_id
                    .ok_or_else(|| Error::field("from_location_id", "is needed for loose goods"))?;
                locations.get(from)?;
                if from == to.id {
                    return Err(Error::field("location", "the goods are there already"));
                }
                if item.tracked && input.lot.is_none() {
                    return Err(Error::field("lot", "is needed for an item with lots"));
                }
                let line = ask::goods(item.id, qty, input.lot.as_deref());
                let lots = line["lots"].clone();
                // The same put away, begun by an earlier request and not
                // recorded, is finished instead of moving the goods again.
                let same = Same {
                    item: item.id,
                    qty,
                    lots: lots.clone(),
                    from,
                    to: to.id,
                };
                if let Some(done) = resume(ctx, &locations, company, None, Some(same)).await? {
                    return Ok(done);
                }
                (item, None, qty, lots, from, Some(line))
            }
        };
        // What was suggested, before the goods move.
        let suggested = suggest(ctx, company, &locations, item.id, qty, Some(from), None)
            .await?
            .first()
            .map(|s| s.location_id);
        let id = new_id();
        let by = ask::person(ctx);
        let planned = match (hu, line) {
            (Some(hu_id), _) => Some((
                "hu_move",
                json!({ "hu_id": hu_id, "to_warehouse_id": to.id }),
            )),
            (None, Some(line)) => Some((
                "transfer",
                ask::transfer_input(from, to.id, vec![line], None),
            )),
            (None, None) => None,
        };
        let trial = ctx.is_trial();
        // Written pending and committed first, on its own connection, with
        // its move: a request that fails after the goods moved leaves both
        // for the next request to finish (see `moves`).
        let insert = sqlx::query(
            "INSERT INTO putaway (id, company_id, item_id, hu_id, qty, lots, from_location_id,
                 to_location_id, suggested_location_id, done_by, status)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'pending')",
        )
        .bind(id)
        .bind(company)
        .bind(item.id)
        .bind(hu)
        .bind(qty)
        .bind(&lots)
        .bind(from)
        .bind(to.id)
        .bind(suggested)
        .bind(by);
        if trial {
            insert.execute(&mut *ctx.conn).await?;
        } else {
            insert.execute(ctx.kernel.pool()).await?;
        }
        let mut moved = None;
        if let Some((kind, input)) = planned
            && let Some(mut mv) =
                moves::begin(ctx, company, Owner::Putaway(id), kind, input, Some(qty)).await?
        {
            moved = match moves::run(ctx, &mut mv, false).await {
                Ok(moved) => moved,
                Err(e) => {
                    // Refused, or failed part way: a refused move is gone,
                    // and a put away without moves is forgotten by the
                    // next try.
                    forget_unmoved(ctx, id).await?;
                    return Err(e);
                }
            };
            moves::finish(ctx, &mv, moved).await?;
        }
        sqlx::query("UPDATE putaway SET status = 'done', moved_by_id = $2 WHERE id = $1")
            .bind(id)
            .bind(moved)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("putaway", id);
        Ok(ConfirmOutput {
            id,
            to_location_id: to.id,
            to_location_code: to.code.clone(),
            suggested_location_id: suggested.filter(|s| *s != to.id),
            as_suggested: suggested.is_none_or(|s| s == to.id),
            moved_by: moved,
        })
    }
}

/// A loose put away as it was asked for, to find the same one pending.
struct Same {
    item: Uuid,
    qty: Decimal,
    lots: Value,
    from: Uuid,
    to: Uuid,
}

/// Delete a pending put away none of whose moves is left pending: nothing
/// of it moved. Committed at once.
async fn forget_unmoved(ctx: &Ctx<'_>, id: Uuid) -> Result<()> {
    sqlx::query(
        "DELETE FROM putaway p WHERE p.id = $1 AND p.status = 'pending'
           AND NOT EXISTS (SELECT 1 FROM warehouse_move m
                           WHERE m.putaway_id = p.id AND m.status = 'pending')",
    )
    .bind(id)
    .execute(ctx.kernel.pool())
    .await?;
    Ok(())
}

/// Finish a put away an earlier request began and did not record: of a
/// handling unit, or the same loose goods. The put away, when there was
/// one.
async fn resume(
    ctx: &mut Ctx<'_>,
    locations: &Locations,
    company: Uuid,
    hu: Option<Uuid>,
    same: Option<Same>,
) -> Result<Option<ConfirmOutput>> {
    if ctx.is_trial() {
        return Ok(None);
    }
    let found: Option<(Uuid, Uuid, Option<Uuid>)> = match (hu, &same) {
        (Some(hu), _) => {
            sqlx::query_as(
                "SELECT id, to_location_id, suggested_location_id FROM putaway
                 WHERE company_id = $1 AND hu_id = $2 AND status = 'pending'
                 ORDER BY created_at LIMIT 1 FOR UPDATE",
            )
            .bind(company)
            .bind(hu)
            .fetch_optional(&mut *ctx.conn)
            .await?
        }
        (None, Some(same)) => {
            sqlx::query_as(
                "SELECT id, to_location_id, suggested_location_id FROM putaway
                 WHERE company_id = $1 AND hu_id IS NULL AND status = 'pending'
                   AND item_id = $2 AND qty = $3 AND lots = $4 AND from_location_id = $5
                   AND to_location_id = $6
                 ORDER BY created_at LIMIT 1 FOR UPDATE",
            )
            .bind(company)
            .bind(same.item)
            .bind(same.qty)
            .bind(&same.lots)
            .bind(same.from)
            .bind(same.to)
            .fetch_optional(&mut *ctx.conn)
            .await?
        }
        (None, None) => None,
    };
    let Some((id, to, suggested)) = found else {
        return Ok(None);
    };
    let pending = moves::pending(ctx, Owner::Putaway(id)).await?;
    if pending.is_empty() {
        // Written, and its move never begun: nothing moved. (Deleted in
        // this transaction: it holds the row.)
        sqlx::query("DELETE FROM putaway WHERE id = $1")
            .bind(id)
            .execute(&mut *ctx.conn)
            .await?;
        return Ok(None);
    }
    let mut moved = None;
    for mut mv in pending {
        let m = moves::run(ctx, &mut mv, true).await?;
        moves::finish(ctx, &mv, m).await?;
        moved = m.or(moved);
    }
    sqlx::query(
        "UPDATE putaway SET status = 'done', moved_by_id = COALESCE($2, moved_by_id)
         WHERE id = $1",
    )
    .bind(id)
    .bind(moved)
    .execute(&mut *ctx.conn)
    .await?;
    ctx.touch("putaway", id);
    Ok(Some(ConfirmOutput {
        id,
        to_location_id: to,
        to_location_code: locations
            .get(to)
            .map(|l| l.code.clone())
            .unwrap_or_default(),
        suggested_location_id: suggested.filter(|s| *s != to),
        as_suggested: suggested.is_none_or(|s| s == to),
        moved_by: moved,
    }))
}
