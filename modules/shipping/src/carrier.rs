//! Talking to carriers. Shipping never speaks a carrier's protocol: a
//! carrier account names a connection of the connectors module and the
//! names of its actions (rate, label, pickup, tender, track), and each
//! call is `connection.call` with the request below as its input. The
//! connection's action maps it to the carrier's API, and maps the answer
//! back to the shapes below, as data. A read the connection answers inline
//! (rates, tracking) is used in the command; anything else (a label, a
//! tender, a pickup) is sent after commit and answered by the event
//! `connectors.call_succeeded`, keyed `shipping:<what>:<id>:<random>`.
//! Every call is kept before it is made ([`expect`]); an answer is used
//! only when it is for a call kept, on its connection and in its company.
//!
//! Answers, as the action's response mapping makes them:
//! - rate: `{rates: [{service, amount, currency, transit_days,
//!   delivery_date}]}`;
//! - label: `{tracking_number, amount, currency, label, label_base64,
//!   label_format, packages: [{package_no, tracking_number, label,
//!   label_base64, label_format}]}`; a label is ZPL text (`label`) or the
//!   bytes of a PDF or an image (`label_base64`);
//! - pickup: `{confirmation}`;
//! - tender: `{status: accepted | rejected, reference, rate, reason}`, or
//!   nothing until the carrier answers through `load.respond`;
//! - track: `{expected_date, events: [{status, code, description,
//!   location, occurred_at, expected_date, external_id}]}`.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{Ctx, Error, PgConnection, PgPool, Result, Uuid, new_id};
use serde_json::{Value, json};

use crate::common::{Account, ask, linked};
use crate::shipment::{self, SHIPMENT};

/// What a call gave.
pub(crate) enum Answer {
    /// The connection answered in the command.
    Now(Value),
    /// The call is queued; its answer comes as an event.
    Later,
    /// A preview: nothing was sent.
    Preview,
}

/// A call shipping is about to make, kept before it is made so that its
/// answer can be told from one that merely claims to be for shipping.
pub(crate) struct Expect {
    pub what: &'static str,
    /// The shipment, or for a tender the tender.
    pub record: Uuid,
    pub company: Uuid,
    pub connection: Uuid,
    pub account: Option<Uuid>,
    /// The booking a label or a pickup is asked for.
    pub booked_at: Option<DateTime<Utc>>,
}

/// A call shipping made, as kept.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct Expected {
    pub what: String,
    pub record_id: Uuid,
    pub carrier_account_id: Option<Uuid>,
    pub booked_at: Option<DateTime<Utc>>,
}

/// Keep a call about to be made, in its own transaction (its answer may
/// come before the command that makes it commits), and give its key:
/// `shipping:<what>:<record>:<random>`, which nobody can guess and the
/// connectors module keeps once per connection.
pub(crate) async fn expect(pool: &PgPool, e: Expect) -> Result<String> {
    let key = format!("shipping:{}:{}:{}", e.what, e.record, new_id().simple());
    sqlx::query(
        "INSERT INTO shipping_carrier_call (key, company_id, connection_id, what, record_id,
             carrier_account_id, booked_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(&key)
    .bind(e.company)
    .bind(e.connection)
    .bind(e.what)
    .bind(e.record)
    .bind(e.account)
    .bind(e.booked_at)
    .execute(pool)
    .await?;
    Ok(key)
}

/// Note the connectors module's id of a call made with `key`.
pub(crate) async fn called(pool: &PgPool, key: &str, call: &Value) -> Result<()> {
    if let Some(id) = call["id"].as_str().and_then(|s| s.parse::<Uuid>().ok()) {
        sqlx::query(
            "UPDATE shipping_carrier_call SET call_id = $2 WHERE key = $1 AND call_id IS NULL",
        )
        .bind(key)
        .bind(id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// The call an answer (the payload of `connectors.call_succeeded` or
/// `call_failed`) is for: one shipping made with its key, on the same
/// connection, in the same company, and the same call. Anything else is
/// not shipping's and is ignored.
pub(crate) async fn expected(pool: &PgPool, body: &Value) -> Result<Option<Expected>> {
    let uuid = |v: &Value| v.as_str().and_then(|s| s.parse::<Uuid>().ok());
    let (Some(key), Some(call), Some(connection), Some(company)) = (
        body["key"].as_str().filter(|k| k.starts_with("shipping:")),
        uuid(&body["call_id"]),
        uuid(&body["connection_id"]),
        uuid(&body["company_id"]),
    ) else {
        return Ok(None);
    };
    Ok(sqlx::query_as(
        "UPDATE shipping_carrier_call SET call_id = $2
         WHERE key = $1 AND (call_id IS NULL OR call_id = $2)
           AND connection_id = $3 AND company_id = $4
         RETURNING what, record_id, carrier_account_id, booked_at",
    )
    .bind(key)
    .bind(call)
    .bind(connection)
    .bind(company)
    .fetch_optional(pool)
    .await?)
}

/// Call the account's action `which` about `record` with `input`, as the
/// caller. Nothing is sent from a run that will not stay (a preview, a
/// trial, a run a policy point holds for approval).
pub(crate) async fn call(
    ctx: &Ctx<'_>,
    account: &Account,
    which: &'static str,
    record: Uuid,
    input: Value,
) -> Result<Answer> {
    let (connection, action) = account.action(which).ok_or_else(|| {
        Error::validation(format!(
            "the carrier account {} has no {which} action on a connection",
            account.code
        ))
    })?;
    if ctx.is_trial() {
        return Ok(Answer::Preview);
    }
    let key = expect(
        ctx.kernel.pool(),
        Expect {
            what: which,
            record,
            company: account.company_id,
            connection,
            account: Some(account.id),
            booked_at: None,
        },
    )
    .await?;
    let call = ask(
        ctx,
        "connection.call",
        json!({ "id": connection, "action": action, "input": input, "key": key }),
    )
    .await?;
    called(ctx.kernel.pool(), &key, &call).await?;
    match call["status"].as_str() {
        Some("succeeded") => Ok(Answer::Now(call["result"].clone())),
        Some("failed") => Err(Error::validation(format!(
            "the carrier {} answered: {}",
            account.code,
            call["error"].as_str().unwrap_or("the call failed")
        ))),
        _ => Ok(Answer::Later),
    }
}

/// The request about a shipment a carrier is sent: the shipment, its
/// packages and the documents it is for.
pub(crate) async fn shipment_request(
    conn: &mut PgConnection,
    id: Uuid,
    account: &Account,
) -> Result<Value> {
    let (number, doc_date): (Option<String>, chrono::NaiveDate) =
        sqlx::query_as("SELECT number, doc_date FROM document WHERE id = $1 AND doc_type = $2")
            .bind(id)
            .bind(SHIPMENT)
            .fetch_one(&mut *conn)
            .await?;
    let h = shipment::header(conn, id).await?;
    let packages = shipment::packages(conn, id).await?;
    let documents = linked(conn, id).await?;
    Ok(json!({
        "shipment": {
            "id": id,
            "number": number,
            "date": doc_date,
            "direction": h.direction,
            "service": h.service.or(account.default_service.clone()),
            "reference": h.reference,
            "party_id": h.party_id,
            "ship_to": h.ship_to,
            "ship_from": h.ship_from,
            "expected_date": h.expected_date,
            "tracking_number": h.tracking_number,
        },
        "account_number": account.account_number,
        "carrier_code": account.carrier_code,
        "packages": packages.iter().map(|p| json!({
            "package_no": p.package_no,
            "weight": p.weight,
            "weight_uom": p.weight_uom,
            "length": p.length,
            "width": p.width,
            "height": p.height,
            "dim_uom": p.dim_uom,
            "hu_id": p.hu_id,
        })).collect::<Vec<_>>(),
        "documents": documents.iter().map(|d| json!({
            "doc_type": d.doc_type, "number": d.number,
        })).collect::<Vec<_>>(),
    }))
}
