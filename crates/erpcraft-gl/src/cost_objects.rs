//! Cost objects: dimension values with a life, such as a job, a project, a
//! batch or a work order.
//!
//! A value may have a start and an end date, and is closed for entries
//! dated after a day with `dimension_value.close`. Postings outside its
//! life are asked of the policy [`VALUE_DATES`](crate::VALUE_DATES)
//! (refused unless a rule allows or sends them for approval). Stock
//! documents name a cost object per line; it goes on the stock ledger's
//! entry and on the line's general-ledger entries. `gl.cost_objects` adds
//! up what each cost object collected, by account, with the stock moved
//! for it and its statistical quantities; `gl.cost_object_entries` lists
//! the entries and documents behind one.

use chrono::{NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, PgConnection, Result, async_trait,
    company, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

// ------------------------------------------------------------- close/reopen

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CloseInput {
    /// Dimension value id.
    id: Uuid,
    /// The last day entries may be dated on. Defaults to today.
    closed_on: Option<NaiveDate>,
}

pub(crate) struct CloseValue;

#[async_trait]
impl Command for CloseValue {
    type Input = CloseInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "dimension_value.close",
            "Close a dimension value (a finished job, project or batch) for entries dated after \
             closed_on (default today). Postings that would carry it later are refused unless \
             the policy gl.dimension_value_dates allows them or sends them for approval. \
             Dimension rules that default to the value end on closed_on, so that postings \
             after it no longer take it by default; the output lists them (rules_ended). \
             Closing a closed value moves its close date.",
        )
        .permission("dimension_value:close")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CloseInput) -> Result<Value> {
        let closed_on = input.closed_on.unwrap_or_else(|| Utc::now().date_naive());
        let company = lock_value(ctx, input.id).await?;
        ctx.require("dimension_value:close", company)?;
        let start: Option<NaiveDate> =
            sqlx::query_scalar("SELECT start_date FROM dimension_value WHERE id = $1")
                .bind(input.id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        if start.is_some_and(|start| closed_on < start) {
            return Err(
                Error::validation("a dimension value cannot close before it starts")
                    .with_field("closed_on"),
            );
        }
        sqlx::query("UPDATE dimension_value SET status = 'closed', closed_on = $2 WHERE id = $1")
            .bind(input.id)
            .bind(closed_on)
            .execute(&mut *ctx.conn)
            .await?;
        // A rule that would still default to the value after it closes
        // would have every posting it applies to refused: it ends on the
        // close date. (A rule that only starts later is left as it is.)
        let ended: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE dimension_rule SET valid_to = $2
             WHERE value_id = $1 AND (valid_to IS NULL OR valid_to > $2)
               AND (valid_from IS NULL OR valid_from <= $2)
             RETURNING id",
        )
        .bind(input.id)
        .bind(closed_on)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(json!({
            "id": input.id,
            "status": "closed",
            "closed_on": closed_on,
            "rules_ended": ended,
        }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReopenInput {
    /// Dimension value id.
    id: Uuid,
}

pub(crate) struct ReopenValue;

#[async_trait]
impl Command for ReopenValue {
    type Input = ReopenInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "dimension_value.reopen",
            "Reopen a closed dimension value for entries within its start and end dates.",
        )
        .permission("dimension_value:reopen")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReopenInput) -> Result<Value> {
        let company = lock_value(ctx, input.id).await?;
        ctx.require("dimension_value:reopen", company)?;
        sqlx::query("UPDATE dimension_value SET status = 'open', closed_on = NULL WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        Ok(json!({ "id": input.id, "status": "open" }))
    }
}

/// Lock a value and give its company; a value the actor may not read is
/// not found, as one that does not exist.
async fn lock_value(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Uuid> {
    let company: Option<Uuid> =
        sqlx::query_scalar("SELECT company_id FROM dimension_value WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    let company = company
        .filter(|company| ctx.actor.can("dimension_value:read", *company))
        .ok_or_else(|| Error::not_found("dimension_value"))?;
    ctx.touch("dimension_value", id);
    Ok(company)
}

// ------------------------------------------------------------------ report

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportInput {
    /// The company to report on.
    company_id: Uuid,
    /// The dimension whose values are the cost objects (JOB, PROJECT, BATCH).
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "dimension", "key": "id" }))]
    dimension_id: Uuid,
    /// Only these values of the dimension. Empty or absent: all of them.
    #[serde(default)]
    value_ids: Vec<Uuid>,
    /// Only values in this status: open or closed. Absent: both.
    status: Option<String>,
    /// First posting date counted. Absent: from the beginning.
    from: Option<NaiveDate>,
    /// Last posting date counted. Absent: up to the latest.
    to: Option<NaiveDate>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct AccountRow {
    #[serde(skip)]
    value_id: Uuid,
    account_id: Uuid,
    code: String,
    name: String,
    account_type: String,
    debit: Decimal,
    credit: Decimal,
    /// Debit minus credit.
    amount: Decimal,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct StockRow {
    #[serde(skip)]
    value_id: Uuid,
    item_id: Uuid,
    item_code: String,
    /// The item's stock unit.
    uom: String,
    /// The quantity received for the cost object.
    qty_in: Decimal,
    /// The quantity issued for the cost object, as a positive number.
    qty_out: Decimal,
    /// In less out.
    qty: Decimal,
    /// The stock value moved: received less issued.
    value: Decimal,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct StatRow {
    #[serde(skip)]
    value_id: Uuid,
    statistical_account_id: Uuid,
    code: String,
    name: String,
    unit: String,
    qty: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct CostObject {
    value_id: Uuid,
    code: String,
    name: String,
    /// open or closed.
    status: String,
    start_date: Option<NaiveDate>,
    end_date: Option<NaiveDate>,
    closed_on: Option<NaiveDate>,
    /// Total debits of its ledger entries in the period.
    debit: Decimal,
    /// Total credits.
    credit: Decimal,
    /// What it collected on income and expense accounts (debit minus
    /// credit): its cost, less what was credited to it.
    cost: Decimal,
    /// Per account.
    accounts: Vec<AccountRow>,
    /// The stock moved for it, per item. Empty for a reader who may not
    /// read stock entries.
    stock: Vec<StockRow>,
    /// Its statistical quantities, per statistical account. Empty for a
    /// reader who may not read them.
    statistics: Vec<StatRow>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ReportOutput {
    company_id: Uuid,
    dimension_id: Uuid,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    currency: String,
    cost_objects: Vec<CostObject>,
}

type ValueRow = (
    Uuid,
    String,
    String,
    String,
    Option<NaiveDate>,
    Option<NaiveDate>,
    Option<NaiveDate>,
);

pub(crate) struct CostObjects;

#[async_trait]
impl Command for CostObjects {
    type Input = ReportInput;
    type Output = ReportOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "gl.cost_objects",
            "What each cost object (a value of the given dimension: a job, a project, a batch) \
             collected over a period: general-ledger debit and credit per account, its cost \
             (debit less credit on income and expense accounts), the stock moved for it per \
             item, and its statistical quantities. With its status and dates. \
             gl.cost_object_entries lists the entries and documents behind one.",
        )
        .report("Cost objects")
        .permission("gl_entry:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReportInput) -> Result<ReportOutput> {
        ctx.require("gl_entry:read", input.company_id)?;
        if let Some(status) = &input.status
            && status != "open"
            && status != "closed"
        {
            return Err(Error::validation("status is open or closed").with_field("status"));
        }
        let known: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM dimension WHERE id = $1 AND company_id = $2)",
        )
        .bind(input.dimension_id)
        .bind(input.company_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if !known {
            return Err(
                Error::validation("the dimension is not one of the company's")
                    .with_field("dimension_id"),
            );
        }
        let currency = company::base_currency(&mut *ctx.conn, input.company_id).await?;
        let values: Vec<ValueRow> = sqlx::query_as(
            "SELECT id, code, name, status, start_date, end_date, closed_on
             FROM dimension_value
             WHERE dimension_id = $1 AND company_id = $2
               AND (cardinality($3::uuid[]) = 0 OR id = ANY ($3))
               AND ($4::text IS NULL OR status = $4)
             ORDER BY code",
        )
        .bind(input.dimension_id)
        .bind(input.company_id)
        .bind(&input.value_ids)
        .bind(&input.status)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let ids: Vec<Uuid> = values.iter().map(|v| v.0).collect();

        let mut accounts: Vec<AccountRow> = sqlx::query_as(
            "SELECT sv.value_id, a.id AS account_id, a.code, a.name, a.account_type,
                    sum(g.debit) AS debit, sum(g.credit) AS credit,
                    sum(g.debit) - sum(g.credit) AS amount
             FROM dimension_set_value sv
             JOIN gl_entry g ON g.dimension_set_id = sv.set_id
             JOIN account a ON a.id = g.account_id
             WHERE sv.value_id = ANY ($1) AND g.company_id = $2
               AND ($3::date IS NULL OR g.posting_date >= $3)
               AND ($4::date IS NULL OR g.posting_date <= $4)
             GROUP BY sv.value_id, a.id
             ORDER BY a.code",
        )
        .bind(&ids)
        .bind(input.company_id)
        .bind(input.from)
        .bind(input.to)
        .fetch_all(&mut *ctx.conn)
        .await?;

        let mut stock: Vec<StockRow> = if ctx.actor.can("stock_entry:read", input.company_id)
            && installed(&mut *ctx.conn, "stock_entry").await?
        {
            sqlx::query_as(
                "SELECT e.cost_object_id AS value_id, i.id AS item_id, i.code AS item_code,
                        i.uom,
                        COALESCE(sum(e.qty) FILTER (WHERE e.qty > 0), 0) AS qty_in,
                        COALESCE(-sum(e.qty) FILTER (WHERE e.qty < 0), 0) AS qty_out,
                        sum(e.qty) AS qty, sum(e.value) AS value
                 FROM stock_entry e JOIN item i ON i.id = e.item_id
                 WHERE e.cost_object_id = ANY ($1) AND e.company_id = $2
                   AND ($3::date IS NULL OR e.posting_date >= $3)
                   AND ($4::date IS NULL OR e.posting_date <= $4)
                 GROUP BY e.cost_object_id, i.id
                 ORDER BY i.code",
            )
            .bind(&ids)
            .bind(input.company_id)
            .bind(input.from)
            .bind(input.to)
            .fetch_all(&mut *ctx.conn)
            .await?
        } else {
            vec![]
        };

        let mut statistics: Vec<StatRow> =
            if ctx.actor.can("statistical_entry:read", input.company_id) {
                sqlx::query_as(
                    "SELECT sv.value_id, a.id AS statistical_account_id, a.code, a.name, a.unit,
                            sum(s.qty) AS qty
                     FROM dimension_set_value sv
                     JOIN statistical_entry s ON s.dimension_set_id = sv.set_id
                     JOIN statistical_account a ON a.id = s.statistical_account_id
                     WHERE sv.value_id = ANY ($1) AND s.company_id = $2
                       AND ($3::date IS NULL OR s.posting_date >= $3)
                       AND ($4::date IS NULL OR s.posting_date <= $4)
                     GROUP BY sv.value_id, a.id
                     ORDER BY a.code",
                )
                .bind(&ids)
                .bind(input.company_id)
                .bind(input.from)
                .bind(input.to)
                .fetch_all(&mut *ctx.conn)
                .await?
            } else {
                vec![]
            };

        let mut cost_objects = Vec::with_capacity(values.len());
        for (value_id, code, name, status, start_date, end_date, closed_on) in values {
            let accounts = take_of(&mut accounts, value_id, |r| r.value_id);
            let stock = take_of(&mut stock, value_id, |r| r.value_id);
            let statistics = take_of(&mut statistics, value_id, |r| r.value_id);
            cost_objects.push(CostObject {
                value_id,
                code,
                name,
                status,
                start_date,
                end_date,
                closed_on,
                debit: accounts.iter().map(|a| a.debit).sum(),
                credit: accounts.iter().map(|a| a.credit).sum(),
                cost: accounts
                    .iter()
                    .filter(|a| a.account_type == "expense" || a.account_type == "income")
                    .map(|a| a.amount)
                    .sum(),
                accounts,
                stock,
                statistics,
            });
        }
        Ok(ReportOutput {
            company_id: input.company_id,
            dimension_id: input.dimension_id,
            from: input.from,
            to: input.to,
            currency,
            cost_objects,
        })
    }
}

/// The rows of one value, taken out of `rows`.
fn take_of<T>(rows: &mut Vec<T>, value_id: Uuid, of: impl Fn(&T) -> Uuid) -> Vec<T> {
    let (taken, rest): (Vec<T>, Vec<T>) = std::mem::take(rows)
        .into_iter()
        .partition(|r| of(r) == value_id);
    *rows = rest;
    taken
}

/// Whether a table of another module is installed.
async fn installed(conn: &mut PgConnection, table: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(table)
        .fetch_one(&mut *conn)
        .await?)
}

// -------------------------------------------------------------- drill-down

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EntriesInput {
    /// The cost object: a dimension value id.
    value_id: Uuid,
    /// Only entries on this account.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "account", "key": "id" }))]
    account_id: Option<Uuid>,
    /// First posting date counted. Absent: from the beginning.
    from: Option<NaiveDate>,
    /// Last posting date counted. Absent: up to the latest.
    to: Option<NaiveDate>,
    /// At most this many rows of each kind, newest first (default 500, at most 5000).
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct EntryRow {
    posting_id: Uuid,
    posting_date: NaiveDate,
    document_id: Uuid,
    doc_type: String,
    number: Option<String>,
    source_line_id: Option<Uuid>,
    account_id: Uuid,
    account_code: String,
    debit: Decimal,
    credit: Decimal,
    memo: Option<String>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct MovementRow {
    posting_id: Uuid,
    posting_date: NaiveDate,
    document_id: Uuid,
    doc_type: String,
    number: Option<String>,
    source_line_id: Option<Uuid>,
    item_id: Uuid,
    item_code: String,
    warehouse_id: Uuid,
    qty: Decimal,
    value: Decimal,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct StatEntryRow {
    posting_id: Uuid,
    posting_date: NaiveDate,
    document_id: Uuid,
    doc_type: String,
    number: Option<String>,
    statistical_account_id: Uuid,
    code: String,
    unit: String,
    qty: Decimal,
    memo: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct EntriesOutput {
    value_id: Uuid,
    /// The general-ledger entries that carry the cost object.
    entries: Vec<EntryRow>,
    /// The stock movements for it, if the reader may read stock entries.
    stock: Vec<MovementRow>,
    /// Its statistical entries, if the reader may read them.
    statistics: Vec<StatEntryRow>,
}

pub(crate) struct CostObjectEntries;

#[async_trait]
impl Command for CostObjectEntries {
    type Input = EntriesInput;
    type Output = EntriesOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "gl.cost_object_entries",
            "The entries behind one cost object (a dimension value) over a period, newest first, \
             each with the document that posted it: general-ledger entries (optionally of one \
             account), stock movements and statistical quantities.",
        )
        .permission("gl_entry:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: EntriesInput) -> Result<EntriesOutput> {
        let company: Option<Uuid> =
            sqlx::query_scalar("SELECT company_id FROM dimension_value WHERE id = $1")
                .bind(input.value_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let company = company
            .filter(|company| ctx.actor.can("gl_entry:read", *company))
            .ok_or_else(|| Error::not_found("dimension_value"))?;
        let limit = input.limit.unwrap_or(500).clamp(1, 5000);
        let entries: Vec<EntryRow> = sqlx::query_as(
            "SELECT g.posting_id, g.posting_date, p.document_id, d.doc_type, d.number,
                    g.source_line_id, g.account_id, a.code AS account_code, g.debit, g.credit,
                    g.memo
             FROM dimension_set_value sv
             JOIN gl_entry g ON g.dimension_set_id = sv.set_id
             JOIN account a ON a.id = g.account_id
             JOIN posting p ON p.id = g.posting_id
             JOIN document d ON d.id = p.document_id
             WHERE sv.value_id = $1 AND g.company_id = $2
               AND ($3::uuid IS NULL OR g.account_id = $3)
               AND ($4::date IS NULL OR g.posting_date >= $4)
               AND ($5::date IS NULL OR g.posting_date <= $5)
             ORDER BY g.posting_date DESC, g.id DESC
             LIMIT $6",
        )
        .bind(input.value_id)
        .bind(company)
        .bind(input.account_id)
        .bind(input.from)
        .bind(input.to)
        .bind(limit)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let stock: Vec<MovementRow> = if input.account_id.is_none()
            && ctx.actor.can("stock_entry:read", company)
            && installed(&mut *ctx.conn, "stock_entry").await?
        {
            sqlx::query_as(
                "SELECT e.posting_id, e.posting_date, p.document_id, d.doc_type, d.number,
                        e.source_line_id, e.item_id, i.code AS item_code, e.warehouse_id,
                        e.qty, e.value
                 FROM stock_entry e
                 JOIN item i ON i.id = e.item_id
                 JOIN posting p ON p.id = e.posting_id
                 JOIN document d ON d.id = p.document_id
                 WHERE e.cost_object_id = $1 AND e.company_id = $2
                   AND ($3::date IS NULL OR e.posting_date >= $3)
                   AND ($4::date IS NULL OR e.posting_date <= $4)
                 ORDER BY e.posting_date DESC, e.id DESC
                 LIMIT $5",
            )
            .bind(input.value_id)
            .bind(company)
            .bind(input.from)
            .bind(input.to)
            .bind(limit)
            .fetch_all(&mut *ctx.conn)
            .await?
        } else {
            vec![]
        };
        let statistics: Vec<StatEntryRow> =
            if input.account_id.is_none() && ctx.actor.can("statistical_entry:read", company) {
                sqlx::query_as(
                    "SELECT s.posting_id, s.posting_date, p.document_id, d.doc_type, d.number,
                            s.statistical_account_id, a.code, a.unit, s.qty, s.memo
                     FROM dimension_set_value sv
                     JOIN statistical_entry s ON s.dimension_set_id = sv.set_id
                     JOIN statistical_account a ON a.id = s.statistical_account_id
                     JOIN posting p ON p.id = s.posting_id
                     JOIN document d ON d.id = p.document_id
                     WHERE sv.value_id = $1 AND s.company_id = $2
                       AND ($3::date IS NULL OR s.posting_date >= $3)
                       AND ($4::date IS NULL OR s.posting_date <= $4)
                     ORDER BY s.posting_date DESC, s.id DESC
                     LIMIT $5",
                )
                .bind(input.value_id)
                .bind(company)
                .bind(input.from)
                .bind(input.to)
                .bind(limit)
                .fetch_all(&mut *ctx.conn)
                .await?
            } else {
                vec![]
            };
        Ok(EntriesOutput {
            value_id: input.value_id,
            entries,
            stock,
            statistics,
        })
    }
}
