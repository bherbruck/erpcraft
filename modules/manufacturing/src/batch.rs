//! Batch reports (manufacturing migration 15): what one batch of a
//! production order not tracked by operation really consumed and made.
//!
//! An order may take several batches before it is finished. Each batch is
//! a document of its own, `production_batch`, so traceability links every
//! lot one batch consumed to every lot it made, and to no other batch's.
//! Posting a batch:
//!
//! - takes the actual quantity of each input out of stock: those named,
//!   and with `backflush` the order's other components in proportion to
//!   what the batch made (its output fraction: the main and co-product
//!   quantity made over what the order plans of them);
//! - absorbs the order's activities and standard routing hours in the same
//!   proportion;
//! - values what each input consumed beyond or short of the bill for that
//!   output (its usage variance) at what it left stock for, and posts it to
//!   the account for `material_usage_variance` (else
//!   `production_variance`), unless the order's bill says to absorb it;
//! - receives each output: by-products at their credit value (zero when
//!   none), outputs given a provisional unit cost at that cost (credited to
//!   the account for `provisional_cost`, to be settled later), and the
//!   main product and co-products sharing the rest of the batch's cost by
//!   the order's cost split (quantity, sales value or fixed share).
//!
//! A batch with `finish` completes the order. `production_order.complete`
//! with actual quantities or secondary outputs posts one batch that
//! finishes the order. A batch is reversed by the reversal of its posting
//! while the order is released; reversing a completed order reverses all
//! its batches.

use chrono::NaiveDate;
use erpcraft_gl::GlLine;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView, NewDocument};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    JsonSchema, PgConnection, Result, StateMeta, async_trait, company, new_id, round_money,
    schemars,
};
use erpcraft_stock::{Cost, LineLot, StockLine, lots};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::operations::{account_or, money_line};
use crate::{PRODUCTION_ORDER, carries_stock, load_activities, load_components, load_order};

pub(crate) const PRODUCTION_BATCH: &str = "production_batch";

/// The account purpose credited for output received at a provisional cost.
pub const PROVISIONAL_COST: &str = "provisional_cost";

// ------------------------------------------------------------------ body

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputLine {
    /// The stored line, when read before; ignored.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    pub id: Option<Uuid>,
    /// The item consumed: one of the order's components, or any other item
    /// used in its place (all of which is a usage variance).
    pub item_id: Uuid,
    /// The actual quantity consumed, in the item's stock unit. Left out
    /// for one of the order's components: what the bill expects for the
    /// batch's output.
    #[serde(default)]
    pub qty: Option<Decimal>,
    /// For an item tracked by lot or serial number: the lots consumed,
    /// adding up to the quantity. Taken from the handling unit when one is
    /// named and they are left out.
    #[serde(default)]
    pub lots: Vec<LineLot>,
    /// The handling unit the goods are taken out of; none for loose goods.
    #[serde(default)]
    pub hu_id: Option<Uuid>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputLine {
    /// The stored line, when read before; ignored.
    #[serde(default, skip_serializing)]
    #[allow(dead_code)]
    pub id: Option<Uuid>,
    /// The item made: the order's product (the default) or one of its
    /// co-products or by-products.
    #[serde(default)]
    pub item_id: Option<Uuid>,
    /// The actual quantity made, in the item's stock unit.
    pub qty: Decimal,
    /// For an item tracked by lot or serial number: the lots made, adding
    /// up to the quantity, with their dates.
    #[serde(default)]
    pub lots: Vec<LineLot>,
    /// The handling unit the goods go into; none for loose goods.
    #[serde(default)]
    pub hu_id: Option<Uuid>,
    /// Receive it at this cost per stock unit, to be settled later (a
    /// collect step), instead of a share of the batch's cost. The value is
    /// credited to the account for provisional_cost.
    #[serde(default)]
    pub provisional_unit_cost: Option<Decimal>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    order_id: Uuid,
    #[serde(default)]
    cost_object_id: Option<Uuid>,
    #[serde(default)]
    backflush: Option<bool>,
    #[serde(default)]
    finish: bool,
    #[serde(default)]
    inputs: Vec<InputLine>,
    #[serde(default)]
    outputs: Vec<OutputLine>,
}

fn check_qty(qty: Decimal, collection: &str, n: usize, field: &str, what: &str) -> Result<()> {
    if qty <= Decimal::ZERO || qty.normalize().scale() > 6 {
        return Err(Error::line(
            collection,
            n,
            Some(field),
            format!("{what} is more than zero, with at most 6 decimal places"),
        ));
    }
    Ok(())
}

/// The released order a batch is about, of `company_id` and not tracked
/// by operation. Any other answers the same, whether or not it exists.
async fn order_of(conn: &mut PgConnection, company_id: Uuid, order_id: Uuid) -> Result<()> {
    let ok: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM document d JOIN production_order o ON o.document_id = d.id
                        WHERE d.id = $1 AND d.company_id = $2 AND d.doc_type = 'production_order'
                          AND d.status = 'released' AND o.routing_id IS NULL)",
    )
    .bind(order_id)
    .bind(company_id)
    .fetch_one(&mut *conn)
    .await?;
    if !ok {
        return Err(Error::field(
            "order_id",
            "order_id must be a released production order of this company not tracked by \
             operation (one tracked by operation reports through production reports)",
        ));
    }
    Ok(())
}

pub(crate) struct ProductionBatch;

#[async_trait]
impl DocumentHandler for ProductionBatch {
    /// Every lot a batch consumed went into every lot it made.
    fn transforms_lots(&self) -> bool {
        true
    }

    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: PRODUCTION_BATCH.into(),
            module: String::new(),
            label: "Production batch".into(),
            number_prefix: "PB".into(),
            fields: vec![
                FieldMeta::new(
                    "order_id",
                    "Production order",
                    FieldType::document_in("production_order", &["released"]),
                )
                .required()
                .help("A released production order not tracked by operation."),
                erpcraft_gl::cost_object_field().help(
                    "The cost object the batch's movements and ledger entries are for; the \
                     order's when left out.",
                ),
                FieldMeta::new("backflush", "Backflush", FieldType::Bool).help(
                    "Consume the order's components not named in proportion to what the batch \
                     made. True when left out.",
                ),
                FieldMeta::new("finish", "Finish the order", FieldType::Bool)
                    .help("The order is completed with this batch."),
                FieldMeta::new("item_id", "Product", FieldType::link("item")).readonly(),
                FieldMeta::new("output_fraction", "Output fraction", FieldType::Decimal)
                    .rate(12)
                    .readonly()
                    .help(
                        "Main and co-product quantity made over what the order plans of them: \
                         what the bill's components and activities are scaled by.",
                    ),
                FieldMeta::new("material_cost", "Material", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("absorbed_cost", "Absorbed", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("usage_variance", "Usage variance", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("provisional_value", "Provisional", FieldType::Decimal)
                    .money()
                    .readonly(),
            ],
            collections: vec![
                CollectionMeta {
                    name: "inputs".into(),
                    label: "Consumed".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("item_id", "Item", FieldType::link("item")).required(),
                        FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                            .quantity()
                            .unit_of("item_id", "uom")
                            .help(
                                "The actual quantity consumed. Left out for a component of the \
                                 order: what the bill expects for the batch's output.",
                            ),
                        lots::field(),
                        erpcraft_stock::hu::field(),
                        FieldMeta::new("explicit", "Named", FieldType::Bool)
                            .readonly()
                            .help("Named on the batch; otherwise backflushed when it was posted."),
                        FieldMeta::new("expected_qty", "Expected", FieldType::Decimal)
                            .quantity()
                            .readonly()
                            .help("What the bill expects for the batch's output."),
                        FieldMeta::new("value", "Value", FieldType::Decimal)
                            .money()
                            .readonly(),
                        FieldMeta::new("usage_variance", "Usage variance", FieldType::Decimal)
                            .money()
                            .readonly(),
                    ],
                },
                CollectionMeta {
                    name: "outputs".into(),
                    label: "Made".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("item_id", "Item", FieldType::link("item")).help(
                            "The order's product (when left out), or one of its co-products or \
                             by-products.",
                        ),
                        FieldMeta::new(
                            "kind",
                            "Kind",
                            FieldType::options(&["main", "co_product", "by_product"]),
                        )
                        .readonly(),
                        FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                            .quantity()
                            .unit_of("item_id", "uom")
                            .required(),
                        lots::field(),
                        erpcraft_stock::hu::field(),
                        FieldMeta::new(
                            "provisional_unit_cost",
                            "Provisional unit cost",
                            FieldType::Decimal,
                        )
                        .unit_price()
                        .help(
                            "Receive it at this cost per stock unit, to be settled later, \
                             instead of a share of the batch's cost.",
                        ),
                        FieldMeta::new("value", "Value", FieldType::Decimal)
                            .money()
                            .readonly(),
                    ],
                },
            ],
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
                FieldMeta::new(
                    "order_id",
                    "Production order",
                    FieldType::document("production_order"),
                )
                .readonly(),
            ],
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "production batch body")?;
        order_of(&mut *ctx.conn, doc.company_id, body.order_id).await?;
        if let Some(refusal) =
            erpcraft_gl::cost_object_refusal(&mut *ctx.conn, doc.company_id, body.cost_object_id)
                .await?
        {
            return Err(Error::validation(refusal).with_field("cost_object_id"));
        }
        if body.outputs.is_empty() {
            return Err(Error::field(
                "outputs",
                "a batch reports at least one output it made",
            ));
        }
        let order = load_order(&mut *ctx.conn, body.order_id).await?;
        let mut hus = vec![];
        for (index, line) in body.inputs.iter().enumerate() {
            let n = index + 1;
            if let Some(qty) = line.qty {
                check_qty(qty, "inputs", n, "qty", "the quantity")?;
            }
            lots::check("inputs", n, &line.lots)?;
            hus.push(erpcraft_stock::hu::LineHu {
                hu_id: line.hu_id,
                to_hu_id: None,
            });
        }
        for (index, line) in body.outputs.iter().enumerate() {
            let n = index + 1;
            check_qty(line.qty, "outputs", n, "qty", "the quantity")?;
            lots::check("outputs", n, &line.lots)?;
            if let Some(cost) = line.provisional_unit_cost
                && (cost < Decimal::ZERO || cost.normalize().scale() > 6)
            {
                return Err(Error::line(
                    "outputs",
                    n,
                    Some("provisional_unit_cost"),
                    "the provisional unit cost is zero or more, with at most 6 decimal places",
                ));
            }
            hus.push(erpcraft_stock::hu::LineHu {
                hu_id: line.hu_id,
                to_hu_id: None,
            });
        }
        erpcraft_stock::hu::check(&mut *ctx.conn, doc.company_id, &hus).await?;

        sqlx::query(
            "INSERT INTO production_batch (document_id, order_id, cost_object_id, backflush,
                 finish)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (document_id) DO UPDATE SET order_id = EXCLUDED.order_id,
                cost_object_id = EXCLUDED.cost_object_id, backflush = EXCLUDED.backflush,
                finish = EXCLUDED.finish",
        )
        .bind(doc.id)
        .bind(body.order_id)
        .bind(body.cost_object_id)
        .bind(body.backflush.unwrap_or(true))
        .bind(body.finish)
        .execute(&mut *ctx.conn)
        .await?;
        for table in ["production_batch_input", "production_batch_output"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE document_id = $1"))
                .bind(doc.id)
                .execute(&mut *ctx.conn)
                .await?;
        }
        for (index, line) in body.inputs.iter().enumerate() {
            let n = index + 1;
            let item: Option<(Option<Uuid>,)> = sqlx::query_as(
                "SELECT (SELECT c.id FROM production_order_component c
                         WHERE c.document_id = $2 AND c.item_id = i.id)
                 FROM item i WHERE i.id = $1",
            )
            .bind(line.item_id)
            .bind(body.order_id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            let Some((component,)) = item else {
                return Err(Error::line("inputs", n, Some("item_id"), "not an item"));
            };
            if line.item_id == order.item_id {
                return Err(Error::line(
                    "inputs",
                    n,
                    Some("item_id"),
                    "the order's product is not one of its inputs",
                ));
            }
            if component.is_none() && line.qty.is_none() {
                return Err(Error::line(
                    "inputs",
                    n,
                    Some("qty"),
                    "the item is not a component of the order: give the quantity consumed",
                ));
            }
            sqlx::query(
                "INSERT INTO production_batch_input (id, document_id, line_no, item_id,
                     component_id, qty, lots, hu_id, explicit)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true)",
            )
            .bind(new_id())
            .bind(doc.id)
            .bind(n as i32)
            .bind(line.item_id)
            .bind(component)
            .bind(line.qty)
            .bind(serde_json::to_value(&line.lots).unwrap_or_default())
            .bind(line.hu_id)
            .execute(&mut *ctx.conn)
            .await
            .map_err(|e| match e {
                sqlx::Error::Database(d) if d.is_unique_violation() => {
                    Error::line("inputs", n, Some("item_id"), "the item is named twice")
                }
                e => e.into(),
            })?;
        }
        for (index, line) in body.outputs.iter().enumerate() {
            let n = index + 1;
            let item = line.item_id.unwrap_or(order.item_id);
            let kind: Option<String> = if item == order.item_id {
                Some("main".into())
            } else {
                sqlx::query_scalar(
                    "SELECT kind FROM production_order_output
                     WHERE document_id = $1 AND item_id = $2",
                )
                .bind(body.order_id)
                .bind(item)
                .fetch_optional(&mut *ctx.conn)
                .await?
            };
            let Some(kind) = kind else {
                return Err(Error::line(
                    "outputs",
                    n,
                    Some("item_id"),
                    "not the order's product or one of its co-products or by-products",
                ));
            };
            sqlx::query(
                "INSERT INTO production_batch_output (id, document_id, line_no, item_id, kind,
                     qty, lots, hu_id, provisional_unit_cost)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            )
            .bind(new_id())
            .bind(doc.id)
            .bind(n as i32)
            .bind(item)
            .bind(kind)
            .bind(line.qty)
            .bind(serde_json::to_value(&line.lots).unwrap_or_default())
            .bind(line.hu_id)
            .bind(line.provisional_unit_cost)
            .execute(&mut *ctx.conn)
            .await
            .map_err(|e| match e {
                sqlx::Error::Database(d) if d.is_unique_violation() => {
                    Error::line("outputs", n, Some("item_id"), "the item is named twice")
                }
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
        Ok(json!({ "order_id": body["order_id"] }))
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        #[derive(sqlx::FromRow)]
        struct Row {
            order_id: Uuid,
            cost_object_id: Option<Uuid>,
            backflush: bool,
            finish: bool,
            item_id: Uuid,
            output_fraction: Option<Decimal>,
            material_cost: Option<Decimal>,
            absorbed_cost: Option<Decimal>,
            usage_variance: Option<Decimal>,
            provisional_value: Option<Decimal>,
        }
        let r: Row = sqlx::query_as(
            "SELECT p.order_id, p.cost_object_id, p.backflush, p.finish, b.item_id,
                    trim_scale(p.output_fraction) AS output_fraction, p.material_cost,
                    p.absorbed_cost, p.usage_variance, p.provisional_value
             FROM production_batch p
             JOIN production_order o ON o.document_id = p.order_id
             JOIN bom b ON b.id = o.bom_id
             WHERE p.document_id = $1",
        )
        .bind(doc.id)
        .fetch_one(&mut *conn)
        .await?;
        let inputs: Vec<Value> = sqlx::query_scalar(
            "SELECT json_build_object('id', id, 'line_no', line_no, 'item_id', item_id,
                    'qty', trim_scale(qty)::text, 'lots', lots, 'hu_id', hu_id, 'explicit', explicit,
                    'expected_qty', trim_scale(expected_qty)::text, 'value', value::text,
                    'usage_variance', usage_variance::text)
             FROM production_batch_input WHERE document_id = $1 ORDER BY line_no",
        )
        .bind(doc.id)
        .fetch_all(&mut *conn)
        .await?;
        let outputs: Vec<Value> = sqlx::query_scalar(
            "SELECT json_build_object('id', id, 'line_no', line_no, 'item_id', item_id,
                    'kind', kind, 'qty', trim_scale(qty)::text, 'lots', lots, 'hu_id', hu_id,
                    'provisional_unit_cost', trim_scale(provisional_unit_cost)::text,
                    'value', value::text)
             FROM production_batch_output WHERE document_id = $1 ORDER BY line_no",
        )
        .bind(doc.id)
        .fetch_all(&mut *conn)
        .await?;
        Ok(json!({
            "order_id": r.order_id,
            "cost_object_id": r.cost_object_id,
            "backflush": r.backflush,
            "finish": r.finish,
            "item_id": r.item_id,
            "output_fraction": r.output_fraction,
            "material_cost": r.material_cost,
            "absorbed_cost": r.absorbed_cost,
            "usage_variance": r.usage_variance,
            "provisional_value": r.provisional_value,
            "inputs": inputs,
            "outputs": outputs,
        }))
    }
}

// ------------------------------------------------------------------ post

#[derive(Debug, sqlx::FromRow)]
struct BatchRow {
    order_id: Uuid,
    cost_object_id: Option<Uuid>,
    backflush: bool,
    finish: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct InputRow {
    id: Uuid,
    line_no: i32,
    item_id: Uuid,
    component_id: Option<Uuid>,
    qty: Option<Decimal>,
    lots: Value,
    hu_id: Option<Uuid>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct OutputRow {
    id: Uuid,
    line_no: i32,
    item_id: Uuid,
    kind: String,
    qty: Decimal,
    lots: Value,
    hu_id: Option<Uuid>,
    provisional_unit_cost: Option<Decimal>,
}

/// Lock a batch's order and check it takes batches.
async fn lock_order(conn: &mut PgConnection, order_id: Uuid) -> Result<Document> {
    let order: Document = sqlx::query_as(
        "SELECT * FROM document WHERE id = $1 AND doc_type = 'production_order' FOR UPDATE",
    )
    .bind(order_id)
    .fetch_one(&mut *conn)
    .await?;
    if order.status != "released" {
        return Err(Error::state(format!(
            "the production order is {}: batches are posted and reversed only while it is \
             released",
            order.status
        )));
    }
    Ok(order)
}

/// Whether an order has posted batches.
pub(crate) async fn has_posted_batches(conn: &mut PgConnection, order_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM production_batch b JOIN document d ON d.id = b.document_id
                        WHERE b.order_id = $1 AND d.status = 'posted')",
    )
    .bind(order_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Each of the order's components' reservation becomes what its posted
/// batches have not consumed yet.
async fn reserve_rest(
    conn: &mut PgConnection,
    company_id: Uuid,
    order_id: Uuid,
    warehouse_id: Uuid,
) -> Result<()> {
    let rows: Vec<(Uuid, Uuid, Decimal)> = sqlx::query_as(
        "SELECT c.id, c.item_id, c.qty - COALESCE((
                SELECT sum(i.qty) FROM production_batch_input i
                JOIN document d ON d.id = i.document_id
                WHERE i.component_id = c.id AND d.status = 'posted'), 0)
         FROM production_order_component c WHERE c.document_id = $1 ORDER BY c.line_no",
    )
    .bind(order_id)
    .fetch_all(&mut *conn)
    .await?;
    let needs: Vec<erpcraft_stock::Need> = rows
        .iter()
        .map(|(line_id, item_id, qty)| erpcraft_stock::Need {
            line_id: *line_id,
            item_id: *item_id,
            warehouse_id,
            qty: *qty,
        })
        .collect();
    erpcraft_stock::reserve(conn, company_id, order_id, &needs).await?;
    erpcraft_stock::cap_reservations(
        conn,
        company_id,
        rows.iter()
            .map(|(_, item, _)| (*item, warehouse_id))
            .collect(),
    )
    .await?;
    Ok(())
}

/// Split `pool` by `weights`, to the cent: the last takes what rounding
/// leaves.
fn split(pool: Decimal, weights: &[Decimal], decimals: u32) -> Result<Vec<Decimal>> {
    let total: Decimal = weights.iter().sum();
    if total.is_zero() {
        return Err(Error::validation(
            "the cost split gives every output of the batch a weight of zero: give them \
             quantities, sales prices or shares",
        ));
    }
    let mut out = Vec::with_capacity(weights.len());
    let mut given = Decimal::ZERO;
    for (index, weight) in weights.iter().enumerate() {
        let value = if index + 1 == weights.len() {
            pool - given
        } else {
            let value = pool
                .checked_mul(*weight)
                .and_then(|v| v.checked_div(total))
                .map(|v| round_money(v, decimals))
                .ok_or_else(|| Error::validation("the batch's cost is too large to split"))?;
            given += value;
            value
        };
        out.push(value);
    }
    Ok(out)
}

/// Post a draft batch. Shared by `production_batch.post`,
/// `production_order.report_batch` and `production_order.complete`.
pub(crate) async fn post(ctx: &mut Ctx<'_>, doc: &mut Document) -> Result<()> {
    let company_id = doc.company_id;
    let batch: BatchRow = sqlx::query_as(
        "SELECT order_id, cost_object_id, backflush, finish FROM production_batch
         WHERE document_id = $1",
    )
    .bind(doc.id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    let mut order_doc = lock_order(&mut *ctx.conn, batch.order_id).await?;
    let order = load_order(&mut *ctx.conn, order_doc.id).await?;
    if order.routing_id.is_some() {
        return Err(Error::state(
            "this production order is tracked by operation: report it through production \
             reports",
        ));
    }
    let (cost_split, main_price, usage_mode): (Option<String>, Option<Decimal>, Option<String>) =
        sqlx::query_as(
            "SELECT cost_split, sales_price, usage_variance FROM production_order
             WHERE document_id = $1",
        )
        .bind(order_doc.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
    let cost_split = cost_split.unwrap_or_else(|| "quantity".into());
    let absorb_usage = usage_mode.as_deref() == Some("absorb");
    let components = load_components(&mut *ctx.conn, order_doc.id).await?;
    let planned_outputs = crate::outputs::load(&mut *ctx.conn, order_doc.id).await?;
    let cost_object = batch.cost_object_id.or(order.cost_object_id);
    let decimals = company::currency_decimals(&mut *ctx.conn, company_id).await?;

    let outputs: Vec<OutputRow> = sqlx::query_as(
        "SELECT id, line_no, item_id, kind, qty, lots, hu_id, provisional_unit_cost
         FROM production_batch_output WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(doc.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if outputs.is_empty() {
        return Err(Error::validation(
            "a batch reports at least one output it made",
        ));
    }

    // The output fraction: main and co-product made over planned.
    let planned: Decimal = order.qty
        + planned_outputs
            .iter()
            .filter(|o| o.kind == "co_product")
            .map(|o| o.qty)
            .sum::<Decimal>();
    let made: Decimal = outputs
        .iter()
        .filter(|o| o.kind != "by_product")
        .map(|o| o.qty)
        .sum();
    let fraction = if planned.is_zero() {
        Decimal::ZERO
    } else {
        (made / planned).round_dp(12)
    };
    let expected = |qty: Decimal| (qty * made / planned).round_dp(6);

    // Inputs: those named, without a quantity the bill's for the output,
    // then the order's other components backflushed.
    let mut inputs: Vec<InputRow> = sqlx::query_as(
        "SELECT id, line_no, item_id, component_id, qty, lots, hu_id
         FROM production_batch_input WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(doc.id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for input in &mut inputs {
        if input.qty.is_none() {
            let planned = components
                .iter()
                .find(|c| Some(c.id) == input.component_id)
                .map(|c| expected(c.qty))
                .unwrap_or_default();
            if planned.is_zero() {
                return Err(Error::line(
                    "inputs",
                    input.line_no as usize,
                    Some("qty"),
                    "the bill expects none of it for this output: give the quantity consumed",
                ));
            }
            input.qty = Some(planned);
            sqlx::query("UPDATE production_batch_input SET qty = $2 WHERE id = $1")
                .bind(input.id)
                .bind(planned)
                .execute(&mut *ctx.conn)
                .await?;
        }
    }
    if batch.backflush {
        let mut line_no = inputs.iter().map(|i| i.line_no).max().unwrap_or(0);
        for component in &components {
            if inputs.iter().any(|i| i.component_id == Some(component.id)) {
                continue;
            }
            let take = expected(component.qty);
            if take.is_zero() {
                continue;
            }
            line_no += 1;
            let row = InputRow {
                id: new_id(),
                line_no,
                item_id: component.item_id,
                component_id: Some(component.id),
                qty: Some(take),
                lots: json!([]),
                hu_id: None,
            };
            sqlx::query(
                "INSERT INTO production_batch_input (id, document_id, line_no, item_id,
                     component_id, qty, explicit)
                 VALUES ($1, $2, $3, $4, $5, $6, false)",
            )
            .bind(row.id)
            .bind(doc.id)
            .bind(row.line_no)
            .bind(row.item_id)
            .bind(row.component_id)
            .bind(take)
            .execute(&mut *ctx.conn)
            .await?;
            inputs.push(row);
        }
    }

    let posting = document::create_posting(ctx, doc, doc.doc_date, doc.memo.clone()).await?;
    let pairs = inputs
        .iter()
        .map(|i| i.item_id)
        .chain(outputs.iter().map(|o| o.item_id))
        .map(|item| (item, order.warehouse_id))
        .collect();
    erpcraft_stock::lock_levels(&mut *ctx.conn, company_id, pairs).await?;

    // The inventory accounts of everything moved, to keep absorbed cost
    // and variances off them.
    let mut input_accounts = vec![];
    for input in &inputs {
        input_accounts.push(
            erpcraft_gl::account_for(
                &mut *ctx.conn,
                company_id,
                "inventory",
                &[("item", input.item_id), ("warehouse", order.warehouse_id)],
            )
            .await?,
        );
    }
    let mut output_accounts = vec![];
    for output in &outputs {
        output_accounts.push(
            erpcraft_gl::account_for(
                &mut *ctx.conn,
                company_id,
                "inventory",
                &[("item", output.item_id), ("warehouse", order.warehouse_id)],
            )
            .await?,
        );
    }
    let stock_accounts: Vec<Uuid> = input_accounts
        .iter()
        .chain(&output_accounts)
        .copied()
        .collect();
    let product_scopes = erpcraft_stock::locations(&mut *ctx.conn, [order.warehouse_id])
        .await?
        .scopes(order.warehouse_id, Some(order.item_id));
    let mut gl: Vec<GlLine> = vec![];

    // Inputs out of stock.
    let mut material = Decimal::ZERO;
    let mut usage_total = Decimal::ZERO;
    if !inputs.is_empty() {
        let mut issues = vec![];
        for input in &inputs {
            let qty = input.qty.unwrap_or_default();
            let named: Vec<LineLot> =
                serde_json::from_value(input.lots.clone()).unwrap_or_default();
            let named = erpcraft_stock::hu::default_lots(
                &mut *ctx.conn,
                input.hu_id,
                input.item_id,
                qty,
                &named,
            )
            .await?;
            let lots = lots::resolve(
                &mut *ctx.conn,
                company_id,
                input.item_id,
                -qty,
                &named,
                lots::At {
                    collection: "inputs",
                    line_no: input.line_no as usize,
                },
            )
            .await?;
            issues.push(StockLine {
                item_id: input.item_id,
                warehouse_id: order.warehouse_id,
                qty: -qty,
                cost: None,
                source_line_id: Some(input.id),
                lots,
                hu_id: input.hu_id,
                cost_object_id: cost_object,
            });
        }
        let consumed = erpcraft_stock::post(ctx, &posting, &issues, "production").await?;
        let scopes = erpcraft_stock::line_scopes(&mut *ctx.conn, &consumed).await?;
        for ((entry, input), account) in consumed.iter().zip(&inputs).zip(&input_accounts) {
            let qty = input.qty.unwrap_or_default();
            let value = -entry.value;
            material += value;
            let expected_qty = components
                .iter()
                .find(|c| Some(c.id) == input.component_id)
                .map(|c| expected(c.qty))
                .unwrap_or_default();
            let usage = if qty.is_zero() {
                Decimal::ZERO
            } else {
                round_money(value * (qty - expected_qty) / qty, decimals)
            };
            usage_total += usage;
            sqlx::query(
                "UPDATE production_batch_input SET expected_qty = $2, value = $3,
                     usage_variance = $4
                 WHERE id = $1",
            )
            .bind(input.id)
            .bind(expected_qty)
            .bind(value)
            .bind(usage)
            .execute(&mut *ctx.conn)
            .await?;
            let about = scopes.get(&input.id).cloned().unwrap_or_default();
            gl.push(money_line(*account, -value, Some(input.id)).about(&about));
            if !usage.is_zero() && !absorb_usage {
                let account = account_or(
                    &mut *ctx.conn,
                    company_id,
                    "material_usage_variance",
                    "production_variance",
                    &[("item", order.item_id)],
                )
                .await?;
                if stock_accounts.contains(&account)
                    || carries_stock(&mut *ctx.conn, company_id, account, Uuid::nil(), &[]).await?
                {
                    return Err(Error::validation(
                        "the account for material_usage_variance carries stock (an inventory \
                         account): a variance is not stock; change the account rule",
                    ));
                }
                gl.push(money_line(account, usage, Some(input.id)).about(&product_scopes));
            }
        }
    }

    // The order's activities and standard routing hours, in proportion.
    let mut absorbed = Decimal::ZERO;
    let mut absorbed_lines: Vec<(Uuid, Uuid, Decimal, Uuid)> = vec![];
    for activity in load_activities(&mut *ctx.conn, order_doc.id).await? {
        let amount = round_money(activity.qty * activity.rate * fraction, decimals);
        if !amount.is_zero() {
            absorbed_lines.push((activity.activity_id, activity.id, amount, activity.id));
        }
    }
    for operation in crate::routing::operations(&mut *ctx.conn, order_doc.id).await? {
        let amount = operation
            .hours
            .checked_mul(operation.rate)
            .and_then(|v| v.checked_mul(fraction))
            .map(|v| round_money(v, decimals))
            .ok_or_else(|| Error::validation("the routing's hours are too large to cost"))?;
        if !amount.is_zero() {
            absorbed_lines.push((operation.activity_id, operation.id, amount, operation.id));
        }
    }
    for (activity, _, amount, source) in &absorbed_lines {
        let account = erpcraft_gl::account_for(
            &mut *ctx.conn,
            company_id,
            "absorbed_cost",
            &[("cost_activity", *activity)],
        )
        .await?;
        if stock_accounts.contains(&account)
            || carries_stock(&mut *ctx.conn, company_id, account, Uuid::nil(), &[]).await?
        {
            return Err(Error::validation(
                "the account for absorbed_cost carries stock (an inventory account): absorbed \
                 cost must be credited to an expense or absorption account; change the \
                 absorbed_cost account rule",
            ));
        }
        absorbed += amount;
        gl.push(money_line(account, -*amount, Some(*source)).about(&product_scopes));
    }

    // The cost the outputs share.
    let mut pool = material + absorbed;
    if !absorb_usage {
        pool -= usage_total;
    }
    let mut values: Vec<Option<Decimal>> = vec![None; outputs.len()];
    let mut provisional = Decimal::ZERO;
    for (index, output) in outputs.iter().enumerate() {
        if let Some(cost) = output.provisional_unit_cost {
            let value = round_money(output.qty * cost, decimals);
            provisional += value;
            values[index] = Some(value);
        } else if output.kind == "by_product" {
            let credit = planned_outputs
                .iter()
                .find(|o| o.item_id == output.item_id)
                .and_then(|o| o.credit_value)
                .unwrap_or_default();
            let value = round_money(output.qty * credit, decimals);
            pool -= value;
            values[index] = Some(value);
        }
    }
    if pool < Decimal::ZERO {
        return Err(Error::validation(format!(
            "the by-products' credit value is more than the batch's cost, by {}: lower their \
             credit value",
            -pool
        )));
    }
    let sharers: Vec<usize> = (0..outputs.len())
        .filter(|i| values[*i].is_none())
        .collect();
    if sharers.is_empty() {
        if !pool.is_zero() {
            return Err(Error::validation(
                "the batch's cost has no output to go to: an output without a provisional unit \
                 cost takes it",
            ));
        }
    } else {
        let mut weights = vec![];
        let co_shares: Decimal = planned_outputs
            .iter()
            .filter(|o| o.kind == "co_product")
            .filter_map(|o| o.cost_share)
            .sum();
        for index in &sharers {
            let output = &outputs[*index];
            let planned = planned_outputs.iter().find(|o| o.item_id == output.item_id);
            let weight = match cost_split.as_str() {
                "sales_value" => {
                    let price = if output.kind == "main" {
                        main_price
                    } else {
                        planned.and_then(|o| o.sales_price)
                    };
                    let Some(price) = price else {
                        let code: String =
                            sqlx::query_scalar("SELECT code FROM item WHERE id = $1")
                                .bind(output.item_id)
                                .fetch_one(&mut *ctx.conn)
                                .await?;
                        return Err(Error::validation(format!(
                            "the bill splits its cost by sales value but gives no sales price \
                             for {code}"
                        )));
                    };
                    output.qty * price
                }
                "fixed_share" => {
                    if output.kind == "main" {
                        Decimal::ONE_HUNDRED - co_shares
                    } else {
                        planned.and_then(|o| o.cost_share).unwrap_or_default()
                    }
                }
                _ => output.qty,
            };
            weights.push(weight);
        }
        let shares = if pool.is_zero() {
            vec![Decimal::ZERO; sharers.len()]
        } else {
            split(pool, &weights, decimals)?
        };
        for (index, value) in sharers.iter().zip(shares) {
            values[*index] = Some(value);
        }
    }

    // Outputs into stock.
    let mut receipts = vec![];
    for output in &outputs {
        let named: Vec<LineLot> = serde_json::from_value(output.lots.clone()).unwrap_or_default();
        let lots = lots::resolve(
            &mut *ctx.conn,
            company_id,
            output.item_id,
            output.qty,
            &named,
            lots::At {
                collection: "outputs",
                line_no: output.line_no as usize,
            },
        )
        .await?;
        receipts.push(StockLine {
            item_id: output.item_id,
            warehouse_id: order.warehouse_id,
            qty: output.qty,
            cost: Some(Cost::Total(values[receipts.len()].unwrap_or_default())),
            source_line_id: Some(output.id),
            lots,
            hu_id: output.hu_id,
            cost_object_id: cost_object,
        });
    }
    let made_entries = erpcraft_stock::post(ctx, &posting, &receipts, "production").await?;
    let provisional_account = if provisional.is_zero() {
        None
    } else {
        let account =
            erpcraft_gl::account_for(&mut *ctx.conn, company_id, PROVISIONAL_COST, &[]).await?;
        if stock_accounts.contains(&account)
            || carries_stock(&mut *ctx.conn, company_id, account, Uuid::nil(), &[]).await?
        {
            return Err(Error::validation(
                "the account for provisional_cost carries stock (an inventory account): change \
                 the provisional_cost account rule",
            ));
        }
        Some(account)
    };
    for ((entry, output), account) in made_entries.iter().zip(&outputs).zip(&output_accounts) {
        let scopes = erpcraft_stock::locations(&mut *ctx.conn, [order.warehouse_id])
            .await?
            .scopes(order.warehouse_id, Some(output.item_id));
        gl.push(money_line(*account, entry.value, Some(output.id)).about(&scopes));
        if !entry.variance.is_zero() {
            let variance = erpcraft_gl::account_for(
                &mut *ctx.conn,
                company_id,
                "stock_variance",
                &[("item", output.item_id), ("warehouse", order.warehouse_id)],
            )
            .await?;
            gl.push(money_line(variance, entry.variance, Some(output.id)).about(&scopes));
        }
        if !entry.std_variance.is_zero() {
            let variance = erpcraft_gl::account_for(
                &mut *ctx.conn,
                company_id,
                "production_variance",
                &[("item", output.item_id)],
            )
            .await?;
            gl.push(money_line(variance, entry.std_variance, Some(output.id)).about(&scopes));
        }
        if output.provisional_unit_cost.is_some()
            && let Some(provisional_account) = provisional_account
        {
            gl.push(money_line(provisional_account, -entry.cost(), Some(output.id)).about(&scopes));
        }
        sqlx::query("UPDATE production_batch_output SET value = $2 WHERE id = $1")
            .bind(output.id)
            .bind(entry.cost())
            .execute(&mut *ctx.conn)
            .await?;
    }
    gl.retain(|l| !(l.debit.is_zero() && l.credit.is_zero()));
    if let Some(value) = cost_object {
        for line in &mut gl {
            line.dimensions = erpcraft_gl::Dimensions::Stated(vec![value]);
        }
    }
    if !gl.is_empty() {
        erpcraft_gl::post(ctx, &posting, &gl).await?;
    }

    sqlx::query(
        "UPDATE production_batch SET output_fraction = $2, material_cost = $3,
             absorbed_cost = $4, usage_variance = $5, provisional_value = $6
         WHERE document_id = $1",
    )
    .bind(doc.id)
    .bind(fraction)
    .bind(material)
    .bind(absorbed)
    .bind(usage_total)
    .bind(provisional)
    .execute(&mut *ctx.conn)
    .await?;
    document::transition(ctx, doc, "posted").await?;

    if batch.finish {
        erpcraft_stock::release(&mut *ctx.conn, order_doc.id).await?;
        erpcraft_stock::cap_reservations(
            &mut *ctx.conn,
            company_id,
            inputs
                .iter()
                .map(|i| (i.item_id, order.warehouse_id))
                .collect(),
        )
        .await?;
        ctx.touch(PRODUCTION_ORDER, order_doc.id);
        document::transition(ctx, &mut order_doc, "completed").await?;
    } else {
        reserve_rest(&mut *ctx.conn, company_id, order_doc.id, order.warehouse_id).await?;
        ctx.touch(PRODUCTION_ORDER, order_doc.id);
    }
    Ok(())
}

/// Reverse a posted batch's posting and mark it reversed.
async fn reverse_one(
    ctx: &mut Ctx<'_>,
    doc: &mut Document,
    posting_date: Option<NaiveDate>,
    memo: Option<String>,
) -> Result<()> {
    let postings = document::postings_for(&mut *ctx.conn, doc.id).await?;
    if let Some(original) = postings.iter().find(|p| p.reverses_id.is_none()) {
        refuse_if_settled(
            &mut *ctx.conn,
            original.id,
            posting_date.unwrap_or(original.posting_date),
        )
        .await?;
        let memo = memo.or_else(|| doc.number.as_ref().map(|n| format!("Reversal of {n}")));
        document::reverse_posting(ctx, original.id, posting_date, memo).await?;
    }
    document::transition(ctx, doc, "reversed").await
}

/// A batch whose stock carries a cost object is part of that cost
/// object's settlement once one covers its date (or the reversal's):
/// reversing it would change the output or cost the settlement was posted
/// on, so it is refused until the settlement is reversed. Asked before
/// the ledgers, so this is what the person reads rather than the stock
/// ledger's refusal of revalued stock. The settlements are the costing
/// module's; without it installed there are none.
async fn refuse_if_settled(
    conn: &mut PgConnection,
    posting_id: Uuid,
    reversal_date: NaiveDate,
) -> Result<()> {
    let installed: bool = sqlx::query_scalar("SELECT to_regclass('cost_settlement') IS NOT NULL")
        .fetch_one(&mut *conn)
        .await?;
    if !installed {
        return Ok(());
    }
    let settled: Option<Option<String>> = sqlx::query_scalar(
        "SELECT d.number
         FROM stock_entry e
         JOIN cost_settlement s ON s.cost_object_id = e.cost_object_id
                               AND s.company_id = e.company_id
         JOIN document d ON d.id = s.document_id AND d.status = 'posted'
         WHERE e.posting_id = $1 AND e.cost_object_id IS NOT NULL
           AND (e.posting_date BETWEEN s.period_from AND s.period_to
                OR $2::date BETWEEN s.period_from AND s.period_to)
         LIMIT 1",
    )
    .bind(posting_id)
    .bind(reversal_date)
    .fetch_optional(&mut *conn)
    .await?;
    match settled {
        Some(number) => Err(Error::conflict(format!(
            "the batch's stock is part of a posted cost settlement ({}): reverse the cost \
             settlement first",
            number.unwrap_or_default()
        ))),
        None => Ok(()),
    }
}

/// Reverse every posted batch of a completed order, latest first. Each is
/// reversed as the order's reversal is allowed: the caller has the right
/// to reverse the order.
pub(crate) async fn reverse_all(
    ctx: &mut Ctx<'_>,
    order_id: Uuid,
    posting_date: Option<NaiveDate>,
) -> Result<()> {
    let batches: Vec<Document> = sqlx::query_as(
        "SELECT d.* FROM document d JOIN production_batch b ON b.document_id = d.id
         WHERE b.order_id = $1 AND d.status = 'posted'
         ORDER BY d.doc_date DESC, d.created_at DESC FOR UPDATE OF d",
    )
    .bind(order_id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for mut doc in batches {
        ctx.touch(PRODUCTION_BATCH, doc.id);
        reverse_one(ctx, &mut doc, posting_date, None).await?;
    }
    Ok(())
}

// --------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PostInput {
    /// Production batch id.
    id: Uuid,
}

macro_rules! post_description {
    () => {
        "the actual quantity of each input leaves stock at its average \
     cost: those named and, with backflush (the default), the order's other components in \
     proportion to the batch's output fraction (main and co-product quantity made over what the \
     order plans of them). The order's activities and standard routing hours are absorbed in the \
     same proportion. What each input consumed beyond or short of the bill for that output, at \
     what it left stock for, is its usage variance: posted to the account for \
     material_usage_variance (else production_variance), or left in the outputs' cost when the \
     bill says absorb. Each output is received: a by-product at its credit value (zero when \
     none); an output with a provisional_unit_cost at that cost, credited to the account for \
     provisional_cost, to be settled later; the main product and co-products share the rest by \
     the bill's cost split (quantity, sales_value or fixed_share). An order with no components \
     is legal: its output comes in at zero, at its absorbed cost or at a provisional cost. \
     Every movement and ledger line carries the batch's cost object (else the order's). Lots \
     consumed are traced to every lot the batch made. Inputs taken from a handling unit name \
     it (lots left out are taken from what it holds); outputs may go into one. Held and \
     unusable lots are refused as on any issue. With finish the order is completed and its \
     reservations released; otherwise each component's reservation becomes what is still to \
     consume."
    };
}

pub(crate) struct Post;

#[async_trait]
impl Command for Post {
    type Input = PostInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_batch.post",
            concat!(
                "Post a draft production batch of a released production order not tracked by \
                 operation: ",
                post_description!(),
                " Posting a batch that is posted returns it unchanged."
            ),
        )
        .from_states(&["draft"])
        .permission("production_batch:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_BATCH, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} production batch cannot be posted",
                doc.status
            )));
        }
        post(ctx, &mut doc).await?;
        document::view(ctx, doc).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportInput {
    /// Production order id: a released order not tracked by operation.
    order_id: Uuid,
    /// The batch's date, its accounting date. Defaults to today.
    #[serde(default)]
    date: Option<NaiveDate>,
    /// Memo of the batch.
    #[serde(default)]
    memo: Option<String>,
    /// The cost object the batch's movements and ledger lines are for; the
    /// order's when left out.
    #[serde(default)]
    cost_object_id: Option<Uuid>,
    /// Consume the order's components not named in `inputs` in proportion
    /// to what the batch made. Default true.
    #[serde(default)]
    backflush: Option<bool>,
    /// Complete the order with this batch.
    #[serde(default)]
    finish: bool,
    /// What the batch consumed: actual quantities, lots and handling units.
    #[serde(default)]
    inputs: Vec<InputLine>,
    /// What the batch made: the product, co-products and by-products, with
    /// actual quantities, lots, handling units and any provisional cost.
    outputs: Vec<OutputLine>,
}

pub(crate) struct ReportBatch;

#[async_trait]
impl Command for ReportBatch {
    type Input = ReportInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "production_order.report_batch",
            concat!(
                "Report one batch of a released production order not tracked by operation: \
                 what it really consumed and made. Creates a production_batch document and \
                 posts it: ",
                post_description!(),
                " An order may take several batches; the last says finish. Send an idempotency \
                 key to make a retry safe."
            ),
        )
        .permission("production_order:report_batch")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReportInput) -> Result<DocumentView> {
        let order = document::lock(ctx, PRODUCTION_ORDER, input.order_id, "report_batch").await?;
        let date = input
            .date
            .unwrap_or_else(|| chrono::Utc::now().date_naive());
        let body = json!({
            "order_id": input.order_id,
            "cost_object_id": input.cost_object_id,
            "backflush": input.backflush,
            "finish": input.finish,
            "inputs": input.inputs,
            "outputs": input.outputs,
        });
        create_and_post(ctx, order.company_id, date, input.memo, body).await
    }
}

/// Create a batch and post it.
pub(crate) async fn create_and_post(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    date: NaiveDate,
    memo: Option<String>,
    body: Value,
) -> Result<DocumentView> {
    let view = document::create(
        ctx,
        NewDocument {
            doc_type: PRODUCTION_BATCH.into(),
            company_id,
            doc_date: date,
            memo,
            body,
        },
    )
    .await?;
    let mut doc = document::lock(ctx, PRODUCTION_BATCH, view.header.id, "post").await?;
    post(ctx, &mut doc).await?;
    document::view(ctx, doc).await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReverseInput {
    /// Production batch id.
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
            "production_batch.reverse",
            "Reverse a posted production batch while its order is released: a second posting \
             puts its inputs back and takes its outputs out of stock, in both ledgers. Refused \
             if an output has since left the warehouse. Each component's reservation becomes \
             what is still to consume. A completed order's batches are reversed with \
             production_order.reverse.",
        )
        .from_states(&["posted"])
        .destructive()
        .permission("production_batch:reverse")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, PRODUCTION_BATCH, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} production batch cannot be reversed",
                doc.status
            )));
        }
        let order_id: Uuid =
            sqlx::query_scalar("SELECT order_id FROM production_batch WHERE document_id = $1")
                .bind(doc.id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let order_doc = lock_order(&mut *ctx.conn, order_id).await?;
        let order = load_order(&mut *ctx.conn, order_id).await?;
        reverse_one(ctx, &mut doc, input.posting_date, input.memo).await?;
        reserve_rest(
            &mut *ctx.conn,
            doc.company_id,
            order_doc.id,
            order.warehouse_id,
        )
        .await?;
        ctx.touch(PRODUCTION_ORDER, order_doc.id);
        document::view(ctx, doc).await
    }
}

// ------------------------------------------------------------------ query

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputsInput {
    /// The company.
    company_id: Uuid,
    /// First batch date, inclusive.
    from: NaiveDate,
    /// Last batch date, inclusive.
    to: NaiveDate,
    /// Only output received for this cost object.
    #[serde(default)]
    cost_object_id: Option<Uuid>,
    /// Only this item.
    #[serde(default)]
    item_id: Option<Uuid>,
    /// Only output received at a provisional cost.
    #[serde(default)]
    provisional_only: bool,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct OutputRowOut {
    batch_id: Uuid,
    number: Option<String>,
    date: NaiveDate,
    order_id: Uuid,
    item_id: Uuid,
    item_code: String,
    /// main, co_product or by_product.
    kind: String,
    qty: Decimal,
    /// What it was received at.
    value: Option<Decimal>,
    provisional_unit_cost: Option<Decimal>,
    cost_object_id: Option<Uuid>,
    warehouse_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct OutputsOut {
    rows: Vec<OutputRowOut>,
}

pub(crate) struct Outputs;

#[async_trait]
impl Command for Outputs {
    type Input = OutputsInput;
    type Output = OutputsOut;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "production_batch.outputs",
            "The output posted production batches of a company received in a period (by the \
             batch's date): item, kind (main, co_product, by_product), quantity, the value it \
             was received at, its provisional unit cost if it was received at one, its cost \
             object (the batch's, else the order's) and warehouse. Filter by cost object, item, \
             or provisional receipts only: what a cost-pool settlement settles. Reversed \
             batches are left out. At most 10000 rows.",
        )
        .permission("production_order:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: OutputsInput) -> Result<OutputsOut> {
        ctx.require("production_order:read", input.company_id)?;
        if input.to < input.from {
            return Err(Error::field("to", "the last day is on or after the first"));
        }
        let rows = sqlx::query_as(
            "SELECT d.id AS batch_id, d.number, d.doc_date AS date, b.order_id, o.item_id,
                    i.code AS item_code, o.kind, trim_scale(o.qty) AS qty, o.value,
                    trim_scale(o.provisional_unit_cost) AS provisional_unit_cost,
                    COALESCE(b.cost_object_id, po.cost_object_id) AS cost_object_id,
                    po.warehouse_id
             FROM production_batch_output o
             JOIN production_batch b ON b.document_id = o.document_id
             JOIN document d ON d.id = o.document_id
             JOIN production_order po ON po.document_id = b.order_id
             JOIN item i ON i.id = o.item_id
             WHERE d.company_id = $1 AND d.status = 'posted'
               AND d.doc_date BETWEEN $2 AND $3
               AND ($4::uuid IS NULL OR COALESCE(b.cost_object_id, po.cost_object_id) = $4)
               AND ($5::uuid IS NULL OR o.item_id = $5)
               AND (NOT $6 OR o.provisional_unit_cost IS NOT NULL)
             ORDER BY d.doc_date, d.number, o.line_no
             LIMIT 10000",
        )
        .bind(input.company_id)
        .bind(input.from)
        .bind(input.to)
        .bind(input.cost_object_id)
        .bind(input.item_id)
        .bind(input.provisional_only)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(OutputsOut { rows })
    }
}
