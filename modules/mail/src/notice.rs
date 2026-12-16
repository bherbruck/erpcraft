//! Notices: a short plain-text message to a person with an account, such
//! as a notification, through the company's SMTP server.
//!
//! It is not a relay. The message goes to the address on the recipient's
//! account, read when it is queued: a caller names a person, never an
//! address. The person must hold a role in the company whose server sends
//! it (or be an administrator). A person may send a notice to themselves;
//! sending one to anyone else takes [`SEND`] for the company. Either way
//! the credential's scopes must allow [`SEND`]. The subject is one line
//! and the text is plain, both of bounded length, and nothing is attached.
//! A company sends at most [`per_hour`] notices an hour to people other
//! than their senders, and a person sends at most [`per_sender`] an hour,
//! to anyone; past either a notice is refused, and the caller tries again
//! later. Notices people send themselves count only toward their own
//! limit, so nobody can use up the company's.
//!
//! The text is kept until the notice is sent or given up, and removed
//! [`KEEP_DAYS`] days after it was queued; its SHA-256 stays. The audit log
//! and the outbox hold the hash of the text only.

use std::time::Duration;

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, Event, JsonSchema, Kernel, Result, async_trait, new_id,
    schemars,
};
use lettre::Message;
use lettre::message::Mailbox;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{MAX_ATTEMPTS, Server, transmit};

/// The command, and the topic of its event.
pub const COMMAND: &str = "mail.send_notice";
/// The right to send a notice to someone else.
pub const SEND: &str = "mail_notice:send";
/// Set to a number to change how many notices a company sends an hour.
pub const PER_HOUR_ENV: &str = "ERPCRAFT_MAIL_NOTICES_PER_HOUR";
/// How many notices a company sends an hour unless [`PER_HOUR_ENV`] says.
pub const PER_HOUR: i64 = 300;
/// Set to a number to change how many notices one person sends an hour.
pub const PER_SENDER_ENV: &str = "ERPCRAFT_MAIL_NOTICES_PER_SENDER";
/// How many notices one person sends an hour unless [`PER_SENDER_ENV`]
/// says.
pub const PER_SENDER: i64 = 60;
/// The longest subject, in characters.
pub const MAX_SUBJECT: usize = 200;
/// The longest text, in characters.
pub const MAX_TEXT: usize = 8000;
/// Days the text of a notice is kept.
pub const KEEP_DAYS: i32 = 14;

/// How many notices a company sends an hour.
pub fn per_hour() -> i64 {
    std::env::var(PER_HOUR_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n: &i64| *n > 0)
        .unwrap_or(PER_HOUR)
}

/// How many notices one person sends an hour.
pub fn per_sender() -> i64 {
    std::env::var(PER_SENDER_ENV)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|n: &i64| *n > 0)
        .unwrap_or(PER_SENDER)
}

/// `pattern` is `resource:action` where either side may be `*`, or a bare
/// `*`: as the kernel reads a scope.
fn scope_matches(pattern: &str, permission: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match (pattern.split_once(':'), permission.split_once(':')) {
        (Some((pr, pa)), Some((r, a))) => (pr == "*" || pr == r) && (pa == "*" || pa == a),
        _ => false,
    }
}

/// Whether the credential's scopes, and those of the person a device acts
/// for, allow `permission`. Rights are checked besides.
fn in_scope(actor: &erpcraft_kernel::Actor, permission: &str) -> bool {
    actor
        .scopes
        .as_ref()
        .is_none_or(|scopes| scopes.iter().any(|s| scope_matches(s, permission)))
        && actor
            .acting
            .as_deref()
            .is_none_or(|person| in_scope(person, permission))
}

/// A header line: trimmed, not empty, and without a line break, which would
/// let the text add headers of its own.
pub(crate) fn one_line(text: &str, field: &str) -> Result<String> {
    if text.contains(['\r', '\n']) {
        return Err(Error::field(field, "must be one line"));
    }
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::field(field, "must not be empty"));
    }
    Ok(text.to_owned())
}

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendNoticeInput {
    /// The person it goes to: an active person with an account. It goes to
    /// the address on their account.
    user_id: Uuid,
    /// The company whose SMTP server sends it; the person must hold a role
    /// in it. When omitted, the first company with email settings in which
    /// the person holds a role.
    company_id: Option<Uuid>,
    /// One line, at most 200 characters.
    subject: String,
    /// Plain text, at most 8,000 characters.
    text: String,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct NoticeView {
    id: Uuid,
    company_id: Uuid,
    user_id: Uuid,
    /// `queued`, `sent` or `failed`.
    status: String,
    /// The SHA-256 of the text, in hex.
    body_sha256: String,
    /// The Message-ID it leaves with.
    message_id: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

pub(crate) struct SendNotice;

#[async_trait]
impl Command for SendNotice {
    type Input = SendNoticeInput;
    type Output = NoticeView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            COMMAND,
            "Send a short plain-text email to a person with an account, at the address on \
             their account, through a company's SMTP server: for notifications and alerts to \
             staff, not for documents (document.send). The person must hold a role in the \
             company. A person may send one to themselves; to anyone else it takes \
             mail_notice:send for the company; a credential's scopes must allow \
             mail_notice:send either way. The subject is one line of at most 200 characters, \
             the text at most 8,000, nothing is attached; a company sends at most a set number \
             an hour to others (300 unless the server says otherwise) and a person at most a \
             set number an hour (60). It leaves once the command commits, and is tried again \
             while the server cannot be reached. The audit log keeps the text's SHA-256, not \
             the text.",
        )
        .redact(&["text"])
        .label("Send notice")
        .resource("mail_notice")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SendNoticeInput) -> Result<NoticeView> {
        let subject = one_line(&input.subject, "subject")?;
        if subject.chars().count() > MAX_SUBJECT {
            return Err(Error::field(
                "subject",
                format!("is at most {MAX_SUBJECT} characters"),
            ));
        }
        let text = input.text.trim_end().to_owned();
        if text.trim().is_empty() {
            return Err(Error::field("text", "must not be empty"));
        }
        if text.chars().count() > MAX_TEXT {
            return Err(Error::field(
                "text",
                format!("is at most {MAX_TEXT} characters"),
            ));
        }
        // The scopes of the credential apply to every notice, one's own too.
        if !in_scope(ctx.actor, SEND) {
            return Err(Error::forbidden(format!("permission '{SEND}' is required")));
        }
        let own = ctx.actor.user_id == input.user_id && ctx.actor.acting.is_none();
        let company_id = match input.company_id {
            Some(company_id) => company_id,
            None => sqlx::query_scalar(
                "SELECT s.company_id FROM smtp_settings s
                 WHERE EXISTS (SELECT 1 FROM app_user u WHERE u.id = $1 AND (u.is_admin OR
                         EXISTS (SELECT 1 FROM role_assignment ra WHERE ra.user_id = u.id
                                   AND (ra.company_id IS NULL OR ra.company_id = s.company_id))))
                 ORDER BY s.updated_at, s.company_id LIMIT 1",
            )
            .bind(input.user_id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .ok_or_else(|| {
                Error::validation(
                    "no company the person holds a role in has email settings: set an SMTP \
                     server with smtp_settings.set",
                )
            })?,
        };
        // Oneself, or with the right: the same answer for a person who does
        // not exist and one the caller may not write to.
        if !own {
            ctx.require(SEND, company_id)?;
        }
        // The person must belong to the company: an administrator, or
        // holding a role in it or in every company.
        let found: Option<(String, bool)> = sqlx::query_as(
            "SELECT u.email, (u.is_admin OR EXISTS (
                     SELECT 1 FROM role_assignment ra WHERE ra.user_id = u.id
                       AND (ra.company_id IS NULL OR ra.company_id = $2)))
             FROM app_user u WHERE u.id = $1 AND u.active AND u.kind = 'person'",
        )
        .bind(input.user_id)
        .bind(company_id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let address = match found {
            Some((address, true)) => address,
            Some((_, false)) if own => {
                return Err(Error::forbidden(
                    "you hold no role in this company, so its server does not send you notices",
                ));
            }
            // Someone outside the company is answered as no one.
            _ => return Err(Error::not_found("person")),
        };
        if address.parse::<lettre::Address>().is_err() || address.contains(['\r', '\n']) {
            return Err(Error::validation(
                "the person's account has no address mail can be sent to",
            ));
        }
        let configured: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM smtp_settings WHERE company_id = $1)")
                .bind(company_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        if !configured {
            return Err(Error::validation(
                "this company has no email settings: set its SMTP server with smtp_settings.set",
            ));
        }
        // The hourly limits, counted under a lock on the company's row so
        // that two senders at once cannot both take the last place. The
        // sender's own first, then, for a notice to someone else, the
        // company's: notices to oneself never use up the company's.
        sqlx::query("SELECT 1 FROM smtp_settings WHERE company_id = $1 FOR UPDATE")
            .bind(company_id)
            .execute(&mut *ctx.conn)
            .await?;
        let by_sender: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM mail_notice
             WHERE sent_by = $1 AND created_at > now() - interval '1 hour'",
        )
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let limit = per_sender();
        if by_sender >= limit {
            return Err(Error::state(format!(
                "you have sent {limit} notices in the last hour, as many as you may; try again \
                 later"
            )));
        }
        if !own {
            let sent: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM mail_notice
                 WHERE company_id = $1 AND sent_by <> user_id
                   AND created_at > now() - interval '1 hour'",
            )
            .bind(company_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            let limit = per_hour();
            if sent >= limit {
                return Err(Error::state(format!(
                    "this company has sent {limit} notices in the last hour, as many as it may; \
                     try again later"
                )));
            }
        }

        let id = new_id();
        let notice: NoticeView = sqlx::query_as(
            "INSERT INTO mail_notice (id, company_id, user_id, to_address, subject, body,
                 body_sha256, message_id, sent_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             RETURNING id, company_id, user_id, status, body_sha256, message_id, created_at",
        )
        .bind(id)
        .bind(company_id)
        .bind(input.user_id)
        .bind(&address)
        .bind(&subject)
        .bind(&text)
        .bind(sha256(&text))
        .bind(format!("<{id}@erpcraft>"))
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.touch("user", input.user_id);
        Ok(notice)
    }
}

#[derive(sqlx::FromRow)]
struct Queued {
    company_id: Uuid,
    to_address: String,
    subject: String,
    body: Option<String>,
    message_id: String,
    status: String,
    attempts: i32,
}

/// Send the notice a `mail.send_notice` event is about: the output names
/// it, and holds no text.
pub(crate) async fn deliver(kernel: &Kernel, event: &Event, allow_private: bool) -> Result<()> {
    match event.payload["output"]["id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
    {
        Some(id) => deliver_one(kernel, id, allow_private).await,
        None => Ok(()),
    }
}

async fn deliver_one(kernel: &Kernel, id: Uuid, allow_private: bool) -> Result<()> {
    let queued: Option<Queued> = sqlx::query_as(
        "SELECT company_id, to_address, subject, body, message_id, status, attempts
         FROM mail_notice WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(kernel.pool())
    .await?;
    let Some(queued) = queued else {
        return Ok(());
    };
    if queued.status != "queued" {
        return Ok(());
    }
    let attempts = queued.attempts + 1;
    match send(kernel, &queued, allow_private).await {
        Ok(()) => {
            sqlx::query(
                "UPDATE mail_notice SET status = 'sent', attempts = $2, sent_at = now(),
                     last_error = NULL
                 WHERE id = $1",
            )
            .bind(id)
            .bind(attempts)
            .execute(kernel.pool())
            .await?;
            Ok(())
        }
        Err(error) => {
            let given_up = attempts >= MAX_ATTEMPTS;
            sqlx::query(
                "UPDATE mail_notice SET attempts = $2, last_error = $3,
                     status = CASE WHEN $4 THEN 'failed' ELSE status END
                 WHERE id = $1",
            )
            .bind(id)
            .bind(attempts)
            .bind(&error)
            .bind(given_up)
            .execute(kernel.pool())
            .await?;
            tracing::warn!(notice = %id, error, "a notice was not sent");
            if given_up {
                Ok(())
            } else {
                Err(Error::internal(format!("the notice was not sent: {error}")))
            }
        }
    }
}

async fn send(
    kernel: &Kernel,
    queued: &Queued,
    allow_private: bool,
) -> std::result::Result<(), String> {
    let body = queued.body.clone().ok_or("the notice's text was removed")?;
    let server: Option<Server> = sqlx::query_as(
        "SELECT s.host, s.port, s.security, s.username, x.password, s.from_address,
                s.from_name, s.reply_to, s.bcc, c.name AS company
         FROM smtp_settings s JOIN company c ON c.id = s.company_id
         LEFT JOIN smtp_secret x ON x.company_id = s.company_id
         WHERE s.company_id = $1",
    )
    .bind(queued.company_id)
    .fetch_optional(kernel.pool())
    .await
    .map_err(|e| e.to_string())?;
    let server = server.ok_or("the company has no email settings")?;
    let from = Mailbox::new(
        Some(server.from_name.clone().unwrap_or(server.company.clone())),
        server
            .from_address
            .parse()
            .map_err(|_| "the sender's address is not valid".to_owned())?,
    );
    let to: lettre::Address = queued
        .to_address
        .parse()
        .map_err(|_| "the recipient's address is not valid".to_owned())?;
    // No copy to the company's record address: a notice is to one person.
    let message = Message::builder()
        .from(from)
        .to(Mailbox::new(None, to))
        .subject(queued.subject.clone())
        .message_id(Some(queued.message_id.clone()))
        .header(lettre::message::header::ContentType::TEXT_PLAIN)
        .body(body)
        .map_err(|e| e.to_string())?;
    transmit(&server, message, allow_private).await
}

/// Removes the text of notices older than [`KEEP_DAYS`] that were sent or
/// given up.
pub(crate) struct Purge;

#[async_trait]
impl erpcraft_kernel::jobs::Job for Purge {
    fn name(&self) -> &'static str {
        "mail.purge_notices"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(3600)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        sqlx::query(
            "UPDATE mail_notice SET body = NULL, purged_at = now()
             WHERE body IS NOT NULL AND status <> 'queued'
               AND created_at < now() - make_interval(days => $1)",
        )
        .bind(KEEP_DAYS)
        .execute(kernel.pool())
        .await?;
        Ok(())
    }
}
