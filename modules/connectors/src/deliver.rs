//! Sending calls, and keeping each connection's health.
//!
//! A call is taken by one sender at a time: it is marked `sending`, with a
//! claim that runs out, and committed before the request goes out, so no
//! transaction stays open while another system answers.
//!
//! - **Rate.** A connection with a rate limit sends at most that many
//!   requests in any minute; a call beyond waits for the minute to pass.
//! - **Retries.** An attempt that fails for a reason that may pass (no
//!   answer, too many requests, a fault of the other system) is tried again
//!   after 5 seconds, then twice as long each time up to 15 minutes, or as
//!   the other system's `Retry-After` says, up to the action's attempts:
//!   only for a method that is safe to repeat (GET, HEAD, PUT, DELETE) or
//!   an action that sends an idempotency header. Any other call fails at
//!   once, and a person decides whether to send it again
//!   (`connector_call.retry`).
//! - **A server that stopped while sending.** When the claim runs out, a
//!   call that is safe to repeat is sent again; any other is failed, saying
//!   that whether it arrived is not known. Nothing is sent twice silently.
//! - **Credentials refused.** The call fails, the connection is failing at
//!   once, and the call is sent again when the credential is replaced.
//! - **Health.** A success clears the failures; a failure of the other
//!   system or of sign-in counts one more in a row; a request the other
//!   system refused as not valid says nothing about the connection. When a
//!   connection starts failing, `connectors.connection_failing` is
//!   published once; at the next success, `connectors.connection_recovered`.
//!
//! The events of a call are published with the audit entry of the
//! `connection.call` that made it, and carry on the cause of a wire that
//! ran it, so wires see them as they see that command's own event.

use std::time::Duration;

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Ctx, JsonSchema, Kernel, PgConnection, Result, Uuid, new_id, schemars, zone,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::call::{CALL_COLUMNS, CallRow};
use crate::connection::{COLUMNS, Stored, secret_context};
use crate::http::{self, Kind, Request};
use crate::template;
use crate::{MODULE, State};

/// The first wait before a retry; it doubles each time.
const FIRST_WAIT: i64 = 5;
/// The longest wait before a retry.
const LONGEST_WAIT: i64 = 15 * 60;
/// Calls one sweep takes at most.
const SWEEP: i64 = 200;
/// The longest an inline call waits for its answer, whatever its action's
/// timeout: the command's transaction stays open meanwhile.
pub const INLINE_TIMEOUT: i32 = 15;

/// The events a settled attempt publishes, in order.
type Events = Vec<(&'static str, Value)>;

/// What one sweep did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub succeeded: usize,
    pub failed: usize,
    pub retrying: usize,
    /// Left waiting: the rate limit, a connection turned off, the module
    /// turned off for the company.
    pub waiting: usize,
}

/// The payload of `connectors.call_succeeded` and `connectors.call_failed`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CallFinished {
    pub call_id: Uuid,
    pub company_id: Uuid,
    pub connection_id: Uuid,
    pub connection_code: String,
    pub action: String,
    /// The caller's key, if one was given.
    pub key: Option<String>,
    /// `succeeded` or `failed`.
    pub status: String,
    pub status_code: Option<i32>,
    /// The response as the action's mapping made it.
    pub result: Option<Value>,
    /// Why it failed, in plain words.
    pub error: Option<String>,
    pub attempts: i32,
}

/// The payload of `connectors.connection_failing` and
/// `connectors.connection_recovered`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HealthChanged {
    pub connection_id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub system: String,
    /// Who looks after the connection.
    pub owner_id: Option<Uuid>,
    /// The failure, in plain words; none when it recovered.
    pub error: Option<String>,
    pub consecutive_failures: i32,
    /// Since when it failed.
    pub failing_since: Option<DateTime<Utc>>,
}

/// How one attempt ended.
enum Ended {
    Answered(http::Response),
    Unreached(http::Unreached),
}

/// Send every call that is due.
pub async fn deliver_due(kernel: &Kernel, state: &State) -> Result<Swept> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM connector_call
         WHERE (status IN ('queued', 'retrying') AND next_attempt_at <= now())
            OR (status = 'sending' AND claimed_until < now())
         ORDER BY next_attempt_at, id LIMIT $1",
    )
    .bind(SWEEP)
    .fetch_all(kernel.pool())
    .await?;
    let mut swept = Swept::default();
    for id in ids {
        match deliver_one(kernel, state, id).await {
            Ok(Some(status)) => match status {
                "succeeded" => swept.succeeded += 1,
                "failed" => swept.failed += 1,
                "retrying" => swept.retrying += 1,
                _ => swept.waiting += 1,
            },
            Ok(None) => {}
            Err(error) => tracing::warn!(call = %id, %error, "a connector call could not be sent"),
        }
    }
    Ok(swept)
}

async fn postpone(conn: &mut PgConnection, id: Uuid, at: DateTime<Utc>) -> Result<()> {
    sqlx::query("UPDATE connector_call SET next_attempt_at = $2 WHERE id = $1")
        .bind(id)
        .bind(at)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Send one call if it is still due; how it ended (`waiting` when it was
/// left for later), or `None` when another sender has it.
async fn deliver_one(kernel: &Kernel, state: &State, id: Uuid) -> Result<Option<&'static str>> {
    let mut tx = kernel.pool().begin().await?;
    let call: Option<CallRow> = sqlx::query_as(&format!(
        "SELECT {CALL_COLUMNS} FROM connector_call
         WHERE id = $1
           AND ((status IN ('queued', 'retrying') AND next_attempt_at <= now())
                OR (status = 'sending' AND claimed_until < now()))
         FOR NO KEY UPDATE SKIP LOCKED"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(mut call) = call else {
        return Ok(None);
    };
    let connection: Stored = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM connector_connection c WHERE c.id = $1 FOR NO KEY UPDATE OF c"
    ))
    .bind(call.connection_id)
    .fetch_one(&mut *tx)
    .await?;
    let now = Utc::now();
    if call.status == "sending" && !call.retryable {
        let error = "the server stopped while sending it; whether the other system received it \
                     is not known. Check there, and retry it if it did not";
        let mut events = Events::new();
        finish_failed(
            &mut tx,
            &call,
            &connection,
            None,
            error,
            "unknown",
            &mut events,
        )
        .await?;
        publish_all(&mut tx, &call, events).await?;
        tx.commit().await?;
        return Ok(Some("failed"));
    }
    if !connection.active {
        postpone(&mut tx, call.id, now + chrono::Duration::minutes(1)).await?;
        tx.commit().await?;
        return Ok(Some("waiting"));
    }
    if zone::is_disabled(&mut tx, MODULE, call.company_id).await? {
        postpone(&mut tx, call.id, now + chrono::Duration::minutes(5)).await?;
        tx.commit().await?;
        return Ok(Some("waiting"));
    }
    if let Some(limit) = connection.rate_limit_per_minute {
        let (sent, oldest): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT count(*), min(sent_at) FROM connector_call
             WHERE connection_id = $1 AND sent_at > now() - interval '1 minute'",
        )
        .bind(connection.id)
        .fetch_one(&mut *tx)
        .await?;
        if sent >= i64::from(limit) {
            let at = oldest.unwrap_or(now) + chrono::Duration::minutes(1);
            postpone(&mut tx, call.id, at).await?;
            tx.commit().await?;
            return Ok(Some("waiting"));
        }
    }
    // The claim: this attempt's own claimed_until. Another sender may take
    // the call over once it has passed.
    let claim: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE connector_call SET status = 'sending', attempts = attempts + 1, sent_at = now(),
             claimed_until = now() + make_interval(secs => $2)
         WHERE id = $1
         RETURNING claimed_until",
    )
    .bind(call.id)
    .bind(f64::from(call.timeout_seconds) + 90.0)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    call.attempts += 1;

    let ended = attempt(kernel, state, &call, &connection).await;

    let mut tx = kernel.pool().begin().await?;
    // Settled only while the call is still sending under this claim: an
    // attempt that outlived its claim, while another sender took the call
    // over (and maybe finished it), leaves it and the connection's health
    // alone. The call is locked before the connection, as when claimed.
    let still_ours: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM connector_call
         WHERE id = $1 AND status = 'sending' AND claimed_until = $2 AND attempts = $3
         FOR NO KEY UPDATE",
    )
    .bind(call.id)
    .bind(claim)
    .bind(call.attempts)
    .fetch_optional(&mut *tx)
    .await?;
    if still_ours.is_none() {
        tracing::warn!(call = %call.id, "a connector call's attempt ended after its claim was taken over; its answer is not recorded");
        return Ok(None);
    }
    let connection: Stored = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM connector_connection c WHERE c.id = $1 FOR NO KEY UPDATE OF c"
    ))
    .bind(call.connection_id)
    .fetch_one(&mut *tx)
    .await?;
    let mut events = Events::new();
    let status = settle(&mut tx, &call, &connection, ended, &mut events).await?;
    publish_all(&mut tx, &call, events).await?;
    tx.commit().await?;
    Ok(Some(status))
}

/// Publish what an attempt settled, as the call's events.
async fn publish_all(conn: &mut PgConnection, call: &CallRow, events: Events) -> Result<()> {
    for (topic, payload) in events {
        publish(conn, call, topic, payload).await?;
    }
    Ok(())
}

/// Send a call of an inline action now, inside the `connection.call` that
/// made it, and settle it in the command's transaction: the command
/// returns the answer, and the events go out with the command's. Never
/// called for a preview. A connection turned off or at its rate limit
/// leaves the call queued, as any other. An attempt that fails for a
/// reason that may pass is retried later by the sweep, as any other.
///
/// The request goes through the same client as every call: the egress
/// policy is checked on the address as written and again on where its
/// name leads, and redirects are not followed.
pub(crate) async fn inline(
    ctx: &mut Ctx<'_>,
    state: &State,
    mut call: CallRow,
    connection: &Stored,
) -> Result<CallRow> {
    if !connection.active {
        return Ok(call);
    }
    if let Some(limit) = connection.rate_limit_per_minute {
        let sent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM connector_call
             WHERE connection_id = $1 AND sent_at > now() - interval '1 minute'",
        )
        .bind(connection.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if sent >= i64::from(limit) {
            return Ok(call);
        }
    }
    call.timeout_seconds = call.timeout_seconds.min(INLINE_TIMEOUT);
    sqlx::query(
        "UPDATE connector_call SET status = 'sending', attempts = attempts + 1, sent_at = now(),
             inline = true, timeout_seconds = $2,
             claimed_until = now() + make_interval(secs => $3)
         WHERE id = $1",
    )
    .bind(call.id)
    .bind(call.timeout_seconds)
    .bind(f64::from(call.timeout_seconds) + 90.0)
    .execute(&mut *ctx.conn)
    .await?;
    call.attempts += 1;
    let ended = attempt(ctx.kernel, state, &call, connection).await;
    let mut events = Events::new();
    settle(ctx.conn, &call, connection, ended, &mut events).await?;
    for (topic, payload) in events {
        ctx.publish(topic, payload).await?;
    }
    Ok(sqlx::query_as(&format!(
        "SELECT {CALL_COLUMNS} FROM connector_call WHERE id = $1"
    ))
    .bind(call.id)
    .fetch_one(&mut *ctx.conn)
    .await?)
}

/// What a test double answers for a call: its action's example, or 200
/// with no body when it has none. Nothing is sent.
async fn double(kernel: &Kernel, call: &CallRow) -> Ended {
    let example: Option<Option<Value>> = match sqlx::query_scalar(
        "SELECT example FROM connector_action WHERE connection_id = $1 AND name = $2",
    )
    .bind(call.connection_id)
    .bind(&call.action)
    .fetch_optional(kernel.pool())
    .await
    {
        Ok(example) => example,
        Err(error) => {
            return Ended::Unreached(http::Unreached {
                reason: error.to_string(),
                credentials: false,
                request: false,
            });
        }
    };
    let Some(example) = example else {
        return Ended::Answered(http::Response {
            status: 404,
            headers: Default::default(),
            body: json!("the test double has no such action"),
            retry_after: None,
        });
    };
    let example = example.unwrap_or_else(|| json!({}));
    let headers = example["headers"]
        .as_object()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value))
        .collect();
    Ended::Answered(http::Response {
        status: example["status"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(200),
        headers,
        body: example.get("body").cloned().unwrap_or(Value::Null),
        retry_after: None,
    })
}

/// One attempt: open the credential, sign in, send.
async fn attempt(kernel: &Kernel, state: &State, call: &CallRow, connection: &Stored) -> Ended {
    if connection.test_double {
        return double(kernel, call).await;
    }
    let unreached = |reason: String, credentials: bool| {
        Ended::Unreached(http::Unreached {
            reason,
            credentials,
            request: false,
        })
    };
    let auth = match connection.auth() {
        Ok(auth) => auth.to_auth(),
        Err(error) => return unreached(error.to_string(), false),
    };
    let sealed: Option<String> =
        match sqlx::query_scalar("SELECT sealed FROM connector_secret WHERE connection_id = $1")
            .bind(connection.id)
            .fetch_optional(kernel.pool())
            .await
        {
            Ok(sealed) => sealed,
            Err(error) => return unreached(error.to_string(), false),
        };
    let secret = match (&sealed, auth.needs_secret()) {
        (Some(sealed), true) => match kernel
            .secrets()
            .open(
                &secret_context(connection.company_id, connection.id),
                sealed,
            )
            .await
        {
            Ok(secret) => Some((secret, sealed.as_str())),
            Err(error) => {
                tracing::error!(connection = %connection.id, %error, "a connection's credential could not be opened");
                return unreached(
                    "the stored credential could not be opened; set it again".into(),
                    true,
                );
            }
        },
        _ => None,
    };
    let mut headers: Vec<(String, String)> = call.headers().into_iter().collect();
    if let Some(name) = &call.idempotency_header {
        headers.push((name.clone(), call.id.to_string()));
    }
    let request = Request {
        method: call.method.clone(),
        url: call.url.clone(),
        headers,
        body: call.body.clone(),
        timeout: Duration::from_secs(call.timeout_seconds.max(1) as u64),
    };
    match state
        .http
        .send(
            kernel,
            connection.id,
            &auth,
            secret.as_ref().map(|(s, stored)| (s, *stored)),
            &request,
        )
        .await
    {
        Ok(response) => Ended::Answered(response),
        Err(unreached) => Ended::Unreached(unreached),
    }
}

/// What the attempt means for the call and the connection.
async fn settle(
    conn: &mut PgConnection,
    call: &CallRow,
    connection: &Stored,
    ended: Ended,
    events: &mut Events,
) -> Result<&'static str> {
    let (status_code, said, kind, retry_after) = match ended {
        Ended::Answered(response) if (200..300).contains(&response.status) => {
            let status_code = i32::from(response.status);
            let view = json!({
                "status": response.status,
                "body": response.body,
                "headers": response.headers,
            });
            let mapping: Option<erpcraft_kernel::wire::Mapping> = call
                .response_mapping
                .clone()
                .and_then(|m| serde_json::from_value(m).ok());
            let result = match mapping {
                Some(mapping) => template::apply(&mapping, "response", &view, false),
                None => Ok(view["body"].clone()),
            };
            healthy(conn, connection, events).await?;
            return match result {
                Ok(result) => {
                    finish_succeeded(conn, call, connection, status_code, result, events).await?;
                    Ok("succeeded")
                }
                Err(error) => {
                    let error = format!(
                        "the other system answered with success, but its answer could not be \
                         read as the action expects: {error}"
                    );
                    finish_failed(
                        conn,
                        call,
                        connection,
                        Some(status_code),
                        &error,
                        "response",
                        events,
                    )
                    .await?;
                    Ok("failed")
                }
            };
        }
        Ended::Answered(response) => {
            let (said, kind) = http::plain_status(response.status, &response.body);
            (
                Some(i32::from(response.status)),
                said,
                kind,
                response.retry_after,
            )
        }
        Ended::Unreached(unreached) => (
            None,
            unreached.reason,
            if unreached.request {
                // Not sent: the same request fails the same way again, and
                // it tells nothing about the other system.
                Kind::Request
            } else if unreached.credentials {
                Kind::Credentials
            } else {
                Kind::Passing
            },
            None,
        ),
    };
    if kind != Kind::Request {
        unhealthy(conn, connection, &said, kind, events).await?;
    }
    if kind == Kind::Passing && call.retryable && call.attempts < call.max_attempts {
        let doubled = FIRST_WAIT.saturating_mul(1_i64 << (call.attempts - 1).clamp(0, 20));
        let wait = retry_after
            .map(|s| (s as i64).clamp(1, 3600))
            .unwrap_or(doubled.min(LONGEST_WAIT));
        sqlx::query(
            "UPDATE connector_call SET status = 'retrying', claimed_until = NULL,
                 next_attempt_at = now() + make_interval(secs => $2), status_code = $3,
                 error = $4
             WHERE id = $1",
        )
        .bind(call.id)
        .bind(wait as f64)
        .bind(status_code)
        .bind(&said)
        .execute(&mut *conn)
        .await?;
        return Ok("retrying");
    }
    let error_kind = match kind {
        Kind::Credentials => "credentials",
        Kind::Passing => "unreached",
        Kind::Request => "refused",
    };
    finish_failed(
        conn,
        call,
        connection,
        status_code,
        &said,
        error_kind,
        events,
    )
    .await?;
    Ok("failed")
}

async fn finish_succeeded(
    conn: &mut PgConnection,
    call: &CallRow,
    connection: &Stored,
    status_code: i32,
    result: Value,
    events: &mut Events,
) -> Result<()> {
    sqlx::query(
        "UPDATE connector_call SET status = 'succeeded', claimed_until = NULL,
             status_code = $2, result = $3, error = NULL, error_kind = NULL,
             finished_at = now()
         WHERE id = $1",
    )
    .bind(call.id)
    .bind(status_code)
    .bind(&result)
    .execute(&mut *conn)
    .await?;
    let payload = CallFinished {
        call_id: call.id,
        company_id: call.company_id,
        connection_id: call.connection_id,
        connection_code: connection.code.clone(),
        action: call.action.clone(),
        key: call.key.clone(),
        status: "succeeded".into(),
        status_code: Some(status_code),
        result: Some(result),
        error: None,
        attempts: call.attempts,
    };
    events.push(("connectors.call_succeeded", json_of(&payload)));
    Ok(())
}

async fn finish_failed(
    conn: &mut PgConnection,
    call: &CallRow,
    connection: &Stored,
    status_code: Option<i32>,
    error: &str,
    error_kind: &str,
    events: &mut Events,
) -> Result<()> {
    sqlx::query(
        "UPDATE connector_call SET status = 'failed', claimed_until = NULL,
             status_code = $2, error = $3, error_kind = $4, finished_at = now()
         WHERE id = $1",
    )
    .bind(call.id)
    .bind(status_code)
    .bind(error)
    .bind(error_kind)
    .execute(&mut *conn)
    .await?;
    let payload = CallFinished {
        call_id: call.id,
        company_id: call.company_id,
        connection_id: call.connection_id,
        connection_code: connection.code.clone(),
        action: call.action.clone(),
        key: call.key.clone(),
        status: "failed".into(),
        status_code,
        result: None,
        error: Some(error.to_owned()),
        attempts: call.attempts,
    };
    events.push(("connectors.call_failed", json_of(&payload)));
    Ok(())
}

/// The connection answered: its failures are cleared, and if it was
/// failing it recovered.
async fn healthy(conn: &mut PgConnection, connection: &Stored, events: &mut Events) -> Result<()> {
    sqlx::query(
        "UPDATE connector_connection SET last_success_at = now(), consecutive_failures = 0,
             failing_since = NULL
         WHERE id = $1",
    )
    .bind(connection.id)
    .execute(&mut *conn)
    .await?;
    if connection.failing_since.is_some() {
        let payload = HealthChanged {
            connection_id: connection.id,
            company_id: connection.company_id,
            code: connection.code.clone(),
            system: connection.system.clone(),
            owner_id: connection.owner_id,
            error: None,
            consecutive_failures: 0,
            failing_since: connection.failing_since,
        };
        events.push(("connectors.connection_recovered", json_of(&payload)));
    }
    Ok(())
}

/// The connection failed once more; past its threshold, or at once for
/// refused credentials, it is failing.
async fn unhealthy(
    conn: &mut PgConnection,
    connection: &Stored,
    said: &str,
    kind: Kind,
    events: &mut Events,
) -> Result<()> {
    let failures = connection.consecutive_failures + 1;
    let starts = connection.failing_since.is_none()
        && (kind == Kind::Credentials || failures >= connection.failure_threshold);
    let failing_since: Option<DateTime<Utc>> = sqlx::query_scalar(
        "UPDATE connector_connection SET last_failure_at = now(), last_error = $2,
             consecutive_failures = $3,
             failing_since = CASE WHEN $4 THEN now() ELSE failing_since END
         WHERE id = $1 RETURNING failing_since",
    )
    .bind(connection.id)
    .bind(said)
    .bind(failures)
    .bind(starts)
    .fetch_one(&mut *conn)
    .await?;
    if starts {
        let payload = HealthChanged {
            connection_id: connection.id,
            company_id: connection.company_id,
            code: connection.code.clone(),
            system: connection.system.clone(),
            owner_id: connection.owner_id,
            error: Some(said.to_owned()),
            consecutive_failures: failures,
            failing_since,
        };
        events.push(("connectors.connection_failing", json_of(&payload)));
    }
    Ok(())
}

fn json_of(value: &impl Serialize) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

/// Publish an event of the module for a call: in the shape of
/// `Ctx::publish`, as the person who made the call, with the audit entry
/// of the command that made it and the cause it carried.
async fn publish(
    conn: &mut PgConnection,
    call: &CallRow,
    topic: &str,
    payload: Value,
) -> Result<()> {
    let audit: Option<Uuid> = sqlx::query_scalar(
        "SELECT s.audit_id FROM audit_subject s JOIN audit_log a ON a.id = s.audit_id
         WHERE s.resource = 'connector_call' AND s.record_id = $1 AND a.outcome = 'ok'
         ORDER BY s.audit_id LIMIT 1",
    )
    .bind(call.id)
    .fetch_optional(&mut *conn)
    .await?;
    let mut event = json!({ "event": topic, "user_id": call.requested_by, "payload": payload });
    if let Some(cause) = &call.cause {
        event["cause"] = cause.clone();
    }
    sqlx::query("INSERT INTO outbox_event (id, topic, payload, audit_id) VALUES ($1, $2, $3, $4)")
        .bind(new_id())
        .bind(topic)
        .bind(event)
        .bind(audit)
        .execute(&mut *conn)
        .await?;
    Ok(())
}
