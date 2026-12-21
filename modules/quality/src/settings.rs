//! A company's quality settings: who the module's own work runs as (the
//! inspections opened when goods come in, and their holds), and the
//! account scrap is written off to.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, JsonSchema, PgConnection, Result, async_trait, schemars,
};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;

use crate::{INSPECT, MANAGE};

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Settings {
    pub company_id: Uuid,
    /// The user the module's own work runs as.
    pub run_as_id: Option<Uuid>,
    /// The account a scrap disposition's stock adjustment is offset to.
    pub scrap_account_id: Option<Uuid>,
    pub updated_at: DateTime<Utc>,
}

pub(crate) async fn load(conn: &mut PgConnection, company: Uuid) -> Result<Option<Settings>> {
    Ok(sqlx::query_as(
        "SELECT company_id, run_as_id, scrap_account_id, updated_at
         FROM quality_settings WHERE company_id = $1",
    )
    .bind(company)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Tells a field that was left out from one that was sent as null.
fn sent<'de, T, D>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigureInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The user the module's own work runs as: opening the inspections
    /// that goods coming in call for, and holding them. Yourself, a
    /// service principal you own, or, for an administrator, anyone. It
    /// needs inspection:record and the rights to hold lots and handling
    /// units (`stock_lot:set_status`, `stock_hu:set_status`) and
    /// operations. Null to stop opening them.
    #[serde(default, deserialize_with = "sent")]
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as_id: Option<Option<Uuid>>,
    /// The account scrap is written off to (a stock adjustment's offset
    /// account). Null to name it on every scrap.
    #[serde(default, deserialize_with = "sent")]
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "account", "key": "id" }))]
    scrap_account_id: Option<Option<Uuid>>,
}

pub struct Configure;

#[async_trait]
impl Command for Configure {
    type Input = ConfigureInput;
    type Output = Settings;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "quality.configure",
            "Set a company's quality settings: the user the module's own work runs as (the \
             inspections opened when goods are received or produced, and their holds) and \
             the account scrap is written off to. Takes quality:manage. The user must be \
             yourself or a service principal you own, unless you are an administrator. \
             Fields left out keep their value.",
        )
        .label("Quality settings")
        .resource("quality_settings")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ConfigureInput) -> Result<Settings> {
        ctx.require(MANAGE, input.company_id)?;
        if let Some(Some(user)) = input.run_as_id {
            erpcraft_kernel::scheduler::may_run_as(ctx, user).await?;
        }
        let current = load(&mut *ctx.conn, input.company_id).await?;
        let run_as = match input.run_as_id {
            Some(value) => value,
            None => current.as_ref().and_then(|s| s.run_as_id),
        };
        let scrap = match input.scrap_account_id {
            Some(value) => value,
            None => current.as_ref().and_then(|s| s.scrap_account_id),
        };
        let settings: Settings = sqlx::query_as(
            "INSERT INTO quality_settings (company_id, run_as_id, scrap_account_id)
             VALUES ($1, $2, $3)
             ON CONFLICT (company_id) DO UPDATE SET run_as_id = EXCLUDED.run_as_id,
                scrap_account_id = EXCLUDED.scrap_account_id, updated_at = now()
             RETURNING company_id, run_as_id, scrap_account_id, updated_at",
        )
        .bind(input.company_id)
        .bind(run_as)
        .bind(scrap)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(settings)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
}

pub struct Show;

#[async_trait]
impl Command for Show {
    type Input = ShowInput;
    type Output = Option<Settings>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "quality.settings",
            "A company's quality settings, or null when none are set. Takes quality:manage or \
             inspection:record for the company.",
        )
        .resource("quality_settings")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ShowInput) -> Result<Option<Settings>> {
        if !ctx.actor.can(INSPECT, input.company_id) {
            ctx.require(MANAGE, input.company_id)?;
        }
        load(&mut *ctx.conn, input.company_id).await
    }
}
