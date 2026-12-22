//! Quotes and trades: what the market settled at each day, and what the
//! company bought and sold.

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{RECORD_QUOTES, TRADE, clean, is_month, person};

/// The most quotes one call records.
const MAX_QUOTES: usize = 5000;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuoteInput {
    /// The futures contract; or name it by symbol, month (and for an
    /// option its type and strike).
    futures_contract_id: Option<Uuid>,
    /// The contract's symbol.
    symbol: Option<String>,
    /// The contract's month, YYYY-MM.
    month: Option<String>,
    /// An option's type: call or put.
    option_type: Option<String>,
    /// An option's strike.
    strike: Option<Decimal>,
    /// The day the price settled.
    quote_date: NaiveDate,
    /// The settlement price.
    price: Decimal,
    /// The source's own key of this quote: sending it again changes nothing,
    /// and with another price revises it.
    source_key: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordQuotesInput {
    /// The company the quotes are for.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// Where the quotes come from: the price service's name.
    source: String,
    /// The quotes, at most 5000.
    quotes: Vec<QuoteInput>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Rejected {
    /// The quote's place in the input, from 0.
    pub index: usize,
    pub reason: String,
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct RecordQuotesOutput {
    /// New quotes.
    pub recorded: usize,
    /// Quotes whose price changed.
    pub revised: usize,
    /// Quotes sent again as they were.
    pub unchanged: usize,
    pub rejected: Vec<Rejected>,
}

pub struct RecordQuotes;

/// The futures contract a quote names, of the company.
async fn resolve(ctx: &mut Ctx<'_>, company: Uuid, q: &QuoteInput) -> Result<Option<Uuid>> {
    if let Some(id) = q.futures_contract_id {
        return Ok(sqlx::query_scalar(
            "SELECT id FROM futures_contract WHERE id = $1 AND company_id = $2",
        )
        .bind(id)
        .bind(company)
        .fetch_optional(&mut *ctx.conn)
        .await?);
    }
    let (Some(symbol), Some(month)) = (&q.symbol, &q.month) else {
        return Ok(None);
    };
    Ok(sqlx::query_scalar(
        "SELECT id FROM futures_contract
         WHERE company_id = $1 AND symbol = $2 AND month = $3
           AND kind = CASE WHEN $4::text IS NULL THEN 'future' ELSE 'option' END
           AND COALESCE(option_type, '') = COALESCE($4, '')
           AND COALESCE(strike, -1) = COALESCE($5, -1)",
    )
    .bind(company)
    .bind(symbol.trim())
    .bind(month.trim())
    .bind(&q.option_type)
    .bind(q.strike)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

#[async_trait]
impl Command for RecordQuotes {
    type Input = RecordQuotesInput;
    type Output = RecordQuotesOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "futures_quote.record",
            "Record the settlement prices of futures and options contracts, as a price service sends \
             them (a service principal granted futures_quote:record): one per contract and \
             day, each with the source's own key. A quote sent again changes nothing; one \
             with another price revises the day's price. The source that recorded a day's \
             quote first holds it: another source's price for that day is rejected. Quotes \
             naming no contract of the company are returned as rejected, the rest are \
             recorded.",
        )
        .resource("futures_quote")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordQuotesInput) -> Result<RecordQuotesOutput> {
        let company = input.company_id;
        ctx.require(RECORD_QUOTES, company)?;
        let source = clean(Some(input.source), 100)
            .ok_or_else(|| Error::field("source", "name the source of the quotes"))?;
        if input.quotes.len() > MAX_QUOTES {
            return Err(Error::field(
                "quotes",
                format!("at most {MAX_QUOTES} quotes at once"),
            ));
        }
        let me = person(ctx.actor);
        let mut out = RecordQuotesOutput::default();
        let mut changed = false;
        for (index, q) in input.quotes.iter().enumerate() {
            let reject = |reason: &str| Rejected {
                index,
                reason: reason.into(),
            };
            let Some(key) = clean(Some(q.source_key.clone()), 200) else {
                out.rejected.push(reject("a quote needs its source_key"));
                continue;
            };
            if q.month.as_deref().is_some_and(|m| !is_month(m.trim())) {
                out.rejected.push(reject("month must be YYYY-MM"));
                continue;
            }
            let Some(contract) = resolve(ctx, company, q).await? else {
                out.rejected
                    .push(reject("no such futures contract of the company"));
                continue;
            };
            // The same quote from the source, or the day's quote of the
            // contract from another key.
            let by_key: Option<(Uuid, Uuid, NaiveDate, Decimal)> = sqlx::query_as(
                "SELECT id, futures_contract_id, quote_date, price FROM futures_quote
                 WHERE company_id = $1 AND source = $2 AND source_key = $3 FOR UPDATE",
            )
            .bind(company)
            .bind(&source)
            .bind(&key)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            if let Some((id, c, date, price)) = by_key {
                if c != contract || date != q.quote_date {
                    out.rejected.push(reject(
                        "the source_key was used for another contract or day",
                    ));
                } else if price == q.price {
                    out.unchanged += 1;
                } else {
                    sqlx::query(
                        "UPDATE futures_quote SET price = $2, revised_at = now() WHERE id = $1",
                    )
                    .bind(id)
                    .bind(q.price)
                    .execute(&mut *ctx.conn)
                    .await?;
                    out.revised += 1;
                    changed = true;
                }
                continue;
            }
            let day: Option<(Uuid, Decimal, String)> = sqlx::query_as(
                "SELECT id, price, source FROM futures_quote
                 WHERE futures_contract_id = $1 AND quote_date = $2 FOR UPDATE",
            )
            .bind(contract)
            .bind(q.quote_date)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            match day {
                // The source that recorded the day's quote first holds it:
                // another source does not overwrite it.
                Some((_, price, held_by)) if held_by != source => {
                    if price == q.price {
                        out.unchanged += 1;
                    } else {
                        out.rejected.push(reject(&format!(
                            "the day's quote of the contract is {held_by}'s: another source \
                             does not change it"
                        )));
                    }
                    continue;
                }
                Some((id, price, _)) => {
                    sqlx::query(
                        "UPDATE futures_quote SET price = $2, source = $3, source_key = $4,
                             revised_at = now()
                         WHERE id = $1",
                    )
                    .bind(id)
                    .bind(q.price)
                    .bind(&source)
                    .bind(&key)
                    .execute(&mut *ctx.conn)
                    .await?;
                    if price == q.price {
                        out.unchanged += 1;
                    } else {
                        out.revised += 1;
                    }
                }
                None => {
                    sqlx::query(
                        "INSERT INTO futures_quote (id, company_id, futures_contract_id,
                             quote_date, price, source, source_key, recorded_by)
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                    )
                    .bind(new_id())
                    .bind(company)
                    .bind(contract)
                    .bind(q.quote_date)
                    .bind(q.price)
                    .bind(&source)
                    .bind(&key)
                    .bind(me)
                    .execute(&mut *ctx.conn)
                    .await?;
                    out.recorded += 1;
                }
            }
            changed = true;
        }
        if !changed {
            ctx.no_change();
        }
        Ok(out)
    }
}

// ------------------------------------------------------------ trades

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordTradeInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The futures or options contract traded.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "futures_contract", "key": "id" }))]
    futures_contract_id: Uuid,
    /// buy or sell.
    side: String,
    /// How many contracts.
    lots: Decimal,
    /// The price traded at (an option's premium).
    price: Decimal,
    /// The day it was traded.
    trade_date: NaiveDate,
    /// The broker, a vendor of the company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "vendor", "key": "id" }))]
    broker_id: Option<Uuid>,
    /// The account at the broker.
    account_ref: Option<String>,
    /// The broker's or the source's own reference of the trade: recording
    /// it again returns the trade recorded before.
    external_ref: Option<String>,
    /// A note.
    note: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Trade {
    pub id: Uuid,
    pub company_id: Uuid,
    pub futures_contract_id: Uuid,
    pub side: String,
    pub lots: Decimal,
    pub price: Decimal,
    pub trade_date: NaiveDate,
    pub broker_id: Option<Uuid>,
    pub account_ref: Option<String>,
    pub external_ref: Option<String>,
    pub note: Option<String>,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
}

const TRADE_COLUMNS: &str = "id, company_id, futures_contract_id, side, lots, price, trade_date, \
    broker_id, account_ref, external_ref, note, created_by, created_at";

pub struct RecordTrade;

#[async_trait]
impl Command for RecordTrade {
    type Input = RecordTradeInput;
    type Output = Trade;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "hedge_trade.record",
            "Record a trade: lots of a futures or options contract bought or sold at a price on \
             a day, through a broker's account. Trades are kept as recorded; one is undone by \
             an opposite trade. A trade recorded again with the same external_ref returns the \
             first. Takes hedge_trade:record.",
        )
        .resource("hedge_trade")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordTradeInput) -> Result<Trade> {
        let company = input.company_id;
        ctx.require(TRADE, company)?;
        let external = clean(input.external_ref, 200);
        if let Some(external) = &external {
            let found: Option<Trade> = sqlx::query_as(&format!(
                "SELECT {TRADE_COLUMNS} FROM hedge_trade WHERE company_id = $1 AND external_ref = $2"
            ))
            .bind(company)
            .bind(external)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            if let Some(found) = found {
                ctx.no_change();
                return Ok(found);
            }
        }
        if !["buy", "sell"].contains(&input.side.as_str()) {
            return Err(Error::field("side", "must be buy or sell"));
        }
        if input.lots <= Decimal::ZERO {
            return Err(Error::field("lots", "must be more than zero"));
        }
        let active: Option<bool> = sqlx::query_scalar(
            "SELECT active FROM futures_contract WHERE id = $1 AND company_id = $2",
        )
        .bind(input.futures_contract_id)
        .bind(company)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        match active {
            None => {
                return Err(Error::field(
                    "futures_contract_id",
                    "no such futures contract of the company",
                ));
            }
            Some(false) => {
                return Err(Error::field(
                    "futures_contract_id",
                    "the futures contract is inactive",
                ));
            }
            Some(true) => {}
        }
        if let Some(broker) = input.broker_id {
            erpcraft_kernel::entity::get(ctx, "vendor", broker)
                .await
                .map_err(|_| Error::field("broker_id", "no such vendor"))?;
        }
        let id = new_id();
        sqlx::query(
            "INSERT INTO hedge_trade (id, company_id, futures_contract_id, side, lots, price,
                 trade_date, broker_id, account_ref, external_ref, note, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(id)
        .bind(company)
        .bind(input.futures_contract_id)
        .bind(&input.side)
        .bind(input.lots)
        .bind(input.price)
        .bind(input.trade_date)
        .bind(input.broker_id)
        .bind(clean(input.account_ref, 100))
        .bind(&external)
        .bind(clean(input.note, 2000))
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("hedge_trade", id);
        Ok(sqlx::query_as(&format!(
            "SELECT {TRADE_COLUMNS} FROM hedge_trade WHERE id = $1"
        ))
        .bind(id)
        .fetch_one(&mut *ctx.conn)
        .await?)
    }
}
