//! Commodity contracts: purchase and sale contracts for a quantity of an
//! item over a delivery window, priced when they are made or later. See
//! "Commodity contracts" in ARCHITECTURE.md.
//!
//! A contract is with a party (the vendor of a purchase, the customer of
//! a sale) for a quantity of an item in its stock unit, with a tolerance,
//! a delivery window and a place. How it is priced:
//!
//! - `flat`: a fixed price, priced in full when it is made;
//! - `basis`: the basis is agreed now, the futures price of a named month
//!   later, in one or more fixings;
//! - `hedge_to_arrive`: the futures price is agreed now, the basis later;
//! - `price_later`: goods are delivered now and priced later, in full;
//! - `minimum_price`: priced later, never below an agreed floor.
//!
//! Each fixing prices part of the quantity (`commodity_contract.price`);
//! a change to a contract is an amendment, kept with what it changed.
//! Deliveries (posted purchase receipts or sales deliveries, or finished
//! scale tickets when a module that keeps them is installed) are applied
//! to contracts, first in first out or to one chosen, with what goes past
//! a contract's quantity and tolerance left to a policy. Settlement drafts
//! the vendor or sales invoice of priced, delivered quantity through
//! `document.create`; goods delivered and not yet settled can be held at
//! their value (the fixed price, or a provisional one for what is not
//! priced) by a journal entry that the next accrual reverses, so pricing
//! and settlement true it up.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables. Documents are read with the kernel's document API, as
//! the caller may read them, and everything it posts goes through
//! published commands by name.

use std::sync::Arc;

use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{
    Actor, Ctx, Decimal, DynCommand, EntityMeta, Error, FieldMeta, FieldType, Migration, Module,
    PolicyPoint, Result, command,
};
use serde_json::Value;
use uuid::Uuid;

mod accrual;
mod apply;
mod contract;
mod pricing;
mod report;
mod settle;
mod steps;

/// Make, amend, close and cancel contracts.
pub const MANAGE: &str = "commodity_contract:manage";
/// Fix the price of contracts.
pub const PRICE: &str = "commodity_contract:price";
/// Apply deliveries to contracts and take them off again.
pub const APPLY: &str = "commodity_contract:apply";
/// Draft invoices for contracts and post their accruals.
pub const SETTLE: &str = "commodity_contract:settle";
/// Read contracts and their positions.
pub const READ: &str = "commodity_contract:read";

pub(crate) const OVER_DELIVERY: &str = "commodity_contract.over_delivery";
pub(crate) const CLOSE_SHORT: &str = "commodity_contract.close_short";
pub(crate) const ACCRUAL: &str = "commodity_contract.accrual";
pub(crate) const PROVISIONAL_PRICE: &str = "commodity_contract.provisional_price";

/// The ways a contract is priced.
pub const PRICING_TYPES: [&str; 5] = [
    "flat",
    "basis",
    "hedge_to_arrive",
    "price_later",
    "minimum_price",
];

pub struct CommodityContractsModule;

impl Module for CommodityContractsModule {
    fn name(&self) -> &'static str {
        "commodity_contracts"
    }

    fn label(&self) -> String {
        "Commodity contracts".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    /// Scale tickets are applied when a module that keeps them is
    /// installed; asked by command name.
    fn optional_dependencies(&self) -> Vec<&'static str> {
        vec!["weighing"]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "commodity_contracts",
                sql: include_str!("../migrations/0001_commodity_contracts.sql"),
            },
            Migration {
                version: 2,
                name: "commodity_step",
                sql: include_str!("../migrations/0002_commodity_step.sql"),
            },
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        entities()
    }

    fn policies(&self) -> Vec<PolicyPoint> {
        policies()
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(contract::Create),
            command(contract::Amend),
            command(contract::Close),
            command(contract::Cancel),
            command(contract::Show),
            command(pricing::Price),
            command(apply::Apply),
            command(apply::Unapply),
            command(settle::Settle),
            command(accrual::Accrue),
            command(report::Positions),
            command(report::Exposure),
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
            "contract_id",
            "Contract",
            FieldType::link("commodity_contract"),
        )
    };
    let user = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::link("user"));
    let price = |name: &str, label: &str| {
        FieldMeta::new(name, label, FieldType::Decimal)
            .unit_price()
            .currency_in("currency")
    };
    vec![
        EntityMeta::new("commodity_contract_settings", "Commodity contract settings")
            .field(company())
            .field(
                FieldMeta::new(
                    "purchase_account_id",
                    "Purchases account",
                    FieldType::link("account"),
                )
                .help(
                    "Purchases: what a settlement of a contract without an order line is \
                     charged to, and the debit of an accrual.",
                ),
            )
            .field(
                FieldMeta::new(
                    "purchase_accrual_account_id",
                    "Purchases accrued",
                    FieldType::link("account"),
                )
                .help("Purchases: what is owed for goods delivered and not yet invoiced."),
            )
            .field(
                FieldMeta::new(
                    "sale_account_id",
                    "Sales account",
                    FieldType::link("account"),
                )
                .help(
                    "Sales: what a settlement of a contract without an order line \
                         credits, and the credit of an accrual.",
                ),
            )
            .field(
                FieldMeta::new(
                    "sale_accrual_account_id",
                    "Sales accrued",
                    FieldType::link("account"),
                )
                .help("Sales: what is due for goods delivered and not yet invoiced."),
            )
            .order_by(&["company_id"])
            .company_field("company_id"),
        EntityMeta::new("commodity_contract", "Commodity contract")
            .field(company())
            .field(FieldMeta::new("number", "Number", FieldType::Text))
            .field(FieldMeta::new(
                "direction",
                "Direction",
                FieldType::labelled(&[("purchase", "Purchase"), ("sale", "Sale")]),
            ))
            .field(
                FieldMeta::new("party_id", "Party", FieldType::Uuid)
                    .help("The vendor of a purchase, the customer of a sale."),
            )
            .field(FieldMeta::new("item_id", "Item", FieldType::link("item")))
            .field(
                FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                    .quantity()
                    .help("In the item's stock unit."),
            )
            .field(FieldMeta::new("tolerance_percent", "Tolerance", FieldType::Decimal).percent(4))
            .field(FieldMeta::new(
                "delivery_from",
                "Delivery from",
                FieldType::Date,
            ))
            .field(FieldMeta::new(
                "delivery_to",
                "Delivery to",
                FieldType::Date,
            ))
            .field(FieldMeta::new(
                "warehouse_id",
                "Warehouse",
                FieldType::link("warehouse"),
            ))
            .field(FieldMeta::new("location", "Location", FieldType::Text))
            .field(FieldMeta::new(
                "pricing_type",
                "Pricing",
                FieldType::labelled(&[
                    ("flat", "Flat price"),
                    ("basis", "Basis"),
                    ("hedge_to_arrive", "Hedge to arrive"),
                    ("price_later", "Price later"),
                    ("minimum_price", "Minimum price"),
                ]),
            ))
            .field(FieldMeta::new(
                "currency",
                "Currency",
                FieldType::link_by("currency", "code"),
            ))
            .field(FieldMeta::new(
                "futures_symbol",
                "Futures symbol",
                FieldType::Text,
            ))
            .field(FieldMeta::new(
                "futures_month",
                "Futures month",
                FieldType::Text,
            ))
            .field(price("futures_price", "Futures price"))
            .field(price("basis", "Basis"))
            .field(price("price", "Price"))
            .field(price("min_price", "Minimum price"))
            .field(price("provisional_price", "Provisional price"))
            .field(FieldMeta::new(
                "payment_date",
                "Payment date",
                FieldType::Date,
            ))
            .field(FieldMeta::new("order_id", "Order", FieldType::Uuid))
            .field(FieldMeta::new(
                "order_line_id",
                "Order line",
                FieldType::Uuid,
            ))
            .field(FieldMeta::new(
                "status",
                "Status",
                FieldType::labelled(&[
                    ("open", "Open"),
                    ("closed", "Closed"),
                    ("cancelled", "Cancelled"),
                ]),
            ))
            .field(FieldMeta::new("version", "Version", FieldType::Int))
            .field(FieldMeta::new("note", "Note", FieldType::Text))
            .field(FieldMeta::new(
                "close_reason",
                "Closed because",
                FieldType::Text,
            ))
            .field(user("created_by", "Made by"))
            .field(FieldMeta::new("created_at", "Made", FieldType::Timestamp))
            .field(FieldMeta::new("closed_at", "Closed", FieldType::Timestamp))
            .order_by(&["delivery_from", "number"])
            .search(&["number", "location", "note"])
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("commodity_pricing", "Contract pricing")
            .field(contract())
            .field(FieldMeta::new("seq", "Fixing", FieldType::Int))
            .field(FieldMeta::new("qty", "Quantity", FieldType::Decimal).quantity())
            .field(
                FieldMeta::new("futures_price", "Futures price", FieldType::Decimal).unit_price(),
            )
            .field(FieldMeta::new("basis", "Basis", FieldType::Decimal).unit_price())
            .field(FieldMeta::new("price", "Price", FieldType::Decimal).unit_price())
            .field(FieldMeta::new("priced_on", "Priced on", FieldType::Date))
            .field(FieldMeta::new("note", "Note", FieldType::Text))
            .field(FieldMeta::new("settled_qty", "Settled", FieldType::Decimal).quantity())
            .field(user("priced_by", "Priced by"))
            .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
            .order_by(&["contract_id", "seq"])
            .child_of("commodity_contract", "contract_id")
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("commodity_amendment", "Contract amendment")
            .field(contract())
            .field(FieldMeta::new("version", "Version", FieldType::Int))
            .field(
                FieldMeta::new("changes", "Changes", FieldType::Json)
                    .help("Each field changed, with its value before and after."),
            )
            .field(FieldMeta::new("reason", "Reason", FieldType::Text))
            .field(user("amended_by", "Amended by"))
            .field(FieldMeta::new(
                "amended_at",
                "Amended",
                FieldType::Timestamp,
            ))
            .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
            .order_by(&["contract_id", "version"])
            .child_of("commodity_contract", "contract_id")
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("commodity_application", "Delivery applied")
            .field(contract())
            .field(FieldMeta::new(
                "source_type",
                "Delivered by",
                FieldType::labelled(&[
                    ("purchase_receipt", "Purchase receipt"),
                    ("sales_delivery", "Sales delivery"),
                    ("scale_ticket", "Scale ticket"),
                ]),
            ))
            .field(FieldMeta::new("source_id", "Document", FieldType::Uuid))
            .field(FieldMeta::new(
                "goods_id",
                "Goods document",
                FieldType::Uuid,
            ))
            .field(FieldMeta::new("qty", "Quantity", FieldType::Decimal).quantity())
            .field(FieldMeta::new("delivered_on", "Delivered", FieldType::Date))
            .field(user("applied_by", "Applied by"))
            .field(FieldMeta::new(
                "applied_at",
                "Applied",
                FieldType::Timestamp,
            ))
            .field(user("unapplied_by", "Taken off by"))
            .field(FieldMeta::new(
                "unapplied_at",
                "Taken off",
                FieldType::Timestamp,
            ))
            .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
            .order_by(&["contract_id", "applied_at"])
            .child_of("commodity_contract", "contract_id")
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("commodity_settlement", "Contract settlement")
            .field(contract())
            .field(FieldMeta::new("seq", "Settlement", FieldType::Int))
            .field(FieldMeta::new("doc_type", "Invoice type", FieldType::Text))
            .field(FieldMeta::new("document_id", "Invoice", FieldType::Uuid))
            .field(FieldMeta::new("qty", "Quantity", FieldType::Decimal).quantity())
            .field(FieldMeta::new("amount", "Amount", FieldType::Decimal).money())
            .field(FieldMeta::new(
                "payment_date",
                "Payment date",
                FieldType::Date,
            ))
            .field(FieldMeta::new("lines", "Lines", FieldType::Json))
            .field(user("settled_by", "Settled by"))
            .field(FieldMeta::new(
                "settled_at",
                "Settled",
                FieldType::Timestamp,
            ))
            .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
            .order_by(&["contract_id", "seq"])
            .child_of("commodity_contract", "contract_id")
            .company_field("company_id")
            .read_only(),
        EntityMeta::new("commodity_accrual", "Contract accrual")
            .field(contract())
            .field(FieldMeta::new("as_of", "As of", FieldType::Date))
            .field(FieldMeta::new("qty", "Delivered, not settled", FieldType::Decimal).quantity())
            .field(FieldMeta::new("priced_qty", "Of it priced", FieldType::Decimal).quantity())
            .field(
                FieldMeta::new("provisional_price", "Provisional price", FieldType::Decimal)
                    .unit_price(),
            )
            .field(FieldMeta::new("amount", "Amount", FieldType::Decimal).money())
            .field(FieldMeta::new(
                "journal_entry_id",
                "Journal entry",
                FieldType::Uuid,
            ))
            .field(FieldMeta::new(
                "status",
                "Status",
                FieldType::labelled(&[("open", "Open"), ("reversed", "Reversed")]),
            ))
            .field(FieldMeta::new(
                "reversed_on",
                "Reversed on",
                FieldType::Date,
            ))
            .field(user("created_by", "Made by"))
            .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
            .order_by(&["contract_id", "as_of"])
            .child_of("commodity_contract", "contract_id")
            .company_field("company_id")
            .read_only(),
    ]
}

fn policies() -> Vec<PolicyPoint> {
    vec![
        PolicyPoint::new(
            OVER_DELIVERY,
            "Asked when a delivery applied to a contract would take it past its quantity and \
             tolerance: may the rest be counted against it? Unless configured otherwise it is \
             refused (within the tolerance it is allowed); apply less, leave the rest \
             unapplied, or amend the contract.",
        )
        .text("direction", "purchase or sale")
        .text("pricing_type", "How the contract is priced")
        .number("contracted", "The contract's quantity")
        .as_quantity()
        .number("tolerance_percent", "The contract's tolerance")
        .as_percent()
        .number("applied", "Already applied to the contract")
        .as_quantity()
        .number("applying", "What this delivery would add")
        .as_quantity()
        .number(
            "over_by",
            "By how much the contract would go past its quantity and tolerance",
        )
        .as_quantity()
        .number(
            "over_percent",
            "How far past its quantity, as a percentage of it",
        )
        .as_percent()
        .refuse_when("facts.over_by > 0")
        .refusal("the delivery goes past the contract's quantity and tolerance"),
        PolicyPoint::new(
            CLOSE_SHORT,
            "Asked when a contract is closed with less delivered than its quantity less its \
             tolerance: may it be? Unless configured otherwise it is refused; a company that \
             buys out or rolls the rest allows it, or asks for approval.",
        )
        .text("direction", "purchase or sale")
        .number("contracted", "The contract's quantity")
        .as_quantity()
        .number("delivered", "What was applied to it")
        .as_quantity()
        .number(
            "short_by",
            "How much less than its quantity less its tolerance",
        )
        .as_quantity()
        .number(
            "short_percent",
            "How much less than its quantity, in percent",
        )
        .as_percent()
        .refuse_when("facts.short_by > 0")
        .refusal("the contract is short of its quantity: close it short only by agreement"),
        PolicyPoint::new(
            ACCRUAL,
            "Asked for each contract when its accrual is worked out: is the value of goods \
             delivered and not yet settled held by a journal entry (`journal`) or not \
             (`none`)? A contract whose goods come in on an order is already held in goods \
             received not invoiced; a company sets `none` for it with a rule such as \
             `facts.has_order ? 'none' : null`. Unless configured otherwise, `journal`.",
        )
        .text("direction", "purchase or sale")
        .text("pricing_type", "How the contract is priced")
        .boolean("has_order", "The contract's deliveries come in on an order")
        .yields_choice(&["journal", "none"], "journal"),
        PolicyPoint::new(
            PROVISIONAL_PRICE,
            "Asked for a contract without a provisional price of its own when goods delivered \
             and not priced are accrued: the price to hold them at. `reference_price` is what \
             the contract says so far (its futures price and basis when both are known, else \
             its floor); a rule can use it or a price of its own, such as \
             `facts.reference_price * 0.9`. With no rule, the reference price; a contract \
             with neither is not accrued.",
        )
        .text("direction", "purchase or sale")
        .text("pricing_type", "How the contract is priced")
        .text("currency", "The contract's currency")
        .number(
            "reference_price",
            "Futures price plus basis, else the floor; 0 when unknown",
        )
        .as_unit_price(Some("currency"))
        .number(
            "futures_price",
            "The contract's futures price; 0 when not fixed",
        )
        .as_unit_price(Some("currency"))
        .number("basis", "The contract's basis; 0 when not fixed")
        .as_unit_price(Some("currency"))
        .yields_unit_price("0", Some("currency")),
    ]
}

// ------------------------------------------------------------- helpers

/// The person behind the actor: the person at a device, else the actor.
pub(crate) fn person(actor: &Actor) -> Uuid {
    actor.acting_user_id().unwrap_or(actor.user_id)
}

/// Text from a person: control characters out, at most `max` characters,
/// trimmed; `None` when nothing is left.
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

/// A decimal kept to six places, as quantities and prices are stored.
pub(crate) fn six(value: Decimal) -> Decimal {
    value.round_dp(6).normalize()
}

/// Run another module's command by name, as the caller, in a transaction
/// of its own, keeping where the run came from. Refused plainly when no
/// installed module has it.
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

/// The decimals of a currency, two when it is not known.
pub(crate) async fn currency_decimals(ctx: &mut Ctx<'_>, currency: &str) -> Result<u32> {
    let decimals: Option<i16> = sqlx::query_scalar("SELECT decimals FROM currency WHERE code = $1")
        .bind(currency)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    Ok(decimals.map(|d| d as u32).unwrap_or(2))
}

/// Whether `text` is a futures month, YYYY-MM.
pub(crate) fn is_month(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 7
        && b[4] == b'-'
        && b[..4].iter().chain(&b[5..]).all(u8::is_ascii_digit)
        && ("01"..="12").contains(&&text[5..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_are_year_and_month() {
        assert!(is_month("2027-03"));
        assert!(is_month("2027-12"));
        assert!(!is_month("2027-13"));
        assert!(!is_month("2027-00"));
        assert!(!is_month("27-03"));
        assert!(!is_month("2027/03"));
    }

    #[test]
    fn text_is_cleaned() {
        assert_eq!(clean(Some("  a\u{7}b ".into()), 10).as_deref(), Some("ab"));
        assert_eq!(clean(Some("   ".into()), 10), None);
        assert_eq!(clean(Some("abcdef".into()), 3).as_deref(), Some("abc"));
    }
}
