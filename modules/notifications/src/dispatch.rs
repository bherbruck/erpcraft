//! Delivery: a notification on each channel the person chose, now or
//! later, and the log of it.
//!
//! - **In the app**, always, at once: the notification is the inbox.
//! - **Other channels** carry what is at or above the priority the person
//!   chose for each. A message is held, and waits for one summary, when:
//!   - the person is in their quiet hours and it is not urgent;
//!   - the channel collects a daily summary and it is below high;
//!   - the channel already carried the person's hourly cap in the last
//!     hour (sends that failed count too), and it is not urgent.
//!
//!   A message about the security of the person's own account is never
//!   held.
//! - **The outbox subscriber never sends over the network.** It stores the
//!   notification and queues a row per channel, in one transaction. Email
//!   is handed to the mail module's own queue (`mail.send_notice`, a
//!   database write) at once; every HTTP channel waits for the release job
//!   ([`run_due`]), which sends many at once, each with a short timeout, so
//!   a receiver that hangs slows nobody's events.
//! - **Before anything goes out later** (a queued send, a retry, a held
//!   message or a summary), what the reader may see is checked again; what
//!   they no longer may is sent as the generic line.
//! - **A channel that fails** is tried again, with a growing delay, up to
//!   [`MAX_ATTEMPTS`] times; one that cannot carry the message at all (no
//!   address bound, nothing installed, the person gone) is skipped, with the
//!   reason. An address that fails [`SUSPEND_AFTER`] times in a row is
//!   suspended, and its owner told in the app, until they set it again.

use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::{
    Actor, Event, Kernel, PgConnection, Result, Subscriber, Uuid, async_trait, new_id,
};
use serde_json::Value;

use crate::channels::{Channels, Failure, Message, Recipient, Sent};
use crate::prefs::{self, ChannelName, Priority};
use crate::route::{self, Candidate, Content, Kind, Probe};

/// How often a channel that fails is tried, in all.
pub const MAX_ATTEMPTS: i32 = 6;
/// How many failures in a row suspend a bound address.
pub const SUSPEND_AFTER: i32 = 5;
/// How long a button stays usable.
pub const ACTIONS_LAST_DAYS: i64 = 7;
/// The most titles a summary lists.
const SUMMARY_LINES: usize = 20;
/// How long a send the release job took on is kept from other passes; if
/// the server stops meanwhile, it is taken on again after this.
const LEASE_SECONDS: i64 = 300;
/// The most rows one pass takes on.
const BATCH: i64 = 200;
/// How many sends run at once.
const CONCURRENCY: usize = 16;
/// The longest one send may take, whatever the channel.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Set to a number of days to keep notifications and their delivery log
/// for; [`KEEP_DAYS`] unless set.
pub const KEEP_DAYS_ENV: &str = "ERPCRAFT_NOTIFICATIONS_KEEP_DAYS";
/// Days a notification and its delivery log are kept.
pub const KEEP_DAYS: i32 = 90;

/// What the module sends a notification with: the channels, and the
/// server's own address for full links.
pub struct Sender {
    pub channels: Channels,
    /// `ERPCRAFT_PUBLIC_URL`, without a trailing slash.
    pub public_url: Option<String>,
}

impl Sender {
    /// A path in the app as a link a message outside it can carry.
    fn full_link(&self, link: Option<&str>) -> Option<String> {
        let link = link?;
        Some(match &self.public_url {
            Some(base) if link.starts_with('/') => format!("{base}{link}"),
            _ => link.to_owned(),
        })
    }
}

/// A stored notification, as sending needs it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Stored {
    pub id: Uuid,
    pub user_id: Uuid,
    pub company_id: Option<Uuid>,
    pub topic: String,
    pub kind: String,
    pub priority: String,
    pub title: String,
    pub body: String,
    pub link: Option<String>,
    pub resource: Option<String>,
    pub record_id: Option<Uuid>,
    pub check_command: Option<String>,
    pub check_input: Option<Value>,
}

impl Stored {
    fn priority(&self) -> Priority {
        Priority::parse(&self.priority).unwrap_or(Priority::Normal)
    }

    fn message(&self, sender: &Sender) -> Message {
        Message {
            id: Some(self.id),
            title: self.title.clone(),
            body: self.body.clone(),
            link: sender.full_link(self.link.as_deref()),
            priority: self.priority(),
            topic: self.topic.clone(),
            company_id: self.company_id,
        }
    }
}

const STORED: &str = "id, user_id, company_id, topic, kind, priority, title, body, link, resource,
    record_id, check_command, check_input";

/// Write a notification for a person, once per event. `None` when the
/// event already told them. A notification the event made before whose
/// delivery was never logged (the server stopped in between) is returned
/// again, to be delivered now.
pub async fn store(
    kernel: &Kernel,
    event: Option<&Event>,
    topic: &str,
    company: Option<Uuid>,
    c: &Candidate,
    content: &Content,
) -> Result<Option<Stored>> {
    let actions = serde_json::to_value(&content.actions).unwrap_or(Value::Array(vec![]));
    let expire =
        (!content.actions.is_empty()).then(|| Utc::now() + Duration::days(ACTIONS_LAST_DAYS));
    let (resource, record) = match &content.about {
        Some((resource, id)) => (Some(resource.clone()), Some(*id)),
        None => (None, None),
    };
    // How to check again later: the query that said yes.
    let (check_command, check_input) = match &c.probe {
        Probe::Query { command, input } => (Some(*command), Some(input.clone())),
        _ => (None, None),
    };
    let inserted: Option<Stored> = sqlx::query_as(&format!(
        "INSERT INTO notification (id, user_id, company_id, topic, kind, priority, title, body,
             resource, record_id, link, actions, actions_expire_at, event_id, check_command,
             check_input)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)
         ON CONFLICT (event_id, user_id) DO NOTHING
         RETURNING {STORED}"
    ))
    .bind(new_id())
    .bind(c.user_id)
    .bind(company)
    .bind(topic)
    .bind(c.kind.as_str())
    .bind(c.priority.as_str())
    .bind(&content.title)
    .bind(&content.body)
    .bind(resource)
    .bind(record)
    .bind(&content.link)
    .bind(actions)
    .bind(expire)
    .bind(event.map(|e| e.id))
    .bind(check_command)
    .bind(check_input)
    .fetch_optional(kernel.pool())
    .await?;
    if inserted.is_some() {
        return Ok(inserted);
    }
    let Some(event) = event else {
        return Ok(None);
    };
    // Delivery is logged in one transaction with every channel's row: no
    // row at all means it never happened.
    Ok(sqlx::query_as(&format!(
        "SELECT {STORED} FROM notification n
         WHERE n.event_id = $1 AND n.user_id = $2
           AND NOT EXISTS (SELECT 1 FROM notification_delivery d WHERE d.notification_id = n.id)"
    ))
    .bind(event.id)
    .bind(c.user_id)
    .fetch_optional(kernel.pool())
    .await?)
}

/// The address a person bound for a channel, and whether it is suspended.
async fn binding(
    kernel: &Kernel,
    conn: &mut PgConnection,
    user: Uuid,
    channel: ChannelName,
) -> Result<Option<(String, bool)>> {
    let row: Option<(String, bool)> = sqlx::query_as(
        "SELECT address_sealed, suspended_at IS NOT NULL FROM notification_channel_binding
         WHERE user_id = $1 AND channel = $2",
    )
    .bind(user)
    .bind(channel.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((sealed, suspended)) = row else {
        return Ok(None);
    };
    let address = kernel
        .secrets()
        .open(&crate::address_context(user, channel.as_str()), &sealed)
        .await?;
    Ok(Some((address.expose().to_owned(), suspended)))
}

const NO_ADDRESS: &str = "no address is bound for this channel";
const SUSPENDED: &str = "the address is suspended after failing repeatedly; set it again to resume";

/// A row of the delivery log.
struct Logged<'a> {
    notification: Option<Uuid>,
    user: Uuid,
    channel: ChannelName,
    status: &'a str,
    reason: Option<String>,
    is_summary: bool,
    attempts: i32,
    status_code: Option<i32>,
    duration_ms: Option<i32>,
    release_at: Option<DateTime<Utc>>,
}

impl<'a> Logged<'a> {
    fn new(
        notification: Uuid,
        user: Uuid,
        channel: ChannelName,
        status: &'a str,
        reason: Option<&str>,
    ) -> Logged<'a> {
        Logged {
            notification: Some(notification),
            user,
            channel,
            status,
            reason: reason.map(str::to_owned),
            is_summary: false,
            attempts: 0,
            status_code: None,
            duration_ms: None,
            release_at: None,
        }
    }
}

async fn log(conn: &mut PgConnection, row: Logged<'_>) -> Result<Uuid> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO notification_delivery (id, notification_id, user_id, channel, status,
             reason, is_summary, attempts, status_code, duration_ms, release_at, sent_at,
             attempted_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
                 CASE WHEN $5 = 'sent' THEN now() END,
                 CASE WHEN $8 > 0 THEN now() END)",
    )
    .bind(id)
    .bind(row.notification)
    .bind(row.user)
    .bind(row.channel.as_str())
    .bind(row.status)
    .bind(row.reason)
    .bind(row.is_summary)
    .bind(row.attempts)
    .bind(row.status_code)
    .bind(row.duration_ms)
    .bind(row.release_at)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

/// When a failed send is tried again: a minute, doubling, at most an hour.
fn retry_at(attempts: i32) -> DateTime<Utc> {
    let minutes = 1i64 << attempts.clamp(0, 6);
    Utc::now() + Duration::minutes(minutes.min(60))
}

fn lease() -> DateTime<Utc> {
    Utc::now() + Duration::seconds(LEASE_SECONDS)
}

/// Why a message waits, and until when; `None` to send it now. The caller
/// holds [`cap_lock`] for the person and channel, so two messages at once
/// cannot both take the last place under the cap.
async fn hold(
    conn: &mut PgConnection,
    prefs: &prefs::Preferences,
    pref: &prefs::ChannelPref,
    user: Uuid,
    channel: ChannelName,
    priority: Priority,
    kind: Kind,
) -> Result<Option<(&'static str, DateTime<Utc>)>> {
    if kind == Kind::Security {
        return Ok(None);
    }
    let now = Utc::now();
    if priority != Priority::Urgent
        && let Some(until) = prefs.quiet_until(now)
    {
        return Ok(Some(("quiet", until)));
    }
    if pref.daily && priority < Priority::High {
        return Ok(Some(("daily", prefs.next_summary(now))));
    }
    if priority != Priority::Urgent {
        // Sent, waiting to be sent, or tried and failed in the last hour.
        let (used, oldest): (i64, Option<DateTime<Utc>>) = sqlx::query_as(
            "SELECT count(*), min(COALESCE(attempted_at, sent_at, created_at))
             FROM notification_delivery
             WHERE user_id = $1 AND channel = $2 AND status IN ('sent', 'queued', 'failed')
               AND COALESCE(attempted_at, sent_at, created_at) > now() - interval '1 hour'",
        )
        .bind(user)
        .bind(channel.as_str())
        .fetch_one(&mut *conn)
        .await?;
        if used >= i64::from(prefs.hourly_cap) {
            let until = oldest.map_or(now, |t| t + Duration::hours(1));
            return Ok(Some(("cap", until)));
        }
    }
    Ok(None)
}

/// Lock the hourly cap of one person on one channel until the transaction
/// ends.
async fn cap_lock(conn: &mut PgConnection, user: Uuid, channel: ChannelName) -> Result<()> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtext('notification_cap'),
                                      hashtext($1::text || ':' || $2))",
    )
    .bind(user)
    .bind(channel.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Store the delivery of a new notification on every channel the person
/// chose: in the app at once, and on each other channel held, skipped or
/// queued, in one transaction. Email is then handed to the mail module at
/// once; the rest goes out with the release job.
pub async fn deliver(kernel: &Kernel, sender: &Sender, reader: &Actor, n: &Stored) -> Result<()> {
    let mut tx = kernel.pool().begin().await?;
    let prefs = prefs::resolve(&mut tx, n.user_id, n.company_id).await?;
    let mut in_app = Logged::new(n.id, n.user_id, ChannelName::InApp, "sent", None);
    in_app.attempts = 1;
    in_app.duration_ms = Some(0);
    log(&mut tx, in_app).await?;
    let priority = n.priority();
    let kind = if n.kind == "security" {
        Kind::Security
    } else {
        Kind::Event
    };
    let mut now = vec![];
    for (channel, pref) in &prefs.channels {
        let channel = *channel;
        if channel == ChannelName::InApp {
            continue;
        }
        // Below what the person wants on this channel: not for it. A
        // message about their own account goes on every channel they use.
        if kind != Kind::Security && priority < pref.min_priority {
            continue;
        }
        let Some(adapter) = sender.channels.get(channel) else {
            continue;
        };
        if let Some(reason) = adapter.unavailable() {
            log(
                &mut tx,
                Logged::new(n.id, n.user_id, channel, "skipped", Some(reason)),
            )
            .await?;
            continue;
        }
        if adapter.needs_address() {
            let skip = match binding(kernel, &mut tx, n.user_id, channel).await? {
                None => Some(NO_ADDRESS),
                Some((_, true)) => Some(SUSPENDED),
                Some((_, false)) => None,
            };
            if let Some(reason) = skip {
                log(
                    &mut tx,
                    Logged::new(n.id, n.user_id, channel, "skipped", Some(reason)),
                )
                .await?;
                continue;
            }
        }
        cap_lock(&mut tx, n.user_id, channel).await?;
        if let Some((reason, until)) =
            hold(&mut tx, &prefs, pref, n.user_id, channel, priority, kind).await?
        {
            let mut row = Logged::new(n.id, n.user_id, channel, "held", Some(reason));
            row.release_at = Some(until);
            log(&mut tx, row).await?;
            continue;
        }
        let mut row = Logged::new(n.id, n.user_id, channel, "queued", None);
        if channel == ChannelName::Email {
            // Taken on here, after the commit; the job takes it on only if
            // that never finishes.
            row.release_at = Some(lease());
            let id = log(&mut tx, row).await?;
            now.push(Due {
                id,
                notification_id: n.id,
                channel: channel.as_str().to_owned(),
                attempts: 0,
                status: "queued".into(),
            });
        } else {
            row.release_at = Some(Utc::now());
            log(&mut tx, row).await?;
        }
    }
    tx.commit().await?;
    // Should this fail, the row stays queued, and the job tries it once
    // its lease runs out.
    for due in now {
        if let Err(error) = send_due(kernel, sender, due, Some(reader)).await {
            tracing::warn!(%error, notification = %n.id, "an email notification waits");
        }
    }
    Ok(())
}

/// Turn one event into notifications, and queue them.
pub async fn handle(kernel: &Kernel, sender: &Sender, event: &Event) -> Result<()> {
    let company = event_company(&event.payload);
    let touched = route::subjects(kernel, event).await?;
    let mut candidates = route::built_in(kernel, event).await?;
    candidates.extend(route::subscribed(kernel, event, company, &touched).await?);
    let author = event.payload["user_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok());
    let candidates: Vec<Candidate> = route::one_each(candidates)
        .into_iter()
        .filter(|c| c.kind == Kind::Security || Some(c.user_id) != author)
        .collect();
    for c in candidates {
        let Ok(reader) = load_actor(kernel.pool(), c.user_id, None).await else {
            continue;
        };
        if reader.principal.is_service() {
            continue;
        }
        let Some(content) = route::check(kernel, &reader, company, &c).await? else {
            continue;
        };
        if let Some(stored) =
            store(kernel, Some(event), &event.topic, company, &c, &content).await?
        {
            deliver(kernel, sender, &reader, &stored).await?;
        }
    }
    Ok(())
}

/// The company an event is about: a command's input or output, or a
/// module event's payload, or an approval's own.
pub fn event_company(payload: &Value) -> Option<Uuid> {
    erpcraft_kernel::events::company_of(payload).or_else(|| {
        payload["company_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
    })
}

/// The outbox subscriber.
pub struct Notifier {
    pub sender: Arc<Sender>,
}

#[async_trait]
impl Subscriber for Notifier {
    fn name(&self) -> &'static str {
        "notifications"
    }

    fn wants(&self, topic: &str) -> bool {
        !route::ignored(topic) || topic == crate::SEND
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        if event.topic == crate::SEND {
            return crate::send_event(kernel, &self.sender, event).await;
        }
        handle(kernel, &self.sender, event).await
    }
}

/// A queued or failed send, taken on.
#[derive(Debug, sqlx::FromRow)]
struct Due {
    id: Uuid,
    notification_id: Uuid,
    channel: String,
    attempts: i32,
    status: String,
}

/// What one pass of [`run_due`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Released {
    /// Queued messages sent (or tried) for the first time.
    pub sent: usize,
    /// Summaries sent, each for one person and channel.
    pub summaries: usize,
    /// Held messages sent on their own, being the only one due.
    pub single: usize,
    /// Failed sends tried again.
    pub retried: usize,
    /// Rows that could not go out at all and were marked skipped.
    pub skipped: usize,
}

/// What one send of the job came to.
enum Step {
    Sent,
    Retried,
    Summary,
    Single,
    Skipped,
    Nothing,
}

impl Released {
    fn add(&mut self, step: Step) {
        match step {
            Step::Sent => self.sent += 1,
            Step::Retried => self.retried += 1,
            Step::Summary => self.summaries += 1,
            Step::Single => self.single += 1,
            Step::Skipped => self.skipped += 1,
            Step::Nothing => {}
        }
    }
}

/// Whether the module is turned off for the company.
async fn off_for(kernel: &Kernel, company: Option<Uuid>) -> Result<bool> {
    let Some(company) = company else {
        return Ok(false);
    };
    let mut conn = kernel.pool().acquire().await?;
    erpcraft_kernel::zone::is_off(kernel.registry(), &mut conn, crate::MODULE, company).await
}

/// The person the message goes to, if they can still be told.
async fn reader_of(kernel: &Kernel, user: Uuid) -> Option<Actor> {
    load_actor(kernel.pool(), user, None)
        .await
        .ok()
        .filter(|reader| !reader.principal.is_service())
}

const GONE: &str = "the person can no longer sign in";
const TURNED_OFF: &str = "notifications are turned off for this company";

/// Whether the reader may still see what the notification says.
async fn still_visible(kernel: &Kernel, reader: &Actor, n: &Stored) -> Result<bool> {
    if n.kind == Kind::Security.as_str() {
        return Ok(true);
    }
    if let Some(company) = n.company_id
        && !route::has_standing(reader, company)
    {
        return Ok(false);
    }
    if let Some(command) = &n.check_command {
        let input = n.check_input.clone().unwrap_or(Value::Null);
        return Ok(route::ask(kernel, reader, command, input).await.is_some());
    }
    if let (Some(resource), Some(record)) = (&n.resource, n.record_id) {
        return route::readable(kernel, reader, resource, record).await;
    }
    Ok(true)
}

/// The message as the reader may see it now: as stored, or the generic
/// line.
async fn visible_message(
    kernel: &Kernel,
    sender: &Sender,
    reader: &Actor,
    n: &Stored,
) -> Result<Message> {
    let mut message = n.message(sender);
    if !still_visible(kernel, reader, n).await? {
        message.title = route::GENERIC.to_owned();
        message.body.clear();
        message.link = None;
    }
    Ok(message)
}

/// Send on a channel, within [`SEND_TIMEOUT`].
async fn send_timed(
    sender: &Sender,
    channel: ChannelName,
    kernel: &Kernel,
    to: &Recipient<'_>,
    message: &Message,
) -> (std::result::Result<Sent, Failure>, i32) {
    match tokio::time::timeout(
        SEND_TIMEOUT,
        sender.channels.send(channel, kernel, to, message),
    )
    .await
    {
        Ok(done) => done,
        Err(_) => (
            Err(Failure {
                reason: format!("no answer within {} seconds", SEND_TIMEOUT.as_secs()),
                status_code: None,
                retry: true,
            }),
            i32::try_from(SEND_TIMEOUT.as_millis()).unwrap_or(i32::MAX),
        ),
    }
}

/// Count a send to a bound address: a success clears the failures, a
/// failure adds one, and the one that reaches [`SUSPEND_AFTER`] suspends
/// the address and tells its owner in the app.
async fn count_outcome(
    kernel: &Kernel,
    user: Uuid,
    channel: ChannelName,
    outcome: &std::result::Result<Sent, Failure>,
) -> Result<()> {
    match outcome {
        Ok(_) => {
            sqlx::query(
                "UPDATE notification_channel_binding SET failures = 0
                 WHERE user_id = $1 AND channel = $2 AND failures <> 0",
            )
            .bind(user)
            .bind(channel.as_str())
            .execute(kernel.pool())
            .await?;
        }
        Err(failure) if failure.retry => {
            let failures: Option<i32> = sqlx::query_scalar(
                "UPDATE notification_channel_binding SET failures = failures + 1,
                     suspended_at = CASE WHEN failures + 1 >= $3
                                         THEN COALESCE(suspended_at, now()) END
                 WHERE user_id = $1 AND channel = $2
                 RETURNING failures",
            )
            .bind(user)
            .bind(channel.as_str())
            .bind(SUSPEND_AFTER)
            .fetch_optional(kernel.pool())
            .await?;
            if failures == Some(SUSPEND_AFTER) {
                tell_suspended(kernel, user, channel).await?;
            }
        }
        Err(_) => {}
    }
    Ok(())
}

/// Tell a person, in the app only, that an address of theirs is
/// suspended.
async fn tell_suspended(kernel: &Kernel, user: Uuid, channel: ChannelName) -> Result<()> {
    let name = match channel {
        ChannelName::Sms => "phone number",
        ChannelName::Webhook => "webhook address",
        ChannelName::Teams => "Teams address",
        ChannelName::Slack => "Slack address",
        ChannelName::InApp | ChannelName::Email | ChannelName::Push => "address",
    };
    let mut tx = kernel.pool().begin().await?;
    let id = new_id();
    sqlx::query(
        "INSERT INTO notification (id, user_id, topic, kind, priority, title, body)
         VALUES ($1, $2, 'notification.binding_suspended', 'event', 'high', $3, $4)",
    )
    .bind(id)
    .bind(user)
    .bind(format!("Notifications to your {name} are paused"))
    .bind(format!(
        "It failed {SUSPEND_AFTER} times in a row. Check it and set it again in your \
         notification settings to resume."
    ))
    .execute(&mut *tx)
    .await?;
    let mut row = Logged::new(id, user, ChannelName::InApp, "sent", None);
    row.attempts = 1;
    log(&mut tx, row).await?;
    tx.commit().await?;
    Ok(())
}

async fn mark_skipped(kernel: &Kernel, ids: &[Uuid], reason: &str) -> Result<()> {
    sqlx::query(
        "UPDATE notification_delivery SET status = 'skipped', reason = $2, release_at = NULL
         WHERE id = ANY($1)",
    )
    .bind(ids)
    .bind(reason)
    .execute(kernel.pool())
    .await?;
    Ok(())
}

/// Send one queued or failed message that was taken on. `fresh`: the
/// reader, when the notification was checked for them a moment ago.
async fn send_due(
    kernel: &Kernel,
    sender: &Sender,
    due: Due,
    fresh: Option<&Actor>,
) -> Result<Step> {
    let Some(channel) = ChannelName::parse(&due.channel) else {
        mark_skipped(kernel, &[due.id], "the channel is not known").await?;
        return Ok(Step::Skipped);
    };
    let stored: Option<Stored> =
        sqlx::query_as(&format!("SELECT {STORED} FROM notification WHERE id = $1"))
            .bind(due.notification_id)
            .fetch_optional(kernel.pool())
            .await?;
    let Some(n) = stored else {
        return Ok(Step::Nothing);
    };
    if fresh.is_none() && off_for(kernel, n.company_id).await? {
        mark_skipped(kernel, &[due.id], TURNED_OFF).await?;
        return Ok(Step::Skipped);
    }
    let loaded;
    let (reader, message) = match fresh {
        Some(reader) => (reader, n.message(sender)),
        None => {
            let Some(reader) = reader_of(kernel, n.user_id).await else {
                mark_skipped(kernel, &[due.id], GONE).await?;
                return Ok(Step::Skipped);
            };
            loaded = reader;
            let message = visible_message(kernel, sender, &loaded, &n).await?;
            (&loaded, message)
        }
    };
    let needs_address = sender
        .channels
        .get(channel)
        .is_some_and(|c| c.needs_address());
    let mut conn = kernel.pool().acquire().await?;
    let bound = binding(kernel, &mut conn, n.user_id, channel).await?;
    drop(conn);
    let address = match bound {
        Some((_, true)) if needs_address => {
            mark_skipped(kernel, &[due.id], SUSPENDED).await?;
            return Ok(Step::Skipped);
        }
        None if needs_address => {
            mark_skipped(kernel, &[due.id], NO_ADDRESS).await?;
            return Ok(Step::Skipped);
        }
        Some((address, _)) => Some(address),
        None => None,
    };
    let to = Recipient {
        actor: reader,
        address: address.as_deref(),
    };
    let (outcome, ms) = send_timed(sender, channel, kernel, &to, &message).await;
    if needs_address {
        count_outcome(kernel, n.user_id, channel, &outcome).await?;
    }
    let attempts = due.attempts + 1;
    let (status, reason, code, release) = match &outcome {
        Ok(sent) => ("sent", None, sent.status_code, None),
        Err(f) if !f.retry => ("skipped", Some(f.reason.clone()), f.status_code, None),
        Err(f) if attempts < MAX_ATTEMPTS => (
            "failed",
            Some(f.reason.clone()),
            f.status_code,
            Some(retry_at(attempts)),
        ),
        // Given up: failed, and not tried again.
        Err(f) => ("failed", Some(f.reason.clone()), f.status_code, None),
    };
    sqlx::query(
        "UPDATE notification_delivery SET status = $2, reason = $3, attempts = $4,
             status_code = $5, duration_ms = $6, release_at = $7, attempted_at = now(),
             sent_at = CASE WHEN $2 = 'sent' THEN now() END
         WHERE id = $1",
    )
    .bind(due.id)
    .bind(status)
    .bind(reason)
    .bind(attempts)
    .bind(code)
    .bind(ms)
    .bind(release)
    .execute(kernel.pool())
    .await?;
    Ok(if due.status == "failed" {
        Step::Retried
    } else {
        Step::Sent
    })
}

/// Send what is due: queued sends, failed sends whose time to try again has
/// come, and held messages whose wait is over, as one summary per person
/// and channel. Many at once; a row another pass took on is skipped.
pub async fn run_due(kernel: &Kernel, sender: &Arc<Sender>) -> Result<Released> {
    let mut done = Released::default();
    let taken: Vec<Due> = sqlx::query_as(
        "UPDATE notification_delivery d SET release_at = $1
         WHERE d.id IN (SELECT id FROM notification_delivery
                        WHERE status IN ('queued', 'failed') AND release_at <= now()
                          AND NOT is_summary AND notification_id IS NOT NULL
                        ORDER BY release_at LIMIT $2
                        FOR UPDATE SKIP LOCKED)
         RETURNING d.id, d.notification_id, d.channel, d.attempts, d.status",
    )
    .bind(lease())
    .bind(BATCH)
    .fetch_all(kernel.pool())
    .await?;
    let groups: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT user_id, channel FROM notification_delivery
         WHERE status = 'held' AND release_at <= now() ORDER BY user_id, channel LIMIT $1",
    )
    .bind(BATCH)
    .fetch_all(kernel.pool())
    .await?;

    let gate = Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    for due in taken {
        let (kernel, sender, gate) = (kernel.clone(), sender.clone(), gate.clone());
        tasks.spawn(async move {
            let _turn = gate.acquire_owned().await;
            send_due(&kernel, &sender, due, None).await
        });
    }
    for (user, channel) in groups {
        let Some(channel) = ChannelName::parse(&channel) else {
            continue;
        };
        let (kernel, sender, gate) = (kernel.clone(), sender.clone(), gate.clone());
        tasks.spawn(async move {
            let _turn = gate.acquire_owned().await;
            release(&kernel, &sender, user, channel).await
        });
    }
    while let Some(joined) = tasks.join_next().await {
        match joined {
            Ok(Ok(step)) => done.add(step),
            Ok(Err(error)) => tracing::warn!(%error, "a notification was not released"),
            Err(error) => tracing::error!(%error, "releasing a notification panicked"),
        }
    }
    Ok(done)
}

/// Send one person's held messages on one channel.
async fn release(
    kernel: &Kernel,
    sender: &Sender,
    user: Uuid,
    channel: ChannelName,
) -> Result<Step> {
    let held: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "UPDATE notification_delivery d SET release_at = $3
         WHERE d.id IN (SELECT id FROM notification_delivery
                        WHERE user_id = $1 AND channel = $2 AND status = 'held'
                          AND release_at <= now()
                        FOR UPDATE SKIP LOCKED)
         RETURNING d.id, d.notification_id",
    )
    .bind(user)
    .bind(channel.as_str())
    .bind(lease())
    .fetch_all(kernel.pool())
    .await?;
    if held.is_empty() {
        return Ok(Step::Nothing);
    }
    let ids: Vec<Uuid> = held.iter().map(|(id, _)| *id).collect();
    let Some(reader) = reader_of(kernel, user).await else {
        // A person who can no longer sign in is told nothing more.
        mark_skipped(kernel, &ids, GONE).await?;
        return Ok(Step::Skipped);
    };
    let all: Vec<Stored> = sqlx::query_as(&format!(
        "SELECT {STORED} FROM notification WHERE id = ANY($1) ORDER BY created_at, id"
    ))
    .bind(held.iter().map(|(_, n)| *n).collect::<Vec<Uuid>>())
    .fetch_all(kernel.pool())
    .await?;
    // Those of a company that turned the module off are passed by.
    let mut notes = vec![];
    let mut off = vec![];
    for n in all {
        if off_for(kernel, n.company_id).await? {
            off.extend(held.iter().filter(|(_, of)| *of == n.id).map(|(id, _)| *id));
        } else {
            notes.push(n);
        }
    }
    if !off.is_empty() {
        mark_skipped(kernel, &off, TURNED_OFF).await?;
    }
    let ids: Vec<Uuid> = held
        .iter()
        .filter(|(_, n)| notes.iter().any(|s| s.id == *n))
        .map(|(id, _)| *id)
        .collect();
    if notes.is_empty() {
        return Ok(Step::Skipped);
    }
    let company = notes.first().and_then(|n| n.company_id);
    let mut conn = kernel.pool().acquire().await?;
    let prefs = prefs::resolve(&mut conn, user, company).await?;
    let bound = binding(kernel, &mut conn, user, channel).await?;
    drop(conn);
    // Still quiet (the hours were changed, or this was held for the cap
    // during them): wait for them to end.
    if let Some(until) = prefs.quiet_until(Utc::now()) {
        sqlx::query("UPDATE notification_delivery SET release_at = $2 WHERE id = ANY($1)")
            .bind(&ids)
            .bind(until)
            .execute(kernel.pool())
            .await?;
        return Ok(Step::Nothing);
    }
    let needs_address = sender
        .channels
        .get(channel)
        .is_some_and(|c| c.needs_address());
    let address = match bound {
        Some((_, true)) if needs_address => {
            mark_skipped(kernel, &ids, SUSPENDED).await?;
            return Ok(Step::Skipped);
        }
        None if needs_address => {
            mark_skipped(kernel, &ids, NO_ADDRESS).await?;
            return Ok(Step::Skipped);
        }
        Some((address, _)) => Some(address),
        None => None,
    };
    // Each checked again: what the reader no longer may see is the
    // generic line.
    let mut messages = Vec::with_capacity(notes.len());
    for n in &notes {
        messages.push(visible_message(kernel, sender, &reader, n).await?);
    }
    let to = Recipient {
        actor: &reader,
        address: address.as_deref(),
    };
    let (message, single) = match messages.as_slice() {
        [one] => (one.clone(), true),
        _ => (summary(sender, &messages), false),
    };
    let (outcome, ms) = send_timed(sender, channel, kernel, &to, &message).await;
    if needs_address {
        count_outcome(kernel, user, channel, &outcome).await?;
    }
    match outcome {
        Ok(sent) if single => {
            sqlx::query(
                "UPDATE notification_delivery SET status = 'sent', sent_at = now(),
                     attempted_at = now(), attempts = attempts + 1, status_code = $2,
                     duration_ms = $3, release_at = NULL
                 WHERE id = ANY($1)",
            )
            .bind(&ids)
            .bind(sent.status_code)
            .bind(ms)
            .execute(kernel.pool())
            .await?;
            Ok(Step::Single)
        }
        Ok(sent) => {
            let mut tx = kernel.pool().begin().await?;
            let summary_id = log(
                &mut tx,
                Logged {
                    notification: None,
                    user,
                    channel,
                    status: "sent",
                    reason: Some(format!("summary of {}", ids.len())),
                    is_summary: true,
                    attempts: 1,
                    status_code: sent.status_code,
                    duration_ms: Some(ms),
                    release_at: None,
                },
            )
            .await?;
            sqlx::query(
                "UPDATE notification_delivery SET status = 'summarized', summary_id = $2,
                     sent_at = now(), release_at = NULL
                 WHERE id = ANY($1)",
            )
            .bind(&ids)
            .bind(summary_id)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok(Step::Summary)
        }
        Err(failure) => {
            tracing::warn!(%user, channel = channel.as_str(), reason = failure.reason,
                "held notifications were not sent");
            // Tried again shortly, up to MAX_ATTEMPTS; one that cannot be
            // carried at all is skipped. The reason is the last one.
            sqlx::query(
                "UPDATE notification_delivery SET attempts = attempts + 1, attempted_at = now(),
                     reason = $3, status_code = $5,
                     status = CASE WHEN NOT $4 THEN 'skipped'
                                   WHEN attempts + 1 >= $6 THEN 'failed'
                                   ELSE 'held' END,
                     release_at = CASE WHEN NOT $4 OR attempts + 1 >= $6 THEN NULL
                                       ELSE $2 END
                 WHERE id = ANY($1)",
            )
            .bind(&ids)
            .bind(retry_at(2))
            .bind(failure.reason.chars().take(500).collect::<String>())
            .bind(failure.retry)
            .bind(failure.status_code)
            .bind(MAX_ATTEMPTS)
            .execute(kernel.pool())
            .await?;
            Ok(Step::Nothing)
        }
    }
}

/// One message that lists many.
fn summary(sender: &Sender, messages: &[Message]) -> Message {
    let top = messages
        .iter()
        .map(|m| m.priority)
        .max()
        .unwrap_or(Priority::Normal);
    let mut body: Vec<String> = messages
        .iter()
        .take(SUMMARY_LINES)
        .map(|m| format!("- [{}] {}", m.priority.as_str(), m.title))
        .collect();
    if messages.len() > SUMMARY_LINES {
        body.push(format!("and {} more", messages.len() - SUMMARY_LINES));
    }
    let company = messages.first().and_then(|m| m.company_id);
    Message {
        id: None,
        title: format!("{} notifications while you were away", messages.len()),
        body: body.join("\n"),
        link: sender.full_link(Some("/notifications")),
        priority: top,
        topic: "notification.summary".into(),
        company_id: company,
    }
}

/// The name of the background job that sends.
pub const JOB: &str = "notifications.release";

/// The background job: [`run_due`] every half minute.
pub struct Release {
    pub sender: Arc<Sender>,
}

#[async_trait]
impl erpcraft_kernel::jobs::Job for Release {
    fn name(&self) -> &'static str {
        JOB
    }

    fn every(&self) -> std::time::Duration {
        std::time::Duration::from_secs(30)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        run_due(kernel, &self.sender).await.map(|_| ())
    }
}

/// The name of the background job that removes old notifications.
pub const PURGE_JOB: &str = "notifications.purge";

/// Days notifications are kept, as [`KEEP_DAYS_ENV`] says.
pub fn keep_days() -> i32 {
    std::env::var(KEEP_DAYS_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|days: &i32| *days > 0)
        .unwrap_or(KEEP_DAYS)
}

/// Remove notifications and delivery rows older than [`keep_days`], and
/// the record of sends older than a day, a batch at a time. How many
/// notifications and delivery rows went.
pub async fn purge(kernel: &Kernel, days: i32) -> Result<(u64, u64)> {
    let mut removed = (0, 0);
    loop {
        let gone = sqlx::query(
            "DELETE FROM notification_delivery WHERE id IN (
                 SELECT id FROM notification_delivery
                 WHERE created_at < now() - make_interval(days => $1) LIMIT 5000)",
        )
        .bind(days)
        .execute(kernel.pool())
        .await?
        .rows_affected();
        removed.1 += gone;
        if gone < 5000 {
            break;
        }
    }
    loop {
        let gone = sqlx::query(
            "DELETE FROM notification WHERE id IN (
                 SELECT id FROM notification
                 WHERE created_at < now() - make_interval(days => $1) LIMIT 5000)",
        )
        .bind(days)
        .execute(kernel.pool())
        .await?
        .rows_affected();
        removed.0 += gone;
        if gone < 5000 {
            break;
        }
    }
    sqlx::query("DELETE FROM notification_send WHERE created_at < now() - interval '1 day'")
        .execute(kernel.pool())
        .await?;
    Ok(removed)
}

/// The background job: [`purge`] every hour.
pub struct Purge;

#[async_trait]
impl erpcraft_kernel::jobs::Job for Purge {
    fn name(&self) -> &'static str {
        PURGE_JOB
    }

    fn every(&self) -> std::time::Duration {
        std::time::Duration::from_secs(3600)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        purge(kernel, keep_days()).await.map(|_| ())
    }
}
