//! Contracts: made, amended with their history, closed (short only as the
//! company's policy allows) and cancelled, and read with everything that
//! happened to them.

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{CLOSE_SHORT, MANAGE, PRICING_TYPES, READ, clean, is_month, person, six};

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Contract {
    pub id: Uuid,
    pub company_id: Uuid,
    pub number: String,
    /// purchase or sale.
    pub direction: String,
    /// The vendor of a purchase, the customer of a sale.
    pub party_id: Uuid,
    pub item_id: Uuid,
    /// In the item's stock unit.
    pub qty: Decimal,
    pub tolerance_percent: Decimal,
    pub delivery_from: NaiveDate,
    pub delivery_to: NaiveDate,
    pub warehouse_id: Option<Uuid>,
    pub location: Option<String>,
    /// flat, basis, hedge_to_arrive, price_later or minimum_price.
    pub pricing_type: String,
    pub currency: String,
    pub futures_symbol: Option<String>,
    /// YYYY-MM.
    pub futures_month: Option<String>,
    pub futures_price: Option<Decimal>,
    pub basis: Option<Decimal>,
    /// A flat contract's price.
    pub price: Option<Decimal>,
    /// A minimum-price contract's floor.
    pub min_price: Option<Decimal>,
    /// What goods delivered and not priced are accrued at.
    pub provisional_price: Option<Decimal>,
    /// The day a settlement is due: a deferred payment.
    pub payment_date: Option<NaiveDate>,
    pub order_id: Option<Uuid>,
    pub order_line_id: Option<Uuid>,
    /// open, closed or cancelled.
    pub status: String,
    pub version: i32,
    pub note: Option<String>,
    pub close_reason: Option<String>,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

pub(crate) const COLUMNS: &str = "id, company_id, number, direction, party_id, item_id, qty, \
    tolerance_percent, delivery_from, delivery_to, warehouse_id, location, pricing_type, \
    currency, futures_symbol, futures_month, futures_price, basis, price, min_price, \
    provisional_price, payment_date, order_id, order_line_id, status, version, note, \
    close_reason, created_by, created_at, closed_at";

impl Contract {
    /// The most that may be delivered against it: its quantity and
    /// tolerance.
    pub(crate) fn ceiling(&self) -> Decimal {
        six(self.qty * (Decimal::ONE_HUNDRED + self.tolerance_percent) / Decimal::ONE_HUNDRED)
    }

    /// The least that fulfils it: its quantity less its tolerance.
    pub(crate) fn floor(&self) -> Decimal {
        six(self.qty * (Decimal::ONE_HUNDRED - self.tolerance_percent) / Decimal::ONE_HUNDRED)
    }

    pub(crate) fn is_flat(&self) -> bool {
        self.pricing_type == "flat"
    }
}

/// The party's entity: vendor for a purchase, customer for a sale.
pub(crate) fn party_entity(direction: &str) -> &'static str {
    if direction == "sale" {
        "customer"
    } else {
        "vendor"
    }
}

/// Load a contract, locked when `lock`.
pub(crate) async fn load(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<Option<Contract>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM commodity_contract WHERE id = $1 {}",
        if lock { "FOR UPDATE" } else { "" }
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

/// The contract, locked, for a caller who may act on it with
/// `permission`; not found for one who may not read it.
pub(crate) async fn acting_on(ctx: &mut Ctx<'_>, id: Uuid, permission: &str) -> Result<Contract> {
    let Some(found) = load(ctx, id, true).await? else {
        return Err(Error::not_found("commodity_contract"));
    };
    if !ctx.actor.can(READ, found.company_id) && !ctx.actor.can(permission, found.company_id) {
        return Err(Error::not_found("commodity_contract"));
    }
    ctx.require(permission, found.company_id)?;
    ctx.touch("commodity_contract", id);
    Ok(found)
}

/// What has happened to a contract, in its stock unit.
#[derive(Debug, Clone, Default, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Totals {
    /// Deliveries applied to it.
    pub delivered: Decimal,
    /// Fixed by its pricings.
    pub priced: Decimal,
    /// Invoiced by its settlements.
    pub settled: Decimal,
}

impl Totals {
    /// Delivered and not priced.
    pub fn delivered_unpriced(&self) -> Decimal {
        (self.delivered - self.priced).max(Decimal::ZERO)
    }

    /// Priced and delivered, not yet settled.
    pub fn settleable(&self, flat: bool) -> Decimal {
        let priced = if flat {
            self.delivered
        } else {
            self.priced.min(self.delivered)
        };
        (priced - self.settled).max(Decimal::ZERO)
    }
}

pub(crate) async fn totals(ctx: &mut Ctx<'_>, contract: Uuid) -> Result<Totals> {
    Ok(sqlx::query_as(
        "SELECT COALESCE((SELECT sum(qty) FROM commodity_application
                           WHERE contract_id = $1 AND unapplied_at IS NULL), 0) AS delivered,
                COALESCE((SELECT sum(qty) FROM commodity_pricing WHERE contract_id = $1), 0)
                    AS priced,
                COALESCE((SELECT sum(qty) FROM commodity_settlement WHERE contract_id = $1), 0)
                    AS settled",
    )
    .bind(contract)
    .fetch_one(&mut *ctx.conn)
    .await?)
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ContractView {
    #[serde(flatten)]
    pub contract: Contract,
    pub totals: Totals,
    /// Its quantity less what was delivered, not below zero; zero once it
    /// is closed or cancelled.
    pub open_qty: Decimal,
    /// Delivered and not priced.
    pub delivered_unpriced_qty: Decimal,
    /// Priced and delivered, not yet settled.
    pub settleable_qty: Decimal,
    pub pricings: Vec<Value>,
    pub applications: Vec<Value>,
    pub amendments: Vec<Value>,
    pub settlements: Vec<Value>,
    pub accruals: Vec<Value>,
}

async fn rows(ctx: &mut Ctx<'_>, sql: &str, id: Uuid) -> Result<Vec<Value>> {
    Ok(sqlx::query_scalar(sql)
        .bind(id)
        .fetch_all(&mut *ctx.conn)
        .await?)
}

pub(crate) async fn view(ctx: &mut Ctx<'_>, contract: Contract) -> Result<ContractView> {
    let id = contract.id;
    let totals = totals(ctx, id).await?;
    // Decimals as text, as everywhere else in the API.
    let pricings = rows(
        ctx,
        "SELECT to_jsonb(p) - 'company_id' - 'contract_id'
             || jsonb_build_object('qty', p.qty::text,
                 'futures_price', p.futures_price::text,
                 'basis', p.basis::text,
                 'price', p.price::text,
                 'settled_qty', p.settled_qty::text)
         FROM commodity_pricing p
         WHERE contract_id = $1 ORDER BY seq",
        id,
    )
    .await?;
    let applications = rows(
        ctx,
        "SELECT to_jsonb(a) - 'company_id' - 'contract_id'
             || jsonb_build_object('qty', a.qty::text)
         FROM commodity_application a
         WHERE contract_id = $1 ORDER BY applied_at, id",
        id,
    )
    .await?;
    let amendments = rows(
        ctx,
        "SELECT to_jsonb(a) - 'company_id' - 'contract_id' FROM commodity_amendment a
         WHERE contract_id = $1 ORDER BY version",
        id,
    )
    .await?;
    let settlements = rows(
        ctx,
        "SELECT to_jsonb(s) - 'company_id' - 'contract_id'
             || jsonb_build_object('qty', s.qty::text,
                 'amount', s.amount::text)
         FROM commodity_settlement s
         WHERE contract_id = $1 ORDER BY seq",
        id,
    )
    .await?;
    let accruals = rows(
        ctx,
        "SELECT to_jsonb(a) - 'company_id' - 'contract_id'
             || jsonb_build_object('qty', a.qty::text,
                 'priced_qty', a.priced_qty::text,
                 'provisional_price', a.provisional_price::text,
                 'amount', a.amount::text)
         FROM commodity_accrual a
         WHERE contract_id = $1 ORDER BY created_at, id",
        id,
    )
    .await?;
    let open_qty = if contract.status == "open" {
        (contract.qty - totals.delivered).max(Decimal::ZERO)
    } else {
        Decimal::ZERO
    };
    Ok(ContractView {
        open_qty,
        delivered_unpriced_qty: totals.delivered_unpriced(),
        settleable_qty: totals.settleable(contract.is_flat()),
        contract,
        totals,
        pricings,
        applications,
        amendments,
        settlements,
        accruals,
    })
}

/// A contract that was just changed, read again with everything.
pub(crate) async fn reread(ctx: &mut Ctx<'_>, id: Uuid) -> Result<ContractView> {
    let found = load(ctx, id, false)
        .await?
        .ok_or_else(|| Error::internal("a contract just changed is gone"))?;
    view(ctx, found).await
}

// ------------------------------------------------------------ checks

/// What a pricing type requires of a contract's prices.
pub(crate) fn check_prices(
    pricing_type: &str,
    futures_month: Option<&str>,
    futures_price: Option<Decimal>,
    basis: Option<Decimal>,
    price: Option<Decimal>,
    min_price: Option<Decimal>,
) -> Result<()> {
    if !PRICING_TYPES.contains(&pricing_type) {
        return Err(Error::field(
            "pricing_type",
            "must be flat, basis, hedge_to_arrive, price_later or minimum_price",
        ));
    }
    if let Some(month) = futures_month
        && !is_month(month)
    {
        return Err(Error::field("futures_month", "must be a month, YYYY-MM"));
    }
    let need = |given: bool, field: &str, why: &str| {
        if given {
            Ok(())
        } else {
            Err(Error::field(field, why))
        }
    };
    match pricing_type {
        "flat" => need(price.is_some(), "price", "a flat contract states its price")?,
        "basis" => {
            need(
                basis.is_some(),
                "basis",
                "a basis contract states its basis",
            )?;
            need(
                futures_month.is_some(),
                "futures_month",
                "a basis contract names the futures month it is priced against",
            )?;
            if futures_price.is_some() {
                return Err(Error::field(
                    "futures_price",
                    "a basis contract's futures price is fixed later, by commodity_contract.price",
                ));
            }
        }
        "hedge_to_arrive" => {
            need(
                futures_price.is_some(),
                "futures_price",
                "a hedge-to-arrive contract states its futures price",
            )?;
            need(
                futures_month.is_some(),
                "futures_month",
                "a hedge-to-arrive contract names its futures month",
            )?;
            if basis.is_some() {
                return Err(Error::field(
                    "basis",
                    "a hedge-to-arrive contract's basis is fixed later, by commodity_contract.price",
                ));
            }
        }
        "minimum_price" => need(
            min_price.is_some(),
            "min_price",
            "a minimum-price contract states its floor",
        )?,
        _ => {}
    }
    for (field, value) in [
        ("price", price),
        ("min_price", min_price),
        ("futures_price", futures_price),
    ] {
        if value.is_some_and(|v| v < Decimal::ZERO) {
            return Err(Error::field(field, "must not be below zero"));
        }
    }
    Ok(())
}

fn uuid_of(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|v| Uuid::parse_str(v).ok())
}

/// The order a contract's deliveries come in on, checked against the
/// contract: of its company, party and item.
async fn check_order(
    ctx: &mut Ctx<'_>,
    direction: &str,
    company: Uuid,
    party: Uuid,
    item: Uuid,
    order: Uuid,
    line: Uuid,
) -> Result<()> {
    let doc_type = if direction == "sale" {
        "sales_order"
    } else {
        "purchase_order"
    };
    let doc = erpcraft_kernel::document::get(ctx, doc_type, order)
        .await
        .map_err(|_| Error::field("order_id", "no such order"))?;
    let party_field = if direction == "sale" {
        "customer_id"
    } else {
        "vendor_id"
    };
    if doc.header.company_id != company || uuid_of(&doc.body[party_field]) != Some(party) {
        return Err(Error::field(
            "order_id",
            "the order is of another company or party",
        ));
    }
    let found = doc.body["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| uuid_of(&l["id"]) == Some(line));
    match found {
        Some(l) if uuid_of(&l["item_id"]) == Some(item) => Ok(()),
        Some(_) => Err(Error::field(
            "order_line_id",
            "the order line is of another item",
        )),
        None => Err(Error::field("order_line_id", "no such line on the order")),
    }
}

/// A record of another module, as the caller may read it, else a field
/// error.
async fn exists(ctx: &mut Ctx<'_>, entity: &str, id: Uuid, field: &str) -> Result<Value> {
    erpcraft_kernel::entity::get(ctx, entity, id)
        .await
        .map_err(|_| Error::field(field, format!("no such {entity}")))
}

// ------------------------------------------------------------ create

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// purchase (from a vendor) or sale (to a customer).
    direction: String,
    /// The vendor of a purchase, the customer of a sale.
    party_id: Uuid,
    /// The item.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Uuid,
    /// The quantity, in the item's stock unit.
    qty: Decimal,
    /// How many percent more or less than the quantity still fulfils it;
    /// 0 when omitted.
    tolerance_percent: Option<Decimal>,
    /// The first day of the delivery window.
    delivery_from: NaiveDate,
    /// The last day of the delivery window.
    delivery_to: NaiveDate,
    /// Where the goods are delivered.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    warehouse_id: Option<Uuid>,
    /// Where the goods are delivered, in words: a place that is not a
    /// warehouse.
    location: Option<String>,
    /// flat, basis, hedge_to_arrive, price_later or minimum_price.
    pricing_type: String,
    /// The currency of its prices; the accounting currency when omitted.
    currency: Option<String>,
    /// The futures contract it is priced against, by its symbol.
    futures_symbol: Option<String>,
    /// The futures month it is priced against, YYYY-MM: required for basis
    /// and hedge-to-arrive.
    futures_month: Option<String>,
    /// Hedge to arrive: the futures price agreed now.
    futures_price: Option<Decimal>,
    /// Basis: the basis agreed now (below zero under the futures price).
    basis: Option<Decimal>,
    /// Flat: the price of one stock unit.
    price: Option<Decimal>,
    /// Minimum price: the floor.
    min_price: Option<Decimal>,
    /// What goods delivered and not yet priced are accrued at; the
    /// company's policy decides when omitted.
    provisional_price: Option<Decimal>,
    /// A deferred payment: the day settlements of it are due.
    payment_date: Option<NaiveDate>,
    /// The order its deliveries come in on (a purchase or sales order),
    /// whose line a settlement invoices.
    order_id: Option<Uuid>,
    /// The order's line for the item.
    order_line_id: Option<Uuid>,
    /// Its number; the next of the company's series when omitted.
    number: Option<String>,
    /// A note.
    note: Option<String>,
}

pub struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = ContractView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.create",
            "Make a purchase or sale contract with a party for a quantity of an item (in its \
             stock unit) with a tolerance, a delivery window and a place, priced flat (now), \
             by basis (futures later), hedge to arrive (basis later), price later or with a \
             minimum price. A flat contract is priced in full at once; the others by \
             commodity_contract.price. Takes commodity_contract:manage.",
        )
        .label("New contract")
        .resource("commodity_contract")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<ContractView> {
        let company = input.company_id;
        ctx.require(MANAGE, company)?;
        if !["purchase", "sale"].contains(&input.direction.as_str()) {
            return Err(Error::field("direction", "must be purchase or sale"));
        }
        if input.qty <= Decimal::ZERO {
            return Err(Error::field("qty", "must be more than zero"));
        }
        let tolerance = input.tolerance_percent.unwrap_or_default();
        if tolerance < Decimal::ZERO || tolerance > Decimal::ONE_HUNDRED {
            return Err(Error::field(
                "tolerance_percent",
                "must be between 0 and 100",
            ));
        }
        if input.delivery_to < input.delivery_from {
            return Err(Error::field(
                "delivery_to",
                "must not be before delivery_from",
            ));
        }
        let month = clean(input.futures_month, 7);
        check_prices(
            &input.pricing_type,
            month.as_deref(),
            input.futures_price,
            input.basis,
            input.price,
            input.min_price,
        )?;
        let party_entity = party_entity(&input.direction);
        exists(ctx, party_entity, input.party_id, "party_id").await?;
        let item = exists(ctx, "item", input.item_id, "item_id").await?;
        if uuid_of(&item["company_id"]).is_some_and(|c| c != company) {
            return Err(Error::field("item_id", "the item is of another company"));
        }
        if let Some(warehouse) = input.warehouse_id {
            let found = exists(ctx, "warehouse", warehouse, "warehouse_id").await?;
            if uuid_of(&found["company_id"]) != Some(company) {
                return Err(Error::field(
                    "warehouse_id",
                    "the warehouse is of another company",
                ));
            }
        }
        match (input.order_id, input.order_line_id) {
            (Some(order), Some(line)) => {
                check_order(
                    ctx,
                    &input.direction,
                    company,
                    input.party_id,
                    input.item_id,
                    order,
                    line,
                )
                .await?
            }
            (None, None) => {}
            _ => {
                return Err(Error::field(
                    "order_line_id",
                    "an order is named with its line",
                ));
            }
        }
        let currency = match clean(input.currency, 3) {
            Some(currency) => currency.to_uppercase(),
            None => erpcraft_kernel::company::base_currency(&mut *ctx.conn, company).await?,
        };
        let known: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM currency WHERE code = $1)")
                .bind(&currency)
                .fetch_one(&mut *ctx.conn)
                .await?;
        if !known {
            return Err(Error::field("currency", "no such currency"));
        }
        let number = match clean(input.number, 60) {
            Some(number) => number,
            None => {
                let prefix = if input.direction == "sale" {
                    "SC"
                } else {
                    "PC"
                };
                erpcraft_kernel::numbering::next(
                    &mut *ctx.conn,
                    company,
                    prefix,
                    input.delivery_from.year(),
                )
                .await?
            }
        };
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM commodity_contract WHERE company_id = $1 AND number = $2)",
        )
        .bind(company)
        .bind(&number)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if taken {
            return Err(Error::field(
                "number",
                "the company has a contract of this number",
            ));
        }
        let id = new_id();
        let me = person(ctx.actor);
        sqlx::query(
            "INSERT INTO commodity_contract (id, company_id, number, direction, party_id, item_id,
                 qty, tolerance_percent, delivery_from, delivery_to, warehouse_id, location,
                 pricing_type, currency, futures_symbol, futures_month, futures_price, basis,
                 price, min_price, provisional_price, payment_date, order_id, order_line_id,
                 note, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                     $17, $18, $19, $20, $21, $22, $23, $24, $25, $26)",
        )
        .bind(id)
        .bind(company)
        .bind(&number)
        .bind(&input.direction)
        .bind(input.party_id)
        .bind(input.item_id)
        .bind(six(input.qty))
        .bind(tolerance)
        .bind(input.delivery_from)
        .bind(input.delivery_to)
        .bind(input.warehouse_id)
        .bind(clean(input.location, 200))
        .bind(&input.pricing_type)
        .bind(&currency)
        .bind(clean(input.futures_symbol, 20))
        .bind(&month)
        .bind(input.futures_price)
        .bind(input.basis)
        .bind(input.price)
        .bind(input.min_price)
        .bind(input.provisional_price)
        .bind(input.payment_date)
        .bind(input.order_id)
        .bind(input.order_line_id)
        .bind(clean(input.note, 2000))
        .bind(me)
        .execute(&mut *ctx.conn)
        .await?;
        if input.pricing_type == "flat" {
            sqlx::query(
                "INSERT INTO commodity_pricing (id, contract_id, company_id, seq, qty,
                     futures_price, basis, price, priced_on, note, priced_by)
                 VALUES ($1, $2, $3, 1, $4, $5, $6, $7, $8, 'flat price, priced with the contract', $9)",
            )
            .bind(new_id())
            .bind(id)
            .bind(company)
            .bind(six(input.qty))
            .bind(input.futures_price)
            .bind(input.basis)
            .bind(input.price)
            .bind(Utc::now().date_naive())
            .bind(me)
            .execute(&mut *ctx.conn)
            .await?;
        }
        ctx.touch("commodity_contract", id);
        reread(ctx, id).await
    }
}

// ------------------------------------------------------------ amend

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AmendInput {
    /// The contract.
    id: Uuid,
    /// Why it changes: kept with the amendment.
    reason: String,
    /// A new quantity: not below what was priced or settled.
    qty: Option<Decimal>,
    /// A new tolerance, in percent.
    tolerance_percent: Option<Decimal>,
    /// A new start of the delivery window.
    delivery_from: Option<NaiveDate>,
    /// A new end of the delivery window.
    delivery_to: Option<NaiveDate>,
    /// A new warehouse to deliver to.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    warehouse_id: Option<Uuid>,
    /// A new place, in words.
    location: Option<String>,
    /// A new futures symbol.
    futures_symbol: Option<String>,
    /// A new futures month, YYYY-MM (a roll).
    futures_month: Option<String>,
    /// Hedge to arrive: a new futures price, for fixings to come.
    futures_price: Option<Decimal>,
    /// Basis: a new basis, for fixings to come.
    basis: Option<Decimal>,
    /// Flat: a new price, while nothing is settled.
    price: Option<Decimal>,
    /// Minimum price: a new floor, for fixings to come.
    min_price: Option<Decimal>,
    /// A new provisional price for accruals.
    provisional_price: Option<Decimal>,
    /// A new payment date.
    payment_date: Option<NaiveDate>,
    /// A new note.
    note: Option<String>,
}

pub struct Amend;

/// One field's change: before and after, when they differ.
fn change<T: Serialize + PartialEq>(
    changes: &mut Map<String, Value>,
    field: &str,
    before: &T,
    after: Option<T>,
) -> Option<T> {
    let after = after?;
    if &after == before {
        return None;
    }
    changes.insert(field.into(), json!({ "before": before, "after": &after }));
    Some(after)
}

#[async_trait]
impl Command for Amend {
    type Input = AmendInput;
    type Output = ContractView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.amend",
            "Amend an open contract: its quantity, tolerance, delivery window and place, futures \
             month (a roll), basis, futures price, flat price, floor, provisional price, payment \
             date or note. Each amendment is kept with the values before and after and the \
             reason, and raises the contract's version. Fixings already made keep their \
             prices. Takes commodity_contract:manage.",
        )
        .resource("commodity_contract")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AmendInput) -> Result<ContractView> {
        let c = acting_on(ctx, input.id, MANAGE).await?;
        if c.status != "open" {
            return Err(Error::state(format!(
                "a {} contract is not amended",
                c.status
            )));
        }
        let reason = clean(Some(input.reason), 2000)
            .ok_or_else(|| Error::field("reason", "say why the contract changes"))?;
        let mut changes = Map::new();
        let qty = change(&mut changes, "qty", &c.qty, input.qty.map(six));
        let tolerance = change(
            &mut changes,
            "tolerance_percent",
            &c.tolerance_percent,
            input.tolerance_percent,
        );
        let from = change(
            &mut changes,
            "delivery_from",
            &c.delivery_from,
            input.delivery_from,
        );
        let to = change(
            &mut changes,
            "delivery_to",
            &c.delivery_to,
            input.delivery_to,
        );
        let warehouse = change(
            &mut changes,
            "warehouse_id",
            &c.warehouse_id,
            input.warehouse_id.map(Some),
        );
        let location = change(
            &mut changes,
            "location",
            &c.location,
            input.location.map(|l| clean(Some(l), 200)),
        );
        let symbol = change(
            &mut changes,
            "futures_symbol",
            &c.futures_symbol,
            input.futures_symbol.map(|s| clean(Some(s), 20)),
        );
        let month = change(
            &mut changes,
            "futures_month",
            &c.futures_month,
            input.futures_month.map(|m| clean(Some(m), 7)),
        );
        let futures = change(
            &mut changes,
            "futures_price",
            &c.futures_price,
            input.futures_price.map(Some),
        );
        let basis = change(&mut changes, "basis", &c.basis, input.basis.map(Some));
        let price = change(&mut changes, "price", &c.price, input.price.map(Some));
        let floor = change(
            &mut changes,
            "min_price",
            &c.min_price,
            input.min_price.map(Some),
        );
        let provisional = change(
            &mut changes,
            "provisional_price",
            &c.provisional_price,
            input.provisional_price.map(Some),
        );
        let payment = change(
            &mut changes,
            "payment_date",
            &c.payment_date,
            input.payment_date.map(Some),
        );
        let note = change(
            &mut changes,
            "note",
            &c.note,
            input.note.map(|n| clean(Some(n), 2000)),
        );
        if changes.is_empty() {
            return Err(Error::validation("the amendment changes nothing"));
        }
        // What the contract becomes, checked as a whole.
        let new_qty = qty.unwrap_or(c.qty);
        let new_tolerance = tolerance.unwrap_or(c.tolerance_percent);
        let new_from = from.unwrap_or(c.delivery_from);
        let new_to = to.unwrap_or(c.delivery_to);
        let new_month = month.clone().unwrap_or(c.futures_month.clone());
        let new_futures = futures.unwrap_or(c.futures_price);
        let new_basis = basis.unwrap_or(c.basis);
        let new_price = price.unwrap_or(c.price);
        let new_floor = floor.unwrap_or(c.min_price);
        if new_qty <= Decimal::ZERO {
            return Err(Error::field("qty", "must be more than zero"));
        }
        if new_tolerance < Decimal::ZERO || new_tolerance > Decimal::ONE_HUNDRED {
            return Err(Error::field(
                "tolerance_percent",
                "must be between 0 and 100",
            ));
        }
        if new_to < new_from {
            return Err(Error::field(
                "delivery_to",
                "must not be before delivery_from",
            ));
        }
        // A basis contract's futures price and a hedge-to-arrive's basis
        // are fixed by pricing, not by amendment.
        let (check_futures, check_basis) = match c.pricing_type.as_str() {
            "basis" if futures.is_some() => {
                return Err(Error::field(
                    "futures_price",
                    "a basis contract's futures price is fixed by commodity_contract.price",
                ));
            }
            "hedge_to_arrive" if basis.is_some() => {
                return Err(Error::field(
                    "basis",
                    "a hedge-to-arrive contract's basis is fixed by commodity_contract.price",
                ));
            }
            "basis" => (None, new_basis),
            "hedge_to_arrive" => (new_futures, None),
            _ => (new_futures, new_basis),
        };
        check_prices(
            &c.pricing_type,
            new_month.as_deref(),
            check_futures,
            check_basis,
            new_price,
            new_floor,
        )?;
        let t = totals(ctx, c.id).await?;
        if c.is_flat() {
            let settled: Decimal = sqlx::query_scalar(
                "SELECT COALESCE(sum(settled_qty), 0) FROM commodity_pricing WHERE contract_id = $1",
            )
            .bind(c.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if price.is_some() && settled > Decimal::ZERO {
                return Err(Error::field(
                    "price",
                    "part of the contract is settled at its price: the price stays",
                ));
            }
            if new_qty < settled {
                return Err(Error::field(
                    "qty",
                    format!("{} is settled already", settled.normalize()),
                ));
            }
            sqlx::query(
                "UPDATE commodity_pricing SET qty = GREATEST($2, settled_qty), price = $3
                 WHERE contract_id = $1 AND seq = 1",
            )
            .bind(c.id)
            .bind(new_qty)
            .bind(new_price)
            .execute(&mut *ctx.conn)
            .await?;
        } else if new_qty < t.priced {
            return Err(Error::field(
                "qty",
                format!("{} is priced already", t.priced.normalize()),
            ));
        }
        if let Some(Some(warehouse)) = warehouse {
            let found = exists(ctx, "warehouse", warehouse, "warehouse_id").await?;
            if uuid_of(&found["company_id"]) != Some(c.company_id) {
                return Err(Error::field(
                    "warehouse_id",
                    "the warehouse is of another company",
                ));
            }
        }
        let version = c.version + 1;
        sqlx::query(
            "UPDATE commodity_contract SET qty = $2, tolerance_percent = $3, delivery_from = $4,
                 delivery_to = $5, warehouse_id = $6, location = $7, futures_symbol = $8,
                 futures_month = $9, futures_price = $10, basis = $11, price = $12,
                 min_price = $13, provisional_price = $14, payment_date = $15, note = $16,
                 version = $17
             WHERE id = $1",
        )
        .bind(c.id)
        .bind(new_qty)
        .bind(new_tolerance)
        .bind(new_from)
        .bind(new_to)
        .bind(warehouse.unwrap_or(c.warehouse_id))
        .bind(location.unwrap_or(c.location.clone()))
        .bind(symbol.unwrap_or(c.futures_symbol.clone()))
        .bind(&new_month)
        .bind(new_futures)
        .bind(new_basis)
        .bind(new_price)
        .bind(new_floor)
        .bind(provisional.unwrap_or(c.provisional_price))
        .bind(payment.unwrap_or(c.payment_date))
        .bind(note.unwrap_or(c.note.clone()))
        .bind(version)
        .execute(&mut *ctx.conn)
        .await?;
        sqlx::query(
            "INSERT INTO commodity_amendment (id, contract_id, company_id, version, changes,
                 reason, amended_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(new_id())
        .bind(c.id)
        .bind(c.company_id)
        .bind(version)
        .bind(Value::Object(changes))
        .bind(&reason)
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        reread(ctx, c.id).await
    }
}

// ------------------------------------------------------------ close

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CloseInput {
    /// The contract.
    id: Uuid,
    /// Why it closes, kept with it: needed when it is short.
    reason: Option<String>,
}

pub struct Close;

#[async_trait]
impl Command for Close {
    type Input = CloseInput;
    type Output = ContractView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.close",
            "Close an open contract: no more deliveries are applied to it; what was delivered \
             can still be priced and settled. A contract short of its quantity less its \
             tolerance closes only as the policy commodity_contract.close_short allows \
             (refused unless configured). Takes commodity_contract:manage.",
        )
        .resource("commodity_contract")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CloseInput) -> Result<ContractView> {
        let c = acting_on(ctx, input.id, MANAGE).await?;
        if c.status != "open" {
            return Err(Error::state(format!(
                "a {} contract is not closed",
                c.status
            )));
        }
        let t = totals(ctx, c.id).await?;
        let short_by = (c.floor() - t.delivered).max(Decimal::ZERO);
        let short_percent =
            ((c.qty - t.delivered).max(Decimal::ZERO) * Decimal::ONE_HUNDRED / c.qty).round_dp(4);
        ctx.decide(
            CLOSE_SHORT,
            c.company_id,
            json!({
                "direction": c.direction,
                "contracted": c.qty.to_string(),
                "delivered": t.delivered.to_string(),
                "short_by": short_by.to_string(),
                "short_percent": short_percent.to_string(),
            }),
        )
        .await?;
        let reason = clean(input.reason, 2000);
        if short_by > Decimal::ZERO && reason.is_none() {
            return Err(Error::field(
                "reason",
                "the contract is short: say why it closes",
            ));
        }
        sqlx::query(
            "UPDATE commodity_contract SET status = 'closed', closed_at = now(), close_reason = $2
             WHERE id = $1",
        )
        .bind(c.id)
        .bind(reason)
        .execute(&mut *ctx.conn)
        .await?;
        reread(ctx, c.id).await
    }
}

// ------------------------------------------------------------ cancel

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelInput {
    /// The contract.
    id: Uuid,
    /// Why it is cancelled.
    reason: String,
}

pub struct Cancel;

#[async_trait]
impl Command for Cancel {
    type Input = CancelInput;
    type Output = ContractView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "commodity_contract.cancel",
            "Cancel an open contract nothing was delivered on, priced (beyond a flat \
             contract's own price) or settled: it never happened. Takes \
             commodity_contract:manage.",
        )
        .resource("commodity_contract")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CancelInput) -> Result<ContractView> {
        let c = acting_on(ctx, input.id, MANAGE).await?;
        if c.status != "open" {
            return Err(Error::state(format!(
                "a {} contract is not cancelled",
                c.status
            )));
        }
        let reason = clean(Some(input.reason), 2000)
            .ok_or_else(|| Error::field("reason", "say why it is cancelled"))?;
        let t = totals(ctx, c.id).await?;
        let fixed = if c.is_flat() { Decimal::ZERO } else { t.priced };
        if t.delivered > Decimal::ZERO || fixed > Decimal::ZERO || t.settled > Decimal::ZERO {
            return Err(Error::state(
                "deliveries, prices or settlements stand on the contract: close it instead",
            ));
        }
        sqlx::query(
            "UPDATE commodity_contract SET status = 'cancelled', closed_at = now(),
                 close_reason = $2
             WHERE id = $1",
        )
        .bind(c.id)
        .bind(reason)
        .execute(&mut *ctx.conn)
        .await?;
        reread(ctx, c.id).await
    }
}

// ------------------------------------------------------------ show

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowInput {
    /// The contract.
    id: Uuid,
}

pub struct Show;

#[async_trait]
impl Command for Show {
    type Input = ShowInput;
    type Output = ContractView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "commodity_contract.get",
            "A contract with what was delivered, priced and settled, its open quantity, its \
             fixings, deliveries applied, amendments, settlements and accruals. Takes \
             commodity_contract:read.",
        )
        .resource("commodity_contract")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ShowInput) -> Result<ContractView> {
        let Some(found) = load(ctx, input.id, false).await? else {
            return Err(Error::not_found("commodity_contract"));
        };
        if !ctx.actor.can(READ, found.company_id) {
            return Err(Error::not_found("commodity_contract"));
        }
        view(ctx, found).await
    }
}
