//! What the shipment and load commands share: their inputs, the carrier
//! accounts, the settings, the documents a shipment is linked to, and
//! running another module's command by name.

use erpcraft_kernel::command::{Options, Origin, execute};
use erpcraft_kernel::{
    Actor, Ctx, Decimal, Error, JsonSchema, Kernel, PgConnection, Result, Uuid, schemars,
};
use serde::Deserialize;
use serde_json::Value;

/// The kind of link from a source document to its shipment.
pub(crate) const LINK_KIND: &str = "shipment";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdInput {
    /// The document's id.
    pub id: Uuid,
}

/// A carrier account as the commands read it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Account {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub carrier_code: Option<String>,
    pub mode: String,
    pub account_number: Option<String>,
    pub connection_id: Option<Uuid>,
    pub rate_action: Option<String>,
    pub label_action: Option<String>,
    pub pickup_action: Option<String>,
    pub tender_action: Option<String>,
    pub track_action: Option<String>,
    pub default_service: Option<String>,
    pub active: bool,
}

impl Account {
    /// The connection and the action's name, when the account has both.
    pub fn action(&self, which: &str) -> Option<(Uuid, String)> {
        let action = match which {
            "rate" => &self.rate_action,
            "label" => &self.label_action,
            "pickup" => &self.pickup_action,
            "tender" => &self.tender_action,
            "track" => &self.track_action,
            _ => &None,
        };
        Some((
            self.connection_id?,
            action.clone().filter(|a| !a.is_empty())?,
        ))
    }
}

pub(crate) async fn account(conn: &mut PgConnection, id: Uuid) -> Result<Option<Account>> {
    Ok(sqlx::query_as(
        "SELECT id, company_id, code, carrier_code, mode, account_number, connection_id,
                rate_action, label_action, pickup_action, tender_action, track_action,
                default_service, active
         FROM shipping_carrier_account WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The carrier account `id` of `company`, active; else a field error.
pub(crate) async fn account_of(
    conn: &mut PgConnection,
    company: Uuid,
    id: Uuid,
    field: &str,
) -> Result<Account> {
    match account(conn, id).await? {
        Some(a) if a.company_id == company && a.active => Ok(a),
        Some(a) if a.company_id == company => Err(Error::field(
            field,
            format!("the carrier account {} is not active", a.code),
        )),
        _ => Err(Error::field(
            field,
            "is not a carrier account of this company",
        )),
    }
}

/// A company's shipping settings; the defaults when it has none.
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub(crate) struct Settings {
    pub post_on_ship: bool,
    pub receiving_role_id: Option<Uuid>,
    pub label_printer_id: Option<Uuid>,
    pub late_tolerance_days: i32,
}

pub(crate) async fn settings(conn: &mut PgConnection, company: Uuid) -> Result<Settings> {
    Ok(sqlx::query_as(
        "SELECT post_on_ship, receiving_role_id, label_printer_id, late_tolerance_days
         FROM shipping_settings WHERE company_id = $1",
    )
    .bind(company)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or_default())
}

/// A document a shipment is linked to.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize, JsonSchema)]
pub struct Linked {
    pub id: Uuid,
    pub doc_type: String,
    pub number: Option<String>,
    pub status: String,
}

/// The documents linked to shipment `id` as its sources.
pub(crate) async fn linked(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Linked>> {
    Ok(sqlx::query_as(
        "SELECT d.id, d.doc_type, d.number, d.status FROM document_link l
         JOIN document d ON d.id = l.from_id
         WHERE l.to_id = $1 AND l.kind = $2 ORDER BY d.created_at, d.id",
    )
    .bind(id)
    .bind(LINK_KIND)
    .fetch_all(&mut *conn)
    .await?)
}

/// A decimal of a JSON value: text or a number.
pub(crate) fn dec(value: &Value) -> Option<Decimal> {
    erpcraft_kernel::document::body::decimal(value)
}

/// Run a command of another module, by name, as `actor`, from a
/// subscriber: in its own transaction.
pub(crate) async fn run_as(
    kernel: &Kernel,
    actor: &Actor,
    command: &str,
    input: Value,
    key: Option<String>,
) -> Result<Value> {
    execute(
        kernel,
        actor,
        command,
        input,
        Options {
            idempotency_key: key,
            origin: Origin::Subscriber,
            ..Options::default()
        },
    )
    .await
}

/// Run a command as the caller of the command in progress, in its own
/// transaction: a read of another module, or a call to a connection.
pub(crate) async fn ask(ctx: &Ctx<'_>, command: &str, input: Value) -> Result<Value> {
    execute(
        ctx.kernel,
        ctx.actor,
        command,
        input,
        Options {
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
}

/// Whether an error is worth trying again later (the database, the
/// server), rather than a refusal that will not change by itself.
pub(crate) fn transient(error: &Error) -> bool {
    matches!(error, Error::Internal(_)) || error.is_retry()
}

/// Whether the module that keeps a command is on for a company: a command
/// of a module turned off is not run.
pub(crate) async fn usable(ctx_kernel: &Kernel, command: &str, company: Uuid) -> bool {
    let registry = ctx_kernel.registry();
    let Ok(entry) = registry.command(command) else {
        return false;
    };
    let module = entry.meta.module.clone();
    let Ok(mut conn) = ctx_kernel.pool().acquire().await else {
        return false;
    };
    !erpcraft_kernel::zone::is_off(registry, &mut conn, &module, company)
        .await
        .unwrap_or(true)
}
