//! Deliveries applied to contracts: a posted purchase receipt or sales
//! delivery, or a finished scale ticket when a module that keeps them is
//! installed. A delivery is read as the caller may read it (the document
//! and its order, through the kernel's document API; a ticket through
//! `scale_ticket.get`), and counted once: a ticket and the receipt or
//! delivery it is linked to are one delivery, whichever is applied first.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::contract::{self, COLUMNS, Contract};
use crate::{APPLY, OVER_DELIVERY, READ, call, person, six};

/// A delivery as this module counts it.
#[derive(Debug)]
pub(crate) struct Delivery {
    company_id: Uuid,
    /// purchase (goods in) or sale (goods out).
    direction: &'static str,
    party_id: Uuid,
    /// Quantity by item, in each item's stock unit.
    items: BTreeMap<Uuid, Decimal>,
    date: NaiveDate,
    /// The goods document: the receipt or delivery, or a ticket's receipt.
    goods_id: Option<Uuid>,
}

fn uuid_of(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|v| Uuid::parse_str(v).ok())
}

fn decimal_of(value: &Value) -> Option<Decimal> {
    erpcraft_kernel::document::body::decimal(value)
}

/// A posted receipt or delivery, its quantities in stock units through
/// its order's lines.
async fn goods(ctx: &mut Ctx<'_>, doc_type: &str, id: Uuid) -> Result<Delivery> {
    let (order_type, order_field, party_field, direction) = match doc_type {
        "purchase_receipt" => (
            "purchase_order",
            "purchase_order_id",
            "vendor_id",
            "purchase",
        ),
        _ => ("sales_order", "sales_order_id", "customer_id", "sale"),
    };
    let doc = erpcraft_kernel::document::get(ctx, doc_type, id)
        .await
        .map_err(|_| Error::not_found("delivery"))?;
    if doc.header.status != "posted" {
        return Err(Error::state(format!(
            "a {} {doc_type} is not applied: only a posted one",
            doc.header.status
        )));
    }
    let order_id = uuid_of(&doc.body[order_field])
        .ok_or_else(|| Error::internal("a delivery without its order"))?;
    let order = erpcraft_kernel::document::get(ctx, order_type, order_id).await?;
    let party_id = uuid_of(&order.body[party_field])
        .ok_or_else(|| Error::internal("an order without its party"))?;
    let lines: BTreeMap<Uuid, (Option<Uuid>, Decimal)> = order.body["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| {
            let factor = decimal_of(&l["factor"])
                .filter(|f| *f > Decimal::ZERO)
                .unwrap_or(Decimal::ONE);
            Some((uuid_of(&l["id"])?, (uuid_of(&l["item_id"]), factor)))
        })
        .collect();
    let mut items = BTreeMap::new();
    for line in doc.body["lines"].as_array().into_iter().flatten() {
        let Some((Some(item), factor)) =
            uuid_of(&line["order_line_id"]).and_then(|l| lines.get(&l))
        else {
            continue;
        };
        let qty = decimal_of(&line["qty"]).unwrap_or_default() * *factor;
        *items.entry(*item).or_insert(Decimal::ZERO) += qty;
    }
    Ok(Delivery {
        company_id: doc.header.company_id,
        direction,
        party_id,
        items,
        date: doc.header.doc_date,
        goods_id: Some(id),
    })
}

/// A finished scale ticket: what its receipt received when it made one
/// (the quantity paid for), else its net weight in the item's stock unit:
/// converted when both are units of weight, refused otherwise.
async fn ticket(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Delivery> {
    let found = call(ctx, "scale_ticket.get", json!({ "id": id }), None).await?;
    let field = |name: &str| {
        let top = &found[name];
        if top.is_null() {
            found["body"][name].clone()
        } else {
            top.clone()
        }
    };
    if field("status").as_str() != Some("complete") {
        return Err(Error::state(
            "only a complete scale ticket is applied to a contract",
        ));
    }
    let direction = match field("direction").as_str() {
        Some("in") => "purchase",
        Some("out") => "sale",
        _ => {
            return Err(Error::state(
                "a scale ticket that moves goods within the company is not applied to a contract",
            ));
        }
    };
    let company_id = uuid_of(&field("company_id"))
        .ok_or_else(|| Error::internal("a scale ticket without its company"))?;
    let party_id = uuid_of(&field("party_id"))
        .ok_or_else(|| Error::state("the scale ticket names no party"))?;
    let item =
        uuid_of(&field("item_id")).ok_or_else(|| Error::state("the scale ticket names no item"))?;
    let date = field("doc_date")
        .as_str()
        .and_then(|d| d.parse::<NaiveDate>().ok())
        .ok_or_else(|| Error::internal("a scale ticket without its date"))?;
    if let Some(receipt) = uuid_of(&field("receipt_id")) {
        let mut made = goods(ctx, "purchase_receipt", receipt).await?;
        made.items.retain(|i, _| *i == item);
        made.date = date;
        return Ok(made);
    }
    let net = decimal_of(&field("net"))
        .ok_or_else(|| Error::state("the scale ticket has no net weight"))?;
    let unit = field("weight_uom")
        .as_str()
        .map(|u| u.trim().to_lowercase())
        .filter(|u| !u.is_empty())
        .ok_or_else(|| Error::state("the scale ticket names no unit for its weights"))?;
    let item_unit = erpcraft_kernel::entity::get(ctx, "item", item)
        .await
        .ok()
        .and_then(|i| i["uom"].as_str().map(|u| u.trim().to_lowercase()))
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            Error::state("the item's stock unit is not known: apply the receipt the ticket made")
        })?;
    let net = if unit == item_unit {
        net
    } else {
        match (kilograms(&unit), kilograms(&item_unit)) {
            (Some(from), Some(to)) => six(net * from / to),
            _ => {
                return Err(Error::state(format!(
                    "the ticket weighs in {unit}, the item is kept in {item_unit}: apply the \
                     receipt the ticket made instead"
                )));
            }
        }
    };
    Ok(Delivery {
        company_id,
        direction,
        party_id,
        items: BTreeMap::from([(item, net)]),
        date,
        goods_id: None,
    })
}

/// Kilograms in one unit of weight, for the units a weight is commonly
/// kept in: `ton` is the short ton (2000 lb), `t` the metric tonne.
fn kilograms(unit: &str) -> Option<Decimal> {
    Some(match unit {
        "kg" => Decimal::ONE,
        "g" => Decimal::new(1, 3),
        "t" => Decimal::new(1000, 0),
        "lb" => Decimal::new(45359237, 8),
        "oz" => Decimal::new(28349523125, 12),
        "ton" => Decimal::new(90718474, 5),
        _ => return None,
    })
}

/// The kind of document link from a scale ticket to the receipt or
/// delivery it is for (as the module that keeps tickets links them).
const TICKET_LINK: &str = "scale_ticket";

/// The documents one delivery is made of: those given, and the documents
/// scale tickets link them to, either way (a ticket's receipt or
/// delivery, a receipt's tickets, and theirs in turn), in order.
async fn delivery_group(ctx: &mut Ctx<'_>, seed: &[Uuid]) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE g(id) AS (
             SELECT unnest($1::uuid[])
             UNION
             SELECT CASE WHEN l.from_id = g.id THEN l.to_id ELSE l.from_id END
             FROM document_link l JOIN g ON l.from_id = g.id OR l.to_id = g.id
             WHERE l.kind = $2
         )
         SELECT id FROM g ORDER BY id",
    )
    .bind(seed)
    .bind(TICKET_LINK)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

pub(crate) async fn read(ctx: &mut Ctx<'_>, source_type: &str, id: Uuid) -> Result<Delivery> {
    match source_type {
        "purchase_receipt" | "sales_delivery" => goods(ctx, source_type, id).await,
        "scale_ticket" => ticket(ctx, id).await,
        _ => Err(Error::field(
            "source_type",
            "must be purchase_receipt, sales_delivery or scale_ticket",
        )),
    }
}

/// Applied so far of a delivery, by any document it is made of (see
/// [`delivery_group`]): a ticket applied before the receipt it made, and
/// the receipt, are one delivery.
async fn already(ctx: &mut Ctx<'_>, group: &[Uuid], item: Uuid) -> Result<Decimal> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(a.qty), 0) FROM commodity_application a
         JOIN commodity_contract c ON c.id = a.contract_id
         WHERE a.unapplied_at IS NULL AND c.item_id = $2
           AND (a.source_id = ANY($1) OR a.goods_id = ANY($1))",
    )
    .bind(group)
    .bind(item)
    .fetch_one(&mut *ctx.conn)
    .await?)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApplyInput {
    /// What delivered the goods: purchase_receipt, sales_delivery or
    /// scale_ticket.
    source_type: String,
    /// The receipt, delivery or ticket.
    source_id: Uuid,
    /// The contract to apply it to; the party's open contracts for the
    /// item, first in first out (those whose window holds the delivery
    /// first, then by the end of their window), when omitted.
    contract_id: Option<Uuid>,
    /// The item, when the delivery holds several and no contract is named.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Option<Uuid>,
    /// How much to apply, in the item's stock unit; all of the delivery
    /// not applied yet when omitted.
    qty: Option<Decimal>,
    /// What goes past the last contract's quantity and tolerance is left
    /// unapplied (to apply elsewhere later) instead of asking the policy
    /// commodity_contract.over_delivery.
    #[serde(default)]
    leave_unapplied: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Applied {
    pub id: Uuid,
    pub contract_id: Uuid,
    pub number: String,
    pub qty: Decimal,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ApplyOutput {
    pub item_id: Uuid,
    /// What the delivery came to for the item.
    pub delivered_qty: Decimal,
    pub applications: Vec<Applied>,
    /// What this run left unapplied.
    pub unapplied_qty: Decimal,
}

pub struct Apply;

#[async_trait]
impl Command for Apply {
    type Input = ApplyInput;
    type Output = ApplyOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.apply",
            "Apply a delivery (a posted purchase receipt or sales delivery, or a complete scale \
             ticket when a module that keeps them is installed) to contracts of its party and \
             item: to the one named, or first in first out over the party's open contracts. \
             Each contract takes up to its quantity; the rest goes to the last within its \
             tolerance, and past it only as the policy commodity_contract.over_delivery \
             allows (refused unless configured), or is left unapplied when asked. A delivery \
             is counted once, by itself or by the ticket that made it. Takes \
             commodity_contract:apply.",
        )
        .resource("commodity_application")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ApplyInput) -> Result<ApplyOutput> {
        let delivery = read(ctx, &input.source_type, input.source_id).await?;
        let company = delivery.company_id;
        ctx.require(APPLY, company)?;
        // One delivery is applied by one run at a time, whichever of its
        // documents (ticket, receipt) is applied: each is locked, in order.
        let seed: Vec<Uuid> = std::iter::once(input.source_id)
            .chain(delivery.goods_id)
            .collect();
        let group = delivery_group(ctx, &seed).await?;
        for id in &group {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 7))")
                .bind(id)
                .execute(&mut *ctx.conn)
                .await?;
        }
        let mut candidates: Vec<Contract> = match input.contract_id {
            Some(id) => {
                let c = contract::acting_on(ctx, id, APPLY).await?;
                if c.company_id != company
                    || c.direction != delivery.direction
                    || c.party_id != delivery.party_id
                {
                    return Err(Error::field(
                        "contract_id",
                        "the contract is of another company, direction or party than the \
                         delivery",
                    ));
                }
                if c.status != "open" {
                    return Err(Error::state(format!(
                        "deliveries are applied to an open contract, not a {} one",
                        c.status
                    )));
                }
                vec![c]
            }
            None => {
                let item = match input.item_id {
                    Some(item) => Some(item),
                    None if delivery.items.len() == 1 => delivery.items.keys().next().copied(),
                    None => None,
                }
                .ok_or_else(|| {
                    Error::field("item_id", "the delivery holds several items: name one")
                })?;
                sqlx::query_as(&format!(
                    "SELECT {COLUMNS} FROM commodity_contract
                     WHERE company_id = $1 AND direction = $2 AND party_id = $3 AND item_id = $4
                       AND status = 'open'
                     ORDER BY ($5 BETWEEN delivery_from AND delivery_to) DESC, delivery_to,
                              delivery_from, created_at, id
                     FOR UPDATE"
                ))
                .bind(company)
                .bind(delivery.direction)
                .bind(delivery.party_id)
                .bind(item)
                .bind(delivery.date)
                .fetch_all(&mut *ctx.conn)
                .await?
            }
        };
        let item = candidates
            .first()
            .map(|c| c.item_id)
            .ok_or_else(|| Error::state("the party has no open contract for the item"))?;
        if input.item_id.is_some_and(|i| i != item) {
            return Err(Error::field("item_id", "the contract is of another item"));
        }
        let delivered = delivery.items.get(&item).copied().unwrap_or_default();
        if delivered <= Decimal::ZERO {
            return Err(Error::state(
                "the delivery holds none of the contract's item",
            ));
        }
        let applied_before = already(ctx, &group, item).await?;
        let available = (delivered - applied_before).max(Decimal::ZERO);
        let qty = six(input.qty.unwrap_or(available));
        if qty <= Decimal::ZERO {
            return Err(Error::state("the delivery is applied in full already"));
        }
        if qty > available {
            return Err(Error::field(
                "qty",
                format!(
                    "only {} of the delivery is not applied",
                    available.normalize()
                ),
            ));
        }

        // First in first out: each contract up to its quantity.
        let mut on: Vec<(Decimal, Decimal)> = vec![];
        let mut left = qty;
        for c in &candidates {
            let t = contract::totals(ctx, c.id).await?;
            let room = (c.qty - t.delivered).max(Decimal::ZERO);
            let take = room.min(left);
            left -= take;
            on.push((t.delivered, take));
        }
        // The rest to the last: within its tolerance, and past it as the
        // policy allows.
        let mut unapplied = Decimal::ZERO;
        if left > Decimal::ZERO {
            let last = candidates.len() - 1;
            let c = &candidates[last];
            let (before, taken) = on[last];
            let within = (c.ceiling() - before - taken).max(Decimal::ZERO).min(left);
            let over = left - within;
            let adding = if over > Decimal::ZERO && input.leave_unapplied {
                unapplied = over;
                within
            } else {
                let after = before + taken + left;
                ctx.decide(
                    OVER_DELIVERY,
                    company,
                    json!({
                        "direction": c.direction,
                        "pricing_type": c.pricing_type,
                        "contracted": c.qty.to_string(),
                        "tolerance_percent": c.tolerance_percent.to_string(),
                        "applied": before.to_string(),
                        "applying": (taken + left).to_string(),
                        "over_by": over.to_string(),
                        "over_percent": ((after - c.qty).max(Decimal::ZERO)
                            * Decimal::ONE_HUNDRED / c.qty).round_dp(4).to_string(),
                    }),
                )
                .await?;
                left
            };
            on[last].1 += adding;
        }
        let me = person(ctx.actor);
        let mut applications = vec![];
        for (c, (_, take)) in candidates.drain(..).zip(on) {
            if take <= Decimal::ZERO {
                continue;
            }
            let id = new_id();
            sqlx::query(
                "INSERT INTO commodity_application (id, contract_id, company_id, source_type,
                     source_id, goods_id, qty, delivered_on, applied_by)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            )
            .bind(id)
            .bind(c.id)
            .bind(company)
            .bind(&input.source_type)
            .bind(input.source_id)
            .bind(delivery.goods_id)
            .bind(six(take))
            .bind(delivery.date)
            .bind(me)
            .execute(&mut *ctx.conn)
            .await?;
            ctx.touch("commodity_contract", c.id);
            applications.push(Applied {
                id,
                contract_id: c.id,
                number: c.number,
                qty: six(take),
            });
        }
        Ok(ApplyOutput {
            item_id: item,
            delivered_qty: six(delivered),
            applications,
            unapplied_qty: six(unapplied),
        })
    }
}

// ------------------------------------------------------------ unapply

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UnapplyInput {
    /// The application to take off.
    id: Uuid,
}

pub struct Unapply;

#[async_trait]
impl Command for Unapply {
    type Input = UnapplyInput;
    type Output = contract::ContractView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_application.unapply",
            "Take a delivery applied to a contract off it again (applied to the wrong contract, \
             or its document reversed), while what stays delivered still covers what was \
             settled. Kept, marked with who took it off and when. Takes \
             commodity_contract:apply.",
        )
        .resource("commodity_application")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UnapplyInput) -> Result<contract::ContractView> {
        let found: Option<(Uuid, Uuid, Decimal, bool)> = sqlx::query_as(
            "SELECT contract_id, company_id, qty, unapplied_at IS NOT NULL
             FROM commodity_application WHERE id = $1",
        )
        .bind(input.id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some((contract_id, company, qty, gone)) = found else {
            return Err(Error::not_found("commodity_application"));
        };
        if !ctx.actor.can(READ, company) && !ctx.actor.can(APPLY, company) {
            return Err(Error::not_found("commodity_application"));
        }
        let c = contract::acting_on(ctx, contract_id, APPLY).await?;
        if gone {
            ctx.no_change();
            return contract::view(ctx, c).await;
        }
        let t = contract::totals(ctx, c.id).await?;
        if t.delivered - qty < t.settled {
            return Err(Error::state(format!(
                "{} of the contract is settled: what stays delivered must cover it",
                t.settled.normalize()
            )));
        }
        // What is priced stays within what may be priced: the contract's
        // quantity, or what stays delivered when more.
        if t.priced > c.qty.max(t.delivered - qty) {
            return Err(Error::state(format!(
                "{} of the contract is priced: past its quantity, what stays delivered must \
                 cover it",
                t.priced.normalize()
            )));
        }
        sqlx::query(
            "UPDATE commodity_application SET unapplied_at = now(), unapplied_by = $2
             WHERE id = $1",
        )
        .bind(input.id)
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("commodity_application", input.id);
        contract::reread(ctx, c.id).await
    }
}
