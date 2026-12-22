//! Settlement: the vendor invoice of a purchase contract, or the sales
//! invoice of a sale contract, for quantity that is both priced and
//! delivered, drafted through `document.create` as the caller. Fixings
//! are settled first in first out; a deferred payment date goes on the
//! vendor invoice as its due date.

use chrono::{NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id,
    round_money, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::contract::{self, Contract, ContractView};
use crate::{SETTLE, accrual, currency_decimals, person, six, steps};

/// The accounts of a company's contracts.
#[derive(Debug, Default, sqlx::FromRow)]
pub(crate) struct Settings {
    pub purchase_account_id: Option<Uuid>,
    pub purchase_accrual_account_id: Option<Uuid>,
    pub sale_account_id: Option<Uuid>,
    pub sale_accrual_account_id: Option<Uuid>,
}

pub(crate) async fn settings(ctx: &mut Ctx<'_>, company: Uuid) -> Result<Settings> {
    Ok(sqlx::query_as(
        "SELECT purchase_account_id, purchase_accrual_account_id, sale_account_id,
                sale_accrual_account_id
         FROM commodity_contract_settings WHERE company_id = $1",
    )
    .bind(company)
    .fetch_optional(&mut *ctx.conn)
    .await?
    .unwrap_or_default())
}

/// A fixing's part of a settlement.
#[derive(Debug, Clone, Serialize)]
struct Part {
    pricing_id: Uuid,
    qty: Decimal,
    price: Decimal,
}

/// The factor of an order line (stock units in one of its unit).
async fn line_factor(ctx: &mut Ctx<'_>, c: &Contract) -> Result<Decimal> {
    let (Some(order), Some(line)) = (c.order_id, c.order_line_id) else {
        return Ok(Decimal::ONE);
    };
    let doc_type = if c.direction == "sale" {
        "sales_order"
    } else {
        "purchase_order"
    };
    let doc = erpcraft_kernel::document::get(ctx, doc_type, order).await?;
    let line = line.to_string();
    Ok(doc.body["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| l["id"].as_str() == Some(line.as_str()))
        .and_then(|l| erpcraft_kernel::document::body::decimal(&l["factor"]))
        .filter(|f| *f > Decimal::ZERO)
        .unwrap_or(Decimal::ONE))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettleInput {
    /// The contract.
    id: Uuid,
    /// How much to settle, in the item's stock unit; all that is priced and
    /// delivered and not settled when omitted.
    qty: Option<Decimal>,
    /// The invoice's date; today when omitted.
    doc_date: Option<NaiveDate>,
    /// A deferred payment: the day the vendor invoice is due; the
    /// contract's payment date when omitted.
    payment_date: Option<NaiveDate>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SettleOutput {
    /// The settlement.
    pub id: Uuid,
    /// vendor_invoice or sales_invoice.
    pub doc_type: String,
    /// The invoice drafted; post it with its own command.
    pub document_id: Option<Uuid>,
    pub qty: Decimal,
    pub amount: Decimal,
    pub payment_date: Option<NaiveDate>,
    pub contract: ContractView,
}

pub struct Settle;

#[async_trait]
impl Command for Settle {
    type Input = SettleInput;
    type Output = SettleOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.settle",
            "Draft the invoice for quantity of a contract that is priced and delivered and not \
             yet settled: a vendor invoice for a purchase, a sales invoice for a sale, through \
             document.create as the caller. Against the contract's order line when it has one \
             (the receipts' goods received not invoiced are cleared), else to the account the \
             company's commodity_contract_settings name. Fixings are settled first in first \
             out, a line per price; a deferred payment date is the vendor invoice's due date. \
             An accrual standing on the contract is trued up at once. The invoice is a draft, \
             posted with its own command. Takes commodity_contract:settle.",
        )
        .resource("commodity_contract")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SettleInput) -> Result<SettleOutput> {
        let c = contract::acting_on(ctx, input.id, SETTLE).await?;
        if c.status == "cancelled" {
            return Err(Error::state("a cancelled contract is not settled"));
        }
        let t = contract::totals(ctx, c.id).await?;
        // A flat contract's price holds for everything delivered on it,
        // its tolerance included.
        if c.is_flat() && t.delivered > t.priced {
            sqlx::query(
                "UPDATE commodity_pricing SET qty = qty + $2 WHERE contract_id = $1 AND seq = 1",
            )
            .bind(c.id)
            .bind(t.delivered - t.priced)
            .execute(&mut *ctx.conn)
            .await?;
        }
        let settleable = t.settleable(c.is_flat());
        let qty = six(input.qty.unwrap_or(settleable));
        if qty <= Decimal::ZERO {
            return Err(Error::state(
                "nothing on the contract is both priced and delivered and not settled",
            ));
        }
        if qty > settleable {
            return Err(Error::field(
                "qty",
                format!(
                    "only {} is priced, delivered and not settled",
                    settleable.normalize()
                ),
            ));
        }
        // The fixings, first in first out.
        let fixings: Vec<(Uuid, Decimal, Decimal)> = sqlx::query_as(
            "SELECT id, qty - settled_qty, price FROM commodity_pricing
             WHERE contract_id = $1 AND settled_qty < qty ORDER BY seq FOR UPDATE",
        )
        .bind(c.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut parts: Vec<Part> = vec![];
        let mut left = qty;
        for (pricing_id, open, price) in fixings {
            if left <= Decimal::ZERO {
                break;
            }
            let take = open.min(left);
            left -= take;
            parts.push(Part {
                pricing_id,
                qty: take,
                price,
            });
        }
        if left > Decimal::ZERO {
            return Err(Error::internal(
                "the fixings do not cover what is settleable",
            ));
        }
        let decimals = currency_decimals(ctx, &c.currency).await?;
        let amount: Decimal = parts
            .iter()
            .map(|p| round_money(p.qty * p.price, decimals))
            .sum();
        let doc_date = input.doc_date.unwrap_or_else(|| Utc::now().date_naive());
        let payment_date = input.payment_date.or(c.payment_date);
        let doc_type = if c.direction == "sale" {
            "sales_invoice"
        } else {
            "vendor_invoice"
        };

        // The invoice's lines: one per price.
        let mut by_price: Vec<(Decimal, Decimal)> = vec![];
        for p in &parts {
            match by_price.iter_mut().find(|(price, _)| *price == p.price) {
                Some((_, q)) => *q += p.qty,
                None => by_price.push((p.price, p.qty)),
            }
        }
        let account = if c.order_line_id.is_none() {
            let s = settings(ctx, c.company_id).await?;
            let account = if c.direction == "sale" {
                s.sale_account_id
            } else {
                s.purchase_account_id
            };
            Some(account.ok_or_else(|| {
                Error::state(format!(
                    "a contract without an order line settles to an account: set the {} \
                     account in commodity_contract_settings",
                    c.direction
                ))
            })?)
        } else {
            None
        };
        let factor = line_factor(ctx, &c).await?;
        let mut lines = vec![];
        for (price, q) in &by_price {
            let description = format!("Contract {} at {}", c.number, price.normalize());
            match c.order_line_id {
                Some(order_line) => {
                    let in_unit = q / factor;
                    if in_unit.round_dp(6) * factor != *q {
                        return Err(Error::state(format!(
                            "{} stock units is not a whole number of the order line's unit",
                            q.normalize()
                        )));
                    }
                    lines.push(json!({ "order_line_id": order_line, "qty": six(in_unit),
                                       "unit_price": six(price * factor) }));
                }
                None => lines.push(json!({ "account_id": account, "description": description,
                                           "qty": six(*q), "unit_price": price })),
            }
        }
        let body = match (c.direction.as_str(), c.order_id) {
            ("sale", Some(order)) => json!({ "sales_order_id": order, "lines": lines }),
            ("sale", None) => {
                json!({ "customer_id": c.party_id, "currency": c.currency, "lines": lines })
            }
            (_, Some(order)) => json!({ "purchase_order_id": order, "due_date": payment_date,
                                        "lines": lines }),
            (_, None) => json!({ "vendor_id": c.party_id, "currency": c.currency,
                                 "due_date": payment_date, "lines": lines }),
        };

        // Recorded first; the invoice is drafted last, so that a refusal
        // leaves as little as can be behind.
        let seq: i32 = sqlx::query_scalar(
            "SELECT COALESCE(max(seq), 0) + 1 FROM commodity_settlement WHERE contract_id = $1",
        )
        .bind(c.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let id = new_id();
        sqlx::query(
            "INSERT INTO commodity_settlement (id, contract_id, company_id, seq, doc_type, qty,
                 amount, payment_date, lines, settled_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(id)
        .bind(c.id)
        .bind(c.company_id)
        .bind(seq)
        .bind(doc_type)
        .bind(qty)
        .bind(amount)
        .bind(payment_date)
        .bind(serde_json::to_value(&parts).map_err(Error::internal)?)
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        for p in &parts {
            sqlx::query(
                "UPDATE commodity_pricing SET settled_qty = settled_qty + $2 WHERE id = $1",
            )
            .bind(p.pricing_id)
            .bind(p.qty)
            .execute(&mut *ctx.conn)
            .await?;
        }
        // The accrual first: what it holds follows what is left unsettled.
        accrual::true_up(ctx, &c, doc_date).await?;
        // The invoice last, made once (see `steps`): a retry after a
        // failure, by anyone and with any input, finds the draft an earlier
        // attempt made and brings it up to date instead of drafting another.
        let document_id = if ctx.is_trial() {
            None
        } else {
            let input = json!({ "doc_type": doc_type, "company_id": c.company_id,
                                "doc_date": doc_date,
                                "memo": format!("Settlement {seq} of contract {}", c.number),
                                "body": body });
            let mut scope = format!("settlement:{}:{seq}", c.id);
            let mut found = None;
            for _ in 0..8 {
                match steps::draft(ctx, &scope, &input).await? {
                    steps::Drafted::Draft(id) => {
                        found = Some(id);
                        break;
                    }
                    // Made with the same, and posted since: it is this
                    // settlement's invoice.
                    steps::Drafted::Fixed {
                        id, status, same, ..
                    } if same && status != "cancelled" && status != "reversed" => {
                        found = Some(id);
                        break;
                    }
                    steps::Drafted::Fixed {
                        id, status, number, ..
                    } if status != "cancelled" && status != "reversed" => {
                        return Err(Error::state(format!(
                            "an earlier attempt of this settlement drafted {doc_type} {}, \
                             which is {status} since: reverse it, or settle again once it is \
                             accounted for",
                            number.unwrap_or_else(|| id.to_string())
                        )));
                    }
                    steps::Drafted::Fixed { id, .. } => {
                        scope = format!("{scope}:after:{id}");
                    }
                }
            }
            let document =
                found.ok_or_else(|| Error::internal("too many earlier attempts to put right"))?;
            sqlx::query("UPDATE commodity_settlement SET document_id = $2 WHERE id = $1")
                .bind(id)
                .bind(document)
                .execute(&mut *ctx.conn)
                .await?;
            Some(document)
        };
        Ok(SettleOutput {
            id,
            doc_type: doc_type.into(),
            document_id,
            qty,
            amount,
            payment_date,
            contract: contract::reread(ctx, c.id).await?,
        })
    }
}
