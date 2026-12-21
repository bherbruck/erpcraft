//! How files travel without a person: a partner's transport, its mailbox,
//! and the commands and jobs that empty it and fill it.
//!
//! **Fetch** (`edi.poll`): list the inbound directory, take at most
//! [`FILES_PER_POLL`] files that match the pattern, read each under
//! [`MAX_BYTES`], hand each interchange in it to `edi.receive` (its own
//! committed command, audited as the transport's user) and only then
//! delete or rename it. A crash between the two delivers once: the next
//! poll reads the file again, and the same bytes are a repeat. A file that
//! routes to no partner of this transport is kept as unroutable and left
//! where it is, for whoever it is for.
//!
//! **Send** (`edi.send_pending`): every interchange ready for a partner of
//! the transport is written under a temporary name and renamed; success is
//! the rename. A failure is tried again after a minute, then after twice as
//! long each time up to an hour, for 24 hours; then the interchange is
//! `failed` and the event `edi.send_failed` is published.

pub mod sftp;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{self, Options};
use erpcraft_kernel::jobs::Job;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Kernel, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgConnection;
use uuid::Uuid;

use crate::segment::MAX_BYTES;
use erpcraft_kernel::secret::{Secret as KernelSecret, SecretContext};
use sftp::{Endpoint, Mailbox, Secret};

/// One permission for everything about transports, held for all
/// companies: whoever sets one decides where orders and invoices go.
pub const MANAGE: &str = "edi_transport:manage";

/// Files one poll takes; the rest wait for the next.
pub const FILES_PER_POLL: usize = 100;

/// How long an interchange is tried before it is `failed`.
const GIVE_UP_AFTER: Duration = Duration::from_secs(24 * 3600);

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Transport {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub kind: String,
    pub host: Option<String>,
    pub port: i32,
    pub username: Option<String>,
    pub host_key_sha256: Option<String>,
    pub inbound_dir: String,
    pub outbound_dir: String,
    pub inbound_pattern: String,
    pub outbound_name: String,
    pub after_read: String,
    pub poll_minutes: i32,
    pub run_as_user_id: Option<Uuid>,
    pub active: bool,
    pub as2_url: Option<String>,
    pub our_as2_id: Option<String>,
    pub their_as2_id: Option<String>,
    pub their_certificate: Option<String>,
    pub sign_algorithm: Option<String>,
    pub encrypt_algorithm: Option<String>,
    pub compress: bool,
    pub mdn: String,
    pub mdn_url: Option<String>,
    pub allow_legacy: bool,
}

const COLUMNS: &str = "id, company_id, code, kind, host, port, username, host_key_sha256, \
    inbound_dir, outbound_dir, inbound_pattern, outbound_name, after_read, poll_minutes, \
    run_as_user_id, active, as2_url, our_as2_id, their_as2_id, their_certificate, \
    sign_algorithm, encrypt_algorithm, compress, mdn, mdn_url, allow_legacy";

pub async fn load(conn: &mut PgConnection, id: Uuid) -> Result<Transport> {
    sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM edi_transport WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| Error::not_found("edi_transport"))
}

pub(crate) fn allow_private() -> bool {
    std::env::var(sftp::ALLOW_PRIVATE).is_ok_and(|v| v == "1")
}

/// Where and as whom to connect, with the secret on record.
async fn endpoint(
    kernel: &Kernel,
    conn: &mut PgConnection,
    transport: &Transport,
) -> Result<Endpoint> {
    if transport.kind != "sftp" {
        return Err(Error::validation(format!(
            "transport {} is {}: only an sftp transport connects",
            transport.code, transport.kind
        )));
    }
    let secret: Option<(String, String)> = sqlx::query_as(
        "SELECT kind, secret_sealed FROM edi_transport_secret WHERE transport_id = $1",
    )
    .bind(transport.id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((kind, sealed)) = secret else {
        return Err(Error::validation(format!(
            "transport {} has no password or key: set one with edi_transport.set_secret",
            transport.code
        )));
    };
    let secret = kernel
        .secrets()
        .open(&secret_context(transport.company_id, transport.id), &sealed)
        .await?
        .expose()
        .to_owned();
    Ok(Endpoint {
        host: transport.host.clone().unwrap_or_default(),
        port: u16::try_from(transport.port).unwrap_or(22),
        username: transport.username.clone().unwrap_or_default(),
        host_key_sha256: transport.host_key_sha256.clone().unwrap_or_default(),
        secret: if kind == "password" {
            Secret::Password(secret)
        } else {
            Secret::PrivateKey(secret)
        },
        allow_private: allow_private(),
    })
}

/// The interchanges of a file: an X12 file with several ISA envelopes is
/// split at each, so each is received, stored and acknowledged on its own.
/// Anything else is one piece.
pub fn split(bytes: &[u8]) -> Vec<&[u8]> {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(0);
    let body = &bytes[start..];
    if body.len() < 106 || !body.starts_with(b"ISA") {
        return vec![bytes];
    }
    let (separator, terminator) = (body[3], body[105]);
    let mut starts = vec![0];
    let mut i = 106;
    while i + 4 <= body.len() {
        if &body[i..i + 3] == b"ISA" && body[i + 3] == separator {
            // An envelope starts after a terminator and any line break.
            let before = body[..i].iter().rposition(|b| !b.is_ascii_whitespace());
            if before.is_some_and(|p| body[p] == terminator) {
                starts.push(i);
            }
        }
        i += 1;
    }
    starts
        .iter()
        .enumerate()
        .map(|(n, &s)| &body[s..starts.get(n + 1).copied().unwrap_or(body.len())])
        .collect()
}

/// The name a file to send is written under.
fn file_name(template: &str, partner: &str, control: Option<&str>, id: Uuid) -> String {
    let name = template
        .replace("{partner}", partner)
        .replace("{control}", control.unwrap_or("0"))
        .replace("{id}", &id.to_string());
    let clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    clean.trim_start_matches('.').to_owned()
}

// ------------------------------------------------------------------- poll

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransportRef {
    /// The transport.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "edi_transport", "key": "id" }))]
    pub id: Uuid,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Polled {
    pub transport_id: Uuid,
    /// The files looked at, by name.
    pub files: Vec<PolledFile>,
    /// Files that match and wait for the next poll.
    pub left: usize,
    /// Why the mailbox could not be read at all.
    pub error: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PolledFile {
    /// The name as the server gave it, recorded, never used as a path.
    pub name: String,
    pub size: u64,
    /// `received` (stored for a partner, then taken from the mailbox),
    /// `repeat` (received before; taken from the mailbox now),
    /// `not_ours` (unroutable or another transport's partner: left there),
    /// `unreadable` (left there), `too_large` or `error` (left there).
    pub outcome: String,
    pub interchanges: Vec<Uuid>,
    pub error: Option<String>,
}

pub struct Poll;

#[async_trait]
impl Command for Poll {
    type Input = TransportRef;
    type Output = Polled;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "edi.poll",
            "Fetch what a transport's mailbox holds for this company: every file of its inbound \
             directory that matches its pattern, at most 100 at a time and 4 MiB each, each \
             interchange in a file received as edi.receive receives it (as you, audited as \
             such). A file is deleted, renamed or left as the transport says only after what it \
             holds is stored; one for no partner of this transport is kept as unroutable and \
             left in the mailbox for whoever it is for. Runs by itself every poll_minutes as \
             the transport's run-as user.",
        )
        .permission(crate::inbound::PERMISSION)
        .label("Poll")
        .resource("edi_transport")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TransportRef) -> Result<Polled> {
        let transport = load(&mut *ctx.conn, input.id).await?;
        ctx.require(crate::inbound::PERMISSION, transport.company_id)?;
        ctx.touch("edi_transport", transport.id);
        if !transport.active {
            return Err(Error::state(format!(
                "transport {} is not active",
                transport.code
            )));
        }
        let endpoint = endpoint(ctx.kernel, &mut *ctx.conn, &transport).await?;
        let outcome = fetch(ctx, &transport, &endpoint).await;
        let (polled, error) = match outcome {
            Ok(polled) => (polled, None),
            Err(error) => (
                Polled {
                    transport_id: transport.id,
                    files: vec![],
                    left: 0,
                    error: Some(error.to_string()),
                },
                Some(error.to_string()),
            ),
        };
        sqlx::query(
            "UPDATE edi_transport SET last_polled_at = now(), last_error = $2 WHERE id = $1",
        )
        .bind(transport.id)
        .bind(&error)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(polled)
    }
}

async fn fetch(ctx: &mut Ctx<'_>, transport: &Transport, endpoint: &Endpoint) -> Result<Polled> {
    let mailbox = Mailbox::connect(endpoint).await?;
    let candidates: Vec<sftp::Listed> = mailbox
        .list(&transport.inbound_dir)
        .await?
        .into_iter()
        .filter(|f| sftp::matches(&transport.inbound_pattern, &f.name))
        .filter(|f| !f.name.ends_with(".processed"))
        .collect();
    let left = candidates.len().saturating_sub(FILES_PER_POLL);
    let mut files = Vec::new();
    for listed in candidates.into_iter().take(FILES_PER_POLL) {
        files.push(take(ctx, transport, &mailbox, listed).await);
    }
    Ok(Polled {
        transport_id: transport.id,
        files,
        left,
        error: None,
    })
}

/// One file: read, received piece by piece, then taken from the mailbox
/// when everything in it was for a partner of this transport.
async fn take(
    ctx: &mut Ctx<'_>,
    transport: &Transport,
    mailbox: &Mailbox,
    listed: sftp::Listed,
) -> PolledFile {
    let mut file = PolledFile {
        name: listed.name.clone(),
        size: listed.size,
        outcome: "error".into(),
        interchanges: vec![],
        error: None,
    };
    if listed.size > MAX_BYTES as u64 {
        file.outcome = "too_large".into();
        file.error = Some("the file is larger than 4 MiB; it was left in the mailbox".into());
        return file;
    }
    let bytes = match mailbox
        .read(&transport.inbound_dir, &listed.name, MAX_BYTES)
        .await
    {
        Ok(bytes) => bytes,
        Err(error) => {
            file.outcome = if error.to_string().contains("larger than") {
                "too_large".into()
            } else {
                "error".into()
            };
            file.error = Some(error.to_string());
            return file;
        }
    };
    let mut ours = true;
    let mut repeat = true;
    for piece in split(&bytes) {
        let input = json!({
            "content_base64": base64::engine::general_purpose::STANDARD.encode(piece),
            "company_id": transport.company_id,
            "transport_id": transport.id,
            "remote_name": listed.name,
        });
        match command::execute(
            ctx.kernel,
            ctx.actor,
            "edi.receive",
            input,
            Options::default(),
        )
        .await
        {
            Ok(received) => {
                if let Some(id) = received["interchange"]["id"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
                {
                    file.interchanges.push(id);
                }
                repeat &= received["repeat"] == true;
                match received["interchange"]["state"].as_str() {
                    Some("unroutable") => {
                        ours = false;
                        file.outcome = "not_ours".into();
                    }
                    Some("unreadable") => {
                        ours = false;
                        file.outcome = "unreadable".into();
                    }
                    _ => {}
                }
            }
            Err(error) => {
                // A partner of another transport, a refusal: left as it is.
                ours = false;
                file.outcome = if matches!(error, Error::Conflict(_)) {
                    "not_ours".into()
                } else {
                    "error".into()
                };
                file.error = Some(error.to_string());
            }
        }
    }
    if !ours {
        return file;
    }
    let taken = match transport.after_read.as_str() {
        "delete" => mailbox.remove(&transport.inbound_dir, &listed.name).await,
        "rename" => {
            let to = format!("{}.processed", listed.name);
            mailbox
                .rename(&transport.inbound_dir, &listed.name, &to)
                .await
        }
        _ => Ok(()),
    };
    match taken {
        Ok(()) => file.outcome = if repeat { "repeat" } else { "received" }.into(),
        Err(error) => {
            // Stored all the same: the next poll finds a repeat.
            file.outcome = if repeat { "repeat" } else { "received" }.into();
            file.error = Some(format!("stored, but not taken from the mailbox: {error}"));
        }
    }
    file
}

// ------------------------------------------------------------------- send

#[derive(Debug, Serialize, JsonSchema)]
pub struct Sent {
    pub transport_id: Uuid,
    pub sent: Vec<SentFile>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SentFile {
    pub interchange_id: Uuid,
    pub name: String,
    /// `sent`, `retry` (tried again at `next_attempt_at`) or `failed`.
    pub outcome: String,
    pub attempts: i32,
    pub next_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
    pub error: Option<String>,
}

pub struct SendPending;

#[async_trait]
impl Command for SendPending {
    type Input = TransportRef;
    type Output = Sent;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "edi.send_pending",
            "Send every interchange ready for a partner of a transport that is due: written to \
             the outbound directory under a temporary name and renamed, which is when it counts \
             as sent. One that fails is tried again after a minute, then twice as long each time \
             up to an hour; after 24 hours it is failed and the event edi.send_failed is \
             published. Runs by itself every minute as the transport's run-as user.",
        )
        .permission("edi:send")
        .label("Send pending")
        .resource("edi_transport")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TransportRef) -> Result<Sent> {
        let transport = load(&mut *ctx.conn, input.id).await?;
        ctx.require("edi:send", transport.company_id)?;
        ctx.touch("edi_transport", transport.id);
        if !transport.active {
            return Err(Error::state(format!(
                "transport {} is not active",
                transport.code
            )));
        }
        let due: Vec<(
            Uuid,
            String,
            Option<String>,
            Vec<u8>,
            i32,
            chrono::DateTime<chrono::Utc>,
            Option<String>,
        )> = sqlx::query_as(
            "SELECT i.id, p.code, i.control, i.payload, i.attempts, i.created_at, i.syntax
                 FROM edi_interchange i JOIN edi_partner p ON p.id = i.partner_id
                 WHERE i.direction = 'out' AND i.state = 'ready' AND p.transport_id = $1
                   AND (i.next_attempt_at IS NULL OR i.next_attempt_at <= now())
                 ORDER BY i.created_at, i.id LIMIT 50
                 FOR NO KEY UPDATE OF i SKIP LOCKED",
        )
        .bind(transport.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut sent = Sent {
            transport_id: transport.id,
            sent: vec![],
            error: None,
        };
        let mut sent_ref: Option<String> = None;
        if due.is_empty() {
            ctx.no_change();
            return Ok(sent);
        }
        let mailbox = if transport.kind == "as2" {
            None
        } else {
            let endpoint = endpoint(ctx.kernel, &mut *ctx.conn, &transport).await?;
            let mailbox = Mailbox::connect(&endpoint).await;
            if let Err(error) = &mailbox {
                sent.error = Some(error.to_string());
            }
            Some(mailbox)
        };
        for (id, partner, control, payload, attempts, created_at, syntax) in due {
            ctx.touch("edi_interchange", id);
            let name = file_name(&transport.outbound_name, &partner, control.as_deref(), id);
            let written = match &mailbox {
                Some(Ok(mailbox)) => {
                    mailbox
                        .write(&transport.outbound_dir, &name, &payload)
                        .await
                }
                Some(Err(error)) => Err(Error::validation(error.to_string())),
                None => {
                    match crate::as2::client::send(
                        ctx.kernel,
                        &mut *ctx.conn,
                        &transport,
                        id,
                        &name,
                        &payload,
                        syntax.as_deref(),
                    )
                    .await?
                    {
                        Ok(crate::as2::client::Outcome::Delivered { message_id })
                        | Ok(crate::as2::client::Outcome::Accepted { message_id }) => {
                            sent_ref = Some(message_id);
                            Ok(())
                        }
                        Ok(crate::as2::client::Outcome::Refused { message_id, why }) => {
                            // The partner's receipt is final: not tried again.
                            refused(
                                ctx,
                                &transport,
                                id,
                                &partner,
                                attempts + 1,
                                &message_id,
                                &why,
                            )
                            .await?;
                            sent.sent.push(SentFile {
                                interchange_id: id,
                                name,
                                outcome: "failed".into(),
                                attempts: attempts + 1,
                                next_attempt_at: None,
                                error: Some(why),
                            });
                            continue;
                        }
                        Err(crate::as2::client::Retry(why)) => Err(Error::validation(why)),
                    }
                }
            };
            let reference = sent_ref.take().unwrap_or_else(|| name.clone());
            let attempts = attempts + 1;
            let file = match written {
                Ok(()) => {
                    sqlx::query(
                        "UPDATE edi_interchange SET transport = $5, transport_id = $2,
                             transport_ref = $3, attempts = $4, last_error = NULL,
                             next_attempt_at = NULL
                         WHERE id = $1",
                    )
                    .bind(id)
                    .bind(transport.id)
                    .bind(&reference)
                    .bind(attempts)
                    .bind(if transport.kind == "as2" {
                        "as2"
                    } else {
                        "sftp"
                    })
                    .execute(&mut *ctx.conn)
                    .await?;
                    crate::commands::mark_sent(&mut *ctx.conn, id).await?;
                    SentFile {
                        interchange_id: id,
                        name,
                        outcome: "sent".into(),
                        attempts,
                        next_attempt_at: None,
                        error: None,
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let given_up = chrono::Utc::now() - created_at
                        >= chrono::Duration::from_std(GIVE_UP_AFTER).unwrap_or_default();
                    // A minute, doubling, at most an hour.
                    let wait = 60_i64 * (1_i64 << (attempts - 1).clamp(0, 6));
                    let next = (!given_up)
                        .then(|| chrono::Utc::now() + chrono::Duration::seconds(wait.min(3600)));
                    sqlx::query(
                        "UPDATE edi_interchange SET attempts = $2, last_error = $3,
                             next_attempt_at = $4,
                             state = CASE WHEN $5 THEN 'failed' ELSE state END,
                             error = CASE WHEN $5 THEN $3 ELSE error END
                         WHERE id = $1",
                    )
                    .bind(id)
                    .bind(attempts)
                    .bind(&message)
                    .bind(next)
                    .bind(given_up)
                    .execute(&mut *ctx.conn)
                    .await?;
                    if given_up {
                        ctx.publish(
                            "edi.send_failed",
                            json!({ "interchange_id": id, "transport_id": transport.id,
                                    "partner": partner, "attempts": attempts,
                                    "error": message }),
                        )
                        .await?;
                    }
                    SentFile {
                        interchange_id: id,
                        name,
                        outcome: if given_up { "failed" } else { "retry" }.into(),
                        attempts,
                        next_attempt_at: next,
                        error: Some(message),
                    }
                }
            };
            sent.sent.push(file);
        }
        Ok(sent)
    }
}

/// An interchange whose AS2 receipt says the partner did not take it:
/// failed, with the event `edi.send_failed`, and not tried again.
async fn refused(
    ctx: &mut Ctx<'_>,
    transport: &Transport,
    id: Uuid,
    partner: &str,
    attempts: i32,
    message_id: &str,
    why: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE edi_interchange SET transport = 'as2', transport_id = $2, transport_ref = $3,
             attempts = $4, last_error = $5, next_attempt_at = NULL, state = 'failed',
             error = $5
         WHERE id = $1",
    )
    .bind(id)
    .bind(transport.id)
    .bind(message_id)
    .bind(attempts)
    .bind(why)
    .execute(&mut *ctx.conn)
    .await?;
    ctx.publish(
        "edi.send_failed",
        json!({ "interchange_id": id, "transport_id": transport.id, "partner": partner,
                "attempts": attempts, "error": why }),
    )
    .await
}

// ------------------------------------------------------------------- test

#[derive(Debug, Serialize, JsonSchema)]
pub struct Tested {
    pub transport_id: Uuid,
    /// Connected, signed in and listed both directories.
    pub ok: bool,
    /// Files in the inbound directory that match the pattern.
    pub inbound_matching: Option<usize>,
    pub outbound_files: Option<usize>,
    pub error: Option<String>,
}

pub struct Test;

#[async_trait]
impl Command for Test {
    type Input = TransportRef;
    type Output = Tested;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "edi_transport.test",
            "Try a transport: for SFTP, connect to its host (refused if the host key is not \
             the one pinned, saying which it showed), sign in, and list its inbound and \
             outbound directories; for AS2, check that its URL leads to a public address, that \
             we have a key, and that the partner's certificate is valid. Changes nothing, \
             reads no file, and says why it failed.",
        )
        .permission(MANAGE)
        .label("Test")
        .target(true)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TransportRef) -> Result<Tested> {
        ctx.actor.require_global(MANAGE)?;
        let transport = load(&mut *ctx.conn, input.id).await?;
        let mut tested = Tested {
            transport_id: transport.id,
            ok: false,
            inbound_matching: None,
            outbound_files: None,
            error: None,
        };
        if transport.kind == "as2" {
            match crate::as2::keys::check(ctx.kernel, &mut *ctx.conn, &transport).await {
                Ok(()) => tested.ok = true,
                Err(error) => tested.error = Some(error.to_string()),
            }
            return Ok(tested);
        }
        let tried = async {
            let endpoint = endpoint(ctx.kernel, &mut *ctx.conn, &transport).await?;
            let mailbox = Mailbox::connect(&endpoint).await?;
            let inbound = mailbox.list(&transport.inbound_dir).await?;
            let outbound = mailbox.list(&transport.outbound_dir).await?;
            Ok::<_, Error>((inbound, outbound))
        }
        .await;
        match tried {
            Ok((inbound, outbound)) => {
                tested.ok = true;
                tested.inbound_matching = Some(
                    inbound
                        .iter()
                        .filter(|f| sftp::matches(&transport.inbound_pattern, &f.name))
                        .count(),
                );
                tested.outbound_files = Some(outbound.len());
            }
            Err(error) => tested.error = Some(error.to_string()),
        }
        Ok(tested)
    }
}

// --------------------------------------------------------- create, update

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransportInput {
    /// For an update: the transport. Absent to create one.
    pub id: Option<Uuid>,
    /// The company whose transport it is; fixed once created.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    pub company_id: Option<Uuid>,
    /// A short code, unique in the company: letters, digits, `.`, `-`, `_`.
    pub code: Option<String>,
    /// What people call it, such as the VAN's name.
    pub name: Option<String>,
    /// `sftp`, `as2` or `manual`.
    pub kind: Option<String>,
    /// The SFTP server's name or address; it must be public.
    pub host: Option<String>,
    /// 22 when left out.
    pub port: Option<i32>,
    /// The account on the server.
    pub username: Option<String>,
    /// The host key's SHA-256 fingerprint as OpenSSH prints it
    /// (`ssh-keyscan host | ssh-keygen -lf -`): `SHA256:...`.
    pub host_key_sha256: Option<String>,
    /// Where the partner's files arrive; `.` (the account's home) when
    /// left out.
    pub inbound_dir: Option<String>,
    /// Where files for the partner are written; `.` when left out.
    pub outbound_dir: Option<String>,
    /// Which inbound files are ours: a glob of `*` and `?`.
    pub inbound_pattern: Option<String>,
    /// `{partner}`, `{control}` and `{id}` are filled in.
    pub outbound_name: Option<String>,
    /// `delete`, `rename` or `leave`.
    pub after_read: Option<String>,
    /// How often the mailbox is fetched by itself, 1 to 1440; 15 when left
    /// out.
    pub poll_minutes: Option<i32>,
    /// Whom the fetching and sending run as: their permissions, their name
    /// in the audit log. Without one, nothing runs by itself.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    pub run_as_user_id: Option<Uuid>,
    /// Only an active transport is fetched and sent through.
    pub active: Option<bool>,
    /// The password, or an unencrypted private key in OpenSSH format
    /// (`auth_method` says which). Never returned.
    #[schemars(extend("writeOnly" = true))]
    pub secret: Option<String>,
    /// How the account signs in: `password` (the default) or `key`.
    pub auth_method: Option<String>,
    /// AS2: the partner's URL we POST to; https, a public address.
    pub as2_url: Option<String>,
    /// AS2: our identifier, `AS2-From` of what we send.
    pub our_as2_id: Option<String>,
    /// AS2: the partner's identifier, `AS2-From` of what it sends.
    pub their_as2_id: Option<String>,
    /// AS2: the partner's certificate, PEM; several while it rolls one
    /// over. Pinned: what it sends must be signed by one of them.
    pub their_certificate: Option<String>,
    /// AS2: `sha256` (the default), `sha384`, `sha512`, `sha1` (only with
    /// allow_legacy), or `none`: we do not sign, and the partner need not.
    pub sign_algorithm: Option<String>,
    /// AS2: `aes256-cbc` (the default), `aes192-cbc`, `aes128-cbc`, or
    /// `none`: we do not encrypt, and the partner need not.
    pub encrypt_algorithm: Option<String>,
    /// AS2: compress what we send.
    pub compress: Option<bool>,
    /// AS2: how the partner's receipt comes back: `sync` (the default),
    /// `async` (posted to mdn_url) or `none`.
    pub mdn: Option<String>,
    /// AS2: our public URL of `POST /edi/as2`, for asynchronous receipts.
    pub mdn_url: Option<String>,
    /// AS2: accept SHA-1 from the partner.
    pub allow_legacy: Option<bool>,
}

pub struct Save {
    pub name: &'static str,
}

#[async_trait]
impl Command for Save {
    type Input = TransportInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        let creating = self.name.ends_with("create");
        CommandSpec::action(
            self.name,
            if creating {
                "Create a transport: an SFTP mailbox (host, port, username, the host key's \
                 SHA-256 fingerprint, the directories, which inbound files are ours, the name \
                 files are sent under, what becomes of a file read, how often it is polled and \
                 as whom), with its password or private key; or an AS2 connection (kind as2: \
                 the partner's URL, our and its AS2 identifiers, its certificate in PEM, how we \
                 sign, encrypt and compress, how its receipt comes back, as whom what it sends \
                 is received), for which a key and certificate of ours are made (as2.certificate \
                 gives it to hand to the partner). The host must be a public address."
            } else {
                "Change a transport. Changing the host or the username clears its secret unless \
                 a new one is given, so it is never sent to another place."
            },
        )
        .permission(MANAGE)
        .label(if creating {
            "Create transport"
        } else {
            "Update transport"
        })
        .resource("edi_transport")
        .target(!creating)
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TransportInput) -> Result<Value> {
        ctx.actor.require_global(MANAGE)?;
        let creating = self.name.ends_with("create");
        let as2_given = crate::as2::settings::Given {
            as2_url: input.as2_url.clone(),
            our_as2_id: input.our_as2_id.clone(),
            their_as2_id: input.their_as2_id.clone(),
            their_certificate: input.their_certificate.clone(),
            sign_algorithm: input.sign_algorithm.clone(),
            encrypt_algorithm: input.encrypt_algorithm.clone(),
            compress: input.compress,
            mdn: input.mdn.clone(),
            mdn_url: input.mdn_url.clone(),
            allow_legacy: input.allow_legacy,
        };
        let id = match (creating, input.id) {
            (true, None) => new_id(),
            (false, Some(id)) => id,
            (true, Some(_)) => return Err(Error::field("id", "a new transport has no id yet")),
            (false, None) => return Err(Error::field("id", "say which transport")),
        };
        let before = if creating {
            None
        } else {
            Some(load(&mut *ctx.conn, id).await?)
        };
        let company_id = match (&before, input.company_id) {
            (Some(t), Some(c)) if t.company_id != c => {
                return Err(Error::field(
                    "company_id",
                    "a transport stays with its company",
                ));
            }
            (Some(t), _) => t.company_id,
            (None, Some(c)) => c,
            (None, None) => return Err(Error::field("company_id", "say whose transport it is")),
        };
        let text = |given: Option<String>, was: Option<String>| {
            given
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .or(was)
        };
        let b = before.clone();
        let kind = text(input.kind, b.as_ref().map(|t| t.kind.clone())).unwrap_or("sftp".into());
        let host = text(input.host, b.as_ref().and_then(|t| t.host.clone()));
        let username = text(input.username, b.as_ref().and_then(|t| t.username.clone()));
        let port = input.port.or(b.as_ref().map(|t| t.port)).unwrap_or(22);
        if kind == "sftp"
            && let Some(host) = &host
        {
            check_host(host, port).await?;
        }
        let moved = before
            .as_ref()
            .is_some_and(|t| t.host != host || t.username != username || t.port != port);
        let as2 = crate::as2::settings::merge(&kind, as2_given, before.as_ref()).await?;
        sqlx::query(
            "INSERT INTO edi_transport (id, company_id, code, name, kind, host, port, username,
                 host_key_sha256, inbound_dir, outbound_dir, inbound_pattern, outbound_name,
                 after_read, poll_minutes, run_as_user_id, active, as2_url, our_as2_id,
                 their_as2_id, their_certificate, sign_algorithm, encrypt_algorithm, compress,
                 mdn, mdn_url, allow_legacy)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, COALESCE($10, '.'), COALESCE($11, '.'),
                     COALESCE($12, '*'), COALESCE($13, '{partner}_{control}.edi'),
                     COALESCE($14, 'delete'), COALESCE($15, 15), $16, COALESCE($17, true),
                     $18, $19, $20, $21, $22, $23, $24, $25, $26, $27)
             ON CONFLICT (id) DO UPDATE SET code = EXCLUDED.code, name = EXCLUDED.name,
                 kind = EXCLUDED.kind, host = EXCLUDED.host, port = EXCLUDED.port,
                 username = EXCLUDED.username, host_key_sha256 = EXCLUDED.host_key_sha256,
                 inbound_dir = EXCLUDED.inbound_dir, outbound_dir = EXCLUDED.outbound_dir,
                 inbound_pattern = EXCLUDED.inbound_pattern,
                 outbound_name = EXCLUDED.outbound_name, after_read = EXCLUDED.after_read,
                 poll_minutes = EXCLUDED.poll_minutes, run_as_user_id = EXCLUDED.run_as_user_id,
                 active = EXCLUDED.active, as2_url = EXCLUDED.as2_url,
                 our_as2_id = EXCLUDED.our_as2_id, their_as2_id = EXCLUDED.their_as2_id,
                 their_certificate = EXCLUDED.their_certificate,
                 sign_algorithm = EXCLUDED.sign_algorithm,
                 encrypt_algorithm = EXCLUDED.encrypt_algorithm, compress = EXCLUDED.compress,
                 mdn = EXCLUDED.mdn, mdn_url = EXCLUDED.mdn_url,
                 allow_legacy = EXCLUDED.allow_legacy",
        )
        .bind(id)
        .bind(company_id)
        .bind(text(input.code, b.as_ref().map(|t| t.code.clone())))
        .bind(
            text(input.name, None).or(match &b {
                Some(t) => {
                    sqlx::query_scalar::<_, String>("SELECT name FROM edi_transport WHERE id = $1")
                        .bind(t.id)
                        .fetch_optional(&mut *ctx.conn)
                        .await?
                }
                None => None,
            }),
        )
        .bind(&kind)
        .bind(&host)
        .bind(port)
        .bind(&username)
        .bind(text(
            input.host_key_sha256,
            b.as_ref().and_then(|t| t.host_key_sha256.clone()),
        ))
        .bind(text(
            input.inbound_dir,
            b.as_ref().map(|t| t.inbound_dir.clone()),
        ))
        .bind(text(
            input.outbound_dir,
            b.as_ref().map(|t| t.outbound_dir.clone()),
        ))
        .bind(text(
            input.inbound_pattern,
            b.as_ref().map(|t| t.inbound_pattern.clone()),
        ))
        .bind(text(
            input.outbound_name,
            b.as_ref().map(|t| t.outbound_name.clone()),
        ))
        .bind(text(
            input.after_read,
            b.as_ref().map(|t| t.after_read.clone()),
        ))
        .bind(input.poll_minutes.or(b.as_ref().map(|t| t.poll_minutes)))
        .bind(
            input
                .run_as_user_id
                .or(b.as_ref().and_then(|t| t.run_as_user_id)),
        )
        .bind(input.active.or(b.as_ref().map(|t| t.active)))
        .bind(&as2.as2_url)
        .bind(&as2.our_as2_id)
        .bind(&as2.their_as2_id)
        .bind(&as2.their_certificate)
        .bind(&as2.sign_algorithm)
        .bind(&as2.encrypt_algorithm)
        .bind(as2.compress)
        .bind(&as2.mdn)
        .bind(&as2.mdn_url)
        .bind(as2.allow_legacy)
        .execute(&mut *ctx.conn)
        .await
        .map_err(|e| constraint(e.into()))?;
        ctx.touch("edi_transport", id);
        if kind == "as2" {
            // A transport of ours needs a key of ours: made with it.
            crate::as2::keys::ensure(
                ctx.kernel,
                &mut *ctx.conn,
                id,
                company_id,
                as2.our_as2_id.as_deref(),
            )
            .await?;
        }
        match input.secret {
            Some(secret) => {
                let kind = match input.auth_method.as_deref() {
                    None | Some("password") => "password",
                    Some("key") => "private_key",
                    Some(_) => return Err(Error::field("auth_method", "is password or key")),
                };
                store_secret(ctx, id, company_id, Some(kind), &secret).await?
            }
            None if moved => {
                sqlx::query("DELETE FROM edi_transport_secret WHERE transport_id = $1")
                    .bind(id)
                    .execute(&mut *ctx.conn)
                    .await?;
            }
            None => {}
        }
        view(&mut *ctx.conn, id).await
    }
}

/// A transport as any read gives it: without its secret, with whether it
/// has one.
async fn view(conn: &mut PgConnection, id: Uuid) -> Result<Value> {
    let row: Value = sqlx::query_scalar(
        "SELECT to_jsonb(t) || jsonb_build_object('has_secret',
                 EXISTS (SELECT 1 FROM edi_transport_secret s WHERE s.transport_id = t.id)
                 OR EXISTS (SELECT 1 FROM edi_as2_key k
                            WHERE k.transport_id = t.id AND k.retired_at IS NULL))
         FROM edi_transport t WHERE t.id = $1",
    )
    .bind(id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(row)
}

/// A database check, in the words of the field it is about.
fn constraint(error: Error) -> Error {
    let message = error.to_string();
    for (needle, field, why) in [
        (
            "host_key_sha256",
            "host_key_sha256",
            "is a fingerprint as OpenSSH prints it: SHA256:<43 characters of base64>",
        ),
        (
            "edi_transport_code",
            "code",
            "is letters, digits, dot, dash or underscore, at most 40",
        ),
        (
            "company_id_code",
            "code",
            "is taken by another transport of the company",
        ),
        ("after_read", "after_read", "is delete, rename or leave"),
        ("poll_minutes", "poll_minutes", "is 1 to 1440"),
        (
            "edi_transport_as2_check",
            "as2_url",
            "an as2 transport needs as2_url, our_as2_id, their_as2_id and their_certificate, \
             and mdn_url for asynchronous receipts",
        ),
        (
            "edi_transport_as2_ids",
            "their_as2_id",
            "another transport already has these two AS2 identifiers",
        ),
        (
            "edi_transport_check",
            "host",
            "an sftp transport needs a host, a username and a host key",
        ),
    ] {
        if message.contains(needle) {
            return Error::field(field, why);
        }
    }
    error
}

/// A host that may be reached: a public address, unless the installation
/// allows private ones.
async fn check_host(host: &str, port: i32) -> Result<()> {
    if allow_private() {
        return Ok(());
    }
    let port = u16::try_from(port).map_err(|_| Error::field("port", "is 1 to 65535"))?;
    let addresses: Vec<std::net::SocketAddr> = match tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::lookup_host((host, port)),
    )
    .await
    {
        Ok(Ok(addresses)) => addresses.collect(),
        _ => vec![],
    };
    if addresses.is_empty()
        || !addresses
            .iter()
            .all(|a| erpcraft_core::net::is_public(a.ip()))
    {
        return Err(Error::field(
            "host",
            "must be a public address that resolves",
        ));
    }
    Ok(())
}

/// Where a transport's password or key is sealed.
fn secret_context(company: Uuid, transport: Uuid) -> SecretContext {
    SecretContext::new(
        Some(company),
        "edi_transport_secret",
        "secret_sealed",
        transport,
    )
}

async fn store_secret(
    ctx: &mut Ctx<'_>,
    id: Uuid,
    company: Uuid,
    kind: Option<&str>,
    secret: &str,
) -> Result<()> {
    let kind = kind.unwrap_or("password");
    if !matches!(kind, "password" | "private_key") {
        return Err(Error::field("kind", "is password or private_key"));
    }
    if secret.trim().is_empty() {
        return Err(Error::field("secret", "is empty"));
    }
    if kind == "private_key" && russh::keys::PrivateKey::from_openssh(secret.trim()).is_err() {
        return Err(Error::field(
            "secret",
            "is not an unencrypted private key in OpenSSH format",
        ));
    }
    let sealed = ctx
        .kernel
        .secrets()
        .seal(&secret_context(company, id), &KernelSecret::new(secret))
        .await?;
    sqlx::query(
        "INSERT INTO edi_transport_secret (transport_id, kind, secret_sealed) VALUES ($1, $2, $3)
         ON CONFLICT (transport_id) DO UPDATE SET kind = EXCLUDED.kind,
             secret_sealed = EXCLUDED.secret_sealed, secret_legacy = NULL, updated_at = now()",
    )
    .bind(id)
    .bind(kind)
    .bind(sealed)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretInput {
    /// The transport.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "edi_transport", "key": "id" }))]
    pub id: Uuid,
    /// `password` or `private_key`.
    pub kind: String,
    /// Never returned.
    #[schemars(extend("writeOnly" = true))]
    pub secret: String,
}

pub struct SetSecret;

#[async_trait]
impl Command for SetSecret {
    type Input = SecretInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "edi_transport.set_secret",
            "Set a transport's password or private key (unencrypted, OpenSSH format). It is \
             kept apart, returned by nothing, and kept out of the audit log.",
        )
        .permission(MANAGE)
        .label("Set secret")
        .resource("edi_transport")
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SecretInput) -> Result<Value> {
        ctx.actor.require_global(MANAGE)?;
        let transport = load(&mut *ctx.conn, input.id).await?;
        store_secret(
            ctx,
            input.id,
            transport.company_id,
            Some(&input.kind),
            &input.secret,
        )
        .await?;
        ctx.touch("edi_transport", input.id);
        view(&mut *ctx.conn, input.id).await
    }
}

pub struct Delete;

#[async_trait]
impl Command for Delete {
    type Input = TransportRef;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "edi_transport.delete",
            "Delete a transport and its secret. Refused while a partner uses it or an \
             interchange records it: make it inactive instead.",
        )
        .permission(MANAGE)
        .label("Delete")
        .resource("edi_transport")
        .destructive()
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TransportRef) -> Result<Value> {
        ctx.actor.require_global(MANAGE)?;
        load(&mut *ctx.conn, input.id).await?;
        let used: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM edi_partner WHERE transport_id = $1)
                 OR EXISTS (SELECT 1 FROM edi_interchange WHERE transport_id = $1)
                 OR EXISTS (SELECT 1 FROM edi_as2_message WHERE transport_id = $1)",
        )
        .bind(input.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if used {
            return Err(Error::in_use(
                "a partner or an interchange uses this transport: make it inactive instead",
            ));
        }
        sqlx::query("DELETE FROM edi_transport WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("edi_transport", input.id);
        Ok(json!({ "id": input.id, "deleted": true }))
    }
}

// ------------------------------------------------------------------- jobs

/// Polls every active SFTP transport that is due by its poll_minutes, as
/// its run-as user.
pub struct PollJob;

/// Sends what is due on every active SFTP transport, as its run-as user.
pub struct SendJob;

/// Active SFTP transports with a run-as user, and that user.
async fn running(kernel: &Kernel, due_by_poll: bool) -> Result<Vec<(Uuid, Uuid)>> {
    Ok(sqlx::query_as(&format!(
        "SELECT id, run_as_user_id FROM edi_transport
         WHERE kind = {} AND active AND run_as_user_id IS NOT NULL {}
         ORDER BY id",
        if due_by_poll {
            "'sftp'"
        } else {
            "ANY (ARRAY['sftp', 'as2'])"
        },
        if due_by_poll {
            "AND (last_polled_at IS NULL
                  OR last_polled_at <= now() - make_interval(mins => poll_minutes))"
        } else {
            "AND EXISTS (SELECT 1 FROM edi_partner p JOIN edi_interchange i ON i.partner_id = p.id
                         WHERE p.transport_id = edi_transport.id AND i.direction = 'out'
                           AND i.state = 'ready'
                           AND (i.next_attempt_at IS NULL OR i.next_attempt_at <= now()))"
        }
    ))
    .fetch_all(kernel.pool())
    .await?)
}

async fn run_as_each(kernel: &Kernel, command: &str, transports: Vec<(Uuid, Uuid)>) -> Result<()> {
    for (transport, user) in transports {
        let actor = match load_actor(kernel.pool(), user, None).await {
            Ok(actor) => actor,
            Err(Error::Unauthorized) => {
                tracing::warn!(%transport, "an EDI transport's run-as user is not active");
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Err(error) = command::execute(
            kernel,
            &actor,
            command,
            json!({ "id": transport }),
            Options::default(),
        )
        .await
        {
            tracing::warn!(%transport, command, %error, "EDI transport work stopped short");
        }
    }
    Ok(())
}

#[async_trait]
impl Job for PollJob {
    fn name(&self) -> &'static str {
        "edi.poll"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        let due = running(kernel, true).await?;
        run_as_each(kernel, "edi.poll", due).await
    }
}

#[async_trait]
impl Job for SendJob {
    fn name(&self) -> &'static str {
        "edi.send"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(60)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        let due = running(kernel, false).await?;
        run_as_each(kernel, "edi.send_pending", due).await
    }
}

/// Every job of the module.
pub fn jobs() -> Vec<Arc<dyn Job>> {
    vec![Arc::new(PollJob), Arc::new(SendJob)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_of_several_interchanges_is_split_at_each() {
        let isa = |control: &str| {
            format!(
                "ISA*00*          *00*          *ZZ*THEM           *ZZ*US             \
                 *261118*1200*U*00401*{control}*0*P*>~GS*PO*THEM*US*20261118*1200*1*X*004010~\
                 GE*0*1~IEA*1*{control}~"
            )
        };
        let one = isa("000000001");
        assert_eq!(one.as_bytes()[105], b'~');
        let both = format!("{one}\r\n{}\n", isa("000000002"));
        let pieces = split(both.as_bytes());
        assert_eq!(pieces.len(), 2);
        assert!(pieces[0].starts_with(b"ISA") && pieces[1].starts_with(b"ISA"));
        assert!(
            std::str::from_utf8(pieces[1])
                .unwrap()
                .contains("000000002")
        );
        // A single interchange, or something else, is one piece.
        assert_eq!(split(one.as_bytes()).len(), 1);
        assert_eq!(split(b"UNA:+.? 'UNB+UNOC:3'").len(), 1);
        assert_eq!(
            file_name(
                "{partner}_{control}.edi",
                "NM",
                Some("000000417"),
                Uuid::nil()
            ),
            "NM_000000417.edi"
        );
        assert_eq!(file_name("../{partner}", "a/b", None, Uuid::nil()), "_a_b");
    }
}
