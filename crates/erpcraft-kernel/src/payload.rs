//! Payloads: files received as they came, kept byte for byte.
//!
//! A module declares the channels files arrive on
//! ([`crate::Module::payload_channels`]): what a channel is called, the
//! permission it takes, how large a file may be and of which media types.
//! There is no store for anything undeclared. A payload is a row of
//! `payload`, immutable; the same bytes on the same channel are one
//! payload, per company, or per sender while no company is known, so that
//! a "repeat" answer says nothing about another company's or another
//! sender's files.
//!
//! `payload.store` is how a file comes in from outside. Its outbox event
//! (topic `payload.store`) carries the channel and the payload's id, never
//! the bytes: a module that handles a channel subscribes to that topic,
//! keeps the events of its channel, and reads the bytes with [`content`].
//! A repeat publishes no event, so a file is handled once.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::entity::Page;
use crate::registry::Registry;
use crate::{Kernel, PgConnection};

/// The topic of the event a stored payload publishes.
pub const TOPIC: &str = "payload.store";
/// The largest file a channel may take.
pub const MAX_CHANNEL_BYTES: usize = 64 * 1024 * 1024;
const PURGE: &str = "payload:purge";
const MAX_LIMIT: i64 = 500;

pub(crate) fn commands() -> Vec<std::sync::Arc<dyn DynCommand>> {
    vec![
        command(Store),
        command(Get),
        command(List),
        command(Content),
        command(Purge),
    ]
}

/// A channel files arrive on, for [`crate::Module::payload_channels`].
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PayloadChannel {
    /// The module's name, a dot, then lowercase and dotted:
    /// `banking.statement`.
    pub name: String,
    pub label: String,
    /// What storing and reading a file of the channel takes, for the
    /// company it is for (for all companies when it is for none).
    pub permission: String,
    /// The largest file, in bytes.
    pub max_bytes: usize,
    /// The media types it takes, such as `text/csv`; any when empty.
    pub media_types: Vec<String>,
    /// The module that declares it; set by the registry.
    pub module: String,
}

impl PayloadChannel {
    /// A channel taking files of up to 4 MiB of any media type.
    pub fn new(name: &str, label: &str, permission: &str) -> Self {
        PayloadChannel {
            name: name.into(),
            label: label.into(),
            permission: permission.into(),
            max_bytes: 4 * 1024 * 1024,
            media_types: vec![],
            module: String::new(),
        }
    }

    pub fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    pub fn media_types(mut self, media_types: &[&str]) -> Self {
        self.media_types = media_types.iter().map(|m| (*m).into()).collect();
        self
    }
}

/// A name a module declares: its own name, a dot, then lowercase words
/// joined by dots: `banking.statement`.
pub(crate) fn owned_name(module: &str, name: &str) -> bool {
    name.strip_prefix(module)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|rest| rest.split('.').all(crate::registry::is_ident))
}

/// Whether the actor holds the permission of some declared channel, for
/// some company: the payload commands are of no use otherwise.
fn any_channel(registry: &Registry, actor: &crate::Actor) -> bool {
    registry
        .payload_channels()
        .any(|channel| actor.can_any(&channel.permission))
}

/// A permission as roles name it: `resource:action`.
pub(crate) fn well_formed_permission(permission: &str) -> bool {
    permission
        .split_once(':')
        .is_some_and(|(resource, action)| {
            crate::registry::is_ident(resource) && crate::registry::is_ident(action)
        })
}

/// Check a channel a module declares.
pub(crate) fn check_channel(
    module: &str,
    channel: &PayloadChannel,
) -> std::result::Result<(), String> {
    let name = &channel.name;
    if !owned_name(module, name) {
        return Err(format!(
            "payload channel '{name}' must be named '{module}.' and lowercase words joined by dots"
        ));
    }
    if channel.label.trim().is_empty() {
        return Err(format!("payload channel '{name}' has no label"));
    }
    if !well_formed_permission(&channel.permission) {
        return Err(format!(
            "payload channel '{name}': '{}' is not a permission such as resource:action",
            channel.permission
        ));
    }
    if channel.max_bytes == 0 || channel.max_bytes > MAX_CHANNEL_BYTES {
        return Err(format!(
            "payload channel '{name}': max_bytes must be 1 to {MAX_CHANNEL_BYTES}"
        ));
    }
    if let Some(bad) = channel
        .media_types
        .iter()
        .find(|m| !m.contains('/') || m.chars().any(|c| c.is_whitespace()))
    {
        return Err(format!(
            "payload channel '{name}': '{bad}' is not a media type such as text/csv"
        ));
    }
    Ok(())
}

/// Let payload.store take the largest file a channel declares, as JSON
/// text with its escapes or as base64.
pub(crate) fn fit_store_input(registry: &mut Registry) {
    let largest = registry
        .payload_channels()
        .map(|c| c.max_bytes)
        .max()
        .unwrap_or(0);
    if let Some(meta) = registry.command_meta_mut("payload.store") {
        meta.max_input_bytes = meta.max_input_bytes.max(largest.saturating_mul(3));
    }
}

// ------------------------------------------------------------------ store

/// A file to store.
#[derive(Debug, Clone)]
pub struct NewPayload {
    pub channel: String,
    pub company_id: Option<Uuid>,
    pub bytes: Vec<u8>,
    pub media_type: Option<String>,
    pub filename: Option<String>,
    pub source: Option<String>,
}

/// Up to 255 characters of text, without control characters; nothing for
/// empty text.
fn label_text(text: Option<String>) -> Option<String> {
    text.map(|t| {
        t.chars()
            .filter(|c| !c.is_control())
            .take(255)
            .collect::<String>()
            .trim()
            .to_owned()
    })
    .filter(|t| !t.is_empty())
}

/// The channel's permission, for the company the payload is for, or for
/// all companies when it is for none.
fn require_channel(ctx: &Ctx<'_>, channel: &PayloadChannel, company: Option<Uuid>) -> Result<()> {
    match company {
        Some(company) => ctx.actor.require(&channel.permission, company),
        None => ctx.actor.require_any(&channel.permission),
    }
}

/// Store a file on a declared channel as the caller, who must hold the
/// channel's permission. Returns the payload's id, and whether the same
/// bytes were already stored on the channel (for the company, or by the
/// caller when for none): then nothing is stored, and the first id is
/// returned.
pub async fn store(ctx: &mut Ctx<'_>, new: NewPayload) -> Result<(Uuid, bool)> {
    let channel = ctx
        .kernel
        .registry()
        .payload_channel(&new.channel)
        .ok_or_else(|| Error::field("channel", "must be a channel a module declares"))?
        .clone();
    require_channel(ctx, &channel, new.company_id)?;
    if new.bytes.len() > channel.max_bytes {
        return Err(Error::field(
            "content",
            format!(
                "is {} bytes; the channel {} takes at most {}",
                new.bytes.len(),
                channel.name,
                channel.max_bytes
            ),
        ));
    }
    let media_type = label_text(new.media_type).map(|m| m.to_ascii_lowercase());
    if let Some(media_type) = &media_type
        && !channel.media_types.is_empty()
        && !channel.media_types.iter().any(|m| m == media_type)
    {
        return Err(Error::field(
            "media_type",
            format!("must be one of {}", channel.media_types.join(", ")),
        ));
    }
    let sha256 = format!("{:x}", Sha256::digest(&new.bytes));
    let id = new_id();
    let conflict = if new.company_id.is_some() {
        "ON CONFLICT (channel, company_id, sha256) WHERE company_id IS NOT NULL DO NOTHING"
    } else {
        "ON CONFLICT (channel, received_by, sha256) WHERE company_id IS NULL DO NOTHING"
    };
    let inserted = sqlx::query(&format!(
        "INSERT INTO payload (id, channel, company_id, sha256, size, content, media_type,
                              filename, source, received_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) {conflict}"
    ))
    .bind(id)
    .bind(&channel.name)
    .bind(new.company_id)
    .bind(&sha256)
    .bind(new.bytes.len() as i32)
    .bind(&new.bytes)
    .bind(&media_type)
    .bind(label_text(new.filename))
    .bind(label_text(new.source))
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?
    .rows_affected();
    if inserted == 1 {
        ctx.touch("payload", id);
        return Ok((id, false));
    }
    let first: Uuid = sqlx::query_scalar(
        "SELECT id FROM payload
         WHERE channel = $1 AND sha256 = $2
           AND CASE WHEN $3::uuid IS NULL THEN company_id IS NULL AND received_by = $4
                    ELSE company_id = $3 END",
    )
    .bind(&channel.name)
    .bind(&sha256)
    .bind(new.company_id)
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    ctx.touch("payload", first);
    Ok((first, true))
}

/// A stored payload, without its bytes.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PayloadInfo {
    pub id: Uuid,
    pub channel: String,
    pub company_id: Option<Uuid>,
    pub sha256: String,
    pub size: i32,
    pub media_type: Option<String>,
    pub filename: Option<String>,
    /// The transport's reference or the sender's name, as given.
    pub source: Option<String>,
    pub received_by: Uuid,
    pub received_at: DateTime<Utc>,
}

const INFO: &str = "SELECT id, channel, company_id, sha256, size, media_type, filename, source,
        received_by, received_at FROM payload";

/// A payload's description, unchecked: for a module's subscriber.
pub async fn info(conn: &mut PgConnection, id: Uuid) -> Result<PayloadInfo> {
    sqlx::query_as(&format!("{INFO} WHERE id = $1"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::not_found("payload"))
}

/// A payload's bytes, unchecked: for the module that handles its channel,
/// such as a subscriber to `payload.store`. A command that hands bytes to
/// a caller checks the channel's permission first (`payload.content`).
pub async fn content(conn: &mut PgConnection, id: Uuid) -> Result<Vec<u8>> {
    sqlx::query_scalar("SELECT content FROM payload WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::not_found("payload"))
}

/// A payload's description, if the caller may read it: with the channel's
/// permission for its company, or, for one of no company, for all
/// companies or as its sender. Otherwise not found, so that nothing is
/// said about payloads the caller may not see.
async fn readable(ctx: &mut Ctx<'_>, id: Uuid) -> Result<PayloadInfo> {
    let info = info(ctx.conn, id).await?;
    let registry = ctx.kernel.registry();
    let allowed = registry
        .payload_channel(&info.channel)
        .is_some_and(|channel| match info.company_id {
            Some(company) => ctx.actor.can(&channel.permission, company),
            None => {
                ctx.actor.can_global(&channel.permission) || info.received_by == ctx.actor.user_id
            }
        });
    if !allowed {
        return Err(Error::not_found("payload"));
    }
    ctx.touch("payload", id);
    Ok(info)
}

// --------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StoreInput {
    /// The channel, as `meta.describe` lists them under `payload_channels`.
    channel: String,
    /// The company the file is for, when it is known.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The file's name, recorded.
    filename: Option<String>,
    /// The file's media type, such as `text/csv`.
    media_type: Option<String>,
    /// Where the file came from: a transport's reference, a sender's name.
    source: Option<String>,
    /// The file as text. Give this or `content_base64`.
    content: Option<String>,
    /// The file, base64-encoded: for bytes that are not UTF-8.
    content_base64: Option<String>,
}

/// What `payload.store` returns.
#[derive(Serialize, JsonSchema)]
struct Stored {
    #[serde(flatten)]
    payload: PayloadInfo,
    /// The same bytes were already stored on the channel: nothing new was
    /// stored, and this is the first.
    repeat: bool,
}

struct Store;

#[async_trait]
impl Command for Store {
    type Input = StoreInput;
    type Output = Stored;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "payload.store",
            "Store a file on a channel a module declares (meta.describe, payload_channels), \
             exactly as it came, for the module to handle: an import, a statement, a \
             partner's message. The same bytes on the same channel again, for the same \
             company (or from you, for no company), store nothing and return the first, with \
             repeat true. Takes the channel's permission for the company. The bytes never \
             reach the audit log or the events: they keep a hash.",
        )
        .listed_when(any_channel)
        .label("Store file")
        .resource("payload")
        .target(false)
        .redact(&["content", "content_base64"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: StoreInput) -> Result<Stored> {
        use base64::Engine as _;
        let bytes = match (input.content, input.content_base64) {
            (Some(text), None) => text.into_bytes(),
            (None, Some(encoded)) => base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .map_err(|_| Error::field("content_base64", "is not base64"))?,
            _ => {
                return Err(Error::validation(
                    "give the file as content (text) or as content_base64",
                ));
            }
        };
        let (id, repeat) = store(
            ctx,
            NewPayload {
                channel: input.channel,
                company_id: input.company_id,
                bytes,
                media_type: input.media_type,
                filename: input.filename,
                source: input.source,
            },
        )
        .await?;
        // A repeat is not news: the module already had the file.
        if repeat {
            ctx.no_change();
        }
        Ok(Stored {
            payload: info(ctx.conn, id).await?,
            repeat,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdInput {
    /// The payload.
    id: Uuid,
}

struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = PayloadInfo;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "payload.get",
            "A stored file's description: channel, company, hash, size, name, media type, \
             who sent it and when. Takes the channel's permission for its company; for a \
             file of no company, for all companies, unless you sent it.",
        )
        .listed_when(any_channel)
        .label("File")
        .resource("payload")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<PayloadInfo> {
        readable(ctx, input.id).await
    }
}

/// A stored file's bytes.
#[derive(Serialize, JsonSchema)]
struct ContentOutput {
    id: Uuid,
    media_type: Option<String>,
    filename: Option<String>,
    /// The bytes, base64-encoded.
    content_base64: String,
}

struct Content;

#[async_trait]
impl Command for Content {
    type Input = IdInput;
    type Output = ContentOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "payload.content",
            "A stored file's bytes, base64-encoded, exactly as they came. Takes what \
             payload.get takes.",
        )
        .listed_when(any_channel)
        .label("File content")
        .resource("payload")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<ContentOutput> {
        use base64::Engine as _;
        let info = readable(ctx, input.id).await?;
        let bytes = content(ctx.conn, input.id).await?;
        Ok(ContentOutput {
            id: info.id,
            media_type: info.media_type,
            filename: info.filename,
            content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// The channel.
    channel: String,
    /// Only the files for this company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Files to skip, for paging.
    offset: Option<i64>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Page<PayloadInfo>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "payload.list",
            "The files stored on a channel, latest first, without their bytes: those of the \
             companies you hold the channel's permission for, and of no company those you \
             sent (all of them with the permission for all companies).",
        )
        .listed_when(any_channel)
        .label("Files")
        .resource("payload")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<PayloadInfo>> {
        let channel = ctx
            .kernel
            .registry()
            .payload_channel(&input.channel)
            .ok_or_else(|| Error::field("channel", "must be a channel a module declares"))?
            .clone();
        let actor = ctx.actor;
        let everything = actor.can_global(&channel.permission);
        let companies: Vec<Uuid> = actor
            .grants
            .iter()
            .filter_map(|g| g.company_id)
            .filter(|c| actor.can(&channel.permission, *c))
            .collect();
        const WHERE: &str = "channel = $1
             AND ($2::uuid IS NULL OR company_id = $2)
             AND ($3 OR (company_id IS NULL AND received_by = $4)
                  OR company_id = ANY($5))";
        let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM payload WHERE {WHERE}"))
            .bind(&channel.name)
            .bind(input.company_id)
            .bind(everything)
            .bind(actor.user_id)
            .bind(&companies)
            .fetch_one(&mut *ctx.conn)
            .await?;
        let items = sqlx::query_as(&format!(
            "{INFO} WHERE {WHERE} ORDER BY received_at DESC, id LIMIT $6 OFFSET $7"
        ))
        .bind(&channel.name)
        .bind(input.company_id)
        .bind(everything)
        .bind(actor.user_id)
        .bind(&companies)
        .bind(actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Page { items, total })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PurgeInput {
    /// The channel.
    channel: String,
    /// Only files received at least this many days ago: 30 or more.
    older_than_days: u32,
}

#[derive(Serialize, JsonSchema)]
struct Purged {
    deleted: u64,
}

struct Purge;

#[async_trait]
impl Command for Purge {
    type Input = PurgeInput;
    type Output = Purged;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "payload.purge",
            "Delete the files of a channel received at least older_than_days ago (30 or more) \
             that belong to no company and that no queue item points to: nothing was done with \
             them for anyone. Every other file is kept for good. Takes payload:purge for all \
             companies.",
        )
        .listed_when(any_channel)
        .permission(PURGE)
        .label("Purge files")
        .resource("payload")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PurgeInput) -> Result<Purged> {
        ctx.actor.require_global(PURGE)?;
        if input.older_than_days < 30 {
            return Err(Error::field("older_than_days", "must be 30 or more"));
        }
        if ctx
            .kernel
            .registry()
            .payload_channel(&input.channel)
            .is_none()
        {
            return Err(Error::field(
                "channel",
                "must be a channel a module declares",
            ));
        }
        sqlx::query("SELECT set_config('erpcraft.purge_payload', 'on', true)")
            .execute(&mut *ctx.conn)
            .await?;
        let deleted = sqlx::query(
            "DELETE FROM payload p
             WHERE p.channel = $1 AND p.company_id IS NULL
               AND p.received_at < now() - make_interval(days => $2)
               AND NOT EXISTS (SELECT 1 FROM queue_item q WHERE q.payload_id = p.id)",
        )
        .bind(&input.channel)
        .bind(input.older_than_days.min(100_000) as i32)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        sqlx::query("SELECT set_config('erpcraft.purge_payload', 'off', true)")
            .execute(&mut *ctx.conn)
            .await?;
        Ok(Purged { deleted })
    }
}

/// The kernel itself, for a subscriber's convenience: the description and
/// bytes of the payload an event of [`TOPIC`] names.
pub async fn of_event(kernel: &Kernel, event: &crate::Event) -> Result<(PayloadInfo, Vec<u8>)> {
    let id = event.payload["output"]["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| Error::validation("the event names no payload"))?;
    let mut conn = kernel.pool().acquire().await?;
    let info = info(&mut conn, id).await?;
    let bytes = content(&mut conn, id).await?;
    Ok((info, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_belong_to_their_module() {
        assert!(owned_name("banking", "banking.statement"));
        assert!(owned_name("banking", "banking.statement.camt"));
        assert!(!owned_name("banking", "bank.statement"));
        assert!(!owned_name("banking", "banking"));
        assert!(!owned_name("banking", "banking."));
        assert!(!owned_name("banking", "banking.Statement"));
        assert!(well_formed_permission("bank_statement:import"));
        assert!(!well_formed_permission("bank_statement"));
        assert!(!well_formed_permission("Bank:import"));
        assert!(!well_formed_permission("bank:"));
    }

    #[test]
    fn labels_lose_control_characters_and_length() {
        assert_eq!(label_text(Some("a\nb".into())), Some("ab".into()));
        assert_eq!(label_text(Some("  ".into())), None);
        assert_eq!(label_text(Some("x".repeat(300))).unwrap().len(), 255);
    }
}
