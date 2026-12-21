//! Releasing orders to be picked (`pick.release`) and handing what was
//! picked over to delivery (`pick_wave.deliver`).
//!
//! A release reads each order (`document.get`), and for every line still
//! to deliver finds what may be picked: inside the line's warehouse (its
//! locations; the warehouse itself only when it has none), in locations
//! that are usable, pickable and not a staging or dock place, lots that
//! are released and not in a held handling unit, not expired
//! (`stock.lot_proposal`), less what other orders hold reserved there
//! (`stock.reservations`) and what open tasks are already sent for. Lots
//! go oldest expiry first, then along the walking route; the wave's tasks
//! are sorted by the route. What cannot be found is reported as short.
//!
//! A picked line waits in a handling unit of its order in the line's
//! warehouse; `pick_wave.deliver` drafts the order's delivery
//! (`sales_order.deliver`) with what was picked, its lots and that
//! handling unit, and posts it when asked. Until every delivery of it
//! posted, the wave is handed over: what it picked still counts as sent
//! for, so that a release does not send for it again.

use std::collections::{BTreeMap, HashMap};

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, NaiveDate, Result, Uuid, async_trait,
    new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::ask::{self, Item, Location, Locations, Stock, dec, uuid};
use crate::task::{self, TaskView};
use crate::{DELIVER, RELEASE};

/// The most orders one wave takes.
const MAX_ORDERS: usize = 100;

/// One line to be picked.
pub(crate) struct Need {
    pub order_id: Uuid,
    pub order_number: String,
    pub line_id: Uuid,
    pub warehouse: Uuid,
    pub qty: Decimal,
}

/// A task to write.
pub(crate) struct Planned {
    pub need_index: usize,
    pub stock: Stock,
    pub qty: Decimal,
}

/// Take `need` from `candidates` (in the order to use them), within what
/// each candidate holds and what each location has free; `used` keeps
/// what earlier lines took, by location and lot.
pub(crate) fn allocate(
    need: Decimal,
    candidates: &[Stock],
    free: &HashMap<Uuid, Decimal>,
    used: &mut HashMap<(Uuid, Option<String>), Decimal>,
    used_at: &mut HashMap<Uuid, Decimal>,
) -> Vec<(Stock, Decimal)> {
    let mut left = need;
    let mut out = vec![];
    for stock in candidates {
        if left <= Decimal::ZERO {
            break;
        }
        let key = (stock.location, stock.lot.clone());
        let in_lot = stock.qty - used.get(&key).copied().unwrap_or_default();
        let in_place = free.get(&stock.location).copied().unwrap_or_default()
            - used_at.get(&stock.location).copied().unwrap_or_default();
        let take = left.min(in_lot).min(in_place);
        if take <= Decimal::ZERO {
            continue;
        }
        *used.entry(key).or_default() += take;
        *used_at.entry(stock.location).or_default() += take;
        left -= take;
        out.push((stock.clone(), take));
    }
    out
}

/// Where a line of a warehouse is picked from: its locations, or the
/// warehouse itself when it has none, leaving out what is not to be
/// picked from.
pub(crate) fn places(locations: &Locations, warehouse: Uuid) -> Vec<&Location> {
    let mut inside = locations.below(warehouse);
    if inside.is_empty() {
        inside = locations.get(warehouse).into_iter().collect();
    }
    inside
        .into_iter()
        .filter(|l| l.active && l.usable && l.pickable && !l.transit && !l.waiting_place())
        .filter(|l| l.kind != "bulk")
        .collect()
}

/// What a set of lines of one item can be picked from, in the order to
/// pick it, and what each location has free for them: less what other
/// orders hold reserved there and what open tasks are already sent for.
/// `except` leaves one location out (a short pick's).
pub(crate) async fn sources(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    item: &Item,
    places: &[&Location],
    orders: &[Uuid],
    except: Option<Uuid>,
) -> Result<(Vec<Stock>, HashMap<Uuid, Decimal>)> {
    let places: Vec<&Location> = places
        .iter()
        .copied()
        .filter(|l| Some(l.id) != except)
        .collect();
    let mut stock = ask::pickable(ctx, company, item, &places).await?;
    // Open tasks are goods sent for and not yet moved.
    let open: Vec<(Uuid, Option<String>, Option<Uuid>, Decimal)> = sqlx::query_as(
        "SELECT from_location_id, lot, order_id, sum(qty - qty_done - qty_short)
         FROM warehouse_task
         WHERE company_id = $1 AND item_id = $2 AND status = 'open'
         GROUP BY from_location_id, lot, order_id",
    )
    .bind(company)
    .bind(item.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut open_lot: HashMap<(Uuid, Option<String>), Decimal> = HashMap::new();
    let mut open_order: HashMap<(Uuid, Option<Uuid>), Decimal> = HashMap::new();
    for (location, lot, order, qty) in &open {
        *open_lot.entry((*location, lot.clone())).or_default() += *qty;
        *open_order.entry((*location, *order)).or_default() += *qty;
    }
    for s in &mut stock {
        s.qty -= open_lot
            .get(&(s.location, s.lot.clone()))
            .copied()
            .unwrap_or_default();
    }
    stock.retain(|s| s.qty > Decimal::ZERO);
    // What each location has free: its stock less, for every other
    // order, the more of what it holds reserved there and what its open
    // tasks take (the same goods, counted once). Open tasks of these
    // orders are already taken off the lots above.
    let mut free: HashMap<Uuid, Decimal> = HashMap::new();
    for s in &stock {
        *free.entry(s.location).or_default() += s.qty;
    }
    let mut reserved: HashMap<(Uuid, Option<Uuid>), Decimal> = HashMap::new();
    for (location, order, qty) in ask::reservations(ctx, company, item.id).await? {
        *reserved.entry((location, order)).or_default() += qty;
    }
    for ((location, order), qty) in reserved {
        if order.is_some_and(|o| orders.contains(&o)) {
            continue;
        }
        let tasks = open_order
            .get(&(location, order))
            .copied()
            .unwrap_or_default();
        // An order the caller may not read is counted as reserved in full.
        let still = if order.is_some() {
            (qty - tasks).max(Decimal::ZERO)
        } else {
            qty
        };
        if let Some(f) = free.get_mut(&location) {
            *f -= still;
        }
    }
    let walk: HashMap<Uuid, (i32, String)> = places
        .iter()
        .map(|l| (l.id, (l.walk_seq.unwrap_or(i32::MAX), l.code.clone())))
        .collect();
    let far = (i32::MAX, String::new());
    stock.sort_by(|a, b| {
        let wa = walk.get(&a.location).unwrap_or(&far);
        let wb = walk.get(&b.location).unwrap_or(&far);
        let ea = a.expiry.unwrap_or(NaiveDate::MAX);
        let eb = b.expiry.unwrap_or(NaiveDate::MAX);
        ea.cmp(&eb)
            .then_with(|| wa.cmp(wb))
            .then_with(|| a.lot.cmp(&b.lot))
    });
    Ok((stock, free))
}

/// Write the tasks of a wave, numbered on from `seq`, sorted along the
/// walking route. Their ids.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_tasks(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    wave: Uuid,
    mut seq: i32,
    locations: &Locations,
    items: &HashMap<Uuid, Item>,
    needs: &[(Need, Uuid)],
    mut planned: Vec<Planned>,
) -> Result<Vec<Uuid>> {
    let walk = |id: Uuid| {
        locations
            .by_id
            .get(&id)
            .map(|l| (l.walk_seq.unwrap_or(i32::MAX), l.code.clone()))
            .unwrap_or((i32::MAX, String::new()))
    };
    planned.sort_by(|a, b| {
        walk(a.stock.location)
            .cmp(&walk(b.stock.location))
            .then_with(|| a.need_index.cmp(&b.need_index))
    });
    let mut ids = vec![];
    for p in planned {
        let (need, item_id) = &needs[p.need_index];
        let item = &items[item_id];
        let from = locations.get(p.stock.location)?;
        let to = locations.get(need.warehouse)?;
        seq += 1;
        let id = new_id();
        sqlx::query(
            "INSERT INTO warehouse_task (id, company_id, kind, wave_id, seq, order_id,
                 order_number, order_line_id, item_id, item_code, lot, expiry_date,
                 from_location_id, from_location_code, to_location_id, to_location_code, qty)
             VALUES ($1, $2, 'pick', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                     $16)",
        )
        .bind(id)
        .bind(company)
        .bind(wave)
        .bind(seq)
        .bind(need.order_id)
        .bind(&need.order_number)
        .bind(need.line_id)
        .bind(item.id)
        .bind(&item.code)
        .bind(&p.stock.lot)
        .bind(p.stock.expiry)
        .bind(from.id)
        .bind(&from.code)
        .bind(to.id)
        .bind(&to.code)
        .bind(p.qty)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("warehouse_task", id);
        ids.push(id);
    }
    Ok(ids)
}

// ---------------------------------------------------------------- release

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseInput {
    /// The company the orders are the company's.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The open sales orders to pick, one (a pick by order) or several (a
    /// wave, walked once).
    order_ids: Vec<Uuid>,
    /// The wave's code; one is made up when omitted.
    code: Option<String>,
}

/// A line that could not be sent for in full.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ShortLine {
    order_id: Uuid,
    order_number: String,
    order_line_id: Uuid,
    item_code: String,
    /// What no location has free to pick, in stock units.
    qty: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub struct WaveView {
    id: Uuid,
    company_id: Uuid,
    code: String,
    status: String,
    /// In walking order.
    tasks: Vec<TaskView>,
    /// What could not be sent for, when released.
    short: Vec<ShortLine>,
}

pub(crate) async fn wave_view(
    ctx: &mut Ctx<'_>,
    wave: Uuid,
    short: Vec<ShortLine>,
) -> Result<WaveView> {
    let (company_id, code, status): (Uuid, String, String) =
        sqlx::query_as("SELECT company_id, code, status FROM pick_wave WHERE id = $1")
            .bind(wave)
            .fetch_one(&mut *ctx.conn)
            .await?;
    let tasks = task::of_wave(ctx, wave).await?;
    Ok(WaveView {
        id: wave,
        company_id,
        code,
        status,
        tasks,
        short,
    })
}

/// A sales order as this module reads it: (number, status, lines).
async fn order(ctx: &Ctx<'_>, company: Uuid, id: Uuid) -> Result<(String, Value)> {
    let doc = ask::query(
        ctx,
        "document.get",
        json!({ "doc_type": "sales_order", "id": id }),
    )
    .await?;
    if ask::uuid(&doc["company_id"]) != Some(company) {
        return Err(Error::field(
            "order_ids",
            format!("order {id} is not the company's"),
        ));
    }
    if doc["status"] != "open" {
        return Err(Error::field(
            "order_ids",
            format!(
                "order {} is {}: only an open order is picked",
                doc["number"].as_str().unwrap_or_default(),
                doc["status"].as_str().unwrap_or_default()
            ),
        ));
    }
    Ok((doc["number"].as_str().unwrap_or_default().to_owned(), doc))
}

/// The statuses of the deliveries of waves handed over (with any of these
/// orders, or all when `orders` is empty), as the ledger has them now; a
/// wave whose deliveries are all posted (or gone) is delivered. A delivery
/// the caller cannot read is left as it was.
async fn refresh_handed_over(ctx: &mut Ctx<'_>, company: Uuid, orders: &[Uuid]) -> Result<()> {
    let ids: Vec<String> = orders.iter().map(Uuid::to_string).collect();
    let waves: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT id, deliveries FROM pick_wave
         WHERE company_id = $1 AND status = 'handed_over' AND order_ids ?| $2
         ORDER BY id FOR UPDATE",
    )
    .bind(company)
    .bind(&ids)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for (wave, deliveries) in waves {
        refresh_wave(ctx, wave, deliveries).await?;
    }
    Ok(())
}

/// Read again the deliveries of a wave handed over that are drafts; when
/// none is a draft any more, the wave is delivered. Its status now.
async fn refresh_wave(ctx: &mut Ctx<'_>, wave: Uuid, deliveries: Value) -> Result<String> {
    let mut list: Vec<Delivered> = serde_json::from_value(deliveries).unwrap_or_default();
    let mut changed = false;
    for d in &mut list {
        let (Some(id), Some("draft")) = (d.delivery_id, d.status.as_deref()) else {
            continue;
        };
        if let Ok(doc) = ask::query(
            ctx,
            "document.get",
            json!({ "doc_type": "sales_delivery", "id": id }),
        )
        .await
            && let Some(status) = doc["status"].as_str()
            && status != "draft"
        {
            d.status = Some(status.to_owned());
            changed = true;
        }
    }
    let drafts = list.iter().any(|d| d.status.as_deref() == Some("draft"));
    if !changed && drafts {
        return Ok("handed_over".into());
    }
    let status = if drafts { "handed_over" } else { "delivered" };
    sqlx::query(
        "UPDATE pick_wave SET deliveries = $2, status = $3,
             delivered_at = CASE WHEN $3 = 'delivered' THEN now() ELSE delivered_at END
         WHERE id = $1",
    )
    .bind(wave)
    .bind(json!(list))
    .bind(status)
    .execute(&mut *ctx.conn)
    .await?;
    ctx.touch("pick_wave", wave);
    Ok(status.into())
}

pub struct Release;

#[async_trait]
impl Command for Release {
    type Input = ReleaseInput;
    type Output = WaveView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "pick.release",
            "Release open sales orders to be picked, one order or several in one wave walked \
             once. For every line still to deliver, tasks name the location, the item, the lot \
             and the quantity: from the locations inside the line's warehouse that are usable \
             and pickable (never staging or dock places, or bulk reserve), lots released, not \
             expired and not in a held handling unit, oldest expiry first, less what other \
             orders hold reserved and what open tasks are already sent for. The tasks are \
             sorted along the walking route. What no location has is listed as short. A line \
             with open tasks is sent for only for the rest.",
        )
        .permission(RELEASE)
        .resource("pick_wave")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReleaseInput) -> Result<WaveView> {
        let company = input.company_id;
        ctx.require(RELEASE, company)?;
        let mut orders = input.order_ids.clone();
        orders.sort();
        orders.dedup();
        if orders.is_empty() || orders.len() > MAX_ORDERS {
            return Err(Error::field(
                "order_ids",
                format!("names 1 to {MAX_ORDERS} orders"),
            ));
        }
        // One allocation of the company's stock at a time: what is free is
        // read, shared out and written as tasks before another starts.
        ask::allocating(ctx, company).await?;
        refresh_handed_over(ctx, company, &orders).await?;
        let locations = Locations::load(ctx, company).await?;
        let mut needs: Vec<(Need, Uuid)> = vec![];
        for &id in &orders {
            let (number, doc) = order(ctx, company, id).await?;
            for line in doc["body"]["lines"].as_array().into_iter().flatten() {
                let (Some(line_id), Some(item), Some(warehouse)) = (
                    uuid(&line["id"]),
                    uuid(&line["item_id"]),
                    uuid(&line["warehouse_id"]),
                ) else {
                    continue;
                };
                let factor = match dec(&line["factor"]) {
                    f if f > Decimal::ZERO => f,
                    _ => Decimal::ONE,
                };
                let open = (dec(&line["qty"]) - dec(&line["qty_delivered"])) * factor;
                // What earlier waves sent for and not yet delivered: open
                // and picked waves, and waves handed over whose delivery
                // for the order is still a draft. (A posted delivery is in
                // qty_delivered; a deleted one delivered nothing.)
                let sent: Decimal = sqlx::query_scalar(
                    "SELECT COALESCE(sum(CASE t.status WHEN 'open' THEN t.qty - t.qty_short
                                                       ELSE t.qty_done END), 0)
                     FROM warehouse_task t JOIN pick_wave w ON w.id = t.wave_id
                     WHERE t.order_line_id = $1 AND t.kind = 'pick'
                       AND (w.status IN ('open', 'picked')
                            OR (w.status = 'handed_over' AND EXISTS (
                                SELECT 1 FROM jsonb_array_elements(w.deliveries) d
                                WHERE d->>'order_id' = t.order_id::text
                                  AND d->>'status' = 'draft')))",
                )
                .bind(line_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
                let qty = open - sent;
                if qty > Decimal::ZERO {
                    locations.get(warehouse).map_err(|_| {
                        Error::field(
                            "order_ids",
                            format!("order {number}: its warehouse cannot be read"),
                        )
                    })?;
                    needs.push((
                        Need {
                            order_id: id,
                            order_number: number.clone(),
                            line_id,
                            warehouse,
                            qty,
                        },
                        item,
                    ));
                }
            }
        }
        if needs.is_empty() {
            return Err(Error::validation(
                "nothing on these orders is left to pick: every line is delivered or sent for",
            ));
        }
        let mut items: HashMap<Uuid, Item> = HashMap::new();
        for (_, item) in &needs {
            if !items.contains_key(item) {
                items.insert(*item, ask::item(ctx, *item).await?);
            }
        }
        // Per item, the sources once, shared out among the lines.
        let mut by_item: BTreeMap<Uuid, Vec<usize>> = BTreeMap::new();
        for (index, (_, item)) in needs.iter().enumerate() {
            by_item.entry(*item).or_default().push(index);
        }
        let mut planned = vec![];
        let mut short = vec![];
        for (item_id, lines) in by_item {
            let item = &items[&item_id];
            let mut used = HashMap::new();
            let mut used_at = HashMap::new();
            // Lines of one warehouse share the same places.
            let mut cache: HashMap<Uuid, (Vec<Stock>, HashMap<Uuid, Decimal>)> = HashMap::new();
            for index in lines {
                let need = &needs[index].0;
                if let std::collections::hash_map::Entry::Vacant(slot) = cache.entry(need.warehouse)
                {
                    let here = places(&locations, need.warehouse);
                    slot.insert(sources(ctx, company, item, &here, &orders, None).await?);
                }
                let (stock, free) = &cache[&need.warehouse];
                let taken = allocate(need.qty, stock, free, &mut used, &mut used_at);
                let got: Decimal = taken.iter().map(|(_, q)| *q).sum();
                if got < need.qty {
                    short.push(ShortLine {
                        order_id: need.order_id,
                        order_number: need.order_number.clone(),
                        order_line_id: need.line_id,
                        item_code: item.code.clone(),
                        qty: (need.qty - got).normalize(),
                    });
                }
                planned.extend(taken.into_iter().map(|(stock, qty)| Planned {
                    need_index: index,
                    stock,
                    qty,
                }));
            }
        }
        if planned.is_empty() {
            let what: Vec<String> = short
                .iter()
                .map(|s| format!("{} {} of {}", s.order_number, s.qty, s.item_code))
                .collect();
            return Err(Error::state(format!(
                "nothing on these orders can be picked now; missing: {}",
                what.join(", ")
            )));
        }
        let wave = new_id();
        let code = match input.code.as_deref().map(str::trim) {
            Some(code) if !code.is_empty() => code.to_owned(),
            _ => {
                let n: i64 =
                    sqlx::query_scalar("SELECT count(*) + 1 FROM pick_wave WHERE company_id = $1")
                        .bind(company)
                        .fetch_one(&mut *ctx.conn)
                        .await?;
                format!("WAVE-{n:05}")
            }
        };
        let inserted = sqlx::query(
            "INSERT INTO pick_wave (id, company_id, code, order_ids, created_by)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (company_id, code) DO NOTHING",
        )
        .bind(wave)
        .bind(company)
        .bind(&code)
        .bind(json!(orders))
        .bind(ask::person(ctx))
        .execute(&mut *ctx.conn)
        .await?;
        if inserted.rows_affected() == 0 {
            return Err(
                Error::duplicate(format!("a wave {code} exists already")).with_field("code")
            );
        }
        ctx.touch("pick_wave", wave);
        write_tasks(ctx, company, wave, 0, &locations, &items, &needs, planned).await?;
        wave_view(ctx, wave, short).await
    }
}

// ---------------------------------------------------------------- deliver

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeliverInput {
    /// The pick wave.
    id: Uuid,
    /// Post the deliveries too (sales_delivery.post). Drafts are left for
    /// a person to check when false, the default.
    #[serde(default)]
    post: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Delivered {
    order_id: Uuid,
    order_number: String,
    delivery_id: Option<Uuid>,
    delivery_number: Option<String>,
    status: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct DeliverOutput {
    wave_id: Uuid,
    status: String,
    deliveries: Vec<Delivered>,
}

pub struct Deliver;

#[async_trait]
impl Command for Deliver {
    type Input = DeliverInput;
    type Output = DeliverOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "pick_wave.deliver",
            "Hand a picked wave over to delivery: for each of its orders, a delivery is drafted \
             (sales_order.deliver) with what was picked of each line, its lots and the handling \
             unit it waits in, and posted with post true. Lines nothing was picked of are left \
             out. Every task of the wave must be closed. The wave is delivered when every \
             delivery posted; until then it is handed_over, what was picked still counts as \
             sent for, and pick_wave.deliver with post true posts the drafts left.",
        )
        .permission(DELIVER)
        .resource("pick_wave")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DeliverInput) -> Result<DeliverOutput> {
        let row: Option<(Uuid, String)> =
            sqlx::query_as("SELECT company_id, status FROM pick_wave WHERE id = $1 FOR UPDATE")
                .bind(input.id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((company, status)) = row.filter(|(c, _)| ctx.actor.can(DELIVER, *c)) else {
            return Err(Error::not_found("pick wave"));
        };
        if status == "handed_over" {
            return post_drafts(ctx, input.id, input.post).await;
        }
        if status != "picked" {
            return Err(Error::state(format!(
                "the wave is {status}: only a picked wave is delivered (every task closed)"
            )));
        }
        // What was picked, per order, line, lot and handling unit.
        let picked: Vec<(Uuid, String, Uuid, Option<String>, Decimal, Option<Uuid>)> =
            sqlx::query_as(
                "SELECT t.order_id, t.order_number, t.order_line_id, t.lot, sum(t.qty_done),
                        s.hu_id
                 FROM warehouse_task t
                 LEFT JOIN pick_stage s ON s.wave_id = t.wave_id AND s.order_id = t.order_id
                                       AND s.location_id = t.to_location_id
                 WHERE t.wave_id = $1 AND t.kind = 'pick' AND t.qty_done > 0
                 GROUP BY t.order_id, t.order_number, t.order_line_id, t.lot, s.hu_id
                 ORDER BY t.order_number, t.order_line_id, t.lot",
            )
            .bind(input.id)
            .fetch_all(&mut *ctx.conn)
            .await?;
        let mut orders: BTreeMap<(String, Uuid), Vec<_>> = BTreeMap::new();
        for row in picked {
            orders.entry((row.1.clone(), row.0)).or_default().push(row);
        }
        let mut deliveries = vec![];
        for ((number, order_id), rows) in orders {
            let key = format!("warehouse:wave:{}:{order_id}", input.id);
            let (_, doc) = order(ctx, company, order_id).await?;
            let factors: HashMap<Uuid, Decimal> = doc["body"]["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| {
                    let f = dec(&l["factor"]);
                    Some((
                        uuid(&l["id"])?,
                        if f > Decimal::ZERO { f } else { Decimal::ONE },
                    ))
                })
                .collect();
            let Some(draft) = ask::act(
                ctx,
                "sales_order.deliver",
                json!({ "id": order_id }),
                format!("{key}:draft"),
            )
            .await?
            else {
                deliveries.push(Delivered {
                    order_id,
                    order_number: number,
                    delivery_id: None,
                    delivery_number: None,
                    status: None,
                });
                continue;
            };
            let delivery = uuid(&draft["id"]).ok_or_else(|| Error::internal("no delivery id"))?;
            let mut body = draft["body"].clone();
            let lines: Vec<Value> = body["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|line| {
                    let line_id = uuid(&line["order_line_id"])?;
                    let mine: Vec<_> = rows.iter().filter(|r| r.2 == line_id).collect();
                    if mine.is_empty() {
                        return None;
                    }
                    let factor = factors.get(&line_id).copied().unwrap_or(Decimal::ONE);
                    let total: Decimal = mine.iter().map(|r| r.4).sum();
                    let lots: Vec<Value> = mine
                        .iter()
                        .filter_map(|r| {
                            Some(json!({ "lot": r.3.clone()?,
                                         "qty": r.4.normalize().to_string() }))
                        })
                        .collect();
                    let mut line = line.clone();
                    line["qty"] = json!((total / factor).normalize().to_string());
                    line["lots"] = json!(lots);
                    line["hu_id"] = json!(mine[0].5);
                    Some(line)
                })
                .collect();
            body["lines"] = json!(lines);
            let updated = ask::act(
                ctx,
                "document.update",
                json!({ "doc_type": "sales_delivery", "id": delivery,
                        "version": draft["version"], "body": body }),
                format!("{key}:lines"),
            )
            .await?
            .unwrap_or_default();
            let mut status = updated["status"].as_str().map(str::to_owned);
            if input.post {
                let posted = ask::act(
                    ctx,
                    "sales_delivery.post",
                    json!({ "id": delivery }),
                    format!("{key}:post"),
                )
                .await?
                .unwrap_or_default();
                status = posted["status"].as_str().map(str::to_owned);
            }
            deliveries.push(Delivered {
                order_id,
                order_number: number,
                delivery_id: Some(delivery),
                delivery_number: updated["number"].as_str().map(str::to_owned),
                status,
            });
        }
        // Delivered only when every delivery posted: until then what was
        // picked still counts as sent for, so a release does not send for
        // it again.
        let status = if deliveries
            .iter()
            .all(|d| d.status.as_deref() == Some("posted"))
        {
            "delivered"
        } else {
            "handed_over"
        };
        sqlx::query(
            "UPDATE pick_wave SET status = $3, deliveries = $2,
                 delivered_at = CASE WHEN $3 = 'delivered' THEN now() END
             WHERE id = $1",
        )
        .bind(input.id)
        .bind(json!(deliveries))
        .bind(status)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("pick_wave", input.id);
        Ok(DeliverOutput {
            wave_id: input.id,
            status: status.into(),
            deliveries,
        })
    }
}

/// A wave handed over: its draft deliveries posted when asked, and their
/// statuses read again.
async fn post_drafts(ctx: &mut Ctx<'_>, wave: Uuid, post: bool) -> Result<DeliverOutput> {
    let deliveries: Value = sqlx::query_scalar("SELECT deliveries FROM pick_wave WHERE id = $1")
        .bind(wave)
        .fetch_one(&mut *ctx.conn)
        .await?;
    // What posted since it was handed over is not posted again.
    let status = refresh_wave(ctx, wave, deliveries).await?;
    if post && status == "handed_over" {
        let deliveries: Value =
            sqlx::query_scalar("SELECT deliveries FROM pick_wave WHERE id = $1")
                .bind(wave)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let list: Vec<Delivered> = serde_json::from_value(deliveries).unwrap_or_default();
        for d in &list {
            if let (Some(id), Some("draft")) = (d.delivery_id, d.status.as_deref()) {
                ask::act(
                    ctx,
                    "sales_delivery.post",
                    json!({ "id": id }),
                    format!("warehouse:wave:{wave}:{}:post", d.order_id),
                )
                .await?;
            }
        }
    }
    let deliveries: Value = sqlx::query_scalar("SELECT deliveries FROM pick_wave WHERE id = $1")
        .bind(wave)
        .fetch_one(&mut *ctx.conn)
        .await?;
    let status = refresh_wave(ctx, wave, deliveries.clone()).await?;
    let deliveries: Value = sqlx::query_scalar("SELECT deliveries FROM pick_wave WHERE id = $1")
        .bind(wave)
        .fetch_one(&mut *ctx.conn)
        .await?;
    Ok(DeliverOutput {
        wave_id: wave,
        status,
        deliveries: serde_json::from_value(deliveries).unwrap_or_default(),
    })
}
