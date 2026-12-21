//! Amending an approved purchase order.
//!
//! The buying side of `sales_order.amend`: an open purchase order that is
//! not fully received changes in place, under its lock, as one step. What
//! was received or invoiced is never undercut: a line's quantity stays at
//! least what was received and invoiced of it, a line with goods received
//! keeps its price (they were received at it) and its warehouse, and only a
//! line nothing happened to can be removed. The policy
//! `purchase_order.amend` says who may amend what and when; the order's
//! version goes up; the command's event carries the values before and
//! after, and its audit record keeps them. Run as a preview, it reports all
//! of this and keeps none of it.

use std::collections::BTreeSet;

use chrono::NaiveDate;
use erpcraft_kernel::document::{self, DocumentView};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, PgConnection, PolicyPoint, Result,
    async_trait, company, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{OrderLine, PURCHASE_ORDER, order_lines};

pub(crate) const AMEND: &str = "purchase_order.amend";

/// [`AMEND`]: who may amend an approved purchase order, and when.
pub(crate) fn point() -> PolicyPoint {
    PolicyPoint::new(
        AMEND,
        "Asked when an approved purchase order is amended (purchase_order.amend): its \
         quantities, prices, expected date, receiving warehouse or lines change. Unless \
         configured otherwise it is allowed. A company refuses amendments close to the day the \
         goods are expected, for example when `facts.has_expected_date && \
         facts.days_to_expected_date < 2`, asks for approval when the order grows, for example \
         when `facts.increase > 1000`, and can tell where the amendment comes from by \
         `facts.source` (manual, edi, intercompany).",
    )
    .text(
        "source",
        "Where the amendment comes from: manual, edi, intercompany",
    )
    .text("vendor_code", "The vendor's code")
    .number("lines_added", "How many lines the amendment adds")
    .number("lines_removed", "How many lines it removes")
    .number("lines_changed", "How many lines it changes")
    .boolean("quantities_changed", "Whether a line's quantity changes")
    .boolean(
        "prices_changed",
        "Whether a line's price or discount changes",
    )
    .boolean("dates_changed", "Whether the expected date changes")
    .boolean(
        "warehouse_changed",
        "Whether a line is received into another warehouse",
    )
    .boolean(
        "received_any",
        "Whether anything of the order has been received",
    )
    .number(
        "receipts_in_progress",
        "Draft receipts against the order: goods being received",
    )
    .boolean(
        "has_expected_date",
        "Whether the amended order has an expected date",
    )
    .number(
        "days_to_expected_date",
        "Days from today to the amended order's expected date (negative when it is past); 0 \
         when there is none",
    )
    .changes_with_time()
    .number("total_before", "The order's total before, without tax")
    .as_money(Some("currency"))
    .number("total_after", "The order's total after, without tax")
    .as_money(Some("currency"))
    .number("increase", "total_after less total_before")
    .as_money(Some("currency"))
    .text("currency", "The order's currency")
    .refusal("this purchase order may not be amended now")
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AmendInput {
    /// The approved purchase order to amend.
    id: Uuid,
    /// The version of the order the amendment was made against, as it was
    /// read. Refused when the order changed since. Left out: as it is now.
    version: Option<i32>,
    /// When the goods are now expected.
    expected_date: Option<NaiveDate>,
    /// Clear the expected date.
    #[serde(default)]
    clear_expected_date: bool,
    /// The lines to change, remove or add. Lines not named stay as they are.
    #[serde(default)]
    lines: Vec<AmendLine>,
    /// Why the order is amended.
    reason: Option<String>,
    /// Where the amendment comes from: `manual` when left out; `edi`,
    /// `intercompany`. Only the system sets another than `manual`: a
    /// caller is refused.
    source: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AmendLine {
    /// The order line to change or remove. Left out: a line to add.
    id: Option<Uuid>,
    /// Remove the line: only a line nothing was received or invoiced of.
    #[serde(default)]
    remove: bool,
    /// For a line added: the item, with the warehouse it is received into.
    item_id: Option<Uuid>,
    /// The warehouse the goods are received into: another one only for a
    /// line nothing was received of yet.
    warehouse_id: Option<Uuid>,
    /// For a line added that is not stock: a charge.
    charge_id: Option<Uuid>,
    /// For a line added that is not stock and not a charge: the expense
    /// account.
    account_id: Option<Uuid>,
    /// What the line is.
    description: Option<String>,
    /// The new quantity: at least what was received and invoiced of it.
    qty: Option<Decimal>,
    /// For a line added: one of the item's purchase units.
    uom: Option<String>,
    /// The new price per unit: only for a line nothing was received of.
    unit_price: Option<Decimal>,
    /// The new discount in percent.
    discount_percent: Option<Decimal>,
    /// The new discount off the whole line.
    discount_amount: Option<Decimal>,
}

/// One value an amendment changed.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub(crate) struct Change {
    /// `expected_date` for the order; `line` for a line added or removed;
    /// the field's name for a line changed.
    field: String,
    line_id: Option<Uuid>,
    line_no: Option<i32>,
    before: Value,
    after: Value,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct AmendOutput {
    /// The order as amended (as it would be, in a preview).
    order: DocumentView,
    version_before: i32,
    version_after: i32,
    changes: Vec<Change>,
    /// The lines added, in the order they were given.
    added_line_ids: Vec<Uuid>,
    removed_line_ids: Vec<Uuid>,
    /// Draft receipts against the order.
    receipts_in_progress: Vec<Uuid>,
    /// What follows from the amendment that someone may want to act on.
    side_effects: Vec<String>,
}

fn line_error(n: usize, field: Option<&str>, message: impl std::fmt::Display) -> Error {
    Error::line("lines", n, field, message)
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
    let internal = ctx.command != "purchase_order.amend"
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

/// The order's expected date and lines, for the record and the event.
fn record(expected: Option<NaiveDate>, lines: &[OrderLine]) -> Value {
    let lines: Map<String, Value> = lines
        .iter()
        .map(|l| {
            (
                l.id.to_string(),
                json!({
                    "line_no": l.line_no,
                    "item_id": l.item_id,
                    "warehouse_id": l.warehouse_id,
                    "charge_id": l.charge_id,
                    "account_id": l.account_id,
                    "description": l.description,
                    "qty": l.qty,
                    "uom": l.uom,
                    "unit_price": l.unit_price,
                    "discount_percent": l.discount_percent,
                    "discount_amount": l.discount_amount,
                }),
            )
        })
        .collect();
    json!({ "expected_date": expected, "lines": lines })
}

fn flat(record: &Value) -> Value {
    let mut out = Map::new();
    out.insert("expected_date".into(), record["expected_date"].clone());
    for (id, line) in record["lines"].as_object().into_iter().flatten() {
        for (field, value) in line.as_object().into_iter().flatten() {
            out.insert(format!("lines.{id}.{field}"), value.clone());
        }
    }
    Value::Object(out)
}

fn same(a: &Value, b: &Value) -> bool {
    match (document::body::decimal(a), document::body::decimal(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

fn changes(before: &Value, after: &Value) -> Vec<Change> {
    let mut out = vec![];
    if !same(&before["expected_date"], &after["expected_date"]) {
        out.push(Change {
            field: "expected_date".into(),
            line_id: None,
            line_no: None,
            before: before["expected_date"].clone(),
            after: after["expected_date"].clone(),
        });
    }
    let empty = Map::new();
    let old = before["lines"].as_object().unwrap_or(&empty);
    let new = after["lines"].as_object().unwrap_or(&empty);
    let no = |l: &Value| l["line_no"].as_i64().map(|n| n as i32);
    for (id, line) in old {
        match new.get(id) {
            None => out.push(Change {
                field: "line".into(),
                line_id: id.parse().ok(),
                line_no: no(line),
                before: line.clone(),
                after: Value::Null,
            }),
            Some(now) => {
                for (field, value) in line.as_object().into_iter().flatten() {
                    if field != "line_no" && !same(value, &now[field]) {
                        out.push(Change {
                            field: field.clone(),
                            line_id: id.parse().ok(),
                            line_no: no(now),
                            before: value.clone(),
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
                line_no: no(line),
                before: Value::Null,
                after: line.clone(),
            });
        }
    }
    out
}

async fn expected_date(conn: &mut PgConnection, id: Uuid) -> Result<Option<NaiveDate>> {
    Ok(
        sqlx::query_scalar("SELECT expected_date FROM purchase_order WHERE document_id = $1")
            .bind(id)
            .fetch_one(&mut *conn)
            .await?,
    )
}

pub(crate) struct Amend;

#[async_trait]
impl Command for Amend {
    type Input = AmendInput;
    type Output = AmendOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            AMEND,
            "Amend an approved purchase order that is not fully received: change line \
             quantities, prices of lines nothing was received of, the expected date, the \
             warehouse a line is received into, and add or remove lines. Lines not named stay \
             as they are. What was received or invoiced is never undercut. The amendment goes \
             to the policy purchase_order.amend. Returns what changed and the draft receipts \
             against the order; run it as a preview to see that without keeping it. The order's \
             version goes up.",
        )
        .permission("purchase_order:amend")
        .from_states(&["open"])
        .label("Amend")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AmendInput) -> Result<AmendOutput> {
        amend(ctx, input).await
    }
}

async fn amend(ctx: &mut Ctx<'_>, input: AmendInput) -> Result<AmendOutput> {
    let mut order = document::lock(ctx, PURCHASE_ORDER, input.id, "amend").await?;
    if order.status != "open" {
        return Err(Error::state(format!(
            "a {} purchase order cannot be amended: only an approved order that is not fully \
             received is",
            order.status
        )));
    }
    if let Some(version) = input.version
        && version != order.version
    {
        return Err(Error::stale(format!(
            "the purchase order changed after version {version} was read; it is now at version \
             {}",
            order.version
        )));
    }
    let source = source_of(ctx, input.source.as_deref())?;
    // The reason is kept with the command's record (its input).
    if input
        .reason
        .as_deref()
        .is_some_and(|r| r.trim().chars().count() > 500)
    {
        return Err(Error::validation("a reason is at most 500 characters").with_field("reason"));
    }
    let lines = order_lines(&mut *ctx.conn, order.id).await?;
    let stock: Vec<&OrderLine> = lines.iter().filter(|l| l.item_id.is_some()).collect();
    if !stock.is_empty() && stock.iter().all(|l| l.qty_received >= l.qty) {
        return Err(Error::state(
            "everything on this purchase order has been received: it is no longer amended",
        ));
    }
    let expected = expected_date(&mut *ctx.conn, order.id).await?;
    let before = record(expected, &lines);
    let version_before = order.version;
    let total_before = document::body::decimal(&order.summary["total_net"]).unwrap_or_default();
    let (vendor_id, vendor_code, currency): (Uuid, String, String) = sqlx::query_as(
        "SELECT v.id, v.code, COALESCE(o.currency, c.base_currency)
         FROM purchase_order o JOIN vendor v ON v.id = o.vendor_id
         JOIN company c ON c.id = $2 WHERE o.document_id = $1",
    )
    .bind(order.id)
    .bind(order.company_id)
    .fetch_one(&mut *ctx.conn)
    .await?;

    // Opened for this one change, under its row lock.
    sqlx::query("UPDATE document SET locked = false WHERE id = $1")
        .bind(order.id)
        .execute(&mut *ctx.conn)
        .await?;
    let new_expected = if input.clear_expected_date {
        None
    } else {
        input.expected_date.or(expected)
    };
    sqlx::query("UPDATE purchase_order SET expected_date = $2 WHERE document_id = $1")
        .bind(order.id)
        .bind(new_expected)
        .execute(&mut *ctx.conn)
        .await?;
    let mut named = BTreeSet::new();
    let mut removed = vec![];
    let mut added = vec![];
    let mut next_no = lines.iter().map(|l| l.line_no).max().unwrap_or(0);
    let mut warehouses = vec![];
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
            if patch.item_id.is_some() != patch.warehouse_id.is_some() {
                return Err(line_error(
                    n,
                    Some("warehouse_id"),
                    "a stock line names both its item and its warehouse",
                ));
            }
            let (uom, factor) = match patch.item_id {
                Some(item) => {
                    let (uom, factor) = erpcraft_stock::units::unit(
                        &mut *ctx.conn,
                        item,
                        patch.uom.as_deref(),
                        erpcraft_stock::units::Purpose::Purchase,
                    )
                    .await
                    .map_err(|e| e.with_line("lines", n))?;
                    erpcraft_stock::units::to_stock_or(qty, factor, &uom)
                        .map_err(|e| e.with_line("lines", n))?;
                    (Some(uom), factor)
                }
                None => (
                    patch
                        .uom
                        .as_deref()
                        .map(str::trim)
                        .filter(|u| !u.is_empty())
                        .map(str::to_owned),
                    Decimal::ONE,
                ),
            };
            let mut price = patch.unit_price;
            let mut discount = patch.discount_percent;
            if price.is_none()
                && let Some(item) = patch.item_id
            {
                let proposal = erpcraft_pricing::propose(
                    &mut *ctx.conn,
                    &erpcraft_pricing::Query {
                        company_id: order.company_id,
                        side: erpcraft_pricing::Side::Purchase,
                        party_id: vendor_id,
                        item_id: item,
                        qty,
                        uom: uom.clone(),
                        factor,
                        currency: currency.clone(),
                        date: order.doc_date,
                    },
                )
                .await?;
                price = proposal.as_ref().and_then(|p| p.unit_price);
                if discount.is_none() {
                    discount = proposal.and_then(|p| p.discount_percent);
                }
            }
            let Some(price) = price else {
                return Err(line_error(
                    n,
                    Some("unit_price"),
                    "give a unit price: no price list has one for this line",
                ));
            };
            erpcraft_tax::lines::check_line(
                ctx,
                order.company_id,
                n,
                patch.item_id.is_some(),
                patch.charge_id,
                patch.account_id,
                qty,
                price,
                discount,
                patch.discount_amount,
            )
            .await?;
            warehouses.extend(patch.warehouse_id);
            next_no += 1;
            let id = erpcraft_kernel::new_id();
            sqlx::query(
                "INSERT INTO purchase_order_line (id, document_id, line_no, item_id, warehouse_id,
                     qty, unit_price, charge_id, account_id, description, discount_percent,
                     discount_amount, uom, factor)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NULLIF(trim($10), ''), $11, $12,
                         $13, $14)",
            )
            .bind(id)
            .bind(order.id)
            .bind(next_no)
            .bind(patch.item_id)
            .bind(patch.warehouse_id)
            .bind(qty)
            .bind(price)
            .bind(patch.charge_id)
            .bind(patch.account_id)
            .bind(&patch.description)
            .bind(erpcraft_tax::lines::no_zero(discount))
            .bind(erpcraft_tax::lines::no_zero(patch.discount_amount))
            .bind(uom)
            .bind(factor)
            .execute(&mut *ctx.conn)
            .await?;
            added.push(id);
            continue;
        };
        if !named.insert(id) {
            return Err(line_error(n, Some("id"), "a line can be named only once"));
        }
        let Some(line) = lines.iter().find(|l| l.id == id) else {
            return Err(line_error(
                n,
                Some("id"),
                "this is not a line of the purchase order",
            ));
        };
        let received = line.item_id.is_some() && !(line.qty_received + line.qty_returned).is_zero();
        if patch.remove {
            if received || !line.qty_invoiced.is_zero() || !line.qty_credited.is_zero() {
                return Err(line_error(
                    n,
                    Some("remove"),
                    format_args!(
                        "line {} has been received or invoiced: it stays; lower its quantity to \
                         what was received instead",
                        line.line_no
                    ),
                ));
            }
            removed.push(id);
            continue;
        }
        for (field, given, current) in [
            ("item_id", patch.item_id, line.item_id),
            ("charge_id", patch.charge_id, line.charge_id),
            ("account_id", patch.account_id, line.account_id),
        ] {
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
        let qty = patch.qty.unwrap_or(line.qty);
        if qty <= Decimal::ZERO {
            return Err(line_error(
                n,
                Some("qty"),
                "a quantity is above zero; remove the line to order none",
            ));
        }
        let floor = if line.item_id.is_some() {
            line.qty_received.max(line.qty_invoiced)
        } else {
            line.qty_invoiced
        };
        if qty < floor {
            return Err(line_error(
                n,
                Some("qty"),
                format_args!(
                    "line {} is down to {}, less than the {} received or invoiced of it",
                    line.line_no,
                    qty.normalize(),
                    floor.normalize()
                ),
            ));
        }
        line.in_stock_units(qty, n as i32)?;
        let price = patch.unit_price.unwrap_or(line.unit_price);
        let discount = patch.discount_percent.or(line.discount_percent);
        let discount_amount = patch.discount_amount.or(line.discount_amount);
        let repriced = price != line.unit_price
            || discount != line.discount_percent
            || discount_amount != line.discount_amount;
        if repriced && (received || !line.qty_invoiced.is_zero()) {
            return Err(line_error(
                n,
                Some("unit_price"),
                format_args!(
                    "goods of line {} were received or invoiced at its price: it keeps it",
                    line.line_no
                ),
            ));
        }
        let warehouse = patch.warehouse_id.or(line.warehouse_id);
        if warehouse != line.warehouse_id {
            if line.item_id.is_none() {
                return Err(line_error(
                    n,
                    Some("warehouse_id"),
                    "a line that is not stock is received into no warehouse",
                ));
            }
            if received {
                return Err(line_error(
                    n,
                    Some("warehouse_id"),
                    format_args!(
                        "goods of line {} were received already: add a line for the rest into \
                         the other warehouse",
                        line.line_no
                    ),
                ));
            }
            warehouses.extend(warehouse);
        }
        erpcraft_tax::lines::check_line(
            ctx,
            order.company_id,
            n,
            line.item_id.is_some(),
            line.charge_id,
            line.account_id,
            qty,
            price,
            discount,
            discount_amount,
        )
        .await?;
        sqlx::query(
            "UPDATE purchase_order_line SET qty = $2, unit_price = $3, discount_percent = $4,
                 discount_amount = $5, warehouse_id = $6,
                 description = COALESCE(NULLIF(trim($7), ''), description)
             WHERE id = $1",
        )
        .bind(id)
        .bind(qty)
        .bind(price)
        .bind(erpcraft_tax::lines::no_zero(discount))
        .bind(erpcraft_tax::lines::no_zero(discount_amount))
        .bind(warehouse)
        .bind(&patch.description)
        .execute(&mut *ctx.conn)
        .await?;
    }
    if !company::owns_all(&mut *ctx.conn, "warehouse", &warehouses, order.company_id).await? {
        return Err(Error::validation(
            "every line needs a warehouse of the document's company",
        ));
    }
    let receipts: Vec<Uuid> = sqlx::query_scalar(
        "SELECT d.id FROM purchase_receipt r JOIN document d ON d.id = r.document_id
         WHERE r.purchase_order_id = $1 AND d.status = 'draft' ORDER BY d.created_at, d.id",
    )
    .bind(order.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if !removed.is_empty() {
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM purchase_receipt_line WHERE order_line_id = ANY($1)",
        )
        .bind(&removed)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if held > 0 {
            return Err(Error::state(
                "a line to remove is on a draft receipt: change or delete the receipt first",
            ));
        }
        sqlx::query("DELETE FROM purchase_order_line WHERE id = ANY($1)")
            .bind(&removed)
            .execute(&mut *ctx.conn)
            .await?;
    }
    let after_lines = order_lines(&mut *ctx.conn, order.id).await?;
    if after_lines.is_empty() {
        return Err(Error::validation(
            "a purchase order needs at least one line",
        ));
    }
    let after = record(new_expected, &after_lines);
    let changed = changes(&before, &after);
    if changed.is_empty() {
        // Nothing to keep: the order is as it was, locked again.
        sqlx::query("UPDATE document SET locked = true WHERE id = $1")
            .bind(order.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.no_change();
        let version = order.version;
        return Ok(AmendOutput {
            order: document::view(ctx, order).await?,
            version_before: version,
            version_after: version,
            changes: vec![],
            added_line_ids: vec![],
            removed_line_ids: vec![],
            receipts_in_progress: receipts,
            side_effects: vec![],
        });
    }
    // What the price lists propose now is kept for every stock line (while
    // the order is open for the change), and the lines added, or whose
    // quantity, price or discount changed, go to the price override policy
    // below, as at approval: an amendment is no way around it.
    let mut proposals = vec![];
    for line in &after_lines {
        let Some(item) = line.item_id else { continue };
        if let Some(p) = erpcraft_pricing::propose(
            &mut *ctx.conn,
            &erpcraft_pricing::Query {
                company_id: order.company_id,
                side: erpcraft_pricing::Side::Purchase,
                party_id: vendor_id,
                item_id: item,
                qty: line.qty,
                uom: line.uom.clone(),
                factor: line.factor,
                currency: currency.clone(),
                date: order.doc_date,
            },
        )
        .await?
        {
            proposals.push((line.id, p));
        }
    }
    erpcraft_pricing::keep(&mut *ctx.conn, order.id, &proposals).await?;
    order = sqlx::query_as(
        "UPDATE document SET locked = true, version = version + 1, updated_at = now()
         WHERE id = $1 RETURNING *",
    )
    .bind(order.id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    document::refresh_summary(ctx, &mut order).await?;
    let total_after = document::body::decimal(&order.summary["total_net"]).unwrap_or_default();

    let priced: BTreeSet<Uuid> = added
        .iter()
        .copied()
        .chain(
            changed
                .iter()
                .filter(|c| {
                    ["qty", "unit_price", "discount_percent", "discount_amount"]
                        .contains(&c.field.as_str())
                })
                .filter_map(|c| c.line_id),
        )
        .collect();
    let checked: Vec<OrderLine> = after_lines
        .iter()
        .filter(|l| priced.contains(&l.id))
        .cloned()
        .collect();
    let prices = crate::price_lines(&mut *ctx.conn, &checked).await?;
    erpcraft_pricing::check(
        ctx,
        order.company_id,
        order.id,
        erpcraft_pricing::Side::Purchase,
        &prices,
    )
    .await?;

    let field_changed = |names: &[&str]| {
        changed
            .iter()
            .any(|c| c.line_id.is_some() && names.contains(&c.field.as_str()))
    };
    let lines_changed: BTreeSet<Uuid> = changed
        .iter()
        .filter(|c| c.field != "line")
        .filter_map(|c| c.line_id)
        .collect();
    let today = erpcraft_kernel::Utc::now().date_naive();
    let shown = |d: Decimal| d.normalize().to_string();
    ctx.decide(
        AMEND,
        order.company_id,
        json!({
            "source": source,
            "vendor_code": vendor_code,
            "lines_added": added.len(),
            "lines_removed": removed.len(),
            "lines_changed": lines_changed.len(),
            "quantities_changed": field_changed(&["qty"]),
            "prices_changed": field_changed(&["unit_price", "discount_percent", "discount_amount"]),
            "dates_changed": changed.iter().any(|c| c.field == "expected_date"),
            "warehouse_changed": field_changed(&["warehouse_id"]),
            "received_any": lines
                .iter()
                .any(|l| l.item_id.is_some() && !(l.qty_received + l.qty_returned).is_zero()),
            "receipts_in_progress": receipts.len(),
            "has_expected_date": new_expected.is_some(),
            "days_to_expected_date": new_expected.map(|d| (d - today).num_days()).unwrap_or(0),
            "total_before": shown(total_before),
            "total_after": shown(total_after),
            "increase": shown(total_after - total_before),
            "currency": currency,
        }),
    )
    .await?;
    let mut side_effects = vec![];
    if !receipts.is_empty() && field_changed(&["qty", "warehouse_id"]) {
        side_effects.push(format!(
            "{} draft receipt(s) against the order were drafted before the amendment: check \
             them against it.",
            receipts.len()
        ));
    }
    ctx.note_change(PURCHASE_ORDER, order.id, &flat(&before), &flat(&after));
    let version_after = order.version;
    Ok(AmendOutput {
        order: document::view(ctx, order).await?,
        version_before,
        version_after,
        changes: changed,
        added_line_ids: added,
        removed_line_ids: removed,
        receipts_in_progress: receipts,
        side_effects,
    })
}
