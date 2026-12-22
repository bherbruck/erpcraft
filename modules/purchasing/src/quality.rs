//! Quality-adjusted receipts. Goods are often paid for by what they turn
//! out to be, not by what they weigh: a reading of moisture, of a
//! component, of a grade or of foreign matter takes part of the quantity
//! off (shrink) and moves the price (a discount or a premium).
//!
//! - A **discount schedule** is data: one attribute, a table of steps, and
//!   whom it is for (an item, a vendor, an agreement, or everyone). A
//!   stepped schedule gives the step's shrink and price adjustment as they
//!   are; a linear one gives them per increment of the value beyond the
//!   step's start ("per point over 15"), or below its end for an attribute
//!   where less is worse. A step can refuse the goods outright.
//! - A receipt line that carries what was measured (`measured_qty` and
//!   `measures`) has its quantity worked out when the receipt is saved:
//!   the quantity measured less the shrinks. That net payable quantity is
//!   what is booked to stock. The price adjustments become the line's
//!   adjustments, part of what the goods are received for, and the vendor
//!   invoice drafted from the order (`purchase_order.invoice`) charges
//!   them.
//! - The policy point `purchase_receipt.handling_shrink` sets a further
//!   shrink, by value rule, for whatever the schedules do not cover: the
//!   loss in handling a company takes off every measured receipt.

use std::collections::BTreeMap;

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, PolicyPoint, Result, async_trait, round_money, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// The policy point of the handling shrink.
pub(crate) const HANDLING_SHRINK: &str = "purchase_receipt.handling_shrink";

/// Most attributes one line may carry.
const MAX_MEASURES: usize = 50;

pub(crate) fn entities() -> Vec<EntityMeta> {
    let company = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .required()
            .immutable()
    };
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    vec![
        EntityMeta::new("discount_schedule", "Discount schedule")
            .field(company())
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(
                FieldMeta::new("attribute", "Attribute", FieldType::Text)
                    .required()
                    .help(
                        "The attribute measured, by its key (lower case, digits and _), as a \
                         receipt line's measures and a scale ticket's readings name it.",
                    ),
            )
            .field(
                FieldMeta::new(
                    "method",
                    "Method",
                    FieldType::options(&["stepped", "linear"]),
                )
                .help(
                    "stepped: the step a value falls in gives its shrink and price adjustment \
                     as they are. linear: they are per increment beyond the step's start \
                     (basis over) or below its end (basis under). Stepped when left out.",
                ),
            )
            .field(
                FieldMeta::new("basis", "Basis", FieldType::options(&["over", "under"])).help(
                    "For linear: count increments over the step's start (more is worse) or \
                     under its end (less is worse). Over when left out.",
                ),
            )
            .field(
                FieldMeta::new("increment", "Increment", FieldType::Decimal)
                    .rate(6)
                    .help("For linear: the size of one increment; 1 (per point) when left out."),
            )
            .field(
                FieldMeta::new(
                    "rounding",
                    "Rounding",
                    FieldType::options(&["exact", "up", "down"]),
                )
                .help(
                    "For linear: a part of an increment counts as it is (exact), as a whole \
                     (up) or not at all (down). Exact when left out.",
                ),
            )
            .field(
                FieldMeta::new("item_id", "Item", FieldType::link("item"))
                    .help("Only for this item; every item when empty."),
            )
            .field(
                FieldMeta::new("vendor_id", "Vendor", FieldType::link("vendor"))
                    .help("Only for this vendor; every vendor when empty."),
            )
            .field(
                FieldMeta::new("agreement_ref", "Agreement", FieldType::Text).help(
                    "Only for goods delivered on this agreement (a contract), by its reference; any when \
                     empty.",
                ),
            )
            .field(
                FieldMeta::new("charge_id", "Charge", FieldType::link("charge"))
                    .help("The charge its price adjustments are reported as."),
            )
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name", "attribute"])
            .active_field("active")
            .company_field("company_id"),
        EntityMeta::new("discount_schedule_step", "Discount schedule step")
            .field(
                FieldMeta::new(
                    "schedule_id",
                    "Schedule",
                    FieldType::link("discount_schedule"),
                )
                .required()
                .immutable(),
            )
            .field(
                FieldMeta::new("company_id", "Company", FieldType::link("company"))
                    .immutable()
                    .help("The schedule's company; filled in from it."),
            )
            .field(
                FieldMeta::new("from_value", "Above", FieldType::Decimal)
                    .rate(6)
                    .help("Values above this; no lower end when empty."),
            )
            .field(
                FieldMeta::new("to_value", "Up to", FieldType::Decimal)
                    .rate(6)
                    .help("Values up to and including this; no upper end when empty."),
            )
            .field(
                FieldMeta::new("shrink_percent", "Shrink %", FieldType::Decimal)
                    .percent(4)
                    .help(
                        "Percent of the quantity measured not paid for; for linear, per \
                         increment.",
                    ),
            )
            .field(
                FieldMeta::new("price_adjustment", "Price adjustment", FieldType::Decimal)
                    .unit_price()
                    .help(
                        "Added to the price per unit of the order line: below zero a discount, \
                         above zero a premium; for linear, per increment.",
                    ),
            )
            .field(
                FieldMeta::new("refuse", "Refuse", FieldType::Bool)
                    .help("Goods measured in this step are not accepted."),
            )
            .field(created())
            .order_by(&["schedule_id", "from_value"])
            .child_of("discount_schedule", "schedule_id")
            .company_field("company_id"),
    ]
}

pub(crate) fn points() -> Vec<PolicyPoint> {
    vec![
        PolicyPoint::new(
            HANDLING_SHRINK,
            "Asked for every purchase receipt line that carries what was measured, when the \
             receipt is saved: what percent of the quantity measured is taken off for handling, \
             beside what the discount schedules take off? Unless configured otherwise, none. A \
             company sets it with value rules, for example `0.5` when \
             `facts.item_code == 'BULK1'`.",
        )
        .text("vendor_code", "The order's vendor")
        .text("item_code", "The item received")
        .number(
            "measured_qty",
            "The quantity measured, in the order line's unit",
        )
        .as_quantity()
        .yields_percent("0"),
    ]
}

/// A schedule as it is evaluated.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Schedule {
    pub id: Uuid,
    pub code: String,
    pub attribute: String,
    pub method: String,
    pub basis: String,
    pub increment: Decimal,
    pub rounding: String,
    pub charge_id: Option<Uuid>,
}

/// A step of a schedule.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Step {
    pub from_value: Option<Decimal>,
    pub to_value: Option<Decimal>,
    pub shrink_percent: Decimal,
    pub price_adjustment: Decimal,
    pub refuse: bool,
}

/// What a schedule makes of one value: a shrink percent and a price
/// adjustment per unit; `None` when no step holds the value.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    None,
    Refused,
    Adjust { shrink: Decimal, price: Decimal },
}

/// Evaluate a schedule's steps for `value`. The first step, by its start,
/// that holds the value applies.
pub(crate) fn evaluate(schedule: &Schedule, steps: &[Step], value: Decimal) -> Result<Outcome> {
    let mut steps: Vec<&Step> = steps.iter().collect();
    steps.sort_by_key(|s| s.from_value);
    let Some(step) = steps.into_iter().find(|s| {
        s.from_value.is_none_or(|from| value > from) && s.to_value.is_none_or(|to| value <= to)
    }) else {
        return Ok(Outcome::None);
    };
    if step.refuse {
        return Ok(Outcome::Refused);
    }
    if schedule.method != "linear" {
        return Ok(Outcome::Adjust {
            shrink: step.shrink_percent,
            price: step.price_adjustment,
        });
    }
    let distance = if schedule.basis == "under" {
        step.to_value.map(|to| to - value)
    } else {
        step.from_value.map(|from| value - from)
    }
    .ok_or_else(|| {
        Error::validation(format!(
            "a step of the linear discount schedule {} has no {} to count increments from",
            schedule.code,
            if schedule.basis == "under" {
                "end"
            } else {
                "start"
            }
        ))
    })?;
    let raw = distance / schedule.increment;
    let increments = match schedule.rounding.as_str() {
        "up" => raw.ceil(),
        "down" => raw.floor(),
        _ => raw,
    };
    Ok(Outcome::Adjust {
        shrink: (step.shrink_percent * increments).round_dp(4),
        price: (step.price_adjustment * increments).round_dp(6),
    })
}

/// What a measured line comes to.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct Evaluated {
    /// The quantity measured.
    pub measured_qty: Decimal,
    /// What is paid for and booked to stock: the quantity measured less
    /// the shrinks.
    pub qty: Decimal,
    /// The adjustments, one per schedule that applied and one for the
    /// handling shrink.
    pub adjustments: Vec<Adjustment>,
}

/// One adjustment of a measured line.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Adjustment {
    /// `schedule` or `handling`.
    pub kind: String,
    pub schedule_id: Option<Uuid>,
    pub schedule_code: Option<String>,
    pub attribute: Option<String>,
    pub measured: Option<Decimal>,
    /// Percent of the quantity measured taken off.
    pub shrink_percent: Decimal,
    pub shrink_qty: Decimal,
    /// Per unit of the order line, added to its price.
    pub price_adjustment: Decimal,
    /// The price adjustment on the net quantity, in the order's currency.
    pub amount: Decimal,
    pub charge_id: Option<Uuid>,
}

/// Whom the goods are for, to pick the schedules.
pub(crate) struct For {
    pub company_id: Uuid,
    pub item_id: Option<Uuid>,
    pub vendor_id: Option<Uuid>,
    pub agreement_ref: Option<String>,
}

/// The schedule of each attribute that applies to goods `of`: the most
/// specific active one (an agreement, then a vendor and item, an item, a
/// vendor, everyone), by code among equals.
async fn schedules(
    conn: &mut PgConnection,
    of: &For,
    attributes: &[String],
) -> Result<BTreeMap<String, (Schedule, Vec<Step>)>> {
    let found: Vec<Schedule> = sqlx::query_as(
        "SELECT DISTINCT ON (attribute) id, code, attribute, method, basis, increment, rounding,
                charge_id
         FROM discount_schedule
         WHERE company_id = $1 AND active AND attribute = ANY($2)
           AND (item_id IS NULL OR item_id = $3)
           AND (vendor_id IS NULL OR vendor_id = $4)
           AND (agreement_ref IS NULL OR agreement_ref = $5)
         ORDER BY attribute,
                  (agreement_ref IS NOT NULL) DESC, (item_id IS NOT NULL) DESC,
                  (vendor_id IS NOT NULL) DESC, code",
    )
    .bind(of.company_id)
    .bind(attributes)
    .bind(of.item_id)
    .bind(of.vendor_id)
    .bind(&of.agreement_ref)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = BTreeMap::new();
    for schedule in found {
        let steps: Vec<Step> = sqlx::query_as(
            "SELECT from_value, to_value, shrink_percent, price_adjustment, refuse
             FROM discount_schedule_step WHERE schedule_id = $1
             ORDER BY from_value NULLS FIRST, id",
        )
        .bind(schedule.id)
        .fetch_all(&mut *conn)
        .await?;
        out.insert(schedule.attribute.clone(), (schedule, steps));
    }
    Ok(out)
}

/// Check the measures of a line: keys as schedules name attributes, not
/// too many.
pub(crate) fn check_measures(measures: &BTreeMap<String, Decimal>) -> Result<()> {
    if measures.len() > MAX_MEASURES {
        return Err(Error::field(
            "measures",
            format!("at most {MAX_MEASURES} attributes"),
        ));
    }
    for key in measures.keys() {
        let ok = key.len() <= 63
            && key.starts_with(|c: char| c.is_ascii_lowercase())
            && key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !ok {
            return Err(Error::field(
                "measures",
                format!("'{key}' is not an attribute key: lower case, digits and _"),
            ));
        }
    }
    Ok(())
}

/// Work out a measured line: the schedules for its measures, then the
/// handling shrink `handling` (a percent). `decimals` are the order
/// currency's, for the amounts.
pub(crate) async fn work_out(
    conn: &mut PgConnection,
    of: &For,
    measured_qty: Decimal,
    measures: &BTreeMap<String, Decimal>,
    handling: Decimal,
    decimals: u32,
) -> Result<Evaluated> {
    if measured_qty <= Decimal::ZERO {
        return Err(Error::field("measured_qty", "must be more than zero"));
    }
    check_measures(measures)?;
    let attributes: Vec<String> = measures.keys().cloned().collect();
    let found = schedules(conn, of, &attributes).await?;
    let mut adjustments = vec![];
    for (attribute, value) in measures {
        let Some((schedule, steps)) = found.get(attribute) else {
            continue;
        };
        match evaluate(schedule, steps, *value)? {
            Outcome::None => {}
            Outcome::Refused => {
                return Err(Error::validation(format!(
                    "goods measured at {attribute} {} are not accepted (discount schedule {})",
                    value.normalize(),
                    schedule.code
                ))
                .with_field("measures"));
            }
            Outcome::Adjust { shrink, price } => {
                if shrink.is_zero() && price.is_zero() {
                    continue;
                }
                adjustments.push(Adjustment {
                    kind: "schedule".into(),
                    schedule_id: Some(schedule.id),
                    schedule_code: Some(schedule.code.clone()),
                    attribute: Some(attribute.clone()),
                    measured: Some(*value),
                    shrink_percent: shrink,
                    shrink_qty: Decimal::ZERO,
                    price_adjustment: price,
                    amount: Decimal::ZERO,
                    charge_id: schedule.charge_id,
                });
            }
        }
    }
    if handling < Decimal::ZERO || handling > Decimal::ONE_HUNDRED {
        return Err(Error::validation(
            "the handling shrink of the company's policy is from 0 to 100 percent",
        ));
    }
    if !handling.is_zero() {
        adjustments.push(Adjustment {
            kind: "handling".into(),
            schedule_id: None,
            schedule_code: None,
            attribute: None,
            measured: None,
            shrink_percent: handling,
            shrink_qty: Decimal::ZERO,
            price_adjustment: Decimal::ZERO,
            amount: Decimal::ZERO,
            charge_id: None,
        });
    }
    // Shrinks add up, each a percent of the quantity measured.
    let mut qty = measured_qty;
    for a in &mut adjustments {
        a.shrink_qty = (measured_qty * a.shrink_percent / Decimal::ONE_HUNDRED).round_dp(6);
        qty -= a.shrink_qty;
    }
    if qty <= Decimal::ZERO {
        return Err(Error::validation(
            "the shrinks take off everything measured: nothing is left to receive",
        )
        .with_field("measures"));
    }
    for a in &mut adjustments {
        a.amount = round_money(a.price_adjustment * qty, decimals);
    }
    Ok(Evaluated {
        measured_qty,
        qty,
        adjustments,
    })
}

/// Keep a line's adjustments.
pub(crate) async fn save(
    conn: &mut PgConnection,
    document_id: Uuid,
    line_id: Uuid,
    line_no: i32,
    adjustments: &[Adjustment],
) -> Result<()> {
    for a in adjustments {
        sqlx::query(
            "INSERT INTO purchase_receipt_adjustment (id, document_id, line_id, line_no, kind,
                 schedule_id, attribute, measured, shrink_percent, shrink_qty, price_adjustment,
                 amount, charge_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(erpcraft_kernel::new_id())
        .bind(document_id)
        .bind(line_id)
        .bind(line_no)
        .bind(&a.kind)
        .bind(a.schedule_id)
        .bind(&a.attribute)
        .bind(a.measured)
        .bind(a.shrink_percent)
        .bind(a.shrink_qty)
        .bind(a.price_adjustment)
        .bind(a.amount)
        .bind(a.charge_id)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// The adjustments of a receipt, as its body shows them.
pub(crate) async fn attach(
    conn: &mut PgConnection,
    document_id: Uuid,
    body: &mut Value,
) -> Result<()> {
    #[derive(sqlx::FromRow, Serialize)]
    struct Row {
        id: Uuid,
        line_no: i32,
        kind: String,
        schedule_id: Option<Uuid>,
        attribute: Option<String>,
        measured: Option<Decimal>,
        shrink_percent: Decimal,
        shrink_qty: Decimal,
        price_adjustment: Decimal,
        amount: Decimal,
        charge_id: Option<Uuid>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, line_no, kind, schedule_id, attribute, measured, shrink_percent, shrink_qty,
                price_adjustment, amount, charge_id
         FROM purchase_receipt_adjustment WHERE document_id = $1
         ORDER BY line_no, kind DESC, attribute",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    body["adjustments"] = json!(
        rows.iter()
            .enumerate()
            .map(|(n, r)| {
                let mut row = json!(r);
                row["receipt_line_no"] = json!(r.line_no);
                row["line_no"] = json!(n + 1);
                row
            })
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// The adjustment amount of each line of a receipt, by line id.
pub(crate) async fn amounts(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<BTreeMap<Uuid, Decimal>> {
    let rows: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT line_id, sum(amount) FROM purchase_receipt_adjustment
         WHERE document_id = $1 GROUP BY line_id",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The adjustments still to be invoiced on an order line: those of the
/// goods of its posted receipts that are not yet invoiced. Invoices take
/// the goods received first to last, so the `invoiced` quantity clears the
/// earliest receipts' adjustments and what is left is that of the later
/// ones: a receipt adjusted and invoiced does not lend its adjustment to
/// one received after it. When less is open than the receipts not yet
/// invoiced hold (goods returned), the open quantity takes its share.
pub(crate) async fn open_amount(
    conn: &mut PgConnection,
    order_line_id: Uuid,
    invoiced: Decimal,
    open_qty: Decimal,
    decimals: u32,
) -> Result<Decimal> {
    // Each posted receipt line on the order line with its adjustments,
    // first received first.
    let rows: Vec<(Decimal, Option<Decimal>)> = sqlx::query_as(
        "SELECT l.qty, (SELECT sum(a.amount) FROM purchase_receipt_adjustment a
                        WHERE a.line_id = l.id)
         FROM purchase_receipt_line l JOIN document d ON d.id = l.document_id
         WHERE l.order_line_id = $1 AND d.status = 'posted'
         ORDER BY d.doc_date, d.created_at, d.id, l.line_no",
    )
    .bind(order_line_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut skip = invoiced.max(Decimal::ZERO);
    let mut tail = Decimal::ZERO;
    let mut amount = Decimal::ZERO;
    for (qty, adjusted) in rows {
        if qty <= Decimal::ZERO {
            continue;
        }
        let covered = skip.min(qty);
        skip -= covered;
        let left = qty - covered;
        tail += left;
        if let Some(adjusted) = adjusted
            && !left.is_zero()
        {
            amount += adjusted * left / qty;
        }
    }
    if amount.is_zero() || tail <= Decimal::ZERO || open_qty <= Decimal::ZERO {
        return Ok(Decimal::ZERO);
    }
    if open_qty < tail {
        amount = amount * open_qty / tail;
    }
    Ok(round_money(amount, decimals))
}

// ----------------------------------------------------------- evaluate

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvaluateInput {
    /// The company whose schedules apply.
    company_id: Uuid,
    /// The item measured; schedules for any item only when omitted.
    item_id: Option<Uuid>,
    /// The vendor; schedules for any vendor only when omitted.
    vendor_id: Option<Uuid>,
    /// The agreement (a contract) the goods are delivered on, by its reference.
    agreement_ref: Option<String>,
    /// The quantity measured.
    measured_qty: Decimal,
    /// The attributes measured, by key: `{"moisture": 15.4}`.
    #[serde(default)]
    measures: BTreeMap<String, Decimal>,
    /// The currency the amounts are in, for their decimals; the company's
    /// when omitted.
    currency: Option<String>,
}

/// Work out what the company's discount schedules make of measured goods,
/// without receiving anything.
pub struct Evaluate;

#[async_trait]
impl Command for Evaluate {
    type Input = EvaluateInput;
    type Output = Evaluated;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "discount_schedule.evaluate",
            "Work out what the company's discount schedules make of goods measured: the \
             quantity paid for after shrink, and the price adjustments per unit and in all \
             (premiums above zero, discounts below), schedule by schedule. Nothing is \
             received; a receipt line with the same measures comes to the same, plus the \
             company's handling shrink. Takes discount_schedule:read.",
        )
        .permission("discount_schedule:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: EvaluateInput) -> Result<Evaluated> {
        ctx.require("discount_schedule:read", input.company_id)?;
        let currency = match input.currency {
            Some(c) => c,
            None => {
                erpcraft_kernel::company::base_currency(&mut *ctx.conn, input.company_id).await?
            }
        };
        let decimals = erpcraft_gl::currency_decimals(&mut *ctx.conn, &currency)
            .await
            .map_err(|e| e.with_field("currency"))?;
        work_out(
            &mut *ctx.conn,
            &For {
                company_id: input.company_id,
                item_id: input.item_id,
                vendor_id: input.vendor_id,
                agreement_ref: input.agreement_ref,
            },
            input.measured_qty,
            &input.measures,
            Decimal::ZERO,
            decimals,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn schedule(method: &str, basis: &str, rounding: &str, increment: &str) -> Schedule {
        Schedule {
            id: Uuid::nil(),
            code: "S".into(),
            attribute: "moisture".into(),
            method: method.into(),
            basis: basis.into(),
            increment: d(increment),
            rounding: rounding.into(),
            charge_id: None,
        }
    }

    fn step(from: Option<&str>, to: Option<&str>, shrink: &str, price: &str) -> Step {
        Step {
            from_value: from.map(d),
            to_value: to.map(d),
            shrink_percent: d(shrink),
            price_adjustment: d(price),
            refuse: false,
        }
    }

    #[test]
    fn stepped_takes_the_step_holding_the_value() {
        let s = schedule("stepped", "over", "exact", "1");
        let steps = [
            step(Some("15"), Some("15.5"), "1", "-0.02"),
            step(Some("15.5"), Some("16"), "2", "-0.04"),
        ];
        assert_eq!(evaluate(&s, &steps, d("15")).unwrap(), Outcome::None);
        assert_eq!(
            evaluate(&s, &steps, d("15.5")).unwrap(),
            Outcome::Adjust {
                shrink: d("1"),
                price: d("-0.02")
            }
        );
        assert_eq!(
            evaluate(&s, &steps, d("15.6")).unwrap(),
            Outcome::Adjust {
                shrink: d("2"),
                price: d("-0.04")
            }
        );
        assert_eq!(evaluate(&s, &steps, d("16.1")).unwrap(), Outcome::None);
    }

    #[test]
    fn linear_counts_increments_over_the_start() {
        let s = schedule("linear", "over", "exact", "1");
        let steps = [step(Some("15"), None, "1.3", "0")];
        assert_eq!(
            evaluate(&s, &steps, d("17.5")).unwrap(),
            Outcome::Adjust {
                shrink: d("3.25"),
                price: d("0")
            }
        );
        let up = schedule("linear", "over", "up", "0.5");
        assert_eq!(
            evaluate(&up, &steps, d("15.6")).unwrap(),
            Outcome::Adjust {
                shrink: d("2.6"),
                price: d("0")
            }
        );
    }

    #[test]
    fn linear_under_counts_below_the_end() {
        let s = schedule("linear", "under", "down", "1");
        let steps = [step(None, Some("56"), "0", "-0.01")];
        assert_eq!(
            evaluate(&s, &steps, d("53.4")).unwrap(),
            Outcome::Adjust {
                shrink: d("0"),
                price: d("-0.02")
            }
        );
    }

    #[test]
    fn a_refusing_step_refuses() {
        let s = schedule("stepped", "over", "exact", "1");
        let mut bad = step(Some("25"), None, "0", "0");
        bad.refuse = true;
        assert_eq!(evaluate(&s, &[bad], d("26")).unwrap(), Outcome::Refused);
    }

    #[test]
    fn measure_keys_are_checked() {
        let mut m = BTreeMap::new();
        m.insert("Moisture".to_owned(), d("1"));
        assert!(check_measures(&m).is_err());
        m.clear();
        m.insert("fat_pct".to_owned(), d("1"));
        assert!(check_measures(&m).is_ok());
    }
}
