//! What this module learns from and asks of other modules: through their
//! published commands, by name, as the caller, never their tables.
//!
//! A command run from here runs in a transaction of its own, as the
//! caller, and commits before this module's command does. Its
//! idempotency key is kept per caller (the user and the person acting at
//! the device) with a hash of the input, so the key alone protects only a
//! retry by the same person with the same input; a retry by someone
//! else, or with another date or quantity, would run it again. So a stock
//! movement is first written as a pending move and committed (see
//! `moves`), and whoever retries finishes that move. A preview or a trial
//! run moves nothing: it says what would be done.

use std::collections::{BTreeMap, HashMap};

use erpcraft_kernel::command::{Options, Outcome, execute, execute_with};
use erpcraft_kernel::{Ctx, Decimal, Error, NaiveDate, Result, Utc, Uuid};
use serde_json::{Value, json};

/// Run a query of another module as the caller.
pub(crate) async fn query(ctx: &Ctx<'_>, command: &str, input: Value) -> Result<Value> {
    execute(
        ctx.kernel,
        ctx.actor,
        command,
        input,
        Options {
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
}

/// Run a command that changes something, as the caller, under `key`.
/// `None` in a preview: nothing is run.
pub(crate) async fn act(
    ctx: &Ctx<'_>,
    command: &str,
    input: Value,
    key: String,
) -> Result<Option<Value>> {
    Ok(act_with(ctx, command, input, key).await?.map(|o| o.output))
}

/// [`act`], saying whether the run was a replay of an earlier one with the
/// same key.
pub(crate) async fn act_with(
    ctx: &Ctx<'_>,
    command: &str,
    input: Value,
    key: String,
) -> Result<Option<Outcome>> {
    // Its own transaction commits whatever becomes of this run's.
    if ctx.is_trial() {
        return Ok(None);
    }
    if !ctx.kernel.registry().has_command(command) {
        return Err(Error::state(format!(
            "this needs the command {command}, and no module that has it is installed"
        )));
    }
    execute_with(
        ctx.kernel,
        ctx.actor,
        command,
        input,
        Options {
            idempotency_key: Some(key),
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
    .map(Some)
}

/// Make the stock allocations of a company one at a time: what is free is
/// read, shared out and written as tasks while no other release,
/// replenishment run or kanban scan of the company does the same. Held to
/// the end of the command's transaction.
pub(crate) async fn allocating(ctx: &mut Ctx<'_>, company: Uuid) -> Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtext('erpcraft.warehouse.allocate'), hashtext($1::text))",
    )
    .bind(company)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

pub(crate) fn today() -> NaiveDate {
    Utc::now().date_naive()
}

/// A decimal from JSON, where it is a string or a number.
pub(crate) fn dec(value: &Value) -> Decimal {
    match value {
        Value::String(s) => s.parse().unwrap_or_default(),
        Value::Number(n) => n.to_string().parse().unwrap_or_default(),
        _ => Decimal::ZERO,
    }
}

pub(crate) fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

/// Every record of an entity in a company that the caller may read.
async fn all(ctx: &Ctx<'_>, entity: &str, company: Uuid) -> Result<Vec<Value>> {
    let mut rows = vec![];
    loop {
        let page = query(
            ctx,
            "entity.list",
            json!({ "entity": entity, "filters": { "company_id": company.to_string() },
                    "limit": 500, "offset": rows.len() }),
        )
        .await?;
        let items = page["items"].as_array().cloned().unwrap_or_default();
        let n = items.len();
        rows.extend(items);
        if n < 500 {
            return Ok(rows);
        }
    }
}

// -------------------------------------------------------------- locations

/// A stock location (the stock ledger's warehouse, or a bin inside one)
/// with this module's details.
#[derive(Debug, Clone)]
pub(crate) struct Location {
    pub id: Uuid,
    pub code: String,
    pub parent_id: Option<Uuid>,
    pub usable: bool,
    pub pickable: bool,
    pub active: bool,
    pub transit: bool,
    pub kind: String,
    pub capacity: Option<Decimal>,
    pub walk_seq: Option<i32>,
}

impl Location {
    /// Never proposed for picking or put away: goods only wait there.
    pub fn waiting_place(&self) -> bool {
        self.kind == "staging" || self.kind == "dock"
    }

    /// Its place on the walking route.
    pub fn walk(&self) -> (i32, &str) {
        (self.walk_seq.unwrap_or(i32::MAX), &self.code)
    }
}

/// The company's locations, as the caller may read them.
pub(crate) struct Locations {
    pub by_id: HashMap<Uuid, Location>,
}

impl Locations {
    pub async fn load(ctx: &mut Ctx<'_>, company: Uuid) -> Result<Locations> {
        let rows = all(ctx, "warehouse", company).await?;
        let details: Vec<(Uuid, String, Option<Decimal>, Option<i32>)> = sqlx::query_as(
            "SELECT location_id, kind, capacity, walk_seq FROM location_detail
             WHERE company_id = $1",
        )
        .bind(company)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let details: HashMap<Uuid, (String, Option<Decimal>, Option<i32>)> = details
            .into_iter()
            .map(|(id, kind, cap, walk)| (id, (kind, cap, walk)))
            .collect();
        let flag = |row: &Value, field: &str| row[field].as_bool().unwrap_or(true);
        let by_id = rows
            .iter()
            .filter_map(|row| {
                let id = uuid(&row["id"])?;
                let (kind, capacity, walk_seq) = details
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| ("storage".into(), None, None));
                Some((
                    id,
                    Location {
                        id,
                        code: row["code"].as_str().unwrap_or_default().to_owned(),
                        parent_id: uuid(&row["parent_id"]),
                        usable: flag(row, "usable"),
                        pickable: flag(row, "pickable"),
                        active: flag(row, "active"),
                        transit: row["transit"].as_bool().unwrap_or(false),
                        kind,
                        capacity,
                        walk_seq,
                    },
                ))
            })
            .collect();
        Ok(Locations { by_id })
    }

    pub fn get(&self, id: Uuid) -> Result<&Location> {
        self.by_id
            .get(&id)
            .ok_or_else(|| Error::not_found("location"))
    }

    fn children(&self, id: Uuid) -> impl Iterator<Item = &Location> {
        self.by_id.values().filter(move |l| l.parent_id == Some(id))
    }

    /// The locations inside `id`, at any depth, without it.
    pub fn below(&self, id: Uuid) -> Vec<&Location> {
        let mut out = vec![];
        let mut todo = vec![id];
        while let Some(at) = todo.pop() {
            for child in self.children(at) {
                if child.id != id && !out.iter().any(|l: &&Location| l.id == child.id) {
                    out.push(child);
                    todo.push(child.id);
                }
            }
        }
        out
    }

    /// Whether a location has locations inside it.
    pub fn has_children(&self, id: Uuid) -> bool {
        self.children(id).next().is_some()
    }

    /// The outermost location `id` is in, itself if none.
    pub fn root(&self, id: Uuid) -> Uuid {
        let mut at = id;
        let mut steps = 0;
        while let Some(parent) = self.by_id.get(&at).and_then(|l| l.parent_id) {
            at = parent;
            steps += 1;
            if steps > 64 {
                break;
            }
        }
        at
    }

    /// The location a scanned text names: its code (any case) or its id.
    pub fn scanned(&self, text: &str) -> Option<&Location> {
        let text = text.trim();
        let id: Option<Uuid> = text.parse().ok();
        self.by_id
            .values()
            .find(|l| Some(l.id) == id || l.code.eq_ignore_ascii_case(text))
    }
}

// ------------------------------------------------------------------ items

/// An item as a task names it.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub id: Uuid,
    pub code: String,
    /// Whether every movement names lots or serial numbers.
    pub tracked: bool,
}

pub(crate) async fn item(ctx: &Ctx<'_>, id: Uuid) -> Result<Item> {
    let row = query(ctx, "entity.get", json!({ "entity": "item", "id": id })).await?;
    Ok(Item {
        id,
        code: row["code"].as_str().unwrap_or_default().to_owned(),
        tracked: matches!(row["tracking"].as_str(), Some("lot" | "serial")),
    })
}

/// The item a scanned text names: its code, or its id.
pub(crate) async fn scanned_item(ctx: &Ctx<'_>, text: &str) -> Result<Option<Item>> {
    let text = text.trim();
    if let Ok(id) = text.parse::<Uuid>() {
        return item(ctx, id).await.map(Some).or(Ok(None));
    }
    let page = query(
        ctx,
        "entity.list",
        json!({ "entity": "item", "filters": { "code": text }, "limit": 2 }),
    )
    .await?;
    match page["items"].as_array().map(Vec::as_slice) {
        Some([row]) => match uuid(&row["id"]) {
            Some(id) => item(ctx, id).await.map(Some),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

// ------------------------------------------------------------ what is free

/// Goods that may be taken from a location: of one lot, or loose for an
/// item without lots.
#[derive(Debug, Clone)]
pub(crate) struct Stock {
    pub location: Uuid,
    pub lot: Option<String>,
    pub expiry: Option<NaiveDate>,
    pub qty: Decimal,
}

/// Quantity and what of it is blocked, per location, of one item.
pub(crate) async fn on_hand(
    ctx: &Ctx<'_>,
    company: Uuid,
    item: Option<Uuid>,
) -> Result<Vec<(Uuid, Uuid, Decimal, Decimal)>> {
    let mut input = json!({ "company_id": company });
    if let Some(item) = item {
        input["item_id"] = json!(item);
    }
    let answer = query(ctx, "stock.on_hand", input).await?;
    Ok(answer["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            Some((
                uuid(&r["item_id"])?,
                uuid(&r["warehouse_id"])?,
                dec(&r["qty"]),
                dec(&r["blocked"]),
            ))
        })
        .collect())
}

/// What of an item may be picked in these locations: lots that are
/// released, not in a held handling unit, in usable and pickable
/// locations (as `stock.lot_proposal` gives them), or loose goods less what
/// is blocked.
pub(crate) async fn pickable(
    ctx: &Ctx<'_>,
    company: Uuid,
    item: &Item,
    places: &[&Location],
) -> Result<Vec<Stock>> {
    let wanted: Vec<Uuid> = places.iter().map(|l| l.id).collect();
    let mut out = vec![];
    if !item.tracked {
        for (_, location, qty, blocked) in on_hand(ctx, company, Some(item.id)).await? {
            let free = qty - blocked;
            if wanted.contains(&location) && free > Decimal::ZERO {
                out.push(Stock {
                    location,
                    lot: None,
                    expiry: None,
                    qty: free,
                });
            }
        }
        return Ok(out);
    }
    let lots = query(
        ctx,
        "stock.lots",
        json!({ "company_id": company, "item_id": item.id }),
    )
    .await?;
    let mut expiry: HashMap<String, Option<NaiveDate>> = HashMap::new();
    let mut held_at: BTreeMap<Uuid, Decimal> = BTreeMap::new();
    for row in lots["rows"].as_array().into_iter().flatten() {
        let Some(location) = uuid(&row["warehouse_id"]) else {
            continue;
        };
        let code = row["lot"].as_str().unwrap_or_default().to_owned();
        expiry.insert(
            code,
            row["expiry_date"].as_str().and_then(|d| d.parse().ok()),
        );
        if wanted.contains(&location) {
            *held_at.entry(location).or_default() += dec(&row["qty"]);
        }
    }
    for (location, total) in held_at {
        if total <= Decimal::ZERO {
            continue;
        }
        let proposal = query(
            ctx,
            "stock.lot_proposal",
            json!({ "company_id": company, "item_id": item.id, "warehouse_id": location,
                    "qty": total.to_string(), "not_expired_on": today() }),
        )
        .await?;
        for lot in proposal["lots"].as_array().into_iter().flatten() {
            let code = lot["lot"].as_str().unwrap_or_default().to_owned();
            out.push(Stock {
                location,
                expiry: expiry.get(&code).copied().flatten(),
                lot: Some(code),
                qty: dec(&lot["qty"]),
            });
        }
    }
    Ok(out)
}

/// What of an item may be moved out of one location that is not picked
/// from (bulk reserve): released lots, first expiring first, up to what
/// is not blocked there; or loose goods less what is blocked.
pub(crate) async fn movable(
    ctx: &Ctx<'_>,
    company: Uuid,
    item: &Item,
    location: Uuid,
) -> Result<Vec<Stock>> {
    let free: Decimal = on_hand(ctx, company, Some(item.id))
        .await?
        .into_iter()
        .filter(|r| r.1 == location)
        .map(|(_, _, qty, blocked)| qty - blocked)
        .sum();
    if free <= Decimal::ZERO {
        return Ok(vec![]);
    }
    if !item.tracked {
        return Ok(vec![Stock {
            location,
            lot: None,
            expiry: None,
            qty: free,
        }]);
    }
    let lots = query(
        ctx,
        "stock.lots",
        json!({ "company_id": company, "item_id": item.id, "warehouse_id": location }),
    )
    .await?;
    let mut left = free;
    let mut out = vec![];
    // Listed first expiring first.
    for row in lots["rows"].as_array().into_iter().flatten() {
        if row["status"] != "released" || left <= Decimal::ZERO {
            continue;
        }
        let expiry: Option<NaiveDate> = row["expiry_date"].as_str().and_then(|d| d.parse().ok());
        if expiry.is_some_and(|e| e < today()) {
            continue;
        }
        let qty = dec(&row["qty"]).min(left);
        left -= qty;
        out.push(Stock {
            location,
            lot: row["lot"].as_str().map(str::to_owned),
            expiry,
            qty,
        });
    }
    Ok(out)
}

/// Refuse to take `qty` of an item (of a lot) from a location when it may
/// not be taken now: the lot is not released or has expired, or less than
/// that is free there (held lots and handling units, a location not
/// usable). Tasks are made from what was free when they were made; this
/// is checked again when the goods are taken.
pub(crate) async fn check_takeable(
    ctx: &Ctx<'_>,
    company: Uuid,
    item: Uuid,
    lot: Option<&str>,
    location: Uuid,
    location_code: &str,
    qty: Decimal,
) -> Result<()> {
    let short = |why: String| {
        Error::state(format!(
            "{why}: it may not be taken now; record what is not taken with pick.short"
        ))
    };
    if let Some(lot) = lot {
        let lots = query(
            ctx,
            "stock.lots",
            json!({ "company_id": company, "item_id": item, "warehouse_id": location }),
        )
        .await?;
        let row = lots["rows"].as_array().into_iter().flatten().find(|r| {
            r["lot"]
                .as_str()
                .is_some_and(|l| l.eq_ignore_ascii_case(lot))
        });
        let Some(row) = row else {
            return Err(short(format!("lot {lot} is not at {location_code}")));
        };
        if row["status"] != "released" {
            return Err(short(format!(
                "lot {lot} is {}",
                row["status"].as_str().unwrap_or_default()
            )));
        }
        let expiry: Option<NaiveDate> = row["expiry_date"].as_str().and_then(|d| d.parse().ok());
        if expiry.is_some_and(|e| e < today()) {
            return Err(short(format!("lot {lot} has expired")));
        }
    }
    let free: Decimal = on_hand(ctx, company, Some(item))
        .await?
        .into_iter()
        .filter(|r| r.1 == location)
        .map(|(_, _, qty, blocked)| qty - blocked)
        .sum();
    if free < qty {
        return Err(short(format!(
            "only {} of it is free at {location_code} (the rest is held or not there)",
            free.max(Decimal::ZERO).normalize()
        )));
    }
    Ok(())
}

/// What of an item each order (by id; `None` for one the caller may not
/// read) holds reserved in each location.
pub(crate) async fn reservations(
    ctx: &Ctx<'_>,
    company: Uuid,
    item: Uuid,
) -> Result<Vec<(Uuid, Option<Uuid>, Decimal)>> {
    let mut out = vec![];
    loop {
        let page = query(
            ctx,
            "stock.reservations",
            json!({ "company_id": company, "item_id": item, "limit": 500,
                    "offset": out.len() }),
        )
        .await?;
        let rows = page["rows"].as_array().cloned().unwrap_or_default();
        let n = rows.len();
        out.extend(rows.iter().filter_map(|r| {
            Some((
                uuid(&r["warehouse_id"])?,
                uuid(&r["document_id"]),
                dec(&r["qty"]),
            ))
        }));
        if n < 500 {
            return Ok(out);
        }
    }
}

// --------------------------------------------------------------- movements

/// A line of goods as stock documents take them.
pub(crate) fn goods(item: Uuid, qty: Decimal, lot: Option<&str>) -> Value {
    let lots: Vec<Value> = lot
        .map(|lot| json!({ "lot": lot, "qty": qty.normalize().to_string() }))
        .into_iter()
        .collect();
    json!({ "item_id": item, "qty": qty.normalize().to_string(), "lots": lots })
}

/// What a stock transfer of these goods from one location to another
/// takes, into a handling unit there when given: dated today, fixed in
/// the move that runs it.
pub(crate) fn transfer_input(
    from: Uuid,
    to: Uuid,
    mut lines: Vec<Value>,
    to_hu: Option<Uuid>,
) -> Value {
    if let Some(hu) = to_hu {
        for line in &mut lines {
            line["to_hu_id"] = json!(hu);
        }
    }
    json!({ "doc_date": today(),
            "body": { "from_warehouse_id": from, "to_warehouse_id": to, "lines": lines } })
}

/// Start a stock count of one item in one location. Its id.
pub(crate) async fn count(
    ctx: &Ctx<'_>,
    company: Uuid,
    location: Uuid,
    item: Uuid,
    key: &str,
) -> Result<Option<Uuid>> {
    let Some(draft) = act(
        ctx,
        "document.create",
        json!({ "doc_type": "stock_count", "company_id": company, "doc_date": today(),
                "body": { "warehouse_id": location, "item_ids": [item] } }),
        format!("{key}:draft"),
    )
    .await?
    else {
        return Ok(None);
    };
    let id = uuid(&draft["id"]).ok_or_else(|| Error::internal("a count without an id"))?;
    act(
        ctx,
        "stock_count.start",
        json!({ "id": id }),
        format!("{key}:start"),
    )
    .await?;
    Ok(Some(id))
}

/// A handling unit named by a scanned code or its id: (id, location).
pub(crate) async fn hu(ctx: &Ctx<'_>, company: Uuid, text: &str) -> Result<(Uuid, Uuid, Value)> {
    let text = text.trim();
    let input = match text.parse::<Uuid>() {
        Ok(id) => json!({ "company_id": company, "hu_id": id }),
        Err(_) => json!({ "company_id": company, "code": text }),
    };
    let found = query(ctx, "stock_hu.lookup", input).await?;
    let id = uuid(&found["hu"]["id"]).ok_or_else(|| Error::not_found("handling unit"))?;
    let at = uuid(&found["hu"]["warehouse_id"]).ok_or_else(|| Error::not_found("handling unit"))?;
    Ok((id, at, found))
}

/// Whether a scanned text is this code or this id.
pub(crate) fn is(text: &str, code: &str, id: Uuid) -> bool {
    let text = text.trim();
    text.eq_ignore_ascii_case(code.trim()) || text.parse::<Uuid>().ok() == Some(id)
}

/// The person behind the actor: the one at a device, else the actor.
pub(crate) fn person(ctx: &Ctx<'_>) -> Uuid {
    ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id)
}
