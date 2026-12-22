//! Positions and marking them to market. A trade gains, at a quote, its
//! lots times the contract's size times the quote less its price (bought),
//! or the price less the quote (sold); lots bought and sold again net out
//! to what they realized. A mark posts that gain or loss per currency at a
//! period's end, the derivatives account against gains and losses, and is
//! reversed (on the next period's first day, by default) before the next.

use std::collections::BTreeMap;

use chrono::{Days, NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id,
    round_money, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{MARK, READ, call, person, steps};

/// One futures contract's position as of a day.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct ContractPosition {
    pub futures_contract_id: Uuid,
    pub symbol: String,
    pub month: String,
    /// future or option.
    pub kind: String,
    pub option_type: Option<String>,
    pub strike: Option<Decimal>,
    pub unit_size: Decimal,
    pub currency: String,
    /// Lots bought less lots sold: above zero is long.
    pub net_lots: Decimal,
    /// The net lots in the commodity's unit.
    pub net_qty: Decimal,
    /// The last quote on or before the day.
    pub quote_date: Option<NaiveDate>,
    pub quote_price: Option<Decimal>,
    /// What the trades gained (above zero) or lost at the quote; unknown
    /// without one.
    pub value: Option<Decimal>,
}

async fn positions(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    as_of: NaiveDate,
    symbol: Option<&str>,
) -> Result<Vec<ContractPosition>> {
    Ok(sqlx::query_as(
        "SELECT f.id AS futures_contract_id, f.symbol, f.month, f.kind, f.option_type, f.strike,
                f.unit_size, f.currency,
                sum(CASE WHEN t.side = 'buy' THEN t.lots ELSE -t.lots END) AS net_lots,
                sum(CASE WHEN t.side = 'buy' THEN t.lots ELSE -t.lots END) * f.unit_size
                    AS net_qty,
                q.quote_date, q.price AS quote_price,
                sum(CASE WHEN t.side = 'buy' THEN 1 ELSE -1 END * t.lots * f.unit_size
                    * (q.price - t.price)) AS value
         FROM futures_contract f
         JOIN hedge_trade t ON t.futures_contract_id = f.id AND t.trade_date <= $2
         LEFT JOIN LATERAL (
             SELECT quote_date, price FROM futures_quote
             WHERE futures_contract_id = f.id AND quote_date <= $2
             ORDER BY quote_date DESC LIMIT 1
         ) q ON true
         WHERE f.company_id = $1 AND ($3::text IS NULL OR f.symbol = $3)
         GROUP BY f.id, q.quote_date, q.price
         ORDER BY f.symbol, f.month, f.kind, f.option_type, f.strike",
    )
    .bind(company)
    .bind(as_of)
    .bind(symbol)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PositionsInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The day; today when omitted.
    as_of: Option<NaiveDate>,
    /// Only this symbol.
    symbol: Option<String>,
}

/// The net position of a symbol and month.
#[derive(Debug, Serialize, JsonSchema)]
pub struct NetRow {
    pub symbol: Option<String>,
    pub month: Option<String>,
    /// Futures bought less sold, in the commodity's unit.
    pub futures_qty: Decimal,
    /// Options bought less sold, in the commodity's unit (not weighted by
    /// their delta).
    pub options_qty: Decimal,
    /// Bought less sold on contracts whose futures price is not fixed
    /// yet; unknown without a module that keeps such contracts.
    pub physical_qty: Option<Decimal>,
    /// Physical and futures together: what is left exposed to the price.
    pub net_qty: Decimal,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PositionsOutput {
    pub as_of: NaiveDate,
    /// Per futures contract.
    pub contracts: Vec<ContractPosition>,
    /// Per symbol and month, with the physical side.
    pub net: Vec<NetRow>,
    /// Whether the physical side was read.
    pub physical_known: bool,
}

pub struct Positions;

fn decimal_of(value: &Value) -> Decimal {
    erpcraft_kernel::document::body::decimal(value).unwrap_or_default()
}

#[async_trait]
impl Command for Positions {
    type Input = PositionsInput;
    type Output = PositionsOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "hedging.positions",
            "A company's hedge positions as of a day: per futures or options contract the net \
             lots, the last quote and what the trades gained or lost at it; and per symbol and \
             month the futures and options held with the physical exposure of contracts whose \
             futures price is not fixed (read through commodity_contract.exposure, when installed and \
             readable by the caller), and the net of both. Takes hedge_trade:read.",
        )
        .resource("hedge_trade")
        .target(false)
        .report("Hedge positions")
        .rows("net")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PositionsInput) -> Result<PositionsOutput> {
        let company = input.company_id;
        ctx.require(READ, company)?;
        let as_of = input.as_of.unwrap_or_else(|| Utc::now().date_naive());
        let symbol = input.symbol.map(|s| s.trim().to_owned());
        let contracts = positions(ctx, company, as_of, symbol.as_deref()).await?;
        type Key = (Option<String>, Option<String>);
        let mut net: BTreeMap<Key, NetRow> = BTreeMap::new();
        let row = |key: &Key| NetRow {
            symbol: key.0.clone(),
            month: key.1.clone(),
            futures_qty: Decimal::ZERO,
            options_qty: Decimal::ZERO,
            physical_qty: None,
            net_qty: Decimal::ZERO,
        };
        for c in &contracts {
            let key = (Some(c.symbol.clone()), Some(c.month.clone()));
            let r = net.entry(key.clone()).or_insert_with(|| row(&key));
            if c.kind == "option" {
                r.options_qty += c.net_qty;
            } else {
                r.futures_qty += c.net_qty;
            }
        }
        // The physical side, as the caller may read it.
        let exposure = if ctx
            .kernel
            .registry()
            .has_command("commodity_contract.exposure")
        {
            call(
                ctx,
                "commodity_contract.exposure",
                json!({ "company_id": company, "futures_symbol": symbol }),
                None,
            )
            .await
            .ok()
        } else {
            None
        };
        let physical_known = exposure.is_some();
        if let Some(exposure) = exposure {
            for e in exposure["rows"].as_array().into_iter().flatten() {
                let text = |f: &str| e[f].as_str().map(str::to_owned);
                let key = (text("futures_symbol"), text("futures_month"));
                let r = net.entry(key.clone()).or_insert_with(|| row(&key));
                *r.physical_qty.get_or_insert(Decimal::ZERO) += decimal_of(&e["net_qty"]);
            }
            for r in net.values_mut() {
                r.physical_qty.get_or_insert(Decimal::ZERO);
            }
        }
        let net = net
            .into_values()
            .map(|mut r| {
                r.net_qty = r.futures_qty + r.physical_qty.unwrap_or_default();
                r
            })
            .collect();
        Ok(PositionsOutput {
            as_of,
            contracts,
            net,
            physical_known,
        })
    }
}

// ------------------------------------------------------------ mark

/// Whether a rate from `currency` to `base` applies on `day`, either way
/// round; `None` when the caller may not read rates (or none are kept),
/// and posting finds out.
async fn rate_known(ctx: &mut Ctx<'_>, currency: &str, base: &str, day: NaiveDate) -> Option<bool> {
    if ctx.kernel.registry().entity("exchange_rate").is_err() {
        return None;
    }
    let mut found = false;
    for (from, to) in [(currency, base), (base, currency)] {
        let query = erpcraft_kernel::entity::ListQuery {
            filters: vec![
                ("from_currency".into(), from.into()),
                ("to_currency".into(), to.into()),
            ],
            sort: vec!["rate_date".into()],
            limit: Some(1),
            skip_total: true,
            ..Default::default()
        };
        let page = erpcraft_kernel::entity::list(ctx, "exchange_rate", &query)
            .await
            .ok()?;
        found |= page.items.first().is_some_and(|r| {
            r["rate_date"]
                .as_str()
                .and_then(|d| d.parse::<NaiveDate>().ok())
                .is_some_and(|d| d <= day)
        });
    }
    Some(found)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PostMarkInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The period's end: trades up to it are marked at the last quote on or
    /// before it, and the journal entries are dated it.
    period_end: NaiveDate,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct MarkOutput {
    pub id: Uuid,
    pub period_end: NaiveDate,
    /// posted or reversed.
    pub status: String,
    /// Per currency: the amount gained (above zero) or lost, and its journal
    /// entry.
    pub journals: Value,
    pub lines: Vec<ContractPosition>,
}

pub struct PostMark;

#[async_trait]
impl Command for PostMark {
    type Input = PostMarkInput;
    type Output = MarkOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "hedge_mark.post",
            "Mark a company's futures and options trades to market at a period's end: each \
             contract's trades at its last quote on or before the day. Per currency, a gain \
             debits the derivatives account and credits gains and losses, a loss the other \
             way (hedging_settings), through document.create and journal_entry.post as the \
             caller. Refused while an earlier mark stands (reverse it first) and while a \
             contract traded has no quote. Takes hedge_mark:post.",
        )
        .resource("hedge_mark")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostMarkInput) -> Result<MarkOutput> {
        let company = input.company_id;
        ctx.require(MARK, company)?;
        // One mark of a company at a time.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 11))")
            .bind(company)
            .execute(&mut *ctx.conn)
            .await?;
        let standing: Option<NaiveDate> = sqlx::query_scalar(
            "SELECT period_end FROM hedge_mark WHERE company_id = $1 AND status = 'posted'",
        )
        .bind(company)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if let Some(day) = standing {
            return Err(Error::state(format!(
                "the mark of {day} stands: reverse it (hedge_mark.reverse) before marking again"
            )));
        }
        let accounts: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "SELECT derivative_account_id, gain_loss_account_id FROM hedging_settings
             WHERE company_id = $1",
        )
        .bind(company)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some((Some(derivative), Some(gain_loss))) = accounts else {
            return Err(Error::state(
                "set the derivatives and the gains and losses accounts in hedging_settings",
            ));
        };
        let lines = positions(ctx, company, input.period_end, None).await?;
        let unquoted: Vec<String> = lines
            .iter()
            .filter(|l| l.value.is_none())
            .map(|l| format!("{} {}", l.symbol, l.month))
            .collect();
        if !unquoted.is_empty() {
            return Err(Error::state(format!(
                "no quote on or before {} for {}",
                input.period_end,
                unquoted.join(", ")
            )));
        }
        let base = erpcraft_kernel::company::base_currency(&mut *ctx.conn, company).await?;
        let mut by_currency: BTreeMap<String, Decimal> = BTreeMap::new();
        for l in &lines {
            let decimals = {
                let d: Option<i16> =
                    sqlx::query_scalar("SELECT decimals FROM currency WHERE code = $1")
                        .bind(&l.currency)
                        .fetch_optional(&mut *ctx.conn)
                        .await?;
                d.map(|d| d as u32).unwrap_or(2)
            };
            *by_currency.entry(l.currency.clone()).or_default() +=
                round_money(l.value.unwrap_or_default(), decimals);
        }
        // Every currency checked before anything is posted: one the books
        // do not know, or one without a rate to the accounting currency
        // on the day (where the caller may read rates), refuses the mark.
        for currency in by_currency.keys().filter(|c| **c != base) {
            let known: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM currency WHERE code = $1)")
                    .bind(currency)
                    .fetch_one(&mut *ctx.conn)
                    .await?;
            if !known {
                return Err(Error::state(format!(
                    "{currency}, the currency of a contract traded, is not a known currency"
                )));
            }
            if rate_known(ctx, currency, &base, input.period_end).await == Some(false) {
                return Err(Error::state(format!(
                    "an exchange rate from {currency} to {base} on or before {} is needed to \
                     mark",
                    input.period_end
                )));
            }
        }
        let id = new_id();
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM hedge_mark WHERE company_id = $1")
            .bind(company)
            .fetch_one(&mut *ctx.conn)
            .await?;
        sqlx::query(
            "INSERT INTO hedge_mark (id, company_id, period_end, created_by)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(company)
        .bind(input.period_end)
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        for l in &lines {
            sqlx::query(
                "INSERT INTO hedge_mark_line (id, mark_id, company_id, futures_contract_id,
                     net_lots, quote_date, quote_price, currency, value)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
            )
            .bind(new_id())
            .bind(id)
            .bind(company)
            .bind(l.futures_contract_id)
            .bind(l.net_lots)
            .bind(l.quote_date)
            .bind(l.quote_price)
            .bind(&l.currency)
            .bind(l.value.unwrap_or_default().round_dp(4))
            .execute(&mut *ctx.conn)
            .await?;
        }
        // The journal entries last, each made once (see `steps`): after a
        // failure part way, a retry by anyone and for any day reuses what
        // an earlier attempt posted when it holds the same, and reverses
        // it otherwise, instead of posting a currency twice.
        let prefix = format!("hedge_mark:{company}:{n}:");
        let mut journals = vec![];
        let mut wanted = std::collections::BTreeSet::new();
        for (currency, amount) in &by_currency {
            let scope = format!("{prefix}{currency}");
            if amount.is_zero() {
                journals.push(json!({ "currency": currency, "amount": amount,
                                      "journal_entry_id": null }));
                continue;
            }
            wanted.insert(scope.clone());
            let mut je = None;
            if !ctx.is_trial() {
                let (debit, credit) = if *amount > Decimal::ZERO {
                    (derivative, gain_loss)
                } else {
                    (gain_loss, derivative)
                };
                let abs = amount.abs();
                let line_currency = (*currency != base).then(|| currency.clone());
                let memo = format!("Mark to market of hedges at {}", input.period_end);
                let entry = json!({ "doc_type": "journal_entry", "company_id": company,
                                    "doc_date": input.period_end, "memo": memo,
                                    "body": { "lines": [
                                        { "account_id": debit, "debit": abs,
                                          "currency": line_currency, "memo": memo },
                                        { "account_id": credit, "credit": abs,
                                          "currency": line_currency, "memo": memo },
                                    ] } });
                je = Some(steps::journal(ctx, &scope, &entry).await?);
            }
            journals.push(json!({ "currency": currency, "amount": amount,
                                  "journal_entry_id": je }));
        }
        // What an earlier attempt posted for a currency this mark has no
        // entry for is undone.
        if !ctx.is_trial() {
            for scope in steps::scopes(ctx, &prefix).await? {
                if !wanted.contains(&scope) {
                    steps::withdraw_journal(ctx, &scope, input.period_end).await?;
                }
            }
        }
        let journals = Value::Array(journals);
        sqlx::query("UPDATE hedge_mark SET journals = $2 WHERE id = $1")
            .bind(id)
            .bind(&journals)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("hedge_mark", id);
        Ok(MarkOutput {
            id,
            period_end: input.period_end,
            status: "posted".into(),
            journals,
            lines,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReverseMarkInput {
    /// The mark.
    id: Uuid,
    /// The day the reversal is posted; the day after the period's end when
    /// omitted.
    posting_date: Option<NaiveDate>,
}

pub struct ReverseMark;

#[async_trait]
impl Command for ReverseMark {
    type Input = ReverseMarkInput;
    type Output = MarkOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "hedge_mark.reverse",
            "Reverse a mark to market: its journal entries are reversed (journal_entry.reverse) \
             on the day given, the day after the period's end by default, so that the next \
             mark starts afresh. Takes hedge_mark:post.",
        )
        .resource("hedge_mark")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReverseMarkInput) -> Result<MarkOutput> {
        let found: Option<(Uuid, NaiveDate, String, Value)> = sqlx::query_as(
            "SELECT company_id, period_end, status, journals FROM hedge_mark WHERE id = $1
             FOR UPDATE",
        )
        .bind(input.id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some((company, period_end, status, journals)) = found else {
            return Err(Error::not_found("hedge_mark"));
        };
        if !ctx.actor.can(READ, company) && !ctx.actor.can(MARK, company) {
            return Err(Error::not_found("hedge_mark"));
        }
        ctx.require(MARK, company)?;
        ctx.touch("hedge_mark", input.id);
        let lines: Vec<ContractPosition> = vec![];
        if status == "reversed" {
            ctx.no_change();
            return Ok(MarkOutput {
                id: input.id,
                period_end,
                status,
                journals,
                lines,
            });
        }
        let on = input.posting_date.unwrap_or_else(|| {
            period_end
                .checked_add_days(Days::new(1))
                .unwrap_or(period_end)
        });
        if on < period_end {
            return Err(Error::field(
                "posting_date",
                "a reversal is not dated before the mark",
            ));
        }
        sqlx::query("UPDATE hedge_mark SET status = 'reversed', reversed_on = $2 WHERE id = $1")
            .bind(input.id)
            .bind(on)
            .execute(&mut *ctx.conn)
            .await?;
        if !ctx.is_trial() {
            for j in journals.as_array().into_iter().flatten() {
                if let Some(je) = j["journal_entry_id"].as_str() {
                    call(
                        ctx,
                        "journal_entry.reverse",
                        json!({ "id": je, "posting_date": on }),
                        Some(format!("hedge_mark:{}:{je}:reverse", input.id)),
                    )
                    .await?;
                }
            }
        }
        Ok(MarkOutput {
            id: input.id,
            period_end,
            status: "reversed".into(),
            journals,
            lines,
        })
    }
}
