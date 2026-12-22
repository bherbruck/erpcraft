//! Stock consumption (inventory migration 10): goods issued from stock and
//! used up, each line for its own cost object and charged to its own
//! account.
//!
//! A line names an item, the warehouse (and lots or handling unit) it
//! comes out of, the quantity, the cost object it is used for (a dimension
//! value: a job, a project, a batch, a work order, something being built)
//! and, if it is not the document's, the account it is charged to: an
//! expense, or an account that collects the cost of something under
//! construction. Lines with neither take the account rule
//! `stock_consumption`, asked about the cost object, the item and the
//! warehouse in that order.
//!
//! Posting issues the goods at the cost the stock ledger gives them, as
//! any issue: held, rejected, expired or unusable goods are asked of the
//! policy `stock.status_issue` with the context `consumption`, and stock
//! below zero of `stock.negative`. Each line's charge carries its cost
//! object as a stated dimension value, so the cost object's report
//! (`gl.cost_objects`) shows what it used.
//!
//! A system that drafts these documents (one a day from records kept
//! elsewhere) sends `$external_key` with `document.create`, or puts the
//! record's key in `source_key`: one document per key and company.

use std::collections::HashMap;

use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    PgConnection, Result, StateMeta, async_trait, company,
};
use erpcraft_stock::{LineLot, StockLine, lots};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    PostInput, check_cost_objects, cost_objects_of, factor_field, line_units, signed, uom_field,
};

pub(crate) const STOCK_CONSUMPTION: &str = "stock_consumption";
/// The account purpose of goods consumed, when neither the line nor the
/// document names an account.
pub const CONSUMPTION_ACCOUNT: &str = "stock_consumption";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    account_id: Option<Uuid>,
    source_key: Option<String>,
    #[serde(default)]
    lines: Vec<LineInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    id: Option<Uuid>,
    item_id: Uuid,
    warehouse_id: Uuid,
    /// In the line's unit, more than zero.
    qty: Decimal,
    uom: Option<String>,
    #[serde(default)]
    lots: Vec<LineLot>,
    cost_object_id: Option<Uuid>,
    account_id: Option<Uuid>,
    hu_id: Option<Uuid>,
}

#[derive(Debug, sqlx::FromRow)]
struct Line {
    id: Uuid,
    line_no: i32,
    item_id: Uuid,
    warehouse_id: Uuid,
    qty: Decimal,
    uom: Option<String>,
    factor: Decimal,
    cost_object_id: Option<Uuid>,
    account_id: Option<Uuid>,
}

async fn load_header(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<(Option<Uuid>, Option<String>)> {
    let header: Option<(Option<Uuid>, Option<String>)> = sqlx::query_as(
        "SELECT account_id, source_key FROM stock_consumption WHERE document_id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(header.unwrap_or_default())
}

async fn load_lines(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Line>> {
    Ok(sqlx::query_as(
        "SELECT id, line_no, item_id, warehouse_id, qty, uom, factor, cost_object_id, account_id
         FROM stock_consumption_line WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?)
}

pub(crate) struct StockConsumption;

#[async_trait]
impl DocumentHandler for StockConsumption {
    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: STOCK_CONSUMPTION.into(),
            module: String::new(),
            label: "Stock consumption".into(),
            number_prefix: "SC".into(),
            fields: vec![
                FieldMeta::new("account_id", "Charge to", FieldType::link("account")).help(
                    "The account lines without their own are charged to: an expense, or an \
                     account collecting the cost of something being built. Empty: the account \
                     rule stock_consumption.",
                ),
                FieldMeta::new("source_key", "Source", FieldType::Text).help(
                    "The key of what the document was drafted from, such as a daily record \
                     kept elsewhere. One document per key in the company.",
                ),
            ],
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
                        .required()
                        .help("What was used, more than zero."),
                    uom_field(),
                    factor_field(),
                    lots::field(),
                    erpcraft_gl::cost_object_field(),
                    FieldMeta::new("account_id", "Charge to", FieldType::link("account"))
                        .help("The account this line is charged to, if not the document's."),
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
                    .help("Known once posted: the value of the goods used."),
            ],
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "stock consumption body")?;
        for (index, line) in body.lines.iter().enumerate() {
            if line.qty <= Decimal::ZERO {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("qty"),
                    "the quantity used must be more than zero",
                ));
            }
            lots::check("lines", index + 1, &line.lots)?;
        }
        let source_key = body
            .source_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_owned);
        if source_key.as_ref().is_some_and(|k| k.chars().count() > 200) {
            return Err(
                Error::validation("the source key is longer than 200 characters")
                    .with_field("source_key"),
            );
        }
        if let Some(key) = &source_key {
            // Two drafts of one key at once: the second waits, then sees
            // the first.
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("stock_consumption:{}:{key}", doc.company_id))
                .execute(&mut *ctx.conn)
                .await?;
            let other: Option<Uuid> = sqlx::query_scalar(
                "SELECT document_id FROM stock_consumption
                 WHERE company_id = $1 AND source_key = $2 AND document_id <> $3",
            )
            .bind(doc.company_id)
            .bind(key)
            .bind(doc.id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            if other.is_some() {
                return Err(Error::conflict(format!(
                    "a stock consumption with the source key '{key}' already exists"
                ))
                .with_field("source_key"));
            }
        }
        let units = line_units(
            &mut *ctx.conn,
            "stock_consumption_line",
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
        if let Some(account) = body.account_id
            && let Some(refusal) =
                erpcraft_gl::line_account_refusal(&mut *ctx.conn, doc.company_id, account).await?
        {
            return Err(Error::validation(refusal).with_field("account_id"));
        }
        for (index, line) in body.lines.iter().enumerate() {
            if let Some(account) = line.account_id
                && let Some(refusal) =
                    erpcraft_gl::line_account_refusal(&mut *ctx.conn, doc.company_id, account)
                        .await?
            {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("account_id"),
                    &refusal,
                ));
            }
        }
        check_cost_objects(
            ctx,
            doc,
            body.lines.iter().map(|l| l.cost_object_id).collect(),
        )
        .await?;

        sqlx::query(
            "INSERT INTO stock_consumption (document_id, company_id, account_id, source_key)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (document_id) DO UPDATE SET
                account_id = EXCLUDED.account_id, source_key = EXCLUDED.source_key",
        )
        .bind(doc.id)
        .bind(doc.company_id)
        .bind(body.account_id)
        .bind(&source_key)
        .execute(&mut *ctx.conn)
        .await?;
        let ids = document::line_ids(
            &mut *ctx.conn,
            "stock_consumption_line",
            doc.id,
            body.lines.iter().map(|l| l.id),
        )
        .await?;
        sqlx::query("DELETE FROM stock_consumption_line WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        if !body.lines.is_empty() {
            let line_nos: Vec<i32> = (1..=body.lines.len() as i32).collect();
            sqlx::query(
                "INSERT INTO stock_consumption_line (id, document_id, line_no, item_id,
                    warehouse_id, qty, uom, factor, cost_object_id, account_id)
                 SELECT r.id, $1, r.line_no, r.item_id, r.warehouse_id, r.qty, r.uom, r.factor,
                    r.cost_object_id, r.account_id
                 FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::uuid[], $6::numeric[],
                             $7::text[], $8::numeric[], $9::uuid[], $10::uuid[])
                    AS r (id, line_no, item_id, warehouse_id, qty, uom, factor, cost_object_id,
                          account_id)",
            )
            .bind(doc.id)
            .bind(&ids)
            .bind(&line_nos)
            .bind(body.lines.iter().map(|l| l.item_id).collect::<Vec<_>>())
            .bind(
                body.lines
                    .iter()
                    .map(|l| l.warehouse_id)
                    .collect::<Vec<_>>(),
            )
            .bind(units.iter().map(|u| u.stock_qty).collect::<Vec<_>>())
            .bind(units.iter().map(|u| u.uom.clone()).collect::<Vec<_>>())
            .bind(units.iter().map(|u| u.factor).collect::<Vec<_>>())
            .bind(
                body.lines
                    .iter()
                    .map(|l| l.cost_object_id)
                    .collect::<Vec<_>>(),
            )
            .bind(body.lines.iter().map(|l| l.account_id).collect::<Vec<_>>())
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

    async fn summary(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let moved = erpcraft_stock::value_moved(conn, doc.id).await?;
        Ok(json!({ "total_value": moved.map(|(added, removed)| removed - added) }))
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let (account_id, source_key) = load_header(conn, doc.id).await?;
        let lines: Vec<Value> = load_lines(conn, doc.id)
            .await?
            .iter()
            .map(|l| {
                json!({
                    "id": l.id,
                    "line_no": l.line_no,
                    "item_id": l.item_id,
                    "warehouse_id": l.warehouse_id,
                    "qty": erpcraft_stock::units::from_stock(l.qty, l.factor),
                    "uom": l.uom,
                    "factor": l.factor,
                    "cost_object_id": l.cost_object_id,
                    "account_id": l.account_id,
                })
            })
            .collect();
        let mut body = json!({
            "account_id": account_id,
            "source_key": source_key,
            "lines": lines,
        });
        lots::attach(conn, doc.id, &mut body, "lines").await?;
        erpcraft_stock::hu::attach(conn, doc.id, &mut body, "lines", false).await?;
        Ok(body)
    }
}

pub(crate) struct PostConsumption;

#[async_trait]
impl Command for PostConsumption {
    type Input = PostInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_consumption.post",
            "Post a draft stock consumption: each line's goods leave stock at the cost the \
             stock ledger gives them, and that value is charged to the line's account (else \
             the document's, else the account rule stock_consumption for the line's cost \
             object, item or warehouse) with the line's cost object as a dimension value, \
             against the inventory account. Goods held, rejected, expired or in a warehouse \
             that is not usable are asked of the policy stock.status_issue (context \
             consumption). Posting a consumption that is already posted returns it unchanged.",
        )
        .from_states(&["draft"])
        .permission("stock_consumption:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, STOCK_CONSUMPTION, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} stock consumption cannot be posted",
                doc.status
            )));
        }
        let (header_account, _) = load_header(&mut *ctx.conn, doc.id).await?;
        let lines = load_lines(&mut *ctx.conn, doc.id).await?;
        if lines.is_empty() {
            return Err(Error::validation(
                "a stock consumption needs at least one line",
            ));
        }
        // Every account first, so that a missing rule refuses before any
        // stock moves.
        let mut charge_to: HashMap<Uuid, Uuid> = HashMap::new();
        for line in &lines {
            let account = match line.account_id.or(header_account) {
                Some(account) => account,
                None => {
                    let mut scopes = vec![];
                    if let Some(value) = line.cost_object_id {
                        scopes.push(("dimension_value", value));
                    }
                    scopes.push(("item", line.item_id));
                    scopes.push(("warehouse", line.warehouse_id));
                    erpcraft_gl::account_for(
                        &mut *ctx.conn,
                        doc.company_id,
                        CONSUMPTION_ACCOUNT,
                        &scopes,
                    )
                    .await?
                }
            };
            charge_to.insert(line.id, account);
        }

        let named = lots::of_document(&mut *ctx.conn, doc.id).await?;
        let hus = erpcraft_stock::hu::of_document(&mut *ctx.conn, doc.id).await?;
        let mut movements = vec![];
        for line in &lines {
            let hu_id = hus.get(&line.id).and_then(|h| h.hu_id);
            let given = erpcraft_stock::hu::default_lots(
                &mut *ctx.conn,
                hu_id,
                line.item_id,
                -line.qty,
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
            movements.push(StockLine {
                item_id: line.item_id,
                warehouse_id: line.warehouse_id,
                qty: -line.qty,
                cost: None,
                source_line_id: Some(line.id),
                lots,
                hu_id,
                cost_object_id: line.cost_object_id,
            });
        }

        let posting = document::create_posting(ctx, &doc, doc.doc_date, doc.memo.clone()).await?;
        let entries = erpcraft_stock::post(ctx, &posting, &movements, "consumption").await?;
        let mut gl = vec![];
        for entry in &entries {
            if !entry.value.is_zero() {
                let inventory =
                    crate::inventory_account(ctx, &doc, entry.item_id, entry.warehouse_id).await?;
                gl.extend(signed(inventory, entry.value, entry.source_line_id));
            }
            let account = entry
                .source_line_id
                .and_then(|id| charge_to.get(&id).copied())
                .ok_or_else(|| Error::internal("a consumption entry without its line"))?;
            gl.extend(signed(account, -entry.cost(), entry.source_line_id));
            let difference = entry.variance + entry.std_variance;
            if !difference.is_zero() {
                let variance =
                    crate::variance_account(ctx, &doc, entry.item_id, entry.warehouse_id).await?;
                gl.extend(signed(variance, difference, entry.source_line_id));
            }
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
