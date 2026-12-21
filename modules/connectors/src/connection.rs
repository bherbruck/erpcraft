//! Connections and their actions.
//!
//! A connection is one other system as a company reaches it: its address,
//! how it signs in, who looks after it, whether it is on, how many requests
//! it takes a minute, and its health. Its credential (a password, a token,
//! a key, an OAuth2 client secret) is set apart with
//! `connection.set_secret`, sealed by the kernel's secret store, and never
//! returned.
//!
//! An action is a request the connection can make, defined as data (see
//! [`crate::template`]).

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use erpcraft_kernel::secret::{Secret, SecretContext};
use erpcraft_kernel::wire::Mapping;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, Uuid, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::http::{self, Auth};
use crate::template;
use crate::{CALL, MANAGE, READ, State};

/// Where a connection's credential is sealed: its company, this table and
/// column, its id.
pub fn secret_context(company: Uuid, connection: Uuid) -> SecretContext {
    SecretContext::new(Some(company), "connector_secret", "sealed", connection)
}

/// How a connection signs in, with what is not secret. The secret itself
/// is set with `connection.set_secret`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AuthSpec {
    /// No sign-in.
    None,
    /// HTTP basic sign-in; the secret is the password.
    Basic {
        /// The user name.
        username: String,
    },
    /// A bearer token; the secret is the token.
    Bearer,
    /// A key in a header or a query parameter; the secret is the key.
    ApiKey {
        /// The header it is sent in; `X-Api-Key` when neither this nor
        /// `query` is given.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        header: Option<String>,
        /// The query parameter it is sent in, instead of a header.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
    },
    /// OAuth2 with the client-credentials grant; the secret is the client
    /// secret. The access token is fetched when needed and kept until
    /// shortly before it runs out.
    Oauth2ClientCredentials {
        /// Where tokens are asked for; checked as the base URL is.
        token_url: String,
        /// The client's id.
        client_id: String,
        /// The scope asked for, if the system wants one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        /// Send the client's id and secret in the form instead of as basic
        /// sign-in.
        #[serde(default)]
        credentials_in_body: bool,
    },
}

impl AuthSpec {
    fn kind(&self) -> &'static str {
        match self {
            AuthSpec::None => "none",
            AuthSpec::Basic { .. } => "basic",
            AuthSpec::Bearer => "bearer",
            AuthSpec::ApiKey { .. } => "api_key",
            AuthSpec::Oauth2ClientCredentials { .. } => "oauth2_client_credentials",
        }
    }

    /// The settings column: everything but the kind.
    fn settings(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_default();
        if let Some(map) = value.as_object_mut() {
            map.remove("kind");
        }
        value
    }

    fn stored(kind: &str, settings: &Value) -> Result<AuthSpec> {
        let mut value = settings.clone();
        if let Some(map) = value.as_object_mut() {
            map.insert("kind".into(), json!(kind));
        }
        serde_json::from_value(value).map_err(Error::internal)
    }

    pub fn to_auth(&self) -> Auth {
        match self.clone() {
            AuthSpec::None => Auth::None,
            AuthSpec::Basic { username } => Auth::Basic { username },
            AuthSpec::Bearer => Auth::Bearer,
            AuthSpec::ApiKey { header, query } => Auth::ApiKey { header, query },
            AuthSpec::Oauth2ClientCredentials {
                token_url,
                client_id,
                scope,
                credentials_in_body,
            } => Auth::OAuth2 {
                token_url,
                client_id,
                scope,
                in_body: credentials_in_body,
            },
        }
    }

    async fn check(&self, state: &State, ctx: &Ctx<'_>) -> Result<()> {
        let text = |field: &str, value: &str| -> Result<()> {
            if value.trim().is_empty() || value.len() > 500 || value.contains(['\r', '\n']) {
                return Err(Error::field(
                    "auth",
                    format!("{field} must be given, on one line, at most 500 characters"),
                ));
            }
            Ok(())
        };
        match self {
            AuthSpec::None | AuthSpec::Bearer => Ok(()),
            AuthSpec::Basic { username } => {
                text("username", username)?;
                if username.contains(':') {
                    return Err(Error::field("auth", "username cannot hold ':'"));
                }
                Ok(())
            }
            AuthSpec::ApiKey { header, query } => match (header, query) {
                (Some(_), Some(_)) => Err(Error::field(
                    "auth",
                    "give the key's header or its query parameter, not both",
                )),
                (Some(name), None) => {
                    let valid = !name.is_empty()
                        && name.len() <= 100
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
                    if valid {
                        Ok(())
                    } else {
                        Err(Error::field(
                            "auth",
                            format!("'{name}' is not a header name"),
                        ))
                    }
                }
                (None, Some(name)) => text("query", name),
                (None, None) => Ok(()),
            },
            AuthSpec::Oauth2ClientCredentials {
                token_url,
                client_id,
                scope,
                ..
            } => {
                text("client_id", client_id)?;
                if let Some(scope) = scope {
                    text("scope", scope)?;
                }
                let policy = state.http.policy(ctx.kernel).await?;
                http::check_target(token_url, &policy)
                    .await
                    .map_err(|e| Error::field("auth", format!("token_url: {e}")))?;
                Ok(())
            }
        }
    }
}

/// A connection as it is stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Stored {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub system: String,
    pub base_url: String,
    pub auth_kind: String,
    pub auth_settings: Value,
    pub owner_id: Option<Uuid>,
    pub call_permission: Option<String>,
    pub active: bool,
    pub rate_limit_per_minute: Option<i32>,
    pub failure_threshold: i32,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub consecutive_failures: i32,
    pub failing_since: Option<DateTime<Utc>>,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub test_double: bool,
    pub has_secret: bool,
}

pub const COLUMNS: &str = "c.id, c.company_id, c.code, c.system, c.base_url, c.auth_kind, \
    c.auth_settings, c.owner_id, c.call_permission, c.active, c.rate_limit_per_minute, \
    c.failure_threshold, c.last_success_at, c.last_failure_at, c.last_error, \
    c.consecutive_failures, c.failing_since, c.created_by, c.created_at, c.updated_at, \
    c.test_double, EXISTS (SELECT 1 FROM connector_secret s WHERE s.connection_id = c.id) AS has_secret";

impl Stored {
    pub fn auth(&self) -> Result<AuthSpec> {
        AuthSpec::stored(&self.auth_kind, &self.auth_settings)
    }

    /// Refuse unless the actor may run its actions: connector:call, and
    /// the connection's own permission if it names one.
    pub fn require_call(&self, ctx: &Ctx<'_>) -> Result<()> {
        ctx.require(CALL, self.company_id)?;
        if let Some(permission) = &self.call_permission {
            ctx.require(permission, self.company_id)?;
        }
        Ok(())
    }
}

/// A connection, as its commands return it. The credential never is: only
/// whether one is set.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ConnectionView {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    /// What the other system is.
    pub system: String,
    pub base_url: String,
    pub auth: AuthSpec,
    /// A credential is set.
    pub has_secret: bool,
    pub owner_id: Option<Uuid>,
    /// A permission a caller needs besides connector:call.
    pub call_permission: Option<String>,
    pub active: bool,
    pub rate_limit_per_minute: Option<i32>,
    pub failure_threshold: i32,
    pub health: HealthView,
    /// A test double: nothing is sent; each call is answered from its
    /// action's example.
    pub test_double: bool,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// How a connection is doing.
#[derive(Debug, Serialize, JsonSchema)]
pub struct HealthView {
    /// `ok`, `failing`, or `unknown` before any call finished.
    pub state: String,
    pub last_success_at: Option<DateTime<Utc>>,
    pub last_failure_at: Option<DateTime<Utc>>,
    /// The last failure, in plain words.
    pub last_error: Option<String>,
    /// Failed attempts since the last success.
    pub consecutive_failures: i32,
    /// When it started failing, while it is.
    pub failing_since: Option<DateTime<Utc>>,
}

impl Stored {
    pub fn health(&self) -> HealthView {
        let state = if self.failing_since.is_some() {
            "failing"
        } else if self.last_success_at.is_none() && self.last_failure_at.is_none() {
            "unknown"
        } else {
            "ok"
        };
        HealthView {
            state: state.into(),
            last_success_at: self.last_success_at,
            last_failure_at: self.last_failure_at,
            last_error: self.last_error.clone(),
            consecutive_failures: self.consecutive_failures,
            failing_since: self.failing_since,
        }
    }

    pub fn view(&self) -> Result<ConnectionView> {
        Ok(ConnectionView {
            id: self.id,
            company_id: self.company_id,
            code: self.code.clone(),
            system: self.system.clone(),
            base_url: self.base_url.clone(),
            auth: self.auth()?,
            has_secret: self.has_secret,
            owner_id: self.owner_id,
            call_permission: self.call_permission.clone(),
            active: self.active,
            rate_limit_per_minute: self.rate_limit_per_minute,
            failure_threshold: self.failure_threshold,
            health: self.health(),
            test_double: self.test_double,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

/// Load a connection the actor may use with one of `permissions` in its
/// company; one it may not is not found, as one that does not exist.
pub async fn visible(
    ctx: &mut Ctx<'_>,
    id: Uuid,
    permissions: &[&str],
    lock: bool,
) -> Result<Stored> {
    let stored: Option<Stored> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM connector_connection c WHERE c.id = $1{}",
        if lock { " FOR NO KEY UPDATE" } else { "" }
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    match stored {
        Some(c) if permissions.iter().any(|p| ctx.actor.can(p, c.company_id)) => Ok(c),
        _ => Err(Error::not_found("connection")),
    }
}

pub(crate) async fn reload(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Stored> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM connector_connection c WHERE c.id = $1"
    ))
    .bind(id)
    .fetch_one(&mut *ctx.conn)
    .await?)
}

fn check_code(code: &str) -> Result<()> {
    let valid = !code.is_empty()
        && code.len() <= 64
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    if valid {
        Ok(())
    } else {
        Err(Error::field(
            "code",
            "use lowercase letters, digits, '-' and '_', at most 64",
        ))
    }
}

fn check_system(system: &str) -> Result<()> {
    if system.trim().is_empty() || system.len() > 200 {
        return Err(Error::field(
            "system",
            "must be given, at most 200 characters",
        ));
    }
    Ok(())
}

fn check_permission(permission: &str) -> Result<()> {
    let ident = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    match permission.split_once(':') {
        Some((resource, action)) if ident(resource) && ident(action) => Ok(()),
        _ => Err(Error::field(
            "call_permission",
            "must be a permission such as connector:call_carrier",
        )),
    }
}

fn check_numbers(rate: Option<i32>, threshold: Option<i32>) -> Result<()> {
    if rate.is_some_and(|r| !(1..=100_000).contains(&r)) {
        return Err(Error::field(
            "rate_limit_per_minute",
            "must be from 1 to 100000",
        ));
    }
    if threshold.is_some_and(|t| !(1..=1000).contains(&t)) {
        return Err(Error::field("failure_threshold", "must be from 1 to 1000"));
    }
    Ok(())
}

/// Check a base address. A test double's is checked as written only: it is
/// never reached, so where its name leads now is not asked.
pub(crate) async fn check_base_url(
    state: &State,
    ctx: &Ctx<'_>,
    url: &str,
    double: bool,
) -> Result<String> {
    let policy = state.http.policy(ctx.kernel).await?;
    let url = if double {
        http::check_url(url, &policy)
    } else {
        http::check_target(url, &policy).await
    }
    .map_err(|e| Error::field("base_url", e.to_string()))?;
    if url.query().is_some() {
        return Err(Error::field(
            "base_url",
            "cannot have a query; an action's query mapping adds one",
        ));
    }
    Ok(url.to_string())
}

async fn check_owner(ctx: &mut Ctx<'_>, owner: Option<Uuid>) -> Result<()> {
    let Some(owner) = owner else { return Ok(()) };
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM app_user WHERE id = $1 AND kind = 'person')",
    )
    .bind(owner)
    .fetch_one(&mut *ctx.conn)
    .await?;
    if exists {
        Ok(())
    } else {
        Err(Error::field("owner_id", "is not a person"))
    }
}

// ------------------------------------------------------------- create

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateInput {
    /// The company the connection belongs to.
    pub(crate) company_id: Uuid,
    /// Short name, unique in the company: lowercase letters, digits, '-'
    /// and '_'.
    pub(crate) code: String,
    /// What the other system is, in a person's words.
    pub(crate) system: String,
    /// The address every action's path is added to: https, or http to
    /// localhost only. It must lead to an address the egress policy allows.
    pub(crate) base_url: String,
    /// How the connection signs in. The secret is set apart with
    /// `connection.set_secret`.
    pub(crate) auth: AuthSpec,
    /// The person who looks after the connection.
    pub(crate) owner_id: Option<Uuid>,
    /// A permission a caller needs besides connector:call, so that only
    /// some may use this connection.
    pub(crate) call_permission: Option<String>,
    /// Requests sent in any minute, at most. None: no limit.
    pub(crate) rate_limit_per_minute: Option<i32>,
    /// Failed attempts in a row before the connection counts as failing;
    /// 3 when omitted. Refused credentials count at once.
    pub(crate) failure_threshold: Option<i32>,
    /// Whether calls are sent; true when omitted. Calls made while it is
    /// off wait.
    pub(crate) active: Option<bool>,
    /// A test double: nothing is ever sent; each call is answered from its
    /// action's example. For trying a manifest end to end. False when
    /// omitted.
    pub(crate) test_double: Option<bool>,
}

pub struct Create {
    pub state: Arc<State>,
}

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = ConnectionView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.create",
            "Add a connection to another system: its address, how it signs in, who looks \
             after it, and how many requests it takes a minute. The address must lead to a \
             host the installation's egress policy allows; private and local addresses are \
             refused unless the operator's allowlist opens them. Takes connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<ConnectionView> {
        create(&self.state, ctx, input).await?.view()
    }
}

/// Make a connection, checked as `connection.create` does.
pub(crate) async fn create(state: &State, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<Stored> {
    {
        ctx.require(MANAGE, input.company_id)?;
        check_code(&input.code)?;
        check_system(&input.system)?;
        if let Some(permission) = &input.call_permission {
            check_permission(permission)?;
        }
        check_numbers(input.rate_limit_per_minute, input.failure_threshold)?;
        check_owner(ctx, input.owner_id).await?;
        input.auth.check(state, ctx).await?;
        let double = input.test_double.unwrap_or(false);
        let base_url = check_base_url(state, ctx, &input.base_url, double).await?;
        let id = new_id();
        let inserted = sqlx::query(
            "INSERT INTO connector_connection (id, company_id, code, system, base_url, auth_kind,
                 auth_settings, owner_id, call_permission, active, rate_limit_per_minute,
                 failure_threshold, created_by, test_double)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
             ON CONFLICT (company_id, code) DO NOTHING",
        )
        .bind(id)
        .bind(input.company_id)
        .bind(&input.code)
        .bind(input.system.trim())
        .bind(&base_url)
        .bind(input.auth.kind())
        .bind(input.auth.settings())
        .bind(input.owner_id)
        .bind(&input.call_permission)
        .bind(input.active.unwrap_or(true))
        .bind(input.rate_limit_per_minute)
        .bind(input.failure_threshold.unwrap_or(3))
        .bind(ctx.actor.user_id)
        .bind(double)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if inserted == 0 {
            return Err(Error::duplicate(format!(
                "the company has a connection '{}' already",
                input.code
            )));
        }
        ctx.touch("connection", id);
        reload(ctx, id).await
    }
}

// ------------------------------------------------------------- update

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateInput {
    /// The connection.
    id: Uuid,
    /// What the other system is.
    system: Option<String>,
    /// A new base address, checked as when the connection was made.
    base_url: Option<String>,
    /// A new way of signing in. The stored secret stays only while the
    /// kind and where the credential is sent stay the same; see
    /// `secret_removed` in the output.
    auth: Option<AuthSpec>,
    /// The person who looks after it.
    owner_id: Option<Uuid>,
    /// A permission a caller needs besides connector:call; an empty text
    /// removes it.
    call_permission: Option<String>,
    /// Requests sent in any minute, at most; 0 removes the limit.
    rate_limit_per_minute: Option<i32>,
    /// Failed attempts in a row before it counts as failing.
    failure_threshold: Option<i32>,
    /// Whether calls are sent.
    active: Option<bool>,
    /// Whether it is a test double (nothing sent, calls answered from the
    /// actions' examples). Turning it off checks the base address as a new
    /// one is checked.
    test_double: Option<bool>,
}

pub struct Update {
    pub state: Arc<State>,
}

/// What `connection.update` returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Updated {
    #[serde(flatten)]
    pub connection: ConnectionView,
    /// The stored credential was removed, because the change would send it
    /// somewhere else or use it differently: the base URL's or the token
    /// URL's origin (scheme, host and port), the sign-in's kind, or where
    /// the credential goes (the API key's header or query parameter, the
    /// client secret in the form or as basic sign-in). Set it again with
    /// connection.set_secret; calls fail until then.
    pub secret_removed: bool,
}

/// What the stored credential is bound to: whoever controls these may
/// receive it. A change to any of them removes the credential, so that
/// whoever can edit a connection cannot redirect a credential someone else
/// set.
#[derive(Debug, PartialEq)]
struct CredentialBinding {
    origin: String,
    kind: &'static str,
    placement: Value,
}

fn origin(url: &str) -> String {
    url::Url::parse(url)
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|_| url.to_owned())
}

fn credential_binding(base_url: &str, auth: &AuthSpec) -> CredentialBinding {
    let placement = match auth {
        AuthSpec::None | AuthSpec::Bearer | AuthSpec::Basic { .. } => Value::Null,
        AuthSpec::ApiKey { header, query } => json!({
            "header": header.as_deref().map(str::to_ascii_lowercase),
            "query": query,
        }),
        AuthSpec::Oauth2ClientCredentials {
            token_url,
            credentials_in_body,
            ..
        } => json!({ "token_origin": origin(token_url), "in_body": credentials_in_body }),
    };
    CredentialBinding {
        origin: origin(base_url),
        kind: auth.kind(),
        placement,
    }
}

#[async_trait]
impl Command for Update {
    type Input = UpdateInput;
    type Output = Updated;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.update",
            "Change a connection: what it is, its address, its sign-in, its owner, its \
             permission, its rate limit, or turn it off (its calls wait) and on. A change of \
             the address's or the token URL's origin, of the sign-in's kind, or of where the \
             credential is sent removes the stored credential (secret_removed): set it again \
             with connection.set_secret. Takes connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateInput) -> Result<Updated> {
        let old = visible(ctx, input.id, &[MANAGE, READ, CALL], true).await?;
        ctx.require(MANAGE, old.company_id)?;
        ctx.touch("connection", old.id);
        if let Some(system) = &input.system {
            check_system(system)?;
        }
        let call_permission = match input.call_permission.as_deref() {
            Some("") => None,
            Some(permission) => {
                check_permission(permission)?;
                Some(permission.to_owned())
            }
            None => old.call_permission.clone(),
        };
        let rate = match input.rate_limit_per_minute {
            Some(0) => None,
            Some(rate) => Some(rate),
            None => old.rate_limit_per_minute,
        };
        check_numbers(rate, input.failure_threshold)?;
        check_owner(ctx, input.owner_id).await?;
        let auth = match input.auth {
            Some(auth) => {
                auth.check(&self.state, ctx).await?;
                auth
            }
            None => old.auth()?,
        };
        let double = input.test_double.unwrap_or(old.test_double);
        let base_url = match &input.base_url {
            Some(url) => check_base_url(&self.state, ctx, url, double).await?,
            None if old.test_double && !double => {
                check_base_url(&self.state, ctx, &old.base_url, false).await?
            }
            None => old.base_url.clone(),
        };
        sqlx::query(
            "UPDATE connector_connection SET system = $2, base_url = $3, auth_kind = $4,
                 auth_settings = $5, owner_id = $6, call_permission = $7,
                 rate_limit_per_minute = $8, failure_threshold = $9, active = $10,
                 test_double = $11, updated_at = now()
             WHERE id = $1",
        )
        .bind(old.id)
        .bind(
            input
                .system
                .as_deref()
                .map(str::trim)
                .unwrap_or(&old.system),
        )
        .bind(&base_url)
        .bind(auth.kind())
        .bind(auth.settings())
        .bind(input.owner_id.or(old.owner_id))
        .bind(call_permission)
        .bind(rate)
        .bind(input.failure_threshold.unwrap_or(old.failure_threshold))
        .bind(input.active.unwrap_or(old.active))
        .bind(double)
        .execute(&mut *ctx.conn)
        .await?;
        let mut secret_removed = false;
        if credential_binding(&base_url, &auth) != credential_binding(&old.base_url, &old.auth()?) {
            secret_removed = sqlx::query("DELETE FROM connector_secret WHERE connection_id = $1")
                .bind(old.id)
                .execute(&mut *ctx.conn)
                .await?
                .rows_affected()
                > 0;
        }
        self.state.http.forget_token(old.id);
        Ok(Updated {
            connection: reload(ctx, old.id).await?.view()?,
            secret_removed,
        })
    }
}

// --------------------------------------------------------- set_secret

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetSecretInput {
    /// The connection.
    id: Uuid,
    /// The password, token, key or client secret, as the sign-in's kind
    /// needs. Sealed when stored; never returned.
    #[schemars(extend("writeOnly" = true))]
    secret: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SecretSet {
    pub id: Uuid,
    pub has_secret: bool,
    /// Calls that had failed because the credentials were refused, now
    /// waiting to be sent again.
    pub requeued: i64,
}

pub struct SetSecret {
    pub state: Arc<State>,
}

#[async_trait]
impl Command for SetSecret {
    type Input = SetSecretInput;
    type Output = SecretSet;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.set_secret",
            "Set or replace a connection's credential: the password, token, key or client \
             secret its sign-in needs. It is sealed by the server's secret store and never \
             returned; neither the audit log nor events hold it. Calls that failed because the \
             old credentials were refused are sent again. Takes connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetSecretInput) -> Result<SecretSet> {
        let connection = visible(ctx, input.id, &[MANAGE, READ, CALL], true).await?;
        ctx.require(MANAGE, connection.company_id)?;
        ctx.touch("connection", connection.id);
        if input.secret.is_empty() || input.secret.len() > 8192 {
            return Err(Error::field("secret", "must be given, at most 8192 bytes"));
        }
        if input.secret.contains(['\r', '\n']) {
            return Err(Error::field("secret", "cannot hold a line break"));
        }
        let sealed = ctx
            .kernel
            .secrets()
            .seal(
                &secret_context(connection.company_id, connection.id),
                &Secret::new(input.secret),
            )
            .await?;
        sqlx::query(
            "INSERT INTO connector_secret (connection_id, sealed, updated_by)
             VALUES ($1, $2, $3)
             ON CONFLICT (connection_id) DO UPDATE
                 SET sealed = EXCLUDED.sealed, updated_by = EXCLUDED.updated_by,
                     updated_at = now()",
        )
        .bind(connection.id)
        .bind(&sealed)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        let requeued = sqlx::query(
            "UPDATE connector_call SET status = 'queued', next_attempt_at = now(), error = NULL,
                 error_kind = NULL, status_code = NULL, finished_at = NULL
             WHERE connection_id = $1 AND status = 'failed' AND error_kind = 'credentials'",
        )
        .bind(connection.id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected() as i64;
        self.state.http.forget_token(connection.id);
        Ok(SecretSet {
            id: connection.id,
            has_secret: true,
            requeued,
        })
    }
}

// --------------------------------------------------------------- read

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListInput {
    /// The company whose connections to list.
    company_id: Uuid,
    /// Only those failing now.
    #[serde(default)]
    failing_only: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Connections {
    pub rows: Vec<ConnectionView>,
}

pub struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Connections;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "connection.list",
            "A company's connections with their health, by code. Takes connector:read, \
             connector:call or connector:manage for the company.",
        )
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Connections> {
        if ![READ, CALL, MANAGE]
            .iter()
            .any(|p| ctx.actor.can(p, input.company_id))
        {
            return Err(Error::forbidden(format!(
                "listing connections takes {READ} for the company"
            )));
        }
        let rows: Vec<Stored> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM connector_connection c
             WHERE c.company_id = $1 AND (NOT $2 OR c.failing_since IS NOT NULL)
             ORDER BY c.code"
        ))
        .bind(input.company_id)
        .bind(input.failing_only)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Connections {
            rows: rows.iter().map(Stored::view).collect::<Result<_>>()?,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdInput {
    /// The connection.
    pub id: Uuid,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ConnectionDetail {
    #[serde(flatten)]
    pub connection: ConnectionView,
    /// Its actions, by name.
    pub actions: Vec<ActionView>,
}

pub struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = ConnectionDetail;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "connection.get",
            "One connection with its actions and health; never its credential. Takes \
             connector:read, connector:call or connector:manage for its company.",
        )
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<ConnectionDetail> {
        let connection = visible(ctx, input.id, &[READ, CALL, MANAGE], false).await?;
        let actions: Vec<ActionRow> =
            sqlx::query_as("SELECT * FROM connector_action WHERE connection_id = $1 ORDER BY name")
                .bind(connection.id)
                .fetch_all(&mut *ctx.conn)
                .await?;
        Ok(ConnectionDetail {
            connection: connection.view()?,
            actions: actions.into_iter().map(ActionRow::view).collect(),
        })
    }
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct HealthDetail {
    pub connection_id: Uuid,
    pub code: String,
    pub system: String,
    pub active: bool,
    #[serde(flatten)]
    pub health: HealthView,
    /// Calls waiting to be sent, or to be tried again.
    pub waiting: i64,
    /// Calls that failed for good in the last 24 hours.
    pub failed_last_day: i64,
}

pub struct Health;

#[async_trait]
impl Command for Health {
    type Input = IdInput;
    type Output = HealthDetail;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "connection.health",
            "How a connection is doing: its last success, its last error in plain words, \
             failed attempts since the last success, since when it is failing, and how many \
             calls wait. Takes connector:read, connector:call or connector:manage for its \
             company.",
        )
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<HealthDetail> {
        let connection = visible(ctx, input.id, &[READ, CALL, MANAGE], false).await?;
        let (waiting, failed_last_day): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE status IN ('queued', 'retrying', 'sending')),
                    count(*) FILTER (WHERE status = 'failed'
                                     AND finished_at > now() - interval '1 day')
             FROM connector_call WHERE connection_id = $1",
        )
        .bind(connection.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(HealthDetail {
            connection_id: connection.id,
            code: connection.code.clone(),
            system: connection.system.clone(),
            active: connection.active,
            health: connection.health(),
            waiting,
            failed_last_day,
        })
    }
}

// ------------------------------------------------------------ actions

/// An action as it is stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ActionRow {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub method: String,
    pub path: String,
    pub headers: Value,
    pub query: Value,
    pub body: Option<Value>,
    pub response: Option<Value>,
    pub timeout_seconds: i32,
    pub max_attempts: i32,
    pub idempotency_header: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub inline: bool,
    pub example: Option<Value>,
}

/// An action, as its commands return it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ActionView {
    pub id: Uuid,
    pub connection_id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub query: Mapping,
    pub body: Option<Mapping>,
    pub response: Option<Mapping>,
    pub timeout_seconds: i32,
    pub max_attempts: i32,
    pub idempotency_header: Option<String>,
    /// Whether a failed attempt is tried again by itself: for methods that
    /// are safe to repeat, or with an idempotency header.
    pub retried: bool,
    /// connection.call answers it in the command, instead of queueing it.
    pub inline: bool,
    /// What a test double answers: `{status, body, headers}`.
    pub example: Option<Value>,
}

/// Whether a method may be sent again without doing twice what it does.
pub fn idempotent(method: &str) -> bool {
    matches!(method, "GET" | "HEAD" | "PUT" | "DELETE")
}

impl ActionRow {
    pub fn headers(&self) -> BTreeMap<String, String> {
        serde_json::from_value(self.headers.clone()).unwrap_or_default()
    }

    pub fn query(&self) -> Mapping {
        serde_json::from_value(self.query.clone()).unwrap_or_default()
    }

    pub fn body(&self) -> Option<Mapping> {
        self.body
            .clone()
            .and_then(|b| serde_json::from_value(b).ok())
    }

    pub fn response(&self) -> Option<Mapping> {
        self.response
            .clone()
            .and_then(|b| serde_json::from_value(b).ok())
    }

    pub fn retried(&self) -> bool {
        idempotent(&self.method) || self.idempotency_header.is_some()
    }

    pub fn view(self) -> ActionView {
        ActionView {
            headers: self.headers(),
            query: self.query(),
            body: self.body(),
            response: self.response(),
            retried: self.retried(),
            id: self.id,
            connection_id: self.connection_id,
            name: self.name,
            description: self.description,
            method: self.method,
            path: self.path,
            timeout_seconds: self.timeout_seconds,
            max_attempts: self.max_attempts,
            idempotency_header: self.idempotency_header,
            inline: self.inline,
            example: self.example,
        }
    }
}

/// An HTTP method an action may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub(crate) fn parse(method: &str) -> Option<Method> {
        Some(match method {
            "GET" => Method::Get,
            "HEAD" => Method::Head,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "PATCH" => Method::Patch,
            "DELETE" => Method::Delete,
            _ => return None,
        })
    }

    fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }
}

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetActionInput {
    /// The connection.
    pub(crate) id: Uuid,
    /// The action's name, unique on the connection: lowercase letters,
    /// digits and '_'. An action of that name is replaced.
    pub(crate) name: String,
    /// What the action does, for whoever picks it.
    pub(crate) description: Option<String>,
    /// The HTTP method.
    pub(crate) method: Method,
    /// Added to the base URL. `{field}` is replaced by the input's field,
    /// percent-encoded: `/orders/{order_number}/labels`.
    pub(crate) path: String,
    /// Headers to send, by name, each a template as the path is (not
    /// encoded). Sign-in headers are set by the connection.
    #[serde(default)]
    pub(crate) headers: BTreeMap<String, String>,
    /// Query parameters, by name, from the input: `{from: "input.page"}`
    /// or `{expr: "..."}`. A `from` the input lacks leaves the parameter
    /// out; a list repeats it.
    #[serde(default)]
    pub(crate) query: Mapping,
    /// The JSON body, by field path, from the input, as a wire's mapping
    /// is written. None: no body. Not for GET or HEAD.
    pub(crate) body: Option<Mapping>,
    /// The call's result, by field path, from `response.status`,
    /// `response.body...` and `response.headers...`. None: the response's
    /// body as it came.
    pub(crate) response: Option<Mapping>,
    /// How long an attempt waits for an answer, from 1 to 120 seconds; 30
    /// when omitted.
    pub(crate) timeout_seconds: Option<i32>,
    /// Attempts at most, for an action that is retried; 5 when omitted.
    pub(crate) max_attempts: Option<i32>,
    /// A header the call's id is sent in, for a system that drops a
    /// request it has seen. Then the action is retried whatever its method.
    pub(crate) idempotency_header: Option<String>,
    /// Answer it inline: connection.call sends it in the command and
    /// returns the answer (at most 15 seconds' wait), instead of queueing
    /// it. Only for GET and HEAD, reads that change nothing; a preview
    /// still sends nothing. False when omitted.
    pub(crate) inline: Option<bool>,
    /// What a test double of the connection answers for this action:
    /// `{"status": 200, "body": {...}, "headers": {...}}`.
    pub(crate) example: Option<Value>,
}

pub struct SetAction;

#[async_trait]
impl Command for SetAction {
    type Input = SetActionInput;
    type Output = ActionView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.set_action",
            "Add or replace one of a connection's actions, defined as data: the method, a path \
             template, headers, the query and the JSON body mapped from the call's input, the \
             result mapped from the response, and the timeout. Mappings are written as a \
             wire's are. GET, HEAD, PUT and DELETE are retried after a failure that may pass, \
             with growing waits; POST and PATCH only with an idempotency header. Takes \
             connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetActionInput) -> Result<ActionView> {
        let connection = visible(ctx, input.id, &[MANAGE, READ, CALL], true).await?;
        ctx.require(MANAGE, connection.company_id)?;
        ctx.touch("connection", connection.id);
        Ok(set_action(ctx, &connection, input).await?.view())
    }
}

/// Add or replace an action of `connection`, checked as
/// `connection.set_action` does. The caller has checked the right.
pub(crate) async fn set_action(
    ctx: &mut Ctx<'_>,
    connection: &Stored,
    input: SetActionInput,
) -> Result<ActionRow> {
    {
        let valid_name = !input.name.is_empty()
            && input.name.len() <= 64
            && input
                .name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid_name {
            return Err(Error::field(
                "name",
                "use lowercase letters, digits and '_', at most 64",
            ));
        }
        if input.description.as_ref().is_some_and(|d| d.len() > 2000) {
            return Err(Error::field(
                "description",
                "is longer than 2000 characters",
            ));
        }
        template::check_template("path", &input.path)?;
        if input.path.contains(['?', '#']) {
            return Err(Error::field(
                "path",
                "cannot hold '?' or '#'; the query mapping adds a query",
            ));
        }
        if input.headers.len() > template::MAX_HEADERS {
            return Err(Error::field(
                "headers",
                format!("at most {}", template::MAX_HEADERS),
            ));
        }
        for (name, value) in &input.headers {
            template::check_header_name(name)?;
            template::check_template("headers", value)?;
        }
        if let Some(name) = &input.idempotency_header {
            template::check_header_name(name).map_err(|e| e.with_field("idempotency_header"))?;
        }
        template::check_mapping("query", &input.query, "input")?;
        if let Some(body) = &input.body {
            if matches!(input.method, Method::Get | Method::Head) {
                return Err(Error::field("body", "a GET or HEAD request has no body"));
            }
            template::check_mapping("body", body, "input")?;
        }
        if let Some(response) = &input.response {
            template::check_mapping("response", response, "response")?;
        }
        let timeout = input.timeout_seconds.unwrap_or(30);
        if !(1..=120).contains(&timeout) {
            return Err(Error::field("timeout_seconds", "must be from 1 to 120"));
        }
        let attempts = input.max_attempts.unwrap_or(5);
        if !(1..=20).contains(&attempts) {
            return Err(Error::field("max_attempts", "must be from 1 to 20"));
        }
        let inline = input.inline.unwrap_or(false);
        if inline && !matches!(input.method, Method::Get | Method::Head) {
            return Err(Error::field(
                "inline",
                "only a GET or HEAD action, a read, is answered inline",
            ));
        }
        if let Some(example) = &input.example {
            check_example(example)?;
        }
        let row: ActionRow = sqlx::query_as(
            "INSERT INTO connector_action (id, connection_id, name, description, method, path,
                 headers, query, body, response, timeout_seconds, max_attempts,
                 idempotency_header, inline, example)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
             ON CONFLICT (connection_id, name) DO UPDATE SET
                 description = EXCLUDED.description, method = EXCLUDED.method,
                 path = EXCLUDED.path, headers = EXCLUDED.headers, query = EXCLUDED.query,
                 body = EXCLUDED.body, response = EXCLUDED.response,
                 timeout_seconds = EXCLUDED.timeout_seconds,
                 max_attempts = EXCLUDED.max_attempts,
                 idempotency_header = EXCLUDED.idempotency_header, inline = EXCLUDED.inline,
                 example = EXCLUDED.example, updated_at = now()
             RETURNING *",
        )
        .bind(new_id())
        .bind(connection.id)
        .bind(&input.name)
        .bind(&input.description)
        .bind(input.method.as_str())
        .bind(&input.path)
        .bind(json!(input.headers))
        .bind(json!(input.query))
        .bind(input.body.as_ref().map(|b| json!(b)))
        .bind(input.response.as_ref().map(|r| json!(r)))
        .bind(timeout)
        .bind(attempts)
        .bind(&input.idempotency_header)
        .bind(inline)
        .bind(&input.example)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(row)
    }
}

/// Check what a test double answers: `{status, body, headers}`, a status
/// from 100 to 599, headers as text.
pub(crate) fn check_example(example: &Value) -> Result<()> {
    let Some(map) = example.as_object() else {
        return Err(Error::field("example", "must be an object"));
    };
    for key in map.keys() {
        if !matches!(key.as_str(), "status" | "body" | "headers") {
            return Err(Error::field(
                "example",
                format!("'{key}' is not one of status, body, headers"),
            ));
        }
    }
    if let Some(status) = map.get("status")
        && !status.as_u64().is_some_and(|s| (100..=599).contains(&s))
    {
        return Err(Error::field("example", "status must be from 100 to 599"));
    }
    if let Some(headers) = map.get("headers")
        && !headers
            .as_object()
            .is_some_and(|h| h.values().all(Value::is_string))
    {
        return Err(Error::field("example", "headers must be names to text"));
    }
    if example.to_string().len() > 64 * 1024 {
        return Err(Error::field("example", "is larger than 64 KiB"));
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveActionInput {
    /// The connection.
    id: Uuid,
    /// The action's name.
    name: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ActionRemoved {
    pub id: Uuid,
    pub name: String,
}

pub struct RemoveAction;

#[async_trait]
impl Command for RemoveAction {
    type Input = RemoveActionInput;
    type Output = ActionRemoved;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.remove_action",
            "Remove one of a connection's actions. Calls already made keep the request they \
             rendered. Takes connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RemoveActionInput) -> Result<ActionRemoved> {
        let connection = visible(ctx, input.id, &[MANAGE, READ, CALL], true).await?;
        ctx.require(MANAGE, connection.company_id)?;
        ctx.touch("connection", connection.id);
        let removed =
            sqlx::query("DELETE FROM connector_action WHERE connection_id = $1 AND name = $2")
                .bind(connection.id)
                .bind(&input.name)
                .execute(&mut *ctx.conn)
                .await?
                .rows_affected();
        if removed == 0 {
            return Err(Error::not_found("action"));
        }
        Ok(ActionRemoved {
            id: connection.id,
            name: input.name,
        })
    }
}
