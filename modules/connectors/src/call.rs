//! `connection.call`: one action of a connection, with an input.
//!
//! The command renders the request (path, query, headers, body) from the
//! input, checks its address against the egress policy, and keeps it as a
//! call; it sends nothing. After commit the call is sent (see
//! [`crate::deliver`]). So a preview of the command shows the exact
//! request, credentials redacted, and reaches no network; the audit log
//! holds the command; an idempotency key or the call's own `key` makes a
//! repeat return the first call. The answer comes as the events
//! `connectors.call_succeeded` or `connectors.call_failed`, and in
//! `connector_call.get`.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, Uuid, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use url::Url;

use crate::connection::{ActionRow, AuthSpec, Stored, visible};
use crate::deliver;
use crate::http;
use crate::template::{self, scalar_text};
use crate::{CALL, MANAGE, READ, State};

/// What stands in for a credential wherever a request is shown.
pub const REDACTED: &str = "[secret]";

/// A request as rendered, without credentials.
#[derive(Debug, Clone)]
pub struct Rendered {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
}

fn under(path: &str, base: &str) -> bool {
    base.is_empty() || path == base || path.starts_with(&format!("{base}/"))
}

/// Join the base URL and a filled path; the result must stay on the base's
/// scheme, host and port, under its path.
fn join(base: &str, path: &str) -> Result<Url> {
    let joined = format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let url = Url::parse(&joined)
        .map_err(|e| Error::validation(format!("the request's URL is not valid: {e}")))?;
    let base = Url::parse(base).map_err(Error::internal)?;
    if url.scheme() != base.scheme()
        || url.host() != base.host()
        || url.port_or_known_default() != base.port_or_known_default()
        || !under(url.path(), base.path().trim_end_matches('/'))
    {
        return Err(Error::validation(
            "the request's URL leaves the connection's base address",
        ));
    }
    Ok(url)
}

/// Render the action's request from `input`.
pub fn render(connection: &Stored, action: &ActionRow, input: &Value) -> Result<Rendered> {
    let path = template::fill(&action.path, input, true)?;
    let mut url = join(&connection.base_url, &path)?;
    let query = template::apply(&action.query(), "input", input, true)?;
    if let Some(params) = query.as_object().filter(|p| !p.is_empty()) {
        let mut pairs = url.query_pairs_mut();
        for (name, value) in params {
            let values = match value {
                Value::Array(items) => items.clone(),
                Value::Null => vec![],
                other => vec![other.clone()],
            };
            for value in values {
                let text = scalar_text(&value).ok_or_else(|| {
                    Error::validation(format!(
                        "the query parameter '{name}' must be a string, a number or true or false"
                    ))
                })?;
                pairs.append_pair(name, &text);
            }
        }
    }
    let mut headers = BTreeMap::new();
    for (name, value) in action.headers() {
        let value = template::fill(&value, input, false)?;
        template::check_header_value(&name, &value)?;
        headers.insert(name, value);
    }
    let body = match action.body() {
        Some(mapping) => Some(template::apply(&mapping, "input", input, false)?),
        None => None,
    };
    Ok(Rendered {
        method: action.method.clone(),
        url: url.to_string(),
        headers,
        body,
    })
}

/// A request as shown: credentials replaced by [`REDACTED`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RequestView {
    pub method: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Value>,
}

/// Show a request as it will be sent, with the sign-in's place marked and
/// its value hidden.
pub fn shown(
    auth: &AuthSpec,
    method: &str,
    url: &str,
    headers: &BTreeMap<String, String>,
    body: Option<&Value>,
    idempotency: Option<(&str, Uuid)>,
) -> RequestView {
    let mut url = url.to_owned();
    let mut headers = headers.clone();
    match auth {
        AuthSpec::None => {}
        AuthSpec::Basic { .. } => {
            headers.insert("Authorization".into(), format!("Basic {REDACTED}"));
        }
        AuthSpec::Bearer | AuthSpec::Oauth2ClientCredentials { .. } => {
            headers.insert("Authorization".into(), format!("Bearer {REDACTED}"));
        }
        AuthSpec::ApiKey {
            query: Some(name), ..
        } => {
            url.push(if url.contains('?') { '&' } else { '?' });
            url.push_str(&format!("{name}={REDACTED}"));
        }
        AuthSpec::ApiKey { header, .. } => {
            headers.insert(
                header.clone().unwrap_or_else(|| "X-Api-Key".into()),
                REDACTED.into(),
            );
        }
    }
    if let Some((name, id)) = idempotency {
        headers.insert(name.to_owned(), id.to_string());
    }
    if body.is_some() {
        headers.insert("Content-Type".into(), "application/json".into());
    }
    RequestView {
        method: method.to_owned(),
        url,
        headers,
        body: body.cloned(),
    }
}

/// A call as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct CallRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub connection_id: Uuid,
    pub action: String,
    pub key: Option<String>,
    pub input: Value,
    pub method: String,
    pub url: String,
    pub headers: Value,
    pub body: Option<Value>,
    pub timeout_seconds: i32,
    pub max_attempts: i32,
    pub retryable: bool,
    pub idempotency_header: Option<String>,
    pub response_mapping: Option<Value>,
    pub status: String,
    pub attempts: i32,
    pub next_attempt_at: DateTime<Utc>,
    pub claimed_until: Option<DateTime<Utc>>,
    pub sent_at: Option<DateTime<Utc>>,
    pub status_code: Option<i32>,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub error_kind: Option<String>,
    pub requested_by: Uuid,
    pub cause: Option<Value>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub inline: bool,
}

impl CallRow {
    pub fn headers(&self) -> BTreeMap<String, String> {
        serde_json::from_value(self.headers.clone()).unwrap_or_default()
    }

    pub fn view(&self, auth: &AuthSpec) -> CallView {
        CallView {
            id: self.id,
            company_id: self.company_id,
            connection_id: self.connection_id,
            action: self.action.clone(),
            key: self.key.clone(),
            status: self.status.clone(),
            attempts: self.attempts,
            next_attempt_at: matches!(self.status.as_str(), "queued" | "retrying")
                .then_some(self.next_attempt_at),
            request: shown(
                auth,
                &self.method,
                &self.url,
                &self.headers(),
                self.body.as_ref(),
                self.idempotency_header.as_deref().map(|h| (h, self.id)),
            ),
            retried: self.retryable,
            status_code: self.status_code,
            result: self.result.clone(),
            error: self.error.clone(),
            requested_by: self.requested_by,
            created_at: self.created_at,
            finished_at: self.finished_at,
            inline: self.inline,
        }
    }
}

/// A call, as its commands return it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct CallView {
    pub id: Uuid,
    pub company_id: Uuid,
    pub connection_id: Uuid,
    pub action: String,
    /// The caller's key, if one was given.
    pub key: Option<String>,
    /// `queued`, `sending`, `retrying`, `succeeded` or `failed`.
    pub status: String,
    pub attempts: i32,
    /// When it is sent next, while it waits.
    pub next_attempt_at: Option<DateTime<Utc>>,
    /// The request as it is sent, credentials shown as `[secret]`.
    pub request: RequestView,
    /// A failed attempt is tried again by itself.
    pub retried: bool,
    pub status_code: Option<i32>,
    /// The response as the action's mapping made it.
    pub result: Option<Value>,
    /// Why it failed, in plain words.
    pub error: Option<String>,
    pub requested_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// It was answered in the command that made it.
    pub inline: bool,
}

pub const CALL_COLUMNS: &str = "id, company_id, connection_id, action, key, input, method, url, \
    headers, body, timeout_seconds, max_attempts, retryable, idempotency_header, \
    response_mapping, status, attempts, next_attempt_at, claimed_until, sent_at, status_code, \
    result, error, error_kind, requested_by, cause, created_at, finished_at, inline";

// --------------------------------------------------------------- call

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallInput {
    /// The connection.
    id: Uuid,
    /// The action's name.
    action: String,
    /// What the action's templates and mappings read, as `input`.
    #[serde(default)]
    input: Map<String, Value>,
    /// The caller's key for this call: the same key on the same connection
    /// returns the first call instead of making another, so one event sent
    /// twice makes one request.
    key: Option<String>,
}

pub struct Call {
    pub state: Arc<State>,
}

#[async_trait]
impl Command for Call {
    type Input = CallInput;
    type Output = CallView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.call",
            "Call one action of a connection with an input. The request is rendered from the \
             input and checked against the egress policy now, and sent after commit: a \
             preview shows the exact request, credentials as [secret], and sends nothing. The \
             answer comes in connector_call.get and as the event connectors.call_succeeded or \
             connectors.call_failed. An action marked inline (a GET or HEAD read) is sent in \
             the command instead, within its timeout (at most 15 seconds), and the call \
             returns with its result; a preview of it still sends nothing, and when the \
             connection is off or at its rate limit it is queued as any other. The same key on \
             the same connection returns the first call. Takes connector:call for the connection's company, and the connection's \
             own permission if it names one.",
        )
        .permission(CALL)
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CallInput) -> Result<CallView> {
        let connection = visible(ctx, input.id, &[CALL, READ, MANAGE], false).await?;
        connection.require_call(ctx)?;
        ctx.touch("connection", connection.id);
        let auth = connection.auth()?;
        if let Some(key) = &input.key
            && (key.is_empty() || key.len() > 200)
        {
            return Err(Error::field("key", "must be 1 to 200 characters"));
        }
        let action: ActionRow =
            sqlx::query_as("SELECT * FROM connector_action WHERE connection_id = $1 AND name = $2")
                .bind(connection.id)
                .bind(&input.action)
                .fetch_optional(&mut *ctx.conn)
                .await?
                .ok_or_else(|| {
                    Error::field(
                        "action",
                        format!("the connection has no action '{}'", input.action),
                    )
                })?;
        let input_value = Value::Object(input.input);
        if let Some(key) = &input.key {
            let existing: Option<CallRow> = sqlx::query_as(&format!(
                "SELECT {CALL_COLUMNS} FROM connector_call WHERE connection_id = $1 AND key = $2"
            ))
            .bind(connection.id)
            .bind(key)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            if let Some(existing) = existing {
                // The first call is returned only to whom connector_call.get
                // would show it; to anyone else the key is taken, and
                // nothing of that call is told.
                if !may_see_call(ctx, &existing)
                    || existing.action != action.name
                    || existing.input != input_value
                {
                    return Err(Error::conflict(
                        "this key was already used on the connection for another call",
                    ));
                }
                ctx.no_change();
                ctx.touch("connector_call", existing.id);
                return Ok(existing.view(&auth));
            }
        }
        let rendered = render(&connection, &action, &input_value)?;
        // The address as written is checked now; where its name leads is
        // checked again when it is sent.
        let policy = self.state.http.policy(ctx.kernel).await?;
        http::check_url(&rendered.url, &policy)?;
        let id = new_id();
        let cause = erpcraft_kernel::command::cause_of(ctx.origin());
        let row: CallRow = sqlx::query_as(&format!(
            "INSERT INTO connector_call (id, company_id, connection_id, action, key, input,
                 method, url, headers, body, timeout_seconds, max_attempts, retryable,
                 idempotency_header, response_mapping, requested_by, cause)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
             RETURNING {CALL_COLUMNS}"
        ))
        .bind(id)
        .bind(connection.company_id)
        .bind(connection.id)
        .bind(&action.name)
        .bind(&input.key)
        .bind(&input_value)
        .bind(&rendered.method)
        .bind(&rendered.url)
        .bind(json!(rendered.headers))
        .bind(&rendered.body)
        .bind(action.timeout_seconds)
        .bind(if action.retried() {
            action.max_attempts
        } else {
            1
        })
        .bind(action.retried())
        .bind(&action.idempotency_header)
        .bind(&action.response)
        .bind(ctx.actor.user_id)
        .bind(cause)
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.touch("connector_call", id);
        // An inline read is answered now, last in the handler, and never in
        // a trial run (a preview, a blockers check, or a run a policy point
        // sent for approval, which is rolled back): those send nothing.
        if action.inline && !ctx.is_trial() {
            let row = deliver::inline(ctx, &self.state, row, &connection).await?;
            return Ok(row.view(&auth));
        }
        Ok(row.view(&auth))
    }
}

// --------------------------------------------------------------- read

/// Whether the actor may see a call: with connector:read or
/// connector:manage for its company, or connector:call when they made it.
fn may_see_call(ctx: &Ctx<'_>, row: &CallRow) -> bool {
    let mine =
        ctx.actor.parties().any(|p| p == row.requested_by) && ctx.actor.can(CALL, row.company_id);
    mine || ctx.actor.can(READ, row.company_id) || ctx.actor.can(MANAGE, row.company_id)
}

/// Load a call the actor may see: with connector:read or connector:manage
/// for its company, or connector:call when they made it. Else not found.
async fn visible_call(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<(CallRow, Stored)> {
    let row: Option<CallRow> = sqlx::query_as(&format!(
        "SELECT {CALL_COLUMNS} FROM connector_call WHERE id = $1{}",
        if lock { " FOR NO KEY UPDATE" } else { "" }
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    let Some(row) = row else {
        return Err(Error::not_found("call"));
    };
    if !may_see_call(ctx, &row) {
        return Err(Error::not_found("call"));
    }
    let connection = visible(ctx, row.connection_id, &[CALL, READ, MANAGE], false).await?;
    Ok((row, connection))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CallIdInput {
    /// The call.
    id: Uuid,
}

pub struct GetCall;

#[async_trait]
impl Command for GetCall {
    type Input = CallIdInput;
    type Output = CallView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "connector_call.get",
            "One call: its request (credentials as [secret]), its status, the result or why it \
             failed. Takes connector:read for its company, or connector:call for one's own.",
        )
        .resource("connector_call")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CallIdInput) -> Result<CallView> {
        let (row, connection) = visible_call(ctx, input.id, false).await?;
        Ok(row.view(&connection.auth()?))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListCallsInput {
    /// The connection.
    id: Uuid,
    /// Only calls of this status: queued, sending, retrying, succeeded or
    /// failed.
    status: Option<String>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Calls to skip, for paging.
    offset: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Calls {
    /// Newest first.
    pub rows: Vec<CallView>,
}

pub struct ListCalls;

#[async_trait]
impl Command for ListCalls {
    type Input = ListCallsInput;
    type Output = Calls;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "connector_call.list",
            "A connection's calls, newest first. Takes connector:read for its company.",
        )
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListCallsInput) -> Result<Calls> {
        let connection = visible(ctx, input.id, &[READ, MANAGE], false).await?;
        let auth = connection.auth()?;
        let rows: Vec<CallRow> = sqlx::query_as(&format!(
            "SELECT {CALL_COLUMNS} FROM connector_call
             WHERE connection_id = $1 AND ($2::text IS NULL OR status = $2)
             ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4"
        ))
        .bind(connection.id)
        .bind(&input.status)
        .bind(input.limit.unwrap_or(50).clamp(1, 500))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Calls {
            rows: rows.iter().map(|r| r.view(&auth)).collect(),
        })
    }
}

// -------------------------------------------------------------- retry

pub struct Retry;

#[async_trait]
impl Command for Retry {
    type Input = CallIdInput;
    type Output = CallView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connector_call.retry",
            "Send a failed call again, as it was rendered, once whatever stopped it is put \
             right. A call whose method is not safe to repeat is sent again only this way, by \
             a person who decides it should be. Takes connector:call for the connection, and \
             its own permission if it names one.",
        )
        .permission(CALL)
        .resource("connector_call")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CallIdInput) -> Result<CallView> {
        let (row, connection) = visible_call(ctx, input.id, true).await?;
        connection.require_call(ctx)?;
        ctx.touch("connector_call", row.id);
        if row.status != "failed" {
            return Err(Error::state(format!(
                "a call that is {} cannot be retried",
                row.status
            )));
        }
        let row: CallRow = sqlx::query_as(&format!(
            "UPDATE connector_call SET status = 'queued', attempts = 0, next_attempt_at = now(),
                 error = NULL, error_kind = NULL, status_code = NULL, result = NULL,
                 finished_at = NULL, claimed_until = NULL
             WHERE id = $1 RETURNING {CALL_COLUMNS}"
        ))
        .bind(row.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(row.view(&connection.auth()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_cannot_leave_the_base() {
        assert_eq!(
            join("https://api.example.com/v2/", "/orders/A1")
                .unwrap()
                .as_str(),
            "https://api.example.com/v2/orders/A1"
        );
        assert!(join("https://api.example.com/v2", "/../admin").is_err());
        // Leading slashes are one: the host stays the base's.
        let url = join("https://api.example.com/v2", "//other.example.com/x").unwrap();
        assert_eq!(url.host_str(), Some("api.example.com"));
        assert!(join("https://api.example.com/v2", "/../v2x/a").is_err());
        assert!(join("https://api.example.com", "/a").is_ok());
    }

    #[test]
    fn credentials_are_shown_redacted() {
        let headers = BTreeMap::new();
        let view = shown(
            &AuthSpec::ApiKey {
                header: None,
                query: Some("key".into()),
            },
            "GET",
            "https://api.example.com/x?a=1",
            &headers,
            None,
            None,
        );
        assert_eq!(view.url, "https://api.example.com/x?a=1&key=[secret]");
        let view = shown(
            &AuthSpec::Basic {
                username: "u".into(),
            },
            "POST",
            "https://api.example.com/x",
            &headers,
            Some(&json!({ "a": 1 })),
            None,
        );
        assert_eq!(view.headers["Authorization"], "Basic [secret]");
        assert_eq!(view.headers["Content-Type"], "application/json");
    }
}
