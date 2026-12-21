//! Replenishment: `replenish.run` makes tasks that fill picking locations
//! from bulk and component bins from a store, by the replenishment rules.
//! A rule whose location holds less than its low mark, counting what open
//! tasks are bringing, gets tasks for what fills it to its full mark, as
//! far as its source has it free (released lots, first expiring first, not
//! blocked). The tasks are confirmed by scan with `replenish.confirm`.

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, Uuid, async_trait, new_id,
    schemars,
};
use serde::{Deserialize, Serialize};

use crate::REPLENISH;
use crate::ask::{self, Item, Locations};
use crate::task::{self, TaskView};

/// Write replenishment tasks moving `qty` of an item from one location to
/// another, from what the source has free. What they take, and their ids.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn tasks(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    locations: &Locations,
    item: &Item,
    from: Uuid,
    to: Uuid,
    qty: Decimal,
    rule: Option<Uuid>,
    card: Option<Uuid>,
) -> Result<(Decimal, Vec<Uuid>)> {
    let source = locations.get(from)?.clone();
    let target = locations.get(to)?.clone();
    let open: Vec<(Option<String>, Decimal)> = sqlx::query_as(
        "SELECT lot, sum(qty - qty_done - qty_short) FROM warehouse_task
         WHERE company_id = $1 AND item_id = $2 AND from_location_id = $3 AND status = 'open'
         GROUP BY lot",
    )
    .bind(company)
    .bind(item.id)
    .bind(from)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut left = qty;
    let mut ids = vec![];
    for stock in ask::movable(ctx, company, item, from).await? {
        if left <= Decimal::ZERO {
            break;
        }
        let sent: Decimal = open
            .iter()
            .filter(|(lot, _)| *lot == stock.lot)
            .map(|(_, q)| *q)
            .sum();
        let take = (stock.qty - sent).min(left);
        if take <= Decimal::ZERO {
            continue;
        }
        left -= take;
        let id = new_id();
        sqlx::query(
            "INSERT INTO warehouse_task (id, company_id, kind, item_id, item_code, lot,
                 expiry_date, from_location_id, from_location_code, to_location_id,
                 to_location_code, rule_id, card_id, qty, seq)
             VALUES ($1, $2, 'replenish', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                     COALESCE($14, 0))",
        )
        .bind(id)
        .bind(company)
        .bind(item.id)
        .bind(&item.code)
        .bind(&stock.lot)
        .bind(stock.expiry)
        .bind(source.id)
        .bind(&source.code)
        .bind(target.id)
        .bind(&target.code)
        .bind(rule)
        .bind(card)
        .bind(take)
        .bind(source.walk_seq)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("warehouse_task", id);
        ids.push(id);
    }
    Ok((qty - left, ids))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunInput {
    /// The company whose rules are run.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// Only this rule.
    rule_id: Option<Uuid>,
}

/// A rule that needed goods its source did not have.
#[derive(Serialize, JsonSchema)]
pub struct Unfilled {
    rule_id: Uuid,
    item_code: String,
    location_code: String,
    /// What was needed and not found at the source.
    qty: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub struct RunOutput {
    /// The tasks made, in walking order of their sources.
    tasks: Vec<TaskView>,
    unfilled: Vec<Unfilled>,
}

pub struct Run;

#[async_trait]
impl Command for Run {
    type Input = RunInput;
    type Output = RunOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "replenish.run",
            "Run the replenishment rules of a company (or one): each location that holds less \
             than its low mark, counting what open tasks are bringing, gets tasks to fill it \
             to its full mark from its source, as far as the source has goods free (released \
             lots first expiring first, nothing blocked). Confirm them with replenish.confirm. \
             A schedule can run it.",
        )
        .permission(REPLENISH)
        .resource("replenishment_rule")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RunInput) -> Result<RunOutput> {
        let company = input.company_id;
        ctx.require(REPLENISH, company)?;
        // One allocation of the company's stock at a time (see pick.release).
        ask::allocating(ctx, company).await?;
        let rules: Vec<(Uuid, Uuid, Uuid, Uuid, Decimal, Decimal)> = sqlx::query_as(
            "SELECT id, item_id, location_id, from_location_id, min_qty, max_qty
             FROM replenishment_rule
             WHERE company_id = $1 AND active AND ($2::uuid IS NULL OR id = $2)
             ORDER BY created_at, id FOR UPDATE",
        )
        .bind(company)
        .bind(input.rule_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        if input.rule_id.is_some() && rules.is_empty() {
            return Err(Error::not_found("replenishment rule"));
        }
        let locations = Locations::load(ctx, company).await?;
        let mut made = vec![];
        let mut unfilled = vec![];
        for (rule, item_id, location, from, min, max) in rules {
            let item = ask::item(ctx, item_id).await?;
            let there: Decimal = ask::on_hand(ctx, company, Some(item_id))
                .await?
                .into_iter()
                .filter(|r| r.1 == location)
                .map(|r| r.2)
                .sum();
            let coming: Decimal = sqlx::query_scalar(
                "SELECT COALESCE(sum(qty - qty_done - qty_short), 0) FROM warehouse_task
                 WHERE company_id = $1 AND item_id = $2 AND to_location_id = $3
                   AND kind = 'replenish' AND status = 'open'",
            )
            .bind(company)
            .bind(item_id)
            .bind(location)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if there + coming >= min {
                continue;
            }
            let need = max - there - coming;
            let (got, ids) = tasks(
                ctx,
                company,
                &locations,
                &item,
                from,
                location,
                need,
                Some(rule),
                None,
            )
            .await?;
            made.extend(ids);
            if got < need {
                unfilled.push(Unfilled {
                    rule_id: rule,
                    item_code: item.code.clone(),
                    location_code: locations
                        .get(location)
                        .map(|l| l.code.clone())
                        .unwrap_or_default(),
                    qty: (need - got).normalize(),
                });
            }
        }
        if made.is_empty() {
            ctx.no_change();
        }
        let mut tasks = vec![];
        for id in made {
            tasks.push(task::view(ctx, id).await?);
        }
        tasks.sort_by_key(|t| t.seq);
        Ok(RunOutput { tasks, unfilled })
    }
}
