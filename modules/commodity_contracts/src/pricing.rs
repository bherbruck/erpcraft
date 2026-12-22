//! Fixing the price of part of a contract. Each fixing is kept with the
//! futures price and basis it was made of; a contract can be priced in as
//! many fixings as it takes.

use chrono::{NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::contract::{self, Contract, ContractView};
use crate::{PRICE, accrual, clean, person, six};

/// The price of a fixing of a contract, from what the caller gives:
/// `(futures_price, basis, price)`.
pub(crate) fn fix(
    c: &Contract,
    futures: Option<Decimal>,
    basis: Option<Decimal>,
    price: Option<Decimal>,
) -> Result<(Option<Decimal>, Option<Decimal>, Decimal)> {
    let both = |f: Decimal, b: Decimal| (Some(f), Some(b), f + b);
    let fixed = match c.pricing_type.as_str() {
        "flat" => {
            return Err(Error::state(
                "a flat contract is priced in full when it is made",
            ));
        }
        "basis" => {
            if basis.is_some() || price.is_some() {
                return Err(Error::field(
                    "futures_price",
                    "a basis contract is priced by its futures price alone; its basis is the \
                     contract's",
                ));
            }
            let f = futures.ok_or_else(|| {
                Error::field("futures_price", "give the futures price being fixed")
            })?;
            let b = c
                .basis
                .ok_or_else(|| Error::internal("a basis contract without its basis"))?;
            both(f, b)
        }
        "hedge_to_arrive" => {
            if futures.is_some() || price.is_some() {
                return Err(Error::field(
                    "basis",
                    "a hedge-to-arrive contract is priced by its basis alone; its futures price \
                     is the contract's",
                ));
            }
            let b = basis.ok_or_else(|| Error::field("basis", "give the basis being fixed"))?;
            let f = c
                .futures_price
                .ok_or_else(|| Error::internal("a hedge-to-arrive contract without its futures"))?;
            both(f, b)
        }
        // Price later and minimum price: a price, or a futures price and
        // a basis (the contract's when it has one).
        _ => match (price, futures, basis.or(c.basis)) {
            (Some(p), None, _) if basis.is_none() => (None, None, p),
            (None, Some(f), Some(b)) => both(f, b),
            (None, Some(_), None) => {
                return Err(Error::field(
                    "basis",
                    "give the basis with the futures price, or a price",
                ));
            }
            _ => {
                return Err(Error::field(
                    "price",
                    "give a price, or a futures price and a basis",
                ));
            }
        },
    };
    let (f, b, mut p) = fixed;
    // A minimum-price contract never pays (or is paid) less than its floor.
    if c.pricing_type == "minimum_price"
        && let Some(floor) = c.min_price
    {
        p = p.max(floor);
    }
    if p < Decimal::ZERO {
        return Err(Error::field("price", "the price comes out below zero"));
    }
    Ok((f, b, six(p)))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PriceInput {
    /// The contract.
    id: Uuid,
    /// How much this fixing prices, in the item's stock unit; all that is
    /// not priced yet (of the quantity, or of what was delivered when
    /// more) when omitted.
    qty: Option<Decimal>,
    /// Basis, and price later or minimum price with a basis: the futures
    /// price fixed.
    futures_price: Option<Decimal>,
    /// Hedge to arrive, and price later or minimum price: the basis fixed.
    basis: Option<Decimal>,
    /// Price later or minimum price: the price of one stock unit, instead
    /// of a futures price and basis.
    price: Option<Decimal>,
    /// The day it was priced; today when omitted.
    priced_on: Option<NaiveDate>,
    /// A note.
    note: Option<String>,
}

pub struct Price;

#[async_trait]
impl Command for Price {
    type Input = PriceInput;
    type Output = ContractView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.price",
            "Fix the price of part or all of an open or closed contract: a basis contract by \
             its futures price (plus the contract's basis), a hedge-to-arrive contract by its \
             basis (plus the contract's futures price), price later or minimum price by a \
             price or a futures price and basis; a minimum-price fixing is never below the \
             floor. Each fixing is kept; together they price at most the contract's quantity, \
             or what was delivered when more. An accrual standing on the contract is trued up \
             at once. Takes commodity_contract:price.",
        )
        .resource("commodity_contract")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PriceInput) -> Result<ContractView> {
        let c = contract::acting_on(ctx, input.id, PRICE).await?;
        if c.status == "cancelled" {
            return Err(Error::state("a cancelled contract is not priced"));
        }
        let (futures, basis, price) = fix(&c, input.futures_price, input.basis, input.price)?;
        let t = contract::totals(ctx, c.id).await?;
        let cap = c.qty.max(t.delivered);
        let left = (cap - t.priced).max(Decimal::ZERO);
        let qty = six(input.qty.unwrap_or(left));
        if qty <= Decimal::ZERO {
            return Err(Error::field(
                "qty",
                "nothing is left to price on the contract",
            ));
        }
        if qty > left {
            return Err(Error::field(
                "qty",
                format!(
                    "only {} is left to price: the contract's quantity, or what was delivered \
                     when more, less what is priced",
                    left.normalize()
                ),
            ));
        }
        let priced_on = input.priced_on.unwrap_or_else(|| Utc::now().date_naive());
        let seq: i32 = sqlx::query_scalar(
            "SELECT COALESCE(max(seq), 0) + 1 FROM commodity_pricing WHERE contract_id = $1",
        )
        .bind(c.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        sqlx::query(
            "INSERT INTO commodity_pricing (id, contract_id, company_id, seq, qty, futures_price,
                 basis, price, priced_on, note, priced_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        )
        .bind(new_id())
        .bind(c.id)
        .bind(c.company_id)
        .bind(seq)
        .bind(qty)
        .bind(futures)
        .bind(basis)
        .bind(price)
        .bind(priced_on)
        .bind(clean(input.note, 2000))
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        accrual::true_up(ctx, &c, priced_on).await?;
        contract::reread(ctx, c.id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn contract(pricing_type: &str) -> Contract {
        Contract {
            id: Uuid::nil(),
            company_id: Uuid::nil(),
            number: "PC-1".into(),
            direction: "purchase".into(),
            party_id: Uuid::nil(),
            item_id: Uuid::nil(),
            qty: Decimal::from(1000),
            tolerance_percent: Decimal::from(5),
            delivery_from: NaiveDate::from_ymd_opt(2027, 1, 1).unwrap(),
            delivery_to: NaiveDate::from_ymd_opt(2027, 1, 31).unwrap(),
            warehouse_id: None,
            location: None,
            pricing_type: pricing_type.into(),
            currency: "USD".into(),
            futures_symbol: None,
            futures_month: Some("2027-03".into()),
            futures_price: Some("4.50".parse().unwrap()),
            basis: Some("-0.30".parse().unwrap()),
            price: None,
            min_price: Some("4.00".parse().unwrap()),
            provisional_price: None,
            payment_date: None,
            order_id: None,
            order_line_id: None,
            status: "open".into(),
            version: 1,
            note: None,
            close_reason: None,
            created_by: Uuid::nil(),
            created_at: Utc::now(),
            closed_at: None,
        }
    }

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    #[test]
    fn a_basis_contract_is_priced_by_its_futures() {
        let c = contract("basis");
        let (_, _, p) = fix(&c, Some(d("4.80")), None, None).unwrap();
        assert_eq!(p, d("4.5"));
        assert!(fix(&c, None, Some(d("0.1")), None).is_err());
        assert!(fix(&c, None, None, None).is_err());
    }

    #[test]
    fn a_hedge_to_arrive_contract_is_priced_by_its_basis() {
        let c = contract("hedge_to_arrive");
        let (f, b, p) = fix(&c, None, Some(d("-0.25")), None).unwrap();
        assert_eq!((f, b, p), (Some(d("4.50")), Some(d("-0.25")), d("4.25")));
        assert!(fix(&c, Some(d("4")), None, None).is_err());
    }

    #[test]
    fn a_minimum_price_is_never_below_its_floor() {
        let c = contract("minimum_price");
        assert_eq!(fix(&c, None, None, Some(d("3.2"))).unwrap().2, d("4"));
        assert_eq!(fix(&c, None, None, Some(d("4.6"))).unwrap().2, d("4.6"));
        // Futures and the contract's basis.
        assert_eq!(fix(&c, Some(d("4.1")), None, None).unwrap().2, d("4"));
        assert_eq!(fix(&c, Some(d("5")), None, None).unwrap().2, d("4.7"));
    }

    #[test]
    fn a_flat_contract_is_not_priced_again() {
        assert!(fix(&contract("flat"), None, None, Some(d("1"))).is_err());
    }
}
