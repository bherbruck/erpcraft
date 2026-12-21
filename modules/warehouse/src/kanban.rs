//! Two-bin and kanban cards: scanning a card empty (`kanban.scan`) orders
//! its quantity again, once, until the bin is full again: replenishment
//! tasks from another location (full again when all are closed), or a
//! draft purchase order to the card's vendor (full again with
//! `kanban.refill`, scanned when the goods are in the bin). For screws and
//! gloves this beats any forecast.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, Uuid, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::ask::{self, Locations, uuid};
use crate::{KANBAN, replenish};

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Card {
    id: Uuid,
    company_id: Uuid,
    code: String,
    item_id: Uuid,
    location_id: Uuid,
    qty: Decimal,
    /// transfer or purchase.
    source: String,
    from_location_id: Option<Uuid>,
    vendor_id: Option<Uuid>,
    unit_price: Option<Decimal>,
    /// full or empty.
    status: String,
    emptied_at: Option<DateTime<Utc>>,
    times_emptied: i32,
    /// The draft purchase order of the last emptying.
    order_id: Option<Uuid>,
    /// The first replenishment task of the last emptying, while any is
    /// open; every task of it names the card.
    task_id: Option<Uuid>,
    active: bool,
}

const COLUMNS: &str = "id, company_id, code, item_id, location_id, trim_scale(qty) AS qty, \
    source, from_location_id, vendor_id, unit_price, status, emptied_at, times_emptied, \
    order_id, task_id, active";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CardInput {
    /// The card, as scan.resolve found it.
    id: Option<Uuid>,
    /// Or its company and the code printed on it.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The code printed on it, with company_id.
    code: Option<String>,
}

/// The card named, locked. Missing and forbidden answer the same.
async fn lock(ctx: &mut Ctx<'_>, input: &CardInput) -> Result<Card> {
    let card: Option<Card> = match (input.id, input.company_id, &input.code) {
        (Some(id), _, _) => {
            sqlx::query_as(&format!(
                "SELECT {COLUMNS} FROM kanban_card WHERE id = $1 FOR UPDATE"
            ))
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?
        }
        (None, Some(company), Some(code)) => {
            sqlx::query_as(&format!(
                "SELECT {COLUMNS} FROM kanban_card
                 WHERE company_id = $1 AND lower(code) = lower($2) FOR UPDATE"
            ))
            .bind(company)
            .bind(code.trim())
            .fetch_optional(&mut *ctx.conn)
            .await?
        }
        _ => return Err(Error::validation("give id, or company_id and code")),
    };
    match card {
        Some(card) if ctx.actor.can(KANBAN, card.company_id) => Ok(card),
        _ => Err(Error::not_found("kanban card")),
    }
}

async fn reload(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Card> {
    Ok(
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM kanban_card WHERE id = $1"))
            .bind(id)
            .fetch_one(&mut *ctx.conn)
            .await?,
    )
}

#[derive(Serialize, JsonSchema)]
pub struct ScanOutput {
    card: Card,
    /// Whether this scan ordered it; false when it was ordered already.
    ordered: bool,
    /// What its source did not have free, for a card filled by transfer.
    unfilled: Decimal,
}

/// The event `warehouse.kanban_empty`.
#[derive(Serialize, JsonSchema)]
pub struct KanbanEmpty {
    company_id: Uuid,
    card_id: Uuid,
    code: String,
    item_id: Uuid,
    location_id: Uuid,
    qty: Decimal,
    source: String,
    task_id: Option<Uuid>,
    order_id: Option<Uuid>,
}

pub struct ScanCard;

#[async_trait]
impl Command for ScanCard {
    type Input = CardInput;
    type Output = ScanOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "kanban.scan",
            "Scan a kanban or two-bin card empty: its quantity is ordered again, a \
             replenishment task from its source location, or a draft purchase order to its \
             vendor. A card already empty is not ordered twice. When its source has nothing \
             free the card stays full and ordered is false. Publishes warehouse.kanban_empty.",
        )
        .permission(KANBAN)
        .resource("kanban_card")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CardInput) -> Result<ScanOutput> {
        let card = lock(ctx, &input).await?;
        if card.source != "purchase" {
            // One allocation of the company's stock at a time (see
            // pick.release); taken before anything is read.
            ask::allocating(ctx, card.company_id).await?;
        }
        if !card.active {
            return Err(Error::state(format!("card {} is not in use", card.code)));
        }
        if card.status == "empty" {
            ctx.no_change();
            return Ok(ScanOutput {
                card,
                ordered: false,
                unfilled: Decimal::ZERO,
            });
        }
        let mut task = None;
        let mut order = None;
        let mut unfilled = Decimal::ZERO;
        if card.source == "purchase" {
            let mut line = json!({ "item_id": card.item_id, "warehouse_id": card.location_id,
                                   "qty": card.qty.normalize().to_string() });
            if let Some(price) = card.unit_price {
                line["unit_price"] = json!(price.normalize().to_string());
            }
            order = ask::act(
                ctx,
                "document.create",
                json!({ "doc_type": "purchase_order", "company_id": card.company_id,
                        "doc_date": ask::today(), "memo": format!("Kanban card {}", card.code),
                        "body": { "vendor_id": card.vendor_id, "lines": [line] } }),
                format!("warehouse:kanban:{}:{}", card.id, card.times_emptied),
            )
            .await?
            .and_then(|o| uuid(&o["id"]));
        } else {
            let from = card
                .from_location_id
                .ok_or_else(|| Error::state("the card names no location to fill it from"))?;
            let locations = Locations::load(ctx, card.company_id).await?;
            let item = ask::item(ctx, card.item_id).await?;
            let (got, ids) = replenish::tasks(
                ctx,
                card.company_id,
                &locations,
                &item,
                from,
                card.location_id,
                card.qty,
                None,
                Some(card.id),
            )
            .await?;
            unfilled = (card.qty - got).normalize();
            if ids.is_empty() {
                // Nothing was free to order: the card stays as it was, to
                // be scanned again when the source has goods.
                ctx.no_change();
                return Ok(ScanOutput {
                    card,
                    ordered: false,
                    unfilled,
                });
            }
            task = ids.first().copied();
        }
        sqlx::query(
            "UPDATE kanban_card SET status = 'empty', emptied_at = now(),
                 times_emptied = times_emptied + 1, order_id = $2, task_id = $3
             WHERE id = $1",
        )
        .bind(card.id)
        .bind(order)
        .bind(task)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("kanban_card", card.id);
        ctx.publish(
            "warehouse.kanban_empty",
            serde_json::to_value(KanbanEmpty {
                company_id: card.company_id,
                card_id: card.id,
                code: card.code.clone(),
                item_id: card.item_id,
                location_id: card.location_id,
                qty: card.qty,
                source: card.source.clone(),
                task_id: task,
                order_id: order,
            })
            .map_err(Error::internal)?,
        )
        .await?;
        Ok(ScanOutput {
            card: reload(ctx, card.id).await?,
            ordered: true,
            unfilled,
        })
    }
}

pub struct Refill;

#[async_trait]
impl Command for Refill {
    type Input = CardInput;
    type Output = Card;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "kanban.refill",
            "Scan a card full again: its bin was filled. A card filled by replenishment tasks \
             is full again by itself when all of them are closed, and is refused here while \
             any is open.",
        )
        .permission(KANBAN)
        .resource("kanban_card")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CardInput) -> Result<Card> {
        let card = lock(ctx, &input).await?;
        if card.status == "full" {
            ctx.no_change();
            return Ok(card);
        }
        let open: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM warehouse_task WHERE card_id = $1 AND status = 'open')",
        )
        .bind(card.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if open {
            return Err(Error::state(
                "its replenishment tasks are open: the card is full when they are confirmed; \
                 short or cancel them if the bin was filled otherwise",
            ));
        }
        sqlx::query("UPDATE kanban_card SET status = 'full', task_id = NULL WHERE id = $1")
            .bind(card.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("kanban_card", card.id);
        reload(ctx, card.id).await
    }
}
