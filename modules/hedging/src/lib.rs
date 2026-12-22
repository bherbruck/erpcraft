//! Hedging: futures and options contracts, their daily quotes, trades in
//! them, the net position per commodity and month, and marking them to
//! market at a period's end. See "Hedging" in ARCHITECTURE.md.
//!
//! A futures contract is one month of a commodity on an exchange (its
//! symbol, month and unit size), or an option on it (call or put, at a
//! strike). Quotes are the settlement prices of a day, recorded by a price
//! service (a service principal) with a durable key per quote, so sending one again
//! changes nothing and a corrected price revises it. Trades buy or sell
//! lots at a price, through a broker's account. The net position of a
//! symbol and month adds the physical exposure of contracts whose futures
//! price is not fixed yet, read from `commodity_contract.exposure` when a
//! module that keeps such contracts is installed. At a period's end the
//! trades are marked to market by a journal entry (the derivative account
//! against gains and losses), which is reversed before the next mark.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables; it reads the physical side and posts to the general
//! ledger through published commands, by name.

use std::sync::Arc;

use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{
    Actor, Ctx, DynCommand, EntityMeta, Error, FieldMeta, FieldType, Migration, Module, Registry,
    Result, command,
};
use serde_json::{Map, Value};
use uuid::Uuid;

mod mark;
mod market;
mod steps;

/// Record quotes: given to a price service's service principal.
pub const RECORD_QUOTES: &str = "futures_quote:record";
/// Record trades.
pub const TRADE: &str = "hedge_trade:record";
/// Mark positions to market and reverse a mark.
pub const MARK: &str = "hedge_mark:post";
/// Read positions.
pub const READ: &str = "hedge_trade:read";

pub struct HedgingModule;

impl Module for HedgingModule {
    fn name(&self) -> &'static str {
        "hedging"
    }

    fn label(&self) -> String {
        "Hedging".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    /// The physical side of a position is read from contracts whose
    /// futures price is open, when a module that keeps them is installed.
    fn optional_dependencies(&self) -> Vec<&'static str> {
        vec!["commodity_contracts"]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "hedging",
                sql: include_str!("../migrations/0001_hedging.sql"),
            },
            Migration {
                version: 2,
                name: "hedge_step",
                sql: include_str!("../migrations/0002_hedge_step.sql"),
            },
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        entities()
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(market::RecordQuotes),
            command(market::RecordTrade),
            command(mark::Positions),
            command(mark::PostMark),
            command(mark::ReverseMark),
        ]
    }
}

fn entities() -> Vec<EntityMeta> {
    let company = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .required()
            .immutable()
    };
    let contract = || {
        FieldMeta::new(
            "futures_contract_id",
            "Futures contract",
            FieldType::link("futures_contract"),
        )
    };
    let user = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::link("user"));
    vec![
        EntityMeta::new("hedging_settings", "Hedging settings")
            .field(company())
            .field(
                FieldMeta::new(
                    "derivative_account_id",
                    "Derivatives account",
                    FieldType::link("account"),
                )
                .help("The balance sheet side of a mark to market: what open positions are worth."),
            )
            .field(
                FieldMeta::new(
                    "gain_loss_account_id",
                    "Gains and losses account",
                    FieldType::link("account"),
                )
                .help("The income statement side of a mark to market."),
            )
            .order_by(&["company_id"])
            .company_field("company_id"),
        EntityMeta::new("futures_contract", "Futures contract")
            .field(company())
            .field(
                FieldMeta::new("symbol", "Symbol", FieldType::Text)
                    .required()
                    .immutable()
                    .help(
                        "The exchange's symbol of the commodity, as quotes and contracts name it.",
                    ),
            )
            .field(FieldMeta::new("name", "Name", FieldType::Text))
            .field(FieldMeta::new("exchange", "Exchange", FieldType::Text))
            .field(
                FieldMeta::new(
                    "kind",
                    "Kind",
                    FieldType::labelled(&[("future", "Future"), ("option", "Option")]),
                )
                .immutable()
                .help("future unless option."),
            )
            .field(
                FieldMeta::new("month", "Month", FieldType::Text)
                    .required()
                    .immutable()
                    .help("The delivery month, YYYY-MM."),
            )
            .field(
                FieldMeta::new(
                    "option_type",
                    "Option type",
                    FieldType::labelled(&[("call", "Call"), ("put", "Put")]),
                )
                .immutable()
                .help("For an option: call or put."),
            )
            .field(
                FieldMeta::new("strike", "Strike", FieldType::Decimal)
                    .unit_price()
                    .immutable()
                    .help("For an option: its strike price."),
            )
            .field(
                FieldMeta::new("unit_size", "Contract size", FieldType::Decimal)
                    .quantity()
                    .required()
                    .immutable()
                    .help("How much of the commodity one contract is, in its unit."),
            )
            .field(FieldMeta::new("uom", "Unit", FieldType::Text))
            .field(
                FieldMeta::new(
                    "currency",
                    "Currency",
                    FieldType::link_by("currency", "code"),
                )
                .required()
                .immutable(),
            )
            .field(
                FieldMeta::new("item_id", "Item", FieldType::link("item"))
                    .help("The item it hedges, when one."),
            )
            .field(FieldMeta::new(
                "last_trade_date",
                "Last trading day",
                FieldType::Date,
            ))
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly())
            .order_by(&["symbol", "month"])
            .search(&["symbol", "name", "exchange"])
            .active_field("active")
            .company_field("company_id")
            .validator(validate_contract),
        EntityMeta::new("futures_quote", "Futures quote")
            .field(company())
            .field(contract())
            .field(FieldMeta::new("quote_date", "Date", FieldType::Date))
            .field(FieldMeta::new("price", "Settlement price", FieldType::Decimal).unit_price())
            .field(FieldMeta::new("source", "Source", FieldType::Text))
            .field(FieldMeta::new("source_key", "Source key", FieldType::Text))
            .field(user("recorded_by", "Recorded by"))
            .field(FieldMeta::new(
                "recorded_at",
                "Recorded",
                FieldType::Timestamp,
            ))
            .field(FieldMeta::new(
                "revised_at",
                "Revised",
                FieldType::Timestamp,
            ))
            .order_by(&["futures_contract_id", "quote_date"])
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("hedge_trade", "Hedge trade")
            .field(company())
            .field(contract())
            .field(FieldMeta::new(
                "side",
                "Side",
                FieldType::labelled(&[("buy", "Buy"), ("sell", "Sell")]),
            ))
            .field(FieldMeta::new("lots", "Lots", FieldType::Decimal).quantity())
            .field(FieldMeta::new("price", "Price", FieldType::Decimal).unit_price())
            .field(FieldMeta::new("trade_date", "Trade date", FieldType::Date))
            .field(FieldMeta::new(
                "broker_id",
                "Broker",
                FieldType::link("vendor"),
            ))
            .field(FieldMeta::new("account_ref", "Account", FieldType::Text))
            .field(FieldMeta::new("external_ref", "Reference", FieldType::Text))
            .field(FieldMeta::new("note", "Note", FieldType::Text))
            .field(user("created_by", "Recorded by"))
            .field(FieldMeta::new(
                "created_at",
                "Recorded",
                FieldType::Timestamp,
            ))
            .order_by(&["trade_date", "created_at"])
            .search(&["external_ref", "account_ref", "note"])
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("hedge_mark", "Mark to market")
            .field(company())
            .field(FieldMeta::new("period_end", "Period end", FieldType::Date))
            .field(FieldMeta::new(
                "status",
                "Status",
                FieldType::labelled(&[("posted", "Posted"), ("reversed", "Reversed")]),
            ))
            .field(
                FieldMeta::new("journals", "Journal entries", FieldType::Json)
                    .help("Per currency: the amount gained (above zero) or lost, and its entry."),
            )
            .field(FieldMeta::new(
                "reversed_on",
                "Reversed on",
                FieldType::Date,
            ))
            .field(user("created_by", "Posted by"))
            .field(FieldMeta::new("created_at", "Posted", FieldType::Timestamp))
            .order_by(&["period_end"])
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("hedge_mark_line", "Mark to market line")
            .field(FieldMeta::new(
                "mark_id",
                "Mark",
                FieldType::link("hedge_mark"),
            ))
            .field(contract())
            .field(FieldMeta::new("net_lots", "Net lots", FieldType::Decimal).quantity())
            .field(FieldMeta::new("quote_date", "Quote date", FieldType::Date))
            .field(FieldMeta::new("quote_price", "Quote", FieldType::Decimal).unit_price())
            .field(FieldMeta::new("currency", "Currency", FieldType::Text))
            .field(FieldMeta::new("value", "Gain or loss", FieldType::Decimal).money())
            .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
            .order_by(&["mark_id"])
            .child_of("hedge_mark", "mark_id")
            .company_field("company_id")
            .read_only(),
    ]
}

fn validate_contract(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    check_contract(data)
}

fn check_contract(data: &Map<String, Value>) -> Result<()> {
    if let Some(month) = data.get("month")
        && !month.as_str().is_some_and(is_month)
    {
        return Err(Error::field("month", "must be a month, YYYY-MM"));
    }
    let given = |f: &str| data.get(f).is_some_and(|v| !v.is_null());
    if data.contains_key("kind") || given("option_type") || given("strike") {
        let option = data.get("kind").and_then(Value::as_str) == Some("option");
        if option != given("option_type") || option != given("strike") {
            return Err(Error::field(
                "option_type",
                "an option names its type and strike, and a future neither",
            ));
        }
    }
    Ok(())
}

/// Whether `text` is a month, YYYY-MM.
pub(crate) fn is_month(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 7
        && b[4] == b'-'
        && b[..4].iter().chain(&b[5..]).all(u8::is_ascii_digit)
        && ("01"..="12").contains(&&text[5..])
}

/// The person behind the actor: the person at a device, else the actor.
pub(crate) fn person(actor: &Actor) -> Uuid {
    actor.acting_user_id().unwrap_or(actor.user_id)
}

/// Text from a person or a price service: control characters out, at most `max`
/// characters, trimmed; `None` when nothing is left.
pub(crate) fn clean(text: Option<String>, max: usize) -> Option<String> {
    text.map(|t| {
        t.chars()
            .filter(|c| !c.is_control())
            .take(max)
            .collect::<String>()
            .trim()
            .to_owned()
    })
    .filter(|t| !t.is_empty())
}

/// Run another module's command by name, as the caller, in a transaction
/// of its own. Refused plainly when no installed module has it.
pub(crate) async fn call(
    ctx: &Ctx<'_>,
    name: &str,
    input: Value,
    key: Option<String>,
) -> Result<Value> {
    if !ctx.kernel.registry().has_command(name) {
        return Err(Error::state(format!(
            "no installed module provides {name}: this cannot be done here"
        )));
    }
    execute(
        ctx.kernel,
        ctx.actor,
        name,
        input,
        Options {
            idempotency_key: key,
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn an_option_names_its_type_and_strike() {
        assert!(check_contract(&map(json!({ "kind": "future", "month": "2027-03" }))).is_ok());
        assert!(
            check_contract(&map(
                json!({ "kind": "option", "option_type": "call", "strike": "4.5" })
            ))
            .is_ok()
        );
        assert!(check_contract(&map(json!({ "kind": "option" }))).is_err());
        assert!(check_contract(&map(json!({ "kind": "future", "strike": "4" }))).is_err());
        assert!(check_contract(&map(json!({ "month": "2027-3" }))).is_err());
    }
}
