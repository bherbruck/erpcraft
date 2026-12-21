//! Supplies kept only as a level: enough, running low, or out. Gloves,
//! tape and cleaning cloths are not worth a stock ledger; someone scans
//! the shelf's code and says how it stands, and whoever buys them hears
//! of it through the event `warehouse.supply_level`.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, Uuid, async_trait, schemars,
};
use serde::{Deserialize, Serialize};

use crate::SUPPLY;
use crate::ask;

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Enough,
    Low,
    Out,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Enough => "enough",
            Level::Low => "low",
            Level::Out => "out",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportInput {
    /// The supply, as scan.resolve found it.
    id: Option<Uuid>,
    /// Or its company and code.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The code printed on it, with company_id.
    code: Option<String>,
    /// How it stands now: enough, low or out.
    level: Level,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct Supply {
    id: Uuid,
    company_id: Uuid,
    code: String,
    name: String,
    place: Option<String>,
    level: String,
    level_changed_at: Option<DateTime<Utc>>,
    level_changed_by: Option<Uuid>,
}

/// The event `warehouse.supply_level`.
#[derive(Serialize, JsonSchema)]
pub struct SupplyLevel {
    company_id: Uuid,
    supply_item_id: Uuid,
    code: String,
    name: String,
    place: Option<String>,
    /// enough, low or out.
    level: String,
    previous: String,
}

const COLUMNS: &str = "id, company_id, code, name, place, level, level_changed_at, \
    level_changed_by";

pub struct Report;

#[async_trait]
impl Command for Report {
    type Input = ReportInput;
    type Output = Supply;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "supply.report",
            "Say how a supply not kept in stock stands: enough, low or out. A change publishes \
             warehouse.supply_level, which a wire can send to whoever buys it.",
        )
        .permission(SUPPLY)
        .resource("supply_item")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReportInput) -> Result<Supply> {
        let found: Option<Supply> = match (input.id, input.company_id, &input.code) {
            (Some(id), _, _) => {
                sqlx::query_as(&format!(
                    "SELECT {COLUMNS} FROM supply_item WHERE id = $1 FOR UPDATE"
                ))
                .bind(id)
                .fetch_optional(&mut *ctx.conn)
                .await?
            }
            (None, Some(company), Some(code)) => {
                sqlx::query_as(&format!(
                    "SELECT {COLUMNS} FROM supply_item
                     WHERE company_id = $1 AND lower(code) = lower($2) FOR UPDATE"
                ))
                .bind(company)
                .bind(code.trim())
                .fetch_optional(&mut *ctx.conn)
                .await?
            }
            _ => return Err(Error::validation("give id, or company_id and code")),
        };
        let Some(supply) = found.filter(|s| ctx.actor.can(SUPPLY, s.company_id)) else {
            return Err(Error::not_found("supply"));
        };
        let level = input.level.as_str();
        if supply.level == level {
            ctx.no_change();
            return Ok(supply);
        }
        let updated: Supply = sqlx::query_as(&format!(
            "UPDATE supply_item SET level = $2, level_changed_at = now(), level_changed_by = $3
             WHERE id = $1 RETURNING {COLUMNS}"
        ))
        .bind(supply.id)
        .bind(level)
        .bind(ask::person(ctx))
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.touch("supply_item", supply.id);
        ctx.publish(
            "warehouse.supply_level",
            serde_json::to_value(SupplyLevel {
                company_id: updated.company_id,
                supply_item_id: updated.id,
                code: updated.code.clone(),
                name: updated.name.clone(),
                place: updated.place.clone(),
                level: level.into(),
                previous: supply.level,
            })
            .map_err(Error::internal)?,
        )
        .await?;
        Ok(updated)
    }
}
