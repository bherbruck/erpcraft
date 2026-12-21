//! Amending an approved sales order.
//!
//! An approved order is locked: its lines are what deliveries and invoices
//! refer to. A customer still changes its mind after that: more or less of
//! a line, another day, another address, a line more or one less. An
//! amendment changes an open order that is not fully delivered in place,
//! under its lock, as one step that is checked like the order was when it
//! was approved, and kept:
//!
//! - nothing already delivered or invoiced is undone: a line's quantity
//!   stays at least what was delivered of it, a line delivered from cannot
//!   leave from another warehouse, and only a line nothing happened to can
//!   be removed;
//! - prices go to the pricing policy as at approval (only for lines added or
//!   changed), and the whole amendment to the policy `sales_order.amend`,
//!   which says who may amend what and when (a cutoff before the requested
//!   date, deliveries being prepared, the customer's credit);
//! - reservations follow the order at once, and what they gave up is
//!   reported, with the draft deliveries the change touches;
//! - the order's version goes up, the amendment is kept with what changed
//!   and the order before and after it (`sales_order.amendments`), and the
//!   command's event carries the same before and after values.
//!
//! Run as a preview, it reports all of this and keeps none of it.

use std::collections::{BTreeSet, HashMap};

use chrono::NaiveDate;
use erpcraft_kernel::document::{self, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{OrderLine, SALES_ORDER, SalesOrder, order_lines, policy, price_lines, reserve_lines};

/// The most a reason may be, in characters.
const REASON_MAX: usize = 500;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AmendInput {
    /// The approved sales order to amend.
    pub id: Uuid,
    /// The version of the order the amendment was made against, as it was
    /// read. Refused when the order changed since. Left out: as it is now.
    pub version: Option<i32>,
    /// The day the customer now asks for the goods.
    pub requested_date: Option<NaiveDate>,
    /// Clear the order's requested date.
    #[serde(default)]
    pub clear_requested_date: bool,
    /// One of the customer's addresses the goods now go to.
    pub shipping_address_id: Option<Uuid>,
    /// What the customer now calls the order, such as its purchase order
    /// number.
    pub customer_reference: Option<String>,
    /// The lines to change, remove or add. Lines not named stay as they are.
    #[serde(default)]
    pub lines: Vec<AmendLine>,
    /// A line whose quantity changes, and whose price is not given, takes
    /// what the price lists propose for the new quantity. Otherwise it keeps
    /// its price.
    #[serde(default)]
    pub reprice: bool,
    /// Why the order is amended, kept with the amendment.
    pub reason: Option<String>,
    /// Where the amendment comes from, for the policy and the record:
    /// `manual` when left out; `edi` for a partner's change, `intercompany`
    /// for a change carried over from the other company's document. Only
    /// the system sets another than `manual`: a caller is refused.
    pub source: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AmendLine {
    /// The order line to change or remove. Left out: a line to add.
    pub id: Option<Uuid>,
    /// Remove the line: only a line nothing was delivered or invoiced of.
    #[serde(default)]
    pub remove: bool,
    /// For a line added: the item, with the warehouse it leaves from.
    pub item_id: Option<Uuid>,
    /// The warehouse the goods leave from: another one only for a line
    /// nothing has left from yet.
    pub warehouse_id: Option<Uuid>,
    /// For a line added that is not stock: a charge.
    pub charge_id: Option<Uuid>,
    /// For a line added that is not stock and not a charge: the revenue
    /// account.
    pub account_id: Option<Uuid>,
    /// What the line is.
    pub description: Option<String>,
    /// The new quantity: at least what was delivered of the line.
    pub qty: Option<Decimal>,
    /// For a line added: one of the item's sales units.
    pub uom: Option<String>,
    /// The new price per unit.
    pub unit_price: Option<Decimal>,
    /// The new discount in percent.
    pub discount_percent: Option<Decimal>,
    /// The new discount off the whole line.
    pub discount_amount: Option<Decimal>,
    /// The new freight part of the unit price.
    pub freight_unit_price: Option<Decimal>,
    /// The day the customer now asks for this line's goods.
    pub requested_date: Option<NaiveDate>,
    /// Clear the line's own requested date: the order's applies.
    #[serde(default)]
    pub clear_requested_date: bool,
}

/// One value an amendment changed.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct Change {
    /// `requested_date`, `shipping_address_id`, `customer_reference` for
    /// the order; `line` for a line added or removed; the field's name
    /// (`qty`, `unit_price`, `warehouse_id`, `requested_date` ...) for a
    /// line changed.
    pub field: String,
    /// The line, for a change to a line.
    pub line_id: Option<Uuid>,
    pub line_no: Option<i32>,
    pub before: Value,
    pub after: Value,
}

/// What a line holds in stock for the order, before and after.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct ReservationChange {
    pub line_id: Uuid,
    pub line_no: Option<i32>,
    pub item_id: Option<Uuid>,
    pub warehouse_id: Option<Uuid>,
    /// In the item's stock unit.
    pub before: Decimal,
    pub after: Decimal,
    /// What the line gave up for others: before less after, when more.
    pub released: Decimal,
}

/// A draft delivery against the order that the amendment touches.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct DeliveryInProgress {
    pub id: Uuid,
    pub doc_date: NaiveDate,
    /// What about it no longer fits the order, one sentence each.
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AmendOutput {
    /// The order as amended (as it would be, in a preview).
    pub order: DocumentView,
    /// The amendment's number on the order; 0 when nothing changed.
    pub amendment_no: i32,
    pub version_before: i32,
    pub version_after: i32,
    pub changes: Vec<Change>,
    /// The lines added, in the order they were given.
    pub added_line_ids: Vec<Uuid>,
    pub removed_line_ids: Vec<Uuid>,
    /// The lines whose reservation changes.
    pub reservations: Vec<ReservationChange>,
    /// Draft deliveries against the order: goods being prepared.
    pub deliveries_in_progress: Vec<DeliveryInProgress>,
    /// What follows from the amendment that someone may want to act on.
    pub side_effects: Vec<String>,
}

/// Where an amendment comes from. Only the system says it is other than
/// `manual`: another command calling this one inside its own run (an EDI
/// change), a subscriber (a change carried over from the other company),
/// or the approved rerun of one of those. A caller of the API or MCP, a
/// batch, a schedule or a wire cannot claim to be a partner's change.
fn source_of(ctx: &Ctx<'_>, source: Option<&str>) -> Result<String> {
    let source = source.map(str::trim).unwrap_or("manual");
    let ok = !source.is_empty()
        && source.len() <= 30
        && source.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if !ok {
        return Err(Error::validation(
            "source is a lowercase word, such as manual, edi or intercompany",
        )
        .with_field("source"));
    }
    let internal = ctx.command != "sales_order.amend"
        || matches!(
            ctx.origin(),
            erpcraft_kernel::Origin::Subscriber | erpcraft_kernel::Origin::Approval
        );
    if source != "manual" && !internal {
        return Err(Error::validation(
            "only the system sets where an amendment comes from; leave source out",
        )
        .with_field("source"));
    }
    Ok(source.to_owned())
}

fn trimmed(text: Option<&str>) -> Option<String> {
    text.map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// A stored line as the order's body takes it back.
fn writable(line: &OrderLine, freight: Option<Decimal>) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("id".into(), json!(line.id));
    let mut put = |key: &str, value: Value| {
        if !value.is_null() {
            out.insert(key.into(), value);
        }
    };
    put("item_id", json!(line.item_id));
    put("warehouse_id", json!(line.warehouse_id));
    put("charge_id", json!(line.charge_id));
    put("account_id", json!(line.account_id));
    put("description", json!(line.description));
    put("qty", json!(line.qty));
    put("uom", json!(line.uom));
    put("unit_price", json!(line.unit_price));
    put("discount_percent", json!(line.discount_percent));
    put("discount_amount", json!(line.discount_amount));
    put("freight_unit_price", json!(freight));
    put("requested_date", json!(line.requested_date));
    out
}

/// The header of an order as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Header {
    customer_id: Uuid,
    currency: Option<String>,
    payment_terms_id: Option<Uuid>,
    billing_address_id: Option<Uuid>,
    shipping_address_id: Option<Uuid>,
    customer_reference: Option<String>,
    requested_date: Option<NaiveDate>,
    salesperson_id: Option<Uuid>,
}

async fn header(conn: &mut erpcraft_kernel::PgConnection, id: Uuid) -> Result<Header> {
    Ok(sqlx::query_as(
        "SELECT customer_id, currency, payment_terms_id, billing_address_id, shipping_address_id,
                customer_reference, requested_date, salesperson_id
         FROM sales_order WHERE document_id = $1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?)
}

/// What the order and each line look like for the record and the event:
/// the header fields an amendment changes, and each line by id.
fn record(header: &Header, lines: &[OrderLine], freight: &HashMap<Uuid, Decimal>) -> Value {
    let lines: Map<String, Value> = lines
        .iter()
        .map(|l| {
            let mut line = writable(l, freight.get(&l.id).copied());
            line.insert("line_no".into(), json!(l.line_no));
            (l.id.to_string(), Value::Object(line))
        })
        .collect();
    json!({
        "requested_date": header.requested_date,
        "shipping_address_id": header.shipping_address_id,
        "customer_reference": header.customer_reference,
        "lines": lines,
    })
}

/// Flat `field: value` pairs of a [`record`], for the event's before and
/// after: `lines.<id>.<field>` for each line field.
fn flat(record: &Value) -> Value {
    let mut out = Map::new();
    for key in [
        "requested_date",
        "shipping_address_id",
        "customer_reference",
    ] {
        out.insert(key.into(), record[key].clone());
    }
    if let Some(lines) = record["lines"].as_object() {
        for (id, line) in lines {
            for (field, value) in line.as_object().into_iter().flatten() {
                if field != "id" {
                    out.insert(format!("lines.{id}.{field}"), value.clone());
                }
            }
        }
    }
    Value::Object(out)
}

/// Compare two values as decimals where both are numbers or numeric text.
fn same(a: &Value, b: &Value) -> bool {
    match (document::body::decimal(a), document::body::decimal(b)) {
        (Some(x), Some(y)) if !a.is_boolean() => x == y,
        _ => a == b,
    }
}

/// What changed between two [`record`]s.
fn changes(before: &Value, after: &Value) -> Vec<Change> {
    let mut out = vec![];
    for key in [
        "requested_date",
        "shipping_address_id",
        "customer_reference",
    ] {
        if !same(&before[key], &after[key]) {
            out.push(Change {
                field: key.into(),
                line_id: None,
                line_no: None,
                before: before[key].clone(),
                after: after[key].clone(),
            });
        }
    }
    let empty = Map::new();
    let old = before["lines"].as_object().unwrap_or(&empty);
    let new = after["lines"].as_object().unwrap_or(&empty);
    let line_no = |line: &Value| line["line_no"].as_i64().map(|n| n as i32);
    for (id, line) in old {
        let line_id = id.parse().ok();
        match new.get(id) {
            None => out.push(Change {
                field: "line".into(),
                line_id,
                line_no: line_no(line),
                before: line.clone(),
                after: Value::Null,
            }),
            Some(now) => {
                let mut fields: BTreeSet<&String> = BTreeSet::new();
                fields.extend(line.as_object().into_iter().flat_map(|l| l.keys()));
                fields.extend(now.as_object().into_iter().flat_map(|l| l.keys()));
                for field in fields {
                    if field == "line_no" || field == "id" {
                        continue;
                    }
                    if !same(&line[field], &now[field]) {
                        out.push(Change {
                            field: field.clone(),
                            line_id,
                            line_no: line_no(now),
                            before: line[field].clone(),
                            after: now[field].clone(),
                        });
                    }
                }
            }
        }
    }
    for (id, line) in new {
        if !old.contains_key(id) {
            out.push(Change {
                field: "line".into(),
                line_id: id.parse().ok(),
                line_no: line_no(line),
                before: Value::Null,
                after: line.clone(),
            });
        }
    }
    out
}

/// What each line of the order holds reserved, by line.
async fn reservations(
    conn: &mut erpcraft_kernel::PgConnection,
    order_id: Uuid,
) -> Result<HashMap<Uuid, Decimal>> {
    let rows: Vec<(Uuid, Decimal)> =
        sqlx::query_as("SELECT line_id, qty FROM stock_reservation WHERE document_id = $1")
            .bind(order_id)
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows.into_iter().collect())
}

/// What the customer owes the company now, in its accounting currency.
async fn open_receivable(
    conn: &mut erpcraft_kernel::PgConnection,
    company_id: Uuid,
    customer_id: Uuid,
) -> Result<Decimal> {
    let open: Option<Decimal> = sqlx::query_scalar(
        "SELECT sum(i.amount - COALESCE((SELECT sum(s.amount) FROM settlement s
                                         WHERE s.open_item_id = i.id), 0))
         FROM open_item i
         WHERE i.company_id = $1 AND i.kind = 'receivable' AND i.party_type = 'customer'
           AND i.party_id = $2",
    )
    .bind(company_id)
    .bind(customer_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(open.unwrap_or_default())
}

fn line_error(n: usize, field: Option<&str>, message: impl std::fmt::Display) -> Error {
    Error::line("lines", n, field, message)
}

pub(crate) struct Amend;

#[async_trait]
impl Command for Amend {
    type Input = AmendInput;
    type Output = AmendOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "sales_order.amend",
            "Amend an approved sales order that is not fully delivered: change line quantities, \
             requested dates (the order's and each line's), the ship-to address, the warehouse \
             a line leaves from, prices, and add or remove lines. Lines not named stay as they \
             are. Nothing delivered or invoiced is undone: a quantity stays at least what was \
             delivered, and only a line nothing happened to can be removed. Prices of lines \
             added or changed go to the pricing policy, the amendment to the policy \
             sales_order.amend (who may amend, a cutoff, credit); reservations follow at once. \
             Returns what changed, the reservations given up and the draft deliveries touched; \
             run it as a preview to see that without keeping it. The order's version goes up \
             and the amendment is kept (sales_order.amendments).",
        )
        .permission("sales_order:amend")
        .from_states(&["open"])
        .label("Amend")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AmendInput) -> Result<AmendOutput> {
        amend(ctx, input).await
    }
}

pub(crate) async fn amend(ctx: &mut Ctx<'_>, input: AmendInput) -> Result<AmendOutput> {
    let mut order = document::lock(ctx, SALES_ORDER, input.id, "amend").await?;
    if order.status != "open" {
        return Err(Error::state(format!(
            "a {} sales order cannot be amended: only an approved order that is not fully \
             delivered is",
            order.status
        )));
    }
    if let Some(version) = input.version
        && version != order.version
    {
        return Err(Error::stale(format!(
            "the sales order changed after version {version} was read; it is now at version {}",
            order.version
        )));
    }
    let source = source_of(ctx, input.source.as_deref())?;
    let reason = trimmed(input.reason.as_deref());
    if reason
        .as_ref()
        .is_some_and(|r| r.chars().count() > REASON_MAX)
    {
        return Err(
            Error::validation(format!("a reason is at most {REASON_MAX} characters"))
                .with_field("reason"),
        );
    }
    let lines = order_lines(&mut *ctx.conn, order.id).await?;
    let stock: Vec<&OrderLine> = lines.iter().filter(|l| l.item_id.is_some()).collect();
    if !stock.is_empty() && stock.iter().all(|l| l.qty_delivered >= l.qty) {
        return Err(Error::state(
            "everything on this sales order has been delivered: it is no longer amended",
        ));
    }
    let head = header(&mut *ctx.conn, order.id).await?;
    let ids: Vec<Uuid> = lines.iter().map(|l| l.id).collect();
    let freight = erpcraft_pricing::freight_of(&mut *ctx.conn, &ids).await?;
    let before = record(&head, &lines, &freight);
    let version_before = order.version;
    let total_before = document::body::decimal(&order.summary["total_net"]).unwrap_or_default();

    // The order as amended, as its body.
    let mut rows: Vec<Option<Map<String, Value>>> = lines
        .iter()
        .map(|l| Some(writable(l, freight.get(&l.id).copied())))
        .collect();
    let mut added: Vec<Map<String, Value>> = vec![];
    let mut removed: Vec<Uuid> = vec![];
    let mut named: BTreeSet<Uuid> = BTreeSet::new();
    // Lines whose price is to be checked against what was proposed.
    let mut priced: BTreeSet<Uuid> = BTreeSet::new();
    for (index, patch) in input.lines.iter().enumerate() {
        let n = index + 1;
        let Some(id) = patch.id else {
            if patch.remove {
                return Err(line_error(
                    n,
                    Some("id"),
                    "a line to remove is named by its id",
                ));
            }
            let Some(qty) = patch.qty else {
                return Err(line_error(n, Some("qty"), "a line added needs a quantity"));
            };
            let mut row = Map::new();
            let mut put = |key: &str, value: Value| {
                if !value.is_null() {
                    row.insert(key.into(), value);
                }
            };
            put("item_id", json!(patch.item_id));
            put("warehouse_id", json!(patch.warehouse_id));
            put("charge_id", json!(patch.charge_id));
            put("account_id", json!(patch.account_id));
            put("description", json!(patch.description));
            put("qty", json!(qty));
            put("uom", json!(patch.uom));
            put("unit_price", json!(patch.unit_price));
            put("discount_percent", json!(patch.discount_percent));
            put("discount_amount", json!(patch.discount_amount));
            put("freight_unit_price", json!(patch.freight_unit_price));
            put("requested_date", json!(patch.requested_date));
            added.push(row);
            continue;
        };
        if !named.insert(id) {
            return Err(line_error(n, Some("id"), "a line can be named only once"));
        }
        let Some(at) = lines.iter().position(|l| l.id == id) else {
            return Err(line_error(
                n,
                Some("id"),
                "this is not a line of the sales order",
            ));
        };
        let line = &lines[at];
        let moved = !(line.qty_delivered + line.qty_returned).is_zero() && line.item_id.is_some();
        if patch.remove {
            if moved || !line.qty_invoiced.is_zero() || !line.qty_credited.is_zero() {
                return Err(line_error(
                    n,
                    Some("remove"),
                    format_args!(
                        "line {} has been delivered or invoiced: it stays; lower its quantity \
                         to what was delivered instead",
                        line.line_no
                    ),
                ));
            }
            removed.push(id);
            rows[at] = None;
            continue;
        }
        let fixed = [
            ("item_id", patch.item_id, line.item_id),
            ("charge_id", patch.charge_id, line.charge_id),
            ("account_id", patch.account_id, line.account_id),
        ];
        for (field, given, current) in fixed {
            if given.is_some() && given != current {
                return Err(line_error(
                    n,
                    Some(field),
                    "an amendment does not change what a line is: remove the line and add \
                     another",
                ));
            }
        }
        if let Some(uom) = patch.uom.as_deref().map(str::trim)
            && Some(uom) != line.uom.as_deref()
        {
            return Err(line_error(
                n,
                Some("uom"),
                "an amendment does not change a line's unit: remove the line and add another",
            ));
        }
        let row = rows[at].as_mut().expect("a line not removed");
        if let Some(qty) = patch.qty {
            if qty <= Decimal::ZERO {
                return Err(line_error(
                    n,
                    Some("qty"),
                    "a quantity is above zero; remove the line to order none",
                ));
            }
            let floor = if line.item_id.is_some() {
                line.qty_delivered.max(line.qty_invoiced)
            } else {
                line.qty_invoiced
            };
            if qty < floor {
                return Err(line_error(
                    n,
                    Some("qty"),
                    format_args!(
                        "line {} is down to {}, less than the {} delivered or invoiced of it",
                        line.line_no,
                        qty.normalize(),
                        floor.normalize()
                    ),
                ));
            }
            if qty != line.qty {
                row.insert("qty".into(), json!(qty));
                priced.insert(id);
                if input.reprice && patch.unit_price.is_none() {
                    row.remove("unit_price");
                    row.remove("discount_percent");
                    row.remove("freight_unit_price");
                }
            }
        }
        if let Some(warehouse) = patch.warehouse_id
            && Some(warehouse) != line.warehouse_id
        {
            if line.item_id.is_none() {
                return Err(line_error(
                    n,
                    Some("warehouse_id"),
                    "a line that is not stock leaves from no warehouse",
                ));
            }
            if moved {
                return Err(line_error(
                    n,
                    Some("warehouse_id"),
                    format_args!(
                        "goods of line {} have left its warehouse already: add a line for the \
                         rest from the other one",
                        line.line_no
                    ),
                ));
            }
            row.insert("warehouse_id".into(), json!(warehouse));
        }
        for (field, value) in [
            ("unit_price", patch.unit_price),
            ("discount_percent", patch.discount_percent),
            ("discount_amount", patch.discount_amount),
            ("freight_unit_price", patch.freight_unit_price),
        ] {
            if let Some(value) = value {
                row.insert(field.into(), json!(value));
                priced.insert(id);
            }
        }
        if let Some(description) = &patch.description {
            row.insert("description".into(), json!(description));
        }
        if patch.clear_requested_date {
            row.remove("requested_date");
        } else if let Some(date) = patch.requested_date {
            row.insert("requested_date".into(), json!(date));
        }
    }
    let kept: Vec<Map<String, Value>> = rows.into_iter().flatten().collect();
    let first_added = kept.len();
    let all: Vec<Value> = kept
        .into_iter()
        .chain(added.iter().cloned())
        .map(Value::Object)
        .collect();
    if all.is_empty() {
        return Err(Error::validation("a sales order needs at least one line"));
    }

    // Draft deliveries hold on to the lines they deliver.
    let drafts: Vec<(Uuid, NaiveDate)> = sqlx::query_as(
        "SELECT d.id, d.doc_date FROM sales_delivery s JOIN document d ON d.id = s.document_id
         WHERE s.sales_order_id = $1 AND d.status = 'draft' ORDER BY d.created_at, d.id",
    )
    .bind(order.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let draft_ids: Vec<Uuid> = drafts.iter().map(|(id, _)| *id).collect();
    let draft_lines: Vec<(Uuid, Uuid, Decimal)> = sqlx::query_as(
        "SELECT document_id, order_line_id, qty FROM sales_delivery_line
         WHERE document_id = ANY($1)",
    )
    .bind(&draft_ids)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if let Some((_, line, _)) = draft_lines.iter().find(|(_, l, _)| removed.contains(l)) {
        let no = lines.iter().find(|l| l.id == *line).map(|l| l.line_no);
        return Err(Error::state(format!(
            "line {} is on a draft delivery: change or delete the delivery before the line is \
             removed",
            no.unwrap_or_default()
        )));
    }
    let reserved_before = reservations(&mut *ctx.conn, order.id).await?;

    // Write it under the order's own checks, in a part of its own: an
    // amendment that changes nothing is undone and leaves no trace.
    let point = ctx.savepoint().await?;
    let body = json!({
        "customer_id": head.customer_id,
        "currency": head.currency,
        "payment_terms_id": head.payment_terms_id,
        "billing_address_id": head.billing_address_id,
        "shipping_address_id": input.shipping_address_id.or(head.shipping_address_id),
        "customer_reference": match &input.customer_reference {
            Some(reference) => json!(reference),
            None => json!(head.customer_reference),
        },
        "requested_date": if input.clear_requested_date {
            None
        } else {
            input.requested_date.or(head.requested_date)
        },
        "salesperson_id": head.salesperson_id,
        "lines": all,
    });
    // The order is locked against change; it is opened for this one
    // change, under its row lock, and locked again before anyone else can
    // see it.
    sqlx::query("UPDATE document SET locked = false WHERE id = $1")
        .bind(order.id)
        .execute(&mut *ctx.conn)
        .await?;
    SalesOrder.save_body(ctx, &order, &body).await?;
    let new_head = header(&mut *ctx.conn, order.id).await?;
    let ship_to_changed = new_head.shipping_address_id != head.shipping_address_id;
    if ship_to_changed {
        erpcraft_party::snapshot_sale(
            &mut *ctx.conn,
            order.id,
            order.company_id,
            new_head.customer_id,
            new_head.billing_address_id,
            new_head.shipping_address_id,
        )
        .await?;
    }
    order = sqlx::query_as(
        "UPDATE document SET locked = true, version = version + 1, updated_at = now()
         WHERE id = $1 RETURNING *",
    )
    .bind(order.id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    let after_lines = order_lines(&mut *ctx.conn, order.id).await?;
    let after_ids: Vec<Uuid> = after_lines.iter().map(|l| l.id).collect();
    let after_freight = erpcraft_pricing::freight_of(&mut *ctx.conn, &after_ids).await?;
    let after = record(&new_head, &after_lines, &after_freight);
    let changed = changes(&before, &after);
    if changed.is_empty() {
        ctx.roll_back_to(point).await?;
        ctx.no_change();
        let order = document::lock(ctx, SALES_ORDER, input.id, "read").await?;
        return Ok(AmendOutput {
            version_before,
            version_after: order.version,
            order: document::view(ctx, order).await?,
            amendment_no: 0,
            changes: vec![],
            added_line_ids: vec![],
            removed_line_ids: vec![],
            reservations: vec![],
            deliveries_in_progress: vec![],
            side_effects: vec![],
        });
    }
    ctx.release(point).await?;
    document::refresh_summary(ctx, &mut order).await?;
    let added_line_ids: Vec<Uuid> = after_lines.iter().skip(first_added).map(|l| l.id).collect();
    priced.extend(added_line_ids.iter().copied());

    // Prices of the lines added or changed, as at approval.
    let checked: Vec<OrderLine> = after_lines
        .iter()
        .filter(|l| priced.contains(&l.id))
        .cloned()
        .collect();
    let prices = price_lines(&mut *ctx.conn, &checked).await?;
    erpcraft_pricing::check(
        ctx,
        order.company_id,
        order.id,
        erpcraft_pricing::Side::Sales,
        &prices,
    )
    .await?;

    // Reservations follow the order: removed lines let go, the rest hold
    // what they still need.
    if !removed.is_empty() {
        let pairs: Vec<(Uuid, Uuid)> = lines
            .iter()
            .filter(|l| removed.contains(&l.id))
            .filter_map(|l| Some((l.item_id?, l.warehouse_id?)))
            .collect();
        if !pairs.is_empty() {
            erpcraft_stock::lock_levels(&mut *ctx.conn, order.company_id, pairs).await?;
        }
        sqlx::query("DELETE FROM stock_reservation WHERE document_id = $1 AND line_id = ANY($2)")
            .bind(order.id)
            .bind(&removed)
            .execute(&mut *ctx.conn)
            .await?;
    }
    // An amendment that leaves every line complete (lowered to what was
    // delivered and invoiced, the rest removed) closes the order, as the
    // delivery or invoice that completes one does; a closed order holds no
    // reservations.
    if after_lines.iter().all(OrderLine::complete) {
        document::transition(ctx, &mut order, "closed").await?;
    }
    reserve_lines(&mut *ctx.conn, &order, &after_lines).await?;
    let reserved_after = reservations(&mut *ctx.conn, order.id).await?;
    let mut reservation_changes = vec![];
    let line_of = |id: &Uuid| {
        after_lines
            .iter()
            .find(|l| l.id == *id)
            .or_else(|| lines.iter().find(|l| l.id == *id))
    };
    let touched: BTreeSet<Uuid> = reserved_before
        .keys()
        .chain(reserved_after.keys())
        .copied()
        .collect();
    for id in touched {
        let was = reserved_before.get(&id).copied().unwrap_or_default();
        let now = reserved_after.get(&id).copied().unwrap_or_default();
        if was == now {
            continue;
        }
        let line = line_of(&id);
        reservation_changes.push(ReservationChange {
            line_id: id,
            line_no: line.map(|l| l.line_no),
            item_id: line.and_then(|l| l.item_id),
            warehouse_id: line.and_then(|l| l.warehouse_id),
            before: was,
            after: now,
            released: (was - now).max(Decimal::ZERO),
        });
    }

    // Draft deliveries the change touches.
    let mut deliveries = vec![];
    for (id, doc_date) in &drafts {
        let mut notes = vec![];
        for (_, line_id, qty) in draft_lines.iter().filter(|(d, _, _)| d == id) {
            let (Some(old), Some(new)) = (
                lines.iter().find(|l| l.id == *line_id),
                after_lines.iter().find(|l| l.id == *line_id),
            ) else {
                continue;
            };
            let open = (new.qty - new.qty_delivered).max(Decimal::ZERO);
            if *qty > open && new.qty != old.qty {
                notes.push(format!(
                    "it delivers {} of line {}, which now has {} left to deliver",
                    qty.normalize(),
                    new.line_no,
                    open.normalize()
                ));
            }
            if new.warehouse_id != old.warehouse_id {
                notes.push(format!(
                    "line {} now leaves from another warehouse",
                    new.line_no
                ));
            }
        }
        deliveries.push(DeliveryInProgress {
            id: *id,
            doc_date: *doc_date,
            notes,
        });
    }
    let mut side_effects = vec![];
    for d in deliveries.iter().filter(|d| !d.notes.is_empty()) {
        side_effects.push(format!(
            "The draft delivery of {} no longer fits the order: {}.",
            d.doc_date,
            d.notes.join("; ")
        ));
    }
    let released: Decimal = reservation_changes.iter().map(|r| r.released).sum();
    if !released.is_zero() {
        side_effects.push(format!(
            "Reservations of {} (in stock units) were given up and are free for other orders.",
            released.normalize()
        ));
    }
    for c in changed
        .iter()
        .filter(|c| c.field == "unit_price" || c.field == "discount_percent")
    {
        if let Some(line) = after_lines.iter().find(|l| Some(l.id) == c.line_id)
            && !line.qty_invoiced.is_zero()
        {
            side_effects.push(format!(
                "Line {}: {} of it was invoiced at the price before; only what is invoiced \
                 from now on takes the new one.",
                line.line_no,
                line.qty_invoiced.normalize()
            ));
        }
    }

    // The policy: who may amend what, and when.
    let customer_code: String = sqlx::query_scalar("SELECT code FROM customer WHERE id = $1")
        .bind(new_head.customer_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
    let today = erpcraft_kernel::Utc::now().date_naive();
    let earliest = after_lines
        .iter()
        .filter_map(|l| l.requested_date)
        .chain(new_head.requested_date)
        .min();
    let lines_changed: BTreeSet<Uuid> = changed
        .iter()
        .filter(|c| c.field != "line")
        .filter_map(|c| c.line_id)
        .collect();
    let field_changed = |names: &[&str]| {
        changed
            .iter()
            .any(|c| c.line_id.is_some() && names.contains(&c.field.as_str()))
    };
    let currency = order.summary["currency"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let total_after = document::body::decimal(&order.summary["total_net"]).unwrap_or_default();
    let receivable =
        open_receivable(&mut *ctx.conn, order.company_id, new_head.customer_id).await?;
    let facts = policy::amend(&policy::AmendFacts {
        source: &source,
        customer_code: &customer_code,
        lines_added: added_line_ids.len(),
        lines_removed: removed.len(),
        lines_changed: lines_changed.len(),
        quantities_changed: field_changed(&["qty"]),
        prices_changed: field_changed(&[
            "unit_price",
            "discount_percent",
            "discount_amount",
            "freight_unit_price",
        ]),
        dates_changed: field_changed(&["requested_date"])
            || changed.iter().any(|c| c.field == "requested_date"),
        ship_to_changed,
        ship_from_changed: field_changed(&["warehouse_id"]),
        delivered_any: lines
            .iter()
            .any(|l| l.item_id.is_some() && !(l.qty_delivered + l.qty_returned).is_zero()),
        deliveries_in_progress: drafts.len(),
        days_to_requested_date: earliest.map(|d| (d - today).num_days()),
        total_before,
        total_after,
        currency: &currency,
        open_receivable: receivable,
    });
    ctx.decide(policy::AMEND, order.company_id, facts).await?;

    // Kept, numbered per order.
    let amendment_no: i32 = sqlx::query_scalar(
        "SELECT COALESCE(max(amendment_no), 0) + 1 FROM sales_order_amendment
         WHERE document_id = $1",
    )
    .bind(order.id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    let changes_json = serde_json::to_value(&changed).map_err(Error::internal)?;
    sqlx::query(
        "INSERT INTO sales_order_amendment (id, document_id, amendment_no, version_before,
             version_after, source, reason, changes, before, after, amended_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(erpcraft_kernel::new_id())
    .bind(order.id)
    .bind(amendment_no)
    .bind(version_before)
    .bind(order.version)
    .bind(&source)
    .bind(&reason)
    .bind(&changes_json)
    .bind(&before)
    .bind(&after)
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?;
    ctx.note_change(SALES_ORDER, order.id, &flat(&before), &flat(&after));
    let version_after = order.version;
    Ok(AmendOutput {
        order: document::view(ctx, order).await?,
        amendment_no,
        version_before,
        version_after,
        changes: changed,
        added_line_ids,
        removed_line_ids: removed,
        reservations: reservation_changes,
        deliveries_in_progress: deliveries,
        side_effects,
    })
}

// ----------------------------------------------------------- the history

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AmendmentsInput {
    /// Sales order id.
    id: Uuid,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct Amendment {
    pub amendment_no: i32,
    pub version_before: i32,
    pub version_after: i32,
    /// manual, edi, intercompany ...
    pub source: String,
    pub reason: Option<String>,
    /// What changed, as sales_order.amend returned it.
    pub changes: Value,
    /// The order's requested date, ship-to, reference and lines before.
    pub before: Value,
    /// The same after.
    pub after: Value,
    pub amended_by: Uuid,
    pub amended_by_name: Option<String>,
    pub amended_at: erpcraft_kernel::DateTime<erpcraft_kernel::Utc>,
}

pub(crate) struct Amendments;

#[async_trait]
impl Command for Amendments {
    type Input = AmendmentsInput;
    type Output = Vec<Amendment>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "sales_order.amendments",
            "The amendments of a sales order, oldest first: each with its number, the versions \
             of the order before and after, where it came from, why, what changed, and the \
             order's dates, ship-to and lines before and after.",
        )
        .permission("sales_order:read")
        .label("Amendments")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AmendmentsInput) -> Result<Vec<Amendment>> {
        document::header(ctx, SALES_ORDER, input.id).await?;
        Ok(sqlx::query_as(
            "SELECT a.amendment_no, a.version_before, a.version_after, a.source, a.reason,
                    a.changes, a.before, a.after, a.amended_by, u.name AS amended_by_name,
                    a.amended_at
             FROM sales_order_amendment a LEFT JOIN app_user u ON u.id = a.amended_by
             WHERE a.document_id = $1 ORDER BY a.amendment_no",
        )
        .bind(input.id)
        .fetch_all(&mut *ctx.conn)
        .await?)
    }
}
