//! The HTTP side: where a connection may point, the client that checks it
//! again on every request, sign-in, and what went wrong in plain words.
//!
//! A connection's address is checked as a webhook's is: https (http only to
//! this machine), no credentials in it, and only addresses the
//! installation's egress policy allows (`erpcraft_kernel::egress`). Private
//! and loopback addresses are refused unless the operator's allowlist opens
//! them, or this module's switch for development ([`ALLOW_PRIVATE`]). The
//! check is made when the connection is saved, and again inside the HTTP
//! client's name lookup for every request, so a name cannot pass with one
//! address and be reached at another. Redirects are not followed.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use erpcraft_kernel::egress::{Entry, Policy};
use erpcraft_kernel::secret::Secret;
use erpcraft_kernel::{Error, Kernel, Result, Uuid};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::{Map, Value};
use url::Url;

/// Set to `1` to let connections reach private and local addresses, for
/// development.
pub const ALLOW_PRIVATE: &str = "ERPCRAFT_CONNECTORS_ALLOW_PRIVATE";
/// The most of a response that is read; the rest is not.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// How much of a response's body an error quotes.
const QUOTE: usize = 200;

/// Refused the same way whatever the reason, so whoever may save a
/// connection cannot map the inside of the network by the answers.
fn refuse(host: &str, reason: &str) -> Error {
    tracing::warn!(host, reason, "a connection URL was refused");
    Error::validation(
        "the URL does not lead to a public address, or to one the installation's egress \
         allowlist allows",
    )
}

/// Check what the URL alone tells: https (http only to this machine), no
/// credentials in it, no literal address the policy refuses, no fragment.
pub fn check_url(url: &str, policy: &Policy) -> Result<Url> {
    let url = Url::parse(url.trim())
        .map_err(|e| Error::validation(format!("the URL is not valid: {e}")))?;
    let host = url
        .host()
        .ok_or_else(|| Error::validation("the URL needs a host"))?;
    let local = match &host {
        url::Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    };
    match url.scheme() {
        "https" => {}
        "http" if local => {}
        "http" => {
            return Err(Error::validation(
                "the URL must use https; plain http is accepted only for localhost",
            ));
        }
        _ => return Err(Error::validation("the URL must use https")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::validation(
            "the URL cannot carry a user name or password; set the connection's sign-in instead",
        ));
    }
    if url.fragment().is_some() {
        return Err(Error::validation("the URL cannot have a #fragment"));
    }
    let literal = match host {
        url::Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        url::Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        url::Host::Domain(_) => None,
    };
    match literal {
        Some(ip) if !policy.permits(None, ip) => Err(refuse(&ip.to_string(), "not allowed")),
        _ => Ok(url),
    }
}

async fn lookup(host: &str, policy: &Policy) -> Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = match tokio::net::lookup_host((host, 0)).await {
        Ok(addrs) => addrs.collect(),
        Err(error) => return Err(refuse(host, &format!("the name was not found: {error}"))),
    };
    if addrs.is_empty() {
        return Err(refuse(host, "the name has no address"));
    }
    match addrs.iter().find(|a| !policy.permits(Some(host), a.ip())) {
        Some(addr) => Err(refuse(host, &format!("it leads to {}", addr.ip()))),
        None => Ok(addrs),
    }
}

/// Everything [`check_url`] checks, and where the name leads now.
pub async fn check_target(url: &str, policy: &Policy) -> Result<Url> {
    let url = check_url(url, policy)?;
    if let Some(url::Host::Domain(name)) = url.host() {
        lookup(name, policy).await?;
    }
    Ok(url)
}

/// The client's name lookup: the addresses checked are the ones connected
/// to.
struct Guarded {
    policy: Arc<RwLock<Policy>>,
}

impl Resolve for Guarded {
    fn resolve(&self, name: Name) -> Resolving {
        let policy = self
            .policy
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Box::pin(async move {
            let addrs = lookup(name.as_str(), &policy)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// How a connection signs in, with what is not secret.
#[derive(Debug, Clone)]
pub enum Auth {
    None,
    Basic {
        username: String,
    },
    Bearer,
    ApiKey {
        /// The header it goes in, or the query parameter.
        header: Option<String>,
        query: Option<String>,
    },
    OAuth2 {
        token_url: String,
        client_id: String,
        scope: Option<String>,
        /// Send the client's id and secret in the form (`body`) instead of
        /// as basic sign-in.
        in_body: bool,
    },
}

impl Auth {
    /// Whether it needs the connection's secret.
    pub fn needs_secret(&self) -> bool {
        !matches!(self, Auth::None)
    }
}

/// A request as sent, before sign-in.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Value>,
    pub timeout: Duration,
}

/// What came back.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    /// Lowercase names; a few that tell something.
    pub headers: Map<String, Value>,
    /// JSON when it reads as JSON, else the text, else nothing.
    pub body: Value,
    /// Seconds the other system asked to wait (`Retry-After`).
    pub retry_after: Option<u64>,
}

/// Why a request did not get an answer at all, in plain words.
#[derive(Debug, Clone)]
pub struct Unreached {
    pub reason: String,
    /// Sign-in failed before the request (an OAuth2 token refused).
    pub credentials: bool,
    /// The request itself could not be made (a header value or method an
    /// HTTP client refuses): sending it again would fail the same way, and
    /// it says nothing about the other system's health.
    pub request: bool,
}

/// The shared HTTP client, with the egress policy.
pub struct Http {
    client: Option<reqwest::Client>,
    allow_private: bool,
    operator: Vec<Entry>,
    policy: Arc<RwLock<Policy>>,
    /// OAuth2 access tokens by connection, with when they stop being used
    /// and the stored secret they came from.
    tokens: Mutex<HashMap<Uuid, (String, Instant, String)>>,
}

impl Http {
    pub fn new(allow_private: bool, operator: Vec<Entry>) -> Http {
        let policy = Arc::new(RwLock::new(Policy {
            allow_private,
            operator: operator.clone(),
            stored: vec![],
        }));
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(Guarded {
                policy: policy.clone(),
            }))
            .user_agent(concat!("erpcraft-connectors/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| {
                tracing::error!(%error, "connectors cannot send: the HTTP client did not start");
            })
            .ok();
        Http {
            client,
            allow_private,
            operator,
            policy,
            tokens: Mutex::new(HashMap::new()),
        }
    }

    /// The policy as it is now, kept for the client's name lookup.
    pub async fn policy(&self, kernel: &Kernel) -> Result<Policy> {
        let policy = Policy::load(kernel, &self.operator, self.allow_private).await?;
        *self
            .policy
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = policy.clone();
        Ok(policy)
    }

    /// Forget a connection's access token: its secret changed, or the
    /// other system no longer takes it.
    pub fn forget_token(&self, connection: Uuid) {
        self.tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&connection);
    }

    /// Send `request`, signed in as `auth` says with `secret` (the stored
    /// form keys the token cache).
    pub async fn send(
        &self,
        kernel: &Kernel,
        connection: Uuid,
        auth: &Auth,
        secret: Option<(&Secret, &str)>,
        request: &Request,
    ) -> std::result::Result<Response, Unreached> {
        let client = self.client.as_ref().ok_or_else(|| Unreached {
            reason: "the server's HTTP client could not be set up".into(),
            credentials: false,
            request: false,
        })?;
        let policy = self.policy(kernel).await.map_err(|e| Unreached {
            reason: e.to_string(),
            credentials: false,
            request: false,
        })?;
        let mut url = check_url(&request.url, &policy).map_err(|e| Unreached {
            reason: e.to_string(),
            credentials: false,
            request: false,
        })?;
        let method =
            reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|_| Unreached {
                reason: format!("'{}' is not an HTTP method", request.method),
                credentials: false,
                request: true,
            })?;
        let no_secret = || Unreached {
            reason: "no credentials are set for the connection".into(),
            credentials: true,
            request: false,
        };
        let mut bearer = None;
        let mut basic = None;
        let mut extra_header = None;
        match auth {
            Auth::None => {}
            Auth::Basic { username } => {
                basic = Some((username.clone(), secret.ok_or_else(no_secret)?.0.clone()))
            }
            Auth::Bearer => bearer = Some(secret.ok_or_else(no_secret)?.0.expose().to_owned()),
            Auth::ApiKey { header, query } => {
                let key = secret.ok_or_else(no_secret)?.0;
                if let Some(name) = query {
                    url.query_pairs_mut().append_pair(name, key.expose());
                } else {
                    extra_header = Some((
                        header.clone().unwrap_or_else(|| "X-Api-Key".into()),
                        key.expose().to_owned(),
                    ));
                }
            }
            Auth::OAuth2 { .. } => {
                let (secret, stored) = secret.ok_or_else(no_secret)?;
                bearer = Some(
                    self.token(client, &policy, connection, auth, secret, stored)
                        .await?,
                );
            }
        }
        let mut builder = client
            .request(method, url)
            .timeout(request.timeout)
            .header("accept", "application/json");
        for (name, value) in &request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some((name, value)) = &extra_header {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(token) = &bearer {
            builder = builder.bearer_auth(token);
        }
        if let Some((user, password)) = &basic {
            builder = builder.basic_auth(user, Some(password.expose()));
        }
        if let Some(body) = &request.body {
            let bytes = serde_json::to_vec(body).map_err(|e| Unreached {
                reason: e.to_string(),
                credentials: false,
                request: false,
            })?;
            builder = builder
                .header("content-type", "application/json")
                .body(bytes);
        }
        let answer = builder.send().await.map_err(|e| {
            // A header or URL the client cannot put in a request is found
            // only here, before anything is sent.
            let request_error = e.is_builder();
            Unreached {
                reason: if request_error {
                    format!("the request could not be made: {e}")
                } else {
                    transport_error(e, request.timeout)
                },
                credentials: false,
                request: request_error,
            }
        })?;
        let response = read(answer, request.timeout).await?;
        if matches!(auth, Auth::OAuth2 { .. }) && response.status == 401 {
            self.forget_token(connection);
        }
        Ok(response)
    }

    /// An OAuth2 access token by the client-credentials grant, kept until
    /// shortly before it runs out.
    async fn token(
        &self,
        client: &reqwest::Client,
        policy: &Policy,
        connection: Uuid,
        auth: &Auth,
        secret: &Secret,
        stored: &str,
    ) -> std::result::Result<String, Unreached> {
        let Auth::OAuth2 {
            token_url,
            client_id,
            scope,
            in_body,
        } = auth
        else {
            return Err(Unreached {
                reason: "the connection does not sign in with OAuth2".into(),
                credentials: true,
                request: false,
            });
        };
        if let Some((token, until, from)) = self
            .tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&connection)
            && *until > Instant::now()
            && from == stored
        {
            return Ok(token.clone());
        }
        let url = check_url(token_url, policy).map_err(|e| Unreached {
            reason: format!("the token URL: {e}"),
            credentials: true,
            request: false,
        })?;
        let form = {
            let mut form = url::form_urlencoded::Serializer::new(String::new());
            form.append_pair("grant_type", "client_credentials");
            if let Some(scope) = scope {
                form.append_pair("scope", scope);
            }
            if *in_body {
                form.append_pair("client_id", client_id);
                form.append_pair("client_secret", secret.expose());
            }
            form.finish()
        };
        let mut builder = client
            .post(url)
            .timeout(Duration::from_secs(30))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(form);
        if !*in_body {
            builder = builder.basic_auth(client_id, Some(secret.expose()));
        }
        let timeout = Duration::from_secs(30);
        let answer = builder.send().await.map_err(|e| Unreached {
            reason: format!("signing in: {}", transport_error(e, timeout)),
            credentials: false,
            request: false,
        })?;
        let response = read(answer, timeout).await?;
        if !(200..300).contains(&response.status) {
            let (said, _) = plain_status(response.status, &response.body);
            return Err(Unreached {
                reason: format!("signing in: {said}"),
                credentials: matches!(response.status, 400 | 401 | 403),
                request: false,
            });
        }
        let token = response.body["access_token"]
            .as_str()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| Unreached {
                reason: "signing in: the answer holds no access_token".into(),
                credentials: true,
                request: false,
            })?
            .to_owned();
        // Kept until a minute before it runs out; an hour when not said.
        let lasts = response.body["expires_in"].as_u64().unwrap_or(3600);
        let until = Instant::now() + Duration::from_secs(lasts.saturating_sub(60).max(1));
        self.tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(connection, (token.clone(), until, stored.to_owned()));
        Ok(token)
    }
}

/// A transport error in plain words, without the URL (which may carry a
/// key in its query).
fn transport_error(error: reqwest::Error, timeout: Duration) -> String {
    let error = error.without_url();
    if error.is_timeout() {
        return format!("no answer within {} seconds", timeout.as_secs());
    }
    let mut text = error.to_string();
    let mut source = std::error::Error::source(&error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    if error.is_connect() {
        format!("could not connect: {text}")
    } else {
        text
    }
}

/// Read an answer under [`MAX_RESPONSE_BYTES`].
async fn read(
    mut answer: reqwest::Response,
    timeout: Duration,
) -> std::result::Result<Response, Unreached> {
    let status = answer.status().as_u16();
    let mut headers = Map::new();
    for name in [
        "content-type",
        "location",
        "etag",
        "retry-after",
        "x-request-id",
    ] {
        if let Some(value) = answer.headers().get(name).and_then(|v| v.to_str().ok()) {
            headers.insert(name.into(), Value::String(value.to_owned()));
        }
    }
    let retry_after = answer
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    let mut bytes = Vec::new();
    loop {
        match answer.chunk().await {
            Ok(Some(chunk)) => {
                let room = MAX_RESPONSE_BYTES - bytes.len();
                bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
                if bytes.len() >= MAX_RESPONSE_BYTES {
                    break;
                }
            }
            Ok(None) => break,
            Err(error) => {
                return Err(Unreached {
                    reason: transport_error(error, timeout),
                    credentials: false,
                    request: false,
                });
            }
        }
    }
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    Ok(Response {
        status,
        headers,
        body,
        retry_after,
    })
}

/// What kind of failure a status is, for the connection's health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The other system refused the credentials.
    Credentials,
    /// The other system is away, overloaded or broken: it may pass.
    Passing,
    /// The request itself was refused: the connection works.
    Request,
}

/// A status that is not success, in plain words, and its kind.
pub fn plain_status(status: u16, body: &Value) -> (String, Kind) {
    let (said, kind) = match status {
        401 => (
            "the other system refused the credentials; they may have expired or been changed"
                .to_owned(),
            Kind::Credentials,
        ),
        403 => (
            "the other system refused access with these credentials".to_owned(),
            Kind::Credentials,
        ),
        404 => (
            "the other system has no such address or record".to_owned(),
            Kind::Request,
        ),
        408 | 504 => (
            "the other system took too long to answer".to_owned(),
            Kind::Passing,
        ),
        409 => (
            "the other system reported a conflict with what it holds".to_owned(),
            Kind::Request,
        ),
        425 | 429 => (
            "the other system is receiving too many requests".to_owned(),
            Kind::Passing,
        ),
        400..=499 => (
            "the other system refused the request as not valid".to_owned(),
            Kind::Request,
        ),
        500..=599 => (
            "the other system had a problem of its own".to_owned(),
            Kind::Passing,
        ),
        _ => (
            "the other system answered with something other than success".to_owned(),
            Kind::Request,
        ),
    };
    let quote = match body {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let quote: String = quote
        .chars()
        .filter(|c| !c.is_control())
        .take(QUOTE)
        .collect();
    if quote.trim().is_empty() {
        (format!("{said} (HTTP {status})"), kind)
    } else {
        (format!("{said} (HTTP {status}): {quote}"), kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn open(allow_private: bool) -> Policy {
        Policy {
            allow_private,
            ..Policy::default()
        }
    }

    #[test]
    fn urls_are_checked() {
        assert!(check_url("https://api.example.com/v1", &open(false)).is_ok());
        assert!(check_url("http://api.example.com/v1", &open(true)).is_err());
        assert!(check_url("https://u:p@api.example.com/", &open(true)).is_err());
        assert!(check_url("https://api.example.com/#x", &open(true)).is_err());
        assert!(check_url("ftp://api.example.com/", &open(true)).is_err());
        for inward in [
            "http://127.0.0.1:8080/",
            "https://10.0.0.5/",
            "https://169.254.169.254/latest",
            "https://[::1]/",
        ] {
            let said = check_url(inward, &open(false)).unwrap_err().to_string();
            assert!(said.contains("public address"), "{inward}: {said}");
            assert!(!said.contains("10.0") && !said.contains("127."), "{said}");
        }
        assert!(check_url("http://127.0.0.1:8080/", &open(true)).is_ok());
        let operator = Policy {
            operator: erpcraft_kernel::egress::parse_list("127.0.0.0/8").unwrap(),
            ..Policy::default()
        };
        assert!(check_url("http://127.0.0.1:8080/", &operator).is_ok());
        assert!(check_url("https://10.0.0.5/", &operator).is_err());
    }

    #[test]
    fn statuses_are_said_plainly() {
        let (said, kind) = plain_status(401, &Value::Null);
        assert_eq!(kind, Kind::Credentials);
        assert!(said.contains("expired") && said.ends_with("(HTTP 401)"));
        let (said, kind) = plain_status(422, &json!({ "error": "weight is required" }));
        assert_eq!(kind, Kind::Request);
        assert!(said.contains("weight is required"));
        assert_eq!(plain_status(503, &Value::Null).1, Kind::Passing);
        assert_eq!(plain_status(429, &Value::Null).1, Kind::Passing);
        let long = "x".repeat(1000);
        assert!(plain_status(500, &json!(long)).0.len() < 300);
    }
}
