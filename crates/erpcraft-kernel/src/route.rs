//! Module HTTP routes: what a module answers over HTTP beside its commands.
//!
//! Most of what reaches the system is a command. Some callers cannot send
//! one: a payment provider or a carrier that calls back with a body it
//! signed, a device that pushes readings, a partner that posts a file. A
//! module declares such routes with [`Module::routes`](crate::Module::routes);
//! the API mounts each at `/ext/<module><path>`, and `meta.describe` lists
//! them.
//!
//! Every route says who may call it ([`RouteAuth`]):
//!
//! - **bearer**: a token, as for any API call, and the client policy's
//!   gate (rate, requests in flight, addresses). The handler runs commands
//!   as the caller.
//! - **signature**: the caller has no token, and signs what it sends. A
//!   company binds the route ([`module_route.bind`](Bind)) to a secret and
//!   a service principal; the route's [`Verifier`] checks the request
//!   against the secret of each active binding, and the handler runs
//!   commands as the principal of the one that verifies, capped by the
//!   scopes of whoever bound it, through that principal's client policy.
//! - **public**: anyone, limited per address to so many requests a minute.
//!   It runs no command: there is no one to run it as. For a challenge a
//!   provider sends to see that a URL is live, and little else.
//!
//! **Writes go through the executor.** A handler changes nothing itself:
//! it runs commands with [`RouteCall::run`], which goes through
//! [`command::execute_with`] like any other caller, with the origin
//! `ext:<module>` in the audit log. Permissions, policies, the client
//! policy and the module being turned off for a company all apply.
//!
//! **Off for a company.** A silo-zone module turned off for a company
//! answers its signature routes for that company's bindings with 404. A
//! bearer or public route answers 404 when the query names the company
//! (`company_id=`) and the module is off for it; otherwise the commands
//! it runs are refused as any write to the module is.
//!
//! **Replays.** A signature over the body alone ([`HmacSha256::new`])
//! verifies the same request however often it is sent: whoever saw one can
//! send it again. Its handler must make a second delivery harmless, by
//! the provider's own event id or an `Idempotency-Key`. A timestamped
//! signature ([`HmacSha256::timestamped`]) also covers the time, the
//! method, the path with its parameters and the query, so a request is
//! refused more than its tolerance (five minutes unless it says otherwise)
//! from now, and a second time within it: the API keeps each signature it
//! took for a binding (`module_route_nonce`) until twice the tolerance has
//! passed ([`NonceJob`]).
//!
//! **Which binding.** A request may name its binding, `binding_id=` in the
//! query, or its company, `company_id=`; then only that binding, or that
//! company's, is tried. A secret is never shared by two active bindings of
//! a route, so at most one verifies. The person who made a binding must
//! still be active and still hold `module_route:manage` for its company:
//! a binding of one who left verifies nothing.
//!
//! **Limits.** Each route has a largest body ([`RouteSpec::max_body`],
//! 64 KiB unless it says otherwise; at most 16 MiB), refused with 413
//! before the handler runs.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::command::{
    self, Command, CommandSpec, Ctx, DynCommand, Options, Origin, Outcome, command,
};
use crate::secret::{Secret, SecretContext};
use crate::{Actor, Kernel};

/// The permission to bind signature routes to secrets and principals, and
/// to see the bindings.
pub const MANAGE: &str = "module_route:manage";

/// The largest body a route takes unless it says otherwise.
pub const DEFAULT_MAX_BODY: usize = 64 * 1024;

/// The largest body any route may take.
pub const MAX_BODY: usize = 16 * 1024 * 1024;

/// The shortest secret a binding takes.
pub const MIN_SECRET: usize = 24;

/// How far from now a timestamped request may say it was signed, unless
/// its verifier says otherwise.
pub const DEFAULT_TOLERANCE: Duration = Duration::from_secs(300);

/// Signature requests one address may make to one route in a minute,
/// counted before any signature is checked.
pub const SIGNED_PER_MINUTE: u32 = 600;

/// An HTTP method a route answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    pub fn parse(method: &str) -> Option<Method> {
        Some(match method {
            "GET" => Method::Get,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "PATCH" => Method::Patch,
            "DELETE" => Method::Delete,
            _ => return None,
        })
    }
}

/// Who may call a route. See the module documentation.
#[derive(Clone)]
pub enum RouteAuth {
    Bearer,
    Signature(Arc<dyn Verifier>),
    Public { per_minute: u32 },
}

/// Checks that a request to a signature route was signed with a binding's
/// secret.
pub trait Verifier: Send + Sync + 'static {
    /// What a caller must send, for `meta.describe`: "the HMAC-SHA256 of
    /// the body under the secret, in hex, in the header X-Signature".
    fn describe(&self) -> String;

    /// Whether `request` was signed with `secret`. Compare in constant time.
    fn verify(&self, request: &RouteRequest, secret: &[u8]) -> bool;

    /// When the request says it was signed, and what makes it unique (its
    /// signature), for a verifier whose signature covers the time. The API
    /// refuses a request more than [`Verifier::tolerance`] from now, and
    /// one whose nonce a binding has taken before. `None`: the signature
    /// does not cover the time, and the same request verifies again.
    fn freshness(&self, _request: &RouteRequest) -> Option<Freshness> {
        None
    }

    /// How far from now [`Verifier::freshness`] may be.
    fn tolerance(&self) -> Duration {
        DEFAULT_TOLERANCE
    }
}

/// See [`Verifier::freshness`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Freshness {
    /// When the caller says it signed.
    pub at: DateTime<Utc>,
    /// What tells this request from every other one: its signature.
    pub nonce: Vec<u8>,
}

/// The HMAC-SHA256 of the body under the binding's secret, in hex (upper or
/// lower case), in a header, optionally after a prefix such as `sha256=`.
/// The signature most callback senders use.
///
/// Over the body alone it can be replayed: see the module documentation.
/// [`HmacSha256::timestamped`] signs the time, the method, the path and
/// query, and the body, and is refused when stale or seen before.
pub struct HmacSha256 {
    header: String,
    prefix: String,
    /// The header with the time in seconds since 1970, and the tolerance.
    timestamp: Option<(String, Duration)>,
}

impl HmacSha256 {
    /// The signature in `header`, by itself.
    pub fn new(header: &str) -> Self {
        HmacSha256 {
            header: header.to_ascii_lowercase(),
            prefix: String::new(),
            timestamp: None,
        }
    }

    /// The signature follows `prefix` in the header: `sha256=`.
    pub fn prefixed(mut self, prefix: &str) -> Self {
        self.prefix = prefix.into();
        self
    }

    /// The caller sends the time it signed, in seconds since 1970, in
    /// `header`, and signs `"{time}.{METHOD}.{path?query}.{body}"`, the
    /// path from `/ext` on as it was sent. A request more than `tolerance`
    /// from now, or sent a second time, is refused.
    pub fn timestamped(mut self, header: &str, tolerance: Duration) -> Self {
        self.timestamp = Some((header.to_ascii_lowercase(), tolerance));
        self
    }

    /// The signature sent, decoded.
    fn sent(&self, request: &RouteRequest) -> Option<Vec<u8>> {
        let sent = request.header(&self.header)?;
        let hex = sent.trim().strip_prefix(self.prefix.as_str())?;
        from_hex(hex.trim())
    }

    /// The time sent, as given and as a moment.
    fn time<'r>(&self, request: &'r RouteRequest) -> Option<(&'r str, DateTime<Utc>)> {
        let (header, _) = self.timestamp.as_ref()?;
        let text = request.header(header)?.trim();
        let seconds: i64 = text.parse().ok()?;
        Some((text, DateTime::from_timestamp(seconds, 0)?))
    }
}

impl Verifier for HmacSha256 {
    fn describe(&self) -> String {
        let place = format!(
            "in hex, in the header {}{}",
            self.header,
            if self.prefix.is_empty() {
                String::new()
            } else {
                format!(" after '{}'", self.prefix)
            }
        );
        match &self.timestamp {
            None => format!(
                "the HMAC-SHA256 of the body under the binding's secret, {place}. It covers the \
                 body only, so the same request verifies again: send an id of your own in the \
                 body or an Idempotency-Key"
            ),
            Some((header, tolerance)) => format!(
                "the HMAC-SHA256 under the binding's secret of '{{time}}.{{METHOD}}.{{path and \
                 query from /ext on}}.{{body}}', {place}, with the time in seconds since 1970 \
                 in the header {header}; refused more than {} seconds from now, or a second time",
                tolerance.as_secs()
            ),
        }
    }

    fn verify(&self, request: &RouteRequest, secret: &[u8]) -> bool {
        let Some(sent) = self.sent(request) else {
            return false;
        };
        let expected = match &self.timestamp {
            None => hmac_sha256(secret, &request.body),
            Some(_) => {
                let Some((time, _)) = self.time(request) else {
                    return false;
                };
                let mut message =
                    format!("{time}.{}.{}.", request.method.as_str(), request.uri).into_bytes();
                message.extend_from_slice(&request.body);
                hmac_sha256(secret, &message)
            }
        };
        constant_time_eq(&expected, &sent)
    }

    fn freshness(&self, request: &RouteRequest) -> Option<Freshness> {
        self.timestamp.as_ref()?;
        // A request without a time or a signature verifies nothing; it is
        // stale as of the first moment.
        let at = self
            .time(request)
            .map_or(DateTime::<Utc>::MIN_UTC, |(_, at)| at);
        Some(Freshness {
            at,
            nonce: self.sent(request).unwrap_or_default(),
        })
    }

    fn tolerance(&self) -> Duration {
        self.timestamp
            .as_ref()
            .map_or(DEFAULT_TOLERANCE, |(_, tolerance)| *tolerance)
    }
}

/// HMAC (RFC 2104) with SHA-256.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// Whether two byte strings are equal, taking as long whatever differs.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Lower-case hex.
pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

/// What a module's handler does with a request.
#[async_trait]
pub trait RouteHandler: Send + Sync + 'static {
    async fn handle(&self, call: RouteCall) -> Result<RouteResponse>;
}

/// A route a module declares. See the module documentation.
#[derive(Clone)]
pub struct RouteSpec {
    /// Names the route among the module's, for bindings: `callback`.
    pub name: String,
    pub method: Method,
    /// Below `/ext/<module>`: `/callback`, or `/device/{id}` with a
    /// parameter that is one path segment.
    pub path: String,
    /// For people and agents: who calls it, and what it does.
    pub description: String,
    pub auth: RouteAuth,
    pub max_body: usize,
    pub handler: Arc<dyn RouteHandler>,
}

impl RouteSpec {
    /// A route that takes a bearer token, the body at most 64 KiB.
    pub fn new(
        name: &str,
        method: Method,
        path: &str,
        description: &str,
        handler: impl RouteHandler,
    ) -> Self {
        RouteSpec {
            name: name.into(),
            method,
            path: path.into(),
            description: description.into(),
            auth: RouteAuth::Bearer,
            max_body: DEFAULT_MAX_BODY,
            handler: Arc::new(handler),
        }
    }

    /// The caller signs instead of sending a token. See [`RouteAuth`].
    pub fn signed(mut self, verifier: impl Verifier) -> Self {
        self.auth = RouteAuth::Signature(Arc::new(verifier));
        self
    }

    /// Anyone may call, `per_minute` times a minute from one address.
    pub fn public(mut self, per_minute: u32) -> Self {
        self.auth = RouteAuth::Public { per_minute };
        self
    }

    /// The largest body the route takes, in bytes.
    pub fn max_body(mut self, bytes: usize) -> Self {
        self.max_body = bytes;
        self
    }

    /// The route's path split into segments, a parameter as `Err(name)`.
    fn segments(&self) -> Vec<std::result::Result<&str, &str>> {
        self.path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .map(
                |s| match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                    Some(name) => Err(name),
                    None => Ok(s),
                },
            )
            .collect()
    }

    /// Whether some path matches both routes: as long, and in each place
    /// the same fixed segment or a parameter in either. `/a/{x}`,
    /// `/a/{y}` and `/a/fixed` all overlap.
    pub fn overlaps(&self, other: &RouteSpec) -> bool {
        let (ours, theirs) = (self.segments(), other.segments());
        ours.len() == theirs.len()
            && ours.iter().zip(&theirs).all(|pair| match pair {
                (Ok(a), Ok(b)) => a == b,
                _ => true,
            })
    }

    /// The parameters of `path` (below `/ext/<module>`) when it is this
    /// route's.
    pub fn matches(&self, path: &str) -> Option<BTreeMap<String, String>> {
        let given: Vec<&str> = path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let ours = self.segments();
        if given.len() != ours.len() {
            return None;
        }
        let mut params = BTreeMap::new();
        for (segment, ours) in given.iter().zip(ours) {
            match ours {
                Ok(fixed) if fixed == *segment => {}
                Ok(_) => return None,
                Err(name) => {
                    params.insert(name.to_owned(), (*segment).to_owned());
                }
            }
        }
        Some(params)
    }

    pub fn meta(&self, module: &str) -> RouteMeta {
        let (auth, signature, per_minute) = match &self.auth {
            RouteAuth::Bearer => ("bearer", None, None),
            RouteAuth::Signature(verifier) => ("signature", Some(verifier.describe()), None),
            RouteAuth::Public { per_minute } => ("public", None, Some(*per_minute)),
        };
        RouteMeta {
            module: module.into(),
            name: self.name.clone(),
            method: self.method,
            path: format!("/ext/{module}{}", self.path),
            description: self.description.clone(),
            auth: auth.into(),
            signature,
            per_minute,
            max_body: self.max_body,
        }
    }

    /// Checked when the module is registered.
    pub(crate) fn check(&self) -> std::result::Result<(), String> {
        let name = &self.name;
        if !crate::registry::is_ident(name) {
            return Err(format!("route name '{name}' is not a lowercase identifier"));
        }
        if !self.path.starts_with('/') || self.path.contains("//") || self.path.contains("..") {
            return Err(format!(
                "route '{name}' has the path '{}'; it starts with / and names no parent",
                self.path
            ));
        }
        for segment in self.segments() {
            let well_formed = match segment {
                Ok(fixed) => fixed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)),
                Err(param) => crate::registry::is_ident(param),
            };
            if !well_formed {
                return Err(format!(
                    "route '{name}' has a path segment that is not plain"
                ));
            }
        }
        if self.description.trim().is_empty() {
            return Err(format!("route '{name}' needs a description"));
        }
        if self.max_body == 0 || self.max_body > MAX_BODY {
            return Err(format!(
                "route '{name}' takes bodies of up to {} bytes; between 1 and {MAX_BODY}",
                self.max_body
            ));
        }
        if let RouteAuth::Public { per_minute: 0 } = self.auth {
            return Err(format!(
                "public route '{name}' must allow some requests a minute"
            ));
        }
        Ok(())
    }
}

/// A route as `meta.describe` lists it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RouteMeta {
    pub module: String,
    pub name: String,
    pub method: Method,
    /// The whole path: `/ext/<module>/callback`; `{name}` is a parameter.
    pub path: String,
    pub description: String,
    /// `bearer`, `signature` or `public`.
    pub auth: String,
    /// For a signature route: what the caller sends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// For a public route: requests a minute from one address.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub per_minute: Option<u32>,
    /// The largest body, in bytes.
    pub max_body: usize,
}

/// A request to a module's route, as its handler sees it.
#[derive(Debug, Clone)]
pub struct RouteRequest {
    pub method: Method,
    /// Below `/ext/<module>`.
    pub path: String,
    /// The path from `/ext` on with the query, as the caller sent them:
    /// what a timestamped signature covers.
    pub uri: String,
    /// The path's parameters, by name.
    pub params: BTreeMap<String, String>,
    pub query: Vec<(String, String)>,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Where it came from, as far as is known.
    pub address: Option<IpAddr>,
}

impl RouteRequest {
    /// A header's value, by its name in any case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// A query parameter.
    pub fn query(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The body as JSON; an empty body is `{}`.
    pub fn json(&self) -> Result<Value> {
        if self.body.iter().all(u8::is_ascii_whitespace) {
            return Ok(json!({}));
        }
        serde_json::from_slice(&self.body)
            .map_err(|e| Error::validation(format!("the request body is not valid JSON: {e}")))
    }
}

/// What a handler answers.
#[derive(Debug, Clone)]
pub struct RouteResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RouteResponse {
    /// 200 with a JSON body.
    pub fn json(value: &Value) -> Self {
        RouteResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: value.to_string().into_bytes(),
        }
    }

    /// A plain text answer.
    pub fn text(status: u16, text: &str) -> Self {
        RouteResponse {
            status,
            headers: vec![("content-type".into(), "text/plain; charset=utf-8".into())],
            body: text.as_bytes().to_vec(),
        }
    }

    /// The status alone.
    pub fn status(status: u16) -> Self {
        RouteResponse {
            status,
            headers: vec![],
            body: vec![],
        }
    }
}

/// A request to a route, with who it runs as. Handed to the handler.
pub struct RouteCall {
    pub kernel: Kernel,
    pub module: String,
    pub request: RouteRequest,
    /// Who commands run as: the bearer of the token, or the principal of
    /// the binding whose secret verified. `None` for a public route.
    pub actor: Option<Actor>,
    /// For a signature route: the binding that verified.
    pub binding: Option<Binding>,
}

impl RouteCall {
    /// Who commands run as; a public route has no one.
    pub fn actor(&self) -> Result<&Actor> {
        self.actor.as_ref().ok_or_else(|| {
            Error::forbidden("a public route runs no command: there is no one to run it as")
        })
    }

    /// The company of the binding that verified, if it names one.
    pub fn company_id(&self) -> Option<Uuid> {
        self.binding.as_ref().and_then(|b| b.company_id)
    }

    /// Run a command as [`RouteCall::actor`], through the executor like any
    /// caller, with the origin `ext:<module>`. The request's
    /// `Idempotency-Key` header, if any, is the command's.
    pub async fn run(&self, name: &str, input: Value) -> Result<Outcome> {
        let options = Options {
            idempotency_key: self
                .request
                .header("idempotency-key")
                .map(|k| k.trim().to_owned())
                .filter(|k| !k.is_empty()),
            origin: Origin::Ext {
                module: self.module.clone(),
            },
            ..Options::default()
        };
        self.run_with(name, input, options).await
    }

    /// [`RouteCall::run`] with options of the handler's own; the origin is
    /// always `ext:<module>`.
    pub async fn run_with(
        &self,
        name: &str,
        input: Value,
        mut options: Options,
    ) -> Result<Outcome> {
        options.origin = Origin::Ext {
            module: self.module.clone(),
        };
        command::execute_with(&self.kernel, self.actor()?, name, input, options).await
    }
}

/// A company's binding of a signature route: the secret its callers sign
/// with, and who what they send runs as.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Binding {
    pub id: Uuid,
    pub module: String,
    pub route: String,
    /// The company the callers are of: a module turned off for it answers
    /// 404. `None`: no one company.
    pub company_id: Option<Uuid>,
    /// The service principal commands run as.
    pub run_as: Uuid,
    pub active: bool,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct Keyed {
    #[sqlx(flatten)]
    binding: Binding,
    /// Sealed ([`crate::secret`]). `None` only before startup sealed it.
    secret_sealed: Option<String>,
    scopes: Option<Value>,
}

const BINDING: &str =
    "SELECT id, module, route, company_id, run_as, active, created_by, created_at,
        secret_sealed, scopes FROM module_route_binding";

/// Where a binding's secret is sealed, and the plain column it was in.
pub(crate) const SECRET_COLUMN: crate::secret::SecretColumn = crate::secret::SecretColumn {
    table: "module_route_binding",
    legacy: "secret_legacy",
    sealed: "secret_sealed",
    row: "id",
    company: "company_id",
};

fn secret_context(binding: Uuid, company: Option<Uuid>) -> SecretContext {
    SecretContext::new(company, "module_route_binding", "secret_sealed", binding)
}

/// The secret of a binding as made, opened.
async fn open_secret(kernel: &Kernel, keyed: &Keyed) -> Result<Option<Secret>> {
    kernel
        .secrets()
        .open_optional(
            &secret_context(keyed.binding.id, keyed.binding.company_id),
            keyed.secret_sealed.as_deref(),
        )
        .await
}

/// The active binding of a signature route whose secret signed `request`,
/// with the actor its commands run as. When the query names a binding
/// (`binding_id=`) or a company (`company_id=`), only that binding, or
/// that company's, is tried. `None`: none verifies, or the one that does
/// cannot act (its principal or the principal's owner is inactive, or the
/// person who made it is inactive or no longer holds `module_route:manage`
/// for its company), told apart only in the log.
pub async fn verify(
    kernel: &Kernel,
    module: &str,
    route: &RouteSpec,
    request: &RouteRequest,
) -> Result<Option<(Binding, Actor)>> {
    let RouteAuth::Signature(verifier) = &route.auth else {
        return Ok(None);
    };
    let narrowed = |name: &str| -> std::result::Result<Option<Uuid>, ()> {
        match request.query(name) {
            None => Ok(None),
            Some(text) => Uuid::parse_str(text.trim()).map(Some).map_err(|_| ()),
        }
    };
    let (Ok(binding_id), Ok(company_id)) = (narrowed("binding_id"), narrowed("company_id")) else {
        return Ok(None);
    };
    let bindings: Vec<Keyed> = sqlx::query_as(&format!(
        "{BINDING} WHERE module = $1 AND route = $2 AND active
            AND ($3::uuid IS NULL OR id = $3)
            AND ($4::uuid IS NULL OR company_id = $4)
         ORDER BY created_at, id"
    ))
    .bind(module)
    .bind(&route.name)
    .bind(binding_id)
    .bind(company_id)
    .fetch_all(kernel.pool())
    .await?;
    // Every binding is tried, so how long it takes says nothing of which
    // one verified.
    let mut found = None;
    for keyed in bindings {
        let Some(secret) = open_secret(kernel, &keyed).await? else {
            continue;
        };
        if verifier.verify(request, secret.expose().as_bytes()) && found.is_none() {
            found = Some(keyed);
        }
    }
    let Some(keyed) = found else {
        return Ok(None);
    };
    let scopes = crate::scheduler::stored_scopes(&keyed.scopes)?;
    // Whoever made the binding still answers for it.
    let binder =
        match crate::authz::load_actor(kernel.pool(), keyed.binding.created_by, scopes.clone())
            .await
        {
            Ok(binder) => Some(binder),
            Err(Error::Unauthorized) => None,
            Err(error) => return Err(error),
        };
    let still_manages = binder.is_some_and(|binder| match keyed.binding.company_id {
        Some(company) => binder.can(MANAGE, company),
        None => binder.require_global(MANAGE).is_ok(),
    });
    if !still_manages {
        tracing::warn!(binding = %keyed.binding.id, module, route = %route.name,
            "a signed request verified, but whoever made the binding may no longer manage it");
        return Ok(None);
    }
    match crate::authz::load_actor(kernel.pool(), keyed.binding.run_as, scopes).await {
        Ok(actor) => Ok(Some((keyed.binding, actor))),
        Err(Error::Unauthorized) => {
            tracing::warn!(binding = %keyed.binding.id, module, route = %route.name,
                "a signed request verified, but the principal it runs as cannot act");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Note that a binding took a request with this nonce
/// ([`Freshness::nonce`]). False when it took one before: a replay.
pub async fn take_nonce(kernel: &Kernel, binding: Uuid, nonce: &[u8]) -> Result<bool> {
    let digest = to_hex(&Sha256::digest(nonce));
    let inserted = sqlx::query(
        "INSERT INTO module_route_nonce (binding_id, digest) VALUES ($1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(binding)
    .bind(digest)
    .execute(kernel.pool())
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// Whether a request said to be signed at `at` is within `tolerance` of
/// now, either way.
pub fn is_fresh(at: DateTime<Utc>, tolerance: Duration) -> bool {
    let tolerance = chrono::Duration::from_std(tolerance).unwrap_or(chrono::Duration::MAX);
    (Utc::now() - at).abs() <= tolerance
}

/// Forgets the nonces of signed requests once twice the longest tolerance
/// of any route has passed: a request that old is refused as stale anyway.
pub(crate) struct NonceJob;

#[async_trait]
impl crate::jobs::Job for NonceJob {
    fn name(&self) -> &'static str {
        "module_route.nonces"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        purge_nonces(kernel).await.map(|_| ())
    }
}

/// See [`NonceJob`]: the nonces forgotten.
pub async fn purge_nonces(kernel: &Kernel) -> Result<u64> {
    let longest = kernel
        .registry()
        .routes()
        .filter_map(|(_, r)| match &r.auth {
            RouteAuth::Signature(verifier) => Some(verifier.tolerance()),
            _ => None,
        })
        .max()
        .unwrap_or(DEFAULT_TOLERANCE)
        .max(DEFAULT_TOLERANCE);
    Ok(sqlx::query(
        "DELETE FROM module_route_nonce WHERE seen_at < now() - make_interval(secs => $1)",
    )
    .bind(2.0 * longest.as_secs_f64())
    .execute(kernel.pool())
    .await?
    .rows_affected())
}

// ---------------------------------------------------------------- commands

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Bind), command(Unbind), command(List)]
}

fn signature_route<'r>(
    registry: &'r crate::Registry,
    module: &str,
    route: &str,
) -> Result<&'r RouteSpec> {
    let spec = registry
        .routes()
        .find(|(m, r)| *m == module && r.name == route)
        .map(|(_, r)| r)
        .ok_or_else(|| {
            Error::field(
                "route",
                "must be a route the module declares; see meta.describe",
            )
        })?;
    match spec.auth {
        RouteAuth::Signature(_) => Ok(spec),
        _ => Err(Error::field(
            "route",
            "is not a signature route; only those are bound to a secret",
        )),
    }
}

/// A secret nobody can guess: 256 bits, from two random ids hashed.
fn random_secret() -> String {
    let mut hasher = Sha256::new();
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    to_hex(&hasher.finalize())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BindInput {
    /// The module, by name.
    module: String,
    /// The route, by its name among the module's (see `meta.describe`,
    /// `routes`). Only a signature route is bound.
    route: String,
    /// The company the callers are of. Without one the binding is for no
    /// one company, and only an administrator makes it.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The service principal what the callers send runs as: one you own,
    /// or any for an administrator.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Uuid,
    /// The secret the callers sign with, at least 24 characters. Omit it
    /// to have one made; it is returned once, by this command only.
    #[schemars(extend("writeOnly" = true))]
    secret: Option<String>,
}

/// A binding as made: with its secret, this once.
#[derive(Debug, Serialize, JsonSchema)]
struct Bound {
    #[serde(flatten)]
    binding: Binding,
    /// The secret callers sign with. Shown now and never again.
    secret: String,
}

struct Bind;

#[async_trait]
impl Command for Bind {
    type Input = BindInput;
    type Output = Bound;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "module_route.bind",
            "Bind a module's signature route for a company: the secret its callers sign with, \
             and the service principal what they send runs as, capped by your token's scopes. \
             A route can have several bindings (a company each, or an old and a new secret \
             while a caller changes over), never two with one secret; a request runs as the \
             one whose secret verifies, and may name it with binding_id= or company_id= in \
             the query. The secret is returned once. Takes module_route:manage for the company (for all \
             companies without one).",
        )
        .permission(MANAGE)
        .sensitive()
        .label("Bind route")
        .resource("module_route_binding")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: BindInput) -> Result<Bound> {
        match input.company_id {
            Some(company) => ctx.require(MANAGE, company)?,
            None => ctx.actor.require_global(MANAGE)?,
        }
        signature_route(ctx.kernel.registry(), &input.module, &input.route)?;
        crate::scheduler::may_run_as(ctx, input.run_as).await?;
        let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM app_user WHERE id = $1")
            .bind(input.run_as)
            .fetch_optional(&mut *ctx.conn)
            .await?;
        if kind.as_deref() != Some("service") {
            return Err(Error::field(
                "run_as",
                "must be a service principal: a signed caller is a program, not a person",
            ));
        }
        let secret = match input.secret {
            Some(secret) if secret.trim().chars().count() < MIN_SECRET => {
                return Err(Error::field(
                    "secret",
                    format!("must be at least {MIN_SECRET} characters"),
                ));
            }
            Some(secret) => secret.trim().to_owned(),
            None => random_secret(),
        };
        // A secret verifies for one binding of a route only, so a request
        // is never taken as another company's. The secrets are sealed, so
        // the route's are opened and compared, under a lock on the route
        // that a second bind of it waits for.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 7))")
            .bind(format!(
                "module_route_binding\n{}\n{}",
                input.module, input.route
            ))
            .execute(&mut *ctx.conn)
            .await?;
        let others: Vec<Keyed> = sqlx::query_as(&format!(
            "{BINDING} WHERE module = $1 AND route = $2 AND active"
        ))
        .bind(&input.module)
        .bind(&input.route)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut taken = false;
        for other in &others {
            if open_secret(ctx.kernel, other)
                .await?
                .is_some_and(|s| s.expose() == secret.as_str())
            {
                taken = true;
            }
        }
        if taken {
            return Err(Error::field(
                "secret",
                "is already used by another binding of this route; choose another, or omit it \
                 to have one made",
            ));
        }
        let id = new_id();
        let sealed = ctx
            .kernel
            .secrets()
            .seal(
                &secret_context(id, input.company_id),
                &Secret::new(secret.clone()),
            )
            .await?;
        sqlx::query(
            "INSERT INTO module_route_binding (id, module, route, company_id, run_as,
                 secret_sealed, scopes, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(id)
        .bind(&input.module)
        .bind(&input.route)
        .bind(input.company_id)
        .bind(input.run_as)
        .bind(&sealed)
        .bind(ctx.actor.scopes.as_ref().map(|scopes| json!(scopes)))
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("module_route_binding", id);
        let binding = load(ctx, id).await?;
        Ok(Bound { binding, secret })
    }
}

async fn load(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Binding> {
    let keyed: Option<Keyed> = sqlx::query_as(&format!("{BINDING} WHERE id = $1"))
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    keyed
        .map(|k| k.binding)
        .ok_or_else(|| Error::not_found("module_route_binding"))
}

/// May the caller manage this binding: for its company, or for all.
fn may_manage(ctx: &Ctx<'_>, binding: &Binding) -> Result<()> {
    let allowed = match binding.company_id {
        Some(company) => ctx.require(MANAGE, company).is_ok(),
        None => ctx.actor.require_global(MANAGE).is_ok(),
    };
    if allowed {
        Ok(())
    } else {
        // As for one that does not exist: no oracle.
        Err(Error::not_found("module_route_binding"))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UnbindInput {
    /// The binding.
    id: Uuid,
}

struct Unbind;

#[async_trait]
impl Command for Unbind {
    type Input = UnbindInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "module_route.unbind",
            "Remove a binding of a signature route: its secret verifies nothing from now on. \
             Takes module_route:manage for its company.",
        )
        .permission(MANAGE)
        .label("Unbind route")
        .resource("module_route_binding")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UnbindInput) -> Result<Value> {
        let binding = load(ctx, input.id).await?;
        may_manage(ctx, &binding)?;
        sqlx::query("DELETE FROM module_route_binding WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("module_route_binding", input.id);
        Ok(json!({ "id": input.id, "removed": true }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only this module's.
    module: Option<String>,
}

/// The routes, and the bindings the caller may see.
#[derive(Debug, Serialize, JsonSchema)]
struct Listed {
    routes: Vec<RouteMeta>,
    /// Without their secrets.
    bindings: Vec<Binding>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Listed;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "module_route.list",
            "The routes modules answer under /ext/<module>, and the bindings of signature \
             routes for the companies you hold module_route:manage for, without their \
             secrets.",
        )
        .permission(MANAGE)
        .resource("module_route_binding")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Listed> {
        let registry = ctx.kernel.registry();
        let routes = registry
            .routes()
            .filter(|(m, _)| input.module.as_deref().is_none_or(|wanted| wanted == *m))
            .map(|(m, r)| r.meta(m))
            .collect();
        let keyed: Vec<Keyed> = sqlx::query_as(&format!(
            "{BINDING} WHERE $1::text IS NULL OR module = $1 ORDER BY module, route, created_at"
        ))
        .bind(&input.module)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let bindings = keyed
            .into_iter()
            .map(|k| k.binding)
            .filter(|b| may_manage(ctx, b).is_ok())
            .collect();
        Ok(Listed { routes, bindings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_is_rfc_4231() {
        // RFC 4231, test cases 1 and 2.
        assert_eq!(
            to_hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            to_hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // A key longer than a block is hashed first (test case 6).
        assert_eq!(
            to_hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn a_path_matches_with_its_parameters() {
        struct Nothing;
        #[async_trait]
        impl RouteHandler for Nothing {
            async fn handle(&self, _: RouteCall) -> Result<RouteResponse> {
                Ok(RouteResponse::status(204))
            }
        }
        let route = RouteSpec::new(
            "reading",
            Method::Post,
            "/device/{id}/reading",
            "x",
            Nothing,
        );
        assert!(route.check().is_ok());
        assert_eq!(
            route.matches("/device/a7/reading").unwrap()["id"],
            "a7".to_owned()
        );
        assert!(route.matches("/device/a7").is_none());
        assert!(route.matches("/device/a7/other").is_none());
        let bad = RouteSpec::new("bad", Method::Get, "/a/../b", "x", Nothing);
        assert!(bad.check().is_err());
    }

    #[test]
    fn a_signature_verifies_only_with_its_secret() {
        let body = br#"{"paid":true}"#.to_vec();
        let signature = to_hex(&hmac_sha256(b"the-secret", &body));
        let request = |header: &str| RouteRequest {
            method: Method::Post,
            path: "/callback".into(),
            uri: "/ext/probe/callback".into(),
            params: BTreeMap::new(),
            query: vec![],
            headers: vec![("x-signature".into(), header.into())],
            body: body.clone(),
            address: None,
        };
        let plain = HmacSha256::new("X-Signature");
        assert!(plain.verify(&request(&signature), b"the-secret"));
        assert!(plain.verify(&request(&signature.to_uppercase()), b"the-secret"));
        assert!(!plain.verify(&request(&signature), b"another-secret"));
        assert!(!plain.verify(&request("zz"), b"the-secret"));
        let prefixed = HmacSha256::new("x-signature").prefixed("sha256=");
        assert!(prefixed.verify(&request(&format!("sha256={signature}")), b"the-secret"));
        assert!(!prefixed.verify(&request(&signature), b"the-secret"));
    }

    fn nothing(name: &str, path: &str) -> RouteSpec {
        struct Nothing;
        #[async_trait]
        impl RouteHandler for Nothing {
            async fn handle(&self, _: RouteCall) -> Result<RouteResponse> {
                Ok(RouteResponse::status(204))
            }
        }
        RouteSpec::new(name, Method::Post, path, "x", Nothing)
    }

    #[test]
    fn paths_that_one_request_could_match_overlap() {
        let x = nothing("x", "/a/{x}");
        assert!(x.overlaps(&nothing("y", "/a/{y}")));
        assert!(x.overlaps(&nothing("fixed", "/a/fixed")));
        assert!(nothing("fixed", "/a/fixed").overlaps(&x));
        assert!(!x.overlaps(&nothing("b", "/b/{x}")));
        assert!(!x.overlaps(&nothing("deeper", "/a/{x}/more")));
        assert!(!nothing("one", "/a/one").overlaps(&nothing("two", "/a/two")));
    }

    #[test]
    fn a_timestamped_signature_covers_time_method_path_query_and_body() {
        let body = br#"{"paid":true}"#.to_vec();
        let at = Utc::now().timestamp().to_string();
        let uri = "/ext/probe/paid/r1?company_id=x";
        let sign = |time: &str, uri: &str, body: &[u8]| {
            let mut message = format!("{time}.POST.{uri}.").into_bytes();
            message.extend_from_slice(body);
            to_hex(&hmac_sha256(b"the-secret", &message))
        };
        let request = |time: &str, uri: &str, signature: &str| RouteRequest {
            method: Method::Post,
            path: "/paid/r1".into(),
            uri: uri.into(),
            params: BTreeMap::new(),
            query: vec![],
            headers: vec![
                ("x-signature".into(), signature.into()),
                ("x-timestamp".into(), time.into()),
            ],
            body: body.clone(),
            address: None,
        };
        let verifier =
            HmacSha256::new("X-Signature").timestamped("X-Timestamp", Duration::from_secs(60));
        let good = request(&at, uri, &sign(&at, uri, &body));
        assert!(verifier.verify(&good, b"the-secret"));
        assert_eq!(verifier.tolerance(), Duration::from_secs(60));
        let fresh = verifier.freshness(&good).unwrap();
        assert!(is_fresh(fresh.at, verifier.tolerance()));
        assert_eq!(fresh.nonce, from_hex(&sign(&at, uri, &body)).unwrap());
        // Another path, query or time does not verify with that signature.
        let signature = sign(&at, uri, &body);
        assert!(!verifier.verify(
            &request(&at, "/ext/probe/paid/r2?company_id=x", &signature),
            b"the-secret"
        ));
        assert!(!verifier.verify(
            &request(&at, "/ext/probe/paid/r1", &signature),
            b"the-secret"
        ));
        let later = (Utc::now().timestamp() + 1).to_string();
        assert!(!verifier.verify(&request(&later, uri, &signature), b"the-secret"));
        // The body alone does not verify in this mode.
        let body_only = to_hex(&hmac_sha256(b"the-secret", &body));
        assert!(!verifier.verify(&request(&at, uri, &body_only), b"the-secret"));
        // An old time is stale, however well signed.
        let old = (Utc::now().timestamp() - 3600).to_string();
        let stale = request(&old, uri, &sign(&old, uri, &body));
        assert!(verifier.verify(&stale, b"the-secret"));
        assert!(!is_fresh(
            verifier.freshness(&stale).unwrap().at,
            verifier.tolerance()
        ));
        // Without a time it is stale too; the body-only kind has no freshness.
        let mut untimed = good.clone();
        untimed.headers.retain(|(n, _)| n != "x-timestamp");
        assert!(!is_fresh(
            verifier.freshness(&untimed).unwrap().at,
            verifier.tolerance()
        ));
        assert!(HmacSha256::new("x-signature").freshness(&good).is_none());
    }
}
