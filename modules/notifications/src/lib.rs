//! Notifications: telling a person what they should know.
//!
//! A silo-zone module. It learns of what happened from the outbox, reaches
//! other modules only through their published commands and events, and can
//! be turned off per company. See `ARCHITECTURE.md`, "Notifications", and
//! the modules' own documentation:
//!
//! - [`route`]: who hears about an event, and what each may be told;
//! - [`dispatch`]: the channels, the holding back (quiet hours, the daily
//!   summary, the hourly cap) and the delivery log;
//! - [`channels`]: the adapters (in the app, email, webhook, Teams, Slack,
//!   SMS, push);
//! - [`push`]: a person's devices for push;
//! - [`prefs`]: a person's choices and a company's defaults.
//!
//! Buttons (approve, claim) are not links that act: a link only opens the
//! notification in the app, and the button there runs `notification.act`
//! as the person signed in. The command and its input are kept on the
//! server with the notification, bound to the person it was sent to, so
//! nothing in a URL can be replayed, forwarded or altered; the command runs
//! with that person's rights, by the same path as any command, once.

pub mod channels;
pub mod dispatch;
pub mod prefs;
pub mod push;
pub mod route;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, NaiveTime, Utc};
use erpcraft_kernel::command::{Options, execute_with};
use erpcraft_kernel::entity::{DEFAULT_LIMIT, MAX_LIMIT};
use erpcraft_kernel::secret::{Secret, SecretColumn, SecretContext};
use erpcraft_kernel::zone::Zone;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, Error, Event, JsonSchema, Kernel, Migration, Module,
    Result, Subscriber, Uuid, async_trait, command, egress, scheduler, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::channels::{Channels, Http, HttpSms, PushGateway, SmsProvider};
use crate::dispatch::{Notifier, Release, Sender};
use crate::prefs::{ChannelName, ChannelPref, Preferences, Priority, QuietHours, Source};
use crate::route::{Candidate, Kind, Probe, Render};

/// The command for wires and agents, and the topic its event is handled
/// under.
pub const SEND: &str = "notification.send";
/// The right to send notifications to others (`notification.send`).
pub const SEND_RIGHT: &str = "notification:send";
/// The right to set a company's defaults, subscribe others and roles, and
/// read others' delivery logs.
pub const MANAGE: &str = "notification:manage";
/// The right to send a message marked as about the security of its
/// readers' own accounts (never held back), for all companies.
/// Administrators hold it too.
pub const SECURITY_RIGHT: &str = "notification:send_security";
/// The module's name.
pub const MODULE: &str = "notifications";
/// Set to a number to change how many times a person may run
/// `notification.send` in an hour.
pub const SENDS_PER_HOUR_ENV: &str = "ERPCRAFT_NOTIFICATIONS_SENDS_PER_HOUR";
/// How many times a person may run `notification.send` in an hour unless
/// [`SENDS_PER_HOUR_ENV`] says.
pub const SENDS_PER_HOUR: i64 = 120;

/// How many sends a person may make an hour.
pub fn sends_per_hour() -> i64 {
    std::env::var(SENDS_PER_HOUR_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n: &i64| *n > 0)
        .unwrap_or(SENDS_PER_HOUR)
}

fn migrations() -> Vec<Migration> {
    vec![
        Migration {
            version: 1,
            name: "notifications",
            sql: include_str!("../migrations/0001_notifications.sql"),
        },
        Migration {
            version: 2,
            name: "release",
            sql: include_str!("../migrations/0002_release.sql"),
        },
        Migration {
            version: 3,
            name: "sealed_address",
            sql: include_str!("../migrations/0003_sealed_address.sql"),
        },
        Migration {
            version: 4,
            name: "push",
            sql: include_str!("../migrations/0004_push.sql"),
        },
        Migration {
            version: 5,
            name: "push_digest_key",
            sql: include_str!("../migrations/0005_push_digest_key.sql"),
        },
    ]
}

fn jobs(sender: &Arc<Sender>) -> Vec<Arc<dyn erpcraft_kernel::jobs::Job>> {
    vec![
        Arc::new(Release {
            sender: sender.clone(),
        }),
        Arc::new(dispatch::Purge),
    ]
}

pub struct NotificationsModule {
    sender: Arc<Sender>,
}

impl NotificationsModule {
    /// The channels as the environment sets them up, read once, now: the
    /// SMS gateway ([`channels::SMS_URL`]), private addresses for
    /// development ([`channels::ALLOW_PRIVATE`]), the egress allowlist
    /// (`ERPCRAFT_EGRESS_ALLOW`) and the server's public URL
    /// (`ERPCRAFT_PUBLIC_URL`), for links in messages sent outside the app.
    pub fn from_env() -> Self {
        let allow_private = std::env::var(channels::ALLOW_PRIVATE).is_ok_and(|v| v == "1");
        let sms = HttpSms::from_env().map(|p| Arc::new(p) as Arc<dyn SmsProvider>);
        let public_url = std::env::var("ERPCRAFT_PUBLIC_URL")
            .ok()
            .map(|u| u.trim().trim_end_matches('/').to_owned())
            .filter(|u| !u.is_empty());
        Self::with_push(allow_private, sms, PushGateway::from_env(), public_url)
    }

    /// Say directly how the channels are set up: with an SMS provider of
    /// the installation's own, for one.
    pub fn with(
        allow_private: bool,
        sms: Option<Arc<dyn SmsProvider>>,
        public_url: Option<String>,
    ) -> Self {
        Self::with_push(allow_private, sms, None, public_url)
    }

    /// [`NotificationsModule::with`], with a push gateway
    /// ([`channels::PUSH_URL`]).
    pub fn with_push(
        allow_private: bool,
        sms: Option<Arc<dyn SmsProvider>>,
        push: Option<PushGateway>,
        public_url: Option<String>,
    ) -> Self {
        let http = Arc::new(Http::new(allow_private, egress::env_list()));
        NotificationsModule {
            sender: Arc::new(Sender {
                channels: Channels::new(http, sms, push.map(Arc::new)),
                public_url,
            }),
        }
    }
}

/// Send what is due now, as the background job does: queued sends, failed
/// sends whose time has come, and held messages as summaries. For tests
/// and tools.
pub async fn run_due(kernel: &Kernel, module: &NotificationsModule) -> Result<dispatch::Released> {
    dispatch::run_due(kernel, &module.sender).await
}

/// Run the module's background job now, as installed in `kernel`: what
/// [`run_due`] does, with the channels as the server set them up when it
/// started. For tests and tools.
pub async fn run_due_now(kernel: &Kernel) -> Result<()> {
    match kernel
        .registry()
        .jobs()
        .iter()
        .find(|job| job.name() == dispatch::JOB)
    {
        Some(job) => job.run(kernel).await,
        None => Err(Error::internal("the notifications module is not installed")),
    }
}

impl Module for NotificationsModule {
    fn secret_columns(&self) -> Vec<SecretColumn> {
        vec![SecretColumn {
            table: "notification_channel_binding",
            legacy: "address_legacy",
            sealed: "address_sealed",
            row: "user_id::text || '/' || channel",
            company: "NULL",
        }]
    }

    fn catalogues(&self) -> Vec<(&'static str, &'static str)> {
        erpcraft_kernel::catalogues!()
    }

    fn name(&self) -> &'static str {
        MODULE
    }

    fn zone(&self) -> Zone {
        Zone::Silo
    }

    /// So a command on one notification or subscription is known to act in
    /// its company, and the module off for one company refuses it there
    /// only. A person's preferences and addresses are no company's: their
    /// commands are personal (`CommandSpec::personal`).
    fn owned_resources(&self) -> Vec<erpcraft_kernel::OwnedResource> {
        use erpcraft_kernel::OwnedResource;
        vec![
            OwnedResource::new("notification", "notification", "company_id"),
            OwnedResource::new("subscription", "notification_subscription", "company_id"),
        ]
    }

    fn migrations(&self) -> Vec<Migration> {
        migrations()
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(List),
            command(Read),
            command(ReadAll),
            command(Act),
            command(Deliveries),
            command(Send),
            command(SetPreference),
            command(GetPreference),
            command(Subscribe),
            command(Unsubscribe),
            command(Subscriptions),
            command(SetBinding {
                sender: self.sender.clone(),
            }),
            command(Bindings),
            command(push::Register),
            command(push::Devices),
            command(push::Remove),
        ]
    }

    fn subscribers(&self) -> Vec<Arc<dyn Subscriber>> {
        vec![Arc::new(Notifier {
            sender: self.sender.clone(),
        })]
    }

    fn jobs(&self) -> Vec<Arc<dyn erpcraft_kernel::jobs::Job>> {
        jobs(&self.sender)
    }
}

fn page(limit: Option<i64>, offset: Option<i64>) -> (i64, i64) {
    (
        limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
        offset.unwrap_or(0).max(0),
    )
}

/// Whether the actor is the person, or the person at the device acting.
fn is_person(ctx: &Ctx<'_>, user: Uuid) -> bool {
    ctx.actor.parties().any(|p| p == user)
}

/// Whether the actor may read the record, by the same rule as live
/// updates. A record that does not exist is not readable.
async fn may_read(kernel: &Kernel, ctx: &Ctx<'_>, resource: &str, id: Uuid) -> Result<bool> {
    route::readable(kernel, ctx.actor, resource, id).await
}

/// Of `people`, the active persons who hold a role in `company` (or for
/// every company), or are administrators.
async fn in_company(
    conn: &mut erpcraft_kernel::PgConnection,
    people: &[Uuid],
    company: Uuid,
) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT u.id FROM app_user u
         WHERE u.id = ANY($1) AND u.active AND u.kind = 'person'
           AND (u.is_admin OR EXISTS (
                SELECT 1 FROM role_assignment ra WHERE ra.user_id = u.id
                  AND (ra.company_id IS NULL OR ra.company_id = $2)))
         ORDER BY u.id",
    )
    .bind(people)
    .bind(company)
    .fetch_all(&mut *conn)
    .await?)
}

fn check_resource(ctx: &Ctx<'_>, resource: &str) -> Result<()> {
    let registry = ctx.kernel.registry();
    if registry.entity(resource).is_ok() || registry.doc_type(resource).is_ok() {
        Ok(())
    } else {
        Err(Error::field(
            "resource",
            "must be an entity or a document type",
        ))
    }
}

// ------------------------------------------------------------------- inbox

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct NotificationView {
    pub id: Uuid,
    pub company_id: Option<Uuid>,
    /// The event it came from, or `notification.send`.
    pub topic: String,
    /// `event`, or `security`: about the reader's own account.
    pub kind: String,
    /// `low`, `normal`, `high` or `urgent`.
    pub priority: String,
    pub title: String,
    pub body: String,
    /// What it is about, when the reader may read it.
    pub resource: Option<String>,
    pub record_id: Option<Uuid>,
    /// A path in the app.
    pub link: Option<String>,
    /// Buttons: `{key, label, command, input}`, run with
    /// `notification.act`. Those already used are left out.
    pub actions: Value,
    pub actions_expire_at: Option<DateTime<Utc>>,
    pub read_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

const VIEW: &str = "n.id, n.company_id, n.topic, n.kind, n.priority, n.title, n.body, n.resource,
    n.record_id, n.link,
    COALESCE((SELECT jsonb_agg(a) FROM jsonb_array_elements(n.actions) a
              WHERE NOT EXISTS (SELECT 1 FROM notification_action_run r
                                WHERE r.notification_id = n.id AND r.action_key = a->>'key')),
             '[]') AS actions,
    n.actions_expire_at, n.read_at, n.created_at";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only those not read yet.
    #[serde(default)]
    unread_only: bool,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Notifications to skip, for paging.
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct Inbox {
    items: Vec<NotificationView>,
    total: i64,
    /// How many are not read yet.
    unread: i64,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Inbox;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "notification.list",
            "The caller's own notifications, the latest first, with how many are unread. A \
             notification shows only what its reader may see; buttons already used are left \
             out.",
        )
        .label("Notifications")
        .resource("notification")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Inbox> {
        let user = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        let (limit, offset) = page(input.limit, input.offset);
        let filter = if input.unread_only {
            "AND n.read_at IS NULL"
        } else {
            ""
        };
        let (total, unread): (i64, i64) = sqlx::query_as(&format!(
            "SELECT count(*) FILTER (WHERE true {filter}), count(*) FILTER (WHERE read_at IS NULL)
             FROM notification n WHERE user_id = $1"
        ))
        .bind(user)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let items = sqlx::query_as(&format!(
            "SELECT {VIEW} FROM notification n WHERE n.user_id = $1 {filter}
             ORDER BY n.created_at DESC, n.id DESC LIMIT $2 OFFSET $3"
        ))
        .bind(user)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Inbox {
            items,
            total,
            unread,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdInput {
    /// Notification id.
    id: Uuid,
}

struct Read;

#[async_trait]
impl Command for Read {
    type Input = IdInput;
    type Output = NotificationView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "notification.read",
            "Mark one of the caller's notifications as read. Reading it again changes nothing.",
        )
        .label("Mark read")
        .resource("notification")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<NotificationView> {
        let user = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        let marked = sqlx::query(
            "UPDATE notification SET read_at = now()
             WHERE id = $1 AND user_id = $2 AND read_at IS NULL",
        )
        .bind(input.id)
        .bind(user)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if marked == 0 {
            ctx.no_change();
        }
        sqlx::query_as(&format!(
            "SELECT {VIEW} FROM notification n WHERE n.id = $1 AND n.user_id = $2"
        ))
        .bind(input.id)
        .bind(user)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("notification"))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadAllInput {
    /// Only those created up to this moment: what the reader saw. All
    /// when omitted.
    before: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema)]
struct ReadAll_ {
    /// How many were marked read.
    marked: u64,
}

struct ReadAll;

#[async_trait]
impl Command for ReadAll {
    type Input = ReadAllInput;
    type Output = ReadAll_;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "notification.read_all",
            "Mark all of the caller's unread notifications as read, or those created up to a \
             moment.",
        )
        .label("Mark all read")
        .personal()
        .resource("notification")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReadAllInput) -> Result<ReadAll_> {
        let user = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        let marked = sqlx::query(
            "UPDATE notification SET read_at = now()
             WHERE user_id = $1 AND read_at IS NULL AND ($2::timestamptz IS NULL OR created_at <= $2)",
        )
        .bind(user)
        .bind(input.before)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if marked == 0 {
            ctx.no_change();
        }
        Ok(ReadAll_ { marked })
    }
}

// --------------------------------------------------------------------- act

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ActInput {
    /// Notification id.
    id: Uuid,
    /// The button's `key`, as the notification lists it.
    action: String,
}

#[derive(Serialize, JsonSchema)]
struct Acted {
    notification_id: Uuid,
    action: String,
    /// The command the button ran.
    command: String,
    /// What it returned.
    output: Value,
    /// It waits for approval instead of having run.
    pending_approval: bool,
}

#[derive(sqlx::FromRow)]
struct Buttons {
    user_id: Uuid,
    actions: Value,
    actions_expire_at: Option<DateTime<Utc>>,
}

struct Act;

#[async_trait]
impl Command for Act {
    type Input = ActInput;
    type Output = Acted;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "notification.act",
            "Press a button of one of the caller's notifications (approve, claim): run the \
             command it names with the input kept on the server, as the caller, with the \
             caller's rights and by the same path as calling that command directly. A button \
             works once, only for the person the notification was sent to, and only until it \
             expires (7 days); pressing it again is refused. The notification is marked read.",
        )
        .label("Press button")
        .resource("notification")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ActInput) -> Result<Acted> {
        // The button is claimed first, in a short transaction of its own
        // that commits, and the command runs after: no lock is held while
        // it runs on its own connection.
        let mut claim = ctx.kernel.pool().begin().await?;
        let buttons: Option<Buttons> = sqlx::query_as(
            "SELECT user_id, actions, actions_expire_at FROM notification WHERE id = $1
             FOR UPDATE",
        )
        .bind(input.id)
        .fetch_optional(&mut *claim)
        .await?;
        // Another person's notification is answered as one that does not
        // exist.
        let buttons = buttons
            .filter(|b| is_person(ctx, b.user_id))
            .ok_or_else(|| Error::not_found("notification"))?;
        let actions: Vec<route::Action> =
            serde_json::from_value(buttons.actions).unwrap_or_default();
        let action = actions
            .into_iter()
            .find(|a| a.key == input.action)
            .ok_or_else(|| Error::field("action", "is not a button of this notification"))?;
        if buttons.actions_expire_at.is_none_or(|at| at <= Utc::now()) {
            return Err(Error::state(
                "this button has expired; open the record and act there",
            ));
        }
        let first = sqlx::query(
            "INSERT INTO notification_action_run (notification_id, action_key) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(input.id)
        .bind(&action.key)
        .execute(&mut *claim)
        .await?
        .rows_affected();
        if first == 0 {
            return Err(Error::state("this button was already used"));
        }
        claim.commit().await?;
        // The command runs as any call of it would, as the caller. Its own
        // idempotency key makes a second run, should this command fail to
        // commit after it, return the first result.
        let options = Options {
            idempotency_key: Some(format!("notification.act:{}:{}", input.id, action.key)),
            origin: ctx.origin().clone(),
            ..Options::default()
        };
        let outcome = match execute_with(
            ctx.kernel,
            ctx.actor,
            &action.command,
            action.input.clone(),
            options,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                // It did not run: the button may be pressed again.
                sqlx::query(
                    "DELETE FROM notification_action_run
                     WHERE notification_id = $1 AND action_key = $2 AND output IS NULL",
                )
                .bind(input.id)
                .bind(&action.key)
                .execute(ctx.kernel.pool())
                .await?;
                return Err(error);
            }
        };
        sqlx::query(
            "UPDATE notification_action_run SET output = $3
             WHERE notification_id = $1 AND action_key = $2",
        )
        .bind(input.id)
        .bind(&action.key)
        .bind(json!({ "pending_approval": outcome.pending_approval }))
        .execute(&mut *ctx.conn)
        .await?;
        sqlx::query("UPDATE notification SET read_at = COALESCE(read_at, now()) WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        Ok(Acted {
            notification_id: input.id,
            action: action.key,
            command: action.command,
            output: outcome.output,
            pending_approval: outcome.pending_approval,
        })
    }
}

// -------------------------------------------------------------- deliveries

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeliveriesInput {
    /// The person; the caller when omitted. Another person's log takes
    /// notification:manage for all companies.
    user_id: Option<Uuid>,
    /// Only the deliveries of this notification.
    notification_id: Option<Uuid>,
    /// Only those of the notification made for this outbox event.
    event_id: Option<Uuid>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Rows to skip, for paging.
    offset: Option<i64>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct DeliveryView {
    id: Uuid,
    /// Null for a summary.
    notification_id: Option<Uuid>,
    /// The notification's title; for a summary, how many it carried.
    title: Option<String>,
    user_id: Uuid,
    /// `in_app`, `email`, `sms`, `webhook`, `teams`, `slack` or `push`.
    channel: String,
    /// `sent`, `held`, `summarized`, `failed` or `skipped`.
    status: String,
    /// Why it is held (`quiet`, `daily`, `cap`), failed or skipped.
    reason: Option<String>,
    is_summary: bool,
    /// The summary it went out in.
    summary_id: Option<Uuid>,
    attempts: i32,
    /// What the receiver answered, for the HTTP channels.
    status_code: Option<i32>,
    duration_ms: Option<i32>,
    /// When a held message goes out, or a failed one is tried again.
    release_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    sent_at: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema)]
struct DeliveryLog {
    items: Vec<DeliveryView>,
    total: i64,
    /// Whether, among these, the person was told: on some channel the
    /// message was sent, or went out in a summary.
    told: bool,
}

struct Deliveries;

#[async_trait]
impl Command for Deliveries {
    type Input = DeliveriesInput;
    type Output = DeliveryLog;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "notification.deliveries",
            "The delivery log, which answers \"was this person told?\": for each notification \
             and channel, whether it was sent, held (quiet hours, the daily summary, the \
             hourly cap) and when it goes out, summarized (and in which summary), failed or \
             skipped, with the receiver's answer and how long it took. The caller's own; \
             another person's takes notification:manage for all companies.",
        )
        .label("Delivery log")
        .resource("notification")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DeliveriesInput) -> Result<DeliveryLog> {
        let own = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        let user = input.user_id.unwrap_or(own);
        if !is_person(ctx, user) {
            ctx.actor.require_global(MANAGE)?;
        }
        let (limit, offset) = page(input.limit, input.offset);
        let filter = "d.user_id = $1
            AND ($2::uuid IS NULL OR d.notification_id = $2)
            AND ($3::uuid IS NULL OR n.event_id = $3)";
        let (total, told): (i64, bool) = sqlx::query_as(&format!(
            "SELECT count(*), COALESCE(bool_or(d.status IN ('sent', 'summarized')), false)
             FROM notification_delivery d LEFT JOIN notification n ON n.id = d.notification_id
             WHERE {filter}"
        ))
        .bind(user)
        .bind(input.notification_id)
        .bind(input.event_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let items = sqlx::query_as(&format!(
            "SELECT d.id, d.notification_id, COALESCE(n.title, d.reason) AS title, d.user_id,
                    d.channel, d.status, d.reason, d.is_summary, d.summary_id, d.attempts,
                    d.status_code, d.duration_ms, d.release_at, d.created_at, d.sent_at
             FROM notification_delivery d LEFT JOIN notification n ON n.id = d.notification_id
             WHERE {filter}
             ORDER BY d.created_at DESC, d.id DESC LIMIT $4 OFFSET $5"
        ))
        .bind(user)
        .bind(input.notification_id)
        .bind(input.event_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(DeliveryLog { items, total, told })
    }
}

// -------------------------------------------------------------------- send

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SendInput {
    /// The people it goes to. With a company, only those who hold a role in
    /// it (or are administrators) are told; the others are left out.
    #[serde(default)]
    user_ids: Vec<Uuid>,
    /// And the holders of this role, for the company.
    role_id: Option<Uuid>,
    /// The company it is about; its defaults apply to people who chose
    /// nothing. Sending takes notification:send for it, or for all
    /// companies when omitted.
    company_id: Option<Uuid>,
    /// One line, at most 200 characters.
    title: String,
    /// At most 2,000 characters.
    #[serde(default)]
    body: String,
    /// `normal` when omitted.
    priority: Option<Priority>,
    /// The type of the record it is about: an entity or a document type.
    resource: Option<String>,
    /// The record it is about. A reader who may not read it is sent a
    /// generic line instead of the title and text.
    record_id: Option<Uuid>,
    /// A path in the app, starting with `/`. The record's page when
    /// omitted.
    link: Option<String>,
    /// About the security of the readers' own accounts: never held back.
    /// Takes notification:send_security (administrators hold it).
    #[serde(default)]
    security: bool,
}

#[derive(Serialize, JsonSchema)]
struct Queued {
    /// How many people it was addressed to (those with standing in the
    /// company), before their preferences and what they may see are
    /// applied.
    recipients: usize,
}

struct Send;

#[async_trait]
impl Command for Send {
    type Input = SendInput;
    type Output = Queued;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            SEND,
            "Notify people, or the holders of a role, of something: for wires and agents. It \
             goes out once the command commits, on each reader's channels as they chose, and \
             shows a record's title and text only to readers who may read the record; others \
             get a generic line. Only people who hold a role in the company are told. Takes \
             notification:send for the company (for all companies without one); a security \
             message takes notification:send_security. A person sends at most a set number \
             an hour (120 unless the server says otherwise).",
        )
        .permission(SEND_RIGHT)
        .label("Notify")
        .resource("notification")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SendInput) -> Result<Queued> {
        match input.company_id {
            Some(company) => ctx.require(SEND_RIGHT, company)?,
            None => ctx.actor.require_global(SEND_RIGHT)?,
        }
        if input.security {
            ctx.actor.require_global(SECURITY_RIGHT)?;
        }
        if input.title.contains(['\r', '\n']) || input.title.trim().is_empty() {
            return Err(Error::field("title", "must be one line, not empty"));
        }
        if input.title.chars().count() > 200 {
            return Err(Error::field("title", "is at most 200 characters"));
        }
        if input.body.chars().count() > 2000 {
            return Err(Error::field("body", "is at most 2,000 characters"));
        }
        if let Some(link) = &input.link
            && (!link.starts_with('/') || link.starts_with("//") || link.contains(['\r', '\n']))
        {
            return Err(Error::field(
                "link",
                "must be a path in the app, starting with a single /",
            ));
        }
        match (&input.resource, input.record_id) {
            (Some(resource), Some(record)) => {
                check_resource(ctx, resource)?;
                // The sender must see the record themselves.
                if !may_read(ctx.kernel, ctx, resource, record).await? {
                    return Err(Error::not_found("record"));
                }
            }
            (None, None) => {}
            _ => {
                return Err(Error::validation("resource and record_id go together"));
            }
        }
        let mut people = input.user_ids.clone();
        if let Some(role) = input.role_id {
            people.extend(route::role_holders(&mut *ctx.conn, role, input.company_id).await?);
        }
        people.sort();
        people.dedup();
        if people.is_empty() {
            return Err(Error::validation("name the people or a role to notify"));
        }
        if people.len() > 1000 {
            return Err(Error::validation(
                "a notification goes to at most 1,000 people",
            ));
        }
        if let Some(company) = input.company_id {
            people = in_company(&mut *ctx.conn, &people, company).await?;
        }
        // The limit per sender, counted under a lock on the sender so that
        // two sends at once cannot both take the last place.
        let me = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtext('notification_send'), hashtext($1::text))",
        )
        .bind(me)
        .execute(&mut *ctx.conn)
        .await?;
        let sent: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM notification_send
             WHERE sent_by = $1 AND created_at > now() - interval '1 hour'",
        )
        .bind(me)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let limit = sends_per_hour();
        if sent >= limit {
            return Err(Error::state(format!(
                "you have sent {limit} notifications in the last hour, as many as you may; \
                 try again later"
            )));
        }
        sqlx::query("INSERT INTO notification_send (id, sent_by, recipients) VALUES ($1, $2, $3)")
            .bind(erpcraft_kernel::new_id())
            .bind(me)
            .bind(i32::try_from(people.len()).unwrap_or(i32::MAX))
            .execute(&mut *ctx.conn)
            .await?;
        Ok(Queued {
            recipients: people.len(),
        })
    }
}

/// Handle the event of `notification.send`: its input says it all.
pub(crate) async fn send_event(kernel: &Kernel, sender: &Sender, event: &Event) -> Result<()> {
    let Ok(input) = serde_json::from_value::<SendInput>(event.payload["input"].clone()) else {
        return Ok(());
    };
    let mut people = input.user_ids.clone();
    if let Some(role) = input.role_id {
        let mut conn = kernel.pool().acquire().await?;
        people.extend(route::role_holders(&mut conn, role, input.company_id).await?);
    }
    people.sort();
    people.dedup();
    let about = match (input.resource, input.record_id) {
        (Some(resource), Some(record)) => Some((resource, record)),
        _ => None,
    };
    let link = input.link.or_else(|| {
        about
            .as_ref()
            .and_then(|(r, id)| route::link_to(kernel, input.company_id, r, *id))
    });
    for person in people {
        let candidate = Candidate {
            user_id: person,
            priority: input.priority.unwrap_or(Priority::Normal),
            kind: if input.security {
                Kind::Security
            } else {
                Kind::Event
            },
            title: input.title.trim().to_owned(),
            body: input.body.trim().to_owned(),
            about: about.clone(),
            link: link.clone(),
            actions: vec![],
            probe: match &about {
                Some(about) => Probe::Records(vec![about.clone()]),
                None => Probe::Nothing,
            },
            render: Render::Fixed,
            generic: true,
        };
        let Ok(reader) = erpcraft_kernel::authz::load_actor(kernel.pool(), person, None).await
        else {
            continue;
        };
        if reader.principal.is_service() {
            continue;
        }
        // Only people of the company: checked again now, as roles change.
        if let Some(company) = input.company_id
            && !route::has_standing(&reader, company)
        {
            continue;
        }
        let Some(content) = route::check(kernel, &reader, input.company_id, &candidate).await?
        else {
            continue;
        };
        if let Some(stored) = dispatch::store(
            kernel,
            Some(event),
            SEND,
            input.company_id,
            &candidate,
            &content,
        )
        .await?
        {
            dispatch::deliver(kernel, sender, &reader, &stored).await?;
        }
    }
    Ok(())
}

// ------------------------------------------------------------- preferences

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetPreferenceInput {
    /// Set this company's default, for people who chose nothing, instead of
    /// the caller's own. Takes notification:manage for the company.
    company_id: Option<Uuid>,
    /// The channels to use (`in_app`, `email`, `sms`, `webhook`, `teams`,
    /// `slack`, `push`), each with the lowest priority it carries and whether it
    /// collects a daily summary. A channel left out is not used; the inbox
    /// in the app always is.
    channels: BTreeMap<ChannelName, ChannelPref>,
    /// Hours when only urgent messages and messages about one's own
    /// account go out. None when omitted.
    quiet_hours: Option<QuietHours>,
    /// An IANA time zone such as `Europe/Berlin`; `UTC` when omitted.
    time_zone: Option<String>,
    /// When the daily summary goes out; `08:00` when omitted.
    summary_at: Option<NaiveTime>,
    /// The most messages a channel carries in an hour, 1 to 1,000; 20 when
    /// omitted. The rest wait for one summary.
    hourly_cap: Option<i32>,
}

struct SetPreference;

#[async_trait]
impl Command for SetPreference {
    type Input = SetPreferenceInput;
    type Output = Preferences;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "notification_preference.set",
            "Choose how the caller is notified: the channels, the lowest priority each \
             carries, a daily summary per channel, quiet hours in a time zone (only urgent \
             messages and messages about one's own account break them), and the most \
             messages a channel carries in an hour (the rest wait for one summary, never \
             dropped). With company_id, sets the company's default for people who chose \
             nothing, which takes notification:manage for the company. Replaces what was set.",
        )
        .label("Notification settings")
        .personal()
        .resource("notification_preference")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetPreferenceInput) -> Result<Preferences> {
        let time_zone = input
            .time_zone
            .map(|z| z.trim().to_owned())
            .unwrap_or_else(|| "UTC".into());
        scheduler::parse_zone(&time_zone).map_err(|e| Error::field("time_zone", e))?;
        let hourly_cap = input.hourly_cap.unwrap_or(prefs::DEFAULT_CAP);
        if !(1..=1000).contains(&hourly_cap) {
            return Err(Error::field("hourly_cap", "must be from 1 to 1,000"));
        }
        if let Some(q) = input.quiet_hours
            && q.start == q.end
        {
            return Err(Error::field(
                "quiet_hours",
                "must end at another time than it starts",
            ));
        }
        let mut channels = input.channels;
        channels.entry(ChannelName::InApp).or_insert(ChannelPref {
            min_priority: Priority::Low,
            daily: false,
        });
        let summary_at = input
            .summary_at
            .unwrap_or_else(|| NaiveTime::from_hms_opt(8, 0, 0).expect("a valid time"));
        let (table, key, id, source) = match input.company_id {
            Some(company) => {
                ctx.require(MANAGE, company)?;
                (
                    "notification_company_default",
                    "company_id",
                    company,
                    Source::Company,
                )
            }
            None => {
                let user = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
                ("notification_preference", "user_id", user, Source::Own)
            }
        };
        sqlx::query(&format!(
            "INSERT INTO {table} ({key}, channels, quiet_start, quiet_end, time_zone, summary_at,
                 hourly_cap, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, now())
             ON CONFLICT ({key}) DO UPDATE SET channels = EXCLUDED.channels,
                 quiet_start = EXCLUDED.quiet_start, quiet_end = EXCLUDED.quiet_end,
                 time_zone = EXCLUDED.time_zone, summary_at = EXCLUDED.summary_at,
                 hourly_cap = EXCLUDED.hourly_cap, updated_at = now()"
        ))
        .bind(id)
        .bind(serde_json::to_value(&channels).map_err(Error::internal)?)
        .bind(input.quiet_hours.map(|q| q.start))
        .bind(input.quiet_hours.map(|q| q.end))
        .bind(&time_zone)
        .bind(summary_at)
        .bind(hourly_cap)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(Preferences {
            channels,
            quiet_hours: input.quiet_hours,
            time_zone,
            summary_at,
            hourly_cap,
            source,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetPreferenceInput {
    /// The company's default instead of what applies to the caller. Takes
    /// notification:manage for the company.
    company_id: Option<Uuid>,
}

struct GetPreference;

#[async_trait]
impl Command for GetPreference {
    type Input = GetPreferenceInput;
    type Output = Preferences;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "notification_preference.get",
            "How the caller is notified, and where that comes from (their own choice, the \
             company's default or the default for nobody). With company_id, the company's \
             default, which takes notification:manage for the company.",
        )
        .label("Notification settings")
        .resource("notification_preference")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetPreferenceInput) -> Result<Preferences> {
        match input.company_id {
            Some(company) => {
                ctx.require(MANAGE, company)?;
                Ok(prefs::company_default(&mut *ctx.conn, company)
                    .await?
                    .unwrap_or_else(Preferences::default_for_nobody))
            }
            None => {
                let user = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
                prefs::resolve(&mut *ctx.conn, user, None).await
            }
        }
    }
}

// ----------------------------------------------------------- subscriptions

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SubscribeInput {
    /// Only events of this company. Needed to subscribe a role, another
    /// person or followers.
    company_id: Option<Uuid>,
    /// An event topic (`purchase_order.approve`) or a prefix ending in `*`
    /// (`approval.*`). Every event about the record when omitted.
    topic: Option<String>,
    /// The type of the record: an entity or a document type.
    resource: Option<String>,
    /// The record. Following a record needs the right to read it.
    record_id: Option<Uuid>,
    /// Also events about records that link to it (an order's lines,
    /// receipts and invoices, by a field naming it).
    #[serde(default)]
    include_linked: bool,
    /// The person told; the caller when no role and no followers are
    /// named. Another person takes notification:manage.
    user_id: Option<Uuid>,
    /// The holders of this role are told. Takes notification:manage.
    role_id: Option<Uuid>,
    /// The followers of the record an event is about are told: everyone
    /// with a subscription of their own to it. Takes notification:manage.
    #[serde(default)]
    followers: bool,
    /// `normal` when omitted.
    priority: Option<Priority>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
struct SubscriptionView {
    id: Uuid,
    company_id: Option<Uuid>,
    topic: Option<String>,
    resource: Option<String>,
    record_id: Option<Uuid>,
    include_linked: bool,
    user_id: Option<Uuid>,
    role_id: Option<Uuid>,
    followers: bool,
    priority: String,
    /// Null once the person who made it is removed.
    created_by: Option<Uuid>,
    created_at: DateTime<Utc>,
}

const SUBSCRIPTION: &str = "id, company_id, topic, resource, record_id, include_linked, user_id,
    role_id, followers, priority, created_by, created_at";

fn check_topic(topic: &str) -> Result<String> {
    let topic = topic.trim();
    let name = topic.strip_suffix('*').unwrap_or(topic);
    let well_formed = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.');
    if topic.is_empty() || !well_formed {
        return Err(Error::field(
            "topic",
            "is an event name such as 'approval.requested', or a prefix ending in '*'",
        ));
    }
    Ok(topic.to_owned())
}

struct Subscribe;

#[async_trait]
impl Command for Subscribe {
    type Input = SubscribeInput;
    type Output = SubscriptionView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "subscription.create",
            "Say who hears about which events: a topic, a record (and optionally the records \
             that link to it), or both; for the caller, another person, the holders of a role, \
             or the followers of the record. The caller may subscribe themselves to anything \
             they can read (following a record), in a company they hold a role in; anyone else \
             takes notification:manage for the company. A subscription without a company \
             tells only of companies its person holds a role in, and a notification still \
             shows only what each reader may see.",
        )
        .label("Subscribe")
        .personal()
        .resource("subscription")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SubscribeInput) -> Result<SubscriptionView> {
        let me = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        let topic = input.topic.as_deref().map(check_topic).transpose()?;
        let others =
            input.role_id.is_some() || input.followers || input.user_id.is_some_and(|u| u != me);
        let whom = [
            input.user_id.is_some() || (input.role_id.is_none() && !input.followers),
            input.role_id.is_some(),
            input.followers,
        ]
        .iter()
        .filter(|b| **b)
        .count();
        if whom != 1 {
            return Err(Error::validation(
                "name one of: a person (user_id), a role (role_id), or followers",
            ));
        }
        if others {
            match input.company_id {
                Some(company) => ctx.require(MANAGE, company)?,
                None => ctx.actor.require_global(MANAGE)?,
            }
        } else if let Some(company) = input.company_id
            && !route::has_standing(ctx.actor, company)
        {
            // Oneself, to a company one has no role in: refused. Without a
            // company, only events of companies one has a role in are
            // told.
            return Err(Error::forbidden(
                "you hold no role in this company, so you cannot follow its events",
            ));
        }
        let user = if input.role_id.is_none() && !input.followers {
            Some(input.user_id.unwrap_or(me))
        } else {
            None
        };
        match (&input.resource, input.record_id) {
            (Some(resource), Some(record)) => {
                check_resource(ctx, resource)?;
                if !may_read(ctx.kernel, ctx, resource, record).await? {
                    return Err(Error::not_found("record"));
                }
            }
            (None, None) if topic.is_some() => {}
            (None, None) => {
                return Err(Error::validation("name a topic, a record, or both"));
            }
            _ => return Err(Error::validation("resource and record_id go together")),
        }
        let id = erpcraft_kernel::new_id();
        ctx.touch("subscription", id);
        Ok(sqlx::query_as(&format!(
            "INSERT INTO notification_subscription (id, company_id, topic, resource, record_id,
                 include_linked, user_id, role_id, followers, priority, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING {SUBSCRIPTION}"
        ))
        .bind(id)
        .bind(input.company_id)
        .bind(topic)
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(input.include_linked)
        .bind(user)
        .bind(input.role_id)
        .bind(input.followers)
        .bind(input.priority.unwrap_or(Priority::Normal).as_str())
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SubscriptionRef {
    /// Subscription id.
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct Unsubscribed {
    id: Uuid,
}

struct Unsubscribe;

#[async_trait]
impl Command for Unsubscribe {
    type Input = SubscriptionRef;
    type Output = Unsubscribed;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "subscription.delete",
            "Remove a subscription: the caller's own, or, with notification:manage for its \
             company, any.",
        )
        .label("Unsubscribe")
        .resource("subscription")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SubscriptionRef) -> Result<Unsubscribed> {
        let row: Option<(Option<Uuid>, Option<Uuid>)> = sqlx::query_as(
            "SELECT user_id, company_id FROM notification_subscription WHERE id = $1 FOR UPDATE",
        )
        .bind(input.id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let allowed = match row {
            Some((Some(user), _)) if is_person(ctx, user) => true,
            Some((_, Some(company))) => ctx.actor.can(MANAGE, company),
            Some((_, None)) => ctx.actor.can_global(MANAGE),
            None => false,
        };
        if !allowed {
            return Err(Error::not_found("subscription"));
        }
        ctx.touch("subscription", input.id);
        sqlx::query("DELETE FROM notification_subscription WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        Ok(Unsubscribed { id: input.id })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SubscriptionsInput {
    /// The company's subscriptions for roles, people and followers, instead
    /// of the caller's own. Takes notification:manage for the company.
    company_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct SubscriptionList {
    items: Vec<SubscriptionView>,
}

struct Subscriptions;

#[async_trait]
impl Command for Subscriptions {
    type Input = SubscriptionsInput;
    type Output = SubscriptionList;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "subscription.list",
            "The caller's own subscriptions (what they follow), or, with company_id and \
             notification:manage for it, every subscription of the company.",
        )
        .label("Subscriptions")
        .resource("subscription")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SubscriptionsInput) -> Result<SubscriptionList> {
        let items = match input.company_id {
            Some(company) => {
                ctx.require(MANAGE, company)?;
                sqlx::query_as(&format!(
                    "SELECT {SUBSCRIPTION} FROM notification_subscription WHERE company_id = $1
                     ORDER BY created_at, id"
                ))
                .bind(company)
                .fetch_all(&mut *ctx.conn)
                .await?
            }
            None => {
                let me = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
                sqlx::query_as(&format!(
                    "SELECT {SUBSCRIPTION} FROM notification_subscription WHERE user_id = $1
                     ORDER BY created_at, id"
                ))
                .bind(me)
                .fetch_all(&mut *ctx.conn)
                .await?
            }
        };
        Ok(SubscriptionList { items })
    }
}

// ---------------------------------------------------------------- bindings

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetBindingInput {
    /// `sms`, `webhook`, `teams` or `slack`. Email goes to the address on
    /// the account.
    channel: ChannelName,
    /// A phone number in international form (`+15550100`) for `sms`; an
    /// https URL for the others. Null removes it.
    #[schemars(extend("writeOnly" = true))]
    address: Option<String>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct BindingView {
    channel: String,
    /// Enough of the address to recognise it: a URL's host, a number's
    /// last digits. The whole address is never returned.
    hint: String,
    updated_at: DateTime<Utc>,
    /// Set when the address failed repeatedly and nothing more is sent to
    /// it; setting the address again resumes it.
    suspended_at: Option<DateTime<Utc>>,
}

/// What may be shown of an address.
/// Where a person's address for a channel is sealed: an address may be a
/// credential (a chat webhook URL). The installation's data key, as a
/// person is of no one company.
pub(crate) fn address_context(user: Uuid, channel: &str) -> SecretContext {
    SecretContext::new(
        None,
        "notification_channel_binding",
        "address_sealed",
        format!("{user}/{channel}"),
    )
}

fn hint(channel: &str, address: &str) -> String {
    if channel == "sms" {
        let digits: String = address.chars().filter(char::is_ascii_digit).collect();
        let tail: String = digits
            .chars()
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("…{tail}")
    } else {
        url::Url::parse(address)
            .ok()
            .and_then(|u| u.host_str().map(|h| format!("{h}/…")))
            .unwrap_or_else(|| "…".into())
    }
}

fn check_phone(number: &str) -> Result<String> {
    let number: String = number.chars().filter(|c| !c.is_whitespace()).collect();
    let digits = number.strip_prefix('+').unwrap_or(&number);
    if digits.len() < 6 || digits.len() > 16 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(Error::field(
            "address",
            "must be a phone number in international form, such as +15550100",
        ));
    }
    Ok(number)
}

struct SetBinding {
    sender: Arc<Sender>,
}

#[async_trait]
impl Command for SetBinding {
    type Input = SetBindingInput;
    type Output = Option<BindingView>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "channel_binding.set",
            "Say where the caller is reached on a channel that needs an address of its own: \
             a phone number for SMS, or the URL of a webhook, a Teams or a Slack incoming \
             webhook. A URL must be https and lead to an address the installation allows (the \
             same rules as a webhook's). The address is never returned whole, and is kept out \
             of the audit log and the outbox. Setting it again resumes an address suspended \
             after failing repeatedly. Null removes it.",
        )
        .label("Set channel address")
        .personal()
        .resource("channel_binding")
        .target(false)
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetBindingInput) -> Result<Option<BindingView>> {
        let me = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        let channel = input.channel;
        if matches!(channel, ChannelName::InApp | ChannelName::Email) {
            return Err(Error::field(
                "channel",
                "needs no address: in-app is the inbox, email uses the account's address",
            ));
        }
        if channel == ChannelName::Push {
            return Err(Error::field(
                "channel",
                "push goes to registered devices: use push_device.register",
            ));
        }
        let Some(address) = input.address else {
            let removed = sqlx::query(
                "DELETE FROM notification_channel_binding WHERE user_id = $1 AND channel = $2",
            )
            .bind(me)
            .bind(channel.as_str())
            .execute(&mut *ctx.conn)
            .await?
            .rows_affected();
            if removed == 0 {
                ctx.no_change();
            }
            return Ok(None);
        };
        let address = if channel == ChannelName::Sms {
            check_phone(&address)?
        } else {
            let policy = self.sender.channels.http.policy(ctx.kernel).await?;
            channels::check_target(&address, &policy).await?.to_string()
        };
        let sealed = ctx
            .kernel
            .secrets()
            .seal(
                &address_context(me, channel.as_str()),
                &Secret::new(address.clone()),
            )
            .await?;
        Ok(Some(
            sqlx::query_as::<_, (String, DateTime<Utc>, Option<DateTime<Utc>>)>(
                "INSERT INTO notification_channel_binding (user_id, channel, address_sealed)
                 VALUES ($1, $2, $3)
                 ON CONFLICT (user_id, channel) DO UPDATE
                     SET address_sealed = EXCLUDED.address_sealed, address_legacy = NULL,
                         updated_at = now(), failures = 0, suspended_at = NULL
                 RETURNING channel, updated_at, suspended_at",
            )
            .bind(me)
            .bind(channel.as_str())
            .bind(&sealed)
            .fetch_one(&mut *ctx.conn)
            .await
            .map(|(channel, updated_at, suspended_at)| BindingView {
                hint: hint(&channel, &address),
                channel,
                updated_at,
                suspended_at,
            })?,
        ))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BindingsInput {}

#[derive(Serialize, JsonSchema)]
struct BindingList {
    items: Vec<BindingView>,
}

struct Bindings;

#[async_trait]
impl Command for Bindings {
    type Input = BindingsInput;
    type Output = BindingList;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "channel_binding.list",
            "The caller's channel addresses, each shown only as a hint: a URL's host, a \
             number's last digits, and whether it is suspended after failing repeatedly.",
        )
        .label("Channel addresses")
        .resource("channel_binding")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, _input: BindingsInput) -> Result<BindingList> {
        let me = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        let rows: Vec<(String, String, DateTime<Utc>, Option<DateTime<Utc>>)> = sqlx::query_as(
            "SELECT channel, address_sealed, updated_at, suspended_at
             FROM notification_channel_binding WHERE user_id = $1 ORDER BY channel",
        )
        .bind(me)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut items = Vec::with_capacity(rows.len());
        for (channel, sealed, updated_at, suspended_at) in rows {
            // Opened only to show its hint.
            let address = ctx
                .kernel
                .secrets()
                .open(&address_context(me, &channel), &sealed)
                .await?;
            items.push(BindingView {
                hint: hint(&channel, address.expose()),
                channel,
                updated_at,
                suspended_at,
            });
        }
        Ok(BindingList { items })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_shown_as_hints() {
        assert_eq!(hint("sms", "+15550123"), "…23");
        assert_eq!(
            hint("teams", "https://hooks.example.com/a/secret"),
            "hooks.example.com/…"
        );
    }

    #[test]
    fn phone_numbers_are_checked() {
        assert_eq!(check_phone("+1 555 0100").unwrap(), "+15550100");
        assert!(check_phone("call me").is_err());
        assert!(check_phone("+12").is_err());
    }
}
