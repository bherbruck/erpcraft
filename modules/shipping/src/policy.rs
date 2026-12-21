//! The business judgements shipping leaves to the company.

use erpcraft_kernel::{Ctx, Decimal, PolicyPoint, Result, Uuid};
use serde_json::json;

use crate::common::Account;

/// Where a shipment's freight goes.
pub(crate) const FREIGHT: &str = "shipment.freight";

pub(crate) fn points() -> Vec<PolicyPoint> {
    vec![
        PolicyPoint::new(
            FREIGHT,
            "Asked when a shipment ships: where does its freight go? `invoice`: it is charged \
             to the customer, on the invoice of what it ships; `expense`: the company bears \
             it; `none`: nothing is billed (a customer's own carrier, a pickup). Unless \
             configured otherwise, outbound freight is an expense and inbound freight is none. \
             A company that charges freight sets `invoice` with a value rule, for example when \
             `facts.mode == 'parcel'`.",
        )
        .text("direction", "outbound or inbound")
        .text("carrier_code", "The carrier's code; empty when none")
        .text(
            "mode",
            "parcel, less_than_truckload, truckload, courier, own_fleet or pickup; empty when \
             no carrier",
        )
        .number("amount", "What the freight costs, when known; 0 when not")
        .as_money(Some("currency"))
        .text("currency", "The freight's currency; empty when not known")
        .yields_choice(&["default", "invoice", "expense", "none"], "default"),
    ]
}

/// Ask where a shipment's freight goes.
pub(crate) async fn freight_to(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    direction: &str,
    account: Option<&Account>,
    amount: Option<Decimal>,
    currency: Option<&str>,
) -> Result<String> {
    let facts = json!({
        "direction": direction,
        "carrier_code": account.and_then(|a| a.carrier_code.clone()).unwrap_or_default(),
        "mode": account.map(|a| a.mode.clone()).unwrap_or_default(),
        "amount": amount.unwrap_or_default().normalize().to_string(),
        "currency": currency.unwrap_or_default(),
    });
    let value = ctx.policy_value(FREIGHT, company, facts).await?;
    let chosen = value.text()?.to_owned();
    Ok(match chosen.as_str() {
        "default" => match (direction, account.map(|a| a.mode.as_str())) {
            (_, Some("pickup")) | ("inbound", _) => "none".into(),
            _ => "expense".into(),
        },
        _ => chosen,
    })
}
