//! Manufacturing module. Uses only the public module API of the kernel, the
//! stock ledger and the general ledger, as a module outside this
//! repository would.
//!
//! A bill of materials says what a product is made of. A production order
//! makes the product: completing it takes the components out of stock and
//! brings the product in, in one posting, so that the product is worth
//! exactly what was consumed.

use std::str::FromStr;
use std::sync::Arc;

use chrono::NaiveDate;
use erpcraft_gl::GlLine;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, Decision, DocTypeMeta, DynCommand,
    EntityMeta, Error, FieldMeta, FieldType, JsonSchema, Migration, Module, PgConnection,
    PolicyPoint, Registry, Result, StateMeta, async_trait, command, company, new_id, round_money,
    schemars,
};
use erpcraft_stock::{Cost, LineLot, StockLine, lots};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

mod operations;
mod report;
mod report_views;
mod routing;
mod hold;
mod batch;
mod outputs;
mod specs;
pub mod versions;

const PRODUCTION_ORDER: &str = "production_order";

pub struct ManufacturingModule;

/// The policy point asked when a production order is released.
pub const INACTIVE_BOM: &str = "production_order.inactive_bom";
/// The policy point asked for each operation when an order is released.
pub const INACTIVE_WORK_CENTER: &str = "production_order.inactive_work_center";

impl Module for ManufacturingModule {
    fn catalogues(&self) -> Vec<(&'static str, &'static str)> {
        erpcraft_kernel::catalogues!()
    }

    fn name(&self) -> &'static str {
        "manufacturing"
    }

    fn depends_on(&self) -> Vec<&'static str> {
        vec!["gl", "stock"]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "manufacturing",
                sql: include_str!("../migrations/0001_manufacturing.sql"),
            },
            Migration {
                version: 2,
                name: "inventory_account_rule",
                sql: include_str!("../migrations/0002_inventory_account_rule.sql"),
            },
            Migration {
                version: 3,
                name: "activities",
                sql: include_str!("../migrations/0003_activities.sql"),
            },
            Migration {
                version: 4,
                name: "routing",
                sql: include_str!("../migrations/0004_routing.sql"),
            },
            Migration {
                version: 5,
                name: "units",
                sql: include_str!("../migrations/0005_units.sql"),
            },
            Migration {
                version: 6,
                name: "dates",
                sql: include_str!("../migrations/0006_dates.sql"),
            },
            Migration {
                version: 7,
                name: "cost_objects",
                sql: include_str!("../migrations/0007_cost_objects.sql"),
            },
            Migration {
                version: 8,
                name: "work_center_rates",
                sql: include_str!("../migrations/0008_work_center_rates.sql"),
            },
            Migration {
                version: 9,
                name: "routings",
                sql: include_str!("../migrations/0009_routings.sql"),
            },
            Migration {
                version: 10,
                name: "operation_progress",
                sql: include_str!("../migrations/0010_operation_progress.sql"),
            },
            Migration {
                version: 11,
                name: "report_views",
                sql: include_str!("../migrations/0011_report_views.sql"),
            },
            Migration {
                version: 12,
                name: "report_wip_account",
                sql: include_str!("../migrations/0012_report_wip_account.sql"),
            },
            Migration {
                version: 13,
                name: "operation_hold",
                sql: include_str!("../migrations/0013_operation_hold.sql"),
            },
            Migration {
                version: 14,
                name: "secondary_outputs",
                sql: include_str!("../migrations/0014_secondary_outputs.sql"),
            },
            Migration {
                version: 15,
                name: "production_batches",
                sql: include_str!("../migrations/0015_production_batches.sql"),
            },
            Migration {
                version: 16,
                name: "bill_versions",
                sql: include_str!("../migrations/0016_bill_versions.sql"),
            },
            Migration {
                version: 17,
                name: "recipe_specs",
                sql: include_str!("../migrations/0017_recipe_specs.sql"),
            },
        ]
    }

    fn policies(&self) -> Vec<PolicyPoint> {
        vec![
            PolicyPoint::new(
                INACTIVE_BOM,
                "Asked when a production order is released: may it be made by this bill of \
                 materials? Unless configured otherwise a bill that is inactive is refused. \
                 A company that retires a bill but still has orders drafted against it allows \
                 them, for example for that bill with `facts.bom_code == 'B-100'`.",
            )
            .text("bom_code", "The code of the bill of materials")
            .boolean("active", "Whether the bill is active")
            .refuse_when("!facts.active")
            .refusal("the bill of materials is inactive"),
            PolicyPoint::new(
                INACTIVE_WORK_CENTER,
                "Asked for each operation of a production order's routing when the order is \
                 released: may it be done at this work center? Unless configured otherwise an \
                 inactive work center is refused. A company that retires a work center but \
                 still has orders to finish there allows it, for example with \
                 `facts.work_center_code == 'LINE1'`.",
            )
            .text("work_center_code", "The code of the work center")
            .boolean("active", "Whether the work center is active")
            .refuse_when("!facts.active")
            .refusal("the work center is inactive"),
            PolicyPoint::new(
                operations::OVER_REPORT,
                "Asked when a production report, or the reversal of one, would bring an \
                 operation more units (good plus scrap) than the operation before it passed on \
                 and did not receive (the order's quantity for the first operation), or when a \
                 report would receive more than the order still holds (what it started less \
                 what was received and scrapped). Refused unless configured \
                 otherwise; a company that makes extra at the first operation allows it, for \
                 example with `facts.first_operation`.",
            )
            .number("operation_seq", "The step of the operation")
            .number("qty", "Good plus scrap the operation would have")
            .number(
                "available",
                "What the operation before passed on and did not receive, less what was \
                 reported; for a receipt, what the order still holds",
            )
            .boolean(
                "first_operation",
                "Whether it is the order's first operation",
            )
            .refuse_when("facts.qty > facts.available")
            .refusal("an operation cannot take more than the one before it passed on"),
            PolicyPoint::new(
                operations::EARLY_OUTPUT,
                "Asked when a production report receives output into stock at an operation \
                 before the last. Refused unless configured otherwise; a company whose last \
                 operations are packing or inspection that does not hold stock back allows it, \
                 for example with `facts.operation_seq >= 20`.",
            )
            .number("operation_seq", "The step of the operation")
            .text("work_center_code", "The code of the work center")
            .refuse_by_default()
            .refusal("output is received at the last operation"),
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
        let mut all = vec![
            EntityMeta::new("bom", "Bill of materials")
                // The product. Orders released against the bill would
                // otherwise make something else.
                .field(
                    FieldMeta::new("item_id", "Product", FieldType::link("item"))
                        .required()
                        .immutable(),
                )
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(
                    FieldMeta::new("output_qty", "Output quantity", FieldType::Decimal)
                        .quantity()
                        .unit_in("output_uom"),
                )
                .field(FieldMeta::new("output_uom", "Output unit", FieldType::Text).help(
                    "A unit of the product (item_uom) the output quantity is in; its stock unit \
                     when left out.",
                ))
                .field(
                    FieldMeta::new("output_factor", "Stock units in one", FieldType::Decimal)
                        .quantity()
                        .readonly()
                        .help("How many of the product's stock unit one of the output unit is."),
                )
                .field(
                    FieldMeta::new("lead_time_days", "Lead time (days)", FieldType::Int).help(
                        "How many days an order takes from its start until its product is in \
                         stock: what planning plans a production order's start by.",
                    ),
                )
                .field(FieldMeta::new("active", "Active", FieldType::Bool))
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .plural("Bills of materials")
                .validator(validate_bom),
            EntityMeta::new("bom_line", "Bill of materials line")
                .field(
                    FieldMeta::new("bom_id", "Bill of materials", FieldType::link("bom"))
                        .required()
                        .immutable(),
                )
                .field(FieldMeta::new("item_id", "Component", FieldType::link("item")).required())
                .field(
                    FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                        .quantity()
                        .unit_in("uom")
                        .required(),
                )
                .field(FieldMeta::new("uom", "Unit", FieldType::Text).help(
                    "A unit of the component (item_uom) the quantity is in; its stock unit when \
                     left out.",
                ))
                .field(
                    FieldMeta::new("factor", "Stock units in one", FieldType::Decimal)
                        .quantity()
                        .readonly()
                        .help("How many of the component's stock unit one of the line's unit is."),
                )
                .field(
                    FieldMeta::new("operation_seq", "Consumed at operation", FieldType::Int).help(
                        "For orders tracked by operation: the step of the routing that consumes \
                         it; the first when left out.",
                    ),
                )
                .field(
                    FieldMeta::new(
                        "issue_method",
                        "Issue",
                        FieldType::options(&["backflush", "manual"]),
                    )
                    .help(
                        "For orders tracked by operation: backflush takes it in proportion to \
                         the units reported; manual only as a report names it.",
                    ),
                )
                .field(created())
                .order_by(&["bom_id", "created_at", "id"])
                .display(&["item_id"])
                // A line is entered on the page of its bill.
                .child_of("bom", "bom_id")
                .validator(validate_bom_line),
            EntityMeta::new("cost_activity", "Activity")
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(
                    FieldMeta::new(
                        "kind",
                        "Kind",
                        FieldType::options(&["labor", "machine", "overhead"]),
                    )
                    .help("What the cost is: people's time, a machine's, or overhead."),
                )
                .field(
                    FieldMeta::new("unit", "Unit", FieldType::Text)
                        .help("What its quantity counts, such as h for hours."),
                )
                .field(FieldMeta::new("active", "Active", FieldType::Bool))
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .plural("Activities"),
            EntityMeta::new("cost_activity_rate", "Activity rate")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("activity_id", "Activity", FieldType::link("cost_activity"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("rate", "Rate", FieldType::Decimal)
                        .unit_price()
                        .required()
                        .help(
                            "Per unit of the activity, in the company's accounting currency: \
                             what a production order absorbs for it.",
                        ),
                )
                .field(created())
                .order_by(&["activity_id"])
                .company_field("company_id"),
            EntityMeta::new("bom_activity", "Bill of materials activity")
                .field(
                    FieldMeta::new("bom_id", "Bill of materials", FieldType::link("bom"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("activity_id", "Activity", FieldType::link("cost_activity"))
                        .required(),
                )
                .field(
                    FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                        .quantity()
                        .required()
                        .help("Units of the activity one run of the bill takes."),
                )
                .field(created())
                .order_by(&["bom_id", "created_at", "id"])
                .display(&["activity_id"])
                .child_of("bom", "bom_id")
                .validator(validate_bom_line),
        ];
        all.extend(routing::entities());
        all.extend(operations::entities());
        versions::extend_bom(&mut all);
        all.extend(specs::entities());
        outputs::extend_bom(&mut all);
        all.extend(outputs::entities());
        all
    }

    fn doc_types(&self) -> Vec<Arc<dyn DocumentHandler>> {
        vec![
            Arc::new(ProductionOrder),
            Arc::new(report::ProductionReport),
            Arc::new(batch::ProductionBatch),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        let mut all = vec![
            command(Release),
            command(Cancel),
            command(Complete),
            command(Reverse),
            command(routing::RecordTime),
            command(routing::Load),
            command(operations::Close),
            command(operations::ProgressQuery),
            command(operations::Queue),
            command(operations::OperationLoad),
            command(report::Post),
            command(report::Reverse),
        ];
        all.extend(operations::step_commands().into_iter().map(command));
        all.extend([command(hold::HoldOperation), command(hold::ReleaseOperation)]);
        all.extend([
            command(versions::InForce),
            command(versions::CreateVersion),
            command(specs::Get),
        ]);
        all.extend([
            command(batch::ReportBatch),
            command(batch::Post),
            command(batch::Reverse),
            command(batch::Outputs),
        ]);
        all
    }

    fn report_views(&self) -> Vec<erpcraft_kernel::report_view::ReportView> {
        report_views::views()
    }

    /// A traveler's code names an operation of an order (its line
    /// number): scanning it offers to start or finish that operation, as
    /// its status allows.
    fn scan_actions(&self) -> Vec<erpcraft_kernel::scan::ScanAction> {
        use erpcraft_kernel::scan::ScanAction;
        vec![
            ScanAction::new(
                PRODUCTION_ORDER,
                "production_order.start_operation",
                "Start operation",
            )
            .line_field("line_no")
            .offer(Arc::new(StepIs(&["pending", "ready"]))),
            ScanAction::new(
                PRODUCTION_ORDER,
                "production_order.finish_operation",
                "Finish operation",
            )
            .line_field("line_no")
            .offer(Arc::new(StepIs(&["ready", "in_progress"]))),
        ]
    }
}

// ------------------------------------------------------- bills of materials

/// A quantity of a document as its column keeps it: more than zero, at most
/// 6 decimal places. Postgres would round a longer one without saying so.
fn check_qty(qty: Decimal, what: &str) -> Result<()> {
    if qty <= Decimal::ZERO {
        return Err(Error::validation(format!("{what} must be more than zero")));
    }
    if qty.normalize().scale() > 6 {
        return Err(Error::validation(format!(
            "{what} has at most 6 decimal places"
        )));
    }
    Ok(())
}

/// A quantity field of a record must be more than zero, if the caller sent
/// it. The kernel has already refused one that is not a number or has more
/// decimal places than the column keeps.
fn check_qty_field(data: &Map<String, Value>, field: &str, what: &str) -> Result<()> {
    let text = match data.get(field) {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Number(number)) => number.to_string(),
        _ => return Ok(()),
    };
    let qty = Decimal::from_str(&text).or_else(|_| Decimal::from_scientific(&text));
    match qty {
        Ok(qty) if qty <= Decimal::ZERO => {
            Err(Error::validation(format!("{what} must be more than zero")))
        }
        _ => Ok(()),
    }
}

fn validate_bom(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    check_qty_field(data, "output_qty", "the output quantity")
}

fn validate_bom_line(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    check_qty_field(data, "qty", "the quantity")
}

// ------------------------------------------------------------ document type

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    bom_id: Uuid,
    /// In the order's unit.
    qty: Decimal,
    /// A unit of the product (`item_uom`); its stock unit when omitted.
    uom: Option<String>,
    warehouse_id: Uuid,
    /// When the product is due in stock; the order's date plus its bill's
    /// lead time when omitted.
    due_date: Option<NaiveDate>,
    /// The cost object the order runs for.
    cost_object_id: Option<Uuid>,
}

#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Order {
    bom_id: Uuid,
    /// In stock units.
    qty: Decimal,
    uom: Option<String>,
    factor: Decimal,
    warehouse_id: Uuid,
    due_date: Option<NaiveDate>,
    /// The product, from the bill.
    item_id: Uuid,
    cost_object_id: Option<Uuid>,
    /// The routing it follows when tracked by operation.
    routing_id: Option<Uuid>,
}

/// One activity of a released order: how much of it, at what rate.
#[derive(Debug, Serialize, sqlx::FromRow)]
struct Activity {
    id: Uuid,
    line_no: i32,
    activity_id: Uuid,
    qty: Decimal,
    rate: Decimal,
}

async fn load_activities(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Activity>> {
    Ok(sqlx::query_as(
        "SELECT id, line_no, activity_id, qty, rate FROM production_order_activity
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// One component of a released order.
#[derive(Debug, Serialize, sqlx::FromRow)]
struct Component {
    id: Uuid,
    line_no: i32,
    item_id: Uuid,
    qty: Decimal,
}

/// What released production orders of a company will take and make, per
/// item and warehouse: the components they will consume, and the products
/// they will bring in.
pub async fn released(
    conn: &mut PgConnection,
    company_id: Uuid,
) -> Result<(Vec<(Uuid, Uuid, Decimal)>, Vec<(Uuid, Uuid, Decimal)>)> {
    // An order tracked by operation has already consumed what its posted
    // reports took, and brought in what they received.
    let needs = sqlx::query_as(
        "SELECT c.item_id, o.warehouse_id,
                sum(GREATEST(c.qty - COALESCE((
                    SELECT sum(rc.qty) FROM production_report_component rc
                    JOIN document rd ON rd.id = rc.document_id AND rd.status = 'posted'
                    WHERE rc.component_id = c.id), 0) - COALESCE((
                    SELECT sum(bi.qty) FROM production_batch_input bi
                    JOIN document bd ON bd.id = bi.document_id AND bd.status = 'posted'
                    WHERE bi.component_id = c.id), 0), 0))
         FROM production_order_component c
         JOIN production_order o ON o.document_id = c.document_id
         JOIN document d ON d.id = c.document_id
         WHERE d.company_id = $1 AND d.status = 'released'
         GROUP BY c.item_id, o.warehouse_id",
    )
    .bind(company_id)
    .fetch_all(&mut *conn)
    .await?;
    let makes = sqlx::query_as(
        "SELECT b.item_id, o.warehouse_id,
                sum(GREATEST(o.qty - COALESCE((
                    SELECT sum(r.output_qty) FROM production_report r
                    JOIN document rd ON rd.id = r.document_id AND rd.status = 'posted'
                    WHERE r.order_id = o.document_id), 0) - COALESCE((
                    SELECT sum(bo.qty) FROM production_batch_output bo
                    JOIN production_batch pb ON pb.document_id = bo.document_id
                    JOIN document bd ON bd.id = bo.document_id AND bd.status = 'posted'
                    WHERE pb.order_id = o.document_id AND bo.kind = 'main'), 0), 0))
         FROM production_order o
         JOIN bom b ON b.id = o.bom_id
         JOIN document d ON d.id = o.document_id
         WHERE d.company_id = $1 AND d.status = 'released'
         GROUP BY b.item_id, o.warehouse_id",
    )
    .bind(company_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok((needs, makes))
}

/// The variance of a product made at standard, split where its standard
/// says what it is made of: material (what the components left stock for,
/// less the standard material of what was made) and the rest, labour and
/// overhead at the rates absorbed against the standard's. A standard whose
/// parts do not add up to it is not split.
async fn standard_variances(
    conn: &mut PgConnection,
    company_id: Uuid,
    order: &Order,
    consumed: &[erpcraft_stock::StockEntry],
    std_variance: Decimal,
) -> Result<Vec<(&'static str, Decimal)>> {
    if std_variance.is_zero() {
        return Ok(vec![]);
    }
    // The standard of the warehouse the product is made into: its site's,
    // else the company's.
    let standard =
        erpcraft_stock::site_cost::standard_at(conn, company_id, order.item_id, order.warehouse_id)
            .await?
            .unwrap_or_default();
    let parts = standard.material_cost + standard.labour_cost + standard.overhead_cost;
    if parts.is_zero() || parts != standard.unit_cost {
        return Ok(vec![("production_variance", std_variance)]);
    }
    let decimals = company::currency_decimals(conn, company_id).await?;
    let actual_material: Decimal = consumed.iter().map(|e| -e.value).sum();
    let material = actual_material - round_money(standard.material_cost * order.qty, decimals);
    let rate = std_variance - material;
    Ok([
        ("material_variance", material),
        ("production_rate_variance", rate),
    ]
    .into_iter()
    .filter(|(_, amount)| !amount.is_zero())
    .collect())
}

/// The account for a production variance of `purpose`, else the one for
/// `production_variance`.
async fn production_variance_account(
    conn: &mut PgConnection,
    company_id: Uuid,
    purpose: &str,
    item_id: Uuid,
) -> Result<Uuid> {
    let scopes = [("item", item_id)];
    match erpcraft_gl::account_for(conn, company_id, purpose, &scopes).await {
        Ok(account) => Ok(account),
        // Only a missing rule falls back; a failure to read is a failure.
        Err(Error::Validation(_)) if purpose != "production_variance" => {
            erpcraft_gl::account_for(conn, company_id, "production_variance", &scopes).await
        }
        Err(e) => Err(e),
    }
}

/// Whether an account carries stock: the product's or a component's
/// inventory account, or any account an inventory account rule of the
/// company names.
pub(crate) async fn carries_stock(
    conn: &mut PgConnection,
    company_id: Uuid,
    account: Uuid,
    product_account: Uuid,
    component_accounts: &[Uuid],
) -> Result<bool> {
    if account == product_account || component_accounts.contains(&account) {
        return Ok(true);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM account_rule WHERE company_id = $1
                        AND purpose = 'inventory' AND account_id = $2)",
    )
    .bind(company_id)
    .bind(account)
    .fetch_one(&mut *conn)
    .await?)
}

pub(crate) async fn load_order(conn: &mut PgConnection, document_id: Uuid) -> Result<Order> {
    let order = sqlx::query_as(
        "SELECT o.bom_id, o.qty, o.uom, o.factor, o.warehouse_id, o.due_date, b.item_id,
                o.cost_object_id, o.routing_id
         FROM production_order o JOIN bom b ON b.id = o.bom_id
         WHERE o.document_id = $1",
    )
    .bind(document_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(order)
}

async fn load_components(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Component>> {
    let components = sqlx::query_as(
        "SELECT id, line_no, item_id, qty FROM production_order_component
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(components)
}

struct ProductionOrder;

#[async_trait]
impl DocumentHandler for ProductionOrder {
    /// The components an order consumes go into the product it makes.
    fn transforms_lots(&self) -> bool {
        true
    }

    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: PRODUCTION_ORDER.into(),
            module: String::new(),
            label: "Production order".into(),
            number_prefix: "MO".into(),
            fields: vec![
                FieldMeta::new("bom_id", "Bill of materials", FieldType::link("bom")).required(),
                FieldMeta::new("qty", "Quantity to make", FieldType::Decimal)
                    .quantity()
                    .unit_in("uom")
                    .required(),
                FieldMeta::new("uom", "Unit", FieldType::Text).help(
                    "A unit of the product (item_uom) the quantity to make is in; its stock unit \
                     when left out.",
                ),
                FieldMeta::new("factor", "Stock units in one", FieldType::Decimal)
                    .quantity()
                    .readonly()
                    .help("How many of the product's stock unit one of the order's unit is."),
                FieldMeta::new("warehouse_id", "Warehouse", FieldType::link("warehouse"))
                    .required(),
                FieldMeta::new("due_date", "Due", FieldType::Date).help(
                    "When the product is due in stock. Planning dates the order by it; left out, \
                     by the order's date plus its bill's lead time.",
                ),
                FieldMeta::new("item_id", "Product", FieldType::link("item")).readonly(),
                FieldMeta::new("routing_id", "Routing", FieldType::link("routing"))
                    .readonly()
                    .help(
                        "The routing the order follows, set when it is released if its bill has \
                         a routing valid on its date: the order is then tracked by operation.",
                    ),
                erpcraft_gl::cost_object_field().help(
                    "The job, batch or other cost object the order runs for: a dimension value. \
                     It goes on the components consumed, the product made and their \
                     general-ledger entries.",
                ),
            ],
            collections: vec![
                CollectionMeta {
                    name: "components".into(),
                    label: "Components".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("item_id", "Item", FieldType::link("item")).readonly(),
                        FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                            .quantity()
                            .unit_of("item_id", "uom")
                            .readonly(),
                    ],
                },
                CollectionMeta {
                    name: "activities".into(),
                    label: "Labor and overhead".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("activity_id", "Activity", FieldType::link("cost_activity"))
                            .readonly(),
                        FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                            .quantity()
                            .readonly(),
                        FieldMeta::new("rate", "Rate", FieldType::Decimal)
                            .unit_price()
                            .readonly()
                            .help("The company's rate when the order was released."),
                    ],
                },
                CollectionMeta {
                    name: "outputs".into(),
                    label: "Co-products and by-products".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("item_id", "Item", FieldType::link("item")).readonly(),
                        FieldMeta::new(
                            "kind",
                            "Kind",
                            FieldType::options(&["co_product", "by_product"]),
                        )
                        .readonly(),
                        FieldMeta::new("qty", "Planned", FieldType::Decimal)
                            .quantity()
                            .unit_of("item_id", "uom")
                            .readonly(),
                        FieldMeta::new("cost_share", "Cost share (%)", FieldType::Decimal)
                            .percent(4)
                            .readonly(),
                        FieldMeta::new("sales_price", "Sales price", FieldType::Decimal)
                            .unit_price()
                            .readonly(),
                        FieldMeta::new("credit_value", "Credit value", FieldType::Decimal)
                            .unit_price()
                            .readonly(),
                    ],
                },
                CollectionMeta {
                    name: "operations".into(),
                    label: "Operations".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("seq", "Step", FieldType::Int).readonly(),
                        FieldMeta::new(
                            "work_center_id",
                            "Work center",
                            FieldType::link("work_center"),
                        )
                        .readonly(),
                        FieldMeta::new("description", "Description", FieldType::Text).readonly(),
                        FieldMeta::new("hours", "Standard hours", FieldType::Decimal)
                            .quantity()
                            .readonly(),
                        FieldMeta::new("rate", "Rate", FieldType::Decimal)
                            .unit_price()
                            .readonly(),
                        FieldMeta::new("actual_hours", "Hours recorded", FieldType::Decimal)
                            .quantity()
                            .readonly(),
                    ],
                },
            ],
            states: vec![
                StateMeta::editable("draft", "Draft"),
                StateMeta::locked("released", "Released"),
                StateMeta::locked("completed", "Completed"),
                StateMeta::locked("reversed", "Reversed"),
                StateMeta::locked("cancelled", "Cancelled").unnumbered(),
                StateMeta::locked("closed", "Closed"),
            ],
            initial_state: "draft".into(),
            transitions: vec![
                ("draft".into(), "released".into()),
                ("draft".into(), "cancelled".into()),
                ("released".into(), "cancelled".into()),
                ("released".into(), "completed".into()),
                ("completed".into(), "reversed".into()),
                ("released".into(), "closed".into()),
            ],
            summary: vec![
                FieldMeta::new("item_id", "Product", FieldType::link("item")).readonly(),
                FieldMeta::new("qty", "Quantity to make", FieldType::Decimal)
                    .quantity()
                    .unit_of("item_id", "uom")
                    .readonly(),
                FieldMeta::new("total_value", "Value", FieldType::Decimal)
                    .money()
                    .readonly()
                    .help("Known once completed: what the product was made for."),
            ],
            ..DocTypeMeta::default()
        }
    }

    /// Whether the bill can be used and whether there is enough stock is
    /// decided later, at release and at completion.
    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "production order body")?;
        check_qty(body.qty, "the quantity to make").map_err(|e| e.with_field("qty"))?;
        let product: Option<Uuid> = sqlx::query_scalar("SELECT item_id FROM bom WHERE id = $1")
            .bind(body.bom_id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
        let Some(product) = product else {
            return Err(
                Error::validation("bom_id must be a bill of materials").with_field("bom_id")
            );
        };
        // To make in any unit of the product, kept in stock units.
        let (uom, mut factor) = erpcraft_stock::units::unit(
            &mut *ctx.conn,
            product,
            body.uom.as_deref(),
            erpcraft_stock::units::Purpose::Any,
        )
        .await?;
        let uom_code = uom.clone();
        let uom = body
            .uom
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .map(|_| uom);
        // A draft saved before keeps the factor it was saved with while its
        // product and unit stay: the quantity it shows was worked out with
        // it, so saving it again after the product's unit changed does not
        // change what it makes.
        let saved: Option<(Uuid, Option<String>, Decimal)> = sqlx::query_as(
            "SELECT b.item_id, o.uom, o.factor FROM production_order o
             JOIN bom b ON b.id = o.bom_id WHERE o.document_id = $1",
        )
        .bind(doc.id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if let Some((item, saved_uom, kept)) = saved
            && item == product
            && saved_uom == uom
        {
            factor = kept;
        }
        let stock_qty = erpcraft_stock::units::to_stock_or(body.qty, factor, &uom_code)
            .map_err(|e| e.with_field("qty"))?;
        let warehouse = [body.warehouse_id];
        if !company::owns_all(&mut *ctx.conn, "warehouse", &warehouse, doc.company_id).await? {
            return Err(
                Error::validation("the warehouse must belong to the document's company")
                    .with_field("warehouse_id"),
            );
        }
        if let Some(refusal) =
            erpcraft_gl::cost_object_refusal(&mut *ctx.conn, doc.company_id, body.cost_object_id)
                .await?
        {
            return Err(Error::validation(refusal).with_field("cost_object_id"));
        }

        sqlx::query(
            "INSERT INTO production_order (document_id, bom_id, qty, warehouse_id, uom, factor,
                 due_date, cost_object_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (document_id) DO UPDATE SET
                bom_id = EXCLUDED.bom_id,
                qty = EXCLUDED.qty,
                warehouse_id = EXCLUDED.warehouse_id,
                uom = EXCLUDED.uom,
                factor = EXCLUDED.factor,
                due_date = EXCLUDED.due_date,
                cost_object_id = EXCLUDED.cost_object_id",
        )
        .bind(doc.id)
        .bind(body.bom_id)
        .bind(stock_qty)
        .bind(body.warehouse_id)
        .bind(uom)
        .bind(factor)
        .bind(body.due_date)
        .bind(body.cost_object_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(())
    }

    /// The components are empty until the order is released.
    /// What is made and how much, and once the order is completed, the
    /// value the product came into stock with.
    async fn summary_of(
        &self,
        conn: &mut PgConnection,
        doc: &Document,
        body: &Value,
    ) -> Result<Value> {
        let moved = erpcraft_stock::value_moved(conn, doc.id).await?;
        Ok(json!({
            "item_id": body["item_id"],
            "qty": body["qty"],
            "total_value": moved.map(|(made, _)| made),
        }))
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let order = load_order(conn, doc.id).await?;
        Ok(json!({
            "bom_id": order.bom_id,
            "qty": erpcraft_stock::units::from_stock(order.qty, order.factor),
            "uom": order.uom,
            "factor": order.factor,
            "warehouse_id": order.warehouse_id,
            "due_date": order.due_date,
            "item_id": order.item_id,
            "cost_object_id": order.cost_object_id,
            "routing_id": order.routing_id,
            "components": load_components(conn, doc.id).await?,
            "activities": load_activities(conn, doc.id).await?,
            "operations": routing::operations(conn, doc.id).await?,
            "outputs": outputs::load(conn, doc.id).await?,
        }))
    }
}

// ----------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DocInput {
    /// Production order id.
    id: Uuid,
}

struct Release;

#[async_trait]
impl Command for Release {
    type Input = DocInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.release",
            "Release a draft production order. It receives its number, can no longer be \
             changed, and takes its components from the bill of materials as the bill is now, \
             scaled to the quantity to make. Later changes to the bill do not change the order. \
             If the bill has a routing valid on the order's date, the order is tracked by \
             operation: the routing is copied onto it, and its conversion cost is absorbed \
             through production reports at the work centers' rates, so the bill's activities \
             are not copied. Otherwise the bill's activities and simple routing are absorbed \
             at completion. Releasing an order that is already released returns it unchanged.",
        )
        .from_states(&["draft"])
        .permission("production_order:release")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DocInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_ORDER, input.id, "release").await?;
        if doc.status == "released" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} production order cannot be released",
                doc.status
            )));
        }
        let order = load_order(&mut *ctx.conn, doc.id).await?;
        // The version of its bill in force on its date at its site.
        let order = versions::pick_at_release(ctx, &doc, order).await?;
        // The share lock holds the bill still while its lines are copied.
        let (code, output_qty, output_factor, active): (String, Decimal, Decimal, bool) =
            sqlx::query_as(
                "SELECT code, output_qty, output_factor, active FROM bom WHERE id = $1 FOR SHARE",
            )
            .bind(order.bom_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
        // What the order makes in the bill's output unit, and the bill's
        // lines in stock units: runs of the bill are the one over its
        // output quantity.
        let made = erpcraft_stock::units::from_stock(order.qty, output_factor);
        // What a bill's quantity per run comes to for this order, in one
        // step: per run x the order's stock quantity / the run's in stock
        // units. Dividing into runs first (10 each of a bill by the dozen
        // is 0.8333... runs) and multiplying after would lose what never
        // terminates, and refuse an order whose components come out even.
        let runs_in_stock = output_qty
            .checked_mul(output_factor)
            .filter(|r| !r.is_zero())
            .ok_or_else(|| Error::validation("the quantity to make is too large"))?;
        let scaled = |per_run: Decimal| {
            per_run
                .checked_mul(order.qty)
                .and_then(|needed| needed.checked_div(runs_in_stock))
                .ok_or_else(|| Error::validation("the quantity to make is too large"))
        };
        let facts = json!({ "bom_code": code, "active": active });
        let ruling = ctx
            .policy(INACTIVE_BOM, doc.company_id)
            .await?
            .ruling(facts)?;
        if let Decision::Refused(refusal) = ruling.decision {
            return Err(Error::validation(refusal.message.unwrap_or_else(|| {
                format!("bill of materials {code} is inactive")
            })));
        }
        let lines: Vec<(Uuid, String, Decimal)> = sqlx::query_as(
            "SELECT l.item_id, i.code, l.qty * l.factor FROM bom_line l
             JOIN item i ON i.id = l.item_id
             WHERE l.bom_id = $1 ORDER BY l.created_at, l.id",
        )
        .bind(order.bom_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        // A bill with no components is a collect step: its output comes in
        // at zero, at its absorbed cost or at a provisional cost.
        // Written before the transition: a released order is locked. One
        // statement for all components.
        let mut items = Vec::with_capacity(lines.len());
        let mut quantities = Vec::with_capacity(lines.len());
        for (item_id, item, per_run) in &lines {
            let qty = scaled(*per_run)?.normalize();
            if qty.scale() > 6 {
                return Err(Error::validation(format!(
                    "making {} takes {} of item {item}, which has more than 6 decimal places; \
                     change the quantity to make so that the components come out even",
                    order.qty.normalize(),
                    qty.round_dp(8),
                )));
            }
            items.push(*item_id);
            quantities.push(qty);
        }
        let ids: Vec<Uuid> = lines.iter().map(|_| new_id()).collect();
        let line_nos: Vec<i32> = (1..=lines.len() as i32).collect();
        sqlx::query(
            "INSERT INTO production_order_component (id, document_id, line_no, item_id, qty)
             SELECT r.id, $1, r.line_no, r.item_id, r.qty
             FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::numeric[])
                AS r (id, line_no, item_id, qty)",
        )
        .bind(doc.id)
        .bind(&ids)
        .bind(&line_nos)
        .bind(&items)
        .bind(&quantities)
        .execute(&mut *ctx.conn)
        .await?;
        // Its co-products and by-products, and how its cost is split.
        outputs::release(ctx, &doc, order.bom_id, &scaled).await?;
        // Its routing, at the company's work centers and rates now: a
        // versioned routing valid on the order's date makes it tracked by
        // operation; otherwise the bill's activities and simple routing are
        // absorbed at completion, as before. An order tracked by operation
        // absorbs its conversion cost through its reports, at the work
        // centers' rates: the bill's activities are not copied onto it, so
        // it shows no cost it will not absorb.
        if !operations::release(ctx, &doc, &order, output_factor).await? {
            // The labor and overhead it will absorb, at the company's rates now.
            let activities: Vec<(Uuid, String, Decimal, Option<Decimal>)> = sqlx::query_as(
                "SELECT a.activity_id, c.code, a.qty, r.rate
                 FROM bom_activity a JOIN cost_activity c ON c.id = a.activity_id
                 LEFT JOIN cost_activity_rate r ON r.activity_id = a.activity_id
                                               AND r.company_id = $2
                 WHERE a.bom_id = $1 ORDER BY a.created_at, a.id",
            )
            .bind(order.bom_id)
            .bind(doc.company_id)
            .fetch_all(&mut *ctx.conn)
            .await?;
            for (index, (activity, code, per_run, rate)) in activities.iter().enumerate() {
                let Some(rate) = rate else {
                    return Err(Error::validation(format!(
                        "this company has no rate for activity {code}: add a cost_activity_rate"
                    )));
                };
                let qty = scaled(*per_run)?.round_dp(6);
                if qty.is_zero() {
                    continue;
                }
                sqlx::query(
                    "INSERT INTO production_order_activity (id, document_id, line_no, activity_id,
                         qty, rate)
                     VALUES ($1, $2, $3, $4, $5, $6)",
                )
                .bind(new_id())
                .bind(doc.id)
                .bind(index as i32 + 1)
                .bind(activity)
                .bind(qty)
                .bind(rate)
                .execute(&mut *ctx.conn)
                .await?;
            }
            routing::release(ctx, doc.company_id, doc.id, order.bom_id, made).await?;
        }
        // The components are set aside for it, as far as free stock goes.
        let needs: Vec<erpcraft_stock::Need> = load_components(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .map(|c| erpcraft_stock::Need {
                line_id: c.id,
                item_id: c.item_id,
                warehouse_id: order.warehouse_id,
                qty: c.qty,
            })
            .collect();
        erpcraft_stock::reserve(&mut *ctx.conn, doc.company_id, doc.id, &needs).await?;
        document::transition(ctx, &mut doc, "released").await?;
        document::view(ctx, doc).await
    }
}

struct Cancel;

#[async_trait]
impl Command for Cancel {
    type Input = DocInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.cancel",
            "Cancel a production order that is not completed. Nothing was posted for it, so \
             nothing is taken back.",
        )
        .from_states(&["draft", "released"])
        .destructive()
        .permission("production_order:cancel")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DocInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_ORDER, input.id, "cancel").await?;
        if doc.status == "cancelled" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if !["draft", "released"].contains(&doc.status.as_str()) {
            return Err(Error::state(format!(
                "a {} production order cannot be cancelled",
                doc.status
            )));
        }
        if operations::has_posted_reports(&mut *ctx.conn, doc.id).await? {
            return Err(Error::state(
                "this production order has posted reports: reverse them, or close the order",
            ));
        }
        if batch::has_posted_batches(&mut *ctx.conn, doc.id).await? {
            return Err(Error::state(
                "this production order has posted batches: reverse them, or finish the order",
            ));
        }
        erpcraft_stock::release(&mut *ctx.conn, doc.id).await?;
        document::transition(ctx, &mut doc, "cancelled").await?;
        document::view(ctx, doc).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CompleteInput {
    /// Production order id.
    id: Uuid,
    /// Accounting date of the production. Defaults to the date of the
    /// order.
    posting_date: Option<NaiveDate>,
    /// For a product tracked by lot or serial number: the lots made,
    /// adding up to the quantity made, with their expiry and manufacturing
    /// dates.
    #[serde(default)]
    lots: Vec<LineLot>,
    /// For components tracked by lot or serial number: the lots consumed,
    /// per component line. A line may also give the actual quantity
    /// consumed and the handling unit it came out of.
    #[serde(default)]
    components: Vec<ComponentLots>,
    /// The actual quantity of the product made, in its stock unit. The
    /// order's quantity when left out.
    #[serde(default)]
    qty: Option<Decimal>,
    /// The handling unit the product goes into.
    #[serde(default)]
    hu_id: Option<Uuid>,
    /// Receive the product at this cost per stock unit, to be settled
    /// later, instead of what the order cost.
    #[serde(default)]
    provisional_unit_cost: Option<Decimal>,
    /// The co-products and by-products made, with actual quantities and
    /// lots. Those of the order left out are made as planned.
    #[serde(default)]
    outputs: Vec<batch::OutputLine>,
    /// Items consumed that are not components of the order (all of which
    /// is a usage variance), with their quantities.
    #[serde(default)]
    inputs: Vec<batch::InputLine>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ComponentLots {
    /// The component line (its id in `components`).
    line_id: Uuid,
    /// The lots of it consumed, adding up to its quantity.
    #[serde(default)]
    lots: Vec<LineLot>,
    /// The actual quantity consumed, in the item's stock unit. What the
    /// bill expects for the quantity made when left out.
    #[serde(default)]
    qty: Option<Decimal>,
    /// The handling unit it came out of.
    #[serde(default)]
    hu_id: Option<Uuid>,
}

impl CompleteInput {
    /// Whether the completion states actual quantities or anything else
    /// only a batch posts.
    fn is_actual(&self) -> bool {
        self.qty.is_some()
            || self.hu_id.is_some()
            || self.provisional_unit_cost.is_some()
            || !self.outputs.is_empty()
            || !self.inputs.is_empty()
            || self
                .components
                .iter()
                .any(|c| c.qty.is_some() || c.hu_id.is_some())
    }
}

struct Complete;

#[async_trait]
impl Command for Complete {
    type Input = CompleteInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.complete",
            "Complete a released production order: every component leaves the warehouse at its \
             average cost and the product arrives worth what was consumed plus the labor and \
             overhead the order absorbs (each activity's quantity times its rate). In the \
             general ledger that value moves from each component's inventory account to the \
             product's, where the account rules make them differ, and the absorbed cost is \
             credited to the account for absorbed_cost. If any \
             component is short, nothing is posted, unless the company's policy lets stock go \
             below zero. Components and products tracked by lot or serial number name their \
             lots here (`components`, `lots`): what was consumed and what was made, which \
             traceability links by the order. \
             A completion may state actual quantities: the product made (`qty`), each \
             component consumed (`components[].qty`, `hu_id`), other items consumed \
             (`inputs`), co-products and by-products made (`outputs`; those left out are made \
             as planned) and a provisional cost (`provisional_unit_cost`). Such a completion, \
             and any of an order whose bill has co-products or by-products, is posted as one \
             production_batch that finishes the order (see production_order.report_batch: \
             usage variance, cost split, provisional cost); it also needs production_batch:create \
             and production_batch:post. An order already reported in batches is finished by its \
             last batch instead. Completing an order that is already \
             completed returns it unchanged.",
        )
        .from_states(&["released"])
        .permission("production_order:complete")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CompleteInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_ORDER, input.id, "complete").await?;
        if doc.status == "completed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "released" {
            return Err(Error::state(format!(
                "a {} production order cannot be completed",
                doc.status
            )));
        }
        let order = load_order(&mut *ctx.conn, doc.id).await?;
        if order.routing_id.is_some() {
            return Err(Error::state(
                "this production order is tracked by operation: post production reports on its \
                 operations and close it with production_order.close",
            ));
        }
        let components = load_components(&mut *ctx.conn, doc.id).await?;
        if batch::has_posted_batches(&mut *ctx.conn, doc.id).await? {
            return Err(Error::state(
                "this production order is reported in batches: finish it with \
                 production_order.report_batch and finish",
            ));
        }
        let planned_outputs = outputs::load(&mut *ctx.conn, doc.id).await?;
        if input.is_actual() || !planned_outputs.is_empty() {
            return complete_as_batch(ctx, doc, &order, &components, planned_outputs, input).await;
        }
        // The inventory account of each component and of the product.
        let mut accounts = vec![];
        for item_id in components.iter().map(|c| c.item_id).chain([order.item_id]) {
            accounts.push(
                erpcraft_gl::account_for(
                    &mut *ctx.conn,
                    doc.company_id,
                    "inventory",
                    &[("item", item_id), ("warehouse", order.warehouse_id)],
                )
                .await?,
            );
        }
        let product_account = accounts.pop().unwrap_or_default();

        let posting_date = input.posting_date.unwrap_or(doc.doc_date);
        let posting = document::create_posting(ctx, &doc, posting_date, doc.memo.clone()).await?;

        // Every level this order touches, locked up front in one order, so
        // that two orders sharing items cannot deadlock.
        let pairs = components
            .iter()
            .map(|c| c.item_id)
            .chain([order.item_id])
            .map(|item_id| (item_id, order.warehouse_id))
            .collect();
        erpcraft_stock::lock_levels(&mut *ctx.conn, doc.company_id, pairs).await?;

        for (index, named) in input.components.iter().enumerate() {
            if !components.iter().any(|c| c.id == named.line_id) {
                return Err(Error::line(
                    "components",
                    index + 1,
                    Some("line_id"),
                    "not a component line of this order",
                ));
            }
        }
        let mut issues: Vec<StockLine> = vec![];
        for component in &components {
            let named = input
                .components
                .iter()
                .find(|c| c.line_id == component.id)
                .map_or(&[][..], |c| c.lots.as_slice());
            let at = lots::At {
                collection: "components",
                line_no: component.line_no as usize,
            };
            lots::check(at.collection, at.line_no, named)?;
            let lots = lots::resolve(
                &mut *ctx.conn,
                doc.company_id,
                component.item_id,
                -component.qty,
                named,
                at,
            )
            .await?;
            issues.push(StockLine {
                item_id: component.item_id,
                warehouse_id: order.warehouse_id,
                qty: -component.qty,
                cost: None,
                source_line_id: Some(component.id),
                lots,
                hu_id: None,
                cost_object_id: order.cost_object_id,
            });
        }
        let consumed = erpcraft_stock::post(ctx, &posting, &issues, "production").await?;
        // The labor and overhead absorbed: each activity's quantity times
        // its rate, rounded, credited to the account for absorbed cost.
        let decimals = company::currency_decimals(&mut *ctx.conn, doc.company_id).await?;
        let mut absorbed: Vec<(Uuid, Decimal, Uuid)> = vec![];
        for activity in load_activities(&mut *ctx.conn, doc.id).await? {
            let amount = round_money(activity.qty * activity.rate, decimals);
            if amount.is_zero() {
                continue;
            }
            let account = erpcraft_gl::account_for(
                &mut *ctx.conn,
                doc.company_id,
                "absorbed_cost",
                &[("cost_activity", activity.activity_id)],
            )
            .await?;
            // Absorbed cost is credited to an expense or absorption
            // account. Credited to an account that carries stock, it would
            // be debited back with the product, and stock would be worth
            // more than the ledger says.
            let holds_stock = carries_stock(
                &mut *ctx.conn,
                doc.company_id,
                account,
                product_account,
                &accounts,
            )
            .await?;
            if holds_stock {
                let (activity_code, account_code): (String, String) = sqlx::query_as(
                    "SELECT (SELECT code FROM cost_activity WHERE id = $1),
                            (SELECT code FROM account WHERE id = $2)",
                )
                .bind(activity.activity_id)
                .bind(account)
                .fetch_one(&mut *ctx.conn)
                .await?;
                return Err(Error::validation(format!(
                    "the account for the absorbed cost of {activity_code} is {account_code}, \
                     which carries stock (an inventory account): absorbed \
                     cost must be credited to an expense or absorption account; change the \
                     absorbed_cost account rule"
                )));
            }
            absorbed.push((account, amount, activity.id));
        }
        // The routing's standard hours are absorbed the same way, at the
        // work center's activity; the difference from the hours recorded
        // is a variance, posted below, outside the product's value.
        let operations = routing::operations(&mut *ctx.conn, doc.id).await?;
        let mut variances: Vec<(Uuid, Decimal, Uuid, Uuid)> = vec![];
        for operation in &operations {
            let account = erpcraft_gl::account_for(
                &mut *ctx.conn,
                doc.company_id,
                "absorbed_cost",
                &[("cost_activity", operation.activity_id)],
            )
            .await?;
            if carries_stock(
                &mut *ctx.conn,
                doc.company_id,
                account,
                product_account,
                &accounts,
            )
            .await?
            {
                return Err(Error::validation(
                    "the account for the absorbed cost of a routing operation carries stock (an \
                     inventory account): absorbed cost must be credited to an expense or \
                     absorption account; change the absorbed_cost account rule",
                ));
            }
            let worth = |hours: Decimal| {
                hours
                    .checked_mul(operation.rate)
                    .map(|v| round_money(v, decimals))
                    .ok_or_else(|| Error::validation("the routing's hours are too large to cost"))
            };
            let amount = worth(operation.hours)?;
            if !amount.is_zero() {
                absorbed.push((account, amount, operation.id));
            }
            // Time recorded and taken back again is no time recorded: the
            // operation counts as done in its standard time.
            if !operation.actual_hours.is_zero() {
                let actual = worth(operation.actual_hours)?;
                if actual != amount {
                    variances.push((
                        account,
                        actual - amount,
                        operation.id,
                        operation.work_center_id,
                    ));
                }
            }
        }
        // What was consumed and absorbed is what the product is worth, to
        // the cent.
        let absorbed_total = absorbed
            .iter()
            .try_fold(Decimal::ZERO, |sum, (_, amount, _)| {
                sum.checked_add(*amount)
            })
            .ok_or_else(|| Error::validation("the absorbed cost is too large"))?;
        let total: Decimal = consumed
            .iter()
            .map(|entry| -entry.value)
            .sum::<Decimal>()
            .checked_add(absorbed_total)
            .ok_or_else(|| Error::validation("the product's cost is too large"))?;
        let at = lots::At {
            collection: "lots",
            line_no: 1,
        };
        lots::check(at.collection, at.line_no, &input.lots)?;
        let product_lots = lots::resolve(
            &mut *ctx.conn,
            doc.company_id,
            order.item_id,
            order.qty,
            &input.lots,
            at,
        )
        .await?;
        let made = erpcraft_stock::post(
            ctx,
            &posting,
            &[StockLine {
                item_id: order.item_id,
                warehouse_id: order.warehouse_id,
                qty: order.qty,
                cost: Some(Cost::Total(total)),
                source_line_id: None,
                lots: product_lots,
                hu_id: None,
                cost_object_id: order.cost_object_id,
            }],
            "production",
        )
        .await?;
        // Not zero only where the product stood below zero, because some
        // of it had left before it was made: the part of its cost that
        // differs from what the missing goods left stock for.
        let variance: Decimal = made.iter().map(|entry| entry.variance).sum();
        // A product kept at standard cost comes in at its standard: what
        // the order consumed and absorbed beyond it is a production
        // variance, not stock value.
        let std_variance: Decimal = made.iter().map(|entry| entry.std_variance).sum();

        // The value moves from each component's account to the product's.
        // A component kept on the product's own account, with the same
        // dimension values (its item's, its warehouse's), moves nothing.
        let line = |account_id, debit, credit, source_line_id| GlLine {
            account_id,
            debit,
            credit,
            currency: None,
            fx_rate: None,
            memo: None,
            source_line_id,
            ..GlLine::default()
        };
        let component_scopes = erpcraft_stock::line_scopes(&mut *ctx.conn, &consumed).await?;
        let product_scopes = erpcraft_stock::locations(&mut *ctx.conn, [order.warehouse_id])
            .await?
            .scopes(order.warehouse_id, Some(order.item_id));
        let dims_of = |scopes: &[(&'static str, Uuid)], account: Uuid| {
            let mut scopes = scopes.to_vec();
            scopes.push(("account", account));
            scopes
        };
        let product_dims = erpcraft_gl::dimension_for_on(
            &mut *ctx.conn,
            doc.company_id,
            &dims_of(&product_scopes, product_account),
            posting.posting_date,
        )
        .await?;
        let mut gl: Vec<GlLine> = vec![];
        for (entry, account) in consumed.iter().zip(&accounts) {
            if entry.value.is_zero() {
                continue;
            }
            if *account == product_account {
                let scopes = entry
                    .source_line_id
                    .and_then(|id| component_scopes.get(&id))
                    .cloned()
                    .unwrap_or_default();
                let dims = erpcraft_gl::dimension_for_on(
                    &mut *ctx.conn,
                    doc.company_id,
                    &dims_of(&scopes, *account),
                    posting.posting_date,
                )
                .await?;
                if dims == product_dims {
                    continue;
                }
            }
            gl.push(line(
                *account,
                Decimal::ZERO,
                -entry.value,
                entry.source_line_id,
            ));
        }
        gl.extend(absorbed.iter().map(|(account, amount, source)| {
            line(*account, Decimal::ZERO, *amount, Some(*source))
        }));
        // The product's account takes what came from other accounts, less
        // the variance, which is not stock value.
        let moved: Decimal = gl.iter().map(|l| l.credit).sum();
        let to_product = moved - variance - std_variance;
        if !to_product.is_zero() {
            gl.push(line(
                product_account,
                to_product.max(Decimal::ZERO),
                (-to_product).max(Decimal::ZERO),
                None,
            ));
        }
        if !variance.is_zero() {
            let account = erpcraft_gl::account_for(
                &mut *ctx.conn,
                doc.company_id,
                "stock_variance",
                &[("item", order.item_id), ("warehouse", order.warehouse_id)],
            )
            .await?;
            gl.push(line(
                account,
                variance.max(Decimal::ZERO),
                (-variance).max(Decimal::ZERO),
                None,
            ));
        }
        for (purpose, amount) in standard_variances(
            &mut *ctx.conn,
            doc.company_id,
            &order,
            &consumed,
            std_variance,
        )
        .await?
        {
            let account =
                production_variance_account(&mut *ctx.conn, doc.company_id, purpose, order.item_id)
                    .await?;
            gl.push(line(
                account,
                amount.max(Decimal::ZERO),
                (-amount).max(Decimal::ZERO),
                None,
            ));
        }
        // More time than standard: the difference is a cost of production
        // the product does not carry, and the absorbed cost account takes
        // what the time was really worth. Less time: the other way round.
        for (absorbed_account, difference, source, center) in variances {
            let account = erpcraft_gl::account_for(
                &mut *ctx.conn,
                doc.company_id,
                "production_variance",
                &[("work_center", center), ("item", order.item_id)],
            )
            .await?;
            if carries_stock(
                &mut *ctx.conn,
                doc.company_id,
                account,
                product_account,
                &accounts,
            )
            .await?
            {
                return Err(Error::validation(
                    "the account for production_variance carries stock (an inventory account): \
                     a variance is not stock; change the production_variance account rule",
                ));
            }
            let more = difference.max(Decimal::ZERO);
            let less = (-difference).max(Decimal::ZERO);
            gl.push(line(account, more, less, Some(source)));
            gl.push(line(absorbed_account, less, more, Some(source)));
        }
        if !gl.is_empty() {
            // A component's line is about its warehouse and item; the
            // product's, the variance and the absorbed activities are about
            // the product where it is made.
            let scopes = erpcraft_stock::line_scopes(&mut *ctx.conn, &consumed).await?;
            let product = erpcraft_stock::locations(&mut *ctx.conn, [order.warehouse_id])
                .await?
                .scopes(order.warehouse_id, Some(order.item_id));
            for line in &mut gl {
                match line.source_line_id.and_then(|id| scopes.get(&id)) {
                    Some(about) => line.scopes.extend_from_slice(about),
                    None => line.scopes.extend_from_slice(&product),
                }
                if let Some(value) = order.cost_object_id {
                    line.dimensions = erpcraft_gl::Dimensions::Stated(vec![value]);
                }
            }
            erpcraft_gl::post(ctx, &posting, &gl).await?;
        }

        // Consumed: nothing is held for it any more. What it took beyond
        // its own reservation may leave other orders holding more than is
        // on hand: cut them back.
        erpcraft_stock::release(&mut *ctx.conn, doc.id).await?;
        erpcraft_stock::cap_reservations(
            &mut *ctx.conn,
            doc.company_id,
            components
                .iter()
                .map(|c| (c.item_id, order.warehouse_id))
                .collect(),
        )
        .await?;
        document::transition(ctx, &mut doc, "completed").await?;
        document::view(ctx, doc).await
    }
}

/// Complete an order by one batch that finishes it.
async fn complete_as_batch(
    ctx: &mut Ctx<'_>,
    doc: Document,
    order: &Order,
    components: &[Component],
    planned_outputs: Vec<outputs::OrderOutput>,
    input: CompleteInput,
) -> Result<DocumentView> {
    let mut inputs = vec![];
    for (index, named) in input.components.iter().enumerate() {
        let Some(component) = components.iter().find(|c| c.id == named.line_id) else {
            return Err(Error::line(
                "components",
                index + 1,
                Some("line_id"),
                "not a component line of this order",
            ));
        };
        inputs.push(batch::InputLine {
            id: None,
            item_id: component.item_id,
            qty: named.qty,
            lots: named.lots.clone(),
            hu_id: named.hu_id,
        });
    }
    inputs.extend(input.inputs);
    let mut made = vec![batch::OutputLine {
        id: None,
        item_id: None,
        qty: input.qty.unwrap_or(order.qty),
        lots: input.lots,
        hu_id: input.hu_id,
        provisional_unit_cost: input.provisional_unit_cost,
    }];
    for planned in &planned_outputs {
        if !input.outputs.iter().any(|o| o.item_id == Some(planned.item_id)) {
            made.push(batch::OutputLine {
                id: None,
                item_id: Some(planned.item_id),
                qty: planned.qty,
                lots: vec![],
                hu_id: None,
                provisional_unit_cost: None,
            });
        }
    }
    made.extend(input.outputs);
    let body = json!({
        "order_id": doc.id,
        "backflush": true,
        "finish": true,
        "inputs": inputs,
        "outputs": made,
    });
    let date = input.posting_date.unwrap_or(doc.doc_date);
    batch::create_and_post(ctx, doc.company_id, date, doc.memo.clone(), body).await?;
    let doc = document::header(ctx, PRODUCTION_ORDER, doc.id).await?;
    document::view(ctx, doc).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReverseInput {
    /// Production order id.
    id: Uuid,
    /// Accounting date of the reversal. Defaults to the date of the
    /// original posting.
    posting_date: Option<NaiveDate>,
    /// Memo of the reversing posting. Defaults to "Reversal of" and the
    /// document number.
    memo: Option<String>,
}

struct Reverse;

#[async_trait]
impl Command for Reverse {
    type Input = ReverseInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.reverse",
            "Cancel a completed production order by a second posting that takes the product \
             out of stock and puts every component back at the value it left for, in both \
             ledgers. An order completed by production batches has each of its batches \
             reversed. Refused if the product has since left the warehouse.",
        )
        .from_states(&["completed"])
        .destructive()
        .permission("production_order:reverse")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_ORDER, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "completed" {
            return Err(Error::state(format!(
                "a {} production order cannot be reversed",
                doc.status
            )));
        }
        let own = document::postings_for(&mut *ctx.conn, doc.id).await?;
        if !own.iter().any(|p| p.reverses_id.is_none())
            && batch::has_posted_batches(&mut *ctx.conn, doc.id).await?
        {
            // Completed by batches: each is reversed.
            batch::reverse_all(ctx, doc.id, input.posting_date).await?;
        } else {
            let original = document::original_posting(&mut *ctx.conn, &doc).await?;
            let memo = input
                .memo
                .or_else(|| doc.number.as_ref().map(|n| format!("Reversal of {n}")));
            document::reverse_posting(ctx, original.id, input.posting_date, memo).await?;
        }
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}

// ------------------------------------------------------------- scanning

/// Offer a traveler action when the scanned operation is in one of these
/// statuses.
struct StepIs(&'static [&'static str]);

#[erpcraft_kernel::async_trait]
impl erpcraft_kernel::scan::ScanOffer for StepIs {
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &erpcraft_kernel::scan::Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        let Some(line_no) = scanned.line_no else {
            return Ok(None);
        };
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM production_order_step WHERE document_id = $1 AND line_no = $2",
        )
        .bind(scanned.id)
        .bind(line_no)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        Ok(status
            .filter(|s| self.0.contains(&s.as_str()))
            .map(|_| Map::new()))
    }
}
