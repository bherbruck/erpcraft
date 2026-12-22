//! Assets under construction: what is posted on an asset's cost object is
//! moved onto its class's construction account at each period end, and
//! onto its cost account when it goes into service.
//!
//! The value of an asset under construction is what its construction
//! account holds on its cost object, so the register reads it from the
//! ledger. A sweep moves what the cost object holds on the class's cost
//! accounts (or every expense account) up to a day, from the day the asset
//! went under construction: what is left there, so a posting dated before
//! an earlier sweep and made after it is moved by the next one. Sweeps of
//! an asset go forward.

use chrono::NaiveDate;
use erpcraft_gl::{Dimensions, GlLine};
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView, NewDocument};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    JsonSchema, PgConnection, Result, StateMeta, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{ASSET_COLUMNS, ASSET_COST, Asset, CONSTRUCTION, account, allow_rewrite, shown};

pub(crate) const CONSTRUCTION_RUN: &str = "construction_run";

/// The accounts an asset of the class collects costs on: the class's own
/// list, or none for every expense account.
async fn sources(conn: &mut PgConnection, class_id: Uuid) -> Result<Vec<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT account_id FROM asset_cost_source WHERE class_id = $1")
            .bind(class_id)
            .fetch_all(&mut *conn)
            .await?,
    )
}

/// What the asset's cost object holds on its cost accounts up to `through`,
/// from the day it went under construction: by account, debit less credit,
/// in the order of the account codes.
///
/// Two kinds of posting are not costs of the asset and are left out: the
/// year-end close (its command starts with `year_end_close.`, the
/// convention the ledger's reports share), which brings the expense
/// accounts to zero on the same dimensions; and the asset's own disposals
/// and transfers, whose gain or loss is on the cost object too. The
/// construction runs stay in: their credits are what was already moved.
async fn collected(
    conn: &mut PgConnection,
    asset: &Asset,
    construction: Uuid,
    through: NaiveDate,
) -> Result<Vec<(Uuid, Decimal)>> {
    let (Some(value), Some(from)) = (asset.cost_object_id, asset.construction_from) else {
        return Ok(vec![]);
    };
    let sources = sources(&mut *conn, asset.class_id).await?;
    Ok(sqlx::query_as(
        "SELECT g.account_id, sum(g.debit - g.credit)
         FROM gl_entry g
         JOIN dimension_set_value sv ON sv.set_id = g.dimension_set_id AND sv.value_id = $2
         JOIN account a ON a.id = g.account_id
         JOIN posting p ON p.id = g.posting_id
         JOIN document d ON d.id = p.document_id
         WHERE g.company_id = $1 AND g.posting_date BETWEEN $3 AND $4
           AND g.account_id <> $5
           AND NOT starts_with(p.command, 'year_end_close.')
           AND d.doc_type NOT IN ('asset_disposal', 'asset_transfer')
           AND CASE WHEN cardinality($6::uuid[]) > 0 THEN g.account_id = ANY ($6)
                    ELSE a.account_type = 'expense' END
         GROUP BY g.account_id, a.code
         HAVING sum(g.debit - g.credit) <> 0
         ORDER BY a.code",
    )
    .bind(asset.company_id)
    .bind(value)
    .bind(from)
    .bind(through)
    .bind(construction)
    .bind(&sources)
    .fetch_all(&mut *conn)
    .await?)
}

/// What the asset's construction account holds on its cost object up to a
/// day: its value under construction.
pub(crate) async fn construction_value(
    conn: &mut PgConnection,
    company_id: Uuid,
    construction: Uuid,
    cost_object: Uuid,
    through: NaiveDate,
) -> Result<Decimal> {
    Ok(sqlx::query_scalar(
        "SELECT COALESCE(sum(g.debit - g.credit), 0)
         FROM gl_entry g
         JOIN dimension_set_value sv ON sv.set_id = g.dimension_set_id AND sv.value_id = $3
         WHERE g.company_id = $1 AND g.account_id = $2 AND g.posting_date <= $4",
    )
    .bind(company_id)
    .bind(construction)
    .bind(cost_object)
    .bind(through)
    .fetch_one(&mut *conn)
    .await?)
}

/// Refuse a cost object that collects the costs of another asset under
/// construction already: each would move the same costs. The database's
/// unique index holds it against two at once; `taken` turns its error
/// into the same sentence.
pub(crate) async fn check_cost_object(
    conn: &mut PgConnection,
    asset: Uuid,
    cost_object: Uuid,
) -> Result<()> {
    let taken: Option<String> = sqlx::query_scalar(
        "SELECT code FROM asset WHERE cost_object_id = $1 AND id <> $2
           AND status = 'under_construction' LIMIT 1",
    )
    .bind(cost_object)
    .bind(asset)
    .fetch_optional(&mut *conn)
    .await?;
    match taken {
        Some(code) => Err(cost_object_taken(&code)),
        None => Ok(()),
    }
}

fn cost_object_taken(code: &str) -> Error {
    Error::field(
        "cost_object_id",
        format!(
            "collects the costs of asset {code} already: an asset under construction needs a \
             cost object of its own"
        ),
    )
}

/// The error of a write that put an asset under construction on a cost
/// object another one took at the same moment.
pub(crate) fn taken(error: sqlx::Error) -> Error {
    match &error {
        sqlx::Error::Database(db)
            if db.is_unique_violation()
                && db.constraint() == Some("asset_constructing_cost_object") =>
        {
            Error::field(
                "cost_object_id",
                "collects the costs of another asset under construction already: an asset \
                 under construction needs a cost object of its own",
            )
        }
        _ => error.into(),
    }
}

/// The last day the asset's costs were moved up to, by a sweep that stands.
async fn last_sweep(conn: &mut PgConnection, asset: Uuid) -> Result<Option<NaiveDate>> {
    Ok(sqlx::query_scalar(
        "SELECT max(through) FROM asset_cost_sweep WHERE asset_id = $1 AND NOT reversed",
    )
    .bind(asset)
    .fetch_one(&mut *conn)
    .await?)
}

/// One ledger line on the asset's cost object.
pub(crate) fn on_object(asset: &Asset, account_id: Uuid, amount: Decimal, memo: &str) -> GlLine {
    let (debit, credit) = if amount > Decimal::ZERO {
        (amount, Decimal::ZERO)
    } else {
        (Decimal::ZERO, -amount)
    };
    GlLine {
        account_id,
        debit,
        credit,
        memo: Some(memo.to_owned()),
        scopes: vec![("asset", asset.id), ("asset_class", asset.class_id)],
        dimensions: asset
            .cost_object_id
            .map_or(Dimensions::Defaults, |v| Dimensions::Stated(vec![v])),
        ..GlLine::default()
    }
}

/// What a run writes: its lines, the ledger lines, the line numbers.
#[derive(Default)]
struct Writing {
    line_no: i32,
    gl: Vec<GlLine>,
}

impl Writing {
    async fn line(
        &mut self,
        conn: &mut PgConnection,
        document_id: Uuid,
        asset: &Asset,
        (kind, account_id, construction, amount): (&str, Uuid, Uuid, Decimal),
    ) -> Result<()> {
        self.line_no += 1;
        sqlx::query(
            "INSERT INTO construction_run_line (id, document_id, line_no, asset_id, kind,
                 account_id, construction_account_id, amount)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(new_id())
        .bind(document_id)
        .bind(self.line_no)
        .bind(asset.id)
        .bind(kind)
        .bind(account_id)
        .bind(construction)
        .bind(amount)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Move what the asset's cost object holds on its cost accounts up to
    /// `through` onto its construction account, and record the sweep.
    /// Gives the net amount moved.
    async fn sweep(
        &mut self,
        conn: &mut PgConnection,
        document_id: Uuid,
        asset: &Asset,
        through: NaiveDate,
    ) -> Result<Decimal> {
        let construction =
            account(&mut *conn, asset.company_id, CONSTRUCTION, asset.class_id).await?;
        let lines = collected(&mut *conn, asset, construction, through).await?;
        let memo = format!("Costs of {} {} to {through}", asset.code, asset.name);
        let mut net = Decimal::ZERO;
        for (account_id, amount) in &lines {
            self.line(
                conn,
                document_id,
                asset,
                ("cost", *account_id, construction, *amount),
            )
            .await?;
            self.gl.push(on_object(asset, *account_id, -*amount, &memo));
            net += *amount;
        }
        if !net.is_zero() {
            self.gl.push(on_object(asset, construction, net, &memo));
        }
        sqlx::query(
            "INSERT INTO asset_cost_sweep (id, company_id, asset_id, document_id, through, amount)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(new_id())
        .bind(asset.company_id)
        .bind(asset.id)
        .bind(document_id)
        .bind(through)
        .bind(net)
        .execute(&mut *conn)
        .await?;
        Ok(net)
    }
}

// ---------------------------------------------------------------- document

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    asset_id: Option<Uuid>,
    #[serde(default)]
    #[allow(dead_code)]
    lines: Option<Value>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Line {
    id: Option<Uuid>,
    line_no: i32,
    asset_id: Uuid,
    kind: String,
    account_id: Uuid,
    construction_account_id: Uuid,
    amount: Decimal,
}

async fn header(conn: &mut PgConnection, document_id: Uuid) -> Result<(String, Option<Uuid>)> {
    Ok(
        sqlx::query_as("SELECT kind, asset_id FROM construction_run WHERE document_id = $1")
            .bind(document_id)
            .fetch_optional(&mut *conn)
            .await?
            .unwrap_or_else(|| ("period".into(), None)),
    )
}

/// The assets of the company under construction by `through`, by code.
async fn under_construction(
    conn: &mut PgConnection,
    company_id: Uuid,
    through: NaiveDate,
    lock: bool,
) -> Result<Vec<Asset>> {
    let sql = format!(
        "SELECT {ASSET_COLUMNS} FROM asset
         WHERE company_id = $1 AND status = 'under_construction' AND construction_from <= $2
         ORDER BY code{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    Ok(sqlx::query_as(&sql)
        .bind(company_id)
        .bind(through)
        .fetch_all(&mut *conn)
        .await?)
}

/// What a draft period run would move if it were posted now.
async fn proposed(conn: &mut PgConnection, doc: &Document) -> Result<Vec<Line>> {
    let mut out = Vec::new();
    for asset in under_construction(&mut *conn, doc.company_id, doc.doc_date, false).await? {
        let Ok(construction) =
            account(&mut *conn, asset.company_id, CONSTRUCTION, asset.class_id).await
        else {
            continue;
        };
        for (account_id, amount) in
            collected(&mut *conn, &asset, construction, doc.doc_date).await?
        {
            out.push(Line {
                id: None,
                line_no: out.len() as i32 + 1,
                asset_id: asset.id,
                kind: "cost".into(),
                account_id,
                construction_account_id: construction,
                amount,
            });
        }
    }
    Ok(out)
}

pub(crate) struct ConstructionRun;

#[async_trait]
impl DocumentHandler for ConstructionRun {
    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: CONSTRUCTION_RUN.into(),
            module: String::new(),
            label: "Construction run".into(),
            number_prefix: "CON".into(),
            fields: vec![
                FieldMeta::new(
                    "kind",
                    "Kind",
                    FieldType::options(&["period", "completion"]),
                )
                .readonly()
                .help(
                    "period: the costs of every asset under construction up to the document \
                     date. completion: one asset's last costs and its going into service, made \
                     by asset.put_in_service.",
                ),
                FieldMeta::new("asset_id", "Asset", FieldType::link("asset"))
                    .readonly()
                    .help("For a completion: the asset put into service."),
            ],
            collections: vec![CollectionMeta {
                name: "lines".into(),
                label: "Costs moved".into(),
                fields: vec![
                    FieldMeta::line_id(),
                    FieldMeta::line_no(),
                    FieldMeta::new("asset_id", "Asset", FieldType::link("asset")).readonly(),
                    FieldMeta::new("kind", "Kind", FieldType::options(&["cost", "completion"]))
                        .readonly(),
                    FieldMeta::new("account_id", "Account", FieldType::link("account"))
                        .readonly()
                        .help(
                            "cost: the account the costs left. completion: the asset's cost \
                             account.",
                        ),
                    FieldMeta::new(
                        "construction_account_id",
                        "Construction account",
                        FieldType::link("account"),
                    )
                    .readonly(),
                    FieldMeta::new("amount", "Amount", FieldType::Decimal)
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
                FieldMeta::new(
                    "kind",
                    "Kind",
                    FieldType::options(&["period", "completion"]),
                )
                .readonly(),
                FieldMeta::new("assets", "Assets", FieldType::Int).readonly(),
                FieldMeta::new("amount", "Costs moved", FieldType::Decimal)
                    .money()
                    .readonly(),
            ],
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "construction run body")?;
        let kind = body.kind.unwrap_or_else(|| "period".into());
        let asset_id = match kind.as_str() {
            "period" => None,
            "completion" => {
                // Made by asset.put_in_service, which says which asset.
                let asset_id = body
                    .asset_id
                    .ok_or_else(|| Error::field("asset_id", "is needed for a completion"))?;
                let asset = crate::load_asset(&mut *ctx.conn, asset_id, false).await?;
                if asset.company_id != doc.company_id {
                    return Err(Error::not_found("asset"));
                }
                Some(asset_id)
            }
            _ => return Err(Error::field("kind", "is period or completion")),
        };
        sqlx::query(
            "INSERT INTO construction_run (document_id, kind, asset_id) VALUES ($1, $2, $3)
             ON CONFLICT (document_id) DO UPDATE SET kind = EXCLUDED.kind,
                 asset_id = EXCLUDED.asset_id",
        )
        .bind(doc.id)
        .bind(&kind)
        .bind(asset_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(())
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let (kind, asset_id) = header(&mut *conn, doc.id).await?;
        let lines = if doc.status == "draft" && kind == "period" {
            proposed(&mut *conn, doc).await?
        } else {
            sqlx::query_as(
                "SELECT id, line_no, asset_id, kind, account_id, construction_account_id, amount
                 FROM construction_run_line WHERE document_id = $1 ORDER BY line_no",
            )
            .bind(doc.id)
            .fetch_all(&mut *conn)
            .await?
        };
        Ok(json!({ "kind": kind, "asset_id": asset_id, "lines": lines }))
    }

    async fn summary(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let (kind, _) = header(&mut *conn, doc.id).await?;
        let (assets, amount): (i64, Option<Decimal>) = sqlx::query_as(
            "SELECT count(DISTINCT asset_id), sum(amount) FILTER (WHERE kind = 'cost')
             FROM construction_run_line WHERE document_id = $1",
        )
        .bind(doc.id)
        .fetch_one(&mut *conn)
        .await?;
        Ok(json!({ "kind": kind, "assets": assets, "amount": amount.unwrap_or_default() }))
    }
}

/// One period run per company and day, one at a time.
async fn lock_company(conn: &mut PgConnection, company_id: Uuid) -> Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('construction_run'), hashtext($1))")
        .bind(company_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// The company's posted period run of a day, if there is one.
async fn period_run(
    conn: &mut PgConnection,
    company_id: Uuid,
    date: NaiveDate,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT d.id FROM document d JOIN construction_run r ON r.document_id = d.id
         WHERE d.company_id = $1 AND d.doc_type = $2 AND d.doc_date = $3
           AND d.status = 'posted' AND r.kind = 'period'
         LIMIT 1",
    )
    .bind(company_id)
    .bind(CONSTRUCTION_RUN)
    .bind(date)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Post a draft period run: sweep every asset under construction.
async fn post_period(ctx: &mut Ctx<'_>, mut doc: Document) -> Result<DocumentView> {
    let through = doc.doc_date;
    lock_company(&mut *ctx.conn, doc.company_id).await?;
    if let Some(other) = period_run(&mut *ctx.conn, doc.company_id, through).await? {
        return Err(Error::state(format!(
            "the costs up to {through} were moved by another run ({other}) already"
        )));
    }
    let assets = under_construction(&mut *ctx.conn, doc.company_id, through, true).await?;
    let mut writing = Writing::default();
    for asset in &assets {
        ctx.touch("asset", asset.id);
        if let Some(last) = last_sweep(&mut *ctx.conn, asset.id).await?
            && last > through
        {
            return Err(Error::state(format!(
                "the costs of asset {} were moved up to {last} already: a run goes after the \
                 last one",
                asset.code
            )));
        }
        writing
            .sweep(&mut *ctx.conn, doc.id, asset, through)
            .await
            .map_err(|e| e.with_line("lines", writing.line_no as usize + 1))?;
    }
    if !writing.gl.is_empty() {
        let posting = document::create_posting(
            ctx,
            &doc,
            through,
            Some(format!("Construction costs to {through}")),
        )
        .await?;
        erpcraft_gl::post(ctx, &posting, &writing.gl).await?;
    }
    document::transition(ctx, &mut doc, "posted").await?;
    document::view(ctx, doc).await
}

/// Put an asset under construction into service on `date`: its last costs
/// are moved onto its construction account, and all it holds there onto
/// its cost account, in one construction run of kind completion.
pub(crate) async fn complete(ctx: &mut Ctx<'_>, asset: &Asset, date: NaiveDate) -> Result<()> {
    let (Some(cost_object), Some(from)) = (asset.cost_object_id, asset.construction_from) else {
        return Err(Error::internal(
            "an asset under construction without its cost object",
        ));
    };
    if date < from {
        return Err(Error::field(
            "in_service_date",
            format!("must not be before the asset went under construction, on {from}"),
        ));
    }
    if let Some(last) = last_sweep(&mut *ctx.conn, asset.id).await?
        && last > date
    {
        return Err(Error::field(
            "in_service_date",
            format!("must not be before {last}, up to which its costs were moved"),
        ));
    }
    let construction = account(
        &mut *ctx.conn,
        asset.company_id,
        CONSTRUCTION,
        asset.class_id,
    )
    .await?;
    let cost_account =
        account(&mut *ctx.conn, asset.company_id, ASSET_COST, asset.class_id).await?;
    let created = document::create(
        ctx,
        NewDocument {
            doc_type: CONSTRUCTION_RUN.into(),
            company_id: asset.company_id,
            doc_date: date,
            memo: Some(format!("{} {} into service", asset.code, asset.name)),
            body: json!({ "kind": "completion", "asset_id": asset.id }),
        },
    )
    .await?;
    let mut doc = document::lock(ctx, CONSTRUCTION_RUN, created.header.id, "post").await?;
    // The kind and asset are not written by a body: set them here.
    sqlx::query(
        "UPDATE construction_run SET kind = 'completion', asset_id = $2 WHERE document_id = $1",
    )
    .bind(doc.id)
    .bind(asset.id)
    .execute(&mut *ctx.conn)
    .await?;
    let before = construction_value(
        &mut *ctx.conn,
        asset.company_id,
        construction,
        cost_object,
        date,
    )
    .await?;
    let mut writing = Writing::default();
    let net = writing.sweep(&mut *ctx.conn, doc.id, asset, date).await?;
    let value = before + net;
    if value <= Decimal::ZERO {
        return Err(Error::state(format!(
            "asset {} has collected nothing on its cost object up to {date}: there is no value \
             to put into service",
            asset.code
        )));
    }
    if asset.salvage_value >= value {
        return Err(Error::validation(format!(
            "the salvage value {} is not below the value collected, {}",
            shown(asset.salvage_value),
            shown(value)
        )));
    }
    crate::check_minimum(ctx, asset, value).await?;
    writing
        .line(
            &mut *ctx.conn,
            doc.id,
            asset,
            ("completion", cost_account, construction, value),
        )
        .await?;
    let memo = format!("{} {} into service", asset.code, asset.name);
    writing
        .gl
        .push(on_object(asset, cost_account, value, &memo));
    writing
        .gl
        .push(on_object(asset, construction, -value, &memo));
    let posting = document::create_posting(ctx, &doc, date, Some(memo)).await?;
    erpcraft_gl::post(ctx, &posting, &writing.gl).await?;
    document::transition(ctx, &mut doc, "posted").await?;
    sqlx::query(
        "UPDATE asset SET cost = $2, acquisition_date = construction_from, recorded_on = $3,
             in_service_date = $3, status = 'in_service'
         WHERE id = $1",
    )
    .bind(asset.id)
    .bind(value)
    .bind(date)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

// ----------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CapitaliseCostsInput {
    /// The company whose assets under construction collect their costs.
    company_id: Uuid,
    /// The last day of the period: the costs dated up to it are moved.
    period_end: NaiveDate,
}

pub(crate) struct CapitaliseCosts;

#[async_trait]
impl Command for CapitaliseCosts {
    type Input = CapitaliseCostsInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "asset.capitalise_costs",
            "At a period end, move what each asset under construction collected on its cost \
             object (on its class's construction cost accounts, or every expense account) up \
             to period_end onto its class's asset_under_construction account, in one posted \
             construction_run. What is still there is moved, so a posting dated in an earlier \
             period and made later is moved by the next run. Once per company and day: asking \
             again for a day that was run returns that run unchanged. A day before an asset's \
             last run is refused.",
        )
        .permission("construction_run:post")
        .label("Capitalise construction costs")
        .resource("asset")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CapitaliseCostsInput) -> Result<DocumentView> {
        ctx.require("construction_run:post", input.company_id)?;
        lock_company(&mut *ctx.conn, input.company_id).await?;
        if let Some(id) = period_run(&mut *ctx.conn, input.company_id, input.period_end).await? {
            ctx.no_change();
            return document::get(ctx, CONSTRUCTION_RUN, id).await;
        }
        let created = document::create(
            ctx,
            NewDocument {
                doc_type: CONSTRUCTION_RUN.into(),
                company_id: input.company_id,
                doc_date: input.period_end,
                memo: None,
                body: json!({ "kind": "period" }),
            },
        )
        .await?;
        let doc = document::lock(ctx, CONSTRUCTION_RUN, created.header.id, "post").await?;
        post_period(ctx, doc).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdInput {
    /// Construction run id.
    id: Uuid,
}

pub(crate) struct Post;

#[async_trait]
impl Command for Post {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "construction_run.post",
            "Post a draft construction run of kind period: as asset.capitalise_costs for its \
             company and date. Posting a posted run returns it unchanged.",
        )
        .permission("construction_run:post")
        .label("Post")
        .from_states(&["draft"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let doc = document::lock(ctx, CONSTRUCTION_RUN, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} construction run cannot be posted",
                doc.status
            )));
        }
        let (kind, _) = header(&mut *ctx.conn, doc.id).await?;
        if kind != "period" {
            return Err(Error::state(
                "a completion is posted by asset.put_in_service",
            ));
        }
        post_period(ctx, doc).await
    }
}

pub(crate) struct Reverse;

#[async_trait]
impl Command for Reverse {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "construction_run.reverse",
            "Reverse a posted construction run exactly, on its own date: the costs go back \
             onto the accounts they came from. Only an asset's latest run: a period run while \
             its assets are still under construction, a completion while the asset has not \
             been depreciated, revised, transferred or disposed of (it is under construction \
             again).",
        )
        .permission("construction_run:reverse")
        .label("Reverse")
        .from_states(&["posted"])
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, CONSTRUCTION_RUN, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} construction run cannot be reversed",
                doc.status
            )));
        }
        let (kind, completed) = header(&mut *ctx.conn, doc.id).await?;
        let sweeps: Vec<(Uuid, NaiveDate)> = sqlx::query_as(
            "SELECT asset_id, through FROM asset_cost_sweep
             WHERE document_id = $1 AND NOT reversed ORDER BY asset_id",
        )
        .bind(doc.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for (asset_id, through) in &sweeps {
            let asset = crate::load_asset(&mut *ctx.conn, *asset_id, true).await?;
            ctx.touch("asset", asset.id);
            let later: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM asset_cost_sweep
                                WHERE asset_id = $1 AND NOT reversed AND document_id <> $2
                                  AND (through > $3 OR (through = $3 AND created_at > (
                                       SELECT created_at FROM asset_cost_sweep
                                       WHERE asset_id = $1 AND document_id = $2))))",
            )
            .bind(asset.id)
            .bind(doc.id)
            .bind(through)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if later {
                return Err(Error::state(format!(
                    "asset {} has a later construction run: reverse it first",
                    asset.code
                )));
            }
            if kind == "period" && asset.status != "under_construction" {
                return Err(Error::state(format!(
                    "asset {} is {} now: reverse its completion first",
                    asset.code, asset.status
                )));
            }
        }
        if let Some(asset_id) = completed {
            let asset = crate::load_asset(&mut *ctx.conn, asset_id, true).await?;
            let since: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM asset_depreciation WHERE asset_id = $1 AND NOT reversed)
                     OR EXISTS (SELECT 1 FROM asset_revision WHERE asset_id = $1 AND NOT reversed)
                     OR EXISTS (SELECT 1 FROM asset_transfer t JOIN document d ON d.id = t.document_id
                                WHERE t.asset_id = $1 AND d.status = 'posted')
                     OR EXISTS (SELECT 1 FROM asset_disposal t JOIN document d ON d.id = t.document_id
                                WHERE t.asset_id = $1 AND d.status = 'posted'
                                  -- some units that went while it was under
                                  -- construction (no revision) went before
                                  AND NOT (t.partial AND NOT EXISTS (
                                      SELECT 1 FROM asset_revision r
                                      WHERE r.document_id = t.document_id)))",
            )
            .bind(asset.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if since || asset.status == "disposed" {
                return Err(Error::state(format!(
                    "asset {} has been depreciated, revised, transferred or disposed of since it \
                     went into service: undo that first",
                    asset.code
                )));
            }
            if let Some(cost_object) = asset.cost_object_id {
                check_cost_object(&mut *ctx.conn, asset.id, cost_object).await?;
            }
            allow_rewrite(&mut *ctx.conn, asset.id).await?;
            sqlx::query(
                "UPDATE asset SET status = 'under_construction', cost = NULL,
                     acquisition_date = NULL, recorded_on = NULL, in_service_date = NULL
                 WHERE id = $1",
            )
            .bind(asset.id)
            .execute(&mut *ctx.conn)
            .await
            .map_err(taken)?;
        }
        if let Some(original) = document::postings_for(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .find(|p| p.reverses_id.is_none())
        {
            let memo = doc.number.as_ref().map(|n| format!("Reversal of {n}"));
            document::reverse_posting(ctx, original.id, None, memo).await?;
        }
        sqlx::query("UPDATE asset_cost_sweep SET reversed = true WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}
