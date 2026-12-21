//! Channels: each a small adapter behind [`Channel`].
//!
//! - **In the app** is the notification itself; nothing is sent.
//! - **Email** runs the published command `mail.send_notice`, as the
//!   person it goes to (a person may always send a notice to themselves),
//!   when a module installed here offers it. Without it the channel is
//!   skipped, with the reason in the delivery log.
//! - **Webhook, Teams and Slack** post JSON to the URL the person bound,
//!   each in the shape its receiver reads. The address is checked as a
//!   webhook's is: https, no credentials in it, and only addresses the
//!   installation's egress policy allows, checked again inside the HTTP
//!   client's name lookup on every request.
//! - **SMS** goes through an [`SmsProvider`]. None is built in; the generic
//!   one posts to a URL template the operator sets
//!   ([`SMS_URL`]), with `{to}` and `{text}` filled in.
//! - **Push** goes to each device the person registered
//!   (`push_device.register`), through the operator's HTTP push gateway
//!   ([`PUSH_URL`]): one JSON POST per device, with the device's token. The
//!   gateway speaks to the platforms' push services; this server needs no
//!   library of theirs. A device the gateway says is gone (404 or 410) is
//!   turned off.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use erpcraft_kernel::command::{Options, Origin, execute_with};
use erpcraft_kernel::egress::{Entry, Policy};
use erpcraft_kernel::{Actor, Error, Kernel, Result, Uuid, async_trait};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::{Value, json};
use url::Url;

use crate::prefs::{ChannelName, Priority};

/// The command the email channel runs, when installed.
pub const MAIL_COMMAND: &str = "mail.send_notice";
/// The operator's SMS gateway: a URL with `{to}` and `{text}` in it, which
/// is sent a POST. Read when the server starts.
pub const SMS_URL: &str = "ERPCRAFT_NOTIFICATIONS_SMS_URL";
/// The value of the `Authorization` header sent to the SMS gateway, if it
/// needs one.
pub const SMS_AUTHORIZATION: &str = "ERPCRAFT_NOTIFICATIONS_SMS_AUTHORIZATION";
/// Set to `1` to let the HTTP channels reach private and local addresses,
/// for development.
pub const ALLOW_PRIVATE: &str = "ERPCRAFT_NOTIFICATIONS_ALLOW_PRIVATE";
const NO_SMS_PROVIDER: &str = "no SMS provider is set up on this server";
/// The operator's push gateway: a URL that is sent a JSON POST for each
/// device (see [`PushGateway`]). Read when the server starts.
pub const PUSH_URL: &str = "ERPCRAFT_NOTIFICATIONS_PUSH_URL";
/// The value of the `Authorization` header sent to the push gateway, if it
/// needs one.
pub const PUSH_AUTHORIZATION: &str = "ERPCRAFT_NOTIFICATIONS_PUSH_AUTHORIZATION";
const NO_PUSH_GATEWAY: &str = "no push gateway is set up on this server";
const NO_DEVICE: &str = "no device is registered for push";

/// How long a receiver has to answer: short, as many are sent at once.
const TIMEOUT: Duration = Duration::from_secs(5);

/// What one channel is asked to carry.
#[derive(Debug, Clone)]
pub struct Message {
    pub id: Option<Uuid>,
    pub title: String,
    pub body: String,
    /// A path in the app, or a full URL when the server knows its own.
    pub link: Option<String>,
    pub priority: Priority,
    pub topic: String,
    pub company_id: Option<Uuid>,
}

impl Message {
    /// The message as plain text: the title, the body and the link.
    pub fn text(&self) -> String {
        let mut text = self.title.clone();
        if !self.body.is_empty() {
            text.push_str("\n\n");
            text.push_str(&self.body);
        }
        if let Some(link) = &self.link {
            text.push_str("\n\n");
            text.push_str(link);
        }
        text
    }
}

/// Who it goes to.
pub struct Recipient<'a> {
    pub actor: &'a Actor,
    /// The address the person bound for this channel, if it needs one.
    pub address: Option<&'a str>,
}

/// What a channel answered when it took a message.
#[derive(Debug, Default)]
pub struct Sent {
    pub status_code: Option<i32>,
}

/// Why a channel did not take a message.
#[derive(Debug)]
pub struct Failure {
    pub reason: String,
    pub status_code: Option<i32>,
    /// Trying again may work (the receiver was away); otherwise the
    /// channel cannot carry it at all (no address, nothing installed).
    pub retry: bool,
}

impl Failure {
    pub fn skip(reason: impl Into<String>) -> Failure {
        Failure {
            reason: reason.into(),
            status_code: None,
            retry: false,
        }
    }

    fn retry(reason: impl Into<String>, status_code: Option<i32>) -> Failure {
        Failure {
            reason: reason.into(),
            status_code,
            retry: true,
        }
    }
}

/// One way of reaching a person.
#[async_trait]
pub trait Channel: Send + Sync {
    fn name(&self) -> ChannelName;

    /// Whether the person must bind an address for this channel
    /// (`channel_binding.set`).
    fn needs_address(&self) -> bool;

    /// Why the channel cannot carry anything on this server, if it cannot:
    /// then a message is skipped at once instead of queued.
    fn unavailable(&self) -> Option<&'static str> {
        None
    }

    async fn send(
        &self,
        kernel: &Kernel,
        to: &Recipient<'_>,
        message: &Message,
    ) -> std::result::Result<Sent, Failure>;
}

/// A provider of text messages. None is built in but [`HttpSms`].
#[async_trait]
pub trait SmsProvider: Send + Sync {
    async fn send(
        &self,
        http: &Http,
        kernel: &Kernel,
        to: &str,
        text: &str,
    ) -> std::result::Result<Sent, Failure>;
}

// ------------------------------------------------------------------ in-app

struct InApp;

#[async_trait]
impl Channel for InApp {
    fn name(&self) -> ChannelName {
        ChannelName::InApp
    }

    fn needs_address(&self) -> bool {
        false
    }

    async fn send(
        &self,
        _kernel: &Kernel,
        _to: &Recipient<'_>,
        _message: &Message,
    ) -> std::result::Result<Sent, Failure> {
        Ok(Sent::default())
    }
}

// ------------------------------------------------------------------- email

struct Email;

#[async_trait]
impl Channel for Email {
    fn name(&self) -> ChannelName {
        ChannelName::Email
    }

    fn needs_address(&self) -> bool {
        false
    }

    async fn send(
        &self,
        kernel: &Kernel,
        to: &Recipient<'_>,
        message: &Message,
    ) -> std::result::Result<Sent, Failure> {
        if !kernel.registry().has_command(MAIL_COMMAND) {
            return Err(Failure::skip(
                "no module here sends email notices (mail.send_notice)",
            ));
        }
        let mut subject: String = message
            .title
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(200)
            .collect();
        if subject.trim().is_empty() {
            subject = "Notification".into();
        }
        let mut input = json!({
            "user_id": to.actor.user_id,
            "subject": subject,
            "text": message.text().chars().take(8000).collect::<String>(),
        });
        if let Some(company) = message.company_id {
            input["company_id"] = json!(company);
        }
        // As the person it goes to: a notice to oneself needs no right.
        let options = Options {
            origin: Origin::Subscriber,
            ..Options::default()
        };
        match execute_with(kernel, to.actor, MAIL_COMMAND, input, options).await {
            Ok(_) => Ok(Sent::default()),
            // No email settings, an account without an address: trying
            // again will not help until someone changes them.
            Err(error @ (Error::Validation(_) | Error::NotFound(_) | Error::Forbidden(_))) => {
                Err(Failure::skip(error.to_string()))
            }
            Err(error) => Err(Failure::retry(error.to_string(), None)),
        }
    }
}

// -------------------------------------------------------------------- HTTP

/// Refused the same way whatever the reason, so that whoever binds a URL
/// cannot map the inside of the network by the answers.
fn refuse(host: &str, reason: &str) -> Error {
    tracing::warn!(host, reason, "a notification URL was refused");
    Error::validation(
        "the URL does not lead to a public address, or to one the installation's egress \
         allowlist allows",
    )
}

/// Check what the URL alone tells: https (http only to this machine), no
/// credentials, no literal address the policy refuses.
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
        _ => return Err(Error::validation("the URL must use https")),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::validation(
            "the URL cannot carry a user name or password",
        ));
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

/// The HTTP client the HTTP channels share, with the egress policy.
pub struct Http {
    client: Option<reqwest::Client>,
    allow_private: bool,
    operator: Vec<Entry>,
    policy: Arc<RwLock<Policy>>,
}

impl Http {
    pub fn new(allow_private: bool, operator: Vec<Entry>) -> Http {
        let policy = Arc::new(RwLock::new(Policy {
            allow_private,
            operator: operator.clone(),
            stored: vec![],
        }));
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .dns_resolver(Arc::new(Guarded {
                policy: policy.clone(),
            }))
            .user_agent(concat!(
                "erpcraft-notifications/",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|error| {
                tracing::error!(%error, "notification HTTP channels are off");
            })
            .ok();
        Http {
            client,
            allow_private,
            operator,
            policy,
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

    /// POST `body` to `url`; only a 2xx answer counts.
    pub async fn post(
        &self,
        kernel: &Kernel,
        url: &str,
        body: Option<&Value>,
        headers: &[(&str, &str)],
    ) -> std::result::Result<Sent, Failure> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| Failure::skip("the HTTP client could not be set up"))?;
        let policy = self
            .policy(kernel)
            .await
            .map_err(|e| Failure::retry(e.to_string(), None))?;
        let url = check_url(url, &policy).map_err(|e| Failure::skip(e.to_string()))?;
        let mut request = client.post(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        if let Some(body) = body {
            let bytes = serde_json::to_vec(body).map_err(|e| Failure::skip(e.to_string()))?;
            request = request
                .header("content-type", "application/json")
                .body(bytes);
        }
        let answer = request.send().await.map_err(|error| {
            let error = error.without_url();
            let reason = if error.is_timeout() {
                format!("no answer within {} seconds", TIMEOUT.as_secs())
            } else {
                let mut text = error.to_string();
                let mut source = std::error::Error::source(&error);
                while let Some(cause) = source {
                    text.push_str(": ");
                    text.push_str(&cause.to_string());
                    source = cause.source();
                }
                text
            };
            Failure::retry(reason, None)
        })?;
        let status = answer.status();
        if status.is_success() {
            Ok(Sent {
                status_code: Some(i32::from(status.as_u16())),
            })
        } else {
            Err(Failure::retry(
                format!("the receiver answered {status}"),
                Some(i32::from(status.as_u16())),
            ))
        }
    }
}

/// The shape a chat or webhook receiver reads.
#[derive(Clone, Copy)]
enum Shape {
    Webhook,
    Teams,
    Slack,
}

struct HttpChannel {
    shape: Shape,
    http: Arc<Http>,
}

/// Text for a Slack message: `&`, `<` and `>` are its markup (links,
/// mentions such as `<!channel>`), so they are escaped as Slack asks.
fn slack_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Text for a Teams message card, which reads Markdown and some HTML: every
/// character that marks something up is escaped, so text from a record
/// cannot make links, images or mentions.
fn teams_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\\' | '`' | '*' | '_' | '{' | '}' | '[' | ']' | '(' | ')' | '#' | '+' | '-' | '.'
            | '!' | '|' | '~' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// The JSON body for `shape`.
fn body_of(shape: Shape, message: &Message) -> Value {
    match shape {
        Shape::Webhook => json!({
            "id": message.id,
            "topic": message.topic,
            "priority": message.priority.as_str(),
            "title": message.title,
            "body": message.body,
            "link": message.link,
        }),
        // An incoming webhook's message card: a title and text, and a
        // button to open the app when the link is a full URL.
        Shape::Teams => {
            let text = if message.body.is_empty() {
                &message.title
            } else {
                &message.body
            };
            let mut card = json!({
                "@type": "MessageCard",
                "@context": "https://schema.org/extensions",
                "summary": message.title,
                "title": teams_escape(&message.title),
                "text": teams_escape(text),
                "themeColor": match message.priority {
                    Priority::Urgent => "C50F1F",
                    Priority::High => "CA5010",
                    _ => "0078D4",
                },
            });
            if let Some(link) = message.link.as_ref().filter(|l| l.starts_with("http")) {
                card["potentialAction"] = json!([{
                    "@type": "OpenUri",
                    "name": "Open",
                    "targets": [{ "os": "default", "uri": link }],
                }]);
            }
            card
        }
        Shape::Slack => json!({ "text": slack_escape(&message.text()) }),
    }
}

#[async_trait]
impl Channel for HttpChannel {
    fn name(&self) -> ChannelName {
        match self.shape {
            Shape::Webhook => ChannelName::Webhook,
            Shape::Teams => ChannelName::Teams,
            Shape::Slack => ChannelName::Slack,
        }
    }

    fn needs_address(&self) -> bool {
        true
    }

    async fn send(
        &self,
        kernel: &Kernel,
        to: &Recipient<'_>,
        message: &Message,
    ) -> std::result::Result<Sent, Failure> {
        let url = to
            .address
            .ok_or_else(|| Failure::skip("no address is bound for this channel"))?;
        let body = body_of(self.shape, message);
        let id = message.id.map(|id| id.to_string()).unwrap_or_default();
        self.http
            .post(
                kernel,
                url,
                Some(&body),
                &[("x-erpcraft-notification", id.as_str())],
            )
            .await
    }
}

// --------------------------------------------------------------------- SMS

/// The generic provider: POST to the operator's URL template, with `{to}`
/// and `{text}` filled in, encoded for a URL.
pub struct HttpSms {
    template: String,
    authorization: Option<String>,
}

impl HttpSms {
    /// The provider [`SMS_URL`] names, if it names one.
    pub fn from_env() -> Option<HttpSms> {
        let template = std::env::var(SMS_URL)
            .ok()
            .filter(|t| !t.trim().is_empty())?;
        Some(HttpSms {
            template: template.trim().to_owned(),
            authorization: std::env::var(SMS_AUTHORIZATION).ok(),
        })
    }

    pub fn new(template: impl Into<String>) -> HttpSms {
        HttpSms {
            template: template.into(),
            authorization: None,
        }
    }

    /// The URL for one message.
    pub fn url(&self, to: &str, text: &str) -> String {
        let encode = |value: &str| -> String {
            url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
        };
        self.template
            .replace("{to}", &encode(to))
            .replace("{text}", &encode(text))
    }
}

#[async_trait]
impl SmsProvider for HttpSms {
    async fn send(
        &self,
        http: &Http,
        kernel: &Kernel,
        to: &str,
        text: &str,
    ) -> std::result::Result<Sent, Failure> {
        let url = self.url(to, text);
        let headers: Vec<(&str, &str)> = self
            .authorization
            .as_deref()
            .map(|a| vec![("authorization", a)])
            .unwrap_or_default();
        http.post(kernel, &url, None, &headers).await
    }
}

struct Sms {
    provider: Option<Arc<dyn SmsProvider>>,
    http: Arc<Http>,
}

#[async_trait]
impl Channel for Sms {
    fn name(&self) -> ChannelName {
        ChannelName::Sms
    }

    fn needs_address(&self) -> bool {
        true
    }

    fn unavailable(&self) -> Option<&'static str> {
        self.provider.is_none().then_some(NO_SMS_PROVIDER)
    }

    async fn send(
        &self,
        kernel: &Kernel,
        to: &Recipient<'_>,
        message: &Message,
    ) -> std::result::Result<Sent, Failure> {
        let provider = self
            .provider
            .as_ref()
            .ok_or_else(|| Failure::skip(NO_SMS_PROVIDER))?;
        let number = to
            .address
            .ok_or_else(|| Failure::skip("no phone number is bound"))?;
        // A text message is short: the title and the link.
        let mut text = message.title.clone();
        if let Some(link) = &message.link {
            text.push(' ');
            text.push_str(link);
        }
        let text: String = text.chars().take(320).collect();
        provider.send(&self.http, kernel, number, &text).await
    }
}

// -------------------------------------------------------------------- push

/// The operator's HTTP push gateway. Each message to each device is one
/// POST of `{to, platform, id, topic, priority, title, body, link}`, `to`
/// being the device's token; a 2xx answer is taken as sent, 404 or 410 as
/// the device being gone.
pub struct PushGateway {
    url: String,
    authorization: Option<String>,
}

impl PushGateway {
    /// The gateway [`PUSH_URL`] names, if it names one.
    pub fn from_env() -> Option<PushGateway> {
        let url = std::env::var(PUSH_URL)
            .ok()
            .filter(|u| !u.trim().is_empty())?;
        Some(PushGateway {
            url: url.trim().to_owned(),
            authorization: std::env::var(PUSH_AUTHORIZATION).ok(),
        })
    }

    pub fn new(url: impl Into<String>, authorization: Option<String>) -> PushGateway {
        PushGateway {
            url: url.into(),
            authorization,
        }
    }

    /// The body sent for one message to one device.
    pub fn body(token: &str, platform: &str, message: &Message) -> Value {
        json!({
            "to": token,
            "platform": platform,
            "id": message.id,
            "topic": message.topic,
            "priority": message.priority.as_str(),
            "title": message.title.chars().take(200).collect::<String>(),
            "body": message.body.chars().take(1000).collect::<String>(),
            "link": message.link,
        })
    }
}

struct Push {
    gateway: Option<Arc<PushGateway>>,
    http: Arc<Http>,
}

#[async_trait]
impl Channel for Push {
    fn name(&self) -> ChannelName {
        ChannelName::Push
    }

    fn needs_address(&self) -> bool {
        false
    }

    fn unavailable(&self) -> Option<&'static str> {
        self.gateway.is_none().then_some(NO_PUSH_GATEWAY)
    }

    async fn send(
        &self,
        kernel: &Kernel,
        to: &Recipient<'_>,
        message: &Message,
    ) -> std::result::Result<Sent, Failure> {
        let gateway = self
            .gateway
            .as_ref()
            .ok_or_else(|| Failure::skip(NO_PUSH_GATEWAY))?;
        let user = to.actor.user_id;
        let devices: Vec<(Uuid, String, String)> = sqlx::query_as(
            "SELECT id, token_sealed, platform FROM notification_push_device
             WHERE user_id = $1 AND disabled_at IS NULL ORDER BY created_at, id",
        )
        .bind(user)
        .fetch_all(kernel.pool())
        .await
        .map_err(|e| Failure::retry(e.to_string(), None))?;
        if devices.is_empty() {
            return Err(Failure::skip(NO_DEVICE));
        }
        let headers: Vec<(&str, &str)> = gateway
            .authorization
            .as_deref()
            .map(|a| vec![("authorization", a)])
            .unwrap_or_default();
        let mut sent = None;
        let mut failed = None;
        for (device, sealed, platform) in devices {
            let token = match kernel
                .secrets()
                .open(&crate::push::token_context(user, device), &sealed)
                .await
            {
                Ok(token) => token,
                Err(error) => {
                    tracing::error!(%device, %error, "a push device's token could not be opened");
                    continue;
                }
            };
            let body = PushGateway::body(token.expose(), &platform, message);
            match self
                .http
                .post(kernel, &gateway.url, Some(&body), &headers)
                .await
            {
                Ok(answer) => {
                    let _ = sqlx::query(
                        "UPDATE notification_push_device SET last_sent_at = now() WHERE id = $1",
                    )
                    .bind(device)
                    .execute(kernel.pool())
                    .await;
                    sent = Some(answer);
                }
                Err(failure) if matches!(failure.status_code, Some(404 | 410)) => {
                    let _ = sqlx::query(
                        "UPDATE notification_push_device SET disabled_at = now(),
                             disabled_reason = 'the push gateway no longer knows the device'
                         WHERE id = $1",
                    )
                    .bind(device)
                    .execute(kernel.pool())
                    .await;
                }
                Err(failure) => failed = Some(failure),
            }
        }
        // Sent when any device took it: trying again would send it twice
        // to the others.
        match (sent, failed) {
            (Some(sent), _) => Ok(sent),
            (None, Some(failure)) => Err(failure),
            (None, None) => Err(Failure::skip(
                "no registered device could take it; register the device again",
            )),
        }
    }
}

/// Every channel, by name.
pub struct Channels {
    all: Vec<Arc<dyn Channel>>,
    pub http: Arc<Http>,
}

impl Channels {
    pub fn new(
        http: Arc<Http>,
        sms: Option<Arc<dyn SmsProvider>>,
        push: Option<Arc<PushGateway>>,
    ) -> Channels {
        let all: Vec<Arc<dyn Channel>> = vec![
            Arc::new(InApp),
            Arc::new(Email),
            Arc::new(Sms {
                provider: sms,
                http: http.clone(),
            }),
            Arc::new(HttpChannel {
                shape: Shape::Webhook,
                http: http.clone(),
            }),
            Arc::new(HttpChannel {
                shape: Shape::Teams,
                http: http.clone(),
            }),
            Arc::new(HttpChannel {
                shape: Shape::Slack,
                http: http.clone(),
            }),
            Arc::new(Push {
                gateway: push,
                http: http.clone(),
            }),
        ];
        Channels { all, http }
    }

    pub fn get(&self, name: ChannelName) -> Option<&Arc<dyn Channel>> {
        self.all.iter().find(|c| c.name() == name)
    }

    /// Send, and time it.
    pub async fn send(
        &self,
        name: ChannelName,
        kernel: &Kernel,
        to: &Recipient<'_>,
        message: &Message,
    ) -> (std::result::Result<Sent, Failure>, i32) {
        let started = Instant::now();
        let outcome = match self.get(name) {
            Some(channel) => channel.send(kernel, to, message).await,
            None => Err(Failure::skip("the channel is not installed")),
        };
        let ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
        (outcome, ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> Message {
        Message {
            id: None,
            title: "Approval needed".into(),
            body: "An order waits for you".into(),
            link: Some("https://erp.example.com/c/1/approvals/2".into()),
            priority: Priority::High,
            topic: "approval.requested".into(),
            company_id: None,
        }
    }

    #[test]
    fn each_receiver_gets_its_shape() {
        let m = message();
        let teams = body_of(Shape::Teams, &m);
        assert_eq!(teams["@type"], "MessageCard");
        assert_eq!(teams["title"], "Approval needed");
        assert_eq!(
            teams["potentialAction"][0]["targets"][0]["uri"],
            "https://erp.example.com/c/1/approvals/2"
        );
        let slack = body_of(Shape::Slack, &m);
        assert!(
            slack["text"]
                .as_str()
                .unwrap()
                .starts_with("Approval needed")
        );
        let hook = body_of(Shape::Webhook, &m);
        assert_eq!(hook["priority"], "high");
    }

    #[test]
    fn chat_markup_in_the_text_is_escaped() {
        let mut m = message();
        m.title = "<!channel> & <https://evil.example|click>".into();
        m.body = "[here](https://evil.example) **now** <b>x</b>".into();
        let slack = body_of(Shape::Slack, &m);
        let text = slack["text"].as_str().unwrap();
        assert!(text.starts_with("&lt;!channel&gt; &amp; &lt;https://evil.example|click&gt;"));
        assert!(!text.contains('<') && !text.contains('>'), "{text}");
        let teams = body_of(Shape::Teams, &m);
        let text = teams["text"].as_str().unwrap();
        assert_eq!(
            text,
            "\\[here\\]\\(https://evil\\.example\\) \\*\\*now\\*\\* &lt;b&gt;x&lt;/b&gt;"
        );
        assert!(
            teams["title"]
                .as_str()
                .unwrap()
                .contains(r"&lt;\!channel&gt;")
        );
        // The plain webhook gets the text as it is.
        assert_eq!(body_of(Shape::Webhook, &m)["title"], m.title);
    }

    #[test]
    fn the_sms_template_is_filled_in_encoded() {
        let sms = HttpSms::new("https://sms.example.com/send?to={to}&msg={text}");
        assert_eq!(
            sms.url("+1 555 0100", "A & B"),
            "https://sms.example.com/send?to=%2B1+555+0100&msg=A+%26+B"
        );
    }

    #[test]
    fn urls_are_checked_like_webhooks() {
        let open = Policy::default();
        assert!(check_url("https://hooks.example.com/x", &open).is_ok());
        assert!(check_url("http://hooks.example.com/x", &open).is_err());
        assert!(check_url("https://user:pw@hooks.example.com/x", &open).is_err());
        assert!(check_url("https://10.0.0.1/x", &open).is_err());
        assert!(check_url("https://169.254.169.254/latest", &open).is_err());
    }
}
