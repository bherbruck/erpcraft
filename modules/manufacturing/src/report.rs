//! Production reports: progress on one operation of an order tracked by
//! operation, in one shift.
//!
//! A report says how many good and how many scrapped units an operation
//! processed (with a reason for the scrap), how long it took, how many
//! people worked it and for how many machine hours. Posting it:
//!
//! - consumes the components named on it, and backflushes the operation's
//!   other components in proportion to the units processed;
//! - costs the time at the work center's rates of the report's date:
//!   labor (crew times hours), machine and overhead;
//! - debits all of that to work in progress (the account for `wip`),
//!   crediting each component's inventory account and the absorbed cost
//!   accounts (`absorbed_labor`, `absorbed_machine`, `absorbed_overhead`,
//!   each falling back to `absorbed_cost`);
//! - at the last operation (or earlier, where policy allows), receives the
//!   good units into stock and relieves work in progress: at standard for
//!   a product kept at standard cost, else at actual, its share of what the
//!   order holds in progress.
//!
//! A report is reversed by the normal reversal of its posting.

use chrono::NaiveDate;
use erpcraft_gl::GlLine;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    JsonSchema, PgConnection, Result, StateMeta, async_trait, company, new_id, round_money,
    schemars,
};
use erpcraft_stock::{Cost, LineLot, StockLine, lots};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::operations::{self, account_or, money_line};

pub(crate) const PRODUCTION_REPORT: &str = "production_report";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    order_id: Uuid,
    line_no: i32,
    work_center_id: Option<Uuid>,
    shift: Option<String>,
    #[serde(default)]
    good_qty: Decimal,
    #[serde(default)]
    scrap_qty: Decimal,
    scrap_reason_id: Option<Uuid>,
    #[serde(default)]
    hours: Decimal,
    crew_size: Option<Decimal>,
    #[serde(default)]
    machine_hours: Decimal,
    backflush: Option<bool>,
    receive_output: Option<bool>,
    #[serde(default)]
    finish: bool,
    #[serde(default)]
    output_lots: Vec<LineLot>,
    #[serde(default)]
    components: Vec<ComponentInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ComponentInput {
    /// The stored line, when read before.
    #[allow(dead_code)]
    id: Option<Uuid>,
    component_id: Uuid,
    qty: Decimal,
    #[serde(default)]
    lots: Vec<LineLot>,
}

#[derive(Debug, sqlx::FromRow)]
struct Report {
    order_id: Uuid,
    step_id: Uuid,
    work_center_id: Uuid,
    good_qty: Decimal,
    scrap_qty: Decimal,
    hours: Decimal,
    crew_size: Decimal,
    machine_hours: Decimal,
    backflush: bool,
    receive_output: Option<bool>,
    finish: bool,
    output_lots: Value,
    output_qty: Option<Decimal>,
}

async fn load_report(conn: &mut PgConnection, id: Uuid) -> Result<Report> {
    Ok(sqlx::query_as(
        "SELECT order_id, step_id, work_center_id, good_qty, scrap_qty, hours, crew_size,
                machine_hours, backflush, receive_output, finish, output_lots, output_qty
         FROM production_report WHERE document_id = $1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?)
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct ReportComponent {
    id: Uuid,
    line_no: i32,
    component_id: Uuid,
    item_id: Uuid,
    qty: Decimal,
    lots: Value,
    explicit: bool,
    value: Option<Decimal>,
}

async fn load_components(conn: &mut PgConnection, id: Uuid) -> Result<Vec<ReportComponent>> {
    Ok(sqlx::query_as(
        "SELECT rc.id, rc.line_no, rc.component_id, c.item_id, trim_scale(rc.qty) AS qty,
                rc.lots, rc.explicit, rc.value
         FROM production_report_component rc
         JOIN production_order_component c ON c.id = rc.component_id
         WHERE rc.document_id = $1 ORDER BY rc.line_no",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

fn check_amount(value: Decimal, field: &str, what: &str) -> Result<()> {
    if value < Decimal::ZERO || value.normalize().scale() > 6 {
        return Err(Error::field(
            field,
            format!("{what} is zero or more, with at most 6 decimal places"),
        ));
    }
    Ok(())
}

pub(crate) struct ProductionReport;

#[async_trait]
impl DocumentHandler for ProductionReport {
    fn transforms_lots(&self) -> bool {
        true
    }

    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: PRODUCTION_REPORT.into(),
            module: String::new(),
            label: "Production report".into(),
            number_prefix: "OPR".into(),
            fields: vec![
                FieldMeta::new(
                    "order_id",
                    "Production order",
                    FieldType::document_in("production_order", &["released"]),
                )
                .required()
                .help("A released production order tracked by operation."),
                FieldMeta::new("line_no", "Operation", FieldType::Int)
                    .required()
                    .help("The line number of the operation on the order."),
                FieldMeta::new(
                    "work_center_id",
                    "Work center",
                    FieldType::link("work_center"),
                )
                .help(
                    "Where it was done: the operation's work center (when left out) or its \
                         alternate or parallel one.",
                ),
                FieldMeta::new("shift", "Shift", FieldType::Text)
                    .help("The shift the work was done in; the report's date is the day."),
                FieldMeta::new("good_qty", "Good", FieldType::Decimal)
                    .quantity()
                    .help("Units that passed the operation, in the product's stock unit."),
                FieldMeta::new("scrap_qty", "Scrap", FieldType::Decimal)
                    .quantity()
                    .help("Units scrapped at the operation, in the product's stock unit."),
                FieldMeta::new(
                    "scrap_reason_id",
                    "Scrap reason",
                    FieldType::link("scrap_reason"),
                )
                .help("Required with scrap."),
                FieldMeta::new("hours", "Hours", FieldType::Decimal)
                    .quantity()
                    .help("Elapsed hours worked on the operation."),
                FieldMeta::new("crew_size", "Crew", FieldType::Decimal)
                    .quantity()
                    .help(
                        "People who worked those hours: labor is crew times hours. The \
                         operation's crew when left out.",
                    ),
                FieldMeta::new("machine_hours", "Machine hours", FieldType::Decimal)
                    .quantity()
                    .help("Hours the work center's machine ran."),
                FieldMeta::new("backflush", "Backflush", FieldType::Bool).help(
                    "Consume the operation's backflushed components in proportion to the units \
                     processed (good plus scrap). True when left out.",
                ),
                FieldMeta::new("receive_output", "Receive output", FieldType::Bool).help(
                    "Receive the good units into stock. True at the last operation when left \
                     out; earlier only where the policy production_report.early_output allows.",
                ),
                FieldMeta::new("finish", "Finish the operation", FieldType::Bool)
                    .help("The operation is done with this report."),
                FieldMeta::new("output_lots", "Output lots", FieldType::Json).help(
                    "For a product tracked by lot or serial number: the lots received, as a \
                     list of { lot, qty } adding up to the good quantity.",
                ),
                FieldMeta::new("item_id", "Product", FieldType::link("item")).readonly(),
                FieldMeta::new("labor_hours", "Labor hours", FieldType::Decimal)
                    .quantity()
                    .readonly(),
                FieldMeta::new("labor_cost", "Labor", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("machine_cost", "Machine", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("overhead_cost", "Overhead", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("material_cost", "Material", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("output_qty", "Received", FieldType::Decimal)
                    .quantity()
                    .readonly(),
                FieldMeta::new("output_value", "Received for", FieldType::Decimal)
                    .money()
                    .readonly(),
            ],
            collections: vec![CollectionMeta {
                name: "components".into(),
                label: "Components".into(),
                fields: vec![
                    FieldMeta::line_id(),
                    FieldMeta::line_no(),
                    FieldMeta::new(
                        "component_id",
                        "Component line",
                        FieldType::line_of("order_id", "production_order", "components"),
                    )
                    .required()
                    .help("The order's component line (its id in the order's components)."),
                    FieldMeta::new("item_id", "Item", FieldType::link("item")).readonly(),
                    FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                        .quantity()
                        .unit_of("item_id", "uom")
                        .required(),
                    lots::field(),
                    FieldMeta::new("explicit", "Named", FieldType::Bool)
                        .readonly()
                        .help("Named on the report; otherwise backflushed when it was posted."),
                    FieldMeta::new("value", "Value", FieldType::Decimal)
                        .money()
                        .readonly(),
                ],
            }],
            states: vec![
                StateMeta::editable("draft", "Draft"),
                StateMeta::locked("posted", "Posted"),
                StateMeta::locked("reversed", "Reversed"),
            ],
            initial_state: "draft".into(),
            transitions: vec![
                ("draft".into(), "posted".into()),
                ("posted".into(), "reversed".into()),
            ],
            summary: vec![
                FieldMeta::new("good_qty", "Good", FieldType::Decimal)
                    .quantity()
                    .readonly(),
                FieldMeta::new("scrap_qty", "Scrap", FieldType::Decimal)
                    .quantity()
                    .readonly(),
            ],
            ..DocTypeMeta::default()
        }
    }

    /// Whether the quantities fit what the operation before passed on, and
    /// the order is still released, is decided when the report is posted.
    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "production report body")?;
        check_amount(body.good_qty, "good_qty", "the good quantity")?;
        check_amount(body.scrap_qty, "scrap_qty", "the scrapped quantity")?;
        check_amount(body.hours, "hours", "the hours")?;
        check_amount(body.machine_hours, "machine_hours", "the machine hours")?;
        if body.good_qty.is_zero()
            && body.scrap_qty.is_zero()
            && body.hours.is_zero()
            && body.machine_hours.is_zero()
            && body.components.is_empty()
        {
            return Err(Error::validation(
                "a report gives quantities, hours or components",
            ));
        }
        if !body.scrap_qty.is_zero() && body.scrap_reason_id.is_none() {
            return Err(Error::field(
                "scrap_reason_id",
                "scrap needs a reason (a scrap_reason)",
            ));
        }
        if let Some(reason) = body.scrap_reason_id {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM scrap_reason WHERE id = $1)")
                    .bind(reason)
                    .fetch_one(&mut *ctx.conn)
                    .await?;
            if !exists {
                return Err(Error::field(
                    "scrap_reason_id",
                    "scrap_reason_id must be a scrap reason",
                ));
            }
        }
        // The order: one of the report's company, tracked by operation. Any
        // other answers the same, whether or not it exists.
        let step: Option<(Uuid, Uuid, Option<Uuid>, Decimal)> = sqlx::query_as(
            "SELECT s.id, s.work_center_id, s.alternate_work_center_id, s.crew_size
             FROM production_order_step s JOIN document d ON d.id = s.document_id
             WHERE d.id = $1 AND d.company_id = $2 AND d.doc_type = 'production_order'
               AND s.line_no = $3",
        )
        .bind(body.order_id)
        .bind(doc.company_id)
        .bind(body.line_no)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some((step, center, alternate, crew)) = step else {
            return Err(Error::field(
                "line_no",
                "order_id and line_no must name an operation of a production order of this \
                 company tracked by operation",
            ));
        };
        let work_center = body.work_center_id.unwrap_or(center);
        if work_center != center && Some(work_center) != alternate {
            return Err(Error::field(
                "work_center_id",
                "the work center is the operation's own or its alternate or parallel one",
            ));
        }
        let crew = body.crew_size.unwrap_or(crew);
        if crew <= Decimal::ZERO || crew.normalize().scale() > 2 {
            return Err(Error::field(
                "crew_size",
                "the crew is more than zero, with at most 2 decimal places",
            ));
        }
        let shift = body
            .shift
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        lots::check("output_lots", 1, &body.output_lots)?;
        sqlx::query(
            "INSERT INTO production_report (document_id, order_id, step_id, work_center_id, shift,
                 good_qty, scrap_qty, scrap_reason_id, hours, crew_size, machine_hours, backflush,
                 receive_output, finish, output_lots)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
             ON CONFLICT (document_id) DO UPDATE SET
                order_id = EXCLUDED.order_id, step_id = EXCLUDED.step_id,
                work_center_id = EXCLUDED.work_center_id, shift = EXCLUDED.shift,
                good_qty = EXCLUDED.good_qty, scrap_qty = EXCLUDED.scrap_qty,
                scrap_reason_id = EXCLUDED.scrap_reason_id, hours = EXCLUDED.hours,
                crew_size = EXCLUDED.crew_size, machine_hours = EXCLUDED.machine_hours,
                backflush = EXCLUDED.backflush, receive_output = EXCLUDED.receive_output,
                finish = EXCLUDED.finish, output_lots = EXCLUDED.output_lots",
        )
        .bind(doc.id)
        .bind(body.order_id)
        .bind(step)
        .bind(work_center)
        .bind(shift)
        .bind(body.good_qty)
        .bind(body.scrap_qty)
        .bind(body.scrap_reason_id)
        .bind(body.hours)
        .bind(crew)
        .bind(body.machine_hours)
        .bind(body.backflush.unwrap_or(true))
        .bind(body.receive_output)
        .bind(body.finish)
        .bind(serde_json::to_value(&body.output_lots).unwrap_or_default())
        .execute(&mut *ctx.conn)
        .await?;
        sqlx::query("DELETE FROM production_report_component WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        for (index, line) in body.components.iter().enumerate() {
            let n = index + 1;
            if line.qty <= Decimal::ZERO || line.qty.normalize().scale() > 6 {
                return Err(Error::line(
                    "components",
                    n,
                    Some("qty"),
                    "the quantity is more than zero, with at most 6 decimal places",
                ));
            }
            lots::check("components", n, &line.lots)?;
            let ours: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM production_order_component
                                WHERE id = $1 AND document_id = $2)",
            )
            .bind(line.component_id)
            .bind(body.order_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if !ours {
                return Err(Error::line(
                    "components",
                    n,
                    Some("component_id"),
                    "not a component line of the order",
                ));
            }
            sqlx::query(
                "INSERT INTO production_report_component (id, document_id, line_no, component_id,
                     qty, lots, explicit)
                 VALUES ($1, $2, $3, $4, $5, $6, true)",
            )
            .bind(new_id())
            .bind(doc.id)
            .bind(n as i32)
            .bind(line.component_id)
            .bind(line.qty)
            .bind(serde_json::to_value(&line.lots).unwrap_or_default())
            .execute(&mut *ctx.conn)
            .await
            .map_err(|e| match e {
                sqlx::Error::Database(d) if d.is_unique_violation() => Error::line(
                    "components",
                    n,
                    Some("component_id"),
                    "the component is named twice",
                ),
                e => e.into(),
            })?;
        }
        Ok(())
    }

    async fn summary_of(
        &self,
        _conn: &mut PgConnection,
        _doc: &Document,
        body: &Value,
    ) -> Result<Value> {
        Ok(json!({ "good_qty": body["good_qty"], "scrap_qty": body["scrap_qty"] }))
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        #[derive(sqlx::FromRow)]
        struct Row {
            order_id: Uuid,
            line_no: i32,
            work_center_id: Uuid,
            shift: Option<String>,
            good_qty: Decimal,
            scrap_qty: Decimal,
            scrap_reason_id: Option<Uuid>,
            hours: Decimal,
            crew_size: Decimal,
            machine_hours: Decimal,
            backflush: bool,
            receive_output: Option<bool>,
            finish: bool,
            output_lots: Value,
            item_id: Uuid,
            labor_hours: Option<Decimal>,
            labor_cost: Option<Decimal>,
            machine_cost: Option<Decimal>,
            overhead_cost: Option<Decimal>,
            material_cost: Option<Decimal>,
            output_qty: Option<Decimal>,
            output_value: Option<Decimal>,
        }
        let r: Row = sqlx::query_as(
            "SELECT r.order_id, s.line_no, r.work_center_id, r.shift,
                    trim_scale(r.good_qty) AS good_qty, trim_scale(r.scrap_qty) AS scrap_qty,
                    r.scrap_reason_id, trim_scale(r.hours) AS hours,
                    trim_scale(r.crew_size) AS crew_size,
                    trim_scale(r.machine_hours) AS machine_hours, r.backflush, r.receive_output,
                    r.finish, r.output_lots, b.item_id, trim_scale(r.labor_hours) AS labor_hours,
                    r.labor_cost, r.machine_cost, r.overhead_cost, r.material_cost,
                    trim_scale(r.output_qty) AS output_qty, r.output_value
             FROM production_report r
             JOIN production_order_step s ON s.id = r.step_id
             JOIN production_order o ON o.document_id = r.order_id
             JOIN bom b ON b.id = o.bom_id
             WHERE r.document_id = $1",
        )
        .bind(doc.id)
        .fetch_one(&mut *conn)
        .await?;
        Ok(json!({
            "order_id": r.order_id,
            "line_no": r.line_no,
            "work_center_id": r.work_center_id,
            "shift": r.shift,
            "good_qty": r.good_qty,
            "scrap_qty": r.scrap_qty,
            "scrap_reason_id": r.scrap_reason_id,
            "hours": r.hours,
            "crew_size": r.crew_size,
            "machine_hours": r.machine_hours,
            "backflush": r.backflush,
            "receive_output": r.receive_output,
            "finish": r.finish,
            "output_lots": r.output_lots,
            "item_id": r.item_id,
            "labor_hours": r.labor_hours,
            "labor_cost": r.labor_cost,
            "machine_cost": r.machine_cost,
            "overhead_cost": r.overhead_cost,
            "material_cost": r.material_cost,
            "output_qty": r.output_qty,
            "output_value": r.output_value,
            "components": load_components(conn, doc.id).await?,
        }))
    }
}

// ----------------------------------------------------------------- post

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PostInput {
    /// Production report id.
    id: Uuid,
}

pub(crate) struct Post;

/// Lock the order a report is about and check it takes reports.
async fn lock_order(conn: &mut PgConnection, order_id: Uuid) -> Result<Document> {
    let order: Document = sqlx::query_as(
        "SELECT * FROM document WHERE id = $1 AND doc_type = 'production_order' FOR UPDATE",
    )
    .bind(order_id)
    .fetch_one(&mut *conn)
    .await?;
    if order.status != "released" {
        return Err(Error::state(format!(
            "the production order is {}: reports are posted and reversed only while it is \
             released",
            order.status
        )));
    }
    Ok(order)
}

#[async_trait]
impl Command for Post {
    type Input = PostInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_report.post",
            "Post a production report on an operation of a released production order tracked \
             by operation. Good plus scrap may not exceed what the operation before passed on \
             (the order's quantity for the first), less what was reported already, unless the \
             policy production_operation.over_report allows. Components named on the report are \
             consumed, and the operation's backflushed components in proportion to good plus \
             scrap; labor (crew times hours), machine and overhead time are costed at the work \
             center's rates of the report's date. All of it is debited to the account for wip. \
             At the last operation, or earlier where production_report.early_output allows, \
             the good units are received into stock and relieve work in progress: at standard \
             for a product kept at standard cost (refused if it has no standard), else at \
             their share of what the order holds in progress. Units received leave the flow: \
             the next operation takes only what was passed on and not received, and the order \
             receives in all no more than it started (the order's quantity, or what the first \
             operation processed if more, or once it is done) less what was scrapped, unless \
             production_operation.over_report allows. The operation becomes in progress (done with `finish`), and the next \
             one ready once this one passed something on.",
        )
        .from_states(&["draft"])
        .permission("production_report:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_REPORT, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} production report cannot be posted",
                doc.status
            )));
        }
        let report = load_report(&mut *ctx.conn, doc.id).await?;
        let order_doc = lock_order(&mut *ctx.conn, report.order_id).await?;
        let order = crate::load_order(&mut *ctx.conn, order_doc.id).await?;
        let line_no: i32 =
            sqlx::query_scalar("SELECT line_no FROM production_order_step WHERE id = $1")
                .bind(report.step_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let step = operations::lock_step(&mut *ctx.conn, order_doc.id, line_no)
            .await?
            .ok_or_else(|| Error::internal("the report's operation is gone"))?;
        if ["done", "skipped"].contains(&step.status.as_str()) {
            return Err(Error::state(format!(
                "operation {} is {}: it takes no more reports",
                step.seq, step.status
            )));
        }
        let company_id = doc.company_id;

        // The quantity rule.
        let processed = report.good_qty + report.scrap_qty;
        if !processed.is_zero() {
            let (passed, first) =
                operations::passed_on(&mut *ctx.conn, order_doc.id, &step).await?;
            let (good, scrap) = operations::reported(&mut *ctx.conn, step.id).await?;
            operations::check_quantity(
                ctx,
                company_id,
                step.seq,
                processed,
                passed - good - scrap,
                first,
            )
            .await?;
        }

        // Output: at the last operation, or earlier by policy.
        let last: i32 = sqlx::query_scalar(
            "SELECT max(seq) FROM production_order_step
             WHERE document_id = $1 AND status <> 'skipped'",
        )
        .bind(order_doc.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let is_last = step.seq == last;
        let receive = report.receive_output.unwrap_or(is_last) && !report.good_qty.is_zero();
        // What the order still holds, in units: what it started less what
        // was received and scrapped, this report's scrap included. A
        // receipt takes no more than that, unless the over-report policy
        // allows, so units received early are not received again later.
        let open = if receive {
            let (received, scrapped) =
                operations::received_and_scrapped(&mut *ctx.conn, order_doc.id).await?;
            let started = operations::started(
                &mut *ctx.conn,
                order_doc.id,
                order.qty,
                (step.id, processed),
            )
            .await?;
            let open = started - received - scrapped - report.scrap_qty;
            let first = operations::previous_step(&mut *ctx.conn, order_doc.id, step.seq)
                .await?
                .is_none();
            operations::check_receipt(ctx, company_id, step.seq, report.good_qty, open, first)
                .await?;
            open
        } else {
            Decimal::ZERO
        };
        if receive && !is_last {
            let code: String = sqlx::query_scalar("SELECT code FROM work_center WHERE id = $1")
                .bind(report.work_center_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
            let facts = json!({ "operation_seq": step.seq, "work_center_code": code });
            ctx.policy(operations::EARLY_OUTPUT, company_id)
                .await?
                .decide(facts)?;
        }

        // The time, at the work center's rates of the day.
        let decimals = company::currency_decimals(&mut *ctx.conn, company_id).await?;
        let labor_hours = (report.hours * report.crew_size).round_dp(6);
        let (labor, machine, overhead) = if report.hours.is_zero() && report.machine_hours.is_zero()
        {
            (Decimal::ZERO, Decimal::ZERO, Decimal::ZERO)
        } else {
            let Some(rates) =
                operations::rates_on(&mut *ctx.conn, report.work_center_id, doc.doc_date).await?
            else {
                return Err(Error::validation(format!(
                    "the work center has no rates on {}: add a work_center_rate",
                    doc.doc_date
                )));
            };
            let basis = if rates.overhead_basis == "machine" {
                report.machine_hours
            } else {
                labor_hours
            };
            (
                round_money(labor_hours * rates.labor_rate, decimals),
                round_money(report.machine_hours * rates.machine_rate, decimals),
                round_money(basis * rates.overhead_rate, decimals),
            )
        };

        // Components: those named, then the operation's backflushed ones.
        let named = load_components(&mut *ctx.conn, doc.id).await?;
        if report.backflush && !processed.is_zero() {
            let first: i32 = sqlx::query_scalar(
                "SELECT min(seq) FROM production_order_step WHERE document_id = $1",
            )
            .bind(order_doc.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            let flushed: Vec<(Uuid, Decimal)> = sqlx::query_as(
                "SELECT id, qty FROM production_order_component
                 WHERE document_id = $1 AND issue_method = 'backflush'
                   AND COALESCE(operation_seq, $3) = $2
                 ORDER BY line_no",
            )
            .bind(order_doc.id)
            .bind(step.seq)
            .bind(first)
            .fetch_all(&mut *ctx.conn)
            .await?;
            let mut line_no = named.len() as i32;
            for (component, qty) in flushed {
                if named.iter().any(|n| n.component_id == component) {
                    continue;
                }
                let take = (qty * processed / order.qty).round_dp(6);
                if take.is_zero() {
                    continue;
                }
                line_no += 1;
                sqlx::query(
                    "INSERT INTO production_report_component (id, document_id, line_no,
                         component_id, qty, explicit)
                     VALUES ($1, $2, $3, $4, $5, false)",
                )
                .bind(new_id())
                .bind(doc.id)
                .bind(line_no)
                .bind(component)
                .bind(take)
                .execute(&mut *ctx.conn)
                .await?;
            }
        }
        let components = load_components(&mut *ctx.conn, doc.id).await?;

        let has_time = !(labor.is_zero() && machine.is_zero() && overhead.is_zero());
        let mut material = Decimal::ZERO;
        let mut output_value = Decimal::ZERO;
        let mut wip_used = None;
        if !components.is_empty() || has_time || receive {
            let wip = operations::wip_account(&mut *ctx.conn, company_id, &order).await?;
            wip_used = Some(wip);
            let posting =
                document::create_posting(ctx, &doc, doc.doc_date, doc.memo.clone()).await?;
            let pairs = components
                .iter()
                .map(|c| c.item_id)
                .chain(receive.then_some(order.item_id))
                .map(|item| (item, order.warehouse_id))
                .collect();
            erpcraft_stock::lock_levels(&mut *ctx.conn, company_id, pairs).await?;
            let product_scopes = erpcraft_stock::locations(&mut *ctx.conn, [order.warehouse_id])
                .await?
                .scopes(order.warehouse_id, Some(order.item_id));
            let mut gl: Vec<GlLine> = vec![];

            // Components into work in progress.
            if !components.is_empty() {
                let mut issues = vec![];
                for c in &components {
                    let named: Vec<LineLot> =
                        serde_json::from_value(c.lots.clone()).unwrap_or_default();
                    let lots = lots::resolve(
                        &mut *ctx.conn,
                        company_id,
                        c.item_id,
                        -c.qty,
                        &named,
                        lots::At {
                            collection: "components",
                            line_no: c.line_no as usize,
                        },
                    )
                    .await?;
                    issues.push(StockLine {
                        item_id: c.item_id,
                        warehouse_id: order.warehouse_id,
                        qty: -c.qty,
                        cost: None,
                        source_line_id: Some(c.component_id),
                        lots,
                        hu_id: None,
                        cost_object_id: order.cost_object_id,
                    });
                }
                let consumed = erpcraft_stock::post(ctx, &posting, &issues, "production").await?;
                let scopes = erpcraft_stock::line_scopes(&mut *ctx.conn, &consumed).await?;
                for (entry, c) in consumed.iter().zip(&components) {
                    let account = erpcraft_gl::account_for(
                        &mut *ctx.conn,
                        company_id,
                        "inventory",
                        &[("item", c.item_id), ("warehouse", order.warehouse_id)],
                    )
                    .await?;
                    let value = -entry.value;
                    material += value;
                    sqlx::query("UPDATE production_report_component SET value = $2 WHERE id = $1")
                        .bind(c.id)
                        .bind(value)
                        .execute(&mut *ctx.conn)
                        .await?;
                    let about = scopes.get(&c.component_id).cloned().unwrap_or_default();
                    gl.push(money_line(account, -value, Some(c.component_id)).about(&about));
                    gl.push(money_line(wip, value, Some(c.component_id)).about(&product_scopes));
                }
            }

            // Time into work in progress, against the absorbed cost accounts.
            if has_time {
                let activity: Uuid =
                    sqlx::query_scalar("SELECT activity_id FROM work_center WHERE id = $1")
                        .bind(report.work_center_id)
                        .fetch_one(&mut *ctx.conn)
                        .await?;
                let scopes = [
                    ("work_center", report.work_center_id),
                    ("cost_activity", activity),
                ];
                for (purpose, amount) in [
                    ("absorbed_labor", labor),
                    ("absorbed_machine", machine),
                    ("absorbed_overhead", overhead),
                ] {
                    if amount.is_zero() {
                        continue;
                    }
                    let account = account_or(
                        &mut *ctx.conn,
                        company_id,
                        purpose,
                        "absorbed_cost",
                        &scopes,
                    )
                    .await?;
                    if crate::carries_stock(&mut *ctx.conn, company_id, account, wip, &[]).await? {
                        return Err(Error::validation(format!(
                            "the account for {purpose} carries stock or work in progress: \
                             absorbed cost is credited to an expense or absorption account; \
                             change the account rule"
                        )));
                    }
                    gl.push(money_line(account, -amount, None).about(&product_scopes));
                    gl.push(money_line(wip, amount, None).about(&product_scopes));
                }
            }

            // Output out of work in progress.
            if receive {
                use erpcraft_stock::costing::{Method, method};
                let value = if method(&mut *ctx.conn, company_id, order.item_id).await?
                    == Method::Standard
                {
                    let Some(standard) = erpcraft_stock::site_cost::standard_at(
                        &mut *ctx.conn,
                        company_id,
                        order.item_id,
                        order.warehouse_id,
                    )
                    .await?
                    else {
                        let code: String =
                            sqlx::query_scalar("SELECT code FROM item WHERE id = $1")
                                .bind(order.item_id)
                                .fetch_one(&mut *ctx.conn)
                                .await?;
                        return Err(Error::validation(format!(
                            "item {code} is kept at standard cost but has no standard here: \
                             activate a cost version with its standard before receiving it"
                        )));
                    };
                    round_money(standard.unit_cost * report.good_qty, decimals)
                } else {
                    // Its share of what the order holds in progress, this
                    // report's costs included: the good units over what
                    // the order still holds (`open`), which counts units
                    // the first operation made beyond the order's quantity.
                    let held = operations::wip_balance(&mut *ctx.conn, order_doc.id).await?
                        + material
                        + labor
                        + machine
                        + overhead;
                    let share = if report.good_qty >= open {
                        held
                    } else {
                        round_money(held * report.good_qty / open, decimals)
                    };
                    share.max(Decimal::ZERO)
                };
                let named: Vec<LineLot> =
                    serde_json::from_value(report.output_lots.clone()).unwrap_or_default();
                let lots = lots::resolve(
                    &mut *ctx.conn,
                    company_id,
                    order.item_id,
                    report.good_qty,
                    &named,
                    lots::At {
                        collection: "output_lots",
                        line_no: 1,
                    },
                )
                .await?;
                let made = erpcraft_stock::post(
                    ctx,
                    &posting,
                    &[StockLine {
                        item_id: order.item_id,
                        warehouse_id: order.warehouse_id,
                        qty: report.good_qty,
                        cost: Some(Cost::Total(value)),
                        source_line_id: None,
                        lots,
                        hu_id: None,
                        cost_object_id: order.cost_object_id,
                    }],
                    "production",
                )
                .await?;
                let product_account = erpcraft_gl::account_for(
                    &mut *ctx.conn,
                    company_id,
                    "inventory",
                    &[("item", order.item_id), ("warehouse", order.warehouse_id)],
                )
                .await?;
                let in_stock: Decimal = made.iter().map(|e| e.value).sum();
                let variance: Decimal = made.iter().map(|e| e.variance).sum();
                let std_variance: Decimal = made.iter().map(|e| e.std_variance).sum();
                gl.push(money_line(product_account, in_stock, None).about(&product_scopes));
                gl.push(money_line(wip, -value, None).about(&product_scopes));
                if !variance.is_zero() {
                    let account = erpcraft_gl::account_for(
                        &mut *ctx.conn,
                        company_id,
                        "stock_variance",
                        &[("item", order.item_id), ("warehouse", order.warehouse_id)],
                    )
                    .await?;
                    gl.push(money_line(account, variance, None).about(&product_scopes));
                }
                if !std_variance.is_zero() {
                    let account = erpcraft_gl::account_for(
                        &mut *ctx.conn,
                        company_id,
                        "production_variance",
                        &[("item", order.item_id)],
                    )
                    .await?;
                    gl.push(money_line(account, std_variance, None).about(&product_scopes));
                }
                output_value = value;
            }

            gl.retain(|l| !(l.debit.is_zero() && l.credit.is_zero()));
            if let Some(value) = order.cost_object_id {
                for line in &mut gl {
                    line.dimensions = erpcraft_gl::Dimensions::Stated(vec![value]);
                }
            }
            if !gl.is_empty() {
                erpcraft_gl::post(ctx, &posting, &gl).await?;
            }
        }

        sqlx::query(
            "UPDATE production_report SET labor_hours = $2, labor_cost = $3, machine_cost = $4,
                 overhead_cost = $5, material_cost = $6, output_qty = $7, output_value = $8,
                 wip_account_id = $9
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(labor_hours)
        .bind(labor)
        .bind(machine)
        .bind(overhead)
        .bind(material)
        .bind(if receive {
            report.good_qty
        } else {
            Decimal::ZERO
        })
        .bind(output_value)
        .bind(wip_used)
        .execute(&mut *ctx.conn)
        .await?;

        // The operation's status, and the next one's.
        let status = if report.finish { "done" } else { "in_progress" };
        if step.status != status {
            operations::set_status(&mut *ctx.conn, step.id, status).await?;
        }
        if report.finish || !report.good_qty.is_zero() {
            operations::ready_next(&mut *ctx.conn, order_doc.id, step.seq).await?;
        }
        if !components.is_empty() {
            operations::reserve_rest(
                &mut *ctx.conn,
                company_id,
                order_doc.id,
                order.warehouse_id,
                Some(doc.id),
            )
            .await?;
        }
        ctx.touch("document", order_doc.id);
        document::transition(ctx, &mut doc, "posted").await?;
        document::view(ctx, doc).await
    }
}

// --------------------------------------------------------------- reverse

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReverseInput {
    /// Production report id.
    id: Uuid,
    /// Accounting date of the reversal. Defaults to the date of the
    /// original posting.
    posting_date: Option<NaiveDate>,
    /// Memo of the reversing posting. Defaults to "Reversal of" and the
    /// document number.
    memo: Option<String>,
}

pub(crate) struct Reverse;

#[async_trait]
impl Command for Reverse {
    type Input = ReverseInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_report.reverse",
            "Reverse a posted production report while its order is released: a second posting \
             puts its components back, takes its output out of stock and its time out of work \
             in progress, in every ledger, and its quantities no longer count. Refused if the \
             operation after it already reported more than this operation would then have \
             passed on, unless the policy production_operation.over_report allows, and if its \
             output has since left the warehouse. The next operation goes back to pending if \
             this one then has passed nothing on, is not done, and nothing was reported there.",
        )
        .from_states(&["posted"])
        .destructive()
        .permission("production_report:reverse")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_REPORT, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} production report cannot be reversed",
                doc.status
            )));
        }
        let report = load_report(&mut *ctx.conn, doc.id).await?;
        let order_doc = lock_order(&mut *ctx.conn, report.order_id).await?;
        let order = crate::load_order(&mut *ctx.conn, order_doc.id).await?;
        let line_no: i32 =
            sqlx::query_scalar("SELECT line_no FROM production_order_step WHERE id = $1")
                .bind(report.step_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let step = operations::lock_step(&mut *ctx.conn, order_doc.id, line_no)
            .await?
            .ok_or_else(|| Error::internal("the report's operation is gone"))?;
        // What the next operation took must still have come from here.
        // What it passed on is its good quantity less what it received.
        let passed = report.good_qty - report.output_qty.unwrap_or_default();
        let next = operations::next_step(&mut *ctx.conn, order_doc.id, step.seq).await?;
        if !passed.is_zero()
            && let Some(next) = &next
        {
            let left = operations::passed_on_from(&mut *ctx.conn, step.id).await?;
            let (next_good, next_scrap) = operations::reported(&mut *ctx.conn, next.id).await?;
            operations::check_quantity(
                ctx,
                doc.company_id,
                next.seq,
                next_good + next_scrap,
                left - passed,
                false,
            )
            .await?;
        }
        let postings = document::postings_for(&mut *ctx.conn, doc.id).await?;
        if let Some(original) = postings.iter().find(|p| p.reverses_id.is_none()) {
            let memo = input
                .memo
                .or_else(|| doc.number.as_ref().map(|n| format!("Reversal of {n}")));
            document::reverse_posting(ctx, original.id, input.posting_date, memo).await?;
        }
        document::transition(ctx, &mut doc, "reversed").await?;
        // The operation goes back to where its remaining reports leave it.
        let left: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM production_report r
                            JOIN document d ON d.id = r.document_id
                            WHERE r.step_id = $1 AND d.status = 'posted')",
        )
        .bind(step.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let mut status = step.status.clone();
        if !left && step.status == "in_progress" || report.finish && step.status == "done" {
            status = if left { "in_progress" } else { "ready" }.to_owned();
            operations::set_status(&mut *ctx.conn, step.id, &status).await?;
        }
        // The next operation was made ready by this one being done or
        // passing something on; with neither left, and nothing reported
        // there, it waits again.
        if let Some(next) = &next
            && next.status == "ready"
            && status != "done"
        {
            let (good, _) = operations::reported(&mut *ctx.conn, step.id).await?;
            let (next_good, next_scrap) = operations::reported(&mut *ctx.conn, next.id).await?;
            if good.is_zero() && (next_good + next_scrap).is_zero() {
                operations::set_status(&mut *ctx.conn, next.id, "pending").await?;
            }
        }
        operations::reserve_rest(
            &mut *ctx.conn,
            doc.company_id,
            order_doc.id,
            order.warehouse_id,
            None,
        )
        .await?;
        ctx.touch("document", order_doc.id);
        document::view(ctx, doc).await
    }
}
