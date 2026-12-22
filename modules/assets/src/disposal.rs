//! Selling or scrapping an asset: depreciated up to the day, then taken out
//! of the books, the proceeds booked and the gain or loss with them.
//!
//! A disposal may take some of the units of a group (`quantity`): their
//! share of the cost and accumulated depreciation leaves the books, and the
//! units that stay are depreciated from then on over what is left (a
//! revision). An asset under construction can be disposed of too, with what
//! it collected. With a customer, posting drafts the sales invoice for the
//! proceeds when a module that keeps sales invoices is installed.

use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, Result, StateMeta, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::construction::{construction_value, on_object};
use crate::estimate::{self, NewRevision};
use crate::plan::{first_of, month_end, next_month};
use crate::{
    ACCUMULATED, ASSET_COST, Asset, CONSTRUCTION, EXPENSE, GAIN, LOSS, account, book, current,
    load_asset, settings, status_of,
};

/// The command a sales module publishes for its invoices: present when one
/// is installed.
const SALES_INVOICE_POST: &str = "sales_invoice.post";
const SALES_INVOICE: &str = "sales_invoice";

pub(crate) const ASSET_DISPOSAL: &str = "asset_disposal";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    asset_id: Uuid,
    #[serde(default)]
    proceeds: Decimal,
    proceeds_account_id: Option<Uuid>,
    #[serde(default)]
    quantity: Option<Decimal>,
    #[serde(default)]
    customer_id: Option<Uuid>,
    #[serde(default)]
    tax_code_id: Option<Uuid>,
    // What a posted disposal came to: shown, not written.
    #[serde(default)]
    #[allow(dead_code)]
    partial: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    sales_invoice_id: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    depreciation: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    cost: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    accumulated: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    book_value: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    gain: Option<Value>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Header {
    asset_id: Uuid,
    proceeds: Decimal,
    proceeds_account_id: Option<Uuid>,
    depreciation: Option<Decimal>,
    cost: Option<Decimal>,
    accumulated: Option<Decimal>,
    book_value: Option<Decimal>,
    gain: Option<Decimal>,
    quantity: Option<Decimal>,
    partial: bool,
    customer_id: Option<Uuid>,
    tax_code_id: Option<Uuid>,
    sales_invoice_id: Option<Uuid>,
}

async fn load_header(conn: &mut PgConnection, document_id: Uuid) -> Result<Header> {
    sqlx::query_as(
        "SELECT asset_id, proceeds, proceeds_account_id, depreciation, cost, accumulated,
                book_value, gain, quantity, partial, customer_id, tax_code_id, sales_invoice_id
         FROM asset_disposal WHERE document_id = $1",
    )
    .bind(document_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| Error::not_found(ASSET_DISPOSAL))
}

pub(crate) struct Disposal;

#[async_trait]
impl DocumentHandler for Disposal {
    fn meta(&self) -> DocTypeMeta {
        let money = |name: &str, label: &str| {
            FieldMeta::new(name, label, FieldType::Decimal)
                .money()
                .readonly()
        };
        DocTypeMeta {
            name: ASSET_DISPOSAL.into(),
            module: String::new(),
            label: "Asset disposal".into(),
            number_prefix: "ADS".into(),
            fields: vec![
                FieldMeta::new("asset_id", "Asset", FieldType::link("asset"))
                    .required()
                    .help("Sold or scrapped on the document date."),
                FieldMeta::new("proceeds", "Proceeds", FieldType::Decimal)
                    .money()
                    .help("What it was sold for, in the accounting currency; 0 when scrapped."),
                FieldMeta::new(
                    "proceeds_account_id",
                    "Proceeds to",
                    FieldType::link("account"),
                )
                .help(
                    "A bank account, or a clearing account that a sales invoice to the buyer \
                     settles. Needed when there are proceeds.",
                ),
                FieldMeta::new("quantity", "Quantity", FieldType::Decimal)
                    .quantity()
                    .help(
                        "For a group of units: how many of them go. Their share of the cost and \
                         the depreciation leaves the books; the rest stay and are depreciated \
                         as before. All of them when left out.",
                    ),
                FieldMeta::new("customer_id", "Customer", FieldType::link("customer")).help(
                    "Who buys it: posting drafts a sales invoice to them for the proceeds, on \
                     the proceeds account, which the invoice then clears. Needs a module that \
                     keeps sales invoices.",
                ),
                FieldMeta::new("tax_code_id", "Tax code", FieldType::link("tax_code"))
                    .help("The tax code of the sales invoice drafted, if any."),
                FieldMeta::new("partial", "Some of the units", FieldType::Bool).readonly(),
                FieldMeta::new(
                    "sales_invoice_id",
                    "Sales invoice",
                    FieldType::document(SALES_INVOICE),
                )
                .readonly(),
                money("depreciation", "Depreciation to the date"),
                money("cost", "Cost removed"),
                money("accumulated", "Accumulated depreciation removed"),
                money("book_value", "Book value"),
                money("gain", "Gain (loss below zero)"),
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
                FieldMeta::new("proceeds", "Proceeds", FieldType::Decimal)
                    .money()
                    .readonly(),
                FieldMeta::new("gain", "Gain (loss below zero)", FieldType::Decimal)
                    .money()
                    .readonly(),
            ],
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "asset disposal body")?;
        let asset = load_asset(&mut *ctx.conn, body.asset_id, false)
            .await
            .map_err(|_| Error::field("asset_id", "must be an asset"))?;
        if asset.company_id != doc.company_id {
            return Err(Error::field(
                "asset_id",
                "must be an asset of the document's company",
            ));
        }
        if body.proceeds < Decimal::ZERO {
            return Err(Error::field("proceeds", "cannot be below zero"));
        }
        crate::check_places(&mut *ctx.conn, doc.company_id, "proceeds", body.proceeds).await?;
        if let Some(account_id) = body.proceeds_account_id {
            let ok: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM account WHERE id = $1 AND company_id = $2
                                AND NOT is_group)",
            )
            .bind(account_id)
            .bind(doc.company_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if !ok {
                return Err(Error::field(
                    "proceeds_account_id",
                    "must be an account of the company that can be posted to",
                ));
            }
        } else if !body.proceeds.is_zero() {
            return Err(Error::field(
                "proceeds_account_id",
                "is needed: say where the proceeds go",
            ));
        }
        if let Some(quantity) = body.quantity {
            let total = asset.quantity.unwrap_or(Decimal::ONE);
            if quantity <= Decimal::ZERO || quantity > total {
                return Err(Error::field(
                    "quantity",
                    format!(
                        "is more than zero and at most the asset's {}",
                        total.normalize()
                    ),
                ));
            }
        }
        if body.customer_id.is_some() && body.proceeds.is_zero() {
            return Err(Error::field(
                "customer_id",
                "is for a sale: give the proceeds the invoice is for",
            ));
        }
        sqlx::query(
            "INSERT INTO asset_disposal (document_id, asset_id, proceeds, proceeds_account_id,
                 quantity, customer_id, tax_code_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (document_id) DO UPDATE SET asset_id = EXCLUDED.asset_id,
                 proceeds = EXCLUDED.proceeds, proceeds_account_id = EXCLUDED.proceeds_account_id,
                 quantity = EXCLUDED.quantity, customer_id = EXCLUDED.customer_id,
                 tax_code_id = EXCLUDED.tax_code_id",
        )
        .bind(doc.id)
        .bind(body.asset_id)
        .bind(body.proceeds)
        .bind(body.proceeds_account_id)
        .bind(body.quantity)
        .bind(body.customer_id)
        .bind(body.tax_code_id)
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
        Ok(json!({ "asset_id": header.asset_id, "proceeds": header.proceeds, "gain": header.gain }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdInput {
    /// Asset disposal id.
    id: Uuid,
}

pub(crate) struct Post;

#[async_trait]
impl Command for Post {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "asset_disposal.post",
            "Sell or scrap an asset on the document date: it is depreciated first for every \
             month that ended by then and was not yet, then its cost and accumulated \
             depreciation leave the books, the proceeds go to the account named, and the \
             difference to the book value is a gain (asset_disposal_gain) or a loss \
             (asset_disposal_loss). With a quantity below the asset's, only those units go, at \
             their share of the cost and the depreciation; the rest are depreciated from then \
             on over what is left. An asset under construction leaves with what its \
             construction account holds on its cost object (its share, for some units). With \
             a customer, a draft sales invoice for the proceeds is made on the proceeds account \
             (when a module that keeps sales invoices is installed). Posting a posted disposal \
             returns it unchanged.",
        )
        .permission("asset_disposal:post")
        .label("Post")
        .from_states(&["draft"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, ASSET_DISPOSAL, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} asset disposal cannot be posted",
                doc.status
            )));
        }
        let header = load_header(&mut *ctx.conn, doc.id).await?;
        let asset = load_asset(&mut *ctx.conn, header.asset_id, true).await?;
        ctx.touch("asset", asset.id);
        let date = doc.doc_date;
        if asset.status == "disposed" {
            return Err(Error::state(format!(
                "asset {} was disposed of on {}",
                asset.code,
                asset.disposed_on.map(|d| d.to_string()).unwrap_or_default()
            )));
        }
        let total = asset.quantity.unwrap_or(Decimal::ONE);
        let quantity = header.quantity.unwrap_or(total);
        if quantity <= Decimal::ZERO || quantity > total {
            return Err(Error::field(
                "quantity",
                format!(
                    "is more than zero and at most the asset's {}",
                    total.normalize()
                ),
            ));
        }
        let partial = quantity < total;
        if header.customer_id.is_some() && !ctx.kernel.registry().has_command(SALES_INVOICE_POST) {
            return Err(Error::field(
                "customer_id",
                "no installed module keeps sales invoices: leave the customer out and invoice \
                 the buyer on the proceeds account",
            ));
        }
        let places =
            erpcraft_kernel::company::currency_decimals(&mut *ctx.conn, asset.company_id).await?;
        let share = |amount: Decimal| {
            if partial {
                erpcraft_kernel::round_money(amount * quantity / total, places)
            } else {
                amount
            }
        };
        let (company, class) = (asset.company_id, asset.class_id);
        let memo = format!("Disposal of {} {}", asset.code, asset.name);
        let mut gl = Vec::new();
        let mut months = Vec::new();
        let (depreciation, cost, accumulated);
        if asset.status == "under_construction" {
            let cost_object = asset
                .cost_object_id
                .ok_or_else(|| Error::internal("under construction without a cost object"))?;
            if asset.construction_from.is_some_and(|d| d > date) {
                return Err(Error::field(
                    "doc_date",
                    "must not be before the asset went under construction",
                ));
            }
            // The value is read on the date: costs a sweep after it moved
            // onto the construction account would stay there with nothing
            // under construction to carry them.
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
                    format!(
                        "is before {last}, up to which the asset's costs were moved: reverse \
                         that run first, or dispose of it later"
                    ),
                ));
            }
            let construction = account(&mut *ctx.conn, company, CONSTRUCTION, class).await?;
            let value =
                construction_value(&mut *ctx.conn, company, construction, cost_object, date)
                    .await?;
            depreciation = Decimal::ZERO;
            cost = share(value);
            accumulated = Decimal::ZERO;
            if !cost.is_zero() {
                gl.push(on_object(&asset, construction, -cost, &memo));
            }
        } else {
            let Some(recorded_on) = asset.recorded_on else {
                return Err(Error::state(format!(
                    "asset {} is not capitalised: delete it instead",
                    asset.code
                )));
            };
            if date < recorded_on {
                return Err(Error::field(
                    "doc_date",
                    format!("must not be before the asset is in the books, on {recorded_on}"),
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
                        "is before {}, up to which the asset is depreciated: reverse that run \
                         first, or dispose of it later",
                        month_end(month)
                    ),
                ));
            }
            let settings = settings(&mut *ctx.conn, company).await?;
            if partial
                && current(&mut *ctx.conn, &asset, &settings, places)
                    .await?
                    .is_none()
            {
                return Err(Error::state(format!(
                    "asset {} is not in service: put it in service before disposing of some of \
                     its units",
                    asset.code
                )));
            }
            months = crate::due(&mut *ctx.conn, &asset, &settings, places, date).await?;
            depreciation = months.iter().map(|(_, a)| *a).sum();
            let (whole_cost, before) = book(&mut *ctx.conn, &asset, &settings, places).await?;
            cost = share(whole_cost);
            accumulated = share(before + depreciation).min(cost);
            let cost_account = account(&mut *ctx.conn, company, ASSET_COST, class).await?;
            let accumulated_account = account(&mut *ctx.conn, company, ACCUMULATED, class).await?;
            if depreciation > Decimal::ZERO {
                let expense = account(&mut *ctx.conn, company, EXPENSE, class).await?;
                gl.push(on_object(&asset, expense, depreciation, &memo));
                gl.push(on_object(&asset, accumulated_account, -depreciation, &memo));
            }
            if accumulated > Decimal::ZERO {
                gl.push(on_object(&asset, accumulated_account, accumulated, &memo));
            }
            gl.push(on_object(&asset, cost_account, -cost, &memo));
        }
        let book_value = cost - accumulated;
        let gain = header.proceeds - book_value;
        if header.proceeds > Decimal::ZERO {
            let to = header
                .proceeds_account_id
                .ok_or_else(|| Error::internal("proceeds without an account"))?;
            gl.push(on_object(&asset, to, header.proceeds, &memo));
        }
        if gain > Decimal::ZERO {
            let to = account(&mut *ctx.conn, company, GAIN, class).await?;
            gl.push(on_object(&asset, to, -gain, &memo));
        } else if gain < Decimal::ZERO {
            let to = account(&mut *ctx.conn, company, LOSS, class).await?;
            gl.push(on_object(&asset, to, -gain, &memo));
        }
        if !gl.is_empty() {
            let posting = document::create_posting(ctx, &doc, date, Some(memo.clone())).await?;
            erpcraft_gl::post(ctx, &posting, &gl).await?;
        }
        crate::run::record(&mut *ctx.conn, &asset, doc.id, date, &months).await?;
        if partial && asset.status != "under_construction" {
            keep_the_rest(ctx, &asset, &doc, quantity, total, cost, accumulated).await?;
        }
        let invoice = match header.customer_id {
            Some(customer) => {
                Some(draft_invoice(ctx, &asset, &doc, &header, customer, quantity).await?)
            }
            None => None,
        };
        sqlx::query(
            "UPDATE asset_disposal SET depreciation = $2, cost = $3, accumulated = $4,
                 book_value = $5, gain = $6, partial = $7, sales_invoice_id = $8
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(depreciation)
        .bind(cost)
        .bind(accumulated)
        .bind(book_value)
        .bind(gain)
        .bind(partial)
        .bind(invoice)
        .execute(&mut *ctx.conn)
        .await?;
        if partial {
            sqlx::query("UPDATE asset SET quantity = quantity - $2 WHERE id = $1")
                .bind(asset.id)
                .bind(quantity)
                .execute(&mut *ctx.conn)
                .await?;
        } else {
            sqlx::query(
                "UPDATE asset SET status = 'disposed', disposed_on = $2, disposal_id = $3
                 WHERE id = $1",
            )
            .bind(asset.id)
            .bind(date)
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        }
        document::transition(ctx, &mut doc, "posted").await?;
        document::view(ctx, doc).await
    }
}

/// After some of the units of an asset in service went: the rest are
/// depreciated from the first month not depreciated on, over what is left
/// of the life or of the units (in proportion to the units that stay).
async fn keep_the_rest(
    ctx: &mut Ctx<'_>,
    asset: &Asset,
    doc: &Document,
    quantity: Decimal,
    total: Decimal,
    cost_out: Decimal,
    accumulated_out: Decimal,
) -> Result<()> {
    let settings = settings(&mut *ctx.conn, asset.company_id).await?;
    let places =
        erpcraft_kernel::company::currency_decimals(&mut *ctx.conn, asset.company_id).await?;
    let p = current(&mut *ctx.conn, asset, &settings, places)
        .await?
        .ok_or_else(|| Error::internal("a partial disposal of an asset not in service"))?;
    let month = first_of(doc.doc_date);
    let from_month = if month_end(doc.doc_date) == doc.doc_date {
        next_month(month)
    } else {
        month
    }
    .max(p.basis);
    let snap =
        estimate::snapshot(&mut *ctx.conn, asset, &settings, &p, from_month, "doc_date").await?;
    let stays = total - quantity;
    let cost = p.cost - cost_out;
    let accumulated = (snap.accumulated - accumulated_out).max(Decimal::ZERO);
    let salvage = (p.salvage - erpcraft_kernel::round_money(p.salvage * quantity / total, places))
        .min(cost - accumulated)
        .max(Decimal::ZERO);
    estimate::insert(
        ctx,
        asset,
        NewRevision {
            from_month,
            kind: "partial_disposal",
            document_id: Some(doc.id),
            reason: None,
            method: p.method,
            declining_rate: (p.method == crate::plan::Method::DecliningBalance)
                .then(|| p.rate * Decimal::from(100)),
            remaining_life: snap.remaining_life,
            remaining_units: (snap.remaining_units * stays / total).round_dp(6),
            salvage_value: salvage,
            cost_basis: cost,
            accumulated_basis: accumulated,
            quantity: Some(stays),
        },
    )
    .await
}

/// Draft the sales invoice for the proceeds, through the command every
/// document type is created by, as the person posting. The invoice's line
/// credits the proceeds account, which the disposal debited.
async fn draft_invoice(
    ctx: &mut Ctx<'_>,
    asset: &Asset,
    doc: &Document,
    header: &Header,
    customer: Uuid,
    quantity: Decimal,
) -> Result<Uuid> {
    let account_id = header
        .proceeds_account_id
        .ok_or_else(|| Error::field("proceeds_account_id", "is needed for the invoice"))?;
    let each = (header.proceeds / quantity).round_dp(6);
    let (qty, price) = if each * quantity == header.proceeds {
        (quantity, each)
    } else {
        (Decimal::ONE, header.proceeds)
    };
    let create = ctx
        .kernel
        .registry()
        .command("document.create")?
        .handler
        .clone();
    let invoice = create
        .run_json(
            ctx,
            json!({
                "doc_type": SALES_INVOICE,
                "company_id": doc.company_id,
                "doc_date": doc.doc_date,
                "memo": doc.number.as_ref().map(|n| format!("Sale of asset {} ({n})", asset.code)),
                "body": {
                    "customer_id": customer,
                    "lines": [{
                        "account_id": account_id,
                        "description": format!("{} {}", asset.code, asset.name),
                        "qty": qty.normalize(),
                        "unit_price": price.normalize(),
                        "tax_code_id": header.tax_code_id,
                    }],
                },
            }),
        )
        .await?;
    let id = invoice["id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| Error::internal("the sales invoice was not created"))?;
    document::link(ctx, doc.id, id, "invoice").await?;
    Ok(id)
}

pub(crate) struct Reverse;

#[async_trait]
impl Command for Reverse {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "asset_disposal.reverse",
            "Reverse a posted disposal exactly, on its own date: the asset (or the units that \
             went) is back in the books as it was, with the depreciation the disposal took \
             undone. A disposal of some units only while nothing was depreciated, revised or \
             transferred after it, nor the asset put in service since. The sales invoice it drafted is deleted while still a draft; a posted \
             one must be reversed first.",
        )
        .permission("asset_disposal:reverse")
        .label("Reverse")
        .from_states(&["posted"])
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, ASSET_DISPOSAL, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} asset disposal cannot be reversed",
                doc.status
            )));
        }
        let header = load_header(&mut *ctx.conn, doc.id).await?;
        let asset = load_asset(&mut *ctx.conn, header.asset_id, true).await?;
        ctx.touch("asset", asset.id);
        if let Some(invoice) = header.sales_invoice_id {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM document WHERE id = $1")
                    .bind(invoice)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            match status.as_deref() {
                Some("draft") => document::delete(ctx, SALES_INVOICE, invoice).await?,
                Some("reversed") | None => {}
                Some(_) => {
                    return Err(Error::state(
                        "the sales invoice for the proceeds is posted: reverse or credit it first",
                    ));
                }
            }
        }
        if header.partial {
            // A transfer after the disposal (a later day, or posted after
            // it on the same day) moved the balances the disposal left:
            // undoing the disposal under it would put the units' share
            // back on the old class's accounts.
            let transferred: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM asset_transfer t JOIN document d ON d.id = t.document_id
                                WHERE t.asset_id = $1 AND d.status = 'posted'
                                  AND (d.doc_date > $2 OR (d.doc_date = $2 AND d.updated_at >
                                       (SELECT updated_at FROM document WHERE id = $3))))",
            )
            .bind(asset.id)
            .bind(doc.doc_date)
            .bind(doc.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if transferred {
                return Err(Error::state(format!(
                    "asset {} has been transferred to another class since: reverse that first",
                    asset.code
                )));
            }
        }
        if header.partial {
            let revision: Option<(Uuid, chrono::NaiveDate, bool)> = sqlx::query_as(
                "SELECT r.id, r.from_month,
                        r.revision_no = (SELECT max(revision_no) FROM asset_revision
                                         WHERE asset_id = r.asset_id AND NOT reversed)
                 FROM asset_revision r WHERE r.document_id = $1 AND NOT r.reversed",
            )
            .bind(doc.id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            if let Some((id, from_month, last)) = revision {
                let later: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM asset_depreciation
                                    WHERE asset_id = $1 AND NOT reversed AND month >= $2)",
                )
                .bind(asset.id)
                .bind(from_month)
                .fetch_one(&mut *ctx.conn)
                .await?;
                if !last || later {
                    return Err(Error::state(format!(
                        "asset {} has been depreciated or revised since: reverse that first",
                        asset.code
                    )));
                }
                sqlx::query("UPDATE asset_revision SET reversed = true WHERE id = $1")
                    .bind(id)
                    .execute(&mut *ctx.conn)
                    .await?;
            } else if asset.status != "under_construction" {
                // Some of the units went while the asset was under
                // construction, and it has gone into service since at
                // what was left: their share would come back onto the
                // construction account of an asset in service.
                return Err(Error::state(format!(
                    "asset {} has gone into service since: reverse its completion first",
                    asset.code
                )));
            }
        }
        if let Some(original) = document::postings_for(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .find(|p| p.reverses_id.is_none())
        {
            let memo = doc.number.as_ref().map(|n| format!("Reversal of {n}"));
            document::reverse_posting(ctx, original.id, None, memo).await?;
        }
        sqlx::query("UPDATE asset_depreciation SET reversed = true WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        if header.partial {
            sqlx::query("UPDATE asset SET quantity = quantity + $2 WHERE id = $1")
                .bind(asset.id)
                .bind(header.quantity.unwrap_or_default())
                .execute(&mut *ctx.conn)
                .await?;
        } else {
            let status = if asset.cost.is_none() && asset.construction_from.is_some() {
                "under_construction"
            } else {
                let settings = settings(&mut *ctx.conn, asset.company_id).await?;
                let places =
                    erpcraft_kernel::company::currency_decimals(&mut *ctx.conn, asset.company_id)
                        .await?;
                status_of(&mut *ctx.conn, &asset, &settings, places).await?
            };
            sqlx::query(
                "UPDATE asset SET status = $2, disposed_on = NULL, disposal_id = NULL WHERE id = $1",
            )
            .bind(asset.id)
            .bind(status)
            .execute(&mut *ctx.conn)
            .await?;
        }
        crate::run::refresh_status(ctx, std::iter::once(asset.id)).await?;
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}
