//! Inventory module. Uses only the public module API of the kernel, the
//! stock ledger and the general ledger, as a module outside this
//! repository would.
//!
//! A stock adjustment is the first document that writes to two ledgers in
//! one posting: quantities and their value to the stock ledger, and the
//! same value to the general ledger. Both succeed or neither does.

use std::sync::Arc;

use chrono::NaiveDate;
use erpcraft_gl::GlLine;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, DynCommand, Error, FieldMeta,
    FieldType, JsonSchema, Migration, Module, PgConnection, Result, StateMeta, Tone, async_trait,
    command, company, round_money, schemars,
};
use erpcraft_stock::{Cost, LineLot, LotQty, StockLine, lots};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const STOCK_ADJUSTMENT: &str = "stock_adjustment";
const STOCK_TRANSFER: &str = "stock_transfer";

mod consumption;
mod count;
mod hu;
mod transit;

pub use consumption::CONSUMPTION_ACCOUNT;

pub use transit::{InTransit, in_transit};

pub struct InventoryModule;

impl Module for InventoryModule {
    fn catalogues(&self) -> Vec<(&'static str, &'static str)> {
        erpcraft_kernel::catalogues!()
    }

    fn name(&self) -> &'static str {
        "inventory"
    }

    fn depends_on(&self) -> Vec<&'static str> {
        vec!["gl", "stock"]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "inventory",
                sql: include_str!("../migrations/0001_inventory.sql"),
            },
            Migration {
                version: 2,
                name: "transfer",
                sql: include_str!("../migrations/0002_transfer.sql"),
            },
            Migration {
                version: 3,
                name: "inventory_account_rule",
                sql: include_str!("../migrations/0003_inventory_account_rule.sql"),
            },
            Migration {
                version: 4,
                name: "transit",
                sql: include_str!("../migrations/0004_transit.sql"),
            },
            Migration {
                version: 5,
                name: "close_short",
                sql: include_str!("../migrations/0005_close_short.sql"),
            },
            Migration {
                version: 6,
                name: "count",
                sql: include_str!("../migrations/0006_count.sql"),
            },
            Migration {
                version: 7,
                name: "units",
                sql: include_str!("../migrations/0007_units.sql"),
            },
            Migration {
                version: 8,
                name: "cost_objects",
                sql: include_str!("../migrations/0008_cost_objects.sql"),
            },
            Migration {
                version: 9,
                name: "handling_units",
                sql: include_str!("../migrations/0009_handling_units.sql"),
            },
            Migration {
                version: 10,
                name: "consumption",
                sql: include_str!("../migrations/0010_consumption.sql"),
            },
        ]
    }

    fn entities(&self) -> Vec<erpcraft_kernel::EntityMeta> {
        vec![count::cycle_rule_entity()]
    }

    fn doc_types(&self) -> Vec<Arc<dyn DocumentHandler>> {
        vec![
            Arc::new(StockAdjustment),
            Arc::new(StockTransfer),
            Arc::new(transit::TransferReceipt),
            Arc::new(count::StockCount),
            Arc::new(hu::HuMovement),
            Arc::new(consumption::StockConsumption),
        ]
    }

    fn policies(&self) -> Vec<erpcraft_kernel::PolicyPoint> {
        vec![
            transit::between_sites(),
            transit::close_short_point(),
            count::tolerance_point(),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(PostAdjustment),
            command(Reverse {
                doc_type: STOCK_ADJUSTMENT,
                label: "stock adjustment",
                name: "stock_adjustment.reverse",
                permission: "stock_adjustment:reverse",
                description: "Cancel a posted stock adjustment by a second posting that takes back exactly \
                              what the first recorded, in both ledgers. Refused if stock it added has since \
                              been used.",
            }),
            command(PostTransfer),
            command(transit::ReverseTransfer),
            command(transit::CloseShort),
            command(transit::Receive),
            command(transit::PostReceipt),
            command(transit::ReverseReceipt),
            command(transit::InTransitReport),
            command(count::Start),
            command(count::Review),
            command(count::Post),
            command(count::Cancel),
            command(count::Propose),
            command(hu::Pack),
            command(hu::Unpack),
            command(hu::Move),
            command(consumption::PostConsumption),
            command(Reverse {
                doc_type: consumption::STOCK_CONSUMPTION,
                label: "stock consumption",
                name: "stock_consumption.reverse",
                permission: "stock_consumption:reverse",
                description: "Cancel a posted stock consumption by a second posting that takes back \
                              exactly what the first recorded, in both ledgers: the goods return \
                              to stock at the value they left at.",
            }),
        ]
    }
}

// ------------------------------------------------------------ document type

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    offset_account_id: Option<Uuid>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    /// The id of the stored line this one is, when it was read before.
    id: Option<Uuid>,
    item_id: Uuid,
    warehouse_id: Uuid,
    /// In the line's unit.
    qty: Decimal,
    /// Per the line's unit.
    unit_cost: Option<Decimal>,
    /// A unit of the item (`item_uom`); the stock unit when omitted.
    uom: Option<String>,
    #[serde(default)]
    lots: Vec<LineLot>,
    /// The cost object the stock is issued to or received from.
    cost_object_id: Option<Uuid>,
    /// The handling unit the goods come out of or go into.
    hu_id: Option<Uuid>,
}

#[derive(Debug, sqlx::FromRow)]
struct Line {
    id: Uuid,
    line_no: i32,
    item_id: Uuid,
    warehouse_id: Uuid,
    /// In stock units.
    qty: Decimal,
    unit_cost: Option<Decimal>,
    uom: Option<String>,
    factor: Decimal,
    cost_object_id: Option<Uuid>,
}

impl Line {
    /// The line as its document shows it: the quantity in its own unit.
    fn shown(&self) -> Value {
        json!({
            "id": self.id,
            "line_no": self.line_no,
            "item_id": self.item_id,
            "warehouse_id": self.warehouse_id,
            "qty": erpcraft_stock::units::from_stock(self.qty, self.factor),
            "unit_cost": self.unit_cost,
            "uom": self.uom,
            "factor": self.factor,
            "cost_object_id": self.cost_object_id,
        })
    }
}

#[derive(Debug, Default, sqlx::FromRow)]
struct Header {
    offset_account_id: Option<Uuid>,
}

async fn load_header(conn: &mut PgConnection, document_id: Uuid) -> Result<Header> {
    let header =
        sqlx::query_as("SELECT offset_account_id FROM stock_adjustment WHERE document_id = $1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(header.unwrap_or_default())
}

async fn load_lines(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Line>> {
    let lines = sqlx::query_as(
        "SELECT id, line_no, item_id, warehouse_id, qty, unit_cost, uom, factor, cost_object_id
         FROM stock_adjustment_line WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(lines)
}

struct StockAdjustment;

#[async_trait]
impl DocumentHandler for StockAdjustment {
    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: STOCK_ADJUSTMENT.into(),
            module: String::new(),
            label: "Stock adjustment".into(),
            number_prefix: "SA".into(),
            fields: vec![FieldMeta::new(
                "offset_account_id",
                "Offset account",
                FieldType::link("account"),
            )],
            collections: vec![CollectionMeta {
                name: "lines".into(),
                label: "Lines".into(),
                fields: vec![
                    FieldMeta::line_id(),
                    FieldMeta::line_no(),
                    FieldMeta::new("item_id", "Item", FieldType::link("item")).required(),
                    FieldMeta::new("warehouse_id", "Warehouse", FieldType::link("warehouse"))
                        .required(),
                    FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                        .quantity()
                        .unit_in("uom")
                        .required(),
                    FieldMeta::new("unit_cost", "Unit cost", FieldType::Decimal).unit_price(),
                    uom_field(),
                    factor_field(),
                    lots::field(),
                    erpcraft_gl::cost_object_field(),
                    erpcraft_stock::hu::field(),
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
                FieldMeta::new("total_value", "Value", FieldType::Decimal)
                    .money()
                    .readonly()
                    .help("Known once posted: the value added to stock less the value removed."),
            ],
            ..DocTypeMeta::default()
        }
    }

    /// A draft may lack its offset account; it is required when it is posted.
    /// Whether there is enough stock is also decided then, by the ledger.
    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "stock adjustment body")?;
        for (index, line) in body.lines.iter().enumerate() {
            let n = index + 1;
            let fail = |field: &str, msg: &str| Error::line("lines", n, Some(field), msg);
            if line.qty.is_zero() {
                return Err(fail("qty", "the quantity cannot be zero"));
            }
            lots::check("lines", n, &line.lots)?;
            match (line.qty.is_sign_positive(), line.unit_cost) {
                (true, None) => return Err(fail("unit_cost", "stock added needs a unit cost")),
                (true, Some(cost)) if cost.is_sign_negative() => {
                    return Err(fail("unit_cost", "the unit cost cannot be negative"));
                }
                (false, Some(_)) => {
                    return Err(fail(
                        "unit_cost",
                        "stock removed takes no unit cost: it leaves at the average cost on hand",
                    ));
                }
                _ => {}
            }
        }

        let units = line_units(
            &mut *ctx.conn,
            "stock_adjustment_line",
            doc.id,
            body.lines
                .iter()
                .map(|l| (l.id, l.item_id, l.uom.as_deref(), l.qty)),
        )
        .await?;
        let warehouses: Vec<Uuid> = body.lines.iter().map(|l| l.warehouse_id).collect();
        if !company::owns_all(&mut *ctx.conn, "warehouse", &warehouses, doc.company_id).await? {
            return Err(Error::validation(
                "every line needs a warehouse of the document's company",
            ));
        }
        let accounts: Vec<Uuid> = body.offset_account_id.into_iter().collect();
        if !company::owns_all(&mut *ctx.conn, "account", &accounts, doc.company_id).await? {
            return Err(Error::validation(
                "the offset account must belong to the document's company",
            ));
        }
        check_cost_objects(
            ctx,
            doc,
            body.lines.iter().map(|l| l.cost_object_id).collect(),
        )
        .await?;

        sqlx::query(
            "INSERT INTO stock_adjustment (document_id, offset_account_id)
             VALUES ($1, $2)
             ON CONFLICT (document_id) DO UPDATE SET
                offset_account_id = EXCLUDED.offset_account_id",
        )
        .bind(doc.id)
        .bind(body.offset_account_id)
        .execute(&mut *ctx.conn)
        .await?;
        let ids = document::line_ids(
            &mut *ctx.conn,
            "stock_adjustment_line",
            doc.id,
            body.lines.iter().map(|l| l.id),
        )
        .await?;
        sqlx::query("DELETE FROM stock_adjustment_line WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        // One statement for all lines.
        if !body.lines.is_empty() {
            let line_nos: Vec<i32> = (1..=body.lines.len() as i32).collect();
            sqlx::query(
                "INSERT INTO stock_adjustment_line (id, document_id, line_no, item_id, warehouse_id, qty,
                    unit_cost, uom, factor, cost_object_id)
                 SELECT r.id, $1, r.line_no, r.item_id, r.warehouse_id, r.qty, r.unit_cost, r.uom,
                    r.factor, r.cost_object_id
                 FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::uuid[], $6::numeric[], $7::numeric[],
                             $8::text[], $9::numeric[], $10::uuid[])
                    AS r (id, line_no, item_id, warehouse_id, qty, unit_cost, uom, factor,
                          cost_object_id)",
            )
            .bind(doc.id)
            .bind(&ids)
            .bind(&line_nos)
            .bind(body.lines.iter().map(|line| line.item_id).collect::<Vec<_>>())
            .bind(body.lines.iter().map(|line| line.warehouse_id).collect::<Vec<_>>())
            .bind(units.iter().map(|u| u.stock_qty).collect::<Vec<_>>())
            .bind(body.lines.iter().map(|line| line.unit_cost).collect::<Vec<_>>())
            .bind(units.iter().map(|u| u.uom.clone()).collect::<Vec<_>>())
            .bind(units.iter().map(|u| u.factor).collect::<Vec<_>>())
            .bind(body.lines.iter().map(|line| line.cost_object_id).collect::<Vec<_>>())
            .execute(&mut *ctx.conn)
            .await?;
        }
        let named: Vec<(Uuid, &[LineLot])> = ids
            .iter()
            .zip(&body.lines)
            .map(|(id, line)| (*id, line.lots.as_slice()))
            .collect();
        lots::save(&mut *ctx.conn, doc.id, &named).await?;
        let hus: Vec<(Uuid, erpcraft_stock::hu::LineHu)> = ids
            .iter()
            .zip(&body.lines)
            .map(|(id, line)| {
                (
                    *id,
                    erpcraft_stock::hu::LineHu {
                        hu_id: line.hu_id,
                        to_hu_id: None,
                    },
                )
            })
            .collect();
        erpcraft_stock::hu::check(
            &mut *ctx.conn,
            doc.company_id,
            &hus.iter().map(|(_, h)| *h).collect::<Vec<_>>(),
        )
        .await?;
        erpcraft_stock::hu::save(&mut *ctx.conn, doc.id, &hus).await?;
        Ok(())
    }

    /// The change in stock value, once the ledger has said what the
    /// stock removed was worth.
    async fn summary(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let moved = erpcraft_stock::value_moved(conn, doc.id).await?;
        Ok(json!({ "total_value": moved.map(|(added, removed)| added - removed) }))
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let header = load_header(conn, doc.id).await?;
        let lines: Vec<Value> = load_lines(conn, doc.id)
            .await?
            .iter()
            .map(Line::shown)
            .collect();
        let mut body = json!({
            "offset_account_id": header.offset_account_id,
            "lines": lines,
        });
        lots::attach(conn, doc.id, &mut body, "lines").await?;
        erpcraft_stock::hu::attach(conn, doc.id, &mut body, "lines", false).await?;
        Ok(body)
    }
}

/// Check the cost objects lines name: each an active dimension value of
/// the document's company.
async fn check_cost_objects(
    ctx: &mut Ctx<'_>,
    doc: &Document,
    cost_objects: Vec<Option<Uuid>>,
) -> Result<()> {
    for (index, cost_object) in cost_objects.into_iter().enumerate() {
        if let Some(refusal) =
            erpcraft_gl::cost_object_refusal(&mut *ctx.conn, doc.company_id, cost_object).await?
        {
            return Err(Error::line(
                "lines",
                index + 1,
                Some("cost_object_id"),
                &refusal,
            ));
        }
    }
    Ok(())
}

/// The cost object of each document line, from the stock entries it moved.
fn cost_objects_of(
    entries: &[erpcraft_stock::StockEntry],
) -> std::collections::HashMap<Uuid, Uuid> {
    entries
        .iter()
        .filter_map(|e| Some((e.source_line_id?, e.cost_object_id?)))
        .collect()
}

/// The unit field of a line: a unit of its item, the stock unit by default.
fn uom_field() -> FieldMeta {
    FieldMeta::new("uom", "Unit", FieldType::Text).help(
        "A unit of the item (its units, item_uom) the quantity is in; the item's stock unit \
         when left out.",
    )
}

fn factor_field() -> FieldMeta {
    FieldMeta::new("factor", "Stock units in one", FieldType::Decimal)
        .quantity()
        .readonly()
        .help("How many of the item's stock unit one of the line's unit is.")
}

/// A line's unit as saved: its code (none for the stock unit), its factor,
/// and its quantity in stock units.
struct LineUnit {
    uom: Option<String>,
    factor: Decimal,
    stock_qty: Decimal,
}

/// The units of lines given as their stored id, item, unit and quantity:
/// each a unit of its item, its quantity in stock units exact, or the line
/// is refused. A line saved before keeps the factor it was saved with
/// while its item and unit stay (`table` holds the saved lines): the
/// quantity it shows was worked out with that factor, so saving it again
/// after the item's unit changed must not change its stock quantity.
async fn line_units<'a>(
    conn: &mut PgConnection,
    table: &'static str,
    document_id: Uuid,
    lines: impl Iterator<Item = (Option<Uuid>, Uuid, Option<&'a str>, Decimal)>,
) -> Result<Vec<LineUnit>> {
    let saved: Vec<(Uuid, Uuid, Option<String>, Decimal)> = sqlx::query_as(&format!(
        "SELECT id, item_id, uom, factor FROM {table} WHERE document_id = $1"
    ))
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = vec![];
    for (index, (id, item, uom, qty)) in lines.enumerate() {
        let n = index + 1;
        let (code, mut factor) =
            erpcraft_stock::units::unit(&mut *conn, item, uom, erpcraft_stock::units::Purpose::Any)
                .await
                .map_err(|e| Error::line("lines", n, Some("uom"), e.to_string()))?;
        let unit = uom.filter(|u| !u.trim().is_empty()).map(|_| code.clone());
        if let Some((.., kept)) = saved
            .iter()
            .find(|(sid, sitem, suom, _)| Some(*sid) == id && *sitem == item && *suom == unit)
        {
            factor = *kept;
        }
        let stock_qty = erpcraft_stock::units::to_stock_or(qty, factor, &code)
            .map_err(|e| Error::line("lines", n, Some("qty"), e.to_string()))?;
        out.push(LineUnit {
            uom: unit,
            factor,
            stock_qty,
        });
    }
    Ok(out)
}

// ----------------------------------------------------------------- commands

/// The account that carries the value of `item_id` in `warehouse_id`.
/// The account for the difference between what goods arriving on stock
/// below zero cost and what the missing goods left stock for. Asked only
/// when there is such a difference.
async fn variance_account(
    ctx: &mut Ctx<'_>,
    doc: &Document,
    item_id: Uuid,
    warehouse_id: Uuid,
) -> Result<Uuid> {
    erpcraft_gl::account_for(
        &mut *ctx.conn,
        doc.company_id,
        "stock_variance",
        &[("item", item_id), ("warehouse", warehouse_id)],
    )
    .await
}

/// A ledger line for a signed amount: a debit when positive, a credit when
/// negative, nothing when zero.
fn signed(account_id: Uuid, amount: Decimal, source_line_id: Option<Uuid>) -> Option<GlLine> {
    (!amount.is_zero()).then(|| GlLine {
        account_id,
        debit: amount.max(Decimal::ZERO),
        credit: (-amount).max(Decimal::ZERO),
        currency: None,
        fx_rate: None,
        memo: None,
        source_line_id,
        ..GlLine::default()
    })
}

/// The account that carries the item's value in the warehouse: the
/// account rule for `inventory`, or for `inventory_in_transit` in a
/// warehouse that holds goods in transit.
async fn inventory_account(
    ctx: &mut Ctx<'_>,
    doc: &Document,
    item_id: Uuid,
    warehouse_id: Uuid,
) -> Result<Uuid> {
    let transit: bool =
        sqlx::query_scalar("SELECT COALESCE(bool_or(transit), false) FROM warehouse WHERE id = $1")
            .bind(warehouse_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
    erpcraft_gl::account_for(
        &mut *ctx.conn,
        doc.company_id,
        if transit {
            transit::IN_TRANSIT_ACCOUNT
        } else {
            "inventory"
        },
        &[("item", item_id), ("warehouse", warehouse_id)],
    )
    .await
}

/// Move `qty` of an item from one warehouse to another under `posting`:
/// it leaves at its average cost and arrives with exactly that value. The
/// general ledger moves the value only where the two sides keep it on
/// different accounts or with other dimension values (another site);
/// a variance where the destination stood below zero goes to
/// `stock_variance`. Returns the value that moved.
///
/// `cost_object` is what the goods arrive for: it goes on the arriving
/// movement and its ledger lines, and makes the value move in the general
/// ledger even on one account.
#[allow(clippy::too_many_arguments)]
async fn move_stock(
    ctx: &mut Ctx<'_>,
    doc: &Document,
    posting: &erpcraft_kernel::Posting,
    places: &erpcraft_stock::Locations,
    source_line_id: Uuid,
    item_id: Uuid,
    qty: Decimal,
    lots: &[LotQty],
    (from, to): (Uuid, Uuid),
    cost_object: Option<Uuid>,
    hus: erpcraft_stock::hu::LineHu,
    gl: &mut Vec<GlLine>,
) -> Result<Decimal> {
    let leaves = inventory_account(ctx, doc, item_id, from).await?;
    let arrives = inventory_account(ctx, doc, item_id, to).await?;
    let from_scopes = places.scopes(from, Some(item_id));
    let to_scopes = places.scopes(to, Some(item_id));
    // The dimension values each side's inventory takes, such as its site:
    // stock that changes them moves in the general ledger too, even on one
    // account.
    let with_account = |scopes: &[(&'static str, Uuid)], account: Uuid| {
        let mut scopes = scopes.to_vec();
        scopes.push(("account", account));
        scopes
    };
    let leaves_dims = erpcraft_gl::dimension_for_on(
        &mut *ctx.conn,
        doc.company_id,
        &with_account(&from_scopes, leaves),
        posting.posting_date,
    )
    .await?;
    let arrives_dims = erpcraft_gl::dimension_for_on(
        &mut *ctx.conn,
        doc.company_id,
        &with_account(&to_scopes, arrives),
        posting.posting_date,
    )
    .await?;
    let movement = |warehouse_id, qty, cost, cost_object_id, hu_id| StockLine {
        item_id,
        warehouse_id,
        qty,
        cost,
        source_line_id: Some(source_line_id),
        lots: lots.to_vec(),
        hu_id,
        cost_object_id,
    };
    let out = erpcraft_stock::post(
        ctx,
        posting,
        &[movement(from, -qty, None, None, hus.hu_id)],
        "transfer",
    )
    .await?;
    // What left is what arrives, to the cent.
    let value = -out[0].value;
    let arrived = erpcraft_stock::post(
        ctx,
        posting,
        &[movement(
            to,
            qty,
            Some(Cost::Total(value)),
            cost_object,
            hus.to_hu_id,
        )],
        "transfer",
    )
    .await?;
    // Not zero only where the destination stood below zero: the part of
    // what arrived that is not stock value there.
    // Covering a shortfall, or at standard cost what the goods left for
    // beyond the destination's standard.
    let variance = arrived[0].variance + arrived[0].std_variance;
    let source = Some(source_line_id);
    // The arriving side's lines carry the cost object.
    let for_cost_object = |line: GlLine| match cost_object {
        Some(value) => GlLine {
            dimensions: erpcraft_gl::Dimensions::Stated(vec![value]),
            ..line
        },
        None => line,
    };
    if leaves != arrives || leaves_dims != arrives_dims || cost_object.is_some() {
        gl.extend(
            signed(arrives, arrived[0].value, source)
                .map(|l| for_cost_object(l.about(&to_scopes))),
        );
        gl.extend(signed(leaves, -value, source).map(|l| l.about(&from_scopes)));
    } else {
        gl.extend(signed(arrives, -variance, source).map(|l| l.about(&to_scopes)));
    }
    if !variance.is_zero() {
        let account = variance_account(ctx, doc, item_id, to).await?;
        gl.extend(
            signed(account, variance, source).map(|l| for_cost_object(l.about(&to_scopes))),
        );
    }
    Ok(value)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PostInput {
    /// Stock adjustment id.
    id: Uuid,
}

struct PostAdjustment;

#[async_trait]
impl Command for PostAdjustment {
    type Input = PostInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_adjustment.post",
            "Post a draft stock adjustment: the quantities go to the stock ledger and their \
             value to the general ledger, together or not at all, between the inventory \
             account that the account rules give each item and warehouse and the \
             adjustment's offset account. Stock added comes in at the \
             unit cost given; stock removed leaves at the average cost on hand. Posting an \
             adjustment that is already posted returns it unchanged.",
        )
        .from_states(&["draft"])
        .permission("stock_adjustment:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, STOCK_ADJUSTMENT, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} stock adjustment cannot be posted",
                doc.status
            )));
        }

        let header = load_header(&mut *ctx.conn, doc.id).await?;
        let Some(offset) = header.offset_account_id else {
            return Err(Error::validation(
                "a stock adjustment needs an offset account before it can be posted",
            ));
        };
        let lines = load_lines(&mut *ctx.conn, doc.id).await?;
        if lines.is_empty() {
            return Err(Error::validation(
                "a stock adjustment needs at least one line",
            ));
        }
        let named = lots::of_document(&mut *ctx.conn, doc.id).await?;
        let hus = erpcraft_stock::hu::of_document(&mut *ctx.conn, doc.id).await?;
        let decimals = company::currency_decimals(&mut *ctx.conn, doc.company_id).await?;
        let mut movements: Vec<StockLine> = vec![];
        for line in &lines {
            let hu_id = hus.get(&line.id).and_then(|h| h.hu_id);
            // Going out of an HU, a tracked item's lots default to its own.
            let given = named.get(&line.id).map_or(&[][..], Vec::as_slice);
            let given = if line.qty.is_sign_negative() {
                erpcraft_stock::hu::default_lots(&mut *ctx.conn, hu_id, line.item_id, line.qty, given)
                    .await?
            } else {
                given.to_vec()
            };
            let lots = lots::resolve(
                &mut *ctx.conn,
                doc.company_id,
                line.item_id,
                line.qty,
                &given,
                lots::At {
                    collection: "lines",
                    line_no: line.line_no as usize,
                },
            )
            .await?;
            // A cost per another unit: the line's quantity in that unit
            // times it, rounded once.
            let cost = line.unit_cost.map(|cost| {
                if line.factor == Decimal::ONE {
                    Cost::Unit(cost)
                } else {
                    let qty = erpcraft_stock::units::from_stock(line.qty, line.factor);
                    Cost::Total(round_money(qty * cost, decimals))
                }
            });
            movements.push(StockLine {
                item_id: line.item_id,
                warehouse_id: line.warehouse_id,
                qty: line.qty,
                cost,
                source_line_id: Some(line.id),
                lots,
                hu_id,
                cost_object_id: line.cost_object_id,
            });
        }

        let posting = document::create_posting(ctx, &doc, doc.doc_date, doc.memo.clone()).await?;
        let entries = erpcraft_stock::post(ctx, &posting, &movements, "adjustment").await?;

        // The value the stock ledger gave each movement, mirrored in the
        // general ledger line by line.
        // The offset account takes what the movement cost in all. For
        // goods that arrived on stock below zero, part of that is not stock
        // value but variance.
        let mut gl = vec![];
        for entry in &entries {
            if !entry.value.is_zero() {
                let inventory =
                    inventory_account(ctx, &doc, entry.item_id, entry.warehouse_id).await?;
                gl.extend(signed(inventory, entry.value, entry.source_line_id));
            }
            // Below zero covered, or at standard cost beyond the standard.
            let difference = entry.variance + entry.std_variance;
            if !difference.is_zero() {
                let variance =
                    variance_account(ctx, &doc, entry.item_id, entry.warehouse_id).await?;
                gl.extend(signed(variance, difference, entry.source_line_id));
            }
            gl.extend(signed(offset, -entry.cost(), entry.source_line_id));
        }
        if !gl.is_empty() {
            let scopes = erpcraft_stock::line_scopes(&mut *ctx.conn, &entries).await?;
            erpcraft_gl::add_scopes(&mut gl, &scopes, &[]);
            erpcraft_gl::add_cost_objects(&mut gl, &cost_objects_of(&entries));
            erpcraft_gl::post(ctx, &posting, &gl).await?;
        }

        document::transition(ctx, &mut doc, "posted").await?;
        document::view(ctx, doc).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReverseInput {
    /// Document id.
    id: Uuid,
    /// Accounting date of the reversal. Defaults to the date of the
    /// original posting.
    posting_date: Option<NaiveDate>,
    /// Memo of the reversing posting. Defaults to "Reversal of" and the
    /// document number.
    memo: Option<String>,
}

/// Reverses the one posting of a posted document of this module.
struct Reverse {
    doc_type: &'static str,
    label: &'static str,
    name: &'static str,
    permission: &'static str,
    description: &'static str,
}

#[async_trait]
impl Command for Reverse {
    type Input = ReverseInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(self.name, self.description)
            .permission(self.permission)
            .from_states(&["posted"])
            .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, self.doc_type, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} {} cannot be reversed",
                doc.status, self.label
            )));
        }
        let original = document::original_posting(&mut *ctx.conn, &doc).await?;
        let memo = input
            .memo
            .or_else(|| doc.number.as_ref().map(|n| format!("Reversal of {n}")));
        document::reverse_posting(ctx, original.id, input.posting_date, memo).await?;
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}

// ----------------------------------------------------------- stock transfer

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferBody {
    from_warehouse_id: Uuid,
    to_warehouse_id: Uuid,
    #[serde(default)]
    transit_warehouse_id: Option<Uuid>,
    #[serde(default)]
    lines: Vec<TransferLineInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferLineInput {
    /// The id of the stored line this one is, when it was read before.
    id: Option<Uuid>,
    item_id: Uuid,
    /// In the line's unit.
    qty: Decimal,
    /// A unit of the item (`item_uom`); the stock unit when omitted.
    uom: Option<String>,
    #[serde(default)]
    lots: Vec<LineLot>,
    /// The cost object the goods arrive for.
    cost_object_id: Option<Uuid>,
    /// The handling unit the goods leave.
    hu_id: Option<Uuid>,
    /// The handling unit the goods arrive in.
    to_hu_id: Option<Uuid>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct TransferLine {
    id: Uuid,
    line_no: i32,
    item_id: Uuid,
    qty: Decimal,
    cost_object_id: Option<Uuid>,
}

/// The source, the destination and the transit warehouse of a transfer.
async fn load_transfer(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<(Uuid, Uuid, Option<Uuid>)> {
    let warehouses = sqlx::query_as(
        "SELECT from_warehouse_id, to_warehouse_id, transit_warehouse_id
         FROM stock_transfer WHERE document_id = $1",
    )
    .bind(document_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(warehouses)
}

async fn load_transfer_lines(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<Vec<TransferLine>> {
    let lines = sqlx::query_as(
        "SELECT id, line_no, item_id, qty, cost_object_id FROM stock_transfer_line
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(lines)
}

struct StockTransfer;

#[async_trait]
impl DocumentHandler for StockTransfer {
    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: STOCK_TRANSFER.into(),
            module: String::new(),
            label: "Stock transfer".into(),
            number_prefix: "ST".into(),
            fields: vec![
                FieldMeta::new(
                    "from_warehouse_id",
                    "From warehouse",
                    FieldType::link("warehouse"),
                )
                .required(),
                FieldMeta::new(
                    "to_warehouse_id",
                    "To warehouse",
                    FieldType::link("warehouse"),
                )
                .required(),
                FieldMeta::new(
                    "transit_warehouse_id",
                    "Through",
                    FieldType::link("warehouse").filter("transit", "true"),
                )
                .help(
                    "A warehouse for goods in transit: the transfer is shipped into it when \
                     posted, and transfer receipts take the goods on to the destination, in \
                     parts if they arrive in parts. Empty: the goods arrive at once.",
                ),
            ],
            collections: vec![CollectionMeta {
                name: "lines".into(),
                label: "Lines".into(),
                fields: vec![
                    FieldMeta::line_id(),
                    FieldMeta::line_no(),
                    FieldMeta::new("item_id", "Item", FieldType::link("item")).required(),
                    FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                        .quantity()
                        .unit_in("uom")
                        .required(),
                    FieldMeta::new("qty_received", "Received", FieldType::Decimal)
                        .quantity()
                        .unit_in("uom")
                        .readonly()
                        .help("Of a shipped transfer: what has arrived at the destination."),
                    FieldMeta::new("qty_written_off", "Written off", FieldType::Decimal)
                        .quantity()
                        .unit_in("uom")
                        .readonly()
                        .help("Of a transfer closed short: what never arrived."),
                    uom_field(),
                    factor_field(),
                    lots::field(),
                    erpcraft_gl::cost_object_field(),
                    erpcraft_stock::hu::field(),
                    erpcraft_stock::hu::to_field(),
                ],
            }],
            states: vec![
                StateMeta::editable("draft", "Draft"),
                StateMeta::locked("posted", "Posted"),
                StateMeta::locked("in_transit", "In transit").tone(Tone::Info),
                StateMeta::locked("received", "Received"),
                StateMeta::locked("closed", "Closed short"),
                StateMeta::locked("reversed", "Reversed"),
            ],
            initial_state: "draft".into(),
            transitions: vec![
                ("draft".into(), "posted".into()),
                ("posted".into(), "reversed".into()),
                ("draft".into(), "in_transit".into()),
                ("in_transit".into(), "received".into()),
                ("received".into(), "in_transit".into()),
                ("in_transit".into(), "reversed".into()),
                ("in_transit".into(), "closed".into()),
            ],
            summary: vec![
                FieldMeta::new(
                    "from_warehouse_id",
                    "From warehouse",
                    FieldType::link("warehouse"),
                )
                .readonly(),
                FieldMeta::new(
                    "to_warehouse_id",
                    "To warehouse",
                    FieldType::link("warehouse"),
                )
                .readonly(),
                FieldMeta::new("from_site_id", "From site", FieldType::link("site"))
                    .readonly()
                    .help("The source warehouse's site: what rules by site read."),
                FieldMeta::new("to_site_id", "To site", FieldType::link("site"))
                    .readonly()
                    .help("The destination warehouse's site."),
                FieldMeta::new("total_value", "Value", FieldType::Decimal)
                    .money()
                    .readonly()
                    .help("Known once posted: the value that moved."),
            ],
            summary_version: 1,
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: TransferBody =
            erpcraft_kernel::input::parse(body.clone(), "stock transfer body")?;
        if body.from_warehouse_id == body.to_warehouse_id {
            return Err(Error::validation(
                "a transfer needs two different warehouses",
            ));
        }
        for (index, line) in body.lines.iter().enumerate() {
            if line.qty <= Decimal::ZERO {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("qty"),
                    "the quantity must be more than zero",
                ));
            }
            if body.transit_warehouse_id.is_some() && line.to_hu_id.is_some() {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("to_hu_id"),
                    "goods shipped through a transit warehouse travel loose: leave out the \
                     handling unit they go into, and pack them where they arrive",
                ));
            }
            lots::check("lines", index + 1, &line.lots)?;
        }
        let units = line_units(
            &mut *ctx.conn,
            "stock_transfer_line",
            doc.id,
            body.lines
                .iter()
                .map(|l| (l.id, l.item_id, l.uom.as_deref(), l.qty)),
        )
        .await?;
        let mut warehouses = vec![body.from_warehouse_id, body.to_warehouse_id];
        warehouses.extend(body.transit_warehouse_id);
        if !company::owns_all(&mut *ctx.conn, "warehouse", &warehouses, doc.company_id).await? {
            return Err(Error::validation(
                "the warehouses must belong to the document's company",
            ));
        }
        transit::check_warehouses(
            &mut *ctx.conn,
            &body.from_warehouse_id,
            &body.to_warehouse_id,
            body.transit_warehouse_id,
        )
        .await?;
        check_cost_objects(
            ctx,
            doc,
            body.lines.iter().map(|l| l.cost_object_id).collect(),
        )
        .await?;

        sqlx::query(
            "INSERT INTO stock_transfer (document_id, from_warehouse_id, to_warehouse_id,
                 transit_warehouse_id)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (document_id) DO UPDATE SET
                from_warehouse_id = EXCLUDED.from_warehouse_id,
                to_warehouse_id = EXCLUDED.to_warehouse_id,
                transit_warehouse_id = EXCLUDED.transit_warehouse_id",
        )
        .bind(doc.id)
        .bind(body.from_warehouse_id)
        .bind(body.to_warehouse_id)
        .bind(body.transit_warehouse_id)
        .execute(&mut *ctx.conn)
        .await?;
        let ids = document::line_ids(
            &mut *ctx.conn,
            "stock_transfer_line",
            doc.id,
            body.lines.iter().map(|l| l.id),
        )
        .await?;
        sqlx::query("DELETE FROM stock_transfer_line WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        // One statement for all lines.
        if !body.lines.is_empty() {
            let line_nos: Vec<i32> = (1..=body.lines.len() as i32).collect();
            sqlx::query(
                "INSERT INTO stock_transfer_line (id, document_id, line_no, item_id, qty, uom,
                    factor, cost_object_id)
                 SELECT r.id, $1, r.line_no, r.item_id, r.qty, r.uom, r.factor, r.cost_object_id
                 FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::numeric[], $6::text[],
                             $7::numeric[], $8::uuid[])
                    AS r (id, line_no, item_id, qty, uom, factor, cost_object_id)",
            )
            .bind(doc.id)
            .bind(&ids)
            .bind(&line_nos)
            .bind(
                body.lines
                    .iter()
                    .map(|line| line.item_id)
                    .collect::<Vec<_>>(),
            )
            .bind(units.iter().map(|u| u.stock_qty).collect::<Vec<_>>())
            .bind(units.iter().map(|u| u.uom.clone()).collect::<Vec<_>>())
            .bind(units.iter().map(|u| u.factor).collect::<Vec<_>>())
            .bind(body.lines.iter().map(|line| line.cost_object_id).collect::<Vec<_>>())
            .execute(&mut *ctx.conn)
            .await?;
        }
        let named: Vec<(Uuid, &[LineLot])> = ids
            .iter()
            .zip(&body.lines)
            .map(|(id, line)| (*id, line.lots.as_slice()))
            .collect();
        lots::save(&mut *ctx.conn, doc.id, &named).await?;
        let hus: Vec<(Uuid, erpcraft_stock::hu::LineHu)> = ids
            .iter()
            .zip(&body.lines)
            .map(|(id, line)| {
                (
                    *id,
                    erpcraft_stock::hu::LineHu {
                        hu_id: line.hu_id,
                        to_hu_id: line.to_hu_id,
                    },
                )
            })
            .collect();
        erpcraft_stock::hu::check(
            &mut *ctx.conn,
            doc.company_id,
            &hus.iter().map(|(_, h)| *h).collect::<Vec<_>>(),
        )
        .await?;
        erpcraft_stock::hu::save(&mut *ctx.conn, doc.id, &hus).await?;
        Ok(())
    }

    /// The two warehouses and, once posted, the value that moved.
    async fn summary_of(
        &self,
        conn: &mut PgConnection,
        doc: &Document,
        body: &Value,
    ) -> Result<Value> {
        let moved = erpcraft_stock::value_moved(conn, doc.id).await?;
        let (from_site, to_site) = transit::sites_of(
            conn,
            erpcraft_kernel::document::body::uuid(&body["from_warehouse_id"]),
            erpcraft_kernel::document::body::uuid(&body["to_warehouse_id"]),
        )
        .await?;
        Ok(json!({
            "from_warehouse_id": body["from_warehouse_id"],
            "to_warehouse_id": body["to_warehouse_id"],
            "from_site_id": from_site,
            "to_site_id": to_site,
            "total_value": moved.map(|(arrived, _)| arrived),
        }))
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let (from, to, through) = load_transfer(conn, doc.id).await?;
        let mut body = json!({
            "from_warehouse_id": from,
            "to_warehouse_id": to,
            "transit_warehouse_id": through,
            "lines": transit::lines_with_progress(conn, doc.id).await?,
        });
        lots::attach(conn, doc.id, &mut body, "lines").await?;
        erpcraft_stock::hu::attach(conn, doc.id, &mut body, "lines", true).await?;
        Ok(body)
    }
}

struct PostTransfer;

#[async_trait]
impl Command for PostTransfer {
    type Input = PostInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_transfer.post",
            "Post a draft stock transfer: each item leaves the source warehouse at its average \
             cost there and arrives at the destination with exactly that value. The general \
             ledger hears of it only where the account rules give the item a different \
             inventory account in the two warehouses, or other dimension values (another \
             site): then the value moves between them. A transfer that names a transit \
             warehouse is shipped instead: the goods go into the transit warehouse, carried on \
             the account for `inventory_in_transit`, and the transfer is in transit until \
             transfer receipts (stock_transfer.receive) take them on to the destination. A \
             transfer between two sites in one step asks the policy \
             stock_transfer.between_sites. Posting a transfer that is already posted returns \
             it unchanged.",
        )
        .from_states(&["draft"])
        .permission("stock_transfer:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, STOCK_TRANSFER, input.id, "post").await?;
        // Posted already, shipped already: the same answer.
        if ["posted", "in_transit", "received"].contains(&doc.status.as_str()) {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} stock transfer cannot be posted",
                doc.status
            )));
        }
        let (from, to, through) = load_transfer(&mut *ctx.conn, doc.id).await?;
        let lines = load_transfer_lines(&mut *ctx.conn, doc.id).await?;
        if lines.is_empty() {
            return Err(Error::validation(
                "a stock transfer needs at least one line",
            ));
        }
        transit::check_warehouses(&mut *ctx.conn, &from, &to, through).await?;
        if through.is_none() {
            transit::ask_between_sites(ctx, doc.company_id, from, to).await?;
        }

        let posting = document::create_posting(ctx, &doc, doc.doc_date, doc.memo.clone()).await?;
        // Shipped: the goods go as far as the transit warehouse.
        let (to, next) = match through {
            Some(through) => (through, "in_transit"),
            None => (to, "posted"),
        };

        // Every level this transfer touches, locked up front in one order,
        // so that a transfer going the other way cannot deadlock with it.
        let pairs = lines
            .iter()
            .flat_map(|line| [(line.item_id, from), (line.item_id, to)])
            .collect();
        erpcraft_stock::lock_levels(&mut *ctx.conn, doc.company_id, pairs).await?;
        let places = erpcraft_stock::locations(&mut *ctx.conn, [from, to]).await?;

        let named = lots::of_document(&mut *ctx.conn, doc.id).await?;
        let hus = erpcraft_stock::hu::of_document(&mut *ctx.conn, doc.id).await?;
        let mut gl = vec![];
        for line in &lines {
            let line_hu = hus.get(&line.id).copied().unwrap_or_default();
            // Shipped: the goods travel loose, and arrive as the receipt
            // says; a handling unit to arrive in is not kept on the way.
            if through.is_some() && line_hu.to_hu_id.is_some() {
                return Err(Error::line(
                    "lines",
                    line.line_no as usize,
                    Some("to_hu_id"),
                    "goods shipped through a transit warehouse travel loose: leave out the \
                     handling unit they go into, and pack them where they arrive",
                ));
            }
            let given = erpcraft_stock::hu::default_lots(
                &mut *ctx.conn,
                line_hu.hu_id,
                line.item_id,
                line.qty,
                named.get(&line.id).map_or(&[][..], Vec::as_slice),
            )
            .await?;
            let lots = lots::resolve(
                &mut *ctx.conn,
                doc.company_id,
                line.item_id,
                -line.qty,
                &given,
                lots::At {
                    collection: "lines",
                    line_no: line.line_no as usize,
                },
            )
            .await?;
            // Goods do not shed a hold on the way: out of a handling unit
            // on hold only into one held as strictly, out of a warehouse
            // that is not usable only to another that is not, unless the
            // company's policy allows it.
            erpcraft_stock::lot_status::ask_leaving(
                ctx,
                doc.company_id,
                &[erpcraft_stock::lot_status::Leaving {
                    item_id: line.item_id,
                    from_warehouse_id: from,
                    to_warehouse_id: to,
                    hu_id: line_hu.hu_id,
                    to_hu_id: line_hu.to_hu_id,
                    lots: &lots,
                }],
                "transfer",
            )
            .await?;
            move_stock(
                ctx,
                &doc,
                &posting,
                &places,
                line.id,
                line.item_id,
                line.qty,
                &lots,
                (from, to),
                // Shipped: the goods arrive for the cost object when received.
                line.cost_object_id.filter(|_| through.is_none()),
                line_hu,
                &mut gl,
            )
            .await?;
        }
        if !gl.is_empty() {
            erpcraft_gl::post(ctx, &posting, &gl).await?;
        }
        if next == "in_transit" {
            transit::start(&mut *ctx.conn, doc.id, &lines).await?;
        }

        document::transition(ctx, &mut doc, next).await?;
        document::view(ctx, doc).await
    }
}
