//! Moving an asset to another class: its cost and accumulated depreciation
//! (or, under construction, what it collected) leave the old class's
//! accounts for the new class's, and it is depreciated as before.

use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, Result, StateMeta, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::construction::{construction_value, on_object};
use crate::plan::month_end;
use crate::{
    ACCUMULATED, ASSET_COST, CONSTRUCTION, account, allow_rewrite, book, load_asset, settings,
};

pub(crate) const ASSET_TRANSFER: &str = "asset_transfer";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    asset_id: Uuid,
    to_class_id: Uuid,
    #[serde(default)]
    #[allow(dead_code)]
    from_class_id: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    cost: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    accumulated: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    construction: Option<Value>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Header {
    asset_id: Uuid,
    to_class_id: Uuid,
    from_class_id: Option<Uuid>,
    cost: Option<Decimal>,
    accumulated: Option<Decimal>,
    construction: Option<Decimal>,
}

async fn load_header(conn: &mut PgConnection, document_id: Uuid) -> Result<Header> {
    sqlx::query_as(
        "SELECT asset_id, to_class_id, from_class_id, cost, accumulated, construction
         FROM asset_transfer WHERE document_id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| Error::not_found(ASSET_TRANSFER))
}

pub(crate) struct Transfer;

#[async_trait]
impl DocumentHandler for Transfer {
    fn meta(&self) -> DocTypeMeta {
        let money = |name: &str, label: &str| {
            FieldMeta::new(name, label, FieldType::Decimal)
                .money()
                .readonly()
        };
        DocTypeMeta {
            name: ASSET_TRANSFER.into(),
            module: String::new(),
            label: "Asset transfer".into(),
            number_prefix: "ATR".into(),
            fields: vec![
                FieldMeta::new("asset_id", "Asset", FieldType::link("asset"))
                    .required()
                    .help("Moved to the other class on the document date."),
                FieldMeta::new("to_class_id", "To class", FieldType::link("asset_class"))
                    .required(),
                FieldMeta::new(
                    "from_class_id",
                    "From class",
                    FieldType::link("asset_class"),
                )
                .readonly(),
                money("cost", "Cost moved"),
                money("accumulated", "Accumulated depreciation moved"),
                money("construction", "Value under construction moved"),
            ],
            collections: vec![],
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
                FieldMeta::new("asset_id", "Asset", FieldType::link("asset")).readonly(),
                FieldMeta::new("to_class_id", "To class", FieldType::link("asset_class"))
                    .readonly(),
            ],
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "asset transfer body")?;
        let asset = load_asset(&mut *ctx.conn, body.asset_id, false)
            .await
            .map_err(|_| Error::field("asset_id", "must be an asset"))?;
        if asset.company_id != doc.company_id {
            return Err(Error::field(
                "asset_id",
                "must be an asset of the document's company",
            ));
        }
        let ok: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM asset_class WHERE id = $1 AND company_id = $2)",
        )
        .bind(body.to_class_id)
        .bind(doc.company_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if !ok {
            return Err(Error::field(
                "to_class_id",
                "must be an asset class of the document's company",
            ));
        }
        sqlx::query(
            "INSERT INTO asset_transfer (document_id, asset_id, to_class_id) VALUES ($1, $2, $3)
             ON CONFLICT (document_id) DO UPDATE SET asset_id = EXCLUDED.asset_id,
                 to_class_id = EXCLUDED.to_class_id",
        )
        .bind(doc.id)
        .bind(body.asset_id)
        .bind(body.to_class_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(())
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        match load_header(&mut *conn, doc.id).await {
            Ok(header) => serde_json::to_value(header).map_err(Error::internal),
            Err(_) => Ok(json!({})),
        }
    }

    async fn summary(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let Ok(header) = load_header(&mut *conn, doc.id).await else {
            return Ok(json!({}));
        };
        Ok(json!({ "asset_id": header.asset_id, "to_class_id": header.to_class_id }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdInput {
    /// Asset transfer id.
    id: Uuid,
}

pub(crate) struct Post;

#[async_trait]
impl Command for Post {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "asset_transfer.post",
            "Move an asset to another class on the document date, such as from a class of \
             assets being developed to one of assets in use: its cost and accumulated \
             depreciation leave the old class's asset_cost and accumulated_depreciation \
             accounts for the new class's (under construction: what it collected leaves the \
             old asset_under_construction account for the new one). Its depreciation goes on as \
             before; revise the estimate to change it. The asset must be depreciated up to the \
             date and not beyond it. Posting a posted transfer returns it unchanged.",
        )
        .permission("asset_transfer:post")
        .label("Post")
        .from_states(&["draft"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, ASSET_TRANSFER, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} asset transfer cannot be posted",
                doc.status
            )));
        }
        let header = load_header(&mut *ctx.conn, doc.id).await?;
        let asset = load_asset(&mut *ctx.conn, header.asset_id, true).await?;
        ctx.touch("asset", asset.id);
        let date = doc.doc_date;
        if asset.status == "disposed" {
            return Err(Error::state(format!("asset {} is disposed of", asset.code)));
        }
        if asset.class_id == header.to_class_id {
            return Err(Error::field("to_class_id", "is the asset's class already"));
        }
        let (company, from, to) = (asset.company_id, asset.class_id, header.to_class_id);
        let memo = format!("Transfer of {} {}", asset.code, asset.name);
        let mut gl = Vec::new();
        let mut moved = (None, None, None);
        if asset.status == "under_construction" {
            let cost_object = asset
                .cost_object_id
                .ok_or_else(|| Error::internal("under construction without a cost object"))?;
            let last: Option<chrono::NaiveDate> = sqlx::query_scalar(
                "SELECT max(through) FROM asset_cost_sweep WHERE asset_id = $1 AND NOT reversed",
            )
            .bind(asset.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if let Some(last) = last
                && last > date
            {
                return Err(Error::field(
                    "doc_date",
                    format!("is before {last}, up to which the asset's costs were moved"),
                ));
            }
            let old = account(&mut *ctx.conn, company, CONSTRUCTION, from).await?;
            let new = account(&mut *ctx.conn, company, CONSTRUCTION, to).await?;
            let value = construction_value(&mut *ctx.conn, company, old, cost_object, date).await?;
            if old != new && !value.is_zero() {
                gl.push(on_object(&asset, old, -value, &memo));
                gl.push(on_object(&asset, new, value, &memo));
            }
            moved.2 = Some(value);
        } else if asset.cost.is_some() {
            if asset.recorded_on.is_some_and(|d| d > date) {
                return Err(Error::field(
                    "doc_date",
                    "must not be before the asset is in the books",
                ));
            }
            let latest: Option<chrono::NaiveDate> = sqlx::query_scalar(
                "SELECT max(month) FROM asset_depreciation WHERE asset_id = $1 AND NOT reversed",
            )
            .bind(asset.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if let Some(month) = latest
                && month_end(month) > date
            {
                return Err(Error::field(
                    "doc_date",
                    format!(
                        "is before {}, up to which the asset is depreciated",
                        month_end(month)
                    ),
                ));
            }
            let settings = settings(&mut *ctx.conn, company).await?;
            let places =
                erpcraft_kernel::company::currency_decimals(&mut *ctx.conn, company).await?;
            let due = crate::due(&mut *ctx.conn, &asset, &settings, places, date).await?;
            if let Some((month, _)) = due.first() {
                return Err(Error::state(format!(
                    "the asset's depreciation for {} is not posted yet: depreciate up to the \
                     transfer first",
                    month_end(*month)
                )));
            }
            let (cost, accumulated) = book(&mut *ctx.conn, &asset, &settings, places).await?;
            for (purpose, amount) in [(ASSET_COST, cost), (ACCUMULATED, -accumulated)] {
                let old = account(&mut *ctx.conn, company, purpose, from).await?;
                let new = account(&mut *ctx.conn, company, purpose, to).await?;
                if old != new && !amount.is_zero() {
                    gl.push(on_object(&asset, old, -amount, &memo));
                    gl.push(on_object(&asset, new, amount, &memo));
                }
            }
            moved.0 = Some(cost);
            moved.1 = Some(accumulated);
        }
        if !gl.is_empty() {
            let posting = document::create_posting(ctx, &doc, date, Some(memo)).await?;
            erpcraft_gl::post(ctx, &posting, &gl).await?;
        }
        sqlx::query(
            "UPDATE asset_transfer SET from_class_id = $2, cost = $3, accumulated = $4,
                 construction = $5
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(from)
        .bind(moved.0)
        .bind(moved.1)
        .bind(moved.2)
        .execute(&mut *ctx.conn)
        .await?;
        allow_rewrite(&mut *ctx.conn, asset.id).await?;
        sqlx::query("UPDATE asset SET class_id = $2 WHERE id = $1")
            .bind(asset.id)
            .bind(to)
            .execute(&mut *ctx.conn)
            .await?;
        document::transition(ctx, &mut doc, "posted").await?;
        document::view(ctx, doc).await
    }
}

pub(crate) struct Reverse;

#[async_trait]
impl Command for Reverse {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "asset_transfer.reverse",
            "Reverse a posted asset transfer exactly, on its own date: the asset is back in its \
             old class with its balances. Only the asset's latest transfer, and not once the \
             asset has been depreciated, had costs moved, been revised or been disposed of (in \
             whole or in part) on or after the transfer's date.",
        )
        .permission("asset_transfer:reverse")
        .label("Reverse")
        .from_states(&["posted"])
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, ASSET_TRANSFER, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} asset transfer cannot be reversed",
                doc.status
            )));
        }
        let header = load_header(&mut *ctx.conn, doc.id).await?;
        let asset = load_asset(&mut *ctx.conn, header.asset_id, true).await?;
        ctx.touch("asset", asset.id);
        let from = header
            .from_class_id
            .ok_or_else(|| Error::internal("a posted transfer without its class"))?;
        // What followed the transfer: on a later day, or posted after it
        // on the same day (a posted document changes no more, so its
        // updated_at is when it was posted).
        let since: bool = sqlx::query_scalar(
            "SELECT $2 <> (SELECT class_id FROM asset WHERE id = $1)
                 OR EXISTS (SELECT 1 FROM asset_depreciation
                            WHERE asset_id = $1 AND NOT reversed
                              AND (month + interval '1 month')::date > $3::date + 1)
                 OR EXISTS (SELECT 1 FROM asset_cost_sweep
                            WHERE asset_id = $1 AND NOT reversed AND through > $3)
                 OR EXISTS (SELECT 1 FROM asset_disposal x JOIN document d ON d.id = x.document_id
                            WHERE x.asset_id = $1 AND d.status = 'posted'
                              AND (d.doc_date > $3 OR (d.doc_date = $3 AND d.updated_at > t.at)))
                 OR EXISTS (SELECT 1 FROM asset_revision
                            WHERE asset_id = $1 AND NOT reversed AND created_at > t.at)
             FROM (SELECT updated_at AS at FROM document WHERE id = $4) t",
        )
        .bind(asset.id)
        .bind(header.to_class_id)
        .bind(doc.doc_date)
        .bind(doc.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if since || asset.status == "disposed" {
            return Err(Error::state(format!(
                "asset {} has been depreciated, had costs moved, revised, transferred again or \
                 disposed of since: reverse that first",
                asset.code
            )));
        }
        if let Some(original) = document::postings_for(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .find(|p| p.reverses_id.is_none())
        {
            let memo = doc.number.as_ref().map(|n| format!("Reversal of {n}"));
            document::reverse_posting(ctx, original.id, None, memo).await?;
        }
        allow_rewrite(&mut *ctx.conn, asset.id).await?;
        sqlx::query("UPDATE asset SET class_id = $2 WHERE id = $1")
            .bind(asset.id)
            .bind(from)
            .execute(&mut *ctx.conn)
            .await?;
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}
