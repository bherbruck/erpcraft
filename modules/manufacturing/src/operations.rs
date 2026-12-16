//! Orders tracked by operation.
//!
//! A bill of materials may have versioned routings (`routing`,
//! `routing_operation`), each valid between two dates. An order released on
//! a day one of them is valid copies it as rows beside the order
//! (`production_order_step`): each operation with its work center (and an
//! alternate or parallel one), the quantity to make, setup and run time,
//! the crew, the work center's dated rates of that day, planned dates and a
//! status (`pending`, `ready`, `in_progress`, `done`, `skipped`). Each
//! component of the order is consumed at an operation, backflushed or only
//! as named, and keeps what a unit of it was worth at release.
//!
//! Progress is reported per operation and shift by a `production_report`
//! (see [`crate::report`]), which posts its components, time and output
//! through work in progress. `production_order.close` posts what is left
//! in work in progress to variances by type and leaves it at zero.
//!
//! An order whose bill has no valid routing is not tracked: release,
//! complete, cancel and reverse work as they always did.

use chrono::{Days, NaiveDate};
use erpcraft_gl::GlLine;
use erpcraft_kernel::document::{self, Document};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, Result, async_trait, company, new_id, round_money, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Order, PRODUCTION_ORDER};

/// The policy point asked when a report would bring an operation more than
/// the operation before it passed on.
pub const OVER_REPORT: &str = "production_operation.over_report";
/// The policy point asked when output is received before the last
/// operation.
pub const EARLY_OUTPUT: &str = "production_report.early_output";

pub(crate) fn entities() -> Vec<EntityMeta> {
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    vec![
        EntityMeta::new("work_center_rate", "Work center rate")
            .field(
                FieldMeta::new("company_id", "Company", FieldType::link("company"))
                    .required()
                    .immutable(),
            )
            .field(
                FieldMeta::new(
                    "work_center_id",
                    "Work center",
                    FieldType::link("work_center"),
                )
                .required()
                .immutable(),
            )
            .field(
                FieldMeta::new("valid_from", "Valid from", FieldType::Date)
                    .required()
                    .help("The rates hold from this day until the next rate's."),
            )
            .field(
                FieldMeta::new("labor_rate", "Labor rate", FieldType::Decimal)
                    .unit_price()
                    .help("Per person-hour, in the company's accounting currency."),
            )
            .field(
                FieldMeta::new("machine_rate", "Machine rate", FieldType::Decimal)
                    .unit_price()
                    .help("Per machine hour, in the company's accounting currency."),
            )
            .field(
                FieldMeta::new("overhead_rate", "Overhead rate", FieldType::Decimal)
                    .unit_price()
                    .help("Per hour of the overhead basis, in the company's accounting currency."),
            )
            .field(
                FieldMeta::new(
                    "overhead_basis",
                    "Overhead basis",
                    FieldType::options(&["labor", "machine"]),
                )
                .help("Whether overhead is charged per person-hour or per machine hour."),
            )
            .field(created())
            .order_by(&["work_center_id", "valid_from"])
            .display(&["valid_from"])
            .child_of("work_center", "work_center_id")
            .company_field("company_id"),
        EntityMeta::new("scrap_reason", "Scrap reason")
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name"]),
        EntityMeta::new("routing", "Routing")
            .field(
                FieldMeta::new("bom_id", "Bill of materials", FieldType::link("bom"))
                    .required()
                    .immutable(),
            )
            .field(
                FieldMeta::new("version", "Version", FieldType::Int)
                    .required()
                    .help("A number per bill of materials."),
            )
            .field(FieldMeta::new("name", "Name", FieldType::Text))
            .field(
                FieldMeta::new("valid_from", "Valid from", FieldType::Date)
                    .required()
                    .help("Orders dated from this day follow this routing."),
            )
            .field(
                FieldMeta::new("valid_to", "Valid to", FieldType::Date)
                    .help("The last day orders follow it; open when left out."),
            )
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["bom_id", "version"])
            .display(&["version"])
            .child_of("bom", "bom_id"),
        EntityMeta::new("routing_operation", "Routing operation")
            .field(
                FieldMeta::new("routing_id", "Routing", FieldType::link("routing"))
                    .required()
                    .immutable(),
            )
            .field(
                FieldMeta::new("seq", "Step", FieldType::Int)
                    .required()
                    .help("Operations are done in this order."),
            )
            .field(
                FieldMeta::new("work_center_code", "Work center", FieldType::Text)
                    .required()
                    .help(
                        "The code of the work center it is done at: each company that makes \
                         the product has one of that code.",
                    ),
            )
            .field(
                FieldMeta::new(
                    "alternate_work_center_code",
                    "Second work center",
                    FieldType::Text,
                )
                .help("The code of a work center that may also do it."),
            )
            .field(
                FieldMeta::new(
                    "alternate_kind",
                    "Second work center does",
                    FieldType::options(&["alternate", "parallel"]),
                )
                .help(
                    "alternate: it may do the operation instead; parallel: it works beside the \
                     first and takes half the planned load.",
                ),
            )
            .field(FieldMeta::new(
                "description",
                "Description",
                FieldType::Text,
            ))
            .field(
                FieldMeta::new("setup_hours", "Setup hours", FieldType::Decimal)
                    .quantity()
                    .help("Hours once per production order."),
            )
            .field(
                FieldMeta::new("run_hours", "Run hours per unit", FieldType::Decimal)
                    .quantity()
                    .help("Hours per unit of the bill's output, in its output unit."),
            )
            .field(
                FieldMeta::new("crew_size", "Crew", FieldType::Decimal)
                    .quantity()
                    .help("People working the operation at once: labor is crew times hours."),
            )
            .field(created())
            .order_by(&["routing_id", "seq"])
            .display(&["seq", "work_center_code"])
            .child_of("routing", "routing_id"),
    ]
}

// ------------------------------------------------------------------ steps

/// One operation of a tracked order.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Step {
    pub id: Uuid,
    pub seq: i32,
    pub planned_qty: Decimal,
    pub setup_hours: Decimal,
    pub run_hours: Decimal,
    pub crew_size: Decimal,
    pub labor_rate: Decimal,
    pub machine_rate: Decimal,
    pub overhead_rate: Decimal,
    pub overhead_basis: String,
    pub status: String,
}

const STEP_COLUMNS: &str = "id, seq, planned_qty, setup_hours, run_hours, crew_size, labor_rate, machine_rate, \
     overhead_rate, overhead_basis, status";

pub(crate) async fn steps(conn: &mut PgConnection, order_id: Uuid) -> Result<Vec<Step>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {STEP_COLUMNS} FROM production_order_step WHERE document_id = $1 ORDER BY seq"
    ))
    .bind(order_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// The step of an order with this line number, locked.
pub(crate) async fn lock_step(
    conn: &mut PgConnection,
    order_id: Uuid,
    line_no: i32,
) -> Result<Option<Step>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {STEP_COLUMNS} FROM production_order_step
         WHERE document_id = $1 AND line_no = $2 FOR UPDATE"
    ))
    .bind(order_id)
    .bind(line_no)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Good and scrapped quantities posted on a step.
pub(crate) async fn reported(conn: &mut PgConnection, step_id: Uuid) -> Result<(Decimal, Decimal)> {
    Ok(sqlx::query_as(
        "SELECT COALESCE(sum(r.good_qty), 0), COALESCE(sum(r.scrap_qty), 0)
         FROM production_report r JOIN document d ON d.id = r.document_id
         WHERE r.step_id = $1 AND d.status = 'posted'",
    )
    .bind(step_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Output received into stock by the posted reports of a step.
pub(crate) async fn received_at(conn: &mut PgConnection, step_id: Uuid) -> Result<Decimal> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(r.output_qty), 0)
         FROM production_report r JOIN document d ON d.id = r.document_id
         WHERE r.step_id = $1 AND d.status = 'posted'",
    )
    .bind(step_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// What a step passed on to the next: its good quantity less what of it
/// was received into stock there (received units left the order's flow).
pub(crate) async fn passed_on_from(conn: &mut PgConnection, step_id: Uuid) -> Result<Decimal> {
    let (good, _) = reported(conn, step_id).await?;
    Ok(good - received_at(conn, step_id).await?)
}

/// The step before `seq` that is not skipped.
pub(crate) async fn previous_step(
    conn: &mut PgConnection,
    order_id: Uuid,
    seq: i32,
) -> Result<Option<Step>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {STEP_COLUMNS} FROM production_order_step
         WHERE document_id = $1 AND seq < $2 AND status <> 'skipped'
         ORDER BY seq DESC LIMIT 1"
    ))
    .bind(order_id)
    .bind(seq)
    .fetch_optional(&mut *conn)
    .await?)
}

/// What reached `step`: what the nearest step before it that is not
/// skipped passed on (see [`passed_on_from`]), or the order's planned
/// quantity for the first. `true` with the planned quantity for the first.
pub(crate) async fn passed_on(
    conn: &mut PgConnection,
    order_id: Uuid,
    step: &Step,
) -> Result<(Decimal, bool)> {
    match previous_step(conn, order_id, step.seq).await? {
        Some(before) => Ok((passed_on_from(conn, before.id).await?, false)),
        None => Ok((step.planned_qty, true)),
    }
}

/// The step after `seq` that is not skipped.
pub(crate) async fn next_step(
    conn: &mut PgConnection,
    order_id: Uuid,
    seq: i32,
) -> Result<Option<Step>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {STEP_COLUMNS} FROM production_order_step
         WHERE document_id = $1 AND seq > $2 AND status <> 'skipped'
         ORDER BY seq LIMIT 1 FOR UPDATE"
    ))
    .bind(order_id)
    .bind(seq)
    .fetch_optional(&mut *conn)
    .await?)
}

pub(crate) async fn set_status(conn: &mut PgConnection, step_id: Uuid, status: &str) -> Result<()> {
    sqlx::query("UPDATE production_order_step SET status = $2, updated_at = now() WHERE id = $1")
        .bind(step_id)
        .bind(status)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The next operation can start once this one passed something on, was
/// done or was skipped.
pub(crate) async fn ready_next(conn: &mut PgConnection, order_id: Uuid, seq: i32) -> Result<()> {
    if let Some(next) = next_step(conn, order_id, seq).await?
        && next.status == "pending"
    {
        set_status(conn, next.id, "ready").await?;
    }
    Ok(())
}

/// Ask the over-report policy: `qty` more on an operation that may take
/// `available` more.
pub(crate) async fn check_quantity(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    seq: i32,
    qty: Decimal,
    available: Decimal,
    first: bool,
) -> Result<()> {
    if qty <= available {
        return Ok(());
    }
    let facts = serde_json::json!({
        "operation_seq": seq,
        "qty": qty.normalize().to_string(),
        "available": available.normalize().to_string(),
        "first_operation": first,
    });
    if let erpcraft_kernel::Decision::Refused(refusal) =
        ctx.policy(OVER_REPORT, company_id).await?.evaluate(facts)?
    {
        return Err(Error::validation(refusal.message.unwrap_or_else(|| {
            format!(
                "operation {seq} may take {} more, not {}: no more than the operation before \
                 it passed on",
                available.normalize(),
                qty.normalize()
            )
        })));
    }
    Ok(())
}

/// Ask the over-report policy about a receipt of `qty` on an order that
/// still holds `open` units (see [`started`]).
pub(crate) async fn check_receipt(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    seq: i32,
    qty: Decimal,
    open: Decimal,
    first: bool,
) -> Result<()> {
    if qty <= open {
        return Ok(());
    }
    let facts = serde_json::json!({
        "operation_seq": seq,
        "qty": qty.normalize().to_string(),
        "available": open.normalize().to_string(),
        "first_operation": first,
    });
    if let erpcraft_kernel::Decision::Refused(refusal) =
        ctx.policy(OVER_REPORT, company_id).await?.evaluate(facts)?
    {
        return Err(Error::validation(refusal.message.unwrap_or_else(|| {
            format!(
                "the order may receive {} more, not {}: no more than it started, less what \
                 was received and scrapped",
                open.max(Decimal::ZERO).normalize(),
                qty.normalize()
            )
        })));
    }
    Ok(())
}

/// The units an order started: good plus scrap at its first operation
/// that is not skipped, when that operation is done or processed more than
/// the order's quantity; else the order's quantity. `also` is a report
/// being posted: its step and good plus scrap.
pub(crate) async fn started(
    conn: &mut PgConnection,
    order_id: Uuid,
    order_qty: Decimal,
    also: (Uuid, Decimal),
) -> Result<Decimal> {
    let first: Option<Step> = sqlx::query_as(&format!(
        "SELECT {STEP_COLUMNS} FROM production_order_step
         WHERE document_id = $1 AND status <> 'skipped' ORDER BY seq LIMIT 1"
    ))
    .bind(order_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(first) = first else {
        return Ok(order_qty);
    };
    let (good, scrap) = reported(conn, first.id).await?;
    let mut processed = good + scrap;
    if first.id == also.0 {
        processed += also.1;
    }
    Ok(if first.status == "done" {
        processed
    } else {
        processed.max(order_qty)
    })
}

/// A work center's rates on a day.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Rates {
    pub labor_rate: Decimal,
    pub machine_rate: Decimal,
    pub overhead_rate: Decimal,
    pub overhead_basis: String,
}

pub(crate) async fn rates_on(
    conn: &mut PgConnection,
    work_center_id: Uuid,
    day: NaiveDate,
) -> Result<Option<Rates>> {
    Ok(sqlx::query_as(
        "SELECT labor_rate, machine_rate, overhead_rate, overhead_basis FROM work_center_rate
         WHERE work_center_id = $1 AND valid_from <= $2 ORDER BY valid_from DESC LIMIT 1",
    )
    .bind(work_center_id)
    .bind(day)
    .fetch_optional(&mut *conn)
    .await?)
}

/// What a unit of an item in a warehouse is worth now: its standard where
/// it is kept at standard, else the average of what is on hand (zero when
/// nothing is).
async fn unit_cost_now(
    conn: &mut PgConnection,
    company_id: Uuid,
    item_id: Uuid,
    warehouse_id: Uuid,
) -> Result<Decimal> {
    use erpcraft_stock::costing::{Method, method};
    if method(conn, company_id, item_id).await? == Method::Standard
        && let Some(standard) =
            erpcraft_stock::site_cost::standard_at(conn, company_id, item_id, warehouse_id).await?
    {
        return Ok(standard.unit_cost);
    }
    let average: Option<Decimal> = sqlx::query_scalar(
        "SELECT round(value / qty, 6) FROM stock_level
         WHERE item_id = $1 AND warehouse_id = $2 AND qty > 0",
    )
    .bind(item_id)
    .bind(warehouse_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(average.unwrap_or_default())
}

/// Make an order being released tracked by operation, if its bill has a
/// routing valid on the order's date: copy the routing, plan its dates,
/// and say where each component is consumed. Returns whether it did.
pub(crate) async fn release(
    ctx: &mut Ctx<'_>,
    doc: &Document,
    order: &Order,
    output_factor: Decimal,
) -> Result<bool> {
    let routing: Option<(Uuid, i32)> = sqlx::query_as(
        "SELECT id, version FROM routing
         WHERE bom_id = $1 AND active AND valid_from <= $2
           AND (valid_to IS NULL OR valid_to >= $2)
         ORDER BY version DESC LIMIT 1 FOR SHARE",
    )
    .bind(order.bom_id)
    .bind(doc.doc_date)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    let Some((routing, version)) = routing else {
        return Ok(false);
    };
    #[allow(clippy::type_complexity)]
    let operations: Vec<(
        i32,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Decimal,
        Decimal,
        Decimal,
        Option<Uuid>,
        Option<bool>,
        Option<Decimal>,
        Option<Uuid>,
    )> = sqlx::query_as(
        "SELECT o.seq, o.work_center_code, o.alternate_work_center_code, o.alternate_kind,
                o.description, o.setup_hours, o.run_hours, o.crew_size,
                w.id, w.active, w.hours_per_day, a.id
         FROM routing_operation o
         LEFT JOIN work_center w ON w.company_id = $2 AND w.code = o.work_center_code
         LEFT JOIN work_center a ON a.company_id = $2 AND a.code = o.alternate_work_center_code
         WHERE o.routing_id = $1 ORDER BY o.seq",
    )
    .bind(routing)
    .bind(doc.company_id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if operations.is_empty() {
        return Err(Error::validation(format!(
            "routing version {version} of the bill of materials has no operations"
        )));
    }
    let inactive = ctx
        .policy(crate::INACTIVE_WORK_CENTER, doc.company_id)
        .await?;
    // Planned dates: one operation after the other from the order's date,
    // each taking its hours over its work center's hours per day.
    let mut position = Decimal::ZERO;
    let day = |offset: Decimal| -> Result<NaiveDate> {
        let days = u64::try_from(i64::try_from(offset).unwrap_or(i64::MAX))
            .map_err(|_| Error::validation("the routing plans too far ahead"))?;
        doc.doc_date
            .checked_add_days(Days::new(days))
            .ok_or_else(|| Error::validation("the routing plans too far ahead"))
    };
    let mut seqs = vec![];
    for (index, op) in operations.into_iter().enumerate() {
        let (
            seq,
            code,
            alt_code,
            alt_kind,
            description,
            setup,
            run,
            crew,
            center,
            active,
            per_day,
            alt,
        ) = op;
        let (Some(center), Some(per_day)) = (center, per_day) else {
            return Err(Error::validation(format!(
                "operation {seq} is done at work center {code}, which this company does not have"
            )));
        };
        if let Some(alt_code) = &alt_code
            && alt.is_none()
        {
            return Err(Error::validation(format!(
                "operation {seq} may also be done at work center {alt_code}, which this company \
                 does not have"
            )));
        }
        let facts =
            serde_json::json!({ "work_center_code": code, "active": active != Some(false) });
        if let erpcraft_kernel::Decision::Refused(refusal) = inactive.evaluate(facts)? {
            return Err(Error::validation(refusal.message.unwrap_or_else(|| {
                format!("work center {code} of operation {seq} is inactive")
            })));
        }
        let Some(rates) = rates_on(&mut *ctx.conn, center, doc.doc_date).await? else {
            return Err(Error::validation(format!(
                "work center {code} has no rates on {}: add a work_center_rate",
                doc.doc_date
            )));
        };
        let too_many = || {
            Error::validation(format!(
                "operation {seq} takes more hours than can be counted for this quantity"
            ))
        };
        // Run time per stock unit of the product, and for the order.
        let run_per_unit = run
            .checked_div(output_factor)
            .ok_or_else(too_many)?
            .round_dp(12);
        let hours = run_per_unit
            .checked_mul(order.qty)
            .and_then(|h| h.checked_add(setup))
            .ok_or_else(too_many)?
            .round_dp(6);
        if hours > Decimal::from(1_000_000_000_000i64) {
            return Err(too_many());
        }
        let length = hours / per_day;
        let start = day(position.floor())?;
        let end_offset = if length.is_zero() {
            position.floor()
        } else {
            ((position + length).ceil() - Decimal::ONE).max(position.floor())
        };
        let end = day(end_offset)?;
        position += length;
        sqlx::query(
            "INSERT INTO production_order_step (id, document_id, line_no, seq, work_center_id,
                 alternate_work_center_id, alternate_kind, description, planned_qty,
                 setup_hours, run_hours, crew_size, planned_hours, labor_rate, machine_rate,
                 overhead_rate, overhead_basis, planned_start, planned_end, status)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                     $17, $18, $19, $20)",
        )
        .bind(new_id())
        .bind(doc.id)
        .bind(index as i32 + 1)
        .bind(seq)
        .bind(center)
        .bind(alt)
        .bind(alt_kind)
        .bind(description)
        .bind(order.qty)
        .bind(setup)
        .bind(run_per_unit)
        .bind(crew)
        .bind(hours)
        .bind(rates.labor_rate)
        .bind(rates.machine_rate)
        .bind(rates.overhead_rate)
        .bind(&rates.overhead_basis)
        .bind(start)
        .bind(end)
        .bind(if index == 0 { "ready" } else { "pending" })
        .execute(&mut *ctx.conn)
        .await?;
        seqs.push(seq);
    }
    // Where each component is consumed, and what a unit is worth now.
    let components: Vec<(Uuid, Uuid, String, Option<i32>, String)> = sqlx::query_as(
        "SELECT c.id, c.item_id, i.code, l.operation_seq, l.issue_method
         FROM production_order_component c
         JOIN item i ON i.id = c.item_id
         JOIN bom_line l ON l.bom_id = $2 AND l.item_id = c.item_id
         WHERE c.document_id = $1 ORDER BY c.line_no",
    )
    .bind(doc.id)
    .bind(order.bom_id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for (id, item_id, code, seq, method) in components {
        if let Some(seq) = seq
            && !seqs.contains(&seq)
        {
            return Err(Error::validation(format!(
                "component {code} is consumed at operation {seq}, which routing version \
                 {version} does not have"
            )));
        }
        let cost =
            unit_cost_now(&mut *ctx.conn, doc.company_id, item_id, order.warehouse_id).await?;
        sqlx::query(
            "UPDATE production_order_component
             SET operation_seq = $2, issue_method = $3, planned_unit_cost = $4 WHERE id = $1",
        )
        .bind(id)
        .bind(seq.unwrap_or(seqs[0]))
        .bind(method)
        .bind(cost)
        .execute(&mut *ctx.conn)
        .await?;
    }
    sqlx::query("UPDATE production_order SET routing_id = $2 WHERE document_id = $1")
        .bind(doc.id)
        .bind(routing)
        .execute(&mut *ctx.conn)
        .await?;
    Ok(true)
}

/// Whether an order has reports posted and not reversed.
pub(crate) async fn has_posted_reports(conn: &mut PgConnection, order_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM production_report r JOIN document d ON d.id = r.document_id
                        WHERE r.order_id = $1 AND d.status = 'posted')",
    )
    .bind(order_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// What an order holds in work in progress: what its posted reports put
/// in (components, labor, machine time, overhead) less what they took out
/// (output received).
pub(crate) async fn wip_balance(conn: &mut PgConnection, order_id: Uuid) -> Result<Decimal> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(COALESCE(r.material_cost, 0) + COALESCE(r.labor_cost, 0)
                             + COALESCE(r.machine_cost, 0) + COALESCE(r.overhead_cost, 0)
                             - COALESCE(r.output_value, 0)), 0)
         FROM production_report r JOIN document d ON d.id = r.document_id
         WHERE r.order_id = $1 AND d.status = 'posted'",
    )
    .bind(order_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// What an order holds in work in progress per account: each posted
/// report's net amount, on the work-in-progress account it posted to
/// (`None` for reports posted before the account was kept).
pub(crate) async fn wip_by_account(
    conn: &mut PgConnection,
    order_id: Uuid,
) -> Result<Vec<(Option<Uuid>, Decimal)>> {
    Ok(sqlx::query_as(
        "SELECT r.wip_account_id,
                sum(COALESCE(r.material_cost, 0) + COALESCE(r.labor_cost, 0)
                    + COALESCE(r.machine_cost, 0) + COALESCE(r.overhead_cost, 0)
                    - COALESCE(r.output_value, 0))
         FROM production_report r JOIN document d ON d.id = r.document_id
         WHERE r.order_id = $1 AND d.status = 'posted'
         GROUP BY r.wip_account_id ORDER BY r.wip_account_id",
    )
    .bind(order_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// Output received and scrap reported on an order, over all its posted
/// reports.
pub(crate) async fn received_and_scrapped(
    conn: &mut PgConnection,
    order_id: Uuid,
) -> Result<(Decimal, Decimal)> {
    Ok(sqlx::query_as(
        "SELECT COALESCE(sum(r.output_qty), 0), COALESCE(sum(r.scrap_qty), 0)
         FROM production_report r JOIN document d ON d.id = r.document_id
         WHERE r.order_id = $1 AND d.status = 'posted'",
    )
    .bind(order_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Set aside what the components of a tracked order still need: each
/// one's quantity less what posted reports (and `also`, a report being
/// posted) consumed.
pub(crate) async fn reserve_rest(
    conn: &mut PgConnection,
    company_id: Uuid,
    order_id: Uuid,
    warehouse_id: Uuid,
    also: Option<Uuid>,
) -> Result<()> {
    let rest: Vec<(Uuid, Uuid, Decimal)> = sqlx::query_as(
        "SELECT c.id, c.item_id, c.qty - COALESCE((
             SELECT sum(rc.qty) FROM production_report_component rc
             JOIN document d ON d.id = rc.document_id
             WHERE rc.component_id = c.id AND (d.status = 'posted' OR d.id = $2)), 0)
         FROM production_order_component c WHERE c.document_id = $1 ORDER BY c.line_no",
    )
    .bind(order_id)
    .bind(also)
    .fetch_all(&mut *conn)
    .await?;
    let needs: Vec<erpcraft_stock::Need> = rest
        .iter()
        .map(|(line_id, item_id, qty)| erpcraft_stock::Need {
            line_id: *line_id,
            item_id: *item_id,
            warehouse_id,
            qty: *qty,
        })
        .collect();
    erpcraft_stock::reserve(&mut *conn, company_id, order_id, &needs).await?;
    erpcraft_stock::cap_reservations(
        &mut *conn,
        company_id,
        rest.iter()
            .map(|(_, item, _)| (*item, warehouse_id))
            .collect(),
    )
    .await?;
    Ok(())
}

/// The account for `purpose`, else for `fallback`.
pub(crate) async fn account_or(
    conn: &mut PgConnection,
    company_id: Uuid,
    purpose: &str,
    fallback: &str,
    scopes: &[(&'static str, Uuid)],
) -> Result<Uuid> {
    match erpcraft_gl::account_for(conn, company_id, purpose, scopes).await {
        Ok(account) => Ok(account),
        // Only a missing rule falls back; a failure to read is a failure.
        Err(Error::Validation(_)) => {
            erpcraft_gl::account_for(conn, company_id, fallback, scopes).await
        }
        Err(e) => Err(e),
    }
}

/// The work-in-progress account of an order: the account rule for `wip`,
/// about its product and warehouse. It must not carry stock: what is in
/// progress is not on hand.
pub(crate) async fn wip_account(
    conn: &mut PgConnection,
    company_id: Uuid,
    order: &Order,
) -> Result<Uuid> {
    let account = erpcraft_gl::account_for(
        conn,
        company_id,
        "wip",
        &[("item", order.item_id), ("warehouse", order.warehouse_id)],
    )
    .await?;
    if crate::carries_stock(conn, company_id, account, Uuid::nil(), &[]).await? {
        return Err(Error::validation(
            "the account for wip carries stock (an inventory account): work in progress is not \
             on hand; change the wip account rule",
        ));
    }
    Ok(account)
}

pub(crate) fn money_line(account_id: Uuid, amount: Decimal, source: Option<Uuid>) -> GlLine {
    GlLine {
        account_id,
        debit: amount.max(Decimal::ZERO),
        credit: (-amount).max(Decimal::ZERO),
        source_line_id: source,
        ..GlLine::default()
    }
}

// ---------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StepInput {
    /// Production order id.
    id: Uuid,
    /// The operation: its line number among the order's operations.
    line_no: i32,
}

/// Start, finish or skip an operation by hand.
pub(crate) struct SetStep {
    pub name: &'static str,
    pub description: &'static str,
    pub from: &'static [&'static str],
    pub to: &'static str,
}

#[async_trait]
impl Command for SetStep {
    type Input = StepInput;
    type Output = Progress;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(self.name, self.description)
            .from_states(&["released"])
            .permission("production_order:operate")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: StepInput) -> Result<Progress> {
        let doc = document::lock(ctx, PRODUCTION_ORDER, input.id, "operate").await?;
        if doc.status != "released" {
            return Err(Error::state(format!(
                "operations change on a released production order, not a {} one",
                doc.status
            )));
        }
        let step = lock_step(&mut *ctx.conn, doc.id, input.line_no)
            .await?
            .ok_or_else(|| {
                Error::field(
                    "line_no",
                    "the order has no operation with this line number",
                )
            })?;
        if step.status == self.to {
            ctx.no_change();
            return progress(ctx, &doc).await;
        }
        if !self.from.contains(&step.status.as_str()) {
            return Err(Error::state(format!(
                "operation {} is {} and cannot become {}",
                step.seq,
                step.status.replace('_', " "),
                self.to.replace('_', " ")
            )));
        }
        if self.to == "skipped" {
            let (good, scrap) = reported(&mut *ctx.conn, step.id).await?;
            if !(good + scrap).is_zero() {
                return Err(Error::state(format!(
                    "operation {} has reports; reverse them before skipping it",
                    step.seq
                )));
            }
            // Skipping the last operation makes the one before it last. Good
            // units that one already passed on were not received, and no
            // operation after it would receive them: refused, rather than
            // received here without a report or left to variance at close.
            if next_step(&mut *ctx.conn, doc.id, step.seq).await?.is_none()
                && let Some(before) = previous_step(&mut *ctx.conn, doc.id, step.seq).await?
            {
                let waiting = passed_on_from(&mut *ctx.conn, before.id).await?;
                if waiting > Decimal::ZERO {
                    return Err(Error::state(format!(
                        "operation {} passed on {} units that only operation {} would receive: \
                         report them there, or reverse the reports of operation {}, before \
                         skipping it",
                        before.seq,
                        waiting.normalize(),
                        step.seq,
                        before.seq
                    )));
                }
            }
        }
        set_status(&mut *ctx.conn, step.id, self.to).await?;
        if self.to != "in_progress" {
            ready_next(&mut *ctx.conn, doc.id, step.seq).await?;
        }
        ctx.touch("document", doc.id);
        progress(ctx, &doc).await
    }
}

pub(crate) fn step_commands() -> [SetStep; 3] {
    [
        SetStep {
            name: "production_order.start_operation",
            description: "Start an operation of a released production order tracked by \
                          operation: it becomes in progress. A report starts it as well.",
            from: &["pending", "ready"],
            to: "in_progress",
        },
        SetStep {
            name: "production_order.finish_operation",
            description: "Finish an operation of a released production order tracked by \
                          operation: it becomes done and takes no more reports, and the next \
                          operation becomes ready.",
            from: &["ready", "in_progress"],
            to: "done",
        },
        SetStep {
            name: "production_order.skip_operation",
            description: "Skip an operation that has no reports: the next operation takes \
                          what the one before it passed on, and is ready. The last operation \
                          is not skipped while the one before it passed on good units that \
                          were not received: nothing after it would receive them.",
            from: &["pending", "ready"],
            to: "skipped",
        },
    ]
}

// ------------------------------------------------------------ progress

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProgressInput {
    /// Production order id.
    id: Uuid,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct ProgressRow {
    line_no: i32,
    seq: i32,
    work_center_id: Uuid,
    work_center_code: String,
    alternate_work_center_id: Option<Uuid>,
    /// alternate or parallel.
    alternate_kind: Option<String>,
    description: Option<String>,
    /// pending, ready, in_progress, done or skipped.
    status: String,
    planned_qty: Decimal,
    planned_hours: Decimal,
    planned_start: NaiveDate,
    planned_end: NaiveDate,
    good_qty: Decimal,
    scrap_qty: Decimal,
    /// What the operation may still take: what the one before passed on
    /// and did not receive into stock, less what it reported.
    available_qty: Decimal,
    /// Elapsed hours reported.
    hours: Decimal,
    labor_hours: Decimal,
    machine_hours: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Progress {
    order_id: Uuid,
    number: Option<String>,
    status: String,
    /// Whether the order is tracked by operation.
    tracked: bool,
    /// The quantity to make, in stock units.
    qty: Decimal,
    /// Output received so far, in stock units.
    received_qty: Decimal,
    /// What the order holds in work in progress.
    wip_value: Decimal,
    operations: Vec<ProgressRow>,
}

async fn progress(ctx: &mut Ctx<'_>, doc: &Document) -> Result<Progress> {
    let order = crate::load_order(&mut *ctx.conn, doc.id).await?;
    let mut operations: Vec<ProgressRow> = sqlx::query_as(
        "SELECT s.line_no, s.seq, s.work_center_id, w.code AS work_center_code,
                s.alternate_work_center_id, s.alternate_kind, s.description, s.status,
                trim_scale(s.planned_qty) AS planned_qty,
                trim_scale(s.planned_hours) AS planned_hours, s.planned_start, s.planned_end,
                trim_scale(COALESCE(sum(r.good_qty), 0)) AS good_qty,
                trim_scale(COALESCE(sum(r.scrap_qty), 0)) AS scrap_qty,
                0::numeric AS available_qty,
                trim_scale(COALESCE(sum(r.hours), 0)) AS hours,
                trim_scale(COALESCE(sum(r.labor_hours), 0)) AS labor_hours,
                trim_scale(COALESCE(sum(r.machine_hours), 0)) AS machine_hours
         FROM production_order_step s
         JOIN work_center w ON w.id = s.work_center_id
         LEFT JOIN (production_report r JOIN document d ON d.id = r.document_id
                    AND d.status = 'posted') ON r.step_id = s.id
         WHERE s.document_id = $1
         GROUP BY s.id, w.code ORDER BY s.seq",
    )
    .bind(doc.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let received_by_step: Vec<(i32, Decimal)> = sqlx::query_as(
        "SELECT s.line_no, COALESCE(sum(r.output_qty), 0)
         FROM production_order_step s
         JOIN production_report r ON r.step_id = s.id
         JOIN document d ON d.id = r.document_id AND d.status = 'posted'
         WHERE s.document_id = $1 GROUP BY s.line_no",
    )
    .bind(doc.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut passed = order.qty;
    for row in &mut operations {
        if row.status == "skipped" {
            continue;
        }
        row.available_qty = (passed - row.good_qty - row.scrap_qty).normalize();
        let received = received_by_step
            .iter()
            .find(|(line, _)| *line == row.line_no)
            .map_or(Decimal::ZERO, |(_, qty)| *qty);
        passed = row.good_qty - received;
    }
    let (received, _) = received_and_scrapped(&mut *ctx.conn, doc.id).await?;
    Ok(Progress {
        order_id: doc.id,
        number: doc.number.clone(),
        status: doc.status.clone(),
        tracked: order.routing_id.is_some(),
        qty: order.qty.normalize(),
        received_qty: received.normalize(),
        // Closing posts what is left to variances.
        wip_value: if doc.status == "closed" {
            Decimal::ZERO
        } else {
            wip_balance(&mut *ctx.conn, doc.id).await?
        },
        operations,
    })
}

pub(crate) struct ProgressQuery;

#[async_trait]
impl Command for ProgressQuery {
    type Input = ProgressInput;
    type Output = Progress;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "production_order.progress",
            "The operations of a production order tracked by operation, with their status, \
             planned quantity, hours and dates, and what was reported on each: good and \
             scrapped quantities, elapsed, labor and machine hours, and what each may still \
             take. With the output received and what the order holds in work in progress. An \
             order not tracked by operation has none.",
        )
        .permission("production_order:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ProgressInput) -> Result<Progress> {
        let doc = document::header(ctx, PRODUCTION_ORDER, input.id).await?;
        progress(ctx, &doc).await
    }
}

// ------------------------------------------------------------------ queue

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueueInput {
    /// The work center.
    work_center_id: Uuid,
    /// Also list operations still waiting for the one before them.
    #[serde(default)]
    include_pending: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct QueueRow {
    order_id: Uuid,
    number: Option<String>,
    item_id: Uuid,
    item_code: String,
    line_no: i32,
    seq: i32,
    description: Option<String>,
    /// pending, ready or in_progress.
    status: String,
    /// primary, alternate or parallel: how this work center is named on
    /// the operation.
    role: String,
    planned_qty: Decimal,
    good_qty: Decimal,
    scrap_qty: Decimal,
    planned_start: NaiveDate,
    planned_end: NaiveDate,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct QueueOutput {
    work_center_id: Uuid,
    rows: Vec<QueueRow>,
}

pub(crate) struct Queue;

#[async_trait]
impl Command for Queue {
    type Input = QueueInput;
    type Output = QueueOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "work_center.queue",
            "What a work center has to do: the operations of released production orders \
             tracked by operation that are ready or in progress there, as its own or as their \
             alternate or parallel work center, earliest planned first. A floor screen's queue.",
        )
        .permission("production_order:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: QueueInput) -> Result<QueueOutput> {
        let company: Option<Uuid> =
            sqlx::query_scalar("SELECT company_id FROM work_center WHERE id = $1")
                .bind(input.work_center_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        // A work center that is not there and one of a company the caller
        // may not read answer the same.
        let company = company
            .filter(|c| ctx.require("production_order:read", *c).is_ok())
            .ok_or_else(|| Error::not_found("work_center"))?;
        let rows = sqlx::query_as(
            "SELECT d.id AS order_id, d.number, b.item_id, i.code AS item_code, s.line_no, s.seq,
                    s.description, s.status,
                    CASE WHEN s.work_center_id = $1 THEN 'primary' ELSE s.alternate_kind END AS role,
                    trim_scale(s.planned_qty) AS planned_qty,
                    trim_scale(COALESCE((SELECT sum(r.good_qty) FROM production_report r
                        JOIN document rd ON rd.id = r.document_id AND rd.status = 'posted'
                        WHERE r.step_id = s.id), 0)) AS good_qty,
                    trim_scale(COALESCE((SELECT sum(r.scrap_qty) FROM production_report r
                        JOIN document rd ON rd.id = r.document_id AND rd.status = 'posted'
                        WHERE r.step_id = s.id), 0)) AS scrap_qty,
                    s.planned_start, s.planned_end
             FROM production_order_step s
             JOIN document d ON d.id = s.document_id
             JOIN production_order o ON o.document_id = d.id
             JOIN bom b ON b.id = o.bom_id
             JOIN item i ON i.id = b.item_id
             WHERE d.company_id = $2 AND d.status = 'released'
               AND (s.work_center_id = $1 OR s.alternate_work_center_id = $1)
               AND (s.status IN ('ready', 'in_progress') OR ($3 AND s.status = 'pending'))
             ORDER BY s.planned_start, d.number, s.seq",
        )
        .bind(input.work_center_id)
        .bind(company)
        .bind(input.include_pending)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(QueueOutput {
            work_center_id: input.work_center_id,
            rows,
        })
    }
}

// ------------------------------------------------------------------- load

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OperationLoadInput {
    /// The company whose work centers are looked at.
    company_id: Uuid,
    /// The first day.
    from: NaiveDate,
    /// The last day.
    to: NaiveDate,
    /// Only this work center.
    work_center_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct OperationLoadRow {
    work_center_id: Uuid,
    code: String,
    day: NaiveDate,
    /// What it can work that day.
    capacity_hours: Decimal,
    /// Hours of operations planned that day.
    planned_hours: Decimal,
    /// Elapsed hours reported that day.
    reported_hours: Decimal,
    /// Planned hours as a percentage of capacity.
    planned_percent: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct OperationLoadOutput {
    company_id: Uuid,
    rows: Vec<OperationLoadRow>,
}

pub(crate) struct OperationLoad;

#[async_trait]
impl Command for OperationLoad {
    type Input = OperationLoadInput;
    type Output = OperationLoadOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "work_center.operation_load",
            "Planned against reported time per work center and day, for production orders \
             tracked by operation: the hours of operations of released orders spread over \
             their planned days (a parallel work center takes half), beside the elapsed hours \
             posted reports say were worked there that day, and the work center's capacity. \
             Skipped operations are left out. At most 366 days.",
        )
        .report("Work center operation load")
        .permission("production_order:read")
    }

    async fn run(
        &self,
        ctx: &mut Ctx<'_>,
        input: OperationLoadInput,
    ) -> Result<OperationLoadOutput> {
        ctx.require("production_order:read", input.company_id)?;
        if input.to < input.from || (input.to - input.from).num_days() > 365 {
            return Err(Error::field(
                "to",
                "the last day is on or after the first, at most a year later",
            ));
        }
        let rows = sqlx::query_as(
            "WITH days AS (SELECT d::date AS day
                           FROM generate_series($2::date, $3::date, '1 day') AS d),
                  steps AS (
                    SELECT s.* FROM production_order_step s
                    JOIN document d ON d.id = s.document_id
                    WHERE d.company_id = $1 AND d.status = 'released' AND s.status <> 'skipped'
                      AND s.planned_start <= $3 AND s.planned_end >= $2),
                  parts AS (
                    SELECT work_center_id AS center, planned_start, planned_end,
                           planned_hours * CASE WHEN alternate_kind = 'parallel'
                                                THEN 0.5 ELSE 1 END AS hours
                    FROM steps
                    UNION ALL
                    SELECT alternate_work_center_id, planned_start, planned_end,
                           planned_hours * 0.5
                    FROM steps WHERE alternate_kind = 'parallel'),
                  planned AS (
                    SELECT p.center, g::date AS day,
                           sum(p.hours / (p.planned_end - p.planned_start + 1)) AS hours
                    FROM parts p,
                         generate_series(p.planned_start::timestamp, p.planned_end::timestamp,
                                         '1 day') AS g
                    WHERE g::date BETWEEN $2 AND $3
                    GROUP BY p.center, g::date),
                  done AS (
                    SELECT r.work_center_id AS center, d.doc_date AS day, sum(r.hours) AS hours
                    FROM production_report r JOIN document d ON d.id = r.document_id
                    WHERE d.company_id = $1 AND d.status = 'posted'
                      AND d.doc_date BETWEEN $2 AND $3
                    GROUP BY r.work_center_id, d.doc_date)
             SELECT w.id AS work_center_id, w.code, days.day,
                    w.hours_per_day AS capacity_hours,
                    trim_scale(round(COALESCE(p.hours, 0), 6)) AS planned_hours,
                    trim_scale(COALESCE(r.hours, 0)) AS reported_hours,
                    round(COALESCE(p.hours, 0) * 100 / w.hours_per_day, 1) AS planned_percent
             FROM work_center w CROSS JOIN days
             LEFT JOIN planned p ON p.center = w.id AND p.day = days.day
             LEFT JOIN done r ON r.center = w.id AND r.day = days.day
             WHERE w.company_id = $1 AND w.active
               AND ($4::uuid IS NULL OR w.id = $4)
             ORDER BY w.code, days.day",
        )
        .bind(input.company_id)
        .bind(input.from)
        .bind(input.to)
        .bind(input.work_center_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(OperationLoadOutput {
            company_id: input.company_id,
            rows,
        })
    }
}

// ------------------------------------------------------------------ close

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloseInput {
    /// Production order id.
    id: Uuid,
    /// Accounting date of the variances. Defaults to the latest of the
    /// order's date and its reports' dates.
    posting_date: Option<NaiveDate>,
}

pub(crate) struct Close;

/// What a step's posted reports add up to.
#[derive(sqlx::FromRow)]
struct StepActual {
    seq: i32,
    good: Decimal,
    scrap: Decimal,
    labor_hours: Decimal,
    labor_cost: Decimal,
    other_cost: Decimal,
}

/// The variances of a tracked order whose product is kept at standard,
/// by type, against what the order planned at release. What they do not
/// explain (setups absorbed over a different quantity, output not
/// finished, a product standard other than the order's plan) is returned
/// as `production_variance`, so that they add up to `residual`.
async fn variances(
    conn: &mut PgConnection,
    company_id: Uuid,
    order_id: Uuid,
    order: &Order,
    residual: Decimal,
) -> Result<Vec<(&'static str, Decimal)>> {
    use erpcraft_stock::costing::{Method, method};
    if method(conn, company_id, order.item_id).await? != Method::Standard {
        // At actual cost the output took what was in progress; what is
        // left is one variance.
        return Ok(vec![("production_variance", residual)]);
    }
    let decimals = company::currency_decimals(conn, company_id).await?;
    let steps = steps(conn, order_id).await?;
    let actual: Vec<StepActual> = sqlx::query_as(
        "SELECT s.seq,
                COALESCE(sum(r.good_qty), 0) AS good, COALESCE(sum(r.scrap_qty), 0) AS scrap,
                COALESCE(sum(r.labor_hours), 0) AS labor_hours,
                COALESCE(sum(r.labor_cost), 0) AS labor_cost,
                COALESCE(sum(r.machine_cost + r.overhead_cost), 0) AS other_cost
         FROM production_order_step s
         LEFT JOIN (production_report r JOIN document d ON d.id = r.document_id
                    AND d.status = 'posted') ON r.step_id = s.id
         WHERE s.document_id = $1 GROUP BY s.seq ORDER BY s.seq",
    )
    .bind(order_id)
    .fetch_all(&mut *conn)
    .await?;
    // Per component: per unit made, its planned unit cost, its operation,
    // and what it left stock for.
    let components: Vec<(Decimal, Decimal, i32, Decimal)> = sqlx::query_as(
        "SELECT c.qty, COALESCE(c.planned_unit_cost, 0), c.operation_seq,
                COALESCE((SELECT sum(rc.value) FROM production_report_component rc
                          JOIN document d ON d.id = rc.document_id AND d.status = 'posted'
                          WHERE rc.component_id = c.id), 0)
         FROM production_order_component c WHERE c.document_id = $1",
    )
    .bind(order_id)
    .fetch_all(&mut *conn)
    .await?;
    let processed = |seq: i32| {
        actual
            .iter()
            .find(|a| a.seq == seq)
            .map_or(Decimal::ZERO, |a| a.good + a.scrap)
    };
    // Material: what left stock, less the plan for what each operation
    // processed.
    let mut material_actual = Decimal::ZERO;
    let mut material_standard = Decimal::ZERO;
    for (qty, cost, seq, value) in &components {
        material_actual += value;
        material_standard += qty / order.qty * cost * processed(*seq);
    }
    let mut labor_rate = Decimal::ZERO;
    let mut labor_efficiency = Decimal::ZERO;
    let mut overhead = Decimal::ZERO;
    let mut scrap = Decimal::ZERO;
    // The standard of a unit through each operation, run time only.
    let mut through = Decimal::ZERO;
    for step in &steps {
        if step.status == "skipped" {
            continue;
        }
        for (qty, cost, seq, _) in &components {
            if *seq == step.seq {
                through += qty / order.qty * cost;
            }
        }
        let basis = |hours: Decimal, crew: Decimal| {
            if step.overhead_basis == "machine" {
                hours
            } else {
                hours * crew
            }
        };
        through += step.run_hours
            * (step.crew_size * step.labor_rate
                + step.machine_rate
                + basis(Decimal::ONE, step.crew_size) * step.overhead_rate);
        let Some(done) = actual.iter().find(|a| a.seq == step.seq) else {
            continue;
        };
        let q = done.good + done.scrap;
        let earned_hours = if q.is_zero() {
            Decimal::ZERO
        } else {
            step.setup_hours + step.run_hours * q
        };
        let earned_labor_hours = earned_hours * step.crew_size;
        labor_rate += done.labor_cost - done.labor_hours * step.labor_rate;
        labor_efficiency += (done.labor_hours - earned_labor_hours) * step.labor_rate;
        overhead += done.other_cost
            - earned_hours * step.machine_rate
            - basis(earned_hours, step.crew_size) * step.overhead_rate;
        scrap += done.scrap * through;
    }
    let mut out: Vec<(&'static str, Decimal)> = vec![
        (
            "material_usage_variance",
            round_money(material_actual - material_standard, decimals),
        ),
        ("labor_rate_variance", round_money(labor_rate, decimals)),
        (
            "labor_efficiency_variance",
            round_money(labor_efficiency, decimals),
        ),
        ("overhead_variance", round_money(overhead, decimals)),
        ("scrap_variance", round_money(scrap, decimals)),
    ];
    let explained: Decimal = out.iter().map(|(_, amount)| *amount).sum();
    out.push(("production_variance", residual - explained));
    out.retain(|(_, amount)| !amount.is_zero());
    Ok(out)
}

#[async_trait]
impl Command for Close {
    type Input = CloseInput;
    type Output = document::DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.close",
            "Close a released production order tracked by operation, whether or not all of it \
             was made. What is left in work in progress is posted to variances, so that the \
             order leaves nothing in progress. For a product kept at standard cost they are \
             split by type against what the order planned at release, each to the account for \
             its purpose: material_usage_variance (components consumed less the plan for what \
             each operation processed), labor_rate_variance (labor hours at the rates of the \
             day less at the planned rates), labor_efficiency_variance (labor hours less the \
             standard hours for what was processed, at the planned rate), overhead_variance \
             (machine time and overhead less their standard for what was processed), \
             scrap_variance (scrapped units at their planned cost through the operation that \
             scrapped them); the rest, and all of it for a product at average cost, to \
             production_variance. A purpose without an account rule falls back to \
             production_variance. Work in progress is relieved from the account each report \
             posted to, even if the account rule for wip changed since. Components still reserved for the order are released. \
             Closing an order that is closed returns it unchanged.",
        )
        .from_states(&["released"])
        .permission("production_order:close")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CloseInput) -> Result<document::DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_ORDER, input.id, "close").await?;
        if doc.status == "closed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "released" {
            return Err(Error::state(format!(
                "a {} production order cannot be closed",
                doc.status
            )));
        }
        let order = crate::load_order(&mut *ctx.conn, doc.id).await?;
        if order.routing_id.is_none() {
            return Err(Error::state(
                "this production order is not tracked by operation: complete it instead",
            ));
        }
        let residual = wip_balance(&mut *ctx.conn, doc.id).await?;
        let found = variances(&mut *ctx.conn, doc.company_id, doc.id, &order, residual).await?;
        let held = wip_by_account(&mut *ctx.conn, doc.id).await?;
        if !found.is_empty() || held.iter().any(|(_, amount)| !amount.is_zero()) {
            let last_report: Option<NaiveDate> = sqlx::query_scalar(
                "SELECT max(d.doc_date) FROM production_report r
                 JOIN document d ON d.id = r.document_id
                 WHERE r.order_id = $1 AND d.status = 'posted'",
            )
            .bind(doc.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            let date = input
                .posting_date
                .unwrap_or_else(|| last_report.unwrap_or(doc.doc_date).max(doc.doc_date));
            let memo = doc.number.as_ref().map(|n| format!("Variances of {n}"));
            let posting = document::create_posting(ctx, &doc, date, memo).await?;
            let mut gl = vec![];
            for (purpose, amount) in &found {
                let account = account_or(
                    &mut *ctx.conn,
                    doc.company_id,
                    purpose,
                    "production_variance",
                    &[("item", order.item_id)],
                )
                .await?;
                gl.push(money_line(account, *amount, None));
            }
            // Relieved from the account each report posted to, even if the
            // account rule for wip changed since.
            for (account, amount) in held {
                let account = match account {
                    Some(account) => account,
                    None => wip_account(&mut *ctx.conn, doc.company_id, &order).await?,
                };
                gl.push(money_line(account, -amount, None));
            }
            let scopes = erpcraft_stock::locations(&mut *ctx.conn, [order.warehouse_id])
                .await?
                .scopes(order.warehouse_id, Some(order.item_id));
            for line in &mut gl {
                line.scopes.extend_from_slice(&scopes);
                if let Some(value) = order.cost_object_id {
                    line.dimensions = erpcraft_gl::Dimensions::Stated(vec![value]);
                }
            }
            gl.retain(|l| !(l.debit.is_zero() && l.credit.is_zero()));
            if !gl.is_empty() {
                erpcraft_gl::post(ctx, &posting, &gl).await?;
            }
        }
        erpcraft_stock::release(&mut *ctx.conn, doc.id).await?;
        document::transition(ctx, &mut doc, "closed").await?;
        document::view(ctx, doc).await
    }
}
