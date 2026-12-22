//! Accruals: the value of goods delivered on a contract and not yet
//! settled, held by a journal entry. Priced quantity is valued at its
//! fixings, the rest at a provisional price (the contract's own, else what
//! the policy commodity_contract.provisional_price sets, else the futures
//! price and basis known so far, else the floor). Each accrual reverses the
//! one before it, so a pricing or a settlement trues the books up; whether
//! a contract is accrued at all is the policy commodity_contract.accrual.
//!
//! The journal entries are made and posted through `document.create`,
//! `journal_entry.post` and `journal_entry.reverse`, as the caller.

use chrono::{NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id,
    round_money, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::contract::{self, COLUMNS, Contract};
use crate::settle::settings;
use crate::{ACCRUAL, PROVISIONAL_PRICE, READ, SETTLE, currency_decimals, person, six, steps};

/// What an accrual of a contract would hold.
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    /// Delivered and not settled.
    qty: Decimal,
    /// Of it, priced.
    priced_qty: Decimal,
    provisional_price: Option<Decimal>,
    amount: Decimal,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AccrualRow {
    pub contract_id: Uuid,
    pub number: String,
    /// The accrual standing now, if any.
    pub accrual_id: Option<Uuid>,
    pub qty: Decimal,
    pub priced_qty: Decimal,
    pub provisional_price: Option<Decimal>,
    pub amount: Decimal,
    pub journal_entry_id: Option<Uuid>,
    /// What was done: posted, unchanged, reversed (nothing left to hold),
    /// or skipped and why.
    pub outcome: String,
}

/// The provisional price of goods of a contract not priced yet.
async fn provisional(ctx: &mut Ctx<'_>, c: &Contract) -> Result<Option<Decimal>> {
    if c.provisional_price.is_some() {
        return Ok(c.provisional_price);
    }
    let reference = match (c.futures_price, c.basis) {
        (Some(f), Some(b)) => Some(f + b),
        _ => c.min_price,
    };
    let zero = |v: Option<Decimal>| v.unwrap_or_default().to_string();
    let set = ctx
        .policy_value(
            PROVISIONAL_PRICE,
            c.company_id,
            json!({
                "direction": c.direction,
                "pricing_type": c.pricing_type,
                "currency": c.currency,
                "reference_price": zero(reference),
                "futures_price": zero(c.futures_price),
                "basis": zero(c.basis),
            }),
        )
        .await?;
    if !set.is_default() {
        return Ok(Some(set.decimal()?));
    }
    Ok(reference)
}

/// What an accrual of the contract holds now; `Err` with the reason when
/// it cannot be valued.
async fn plan(ctx: &mut Ctx<'_>, c: &Contract) -> Result<std::result::Result<Plan, String>> {
    let t = contract::totals(ctx, c.id).await?;
    let unsettled = (t.delivered - t.settled).max(Decimal::ZERO);
    let decimals = currency_decimals(ctx, &c.currency).await?;
    let mut left = unsettled;
    let mut value = Decimal::ZERO;
    if c.is_flat() {
        let price = c.price.unwrap_or_default();
        value = unsettled * price;
        left = Decimal::ZERO;
    } else {
        let fixings: Vec<(Decimal, Decimal)> = sqlx::query_as(
            "SELECT qty - settled_qty, price FROM commodity_pricing
             WHERE contract_id = $1 AND settled_qty < qty ORDER BY seq",
        )
        .bind(c.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for (open, price) in fixings {
            let take = open.min(left);
            value += take * price;
            left -= take;
        }
    }
    let mut price = None;
    if left > Decimal::ZERO {
        match provisional(ctx, c).await? {
            Some(p) => {
                value += left * p;
                price = Some(p);
            }
            None => {
                return Ok(Err(
                    "no provisional price: set one on the contract or by policy".into(),
                ));
            }
        }
    }
    Ok(Ok(Plan {
        qty: six(unsettled),
        priced_qty: six(unsettled - left),
        provisional_price: price,
        amount: round_money(value, decimals),
    }))
}

#[derive(sqlx::FromRow)]
struct Open {
    id: Uuid,
    as_of: NaiveDate,
    qty: Decimal,
    priced_qty: Decimal,
    provisional_price: Option<Decimal>,
    amount: Decimal,
    journal_entry_id: Option<Uuid>,
}

async fn open_accrual(ctx: &mut Ctx<'_>, contract: Uuid) -> Result<Option<Open>> {
    Ok(sqlx::query_as(
        "SELECT id, as_of, qty, priced_qty, provisional_price, amount, journal_entry_id
         FROM commodity_accrual WHERE contract_id = $1 AND status = 'open' FOR UPDATE",
    )
    .bind(contract)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

/// The journal work an accrual of a contract leaves, made once the
/// accruals of every contract in the run are recorded.
struct Pending {
    /// The accrual reversed and its entry, and the day.
    reverse: Option<(Uuid, Uuid, NaiveDate)>,
    /// The accrual recorded, the step scope of its entry, and the input
    /// of its entry.
    new: Option<(Uuid, String, serde_json::Value)>,
    /// The scope of the entry this run would have made, and the day,
    /// when it makes none: what an earlier attempt made under it is
    /// undone.
    withdraw: Option<(String, NaiveDate)>,
}

/// The step scope of the reversal of an accrual's entry.
fn reverse_scope(accrual: Uuid) -> String {
    format!("accrual:{accrual}:reverse")
}

/// An accrual whose entry an earlier attempt reversed (and then rolled
/// back) is reversed in the books: so recorded.
async fn settle_reversed(ctx: &mut Ctx<'_>, contract: Uuid) -> Result<()> {
    if ctx.is_trial() {
        return Ok(());
    }
    if let Some(open) = open_accrual(ctx, contract).await?
        && open.journal_entry_id.is_some()
        && let Some(input) = steps::done(ctx, &reverse_scope(open.id)).await?
    {
        let on = input["posting_date"]
            .as_str()
            .and_then(|d| d.parse::<NaiveDate>().ok())
            .unwrap_or(open.as_of);
        sqlx::query(
            "UPDATE commodity_accrual SET status = 'reversed', reversed_on = $2 WHERE id = $1",
        )
        .bind(open.id)
        .bind(on)
        .execute(&mut *ctx.conn)
        .await?;
    }
    Ok(())
}

/// Accrue one contract as of a day, in this command's transaction:
/// reverse the accrual standing when it no longer holds what it should,
/// and record one that does. Refused (before anything is posted) when the
/// accounts are not set. The journal entries are left to [`post`].
async fn prepare(
    ctx: &mut Ctx<'_>,
    c: &Contract,
    as_of: NaiveDate,
) -> Result<(AccrualRow, Option<Pending>)> {
    settle_reversed(ctx, c.id).await?;
    let open = open_accrual(ctx, c.id).await?;
    let mut row = AccrualRow {
        contract_id: c.id,
        number: c.number.clone(),
        accrual_id: open.as_ref().map(|o| o.id),
        qty: open.as_ref().map(|o| o.qty).unwrap_or_default(),
        priced_qty: open.as_ref().map(|o| o.priced_qty).unwrap_or_default(),
        provisional_price: open.as_ref().and_then(|o| o.provisional_price),
        amount: open.as_ref().map(|o| o.amount).unwrap_or_default(),
        journal_entry_id: open.as_ref().and_then(|o| o.journal_entry_id),
        outcome: String::new(),
    };
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM commodity_accrual WHERE contract_id = $1")
            .bind(c.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
    let scope = format!("accrual:{}:{n}", c.id);
    let withdraw = |row: AccrualRow| -> Result<(AccrualRow, Option<Pending>)> {
        let pending = Pending {
            reverse: None,
            new: None,
            withdraw: Some((scope.clone(), as_of)),
        };
        Ok((row, Some(pending)))
    };
    let how = ctx
        .policy_value(
            ACCRUAL,
            c.company_id,
            json!({
                "direction": c.direction,
                "pricing_type": c.pricing_type,
                "has_order": c.order_id.is_some(),
            }),
        )
        .await?;
    let wanted = if how.text()? == "none" {
        None
    } else {
        match plan(ctx, c).await? {
            Ok(plan) => Some(plan),
            Err(why) => {
                // Left as it stands: it cannot be valued anew.
                row.outcome = format!("skipped: {why}");
                return Ok((row, None));
            }
        }
    }
    .filter(|p| !p.amount.is_zero());
    if let (Some(open), Some(plan)) = (&open, &wanted)
        && open.qty == plan.qty
        && open.priced_qty == plan.priced_qty
        && open.amount == plan.amount
    {
        row.outcome = "unchanged".into();
        return withdraw(row);
    }
    if open.is_none() && wanted.is_none() {
        row.outcome = if how.text()? == "none" {
            "skipped: not accrued by policy".into()
        } else {
            "skipped: nothing delivered and not settled".into()
        };
        return withdraw(row);
    }
    // Checked before anything is recorded or posted.
    let accounts = match &wanted {
        Some(_) => {
            let s = settings(ctx, c.company_id).await?;
            let (debit, credit) = if c.direction == "sale" {
                (s.sale_accrual_account_id, s.sale_account_id)
            } else {
                (s.purchase_account_id, s.purchase_accrual_account_id)
            };
            let (Some(debit), Some(credit)) = (debit, credit) else {
                return Err(Error::state(format!(
                    "set the {0} account and the {0} accrual account in \
                     commodity_contract_settings to accrue contract {1}",
                    c.direction, c.number
                )));
            };
            Some((debit, credit))
        }
        None => None,
    };
    let me = person(ctx.actor);
    let mut pending = Pending {
        reverse: None,
        new: None,
        withdraw: None,
    };
    if let Some(open) = &open {
        let on = as_of.max(open.as_of);
        sqlx::query(
            "UPDATE commodity_accrual SET status = 'reversed', reversed_on = $2 WHERE id = $1",
        )
        .bind(open.id)
        .bind(on)
        .execute(&mut *ctx.conn)
        .await?;
        pending.reverse = open.journal_entry_id.map(|je| (open.id, je, on));
    }
    if let (Some(plan), Some((debit, credit))) = (&wanted, accounts) {
        let id = new_id();
        sqlx::query(
            "INSERT INTO commodity_accrual (id, contract_id, company_id, as_of, qty, priced_qty,
                 provisional_price, amount, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(c.id)
        .bind(c.company_id)
        .bind(as_of)
        .bind(plan.qty)
        .bind(plan.priced_qty)
        .bind(plan.provisional_price)
        .bind(plan.amount)
        .bind(me)
        .execute(&mut *ctx.conn)
        .await?;
        let base = erpcraft_kernel::company::base_currency(&mut *ctx.conn, c.company_id).await?;
        let currency = (c.currency != base).then(|| c.currency.clone());
        let memo = format!(
            "Accrual of contract {}: {} delivered, not settled",
            c.number,
            plan.qty.normalize()
        );
        let lines = json!([
            { "account_id": debit, "debit": plan.amount, "currency": currency, "memo": memo },
            { "account_id": credit, "credit": plan.amount, "currency": currency, "memo": memo },
        ]);
        let entry = json!({ "doc_type": "journal_entry", "company_id": c.company_id,
                            "doc_date": as_of, "memo": memo, "body": { "lines": lines } });
        pending.new = Some((id, scope.clone(), entry));
        row.accrual_id = Some(id);
        row.qty = plan.qty;
        row.priced_qty = plan.priced_qty;
        row.provisional_price = plan.provisional_price;
        row.amount = plan.amount;
    } else {
        pending.withdraw = Some((scope.clone(), as_of));
        row.accrual_id = None;
        row.amount = Decimal::ZERO;
        row.qty = Decimal::ZERO;
        row.priced_qty = Decimal::ZERO;
        row.provisional_price = None;
    }
    row.journal_entry_id = None;
    row.outcome = if pending.new.is_some() {
        "posted".into()
    } else {
        "reversed".into()
    };
    ctx.touch("commodity_contract", c.id);
    Ok((row, Some(pending)))
}

/// Post what [`prepare`] left: each call made once (see [`steps`]), so
/// that a retry after a failure, by anyone and as of any day, neither
/// posts twice nor is refused.
async fn post(ctx: &mut Ctx<'_>, pending: Pending, row: &mut AccrualRow) -> Result<()> {
    if ctx.is_trial() {
        return Ok(());
    }
    if let Some((old, je, on)) = pending.reverse {
        steps::once(
            ctx,
            &reverse_scope(old),
            "journal_entry.reverse",
            json!({ "id": je, "posting_date": on }),
        )
        .await?;
    }
    if let Some((scope, on)) = &pending.withdraw {
        steps::withdraw_journal(ctx, scope, *on).await?;
    }
    if let Some((id, scope, entry)) = pending.new {
        let je = steps::journal(ctx, &scope, &entry).await?;
        sqlx::query("UPDATE commodity_accrual SET journal_entry_id = $2 WHERE id = $1")
            .bind(id)
            .bind(je)
            .execute(&mut *ctx.conn)
            .await?;
        row.journal_entry_id = Some(je);
    }
    Ok(())
}

/// Accrue one contract as of a day and post its journal entries.
async fn accrue_one(ctx: &mut Ctx<'_>, c: &Contract, as_of: NaiveDate) -> Result<AccrualRow> {
    let (mut row, pending) = prepare(ctx, c, as_of).await?;
    if let Some(pending) = pending {
        post(ctx, pending, &mut row).await?;
    }
    Ok(row)
}

/// True up the accrual standing on a contract, if any, after a pricing or
/// a settlement.
pub(crate) async fn true_up(ctx: &mut Ctx<'_>, c: &Contract, on: NaiveDate) -> Result<()> {
    if open_accrual(ctx, c.id).await?.is_some() {
        accrue_one(ctx, c, on).await?;
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccrueInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The day the accruals are dated (a period's end); today when omitted.
    as_of: Option<NaiveDate>,
    /// Only this contract.
    contract_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct AccrueOutput {
    pub as_of: NaiveDate,
    pub rows: Vec<AccrualRow>,
}

pub struct Accrue;

#[async_trait]
impl Command for Accrue {
    type Input = AccrueInput;
    type Output = AccrueOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.accrue",
            "Hold the value of goods delivered on a company's contracts and not yet settled \
             with journal entries, as of a day (a period's end): priced quantity at its \
             fixings, the rest at a provisional price (the contract's, else the policy \
             commodity_contract.provisional_price, else futures price and basis, else the \
             floor). Purchases debit the purchases account and credit purchases accrued; \
             sales debit sales accrued and credit the sales account (commodity_contract_settings). \
             Each contract's accrual reverses the one before; the policy \
             commodity_contract.accrual says which contracts are accrued (all, unless \
             configured). Pricing and settling a contract true its accrual up. Takes \
             commodity_contract:settle.",
        )
        .resource("commodity_accrual")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AccrueInput) -> Result<AccrueOutput> {
        let company = input.company_id;
        if !ctx.actor.can(READ, company) && !ctx.actor.can(SETTLE, company) {
            return Err(Error::forbidden(
                "you may not accrue this company's contracts",
            ));
        }
        ctx.require(SETTLE, company)?;
        let as_of = input.as_of.unwrap_or_else(|| Utc::now().date_naive());
        let contracts: Vec<Contract> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM commodity_contract c
             WHERE company_id = $1 AND ($2::uuid IS NULL OR id = $2) AND status <> 'cancelled'
               AND (EXISTS (SELECT 1 FROM commodity_application a
                            WHERE a.contract_id = c.id AND a.unapplied_at IS NULL)
                    OR EXISTS (SELECT 1 FROM commodity_accrual x
                               WHERE x.contract_id = c.id AND x.status = 'open'))
             ORDER BY number
             FOR UPDATE"
        ))
        .bind(company)
        .bind(input.contract_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        if let Some(id) = input.contract_id
            && contracts.is_empty()
        {
            // Not found and nothing to do look alike to whoever asks.
            let _ = contract::load(ctx, id, false).await?;
        }
        // Every contract recorded (and its accounts checked) first: a
        // refusal leaves nothing posted.
        let mut prepared = vec![];
        for c in &contracts {
            prepared.push(prepare(ctx, c, as_of).await?);
        }
        let mut rows = vec![];
        for (mut row, pending) in prepared {
            if let Some(pending) = pending {
                post(ctx, pending, &mut row).await?;
            }
            rows.push(row);
        }
        Ok(AccrueOutput { as_of, rows })
    }
}
