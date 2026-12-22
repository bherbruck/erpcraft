//! Secondary outputs of a bill (manufacturing migration 14): co-products,
//! which share the run's cost with the product by the bill's cost-split
//! basis, and by-products, received at zero or at a fixed credit value
//! that is taken off the cost the others share. Releasing an order copies
//! them onto it, scaled to its quantity, beside the bill's basis.

use erpcraft_kernel::document::Document;
use erpcraft_kernel::{
    Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, PgConnection, Registry, Result, new_id,
};
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::check_qty_field;

pub(crate) fn entities() -> Vec<EntityMeta> {
    vec![
        EntityMeta::new("bom_output", "Bill of materials output")
            .field(
                FieldMeta::new("bom_id", "Bill of materials", FieldType::link("bom"))
                    .required()
                    .immutable(),
            )
            .field(FieldMeta::new("item_id", "Output", FieldType::link("item")).required())
            .field(
                FieldMeta::new(
                    "kind",
                    "Kind",
                    FieldType::options(&["co_product", "by_product"]),
                )
                .help(
                    "A co-product shares the run's cost with the product by the bill's cost \
                     split; a by-product is received at zero or at its credit value, which is \
                     taken off the cost the others share.",
                ),
            )
            .field(
                FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                    .quantity()
                    .unit_in("uom")
                    .required()
                    .help("How much of it one run of the bill makes."),
            )
            .field(FieldMeta::new("uom", "Unit", FieldType::Text).help(
                "A unit of the output (item_uom) the quantity is in; its stock unit when left out.",
            ))
            .field(
                FieldMeta::new("factor", "Stock units in one", FieldType::Decimal)
                    .quantity()
                    .readonly(),
            )
            .field(
                FieldMeta::new("cost_share", "Cost share (%)", FieldType::Decimal)
                    .percent(4)
                    .help(
                        "For a co-product of a bill split by fixed share: its percent of the \
                         run's cost. The product takes what the co-products leave.",
                    ),
            )
            .field(
                FieldMeta::new("sales_price", "Sales price", FieldType::Decimal)
                    .unit_price()
                    .help(
                        "For a co-product of a bill split by sales value: its price per stock \
                         unit.",
                    ),
            )
            .field(
                FieldMeta::new("credit_value", "Credit value", FieldType::Decimal)
                    .unit_price()
                    .help(
                        "For a by-product: what a stock unit of it is received at, taken off \
                         the cost the other outputs share. Zero when left out.",
                    ),
            )
            .field(FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly())
            .order_by(&["bom_id", "created_at", "id"])
            .display(&["item_id"])
            .child_of("bom", "bom_id")
            .validator(validate_output),
    ]
}

fn validate_output(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    check_qty_field(data, "qty", "the quantity")
}

/// Add the fields that say how a run's cost is split to the `bom`
/// entity.
pub(crate) fn extend_bom(all: &mut [EntityMeta]) {
    let Some(bom) = all.iter_mut().find(|e| e.name == "bom") else {
        return;
    };
    bom.fields.extend([
        FieldMeta::new(
            "cost_split",
            "Cost split",
            FieldType::options(&["quantity", "sales_value", "fixed_share"]),
        )
        .help(
            "How a run's cost is split between the product and its co-products: by physical \
             quantity (the default), by relative sales value (quantity times sales price), or \
             by each co-product's fixed share, the product taking the rest.",
        ),
        FieldMeta::new("sales_price", "Product sales price", FieldType::Decimal)
            .unit_price()
            .help("The product's price per stock unit, for the sales value split."),
        FieldMeta::new(
            "usage_variance",
            "Usage variance",
            FieldType::options(&["expense", "absorb"]),
        )
        .help(
            "What a batch consumes beyond or short of the bill for what it made: expense (the \
             default) posts its value to the account for material_usage_variance (else \
             production_variance); absorb leaves it in the outputs' cost.",
        ),
    ]);
}

/// A bill's output line: item, its code, kind, per run in stock units,
/// share, price, credit value.
type BomOutputRow = (
    Uuid,
    String,
    String,
    Decimal,
    Option<Decimal>,
    Option<Decimal>,
    Option<Decimal>,
);

/// A secondary output of a released order.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub(crate) struct OrderOutput {
    pub id: Uuid,
    pub line_no: i32,
    pub item_id: Uuid,
    pub kind: String,
    pub qty: Decimal,
    pub cost_share: Option<Decimal>,
    pub sales_price: Option<Decimal>,
    pub credit_value: Option<Decimal>,
}

pub(crate) async fn load(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<OrderOutput>> {
    Ok(sqlx::query_as(
        "SELECT id, line_no, item_id, kind, trim_scale(qty) AS qty, cost_share, sales_price,
                credit_value
         FROM production_order_output WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// Copy the bill's secondary outputs and its cost split onto an order
/// being released: per run, in stock units, scaled as `scaled` scales a
/// quantity per run to the order.
pub(crate) async fn release(
    ctx: &mut Ctx<'_>,
    doc: &Document,
    bom_id: Uuid,
    scaled: impl Fn(Decimal) -> Result<Decimal>,
) -> Result<()> {
    sqlx::query(
        "UPDATE production_order o SET cost_split = b.cost_split, sales_price = b.sales_price,
             usage_variance = b.usage_variance
         FROM bom b WHERE b.id = $2 AND o.document_id = $1",
    )
    .bind(doc.id)
    .bind(bom_id)
    .execute(&mut *ctx.conn)
    .await?;
    let lines: Vec<BomOutputRow> = sqlx::query_as(
        "SELECT o.item_id, i.code, o.kind, o.qty * o.factor, o.cost_share, o.sales_price,
                    o.credit_value
             FROM bom_output o JOIN item i ON i.id = o.item_id
             WHERE o.bom_id = $1 ORDER BY o.created_at, o.id",
    )
    .bind(bom_id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for (index, (item_id, code, kind, per_run, share, price, credit)) in lines.iter().enumerate() {
        let qty = scaled(*per_run)?.round_dp(6);
        if qty.is_zero() {
            return Err(Error::validation(format!(
                "the order makes too little of output {code} to keep: change the quantity to make"
            )));
        }
        sqlx::query(
            "INSERT INTO production_order_output (id, document_id, line_no, item_id, kind, qty,
                 cost_share, sales_price, credit_value)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(new_id())
        .bind(doc.id)
        .bind(index as i32 + 1)
        .bind(item_id)
        .bind(kind)
        .bind(qty)
        .bind(share)
        .bind(price)
        .bind(credit)
        .execute(&mut *ctx.conn)
        .await?;
    }
    Ok(())
}
