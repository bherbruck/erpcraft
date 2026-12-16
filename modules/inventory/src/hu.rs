//! Moving goods in and out of handling units, and moving handling units:
//! the `stock_hu_movement` document and the commands that make and post it.
//!
//! Each command makes one document and posts it at once, so that a pallet
//! moved, packed or unpacked has a document number and a posting like any
//! other movement. Every line leaves its place (loose, or an HU) at its
//! average cost and arrives at its new place (loose, or an HU) with exactly
//! that value. Within one warehouse nothing reaches the general ledger;
//! between warehouses the value moves where the account rules or dimension
//! values differ, as for a stock transfer.
//!
//! Moving an HU takes everything out of it and the HUs inside it first,
//! then moves the HUs, then brings everything in at the destination: the
//! ledger checks at commit that every HU's goods are where the HU is.

use chrono::NaiveDate;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    JsonSchema, PgConnection, Result, StateMeta, async_trait, schemars,
};
use erpcraft_stock::hu::{self, Hu, LineHu};
use erpcraft_stock::lot_status::{self, Leaving};
use erpcraft_stock::{Cost, LineLot, StockLine, lots};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{inventory_account, signed, variance_account};

pub(crate) const HU_MOVEMENT: &str = "stock_hu_movement";

/// The context the stock ledger and the company's policies see.
const CONTEXT: &str = "hu_movement";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    operation: String,
    from_warehouse_id: Uuid,
    to_warehouse_id: Uuid,
    hu_id: Option<Uuid>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    id: Option<Uuid>,
    item_id: Uuid,
    qty: Decimal,
    #[serde(default)]
    lots: Vec<LineLot>,
    hu_id: Option<Uuid>,
    to_hu_id: Option<Uuid>,
}

#[derive(Debug, sqlx::FromRow)]
struct Line {
    id: Uuid,
    line_no: i32,
    item_id: Uuid,
    qty: Decimal,
}

pub(crate) struct HuMovement;

#[async_trait]
impl DocumentHandler for HuMovement {
    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: HU_MOVEMENT.into(),
            module: String::new(),
            label: "Handling unit movement".into(),
            number_prefix: "HM".into(),
            fields: vec![
                FieldMeta::new(
                    "operation",
                    "Operation",
                    FieldType::options(&["pack", "unpack", "move"]),
                )
                .required(),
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
                .required()
                .help("The same warehouse for packing and unpacking."),
                FieldMeta::new("hu_id", "Handling unit", FieldType::link("stock_hu"))
                    .help("The handling unit packed, unpacked or moved."),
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
                        .unit_of("item_id", "uom")
                        .required(),
                    lots::field(),
                    hu::field(),
                    hu::to_field(),
                ],
            }],
            states: vec![
                StateMeta::editable("draft", "Draft"),
                StateMeta::locked("posted", "Posted"),
            ],
            initial_state: "draft".into(),
            transitions: vec![("draft".into(), "posted".into())],
            summary: vec![
                FieldMeta::new("operation", "Operation", FieldType::Text).readonly(),
                FieldMeta::new("hu_id", "Handling unit", FieldType::link("stock_hu")).readonly(),
            ],
            summary_version: 1,
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body =
            erpcraft_kernel::input::parse(body.clone(), "handling unit movement body")?;
        if !["pack", "unpack", "move"].contains(&body.operation.as_str()) {
            return Err(
                Error::validation("the operation is pack, unpack or move").with_field("operation")
            );
        }
        if (body.operation == "move") == (body.from_warehouse_id == body.to_warehouse_id) {
            return Err(Error::validation(
                "packing and unpacking stay in one warehouse; a move goes to another",
            ));
        }
        if !erpcraft_kernel::company::owns_all(
            &mut *ctx.conn,
            "warehouse",
            &[body.from_warehouse_id, body.to_warehouse_id],
            doc.company_id,
        )
        .await?
        {
            return Err(Error::validation(
                "the warehouses must belong to the document's company",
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
            if line.hu_id.is_none() && line.to_hu_id.is_none() {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("hu_id"),
                    "a line moves goods out of or into a handling unit",
                ));
            }
            lots::check("lines", index + 1, &line.lots)?;
        }
        let mut hus: Vec<LineHu> = body
            .lines
            .iter()
            .map(|l| LineHu {
                hu_id: l.hu_id,
                to_hu_id: l.to_hu_id,
            })
            .collect();
        hus.push(LineHu {
            hu_id: body.hu_id,
            to_hu_id: None,
        });
        hu::check(&mut *ctx.conn, doc.company_id, &hus).await?;
        sqlx::query(
            "INSERT INTO stock_hu_movement (document_id, operation, from_warehouse_id,
                 to_warehouse_id, hu_id)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (document_id) DO UPDATE SET operation = EXCLUDED.operation,
                from_warehouse_id = EXCLUDED.from_warehouse_id,
                to_warehouse_id = EXCLUDED.to_warehouse_id, hu_id = EXCLUDED.hu_id",
        )
        .bind(doc.id)
        .bind(&body.operation)
        .bind(body.from_warehouse_id)
        .bind(body.to_warehouse_id)
        .bind(body.hu_id)
        .execute(&mut *ctx.conn)
        .await?;
        let ids = document::line_ids(
            &mut *ctx.conn,
            "stock_hu_movement_line",
            doc.id,
            body.lines.iter().map(|l| l.id),
        )
        .await?;
        sqlx::query("DELETE FROM stock_hu_movement_line WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        if !body.lines.is_empty() {
            let line_nos: Vec<i32> = (1..=body.lines.len() as i32).collect();
            sqlx::query(
                "INSERT INTO stock_hu_movement_line (id, document_id, line_no, item_id, qty)
                 SELECT r.id, $1, r.line_no, r.item_id, r.qty
                 FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::numeric[])
                    AS r (id, line_no, item_id, qty)",
            )
            .bind(doc.id)
            .bind(&ids)
            .bind(&line_nos)
            .bind(body.lines.iter().map(|l| l.item_id).collect::<Vec<_>>())
            .bind(body.lines.iter().map(|l| l.qty).collect::<Vec<_>>())
            .execute(&mut *ctx.conn)
            .await?;
        }
        let named: Vec<(Uuid, &[LineLot])> = ids
            .iter()
            .zip(&body.lines)
            .map(|(id, line)| (*id, line.lots.as_slice()))
            .collect();
        lots::save(&mut *ctx.conn, doc.id, &named).await?;
        let named: Vec<(Uuid, LineHu)> = ids.iter().copied().zip(hus).collect();
        hu::save(&mut *ctx.conn, doc.id, &named).await?;
        Ok(())
    }

    async fn summary_of(
        &self,
        _conn: &mut PgConnection,
        _doc: &Document,
        body: &Value,
    ) -> Result<Value> {
        Ok(json!({ "operation": body["operation"], "hu_id": body["hu_id"] }))
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let header: Option<(String, Uuid, Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT operation, from_warehouse_id, to_warehouse_id, hu_id
             FROM stock_hu_movement WHERE document_id = $1",
        )
        .bind(doc.id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((operation, from, to, hu_id)) = header else {
            return Ok(json!({ "lines": [] }));
        };
        let lines = load_lines(conn, doc.id).await?;
        let mut body = json!({
            "operation": operation,
            "from_warehouse_id": from,
            "to_warehouse_id": to,
            "hu_id": hu_id,
            "lines": lines.iter().map(|l| json!({
                "id": l.id, "line_no": l.line_no, "item_id": l.item_id, "qty": l.qty,
            })).collect::<Vec<_>>(),
        });
        lots::attach(conn, doc.id, &mut body, "lines").await?;
        hu::attach(conn, doc.id, &mut body, "lines", true).await?;
        Ok(body)
    }
}

async fn load_lines(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Line>> {
    Ok(sqlx::query_as(
        "SELECT id, line_no, item_id, qty FROM stock_hu_movement_line
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// Post a drafted movement: every line out of its place, then (a move) the
/// HUs to the destination, then every line into its new place.
async fn post(ctx: &mut Ctx<'_>, doc: &mut Document) -> Result<()> {
    let (operation, from, to, root): (String, Uuid, Uuid, Option<Uuid>) = sqlx::query_as(
        "SELECT operation, from_warehouse_id, to_warehouse_id, hu_id
         FROM stock_hu_movement WHERE document_id = $1",
    )
    .bind(doc.id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    let lines = load_lines(&mut *ctx.conn, doc.id).await?;
    if from != to {
        crate::transit::ask_between_sites(ctx, doc.company_id, from, to).await?;
    }
    let named = lots::of_document(&mut *ctx.conn, doc.id).await?;
    let hus = hu::of_document(&mut *ctx.conn, doc.id).await?;
    // An empty HU moves without a posting: no goods move.
    let posting = if lines.is_empty() {
        None
    } else {
        Some(document::create_posting(ctx, doc, doc.doc_date, doc.memo.clone()).await?)
    };
    let pairs = lines
        .iter()
        .flat_map(|l| [(l.item_id, from), (l.item_id, to)])
        .collect();
    erpcraft_stock::lock_levels(&mut *ctx.conn, doc.company_id, pairs).await?;

    let mut outs = Vec::with_capacity(lines.len());
    let mut moved_lots = Vec::with_capacity(lines.len());
    for line in &lines {
        let hu = hus.get(&line.id).copied().unwrap_or_default();
        let lots = lots::resolve(
            &mut *ctx.conn,
            doc.company_id,
            line.item_id,
            -line.qty,
            named.get(&line.id).map_or(&[][..], Vec::as_slice),
            lots::At {
                collection: "lines",
                line_no: line.line_no as usize,
            },
        )
        .await?;
        outs.push(StockLine {
            item_id: line.item_id,
            warehouse_id: from,
            qty: -line.qty,
            cost: None,
            source_line_id: Some(line.id),
            lots: lots.clone(),
            hu_id: hu.hu_id,
            cost_object_id: None,
        });
        moved_lots.push(lots);
    }
    // Goods do not shed a hold on the way: out of a handling unit on hold
    // only into one held as strictly, out of a warehouse that is not usable
    // only to another that is not, unless the company's policy allows it.
    let leaving: Vec<Leaving> = outs
        .iter()
        .map(|out| Leaving {
            item_id: out.item_id,
            from_warehouse_id: from,
            to_warehouse_id: to,
            hu_id: out.hu_id,
            to_hu_id: out
                .source_line_id
                .and_then(|id| hus.get(&id))
                .and_then(|h| h.to_hu_id),
            lots: &out.lots,
        })
        .collect();
    let context = match operation.as_str() {
        "pack" => "pack",
        "unpack" => "unpack",
        _ => "move",
    };
    lot_status::ask_leaving(ctx, doc.company_id, &leaving, context).await?;
    // Moved, the HU leaves the one it sat in, and its hold with it.
    if operation == "move"
        && let Some(root) = root
    {
        lot_status::ask_renest(ctx, doc.company_id, root, None, "move").await?;
    }
    let left = match &posting {
        Some(posting) => erpcraft_stock::post(ctx, posting, &outs, CONTEXT).await?,
        None => vec![],
    };

    if operation == "move"
        && let Some(root) = root
    {
        // The HU leaves the one it sat in, unless that one moves too.
        let tree = hu::tree(&mut *ctx.conn, root).await?;
        sqlx::query("UPDATE stock_hu SET parent_id = NULL WHERE id = $1")
            .bind(root)
            .execute(&mut *ctx.conn)
            .await?;
        sqlx::query("UPDATE stock_hu SET warehouse_id = $2 WHERE id = ANY ($1)")
            .bind(&tree)
            .bind(to)
            .execute(&mut *ctx.conn)
            .await?;
    }

    let Some(posting) = posting else {
        return Ok(());
    };
    let ins: Vec<StockLine> = lines
        .iter()
        .zip(&left)
        .zip(moved_lots)
        .map(|((line, out), lots)| StockLine {
            item_id: line.item_id,
            warehouse_id: to,
            qty: line.qty,
            cost: Some(Cost::Total(-out.value)),
            source_line_id: Some(line.id),
            lots,
            hu_id: hus.get(&line.id).and_then(|h| h.to_hu_id),
            cost_object_id: None,
        })
        .collect();
    let arrived = erpcraft_stock::post(ctx, &posting, &ins, CONTEXT).await?;

    // The general ledger: as for a stock transfer, line by line.
    let places = erpcraft_stock::locations(&mut *ctx.conn, [from, to]).await?;
    let mut gl = vec![];
    for (out, arrived) in left.iter().zip(&arrived) {
        let item = out.item_id;
        let value = -out.value;
        let leaves = inventory_account(ctx, doc, item, from).await?;
        let arrives = inventory_account(ctx, doc, item, to).await?;
        let from_scopes = places.scopes(from, Some(item));
        let to_scopes = places.scopes(to, Some(item));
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
        let variance = arrived.variance + arrived.std_variance;
        let source = out.source_line_id;
        if leaves != arrives || leaves_dims != arrives_dims {
            gl.extend(signed(arrives, arrived.value, source).map(|l| l.about(&to_scopes)));
            gl.extend(signed(leaves, -value, source).map(|l| l.about(&from_scopes)));
        } else {
            gl.extend(signed(arrives, -variance, source).map(|l| l.about(&to_scopes)));
        }
        if !variance.is_zero() {
            let account = variance_account(ctx, doc, item, to).await?;
            gl.extend(signed(account, variance, source).map(|l| l.about(&to_scopes)));
        }
    }
    if !gl.is_empty() {
        erpcraft_gl::post(ctx, &posting, &gl).await?;
    }
    Ok(())
}

/// Make the movement document and post it.
async fn make(
    ctx: &mut Ctx<'_>,
    root: &Hu,
    operation: &str,
    to: Uuid,
    lines: Vec<Value>,
    doc_date: Option<NaiveDate>,
) -> Result<HuMovementOutput> {
    let view = document::create(
        ctx,
        document::NewDocument {
            doc_type: HU_MOVEMENT.into(),
            company_id: root.company_id,
            doc_date: doc_date.unwrap_or_else(|| erpcraft_kernel::Utc::now().date_naive()),
            memo: None,
            body: json!({
                "operation": operation,
                "from_warehouse_id": root.warehouse_id,
                "to_warehouse_id": to,
                "hu_id": root.id,
                "lines": lines,
            }),
        },
    )
    .await?;
    let mut doc = document::lock(ctx, HU_MOVEMENT, view.header.id, "post").await?;
    post(ctx, &mut doc).await?;
    document::transition(ctx, &mut doc, "posted").await?;
    let document = document::view(ctx, doc).await?;
    let hu = hu::load(&mut *ctx.conn, &[root.id]).await?.remove(0);
    Ok(HuMovementOutput { hu, document })
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct HuMovementOutput {
    /// The handling unit as it is now.
    hu: Hu,
    /// The posted movement document.
    document: DocumentView,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoodsLine {
    /// The item.
    item_id: Uuid,
    /// How much, in the item's stock unit, above zero.
    qty: Decimal,
    /// For a tracked item: the lots, as a document line names them. Left
    /// out when taken from a handling unit: its lots are used, first
    /// expiring first.
    #[serde(default)]
    lots: Vec<LineLot>,
}

/// Lines of goods as the document takes them, with their HUs.
fn goods_lines(goods: &[GoodsLine], hu_id: Option<Uuid>, to_hu_id: Option<Uuid>) -> Vec<Value> {
    goods
        .iter()
        .map(|g| {
            json!({ "item_id": g.item_id, "qty": g.qty, "lots": g.lots,
                    "hu_id": hu_id, "to_hu_id": to_hu_id })
        })
        .collect()
}

/// Lines for everything the HUs hold, each out of and into its own HU, or
/// into `into` when given.
async fn all_of(
    conn: &mut PgConnection,
    hu_ids: &[Uuid],
    into: Option<Option<Uuid>>,
) -> Result<Vec<Value>> {
    let contents = hu::contents(conn, hu_ids).await?;
    Ok(contents
        .iter()
        .map(|c| {
            let lots: Vec<Value> = c
                .lot
                .iter()
                .map(|lot| json!({ "lot": lot, "qty": c.qty }))
                .collect();
            json!({ "item_id": c.item_id, "qty": c.qty, "lots": lots, "hu_id": c.hu_id,
                    "to_hu_id": into.unwrap_or(Some(c.hu_id)) })
        })
        .collect())
}

/// Lots left out of lines taken from an HU: taken from what it holds.
async fn with_lots(conn: &mut PgConnection, hu_id: Uuid, goods: &mut [GoodsLine]) -> Result<()> {
    for g in goods.iter_mut() {
        g.lots = hu::default_lots(conn, Some(hu_id), g.item_id, g.qty, &g.lots).await?;
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PackInput {
    /// The handling unit the goods go into.
    hu_id: Uuid,
    /// The handling unit they come out of, in the same warehouse (to split
    /// or merge). Empty: loose goods.
    from_hu_id: Option<Uuid>,
    /// What goes in. Left out with from_hu_id: everything it holds, and the
    /// handling units inside it are put in too (a merge).
    #[serde(default)]
    lines: Vec<GoodsLine>,
    /// Date of the movement. Today when omitted.
    doc_date: Option<NaiveDate>,
}

pub(crate) struct Pack;

#[async_trait]
impl Command for Pack {
    type Input = PackInput;
    type Output = HuMovementOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hu.pack",
            "Pack goods into a handling unit, in its warehouse: loose goods, or goods out of \
             another handling unit there (from_hu_id) to split it; with from_hu_id and no lines, \
             everything in it and the handling units inside it go over (a merge). Posts a \
             handling unit movement; value does not change. Goods packed in a handling unit \
             leave only by naming it.",
        )
        .permission("stock_hu_movement:post")
        .creates(HU_MOVEMENT)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, mut input: PackInput) -> Result<HuMovementOutput> {
        let target = hu::load_for(ctx, input.hu_id, "stock_hu_movement:post").await?;
        let lines = match input.from_hu_id {
            Some(from) => {
                if from == target.id {
                    return Err(
                        Error::validation("goods go from one handling unit into another")
                            .with_field("from_hu_id"),
                    );
                }
                let source = hu::load_for(ctx, from, "stock_hu:read").await?;
                if source.company_id != target.company_id
                    || source.warehouse_id != target.warehouse_id
                {
                    return Err(Error::validation(
                        "the two handling units must be in the same warehouse",
                    )
                    .with_field("from_hu_id"));
                }
                if input.lines.is_empty() {
                    // A merge: the HUs inside go over as they are, keeping
                    // the hold of the one they leave or asking first.
                    let inside: Vec<Uuid> = sqlx::query_scalar(
                        "SELECT id FROM stock_hu WHERE parent_id = $1 ORDER BY id",
                    )
                    .bind(from)
                    .fetch_all(&mut *ctx.conn)
                    .await?;
                    for child in inside {
                        lot_status::ask_renest(
                            ctx,
                            target.company_id,
                            child,
                            Some(target.id),
                            "pack",
                        )
                        .await?;
                    }
                    sqlx::query("UPDATE stock_hu SET parent_id = $2 WHERE parent_id = $1")
                        .bind(from)
                        .bind(target.id)
                        .execute(&mut *ctx.conn)
                        .await?;
                    all_of(&mut *ctx.conn, &[from], Some(Some(target.id))).await?
                } else {
                    with_lots(&mut *ctx.conn, from, &mut input.lines).await?;
                    goods_lines(&input.lines, Some(from), Some(target.id))
                }
            }
            None => {
                if input.lines.is_empty() {
                    return Err(Error::validation("say what goes into the handling unit")
                        .with_field("lines"));
                }
                goods_lines(&input.lines, None, Some(target.id))
            }
        };
        if lines.is_empty() {
            return Err(Error::validation("there is nothing to pack"));
        }
        make(
            ctx,
            &target,
            "pack",
            target.warehouse_id,
            lines,
            input.doc_date,
        )
        .await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnpackInput {
    /// The handling unit the goods come out of.
    hu_id: Uuid,
    /// What comes out, as loose goods in its warehouse. Left out:
    /// everything it holds itself (the handling units inside it stay).
    #[serde(default)]
    lines: Vec<GoodsLine>,
    /// Date of the movement. Today when omitted.
    doc_date: Option<NaiveDate>,
}

pub(crate) struct Unpack;

#[async_trait]
impl Command for Unpack {
    type Input = UnpackInput;
    type Output = HuMovementOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hu.unpack",
            "Unpack goods out of a handling unit: they become loose goods in its warehouse. \
             With no lines, everything it holds itself comes out. Posts a handling unit \
             movement; value does not change.",
        )
        .permission("stock_hu_movement:post")
        .creates(HU_MOVEMENT)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, mut input: UnpackInput) -> Result<HuMovementOutput> {
        let source = hu::load_for(ctx, input.hu_id, "stock_hu_movement:post").await?;
        let lines = if input.lines.is_empty() {
            all_of(&mut *ctx.conn, &[source.id], Some(None)).await?
        } else {
            with_lots(&mut *ctx.conn, source.id, &mut input.lines).await?;
            goods_lines(&input.lines, Some(source.id), None)
        };
        if lines.is_empty() {
            return Err(Error::validation("the handling unit holds nothing"));
        }
        make(
            ctx,
            &source,
            "unpack",
            source.warehouse_id,
            lines,
            input.doc_date,
        )
        .await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveInput {
    /// The handling unit to move, with everything in it and the handling
    /// units inside it.
    hu_id: Uuid,
    /// The warehouse or location it goes to.
    to_warehouse_id: Uuid,
    /// Date of the movement. Today when omitted.
    doc_date: Option<NaiveDate>,
}

pub(crate) struct Move;

#[async_trait]
impl Command for Move {
    type Input = MoveInput;
    type Output = HuMovementOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hu.move",
            "Move a handling unit to another warehouse or location with everything in it and \
             in the handling units inside it, in one posted document: all of it leaves at its \
             average cost and arrives with that value; the general ledger hears of it as for a \
             stock transfer. It leaves the handling unit it sat in. Between sites the policy \
             stock_transfer.between_sites is asked.",
        )
        .permission("stock_hu_movement:post")
        .creates(HU_MOVEMENT)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: MoveInput) -> Result<HuMovementOutput> {
        let root = hu::load_for(ctx, input.hu_id, "stock_hu_movement:post").await?;
        if root.warehouse_id == input.to_warehouse_id {
            return Err(Error::validation(
                "the handling unit is in that warehouse already",
            ));
        }
        if !erpcraft_kernel::company::owns_all(
            &mut *ctx.conn,
            "warehouse",
            &[input.to_warehouse_id],
            root.company_id,
        )
        .await?
        {
            return Err(
                Error::validation("the warehouse is not one of the company's")
                    .with_field("to_warehouse_id"),
            );
        }
        // The tree is locked, so nothing is packed into it meanwhile: from
        // the inside out, as a movement out of an HU locks it and then the
        // HUs it sits in.
        let tree = hu::tree(&mut *ctx.conn, root.id).await?;
        for id in tree.iter().rev() {
            sqlx::query("SELECT 1 FROM stock_hu WHERE id = $1 FOR UPDATE")
                .bind(id)
                .execute(&mut *ctx.conn)
                .await?;
        }
        let lines = all_of(&mut *ctx.conn, &tree, None).await?;
        make(
            ctx,
            &root,
            "move",
            input.to_warehouse_id,
            lines,
            input.doc_date,
        )
        .await
    }
}
