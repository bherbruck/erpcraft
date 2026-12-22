//! What the contracts add up to: positions per item and month, and the
//! exposure to futures prices not yet fixed, published for a hedging
//! module to net against its futures.

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, JsonSchema, Result, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::READ;

/// Per contract: what counts as contracted (a closed contract counts what
/// was delivered on it), delivered, priced, settled, and whether its
/// futures price is still open.
const PER_CONTRACT: &str = "
    WITH t AS (
        SELECT c.id, c.company_id, c.item_id, c.direction, c.status, c.pricing_type,
               c.futures_symbol, c.futures_month,
               to_char(c.delivery_to, 'YYYY-MM') AS month,
               c.qty,
               COALESCE((SELECT sum(a.qty) FROM commodity_application a
                          WHERE a.contract_id = c.id AND a.unapplied_at IS NULL), 0) AS delivered,
               COALESCE((SELECT sum(p.qty) FROM commodity_pricing p
                          WHERE p.contract_id = c.id), 0) AS priced,
               COALESCE((SELECT sum(s.qty) FROM commodity_settlement s
                          WHERE s.contract_id = c.id), 0) AS settled
        FROM commodity_contract c
        WHERE c.company_id = $1 AND c.status <> 'cancelled'
          AND ($2::uuid IS NULL OR c.item_id = $2)
    ),
    k AS (
        SELECT t.*,
               CASE WHEN status = 'closed' THEN delivered ELSE GREATEST(qty, delivered) END
                   AS contracted,
               CASE WHEN pricing_type = 'flat'
                    THEN GREATEST(qty, delivered) ELSE priced END AS fixed
        FROM t
    )";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PositionsInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// Only this item.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Option<Uuid>,
    /// Only purchase or only sale.
    direction: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PositionRow {
    pub item_id: Uuid,
    /// purchase or sale.
    pub direction: String,
    /// The month the delivery windows end in, YYYY-MM.
    pub month: String,
    pub contracts: i64,
    /// Open contracts' quantity (or what was delivered, when more) and
    /// what closed ones delivered.
    pub contracted: Decimal,
    pub delivered: Decimal,
    pub priced: Decimal,
    /// Contracted, not priced.
    pub unpriced: Decimal,
    /// Delivered, not priced.
    pub delivered_unpriced: Decimal,
    /// Contracted, not delivered.
    pub open: Decimal,
    pub settled: Decimal,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PositionsOutput {
    pub rows: Vec<PositionRow>,
}

pub struct Positions;

#[async_trait]
impl Command for Positions {
    type Input = PositionsInput;
    type Output = PositionsOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "commodity_contract.positions",
            "A company's contract positions per item, direction and month of the delivery \
             window's end: contracted, delivered, priced, contracted and not priced, \
             delivered and not priced, open (not delivered) and settled, in the item's stock \
             unit. Cancelled contracts are left out; a closed one counts what was delivered \
             on it. Takes commodity_contract:read.",
        )
        .resource("commodity_contract")
        .target(false)
        .report("Contract positions")
        .rows("rows")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PositionsInput) -> Result<PositionsOutput> {
        ctx.require(READ, input.company_id)?;
        let rows = sqlx::query_as(&format!(
            "{PER_CONTRACT}
             SELECT item_id, direction, month, count(*) AS contracts,
                    sum(contracted) AS contracted, sum(delivered) AS delivered,
                    sum(LEAST(fixed, contracted)) AS priced,
                    sum(GREATEST(contracted - fixed, 0)) AS unpriced,
                    sum(GREATEST(delivered - fixed, 0)) AS delivered_unpriced,
                    sum(GREATEST(contracted - delivered, 0)) AS open,
                    sum(settled) AS settled
             FROM k
             WHERE ($3::text IS NULL OR direction = $3)
             GROUP BY item_id, direction, month
             ORDER BY item_id, direction, month"
        ))
        .bind(input.company_id)
        .bind(input.item_id)
        .bind(input.direction)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(PositionsOutput { rows })
    }
}

// ------------------------------------------------------------ exposure

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExposureInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// Only this item.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "item", "key": "id" }))]
    item_id: Option<Uuid>,
    /// Only contracts priced against this futures symbol.
    futures_symbol: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct ExposureRow {
    pub item_id: Uuid,
    pub futures_symbol: Option<String>,
    /// YYYY-MM; empty for contracts that name none.
    pub futures_month: Option<String>,
    /// Bought on contracts whose futures price is not fixed.
    pub purchase_qty: Decimal,
    /// Sold on contracts whose futures price is not fixed.
    pub sale_qty: Decimal,
    /// Bought less sold: above zero is long.
    pub net_qty: Decimal,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ExposureOutput {
    pub rows: Vec<ExposureRow>,
}

pub struct Exposure;

#[async_trait]
impl Command for Exposure {
    type Input = ExposureInput;
    type Output = ExposureOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "commodity_contract.exposure",
            "The quantity on a company's contracts whose futures price is not fixed yet (basis, \
             price-later and minimum-price contracts, less what their fixings priced) per item, \
             futures symbol and month: bought, sold and net (long above zero), in the item's \
             stock unit. Flat and hedge-to-arrive contracts have their futures fixed and are \
             not counted. Published for a hedging module to net against futures positions. \
             Takes commodity_contract:read.",
        )
        .resource("commodity_contract")
        .target(false)
        .report("Unpriced exposure")
        .rows("rows")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ExposureInput) -> Result<ExposureOutput> {
        ctx.require(READ, input.company_id)?;
        let rows = sqlx::query_as(&format!(
            "{PER_CONTRACT},
             e AS (
                 SELECT item_id, futures_symbol, futures_month, direction,
                        GREATEST(contracted - priced, 0) AS open_qty
                 FROM k
                 WHERE pricing_type IN ('basis', 'price_later', 'minimum_price')
                   AND ($3::text IS NULL OR futures_symbol = $3)
             )
             SELECT item_id, futures_symbol, futures_month,
                    COALESCE(sum(open_qty) FILTER (WHERE direction = 'purchase'), 0)
                        AS purchase_qty,
                    COALESCE(sum(open_qty) FILTER (WHERE direction = 'sale'), 0) AS sale_qty,
                    COALESCE(sum(CASE WHEN direction = 'purchase' THEN open_qty
                                      ELSE -open_qty END), 0) AS net_qty
             FROM e
             GROUP BY item_id, futures_symbol, futures_month
             HAVING sum(open_qty) > 0
             ORDER BY item_id, futures_symbol, futures_month"
        ))
        .bind(input.company_id)
        .bind(input.item_id)
        .bind(input.futures_symbol)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(ExposureOutput { rows })
    }
}
