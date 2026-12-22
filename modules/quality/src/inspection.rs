//! Inspections: opened by hand, by a scan or for what a document brought
//! in; results recorded per characteristic and sample; completed to a
//! pass or a failure, signed off by a person where the plan asks.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use erpcraft_kernel::entity::ListQuery;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::holds::{self, Goods, Holder};
use crate::{INSPECT, MANAGE, READ, call, clean, person};

/// The command a signature is asked through, when installed.
pub(crate) const TASK_CREATE: &str = "task.create";
const TASK_GET: &str = "task.get";
const TASK_CANCEL: &str = "task.cancel";
const ORDER_PROGRESS: &str = "production_order.progress";

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Receipt,
    FirstPiece,
    InProcess,
    Final,
}

impl Stage {
    pub fn text(self) -> &'static str {
        match self {
            Stage::Receipt => "receipt",
            Stage::FirstPiece => "first_piece",
            Stage::InProcess => "in_process",
            Stage::Final => "final",
        }
    }
}

// ------------------------------------------------------------------ model

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Plan {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub name: String,
    pub item_id: Uuid,
    pub stage: String,
    pub operation_seq: Option<i32>,
    pub hold: bool,
    pub sign_off: bool,
    pub signer_role_id: Option<Uuid>,
    pub active: bool,
}

const PLAN_COLUMNS: &str = "id, company_id, code, name, item_id, stage, operation_seq, \
    hold, sign_off, signer_role_id, active";

pub(crate) async fn plan(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Option<Plan>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {PLAN_COLUMNS} FROM inspection_plan WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

/// The active plans of an item at a stage, for an operation when given.
pub(crate) async fn plans_for(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    item: Uuid,
    stage: &str,
    seq: Option<i32>,
) -> Result<Vec<Plan>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {PLAN_COLUMNS} FROM inspection_plan
         WHERE company_id = $1 AND item_id = $2 AND stage = $3 AND active
           AND (operation_seq IS NULL OR $4::integer IS NULL OR operation_seq = $4)
         ORDER BY code"
    ))
    .bind(company)
    .bind(item)
    .bind(stage)
    .bind(seq)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Inspection {
    pub id: Uuid,
    pub company_id: Uuid,
    pub plan_id: Uuid,
    pub item_id: Uuid,
    /// receipt, first_piece, in_process or final.
    pub stage: String,
    /// open, awaiting_signature, passed, failed or cancelled.
    pub status: String,
    /// The type of the document that brought it about.
    pub source_type: Option<String>,
    pub source_id: Option<Uuid>,
    /// For an operation: the production order and the operation's line.
    pub order_id: Option<Uuid>,
    pub line_no: Option<i32>,
    pub warehouse_id: Option<Uuid>,
    pub lot_id: Option<Uuid>,
    pub lot_code: Option<String>,
    pub hu_id: Option<Uuid>,
    pub qty: Option<Decimal>,
    /// Whether it holds the lot, the handling unit, the operation.
    pub held_lot: bool,
    pub held_hu: bool,
    pub held_step: bool,
    /// The inspection whose failure this one checks again, after rework.
    pub reinspects_id: Option<Uuid>,
    /// The task that asks for the signature.
    pub task_id: Option<Uuid>,
    pub signed_by: Option<Uuid>,
    pub note: Option<String>,
    pub opened_by: Uuid,
    pub opened_at: DateTime<Utc>,
    pub decided_by: Option<Uuid>,
    pub decided_at: Option<DateTime<Utc>>,
}

pub(crate) const COLUMNS: &str = "id, company_id, plan_id, item_id, stage, status, source_type, \
    source_id, order_id, line_no, warehouse_id, lot_id, lot_code, hu_id, qty, held_lot, held_hu, \
    held_step, reinspects_id, task_id, signed_by, note, opened_by, opened_at, decided_by, \
    decided_at";

/// One characteristic of the plan, with what has been recorded for it.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Characteristic {
    pub id: Uuid,
    pub name: String,
    /// measure or attribute.
    pub kind: String,
    pub nominal: Option<Decimal>,
    pub tolerance_minus: Option<Decimal>,
    pub tolerance_plus: Option<Decimal>,
    pub unit: Option<String>,
    pub method: Option<String>,
    /// The samples to record.
    pub sample_size: i32,
    pub required: bool,
    /// Samples recorded (the latest result of each).
    #[sqlx(default)]
    pub recorded: i32,
    /// Of those, the samples that failed.
    #[sqlx(default)]
    pub failed: i32,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct InspectionView {
    #[serde(flatten)]
    pub inspection: Inspection,
    pub characteristics: Vec<Characteristic>,
    /// The nonconformance its failure opened.
    pub nonconformance_id: Option<Uuid>,
}

pub(crate) async fn load(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<Option<Inspection>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM inspection WHERE id = $1 {}",
        if lock { "FOR UPDATE" } else { "" }
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

/// The inspection, for a caller who may act on it with `permission`. One
/// they may not even read is not found, so that its existence is not
/// told.
pub(crate) async fn acting_on(ctx: &mut Ctx<'_>, id: Uuid, permission: &str) -> Result<Inspection> {
    let found = load(ctx, id, true).await?;
    let Some(inspection) = found else {
        return Err(Error::not_found("inspection"));
    };
    let company = inspection.company_id;
    if !ctx.actor.can(READ, company)
        && !ctx.actor.can(permission, company)
        && !ctx.actor.can(INSPECT, company)
    {
        return Err(Error::not_found("inspection"));
    }
    ctx.require(permission, company)?;
    ctx.touch("inspection", id);
    Ok(inspection)
}

async fn characteristics(
    ctx: &mut Ctx<'_>,
    inspection: &Inspection,
) -> Result<Vec<Characteristic>> {
    Ok(sqlx::query_as(
        "WITH latest AS (
             SELECT DISTINCT ON (characteristic_id, sample_no) characteristic_id, sample_no, passed
             FROM inspection_result WHERE inspection_id = $2
             ORDER BY characteristic_id, sample_no, recorded_at DESC, id DESC)
         SELECT c.id, c.name, c.kind, c.nominal, c.tolerance_minus, c.tolerance_plus, c.unit,
                c.method, COALESCE(c.sample_size, p.sample_size) AS sample_size, c.required,
                (SELECT count(*)::integer FROM latest l WHERE l.characteristic_id = c.id
                    AND l.sample_no <= COALESCE(c.sample_size, p.sample_size)) AS recorded,
                (SELECT count(*)::integer FROM latest l WHERE l.characteristic_id = c.id
                    AND NOT l.passed) AS failed
         FROM inspection_characteristic c JOIN inspection_plan p ON p.id = c.plan_id
         WHERE c.plan_id = $1
         ORDER BY c.position, c.name",
    )
    .bind(inspection.plan_id)
    .bind(inspection.id)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

pub(crate) async fn view(ctx: &mut Ctx<'_>, inspection: Inspection) -> Result<InspectionView> {
    let characteristics = characteristics(ctx, &inspection).await?;
    let nonconformance_id = sqlx::query_scalar(
        "SELECT id FROM nonconformance WHERE inspection_id = $1 ORDER BY raised_at LIMIT 1",
    )
    .bind(inspection.id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    Ok(InspectionView {
        inspection,
        characteristics,
        nonconformance_id,
    })
}

// ------------------------------------------------------------------- open

/// What to open an inspection of.
#[derive(Debug, Clone, Default)]
pub(crate) struct NewInspection {
    pub source_type: Option<String>,
    pub source_id: Option<Uuid>,
    pub order_id: Option<Uuid>,
    pub line_no: Option<i32>,
    pub warehouse_id: Option<Uuid>,
    pub lot_id: Option<Uuid>,
    pub lot_code: Option<String>,
    pub hu_id: Option<Uuid>,
    pub qty: Option<Decimal>,
    pub reinspects_id: Option<Uuid>,
    pub note: Option<String>,
}

/// Open an inspection by a plan, and hold what the plan says to hold.
/// One opened before for the same plan and source is returned as it is,
/// with `false`.
pub(crate) async fn open(
    ctx: &mut Ctx<'_>,
    plan: &Plan,
    new: NewInspection,
) -> Result<(Inspection, bool)> {
    if new.source_id.is_some() && new.reinspects_id.is_none() {
        let found: Option<Inspection> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM inspection
             WHERE plan_id = $1 AND source_id = $2 AND lot_id IS NOT DISTINCT FROM $3
               AND hu_id IS NOT DISTINCT FROM $4 AND line_no IS NOT DISTINCT FROM $5
               AND reinspects_id IS NULL AND status <> 'cancelled'"
        ))
        .bind(plan.id)
        .bind(new.source_id)
        .bind(new.lot_id)
        .bind(new.hu_id)
        .bind(new.line_no)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if let Some(found) = found {
            return Ok((found, false));
        }
    }
    if plan.stage == "first_piece" && new.order_id.is_none() {
        return Err(Error::field(
            "order_id",
            "a first piece is of an operation: name the production order and its line",
        ));
    }
    let id = new_id();
    sqlx::query(
        "INSERT INTO inspection (id, company_id, plan_id, item_id, stage, source_type, source_id,
             order_id, line_no, warehouse_id, lot_id, lot_code, hu_id, qty, reinspects_id, note,
             opened_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
    )
    .bind(id)
    .bind(plan.company_id)
    .bind(plan.id)
    .bind(plan.item_id)
    .bind(&plan.stage)
    .bind(&new.source_type)
    .bind(new.source_id)
    .bind(new.order_id)
    .bind(new.line_no)
    .bind(new.warehouse_id)
    .bind(new.lot_id)
    .bind(&new.lot_code)
    .bind(new.hu_id)
    .bind(new.qty)
    .bind(new.reinspects_id)
    .bind(&new.note)
    .bind(person(ctx.actor))
    .execute(&mut *ctx.conn)
    .await?;
    ctx.touch("inspection", id);
    if plan.hold {
        let reason = format!("inspection by plan {} is open", plan.code);
        let (mut lot, mut hu, mut step) = (false, false, false);
        let holder = Holder::Inspection(id);
        // Goods the plan held as they were received are held by the
        // inspection from now: its own hold first, then the plan's off.
        let received = format!("inspection by plan {} opened", plan.code);
        if let Some(lot_id) = new.lot_id {
            lot = holds::hold(ctx, Goods::Lot, lot_id, holder, &reason).await?;
            if new.source_id.is_some() {
                holds::release(ctx, Goods::Lot, lot_id, Holder::Plan(plan.id), &received).await?;
            }
        } else if let Some(hu_id) = new.hu_id {
            hu = holds::hold(ctx, Goods::Hu, hu_id, holder, &reason).await?;
            if new.source_id.is_some() {
                holds::release(ctx, Goods::Hu, hu_id, Holder::Plan(plan.id), &received).await?;
            }
        }
        if plan.stage == "first_piece"
            && let (Some(order), Some(line)) = (new.order_id, new.line_no)
        {
            step = holds::hold_step(ctx, order, line, holder, &reason).await?;
        }
        sqlx::query(
            "UPDATE inspection SET held_lot = $2, held_hu = $3, held_step = $4 WHERE id = $1",
        )
        .bind(id)
        .bind(lot)
        .bind(hu)
        .bind(step)
        .execute(&mut *ctx.conn)
        .await?;
    }
    let inspection = load(ctx, id, false)
        .await?
        .ok_or_else(|| Error::internal("an inspection just opened is gone"))?;
    Ok((inspection, true))
}

/// A lot as the caller may read it: its company, item and number.
pub(crate) async fn lot(ctx: &mut Ctx<'_>, id: Uuid) -> Result<(Uuid, Uuid, String)> {
    let lot = erpcraft_kernel::entity::get(ctx, "stock_lot", id)
        .await
        .map_err(|_| Error::field("lot_id", "no such lot"))?;
    let uuid = |field: &str| lot[field].as_str().and_then(|v| Uuid::parse_str(v).ok());
    match (uuid("company_id"), uuid("item_id"), lot["code"].as_str()) {
        (Some(company), Some(item), Some(code)) => Ok((company, item, code.to_owned())),
        _ => Err(Error::field("lot_id", "no such lot")),
    }
}

/// The lot of an item with this number, as the caller may read it.
pub(crate) async fn lot_by_code(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    item: Uuid,
    code: &str,
) -> Result<Option<Uuid>> {
    let query = ListQuery {
        filters: vec![
            ("company_id".into(), company.to_string()),
            ("item_id".into(), item.to_string()),
            ("code".into(), code.to_owned()),
        ],
        limit: Some(1),
        skip_total: true,
        ..ListQuery::default()
    };
    let page = erpcraft_kernel::entity::list(ctx, "stock_lot", &query).await?;
    Ok(page
        .items
        .first()
        .and_then(|lot| lot["id"].as_str())
        .and_then(|id| Uuid::parse_str(id).ok()))
}

/// The product of a production order, as the caller may read it.
pub(crate) async fn product_of(ctx: &mut Ctx<'_>, order: Uuid) -> Result<(Uuid, Uuid)> {
    let view = erpcraft_kernel::document::get(ctx, "production_order", order)
        .await
        .map_err(|_| Error::field("order_id", "no such production order"))?;
    let item = view.body["item_id"]
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| Error::field("order_id", "the order names no product"))?;
    Ok((view.header.company_id, item))
}

/// The routing sequence number of an operation of an order, by its line.
pub(crate) async fn operation_seq(ctx: &Ctx<'_>, order: Uuid, line_no: i32) -> Result<i32> {
    let progress = call(ctx, ORDER_PROGRESS, json!({ "id": order }), None).await?;
    progress["operations"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|op| op["line_no"].as_i64() == Some(i64::from(line_no)))
        .and_then(|op| op["seq"].as_i64())
        .map(|seq| seq as i32)
        .ok_or_else(|| {
            Error::field(
                "line_no",
                "the order has no operation with this line number",
            )
        })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenInput {
    /// The company; the lot's or the order's when left out.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The plan to inspect by. When left out, the one active plan of the
    /// item at the stage (and, for an operation, of the operation).
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "inspection_plan", "key": "id" }))]
    plan_id: Option<Uuid>,
    /// receipt, first_piece, in_process or final, to choose the plan by:
    /// first_piece for an operation and receipt for a lot when left out.
    stage: Option<Stage>,
    /// The item; the lot's or the order's product when left out.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Option<Uuid>,
    /// The lot (or serial) inspected: held while the inspection is open,
    /// if the plan says so.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "stock_lot", "key": "id" }))]
    lot_id: Option<Uuid>,
    /// The handling unit inspected, for goods of no lot: held likewise.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "stock_hu", "key": "id" }))]
    hu_id: Option<Uuid>,
    /// For an operation: the production order.
    order_id: Option<Uuid>,
    /// For an operation: its line number on the order. A first piece holds
    /// the operation while it is inspected, if the plan says so.
    line_no: Option<i32>,
    /// Where the goods are.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    warehouse_id: Option<Uuid>,
    /// How many are inspected (or stand behind the sample), in the item's
    /// stock unit.
    qty: Option<Decimal>,
    /// The station the inspection is opened at, kept in the note.
    station: Option<String>,
    /// A word on it.
    note: Option<String>,
}

pub struct Open;

#[async_trait]
impl Command for Open {
    type Input = OpenInput;
    type Output = InspectionView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "inspection.open",
            "Open an inspection of a lot, a handling unit or an operation of a production \
             order, by a plan (named, or the one active plan of the item at the stage). While \
             it is open, the plan's hold keeps the lot or handling unit from being issued \
             (through stock_lot.set_status or stock_hu.set_status) and, for a first piece, \
             the operation from taking reports (through production_order.hold_operation); \
             the caller needs the rights those commands take. Takes inspection:record.",
        )
        .label("Inspect")
        .resource("inspection")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: OpenInput) -> Result<InspectionView> {
        if input.order_id.is_some() != input.line_no.is_some() {
            return Err(Error::field(
                "line_no",
                "an operation is named by the order and its line number together",
            ));
        }
        let mut company = input.company_id;
        let mut item = input.item_id;
        let mut lot_code = None;
        if let Some(lot_id) = input.lot_id {
            let (lot_company, lot_item, code) = lot(ctx, lot_id).await?;
            if company.is_some_and(|c| c != lot_company) || item.is_some_and(|i| i != lot_item) {
                return Err(Error::field(
                    "lot_id",
                    "the lot is of another item or company",
                ));
            }
            company = Some(lot_company);
            item = Some(lot_item);
            lot_code = Some(code);
        }
        let mut seq = None;
        if let (Some(order), Some(line)) = (input.order_id, input.line_no) {
            let (order_company, product) = product_of(ctx, order).await?;
            if company.is_some_and(|c| c != order_company) {
                return Err(Error::field("order_id", "the order is of another company"));
            }
            company = Some(order_company);
            item.get_or_insert(product);
            seq = Some(operation_seq(ctx, order, line).await?);
        }
        let company = company.ok_or_else(|| {
            Error::field("company_id", "name the company, or a lot or order of it")
        })?;
        ctx.require(crate::INSPECT, company)?;
        let plan = match input.plan_id {
            Some(id) => plan(ctx, id)
                .await?
                .filter(|p| p.company_id == company && p.active)
                .ok_or_else(|| Error::field("plan_id", "no such active plan of the company"))?,
            None => {
                let item = item.ok_or_else(|| {
                    Error::field("item_id", "name the plan, or the item to find its plan")
                })?;
                let stage = input.stage.unwrap_or(if input.order_id.is_some() {
                    Stage::FirstPiece
                } else {
                    Stage::Receipt
                });
                let mut found = plans_for(ctx, company, item, stage.text(), seq).await?;
                match found.len() {
                    1 => found.remove(0),
                    0 => {
                        return Err(Error::field(
                            "plan_id",
                            format!("the item has no active {} plan here", stage.text()),
                        ));
                    }
                    n => {
                        return Err(Error::field(
                            "plan_id",
                            format!("{n} active plans apply: name the one to inspect by"),
                        ));
                    }
                }
            }
        };
        if item.is_some_and(|i| i != plan.item_id) {
            return Err(Error::field("plan_id", "the plan is for another item"));
        }
        if let (Some(want), Some(seq)) = (plan.operation_seq, seq)
            && want != seq
        {
            return Err(Error::field("plan_id", "the plan is for another operation"));
        }
        if let Some(qty) = input.qty
            && qty <= Decimal::ZERO
        {
            return Err(Error::field("qty", "must be more than zero"));
        }
        let note = match (clean(input.station, 200), clean(input.note, 2000)) {
            (Some(station), Some(note)) => Some(format!("{note} (at {station})")),
            (Some(station), None) => Some(format!("at {station}")),
            (None, note) => note,
        };
        let (source_type, source_id) = match input.order_id {
            Some(order) if plan.stage == "first_piece" => {
                (Some("production_order".to_owned()), Some(order))
            }
            _ => (None, None),
        };
        let (inspection, made) = open(
            ctx,
            &plan,
            NewInspection {
                source_type,
                source_id,
                order_id: input.order_id,
                line_no: input.line_no,
                warehouse_id: input.warehouse_id,
                lot_id: input.lot_id,
                lot_code,
                hu_id: input.hu_id,
                qty: input.qty,
                reinspects_id: None,
                note,
            },
        )
        .await?;
        if !made {
            ctx.no_change();
        }
        view(ctx, inspection).await
    }
}

// --------------------------------------------------- open for a document

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenForInput {
    /// The document's type: purchase_receipt (receipt plans),
    /// production_report (final plans for its output, and the first piece
    /// of its operation) or production_order (final plans).
    doc_type: String,
    /// The posted document.
    id: Uuid,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Opened {
    /// The inspections the document calls for, opened now or before.
    pub inspections: Vec<Inspection>,
}

pub struct OpenFor;

#[async_trait]
impl Command for OpenFor {
    type Input = OpenForInput;
    type Output = Opened;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "inspection.open_for",
            "Open the inspections a posted document calls for: for each lot (or handling \
             unit, or the goods) of an item it brought in that has an active plan for the \
             stage (receipt for a purchase receipt, final for production output), and the \
             first piece of a production report's operation. Each is held as its plan says. \
             Run by the module when such a document is posted, as the user the company's \
             quality settings name; running it again opens nothing twice. Takes \
             inspection:record.",
        )
        .resource("inspection")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: OpenForInput) -> Result<Opened> {
        let stage = match input.doc_type.as_str() {
            "purchase_receipt" => "receipt",
            "production_report" | "production_order" => "final",
            _ => {
                return Err(Error::field(
                    "doc_type",
                    "inspections are opened for a purchase_receipt, a production_report or a \
                     production_order",
                ));
            }
        };
        let doc = erpcraft_kernel::document::get(ctx, &input.doc_type, input.id).await?;
        let company = doc.header.company_id;
        ctx.require(INSPECT, company)?;
        let mut opened = vec![];
        let lines: BTreeMap<String, Value> = doc.body["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| Some((l["id"].as_str()?.to_owned(), l.clone())))
            .collect();
        // What it brought in: the stock entries of its postings that are not
        // reversals, going in.
        let entries: Vec<Value> = doc
            .postings
            .iter()
            .filter(|p| p.posting.reverses_id.is_none())
            .flat_map(|p| p.entries.get("stock").cloned().unwrap_or_default())
            .filter(|e| {
                e["qty"]
                    .as_str()
                    .and_then(|q| q.parse::<Decimal>().ok())
                    .is_some_and(|q| q > Decimal::ZERO)
            })
            .collect();
        let uuid = |v: &Value| v.as_str().and_then(|v| Uuid::parse_str(v).ok());
        for entry in &entries {
            let (Some(item), Some(warehouse)) =
                (uuid(&entry["item_id"]), uuid(&entry["warehouse_id"]))
            else {
                continue;
            };
            let plans = plans_for(ctx, company, item, stage, None).await?;
            if plans.is_empty() {
                continue;
            }
            let qty = entry["qty"]
                .as_str()
                .and_then(|q| q.parse::<Decimal>().ok());
            let hu = entry["source_line_id"]
                .as_str()
                .and_then(|line| lines.get(line))
                .and_then(|line| uuid(&line["hu_id"]));
            let lots: Vec<(String, Option<Decimal>)> = entry["lots"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|l| {
                    Some((
                        l["lot"].as_str()?.to_owned(),
                        l["qty"].as_str().and_then(|q| q.parse().ok()),
                    ))
                })
                .collect();
            for plan in &plans {
                let base = NewInspection {
                    source_type: Some(input.doc_type.clone()),
                    source_id: Some(doc.header.id),
                    warehouse_id: Some(warehouse),
                    ..NewInspection::default()
                };
                if lots.is_empty() {
                    let (inspection, _) = open(
                        ctx,
                        plan,
                        NewInspection {
                            hu_id: hu,
                            qty,
                            ..base
                        },
                    )
                    .await?;
                    opened.push(inspection);
                    continue;
                }
                for (code, lot_qty) in &lots {
                    let lot_id = lot_by_code(ctx, company, item, code).await?;
                    let (inspection, _) = open(
                        ctx,
                        plan,
                        NewInspection {
                            lot_id,
                            lot_code: Some(code.clone()),
                            hu_id: if lot_id.is_none() { hu } else { None },
                            qty: lot_qty.or(qty),
                            ..base.clone()
                        },
                    )
                    .await?;
                    opened.push(inspection);
                }
            }
        }
        // The first piece of a production report's operation.
        if input.doc_type == "production_report"
            && let (Some(order), Some(line)) = (
                uuid(&doc.body["order_id"]),
                doc.body["line_no"].as_i64().map(|l| l as i32),
            )
        {
            let (_, product) = product_of(ctx, order).await?;
            let plans = plans_for(ctx, company, product, "first_piece", None).await?;
            if !plans.is_empty() {
                let seq = operation_seq(ctx, order, line).await?;
                for plan in plans
                    .iter()
                    .filter(|p| p.operation_seq.is_none_or(|s| s == seq))
                {
                    let (inspection, _) = open(
                        ctx,
                        plan,
                        NewInspection {
                            source_type: Some("production_order".into()),
                            source_id: Some(order),
                            order_id: Some(order),
                            line_no: Some(line),
                            ..NewInspection::default()
                        },
                    )
                    .await?;
                    opened.push(inspection);
                }
            }
        }
        if opened.is_empty() {
            ctx.no_change();
        }
        Ok(Opened {
            inspections: opened,
        })
    }
}

// ----------------------------------------------------------------- record

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResultInput {
    /// The characteristic of the inspection's plan.
    characteristic_id: Uuid,
    /// Which sample, from 1; 1 when left out. Recording a sample again
    /// sets it right: the latest counts.
    sample_no: Option<i32>,
    /// For a measure: the value read, as a string.
    value: Option<Decimal>,
    /// For an attribute: whether it passes. For a measure it is worked out
    /// from the nominal and the tolerances.
    passed: Option<bool>,
    /// A word on it.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordInput {
    /// The inspection.
    id: Uuid,
    /// What was found.
    results: Vec<ResultInput>,
}

pub struct Record;

#[async_trait]
impl Command for Record {
    type Input = RecordInput;
    type Output = InspectionView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "inspection.record",
            "Record results of an open inspection: per characteristic and sample, a measured \
             value (passing within the nominal and its tolerances) or, for an attribute, \
             whether it passes. Results are kept as recorded; recording a sample again sets \
             it right. Takes inspection:record.",
        )
        .label("Record results")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<InspectionView> {
        let inspection = acting_on(ctx, input.id, INSPECT).await?;
        if inspection.status != "open" {
            return Err(Error::state(format!(
                "results are recorded on an open inspection, not a {} one",
                inspection.status.replace('_', " ")
            )));
        }
        if input.results.is_empty() || input.results.len() > 1000 {
            return Err(Error::field("results", "give between 1 and 1000 results"));
        }
        let known = characteristics(ctx, &inspection).await?;
        let acting = ctx.actor.acting_user_id();
        for (n, result) in input.results.into_iter().enumerate() {
            let field = |name: &str| format!("results.{n}.{name}");
            let Some(c) = known.iter().find(|c| c.id == result.characteristic_id) else {
                return Err(Error::field(
                    &field("characteristic_id"),
                    "not a characteristic of the inspection's plan",
                ));
            };
            let sample = result.sample_no.unwrap_or(1);
            if !(1..=c.sample_size).contains(&sample) {
                return Err(Error::field(
                    &field("sample_no"),
                    format!("must be between 1 and {}", c.sample_size),
                ));
            }
            let passed = if c.kind == "measure" {
                let value = result.value.ok_or_else(|| {
                    Error::field(&field("value"), "a measure is recorded with its value")
                })?;
                within(value, c)
            } else {
                result.passed.ok_or_else(|| {
                    Error::field(&field("passed"), "say whether the attribute passes")
                })?
            };
            sqlx::query(
                "INSERT INTO inspection_result (id, inspection_id, company_id, characteristic_id,
                     sample_no, value, passed, note, recorded_by, acting_user_id)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            )
            .bind(new_id())
            .bind(inspection.id)
            .bind(inspection.company_id)
            .bind(c.id)
            .bind(sample)
            .bind(result.value)
            .bind(passed)
            .bind(clean(result.note, 2000))
            .bind(ctx.actor.user_id)
            .bind(acting)
            .execute(&mut *ctx.conn)
            .await?;
        }
        view(ctx, inspection).await
    }
}

/// Whether a measured value is within the nominal and its tolerances.
fn within(value: Decimal, c: &Characteristic) -> bool {
    let Some(nominal) = c.nominal else {
        return false;
    };
    let low = nominal - c.tolerance_minus.unwrap_or_default();
    let high = nominal + c.tolerance_plus.unwrap_or_default();
    low <= value && value <= high
}

// --------------------------------------------------------------- complete

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompleteInput {
    /// The inspection.
    id: Uuid,
    /// A word on the outcome.
    note: Option<String>,
}

pub struct Complete;

#[async_trait]
impl Command for Complete {
    type Input = CompleteInput;
    type Output = InspectionView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "inspection.complete",
            "Complete an inspection once every sample of its required characteristics is \
             recorded: it passes when no latest result failed. A pass releases what it held \
             (unless another open inspection or nonconformance holds it too). A failure \
             opens a nonconformance and keeps the goods held; a failed first piece holds its \
             operation. Where the plan asks for a signature, the first call gives a task to \
             whoever holds the signer role (through task.create) and the inspection awaits \
             it; once the task is completed with the signature, the inspection completes by \
             itself, or with this command again. Takes inspection:record.",
        )
        .label("Complete")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CompleteInput) -> Result<InspectionView> {
        let inspection = acting_on(ctx, input.id, INSPECT).await?;
        if !["open", "awaiting_signature"].contains(&inspection.status.as_str()) {
            if ["passed", "failed"].contains(&inspection.status.as_str()) {
                ctx.no_change();
                return view(ctx, inspection).await;
            }
            return Err(Error::state(format!(
                "a {} inspection is not completed",
                inspection.status
            )));
        }
        let plan = plan(ctx, inspection.plan_id)
            .await?
            .ok_or_else(|| Error::internal("an inspection without its plan"))?;
        let known = characteristics(ctx, &inspection).await?;
        if let Some(c) = known
            .iter()
            .find(|c| c.required && c.recorded < c.sample_size)
        {
            return Err(Error::state(format!(
                "{} needs {} samples recorded, and has {}",
                c.name, c.sample_size, c.recorded
            )));
        }
        let failed: Vec<&str> = known
            .iter()
            .filter(|c| c.failed > 0)
            .map(|c| c.name.as_str())
            .collect();
        let passed = failed.is_empty();
        // A pass records item property values once it has committed (by
        // the subscriber); refused up front when they could not be.
        if passed {
            crate::properties::check(ctx, &inspection).await?;
        }
        let note = clean(input.note, 2000);
        let mut signed_by = None;
        if plan.sign_off {
            match inspection.task_id {
                None => return ask_signature(ctx, &plan, inspection, passed, note).await,
                Some(task) => {
                    let found = call(ctx, TASK_GET, json!({ "id": task }), None).await?;
                    if found["state"] != "done" {
                        ctx.no_change();
                        return Err(Error::state(
                            "the inspection awaits its signature: the task is not completed yet",
                        ));
                    }
                    signed_by = found["done_by"]
                        .as_str()
                        .and_then(|v| Uuid::parse_str(v).ok());
                    let signer = signed_by
                        .ok_or_else(|| Error::state("the signature task names no signer"))?;
                    if let Some(why) = unfit_signer(ctx, &inspection, signer).await? {
                        // That signature does not count: asked again.
                        return ask_signature_again(
                            ctx, &plan, inspection, passed, note, task, &why,
                        )
                        .await;
                    }
                }
            }
        }
        let status = if passed { "passed" } else { "failed" };
        let inspection: Inspection = sqlx::query_as(&format!(
            "UPDATE inspection SET status = $2, decided_by = $3, decided_at = now(),
                signed_by = $4, note = COALESCE($5, note)
             WHERE id = $1 RETURNING {COLUMNS}"
        ))
        .bind(inspection.id)
        .bind(status)
        .bind(person(ctx.actor))
        .bind(signed_by)
        .bind(&note)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if passed {
            release_all(
                ctx,
                &inspection,
                &format!("inspection by plan {} passed", plan.code),
            )
            .await?;
        } else {
            // The nonconformance holds the goods (and a first piece's
            // operation) from now: its holds first, then the inspection's
            // off.
            crate::disposition::from_failure(ctx, &plan, &inspection, &failed).await?;
            release_all(
                ctx,
                &inspection,
                &format!(
                    "inspection by plan {} failed: held by its nonconformance",
                    plan.code
                ),
            )
            .await?;
        }
        view(ctx, inspection).await
    }
}

/// Why a person may not sign an inspection off, if they may not: they
/// recorded any of its results (nobody approves their own work), or they
/// lack the rights to complete it and take off what it holds.
pub(crate) async fn unfit_signer(
    ctx: &mut Ctx<'_>,
    inspection: &Inspection,
    signer: Uuid,
) -> Result<Option<String>> {
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM inspection_result
                         WHERE inspection_id = $1 AND (recorded_by = $2 OR acting_user_id = $2))",
    )
    .bind(inspection.id)
    .bind(signer)
    .fetch_one(&mut *ctx.conn)
    .await?;
    if recorded {
        return Ok(Some(
            "the signer recorded results of the inspection, and may not sign it off".into(),
        ));
    }
    let actor = erpcraft_kernel::authz::load_actor(ctx.kernel.pool(), signer, None).await?;
    let company = inspection.company_id;
    let mut needs = vec![INSPECT];
    if inspection.held_lot {
        needs.push("stock_lot:set_status");
    }
    if inspection.held_hu {
        needs.push("stock_hu:set_status");
    }
    if inspection.held_step {
        needs.push("production_order:hold");
    }
    if let Some(missing) = needs.into_iter().find(|p| !actor.can(p, company)) {
        return Ok(Some(format!(
            "the signer may not complete the inspection ({missing})"
        )));
    }
    Ok(None)
}

/// A signature that does not count: the inspection asks for another, by a
/// new task.
async fn ask_signature_again(
    ctx: &mut Ctx<'_>,
    plan: &Plan,
    inspection: Inspection,
    passed: bool,
    note: Option<String>,
    old_task: Uuid,
    why: &str,
) -> Result<InspectionView> {
    let note = Some(match note {
        Some(note) => format!("{note} (signature not accepted: {why})"),
        None => format!("signature not accepted: {why}"),
    });
    let key = format!("inspection.sign_off:{}:{old_task}", inspection.id);
    ask_signature_keyed(ctx, plan, inspection, passed, note, key).await
}

/// Ask for the signature an inspection's plan takes: a task to whoever
/// holds the signer role, about the inspection.
async fn ask_signature(
    ctx: &mut Ctx<'_>,
    plan: &Plan,
    inspection: Inspection,
    passed: bool,
    note: Option<String>,
) -> Result<InspectionView> {
    let key = format!("inspection.sign_off:{}", inspection.id);
    ask_signature_keyed(ctx, plan, inspection, passed, note, key).await
}

async fn ask_signature_keyed(
    ctx: &mut Ctx<'_>,
    plan: &Plan,
    inspection: Inspection,
    passed: bool,
    note: Option<String>,
    key: String,
) -> Result<InspectionView> {
    if !ctx.kernel.registry().has_command(TASK_CREATE) {
        return Err(Error::state(
            "the plan takes a signature, and no module that keeps tasks is installed",
        ));
    }
    let role = plan
        .signer_role_id
        .ok_or_else(|| Error::state("the plan takes a signature but names no signer role"))?;
    let outcome = if passed { "passed" } else { "failed" };
    let task = call(
        ctx,
        TASK_CREATE,
        json!({
            "company_id": inspection.company_id,
            "title": format!("Sign off inspection by plan {}", plan.code),
            "instructions": format!(
                "Check the results of the inspection by plan {} ({}) and sign that it {outcome}.",
                plan.code, plan.name
            ),
            "resource": "inspection",
            "record_id": inspection.id,
            "assign_to": { "kind": "role", "role_id": role, "company_id": inspection.company_id },
            "requires": { "kind": "signature",
                          "meaning": format!("the inspection's results are correct: it {outcome}") },
            "requires_person": true,
        }),
        Some(key),
    )
    .await?;
    let task_id = task["id"]
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| Error::internal("task.create returned no id"))?;
    let inspection: Inspection = sqlx::query_as(&format!(
        "UPDATE inspection SET status = 'awaiting_signature', task_id = $2,
            note = COALESCE($3, note)
         WHERE id = $1 RETURNING {COLUMNS}"
    ))
    .bind(inspection.id)
    .bind(task_id)
    .bind(&note)
    .fetch_one(&mut *ctx.conn)
    .await?;
    view(ctx, inspection).await
}

/// Take off every hold an inspection placed; other holders' stay.
pub(crate) async fn release_all(
    ctx: &mut Ctx<'_>,
    inspection: &Inspection,
    reason: &str,
) -> Result<()> {
    let holder = Holder::Inspection(inspection.id);
    if inspection.held_lot
        && let Some(lot) = inspection.lot_id
    {
        holds::release(ctx, Goods::Lot, lot, holder, reason).await?;
    }
    if inspection.held_hu
        && let Some(hu) = inspection.hu_id
    {
        holds::release(ctx, Goods::Hu, hu, holder, reason).await?;
    }
    if inspection.held_step
        && let (Some(order), Some(line)) = (inspection.order_id, inspection.line_no)
    {
        holds::release_step(ctx, order, line, holder, reason).await?;
    }
    Ok(())
}

// ----------------------------------------------------------------- cancel

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelInput {
    /// The inspection.
    id: Uuid,
    /// Why it is not needed.
    reason: String,
}

pub struct Cancel;

#[async_trait]
impl Command for Cancel {
    type Input = CancelInput;
    type Output = InspectionView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "inspection.cancel",
            "Cancel an open inspection that is not needed, saying why: what it held is \
             released (unless another record holds it), and its signature task is \
             cancelled. Takes quality:manage.",
        )
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CancelInput) -> Result<InspectionView> {
        let inspection = acting_on(ctx, input.id, MANAGE).await?;
        if inspection.status == "cancelled" {
            ctx.no_change();
            return view(ctx, inspection).await;
        }
        if !["open", "awaiting_signature"].contains(&inspection.status.as_str()) {
            return Err(Error::state(format!(
                "a {} inspection is not cancelled",
                inspection.status
            )));
        }
        let reason = clean(Some(input.reason), 2000)
            .ok_or_else(|| Error::field("reason", "say why it is cancelled"))?;
        let inspection: Inspection = sqlx::query_as(&format!(
            "UPDATE inspection SET status = 'cancelled', decided_by = $2, decided_at = now(),
                note = $3
             WHERE id = $1 RETURNING {COLUMNS}"
        ))
        .bind(inspection.id)
        .bind(person(ctx.actor))
        .bind(&reason)
        .fetch_one(&mut *ctx.conn)
        .await?;
        release_all(ctx, &inspection, &format!("inspection cancelled: {reason}")).await?;
        if let Some(task) = inspection.task_id
            && ctx.kernel.registry().has_command(TASK_CANCEL)
            && !ctx.is_trial()
        {
            // A task already done or gone stays as it is.
            let _ = call(
                ctx,
                TASK_CANCEL,
                json!({ "id": task, "reason": "the inspection was cancelled" }),
                None,
            )
            .await;
        }
        view(ctx, inspection).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure(nominal: &str, minus: Option<&str>, plus: Option<&str>) -> Characteristic {
        Characteristic {
            id: Uuid::nil(),
            name: "length".into(),
            kind: "measure".into(),
            nominal: Some(nominal.parse().unwrap()),
            tolerance_minus: minus.map(|m| m.parse().unwrap()),
            tolerance_plus: plus.map(|p| p.parse().unwrap()),
            unit: None,
            method: None,
            sample_size: 1,
            required: true,
            recorded: 0,
            failed: 0,
        }
    }

    #[test]
    fn a_measure_passes_within_its_tolerances() {
        let c = measure("10", Some("0.1"), Some("0.2"));
        let d = |s: &str| s.parse::<Decimal>().unwrap();
        assert!(within(d("10"), &c));
        assert!(within(d("9.9"), &c));
        assert!(within(d("10.2"), &c));
        assert!(!within(d("9.89"), &c));
        assert!(!within(d("10.21"), &c));
        let exact = measure("5", None, None);
        assert!(within(d("5.000"), &exact));
        assert!(!within(d("5.001"), &exact));
    }
}
