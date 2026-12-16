//! Statistical quantities: amounts that are not money (unit-days, units
//! produced, headcount, floor area), kept in their own ledger beside the
//! general ledger, under the same postings, dates and dimensions.
//!
//! A statistical account says what it counts and in which unit. Quantities
//! are posted to it by the statistical journal or by any module through
//! [`post_statistics`], take dimension values as general-ledger lines do
//! (stated, else the dated defaults; the values' lives are checked), and
//! are reversed with their posting. They never reach a balance, the trial
//! balance or a money report: they are read by [`gl.statistics`](Statistics),
//! by the cost-object report beside the money, and by
//! [`statistic_basis`], the allocation basis a later allocation feature
//! takes.

use chrono::NaiveDate;
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, EntityMeta, Error, FieldMeta,
    FieldType, JsonSchema, Ledger, PgConnection, Posting, Result, StateMeta, async_trait, new_id,
    schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::dimensions::{Dimensions, Target, stamp_targets};

pub(crate) const STATISTICAL_JOURNAL: &str = "statistical_journal";

pub(crate) fn entities() -> Vec<EntityMeta> {
    let company = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .required()
            .immutable()
    };
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    vec![
        EntityMeta::new("statistical_account", "Statistical account")
            .field(company())
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(
                FieldMeta::new("unit", "Unit", FieldType::Text)
                    .required()
                    .help(
                        "What a quantity counts, such as unit-days, units, people or m2. It \
                         cannot change once the account has entries.",
                    ),
            )
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name"])
            .company_field("company_id"),
        EntityMeta::new("statistical_entry", "Statistical entry")
            .field(company())
            .field(FieldMeta::new("posting_id", "Posting", FieldType::Posting))
            .field(FieldMeta::new("line_no", "Line", FieldType::Int))
            .field(FieldMeta::new(
                "source_line_id",
                "Source line",
                FieldType::Uuid,
            ))
            .field(FieldMeta::new(
                "statistical_account_id",
                "Statistical account",
                FieldType::link("statistical_account"),
            ))
            .field(FieldMeta::new(
                "posting_date",
                "Posting date",
                FieldType::Date,
            ))
            .field(FieldMeta::new("qty", "Quantity", FieldType::Decimal).quantity())
            .field(FieldMeta::new("memo", "Memo", FieldType::Text))
            .field(FieldMeta::new(
                "dimension_set_id",
                "Dimensions",
                FieldType::link("dimension_set"),
            ))
            .field(created())
            .order_by(&["posting_date", "id"])
            .display(&["posting_date", "qty", "memo"])
            .read_only()
            .company_field("company_id"),
    ]
}

/// One statistical quantity to write.
#[derive(Debug, Clone, Default)]
pub struct StatLine {
    pub statistical_account_id: Uuid,
    /// In the account's unit; below zero takes some back. Never zero.
    pub qty: Decimal,
    pub memo: Option<String>,
    /// The document line this quantity comes from.
    pub source_line_id: Option<Uuid>,
    /// What the line is about, most specific first, for its default
    /// dimension values; see [`GlLine::scopes`](crate::GlLine::scopes).
    pub scopes: Vec<(&'static str, Uuid)>,
    /// The line's dimension values.
    pub dimensions: Dimensions,
}

/// Write statistical quantities under a posting. They take dimension
/// values like general-ledger lines (stated, else the defaults of what
/// they are about and of the company, by the rules that hold on the
/// posting date), and the values' lives are asked of the policy
/// [`VALUE_DATES`](crate::VALUE_DATES). The policy `gl.dimensions` is not
/// asked: it is about money accounts.
pub async fn post_statistics(
    ctx: &mut Ctx<'_>,
    posting: &Posting,
    lines: &[StatLine],
) -> Result<()> {
    if lines.is_empty() {
        return Err(Error::validation(
            "a posting needs at least one statistical entry",
        ));
    }
    let mut accounts: Vec<Uuid> = lines.iter().map(|l| l.statistical_account_id).collect();
    accounts.sort();
    accounts.dedup();
    let usable: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM statistical_account WHERE id = ANY ($1) AND company_id = $2 AND active",
    )
    .bind(&accounts)
    .bind(posting.company_id)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for (index, line) in lines.iter().enumerate() {
        let fail = |msg: &str| Error::validation(format!("line {}: {msg}", index + 1));
        if line.qty.is_zero() {
            return Err(fail("the quantity cannot be zero"));
        }
        if !usable.contains(&line.statistical_account_id) {
            return Err(fail(
                "the statistical account must be an active one of the posting's company",
            ));
        }
    }
    let targets: Vec<Target> = lines
        .iter()
        .map(|line| Target {
            dimensions: &line.dimensions,
            scopes: line.scopes.iter().map(|(t, id)| (*t, *id)).collect(),
            account_id: None,
        })
        .collect();
    let sets = stamp_targets(ctx, posting, &targets).await?;
    let numbered: i32 = sqlx::query_scalar(
        "SELECT COALESCE(max(line_no), 0) FROM statistical_entry WHERE posting_id = $1",
    )
    .bind(posting.id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    let ids: Vec<Uuid> = lines.iter().map(|_| new_id()).collect();
    let line_nos: Vec<i32> = (1..=lines.len() as i32).map(|n| numbered + n).collect();
    sqlx::query(
        "INSERT INTO statistical_entry (id, company_id, posting_id, line_no, source_line_id,
            statistical_account_id, posting_date, qty, memo, dimension_set_id)
         SELECT r.id, $1, $2, r.line_no, r.source_line_id, r.account_id, $3, r.qty, r.memo,
            r.dimension_set_id
         FROM unnest($4::uuid[], $5::int4[], $6::uuid[], $7::uuid[], $8::numeric[], $9::text[],
                     $10::uuid[])
            AS r(id, line_no, source_line_id, account_id, qty, memo, dimension_set_id)
         ORDER BY r.line_no",
    )
    .bind(posting.company_id)
    .bind(posting.id)
    .bind(posting.posting_date)
    .bind(&ids)
    .bind(&line_nos)
    .bind(lines.iter().map(|l| l.source_line_id).collect::<Vec<_>>())
    .bind(
        lines
            .iter()
            .map(|l| l.statistical_account_id)
            .collect::<Vec<_>>(),
    )
    .bind(lines.iter().map(|l| l.qty).collect::<Vec<_>>())
    .bind(lines.iter().map(|l| l.memo.as_deref()).collect::<Vec<_>>())
    .bind(&sets)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

/// The quantities of a statistical account over a period, per value of a
/// dimension: the basis to share an amount by (headcount per department,
/// unit-days per cost object, area per site). `None` as the value collects
/// the quantities without a value of the dimension. Both dates are
/// included; either may be open.
pub async fn statistic_basis(
    conn: &mut PgConnection,
    company_id: Uuid,
    statistical_account_id: Uuid,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    dimension_id: Uuid,
) -> Result<Vec<(Option<Uuid>, Decimal)>> {
    Ok(sqlx::query_as(
        "SELECT sv.value_id, sum(s.qty)
         FROM statistical_entry s
         LEFT JOIN dimension_set_value sv
             ON sv.set_id = s.dimension_set_id AND sv.dimension_id = $5
         WHERE s.company_id = $1 AND s.statistical_account_id = $2
           AND ($3::date IS NULL OR s.posting_date >= $3)
           AND ($4::date IS NULL OR s.posting_date <= $4)
         GROUP BY sv.value_id
         ORDER BY sv.value_id NULLS FIRST",
    )
    .bind(company_id)
    .bind(statistical_account_id)
    .bind(from)
    .bind(to)
    .bind(dimension_id)
    .fetch_all(&mut *conn)
    .await?)
}

// ------------------------------------------------------------------- ledger

pub(crate) struct StatisticalLedger;

/// One statistical entry as a document shows it under its posting.
#[derive(JsonSchema)]
#[allow(dead_code)] // describes the rows `entries` builds in SQL
struct StatEntryRow {
    /// Entry id.
    id: Option<Uuid>,
    /// Position within the posting, from 1.
    line_no: Option<i32>,
    /// The document line the entry comes from.
    source_line_id: Option<Uuid>,
    statistical_account_id: Option<Uuid>,
    /// Statistical account code.
    account_code: Option<String>,
    /// Statistical account name.
    account_name: Option<String>,
    /// What the quantity counts.
    unit: Option<String>,
    /// The quantity, as a decimal string.
    qty: Option<String>,
    memo: Option<String>,
    /// The entry's dimension set, if it has dimensions.
    dimension_set_id: Option<Uuid>,
    /// Its values as DIMENSION:VALUE codes.
    dimensions: Option<String>,
}

#[async_trait]
impl Ledger for StatisticalLedger {
    fn name(&self) -> &'static str {
        "statistics"
    }

    fn label(&self) -> String {
        "Statistical quantities".into()
    }

    fn entry_schema(&self) -> Value {
        document::row_schema::<StatEntryRow>()
    }

    fn entry_tables(&self) -> &'static [&'static str] {
        &["statistical_entry"]
    }

    /// Copy the original entries with the quantities negated, with the
    /// same dimension sets.
    async fn reverse(
        &self,
        conn: &mut PgConnection,
        original: &Posting,
        reversal: &Posting,
    ) -> Result<()> {
        let originals: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM statistical_entry WHERE posting_id = $1 ORDER BY line_no",
        )
        .bind(original.id)
        .fetch_all(&mut *conn)
        .await?;
        if originals.is_empty() {
            return Ok(());
        }
        let ids: Vec<Uuid> = originals.iter().map(|_| new_id()).collect();
        sqlx::query(
            "INSERT INTO statistical_entry (id, company_id, posting_id, line_no, source_line_id,
                statistical_account_id, posting_date, qty, memo, dimension_set_id)
             SELECT m.new_id, e.company_id, $2, e.line_no, e.source_line_id,
                e.statistical_account_id, $3, -e.qty, e.memo, e.dimension_set_id
             FROM unnest($1::uuid[], $4::uuid[]) AS m(old_id, new_id)
             JOIN statistical_entry e ON e.id = m.old_id
             ORDER BY e.line_no",
        )
        .bind(&originals)
        .bind(reversal.id)
        .bind(reversal.posting_date)
        .bind(&ids)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn entries(&self, ctx: &mut Ctx<'_>, posting: &Posting) -> Result<Option<Vec<Value>>> {
        const READ: &str = "statistical_entry:read";
        let actor = ctx.actor;
        if !actor.can(READ, posting.company_id) {
            return Ok(None);
        }
        let accounts = actor.can("statistical_account:read", posting.company_id);
        let mut rows: Vec<Value> = sqlx::query_scalar(
            "SELECT jsonb_build_object(
                'id', s.id, 'line_no', s.line_no, 'source_line_id', s.source_line_id,
                'statistical_account_id', s.statistical_account_id,
                'account_code', CASE WHEN $2 THEN a.code END,
                'account_name', CASE WHEN $2 THEN a.name END,
                'unit', a.unit, 'qty', s.qty::text, 'memo', s.memo,
                'dimension_set_id', s.dimension_set_id, 'dimensions', ds.label)
             FROM statistical_entry s JOIN statistical_account a ON a.id = s.statistical_account_id
             LEFT JOIN dimension_set ds ON ds.id = s.dimension_set_id
             WHERE s.posting_id = $1 ORDER BY s.line_no",
        )
        .bind(posting.id)
        .bind(accounts)
        .fetch_all(&mut *ctx.conn)
        .await?;
        document::withhold(actor, READ, &mut rows);
        Ok(Some(rows))
    }
}

// --------------------------------------------------------------- the journal

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    lines: Vec<LineInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    /// The id of the stored line this one is, when it was read before.
    id: Option<Uuid>,
    statistical_account_id: Uuid,
    qty: Decimal,
    memo: Option<String>,
    #[serde(default)]
    dimension_value_ids: Vec<Uuid>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
struct Line {
    id: Uuid,
    line_no: i32,
    statistical_account_id: Uuid,
    qty: Decimal,
    memo: Option<String>,
    dimension_value_ids: Vec<Uuid>,
}

async fn load_lines(conn: &mut PgConnection, document_id: Uuid) -> Result<Vec<Line>> {
    Ok(sqlx::query_as(
        "SELECT id, line_no, statistical_account_id, qty, memo, dimension_value_ids
         FROM statistical_journal_line WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(document_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// A document of statistical quantities stated by hand: headcount at the
/// month end, floor area per site, unit-days counted per cost object.
pub(crate) struct StatisticalJournal;

#[async_trait]
impl DocumentHandler for StatisticalJournal {
    fn meta(&self) -> DocTypeMeta {
        DocTypeMeta {
            name: STATISTICAL_JOURNAL.into(),
            module: String::new(),
            label: "Statistical journal".into(),
            number_prefix: "SJ".into(),
            fields: vec![],
            collections: vec![CollectionMeta {
                name: "lines".into(),
                label: "Lines".into(),
                fields: vec![
                    FieldMeta::line_id(),
                    FieldMeta::line_no(),
                    FieldMeta::new(
                        "statistical_account_id",
                        "Statistical account",
                        FieldType::link("statistical_account"),
                    )
                    .required(),
                    FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                        .quantity()
                        .required()
                        .help("In the account's unit. Below zero takes a quantity back."),
                    FieldMeta::new("memo", "Memo", FieldType::Text),
                    FieldMeta::new("dimension_value_ids", "Dimensions", FieldType::TextArray).help(
                        "Ids of dimension values, at most one per dimension. The company's \
                         other dimensions take their defaults when the journal is posted.",
                    ),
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
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "statistical journal body")?;
        let mut accounts: Vec<Uuid> = body
            .lines
            .iter()
            .map(|l| l.statistical_account_id)
            .collect();
        accounts.sort();
        accounts.dedup();
        let known: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM statistical_account WHERE id = ANY ($1) AND company_id = $2",
        )
        .bind(&accounts)
        .bind(doc.company_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if known != accounts.len() as i64 {
            return Err(Error::validation(
                "every line needs a statistical account of the document's company",
            ));
        }
        for (index, line) in body.lines.iter().enumerate() {
            if line.qty.is_zero() {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("qty"),
                    "the quantity cannot be zero",
                ));
            }
            if let Some(refusal) =
                crate::values_refusal(&mut *ctx.conn, doc.company_id, &line.dimension_value_ids)
                    .await?
            {
                return Err(Error::line(
                    "lines",
                    index + 1,
                    Some("dimension_value_ids"),
                    &refusal,
                ));
            }
        }
        let ids = document::line_ids(
            &mut *ctx.conn,
            "statistical_journal_line",
            doc.id,
            body.lines.iter().map(|l| l.id),
        )
        .await?;
        sqlx::query("DELETE FROM statistical_journal_line WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        if body.lines.is_empty() {
            return Ok(());
        }
        let line_nos: Vec<i32> = (1..=body.lines.len() as i32).collect();
        // A list per line, sent as text since Postgres has no array of
        // arrays of different lengths.
        let dimensions: Vec<String> = body
            .lines
            .iter()
            .map(|l| {
                let ids: Vec<String> = l.dimension_value_ids.iter().map(Uuid::to_string).collect();
                format!("{{{}}}", ids.join(","))
            })
            .collect();
        sqlx::query(
            "INSERT INTO statistical_journal_line (id, document_id, line_no,
                 statistical_account_id, qty, memo, dimension_value_ids)
             SELECT r.id, $1, r.line_no, r.account_id, r.qty, r.memo, r.dimensions::uuid[]
             FROM unnest($2::uuid[], $3::int4[], $4::uuid[], $5::numeric[], $6::text[],
                         $7::text[])
                AS r(id, line_no, account_id, qty, memo, dimensions)
             ORDER BY r.line_no",
        )
        .bind(doc.id)
        .bind(&ids)
        .bind(&line_nos)
        .bind(
            body.lines
                .iter()
                .map(|l| l.statistical_account_id)
                .collect::<Vec<_>>(),
        )
        .bind(body.lines.iter().map(|l| l.qty).collect::<Vec<_>>())
        .bind(
            body.lines
                .iter()
                .map(|l| l.memo.as_deref())
                .collect::<Vec<_>>(),
        )
        .bind(&dimensions)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(())
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        Ok(json!({ "lines": load_lines(conn, doc.id).await? }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct JournalInput {
    /// Statistical journal id.
    id: Uuid,
}

pub(crate) struct PostStatisticalJournal;

#[async_trait]
impl Command for PostStatisticalJournal {
    type Input = JournalInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "statistical_journal.post",
            "Post a draft statistical journal: its quantities go to the statistical ledger on the \
             journal's date, with the dimension values of each line and the defaults for the \
             others. Money balances are not touched. Posting a posted journal returns it \
             unchanged.",
        )
        .from_states(&["draft"])
        .permission("statistical_journal:post")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: JournalInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, STATISTICAL_JOURNAL, input.id, "post").await?;
        if doc.status == "posted" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "draft" {
            return Err(Error::state(format!(
                "a {} statistical journal cannot be posted",
                doc.status
            )));
        }
        let lines = load_lines(&mut *ctx.conn, doc.id).await?;
        if lines.is_empty() {
            return Err(Error::validation(
                "a statistical journal needs at least one line",
            ));
        }
        let entries: Vec<StatLine> = lines
            .iter()
            .map(|line| StatLine {
                statistical_account_id: line.statistical_account_id,
                qty: line.qty,
                memo: line.memo.clone(),
                source_line_id: Some(line.id),
                scopes: vec![],
                dimensions: if line.dimension_value_ids.is_empty() {
                    Dimensions::Defaults
                } else {
                    Dimensions::Stated(line.dimension_value_ids.clone())
                },
            })
            .collect();
        let posting = document::create_posting(ctx, &doc, doc.doc_date, doc.memo.clone()).await?;
        post_statistics(ctx, &posting, &entries)
            .await
            .map_err(at_line)?;
        document::transition(ctx, &mut doc, "posted").await?;
        document::view(ctx, doc).await
    }
}

/// Say which line of the journal a refusal is about ("line 2: ...").
fn at_line(error: Error) -> Error {
    let line = error
        .to_string()
        .strip_prefix("line ")
        .and_then(|rest| rest.split_once(':'))
        .and_then(|(number, _)| number.parse::<usize>().ok());
    match line {
        Some(line) => error.with_line("lines", line),
        None => error,
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReverseJournalInput {
    /// Statistical journal id.
    id: Uuid,
    /// Date of the reversal. Defaults to the date of the original posting.
    posting_date: Option<NaiveDate>,
    /// Memo of the reversing posting. Defaults to "Reversal of" and the document number.
    memo: Option<String>,
}

pub(crate) struct ReverseStatisticalJournal;

#[async_trait]
impl Command for ReverseStatisticalJournal {
    type Input = ReverseJournalInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "statistical_journal.reverse",
            "Cancel a posted statistical journal by adding a second posting with the quantities \
             negated. The original posting is kept unchanged.",
        )
        .from_states(&["posted"])
        .destructive()
        .permission("statistical_journal:reverse")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseJournalInput) -> Result<DocumentView> {
        let mut doc = document::lock(ctx, STATISTICAL_JOURNAL, input.id, "reverse").await?;
        if doc.status == "reversed" {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if doc.status != "posted" {
            return Err(Error::state(format!(
                "a {} statistical journal cannot be reversed",
                doc.status
            )));
        }
        let original = document::postings_for(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .find(|p| p.reverses_id.is_none())
            .ok_or_else(|| Error::internal("a posted statistical journal has no posting"))?;
        let memo = input
            .memo
            .or_else(|| doc.number.as_ref().map(|n| format!("Reversal of {n}")));
        document::reverse_posting(ctx, original.id, input.posting_date, memo).await?;
        document::transition(ctx, &mut doc, "reversed").await?;
        document::view(ctx, doc).await
    }
}

// ------------------------------------------------------------------ report

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatisticsInput {
    /// The company to report on.
    company_id: Uuid,
    /// First posting date counted. Absent: from the beginning.
    from: Option<NaiveDate>,
    /// Last posting date counted. Absent: up to the latest.
    to: Option<NaiveDate>,
    /// Only these statistical accounts. Empty or absent: all.
    #[serde(default)]
    statistical_account_ids: Vec<Uuid>,
    /// Count only entries with these dimension values: for each dimension
    /// among them, one of its values given. Empty or absent: all entries.
    #[serde(default)]
    dimension_value_ids: Vec<Uuid>,
    /// Show each account per value of this dimension.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "dimension", "key": "id" }))]
    group_by_dimension_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct StatisticsRow {
    statistical_account_id: Uuid,
    code: String,
    name: String,
    /// What the quantity counts.
    unit: String,
    /// The total quantity.
    qty: Decimal,
    /// With `group_by_dimension_id`: the value of that dimension this row
    /// is for; null for entries without one.
    dimension_value_id: Option<Uuid>,
    dimension_value_code: Option<String>,
    dimension_value_name: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct StatisticsOutput {
    company_id: Uuid,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    rows: Vec<StatisticsRow>,
}

pub(crate) struct Statistics;

#[async_trait]
impl Command for Statistics {
    type Input = StatisticsInput;
    type Output = StatisticsOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "gl.statistics",
            "Totals of the statistical accounts of a company (quantities that are not money, \
             such as unit-days, units produced, headcount or area) over a period, each in its \
             unit. dimension_value_ids counts only entries with those values; \
             group_by_dimension_id gives an account a row per value of that dimension, which is \
             the basis an amount is shared by. Accounts without entries are left out.",
        )
        .report("Statistical quantities")
        .permission("statistical_entry:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: StatisticsInput) -> Result<StatisticsOutput> {
        ctx.require("statistical_entry:read", input.company_id)?;
        crate::reports::check_dimensions(
            &mut *ctx.conn,
            input.company_id,
            &input.dimension_value_ids,
            input.group_by_dimension_id,
        )
        .await?;
        let rows: Vec<StatisticsRow> = sqlx::query_as(&format!(
            "SELECT a.id AS statistical_account_id, a.code, a.name, a.unit, sum(g.qty) AS qty,
                    gv.value_id AS dimension_value_id,
                    v.code AS dimension_value_code, v.name AS dimension_value_name
             FROM statistical_entry g
             JOIN statistical_account a ON a.id = g.statistical_account_id
             LEFT JOIN dimension_set_value gv
                 ON gv.set_id = g.dimension_set_id AND gv.dimension_id = $5
             LEFT JOIN dimension_value v ON v.id = gv.value_id
             WHERE g.company_id = $1
               AND ($2::date IS NULL OR g.posting_date >= $2)
               AND ($3::date IS NULL OR g.posting_date <= $3)
               AND (cardinality($6::uuid[]) = 0 OR a.id = ANY ($6))
               AND {}
             GROUP BY a.id, gv.value_id, v.code, v.name
             ORDER BY a.code, v.code NULLS FIRST",
            crate::reports::filter_sql(4)
        ))
        .bind(input.company_id)
        .bind(input.from)
        .bind(input.to)
        .bind(&input.dimension_value_ids)
        .bind(input.group_by_dimension_id)
        .bind(&input.statistical_account_ids)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(StatisticsOutput {
            company_id: input.company_id,
            from: input.from,
            to: input.to,
            rows,
        })
    }
}
