//! Events another system sends in: a URL per connection.
//!
//! A connection set up with `connection.set_inbound` takes requests at
//! `/ext/connectors/<connection id>`. The route is one of the module's
//! routes (`erpcraft_kernel::route`), so the API mounts it, limits each
//! address to so many requests a minute, and bounds the body. It is
//! declared public, not as a kernel signature route, because the check
//! belongs to the connection, not to a binding of the route: each
//! connection has its own secret, sealed by the kernel's secret store, and
//! its own way of checking (the kernel's HMAC verifier, of the body or of
//! the time, method, path and body; or a token in a header). And a
//! request that does not verify is kept, so whoever looks after the
//! connection sees what was refused and why.
//!
//! - **Kept as it came.** Every request is a `connector_event`: its
//!   headers (without the signature or token), its query, its body as
//!   text, where it came from, whether it verified, and what it ran.
//! - **Replays.** A timestamped signature is refused outside its tolerance
//!   and a second time within it (its digest is kept, as the kernel keeps
//!   a binding's). The event's own id, read where the connection says
//!   (`body.id`, `headers.x-event-id`), runs its command once: a second
//!   delivery is kept as a duplicate and answered with the first one's
//!   status. A delivery of an event whose command failed runs it again.
//! - **One command.** The event is mapped onto one command's input, as a
//!   wire's mapping is written (`event.body...`, `event.headers...`), and
//!   run through the executor as the connection's service principal,
//!   capped by the scopes of whoever set it up (who must still manage the
//!   connection), through that principal's client policy, with the origin
//!   `ext:connectors` and an idempotency key of the event's id.

use std::time::Duration;

use chrono::{DateTime, Utc};
use erpcraft_kernel::command::{Options, Origin, execute_with};
use erpcraft_kernel::route::{
    self, HmacSha256, RouteCall, RouteHandler, RouteResponse, RouteSpec, Verifier,
};
use erpcraft_kernel::secret::{Secret, SecretContext};
use erpcraft_kernel::wire::{self, Mapping};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Kernel, Result, Uuid, async_trait, new_id,
    scheduler, schemars, zone,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::connection::{Stored, visible};
use crate::{CALL, MANAGE, MODULE, READ};

/// The route's name among the module's.
pub const ROUTE: &str = "inbound";
/// Requests one address may send to the inbound route in a minute.
pub const PER_MINUTE: u32 = 600;
/// The largest body an inbound request may have.
pub const MAX_BODY: usize = 1024 * 1024;
/// How long a run left `running` is waited for before a delivery takes it
/// up again.
const STALE_RUN_MINUTES: i32 = 10;

/// Where a connection's inbound secret is sealed.
pub fn secret_context(company: Uuid, connection: Uuid) -> SecretContext {
    SecretContext::new(
        Some(company),
        "connector_inbound",
        "secret_sealed",
        connection,
    )
}

/// How a request is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verify {
    /// The HMAC-SHA256 of the body under the secret, in hex, in a header.
    /// It covers the body only: the same request verifies again, so give
    /// the event's id (`event_id_from`).
    HmacSha256,
    /// The HMAC-SHA256 of `{time}.{METHOD}.{path and query from /ext
    /// on}.{body}`, with the time in seconds since 1970 in its own header:
    /// refused outside the tolerance, and a second time within it.
    HmacSha256Timestamped,
    /// The secret itself in a header, as a token. For senders that cannot
    /// sign; send it over https only.
    Token,
}

impl Verify {
    fn as_str(self) -> &'static str {
        match self {
            Verify::HmacSha256 => "hmac_sha256",
            Verify::HmacSha256Timestamped => "hmac_sha256_timestamped",
            Verify::Token => "token",
        }
    }

    fn parse(text: &str) -> Option<Verify> {
        Some(match text {
            "hmac_sha256" => Verify::HmacSha256,
            "hmac_sha256_timestamped" => Verify::HmacSha256Timestamped,
            "token" => Verify::Token,
            _ => return None,
        })
    }
}

/// A connection's inbound setup, as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct InboundRow {
    pub connection_id: Uuid,
    pub verify: String,
    pub signature_header: String,
    pub signature_prefix: String,
    pub timestamp_header: Option<String>,
    pub tolerance_seconds: i32,
    pub secret_sealed: String,
    pub event_id_from: Option<String>,
    pub command: String,
    pub input: Value,
    pub mapping: Value,
    pub run_as: Uuid,
    pub scopes: Option<Value>,
    pub active: bool,
    pub created_by: Uuid,
    pub updated_at: DateTime<Utc>,
}

/// A connection's inbound setup, as its commands return it: never the
/// secret.
#[derive(Debug, Serialize, JsonSchema)]
pub struct InboundView {
    pub connection_id: Uuid,
    /// Where the other system sends its events, below the server's
    /// address.
    pub path: String,
    pub verify: Verify,
    pub signature_header: String,
    pub signature_prefix: String,
    pub timestamp_header: Option<String>,
    pub tolerance_seconds: i32,
    pub event_id_from: Option<String>,
    pub command: String,
    pub input: Map<String, Value>,
    pub mapping: Mapping,
    pub run_as: Uuid,
    pub active: bool,
    pub created_by: Uuid,
    pub updated_at: DateTime<Utc>,
}

impl InboundRow {
    pub fn verify(&self) -> Result<Verify> {
        Verify::parse(&self.verify).ok_or_else(|| Error::internal("unknown inbound check"))
    }

    pub fn mapping(&self) -> Mapping {
        serde_json::from_value(self.mapping.clone()).unwrap_or_default()
    }

    pub fn input(&self) -> Map<String, Value> {
        self.input.as_object().cloned().unwrap_or_default()
    }

    pub fn view(&self) -> Result<InboundView> {
        Ok(InboundView {
            connection_id: self.connection_id,
            path: format!("/ext/{MODULE}/{}", self.connection_id),
            verify: self.verify()?,
            signature_header: self.signature_header.clone(),
            signature_prefix: self.signature_prefix.clone(),
            timestamp_header: self.timestamp_header.clone(),
            tolerance_seconds: self.tolerance_seconds,
            event_id_from: self.event_id_from.clone(),
            command: self.command.clone(),
            input: self.input(),
            mapping: self.mapping(),
            run_as: self.run_as,
            active: self.active,
            created_by: self.created_by,
            updated_at: self.updated_at,
        })
    }

    /// The kernel's verifier for an HMAC check.
    fn hmac(&self) -> HmacSha256 {
        let verifier = HmacSha256::new(&self.signature_header).prefixed(&self.signature_prefix);
        match &self.timestamp_header {
            Some(header) => verifier.timestamped(
                header,
                Duration::from_secs(self.tolerance_seconds.max(1) as u64),
            ),
            None => verifier,
        }
    }
}

// ------------------------------------------------------------ set_inbound

/// A header name as an HTTP client sends it.
fn check_header(field: &str, name: &str) -> Result<String> {
    let valid = !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if valid {
        Ok(name.to_ascii_lowercase())
    } else {
        Err(Error::field(
            field,
            format!("'{name}' is not a header name"),
        ))
    }
}

/// Where an event's id may be read: `body.<path>`, `headers.<name>` or
/// `query.<name>`. Only what the check covers may name the event: an id in
/// an unsigned header or query could be changed on a captured request so it
/// runs again. The body is signed by hmac_sha256; hmac_sha256_timestamped
/// signs the path and query too, and takes a signature once, so a header is
/// safe there as well. A token signs nothing; the body is still where a
/// sender's own id belongs.
fn check_event_id_from(path: &str, verify: Verify) -> Result<()> {
    let well_formed = path
        .split('.')
        .all(|s| !s.is_empty() && !s.contains(char::is_whitespace));
    let rooted = ["body.", "headers.", "query."]
        .iter()
        .any(|root| path.starts_with(root));
    if well_formed && rooted && path.len() <= 200 {
        if !path.starts_with("body.") && verify != Verify::HmacSha256Timestamped {
            return Err(Error::field(
                "event_id_from",
                "must be a path from body. unless verify is hmac_sha256_timestamped: \
                 headers and the query are not signed",
            ));
        }
        Ok(())
    } else {
        Err(Error::field(
            "event_id_from",
            "must be a path from body., headers. or query., such as body.id",
        ))
    }
}

/// A secret nobody can guess: 244 random bits, in hex.
fn random_secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetInboundInput {
    /// The connection.
    pub(crate) id: Uuid,
    /// How a request is checked: hmac_sha256 (of the body),
    /// hmac_sha256_timestamped (of the time, method, path and body; refused
    /// when stale or seen before), or token (the secret in a header).
    pub(crate) verify: Verify,
    /// The header the signature or the token is in.
    pub(crate) signature_header: String,
    /// What comes before the signature or the token in the header:
    /// `sha256=`, `Bearer `. None when omitted.
    pub(crate) signature_prefix: Option<String>,
    /// For hmac_sha256_timestamped: the header with the time it was
    /// signed, in seconds since 1970.
    pub(crate) timestamp_header: Option<String>,
    /// For hmac_sha256_timestamped: how far from now that time may be, from
    /// 10 to 3600 seconds; 300 when omitted.
    pub(crate) tolerance_seconds: Option<i32>,
    /// Where the event's own id is: `body.id`; `headers.x-event-id` or
    /// `query.event` only with hmac_sha256_timestamped, which signs them.
    /// An event of an id already taken does not run again.
    /// Without it, every delivery runs.
    pub(crate) event_id_from: Option<String>,
    /// The command an event runs, by name.
    pub(crate) command: String,
    /// The command's fixed input; the mapping is applied over it.
    #[serde(default)]
    pub(crate) input: Map<String, Value>,
    /// Fields of the command's input, by path, from the event, as a wire's
    /// mapping is written: `{from: "event.body.order.number"}` or
    /// `{expr: "..."}`. The event has `id`, `connection_id`, `company_id`,
    /// `body` (JSON, or the text), `headers` (lower-case names) and
    /// `query`.
    #[serde(default)]
    pub(crate) mapping: Mapping,
    /// The service principal the command runs as: one you own, or any for
    /// an administrator.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    pub(crate) run_as: Uuid,
    /// The secret, at least 24 characters. Omitted: the stored one is
    /// kept, or one is made and returned once.
    #[schemars(extend("writeOnly" = true))]
    #[serde(default, skip_serializing)]
    pub(crate) secret: Option<String>,
    /// Whether events are taken; true when omitted. While off the URL
    /// answers as if there were none.
    pub(crate) active: Option<bool>,
}

/// What `connection.set_inbound` returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct InboundSet {
    #[serde(flatten)]
    pub inbound: InboundView,
    /// The secret, when one was made now. Shown once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

pub struct SetInbound;

#[async_trait]
impl Command for SetInbound {
    type Input = SetInboundInput;
    type Output = InboundSet;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.set_inbound",
            "Let a connection take events from its system at /ext/connectors/<id>: how a \
             request is checked (an HMAC of the body, an HMAC that covers the time and is \
             refused when stale or seen before, or a token), with a secret sealed by the \
             server; where the event's own id is, so an event sent twice runs once; and the \
             one command it runs, with its input mapped from the event as a wire's is, as a \
             service principal capped by your token's scopes. Every request is kept, refused \
             ones too, briefly and in short (connector_event.list). A secret made now is returned once. Takes \
             connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetInboundInput) -> Result<InboundSet> {
        let connection = visible(ctx, input.id, &[MANAGE, READ, CALL], true).await?;
        ctx.require(MANAGE, connection.company_id)?;
        ctx.touch("connection", connection.id);
        set_inbound(ctx, &connection, input).await
    }
}

/// Set a connection's inbound setup, checked as `connection.set_inbound`
/// does. The caller has checked the right.
pub(crate) async fn set_inbound(
    ctx: &mut Ctx<'_>,
    connection: &Stored,
    input: SetInboundInput,
) -> Result<InboundSet> {
    let signature_header = check_header("signature_header", &input.signature_header)?;
    let prefix = input.signature_prefix.unwrap_or_default();
    if prefix.len() > 50 || prefix.contains(['\r', '\n']) {
        return Err(Error::field(
            "signature_prefix",
            "must be on one line, at most 50 characters",
        ));
    }
    let timestamp_header = match (input.verify, &input.timestamp_header) {
        (Verify::HmacSha256Timestamped, Some(header)) => {
            Some(check_header("timestamp_header", header)?)
        }
        (Verify::HmacSha256Timestamped, None) => {
            return Err(Error::field(
                "timestamp_header",
                "is needed for hmac_sha256_timestamped",
            ));
        }
        (_, Some(_)) => {
            return Err(Error::field(
                "timestamp_header",
                "is only for hmac_sha256_timestamped",
            ));
        }
        (_, None) => None,
    };
    let tolerance = input.tolerance_seconds.unwrap_or(300);
    if !(10..=3600).contains(&tolerance) {
        return Err(Error::field("tolerance_seconds", "must be from 10 to 3600"));
    }
    if let Some(path) = &input.event_id_from {
        check_event_id_from(path, input.verify)?;
    }
    if !ctx.kernel.registry().has_command(&input.command) {
        return Err(Error::field("command", "is not a command of this server"));
    }
    wire::check_mapping(&input.mapping)?;
    scheduler::may_run_as(ctx, input.run_as).await?;
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM app_user WHERE id = $1")
        .bind(input.run_as)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    if kind.as_deref() != Some("service") {
        return Err(Error::field(
            "run_as",
            "must be a service principal: what another system sends runs as a program, not a \
             person",
        ));
    }
    let stored: Option<String> =
        sqlx::query_scalar("SELECT secret_sealed FROM connector_inbound WHERE connection_id = $1")
            .bind(connection.id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    let context = secret_context(connection.company_id, connection.id);
    let (sealed, made) = match (input.secret, stored) {
        (Some(secret), _) => {
            let secret = secret.trim().to_owned();
            if secret.chars().count() < route::MIN_SECRET || secret.len() > 1024 {
                return Err(Error::field(
                    "secret",
                    format!("must be {} to 1024 characters", route::MIN_SECRET),
                ));
            }
            if secret.contains(['\r', '\n']) {
                return Err(Error::field("secret", "cannot hold a line break"));
            }
            (
                ctx.kernel
                    .secrets()
                    .seal(&context, &Secret::new(secret))
                    .await?,
                None,
            )
        }
        (None, Some(stored)) => (stored, None),
        (None, None) => {
            let secret = random_secret();
            (
                ctx.kernel
                    .secrets()
                    .seal(&context, &Secret::new(secret.clone()))
                    .await?,
                Some(secret),
            )
        }
    };
    let row: InboundRow = sqlx::query_as(
        "INSERT INTO connector_inbound (connection_id, verify, signature_header,
             signature_prefix, timestamp_header, tolerance_seconds, secret_sealed,
             event_id_from, command, input, mapping, run_as, scopes, active, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
         ON CONFLICT (connection_id) DO UPDATE SET
             verify = EXCLUDED.verify, signature_header = EXCLUDED.signature_header,
             signature_prefix = EXCLUDED.signature_prefix,
             timestamp_header = EXCLUDED.timestamp_header,
             tolerance_seconds = EXCLUDED.tolerance_seconds,
             secret_sealed = EXCLUDED.secret_sealed, event_id_from = EXCLUDED.event_id_from,
             command = EXCLUDED.command, input = EXCLUDED.input, mapping = EXCLUDED.mapping,
             run_as = EXCLUDED.run_as, scopes = EXCLUDED.scopes, active = EXCLUDED.active,
             created_by = EXCLUDED.created_by, updated_at = now()
         RETURNING *",
    )
    .bind(connection.id)
    .bind(input.verify.as_str())
    .bind(&signature_header)
    .bind(&prefix)
    .bind(&timestamp_header)
    .bind(tolerance)
    .bind(&sealed)
    .bind(&input.event_id_from)
    .bind(&input.command)
    .bind(Value::Object(input.input))
    .bind(json!(input.mapping))
    .bind(input.run_as)
    .bind(ctx.actor.scopes.as_ref().map(|scopes| json!(scopes)))
    .bind(input.active.unwrap_or(true))
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    Ok(InboundSet {
        inbound: row.view()?,
        secret: made,
    })
}

/// A connection's inbound setup, if it has one.
pub(crate) async fn load(
    conn: &mut erpcraft_kernel::PgConnection,
    connection: Uuid,
) -> Result<Option<InboundRow>> {
    Ok(
        sqlx::query_as("SELECT * FROM connector_inbound WHERE connection_id = $1")
            .bind(connection)
            .fetch_optional(&mut *conn)
            .await?,
    )
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInboundInput {
    /// The connection.
    id: Uuid,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct InboundRemoved {
    pub connection_id: Uuid,
}

pub struct RemoveInbound;

#[async_trait]
impl Command for RemoveInbound {
    type Input = RemoveInboundInput;
    type Output = InboundRemoved;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.remove_inbound",
            "Stop a connection taking events: its inbound URL answers as if there were none, \
             and its secret is forgotten. The events it took are kept. Takes \
             connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RemoveInboundInput) -> Result<InboundRemoved> {
        let connection = visible(ctx, input.id, &[MANAGE, READ, CALL], true).await?;
        ctx.require(MANAGE, connection.company_id)?;
        ctx.touch("connection", connection.id);
        let removed = sqlx::query("DELETE FROM connector_inbound WHERE connection_id = $1")
            .bind(connection.id)
            .execute(&mut *ctx.conn)
            .await?
            .rows_affected();
        if removed == 0 {
            return Err(Error::not_found("inbound setup"));
        }
        Ok(InboundRemoved {
            connection_id: connection.id,
        })
    }
}

// ----------------------------------------------------------------- events

/// An event as kept.
#[derive(Debug, Clone, sqlx::FromRow, Serialize, JsonSchema)]
pub struct EventView {
    pub id: Uuid,
    pub company_id: Uuid,
    pub connection_id: Uuid,
    /// The sender's id for it.
    pub event_id: Option<String>,
    /// received, running, done, failed, refused or duplicate.
    pub status: String,
    /// Why it was refused or failed.
    pub error: Option<String>,
    /// The headers as they came, without the signature or token.
    pub headers: Value,
    pub query: Value,
    /// The body as it came, as text; for a refused request, its first
    /// 4 KiB.
    pub body: String,
    pub address: Option<String>,
    pub command: Option<String>,
    pub input: Option<Value>,
    pub output: Option<Value>,
    pub attempts: i32,
    /// For a duplicate: the first event of its id.
    pub duplicate_of: Option<Uuid>,
    /// For a refused request: how many more were refused after it in the
    /// same hour and not kept.
    pub more_refused: i32,
    pub received_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListEventsInput {
    /// The connection.
    id: Uuid,
    /// Only events of this status: received, running, done, failed,
    /// refused or duplicate.
    status: Option<String>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Events to skip, for paging.
    offset: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Events {
    /// Newest first.
    pub rows: Vec<EventView>,
}

pub struct ListEvents;

#[async_trait]
impl Command for ListEvents {
    type Input = ListEventsInput;
    type Output = Events;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "connector_event.list",
            "The events a connection's system sent in, newest first, as they came: refused \
             ones (a signature that did not verify, stale, or seen before), duplicates of an \
             event id already taken, and what each ran. Takes connector:read for its company.",
        )
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListEventsInput) -> Result<Events> {
        let connection = visible(ctx, input.id, &[READ, MANAGE], false).await?;
        let rows: Vec<EventView> = sqlx::query_as(
            "SELECT * FROM connector_event
             WHERE connection_id = $1 AND ($2::text IS NULL OR status = $2)
             ORDER BY received_at DESC, id DESC LIMIT $3 OFFSET $4",
        )
        .bind(connection.id)
        .bind(&input.status)
        .bind(input.limit.unwrap_or(50).clamp(1, 500))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Events { rows })
    }
}

// ------------------------------------------------------------------ route

/// The inbound route of the module.
pub fn route() -> RouteSpec {
    RouteSpec::new(
        ROUTE,
        route::Method::Post,
        "/{id}",
        "Events another system sends to one connection (connection.set_inbound): checked \
         against the connection's secret as it says (an HMAC of the body, an HMAC of the time, \
         method, path and body, or a token), kept as they came, and mapped onto one command \
         run as the connection's service principal, once per event id.",
        Inbound,
    )
    .public(PER_MINUTE)
    .max_body(MAX_BODY)
}

struct Inbound;

/// How a request ended, for its answer.
fn answer(status: u16, body: Value) -> RouteResponse {
    let mut response = RouteResponse::json(&body);
    response.status = status;
    response
}

fn refused_answer(status: u16, error: &str) -> RouteResponse {
    answer(
        status,
        json!({ "error": { "code": "refused", "message": error } }),
    )
}

/// The request's parts as kept and as the mapping sees them.
struct Received {
    headers: Map<String, Value>,
    query: Map<String, Value>,
    body_text: String,
    body: Value,
}

impl Received {
    fn of(call: &RouteCall, hidden: &[&str]) -> Received {
        let request = &call.request;
        let mut headers = Map::new();
        for (name, value) in &request.headers {
            let name = name.to_ascii_lowercase();
            let secret = hidden.contains(&name.as_str())
                || matches!(
                    name.as_str(),
                    "authorization" | "cookie" | "proxy-authorization"
                );
            if !secret {
                headers.insert(name, Value::String(value.clone()));
            }
        }
        let mut query = Map::new();
        for (name, value) in &request.query {
            query.insert(name.clone(), Value::String(value.clone()));
        }
        let body_text = String::from_utf8_lossy(&request.body).into_owned();
        let body = if body_text.trim().is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&body_text).unwrap_or_else(|_| Value::String(body_text.clone()))
        };
        Received {
            headers,
            query,
            body_text,
            body,
        }
    }

    /// The event as the mapping and `event_id_from` read it.
    fn view(&self, event_id: Option<&str>, connection: &Stored) -> Value {
        json!({
            "id": event_id,
            "connection_id": connection.id,
            "company_id": connection.company_id,
            "body": self.body,
            "headers": self.headers,
            "query": self.query,
        })
    }
}

/// The value at a path of the event.
fn lookup<'a>(view: &'a Value, path: &str) -> Option<&'a Value> {
    let mut value = view;
    for segment in path.split('.') {
        value = match value {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(value)
}

/// A new kept event.
struct NewEvent<'a> {
    connection: &'a Stored,
    received: &'a Received,
    address: Option<String>,
    event_id: Option<&'a str>,
    status: &'a str,
    error: Option<&'a str>,
    duplicate_of: Option<Uuid>,
}

/// Keep an event; `None` when its event id is taken already.
async fn keep(kernel: &Kernel, event: NewEvent<'_>) -> Result<Option<Uuid>> {
    let id = new_id();
    let running = event.status == "running";
    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO connector_event (id, company_id, connection_id, event_id, status, error,
             headers, query, body, address, duplicate_of, attempts, started_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                 CASE WHEN $13 THEN now() END)
         ON CONFLICT (connection_id, event_id)
             WHERE event_id IS NOT NULL AND status NOT IN ('refused', 'duplicate')
             DO NOTHING
         RETURNING id",
    )
    .bind(id)
    .bind(event.connection.company_id)
    .bind(event.connection.id)
    .bind(event.event_id)
    .bind(event.status)
    .bind(event.error)
    .bind(Value::Object(event.received.headers.clone()))
    .bind(Value::Object(event.received.query.clone()))
    .bind(&event.received.body_text)
    .bind(&event.address)
    .bind(event.duplicate_of)
    .bind(i32::from(running))
    .bind(running)
    .fetch_optional(kernel.pool())
    .await?;
    Ok(inserted)
}

/// The most of a refused request's body kept, in bytes.
pub const REFUSED_BODY: usize = 4 * 1024;
/// The most of one header or query value of a refused request kept.
const REFUSED_VALUE: usize = 1024;
/// Refused requests kept per connection an hour; the rest are counted on
/// the newest one kept (`more_refused`).
pub const REFUSED_PER_HOUR: i64 = 60;

/// At most `max` bytes of `text`, cut at a character.
fn clipped(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The values of a map, each clipped.
fn clipped_values(map: &Map<String, Value>) -> Value {
    Value::Object(
        map.iter()
            .map(|(name, value)| {
                let value = match value {
                    Value::String(text) => Value::String(clipped(text, REFUSED_VALUE)),
                    other => other.clone(),
                };
                (clipped(name, REFUSED_VALUE), value)
            })
            .collect(),
    )
}

/// Keep a request that did not verify, and answer it. Nobody vouches for
/// it, so it is kept small: the headers without secrets, the first 4 KiB
/// of the body, and no more than [`REFUSED_PER_HOUR`] a connection; past
/// that the newest one kept counts the rest.
async fn refuse(
    kernel: &Kernel,
    connection: &Stored,
    received: &Received,
    address: Option<String>,
    status: u16,
    error: &str,
) -> Result<RouteResponse> {
    let kept: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO connector_event (id, company_id, connection_id, status, error,
             headers, query, body, address)
         SELECT $1, $2, $3, 'refused', $4, $5, $6, $7, $8
         WHERE (SELECT count(*) FROM connector_event
                WHERE connection_id = $3 AND status = 'refused'
                  AND received_at > now() - interval '1 hour') < $9
         RETURNING id",
    )
    .bind(new_id())
    .bind(connection.company_id)
    .bind(connection.id)
    .bind(error)
    .bind(clipped_values(&received.headers))
    .bind(clipped_values(&received.query))
    .bind(clipped(&received.body_text, REFUSED_BODY))
    .bind(address.map(|a| clipped(&a, 200)))
    .bind(REFUSED_PER_HOUR)
    .fetch_optional(kernel.pool())
    .await?;
    if kept.is_none() {
        sqlx::query(
            "UPDATE connector_event SET more_refused = more_refused + 1
             WHERE id = (SELECT id FROM connector_event
                         WHERE connection_id = $1 AND status = 'refused'
                         ORDER BY received_at DESC, id DESC LIMIT 1)",
        )
        .bind(connection.id)
        .execute(kernel.pool())
        .await?;
    }
    tracing::warn!(connection = %connection.id, error, "an inbound event was refused");
    Ok(refused_answer(status, error))
}

#[async_trait]
impl RouteHandler for Inbound {
    async fn handle(&self, call: RouteCall) -> Result<RouteResponse> {
        let kernel = call.kernel.clone();
        // An unknown connection, one without an inbound setup, one turned
        // off, or the module off for its company: all as no such route,
        // and nothing kept (there is no one to keep it for).
        let Some(id) = call
            .request
            .params
            .get("id")
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Err(Error::not_found("route"));
        };
        let mut conn = kernel.pool().acquire().await?;
        let connection: Option<Stored> = sqlx::query_as(&format!(
            "SELECT {} FROM connector_connection c WHERE c.id = $1",
            crate::connection::COLUMNS
        ))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(connection) = connection else {
            return Err(Error::not_found("route"));
        };
        let Some(inbound) = load(&mut conn, id).await? else {
            return Err(Error::not_found("route"));
        };
        if !inbound.active
            || !connection.active
            || zone::is_off(kernel.registry(), &mut conn, MODULE, connection.company_id).await?
        {
            return Err(Error::not_found("route"));
        }
        drop(conn);

        let verify = inbound.verify()?;
        // The signature or token is not kept; the time is, as it is no
        // secret.
        let received = Received::of(&call, &[inbound.signature_header.as_str()]);
        let address = call.request.address.map(|a| a.to_string());

        // The check, with the connection's secret.
        let secret = match kernel
            .secrets()
            .open(
                &secret_context(connection.company_id, connection.id),
                &inbound.secret_sealed,
            )
            .await
        {
            Ok(secret) => secret,
            Err(error) => {
                tracing::error!(connection = %connection.id, %error, "an inbound secret could not be opened");
                return refuse(
                    &kernel,
                    &connection,
                    &received,
                    address,
                    401,
                    "the connection's inbound secret could not be opened; set it again",
                )
                .await;
            }
        };
        let verified = match verify {
            Verify::Token => call
                .request
                .header(&inbound.signature_header)
                .and_then(|sent| sent.trim().strip_prefix(inbound.signature_prefix.trim()))
                .is_some_and(|sent| {
                    route::constant_time_eq(sent.trim().as_bytes(), secret.expose().as_bytes())
                }),
            Verify::HmacSha256 | Verify::HmacSha256Timestamped => inbound
                .hmac()
                .verify(&call.request, secret.expose().as_bytes()),
        };
        if !verified {
            return refuse(
                &kernel,
                &connection,
                &received,
                address,
                401,
                "the signature or token did not verify",
            )
            .await;
        }
        let verifier = inbound.hmac();
        if verify == Verify::HmacSha256Timestamped
            && let Some(fresh) = verifier.freshness(&call.request)
        {
            if !route::is_fresh(fresh.at, verifier.tolerance()) {
                return refuse(
                    &kernel,
                    &connection,
                    &received,
                    address,
                    401,
                    "the signed time is too far from now",
                )
                .await;
            }
            let taken = sqlx::query(
                "INSERT INTO connector_inbound_nonce (connection_id, digest) VALUES ($1, $2)
                 ON CONFLICT DO NOTHING",
            )
            .bind(connection.id)
            .bind(route::to_hex(&fresh.nonce))
            .execute(kernel.pool())
            .await?
            .rows_affected();
            if taken == 0 {
                return refuse(
                    &kernel,
                    &connection,
                    &received,
                    address,
                    409,
                    "this signed request was taken before",
                )
                .await;
            }
        }

        // The event's own id.
        let event_id: Option<String> = match &inbound.event_id_from {
            None => None,
            Some(path) => {
                let view = received.view(None, &connection);
                match lookup(&view, path).and_then(crate::template::scalar_text) {
                    Some(id) if !id.is_empty() && id.len() <= 200 => Some(id),
                    _ => {
                        let error = format!("the event has no id at {path}");
                        keep(
                            &kernel,
                            NewEvent {
                                connection: &connection,
                                received: &received,
                                address,
                                event_id: None,
                                status: "failed",
                                error: Some(&error),
                                duplicate_of: None,
                            },
                        )
                        .await?;
                        return Ok(refused_answer(422, &error));
                    }
                }
            }
        };

        // Who it runs as: the principal, capped by the scopes of whoever
        // set it up, who must still manage the connection.
        let actor = match acting(&kernel, &inbound, &connection).await? {
            Some(actor) => actor,
            None => {
                let error = "the connection's inbound setup can no longer act: whoever set it up \
                             no longer manages the connection, or its principal is inactive";
                keep(
                    &kernel,
                    NewEvent {
                        connection: &connection,
                        received: &received,
                        address,
                        event_id: None,
                        status: "failed",
                        error: Some(error),
                        duplicate_of: None,
                    },
                )
                .await?;
                return Ok(refused_answer(403, error));
            }
        };
        let _permit = match kernel.admit(&actor, call.request.address, 1).await {
            Ok(permit) => permit,
            Err(refusal) => {
                return Ok(refused_answer(429, &refusal.message()));
            }
        };

        // Kept, and claimed to run, once per event id.
        let row = match keep(
            &kernel,
            NewEvent {
                connection: &connection,
                received: &received,
                address: address.clone(),
                event_id: event_id.as_deref(),
                status: "running",
                error: None,
                duplicate_of: None,
            },
        )
        .await?
        {
            Some(row) => row,
            None => {
                let first: Option<(Uuid, String)> = sqlx::query_as(
                    "UPDATE connector_event SET status = 'running', attempts = attempts + 1,
                         started_at = now(), error = NULL, finished_at = NULL
                     WHERE connection_id = $1 AND event_id = $2
                       AND (status = 'failed' OR (status = 'running'
                            AND started_at < now() - make_interval(mins => $3)))
                     RETURNING id, status",
                )
                .bind(connection.id)
                .bind(&event_id)
                .bind(STALE_RUN_MINUTES)
                .fetch_optional(kernel.pool())
                .await?;
                match first {
                    Some((row, _)) => row,
                    None => {
                        let (first, status): (Uuid, String) = sqlx::query_as(
                            "SELECT id, status FROM connector_event
                             WHERE connection_id = $1 AND event_id = $2
                               AND status NOT IN ('refused', 'duplicate')",
                        )
                        .bind(connection.id)
                        .bind(&event_id)
                        .fetch_one(kernel.pool())
                        .await?;
                        keep(
                            &kernel,
                            NewEvent {
                                connection: &connection,
                                received: &received,
                                address,
                                event_id: event_id.as_deref(),
                                status: "duplicate",
                                error: None,
                                duplicate_of: Some(first),
                            },
                        )
                        .await?;
                        return Ok(answer(
                            200,
                            json!({ "id": first, "status": status, "duplicate": true }),
                        ));
                    }
                }
            }
        };

        // The command, through the executor.
        let view = received.view(event_id.as_deref(), &connection);
        let input = wire::apply_mapping(&inbound.input(), &inbound.mapping(), &view);
        let outcome = match input {
            Ok(input) => {
                sqlx::query("UPDATE connector_event SET command = $2, input = $3 WHERE id = $1")
                    .bind(row)
                    .bind(&inbound.command)
                    .bind(&input)
                    .execute(kernel.pool())
                    .await?;
                let options = Options {
                    idempotency_key: event_id
                        .as_ref()
                        .map(|e| format!("connector:{}:{e}", connection.id)),
                    origin: Origin::Ext {
                        module: MODULE.into(),
                    },
                    ..Options::default()
                };
                execute_with(&kernel, &actor, &inbound.command, input, options).await
            }
            Err(error) => Err(error),
        };
        match outcome {
            Ok(outcome) => {
                sqlx::query(
                    "UPDATE connector_event SET status = 'done', output = $2, finished_at = now()
                     WHERE id = $1",
                )
                .bind(row)
                .bind(&outcome.output)
                .execute(kernel.pool())
                .await?;
                Ok(answer(200, json!({ "id": row, "status": "done" })))
            }
            Err(error) => {
                let said = error.to_json()["message"]
                    .as_str()
                    .unwrap_or("the command failed")
                    .to_owned();
                sqlx::query(
                    "UPDATE connector_event SET status = 'failed', error = $2, finished_at = now()
                     WHERE id = $1",
                )
                .bind(row)
                .bind(&said)
                .execute(kernel.pool())
                .await?;
                // A fault of this server: the sender may try again later.
                let status = if matches!(error, Error::Internal(_)) || error.is_retry() {
                    503
                } else {
                    422
                };
                Ok(answer(
                    status,
                    json!({ "id": row, "status": "failed", "error": error.to_json() }),
                ))
            }
        }
    }
}

/// The actor an inbound event runs as, or `None` when the setup can no
/// longer act.
async fn acting(
    kernel: &Kernel,
    inbound: &InboundRow,
    connection: &Stored,
) -> Result<Option<erpcraft_kernel::Actor>> {
    let scopes = scheduler::stored_scopes(&inbound.scopes)?;
    let setter =
        match erpcraft_kernel::authz::load_actor(kernel.pool(), inbound.created_by, scopes.clone())
            .await
        {
            Ok(setter) => setter,
            Err(Error::Unauthorized) => return Ok(None),
            Err(error) => return Err(error),
        };
    if !setter.can(MANAGE, connection.company_id) {
        return Ok(None);
    }
    match erpcraft_kernel::authz::load_actor(kernel.pool(), inbound.run_as, scopes).await {
        Ok(actor) => Ok(Some(actor)),
        Err(Error::Unauthorized) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Forget the digests of timestamped requests older than twice the
/// longest tolerance, and events past their keeping: refused requests after
/// 7 days, duplicates after 30, the rest after 400.
pub async fn purge(kernel: &Kernel) -> Result<u64> {
    let nonces = sqlx::query(
        "DELETE FROM connector_inbound_nonce WHERE seen_at < now() - interval '2 hours'",
    )
    .execute(kernel.pool())
    .await?
    .rows_affected();
    let events = sqlx::query(
        "DELETE FROM connector_event
         WHERE (status = 'refused' AND received_at < now() - interval '7 days')
            OR (status = 'duplicate' AND received_at < now() - interval '30 days')
            OR received_at < now() - interval '400 days'",
    )
    .execute(kernel.pool())
    .await?
    .rows_affected();
    Ok(nonces + events)
}

/// What an inbound setup exports: everything but its secret and who it
/// runs as, which are the installation's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InboundManifest {
    /// How a request is checked.
    pub verify: Verify,
    /// The header the signature or token is in.
    pub signature_header: String,
    /// What comes before the signature in the header.
    #[serde(default)]
    pub signature_prefix: String,
    /// The header with the time, for hmac_sha256_timestamped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_header: Option<String>,
    /// How far from now the signed time may be, in seconds.
    #[serde(default = "default_tolerance")]
    pub tolerance_seconds: i32,
    /// Where the event's own id is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id_from: Option<String>,
    /// The command an event runs.
    pub command: String,
    /// The command's fixed input.
    #[serde(default)]
    pub input: Map<String, Value>,
    /// The mapping from the event.
    #[serde(default)]
    pub mapping: Mapping,
}

fn default_tolerance() -> i32 {
    300
}

impl InboundRow {
    pub fn manifest(&self) -> Result<InboundManifest> {
        Ok(InboundManifest {
            verify: self.verify()?,
            signature_header: self.signature_header.clone(),
            signature_prefix: self.signature_prefix.clone(),
            timestamp_header: self.timestamp_header.clone(),
            tolerance_seconds: self.tolerance_seconds,
            event_id_from: self.event_id_from.clone(),
            command: self.command.clone(),
            input: self.input(),
            mapping: self.mapping(),
        })
    }
}

impl InboundManifest {
    /// The setup's input for a connection, run as `run_as`.
    pub(crate) fn to_input(&self, connection: Uuid, run_as: Uuid) -> SetInboundInput {
        SetInboundInput {
            id: connection,
            verify: self.verify,
            signature_header: self.signature_header.clone(),
            signature_prefix: Some(self.signature_prefix.clone()),
            timestamp_header: self.timestamp_header.clone(),
            tolerance_seconds: Some(self.tolerance_seconds),
            event_id_from: self.event_id_from.clone(),
            command: self.command.clone(),
            input: self.input.clone(),
            mapping: self.mapping.clone(),
            run_as,
            secret: None,
            active: Some(true),
        }
    }
}

/// For tests and tools: the headers a sender of a timestamped HMAC sends
/// for `body` to `uri` (from `/ext` on) at `time`.
pub fn sign_timestamped(secret: &str, time: i64, uri: &str, body: &[u8]) -> String {
    let mut message = format!("{time}.POST.{uri}.").into_bytes();
    message.extend_from_slice(body);
    route::to_hex(&route::hmac_sha256(secret.as_bytes(), &message))
}

/// For tests and tools: the HMAC of a body.
pub fn sign(secret: &str, body: &[u8]) -> String {
    route::to_hex(&route::hmac_sha256(secret.as_bytes(), body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_id_paths_are_rooted() {
        let ts = Verify::HmacSha256Timestamped;
        assert!(check_event_id_from("body.id", ts).is_ok());
        assert!(check_event_id_from("headers.x-event-id", ts).is_ok());
        assert!(check_event_id_from("query.e", ts).is_ok());
        assert!(check_event_id_from("id", ts).is_err());
        assert!(check_event_id_from("body..id", ts).is_err());
    }

    #[test]
    fn unsigned_places_cannot_name_the_event() {
        for verify in [Verify::HmacSha256, Verify::Token] {
            assert!(check_event_id_from("body.id", verify).is_ok());
            assert!(check_event_id_from("headers.x-event-id", verify).is_err());
            assert!(check_event_id_from("query.e", verify).is_err());
        }
    }

    #[test]
    fn a_secret_is_long_and_fresh() {
        let a = random_secret();
        assert_eq!(a.len(), 64);
        assert_ne!(a, random_secret());
    }
}
