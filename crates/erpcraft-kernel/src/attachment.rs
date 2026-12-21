//! Attachments: files on records. A photo on an order, a drawing on an
//! item, a program on a machine, a scan on an invoice.
//!
//! Any record of an entity or a document can carry files. An attachment is
//! a link (`attachment`) from the record to the bytes, which are a payload
//! (see [`crate::payload`]) on the channel `attachment`: content-hashed,
//! immutable, kept once per company however many records show them. No
//! module declares that channel (a module's channels are named after the
//! module), so the payload commands never hand these bytes out; only the
//! attachment commands do.
//!
//! **Permissions follow the record.** Whoever may read the record sees its
//! attachments and their content; whoever may update it adds and removes
//! them. A record the caller may not read is answered as one that does not
//! exist.
//!
//! **Removing hides.** A removed link is kept, with who removed it and
//! when, and no longer shows its file. The bytes go only when no link shows
//! them any more, and then only by `attachment.purge`, at least a week
//! after the last link was removed.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::entity::Page;

/// The payload channel the bytes of attachments are kept on.
pub const CHANNEL: &str = "attachment";
/// The largest file one attachment holds.
pub const MAX_BYTES: usize = 16 * 1024 * 1024;
/// Taking files: base64 is four bytes for three.
const MAX_INPUT_BYTES: usize = MAX_BYTES / 3 * 4 + 64 * 1024;
const PURGE: &str = "attachment:purge";
const MIN_PURGE_DAYS: u32 = 7;
const MAX_LIMIT: i64 = 500;

pub(crate) fn commands() -> Vec<std::sync::Arc<dyn DynCommand>> {
    vec![
        command(Add),
        command(Remove),
        command(List),
        command(Content),
        command(Purge),
    ]
}

/// An attachment, without its bytes.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct AttachmentInfo {
    pub id: Uuid,
    /// The entity or document type of the record it is on.
    pub resource: String,
    pub record_id: Uuid,
    /// The file's name.
    pub name: String,
    /// What the file is, such as photo, drawing or program.
    pub kind: Option<String>,
    pub media_type: Option<String>,
    /// The file's size in bytes; null once the bytes were purged.
    pub size: Option<i32>,
    /// The SHA-256 of the bytes, in hex; null once they were purged.
    pub sha256: Option<String>,
    pub added_by: Uuid,
    pub added_at: DateTime<Utc>,
    /// Set when the attachment was removed: it no longer shows its file.
    pub removed_by: Option<Uuid>,
    pub removed_at: Option<DateTime<Utc>>,
}

const INFO: &str = "SELECT a.id, a.resource, a.record_id, a.name, a.kind, a.media_type,
        p.size, p.sha256, a.added_by, a.added_at, a.removed_by, a.removed_at
     FROM attachment a LEFT JOIN payload p ON p.id = a.payload_id";

/// The record an attachment is on, once the caller was found to hold
/// `action` on it.
struct Owner {
    company_id: Option<Uuid>,
}

/// Check that the caller may `action` (`read` or `update`) the record
/// `record_id` of `resource`, an entity or a document type. A record the
/// caller may not read is not found, as one that does not exist.
async fn owner(ctx: &mut Ctx<'_>, resource: &str, record_id: Uuid, action: &str) -> Result<Owner> {
    let registry = ctx.kernel.registry();
    let missing = || Error::not_found(resource);
    if let Ok(meta) = registry.entity(resource) {
        let (table, company_field) = (meta.table.clone(), meta.company_field.clone());
        if !crate::entity::reachable_ids(ctx, resource, "read", &[record_id])
            .await?
            .contains(&record_id)
        {
            return Err(missing());
        }
        if action != "read"
            && !crate::entity::reachable_ids(ctx, resource, action, &[record_id])
                .await?
                .contains(&record_id)
        {
            return Err(Error::forbidden(format!(
                "permission '{resource}:{action}' is required"
            )));
        }
        let company_id = match company_field {
            Some(field) => sqlx::query_scalar::<_, Option<Uuid>>(&format!(
                "SELECT t.{field}::uuid FROM {table} AS t WHERE t.id = $1"
            ))
            .bind(record_id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .flatten(),
            None => None,
        };
        return Ok(Owner { company_id });
    }
    if registry.doc_type(resource).is_ok() {
        let row: Option<(String, Uuid)> =
            sqlx::query_as("SELECT doc_type, company_id FROM document WHERE id = $1")
                .bind(record_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((doc_type, company_id)) = row.filter(|(doc_type, _)| doc_type == resource) else {
            return Err(missing());
        };
        if !crate::document::reachable(ctx, "read", &[record_id])
            .await?
            .contains(&record_id)
        {
            return Err(missing());
        }
        if action != "read"
            && !crate::document::reachable(ctx, action, &[record_id])
                .await?
                .contains(&record_id)
        {
            return Err(Error::forbidden(format!(
                "permission '{doc_type}:{action}' is required"
            )));
        }
        return Ok(Owner {
            company_id: Some(company_id),
        });
    }
    if crate::record_type::is_type_name(resource) {
        let company_id = crate::record_type::read_company(ctx, resource, record_id).await?;
        if action != "read"
            && !crate::record_type::reachable(ctx, resource, action, &[record_id])
                .await?
                .contains(&record_id)
        {
            return Err(Error::forbidden(format!(
                "permission '{resource}:{action}' is required"
            )));
        }
        return Ok(Owner { company_id });
    }
    Err(Error::field(
        "resource",
        "must be an entity, a document type or a record type (meta.describe)",
    ))
}

/// An attachment by id, after checking that the caller may `action` its
/// record. One on a record the caller may not read is not found.
async fn load(ctx: &mut Ctx<'_>, id: Uuid, action: &str) -> Result<AttachmentInfo> {
    let info: AttachmentInfo = sqlx::query_as(&format!("{INFO} WHERE a.id = $1"))
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("attachment"))?;
    match owner(ctx, &info.resource, info.record_id, action).await {
        Err(Error::NotFound(_)) => Err(Error::not_found("attachment")),
        Err(error) => Err(error),
        Ok(_) => Ok(info),
    }
}

/// Of `ids`, the attachments the caller sees, with the media type of each:
/// those not removed, on a record the caller may read. What a `file`
/// custom field shows and may be set to. Any other is left out, whether
/// it exists or not.
pub(crate) async fn shown_to(
    ctx: &mut Ctx<'_>,
    ids: &[Uuid],
) -> Result<std::collections::BTreeMap<Uuid, Option<String>>> {
    let rows: Vec<(Uuid, String, Uuid, Option<String>)> = sqlx::query_as(
        "SELECT id, resource, record_id, media_type FROM attachment
         WHERE id = ANY($1) AND removed_at IS NULL AND payload_id IS NOT NULL",
    )
    .bind(ids)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut shown = std::collections::BTreeMap::new();
    for (id, resource, record_id, media_type) in rows {
        match owner(ctx, &resource, record_id, "read").await {
            Ok(_) => {
                shown.insert(id, media_type);
            }
            Err(Error::NotFound(_) | Error::Forbidden(_) | Error::Validation(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(shown)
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

fn check_kind(kind: &str) -> bool {
    let mut chars = kind.chars();
    kind.len() <= 40
        && chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

// --------------------------------------------------------------------- add

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AddInput {
    /// The entity or document type of the record, such as `item` or
    /// `sales_order`.
    resource: String,
    /// The record the file goes on.
    record_id: Uuid,
    /// The file's name, as it is to be shown.
    name: String,
    /// What the file is, lowercase: photo, drawing, program.
    kind: Option<String>,
    /// The file's media type, such as `image/jpeg`.
    media_type: Option<String>,
    /// The file as text. Give this or `content_base64`.
    content: Option<String>,
    /// The file, base64-encoded: for bytes that are not UTF-8.
    content_base64: Option<String>,
}

/// What `attachment.add` returns.
#[derive(Serialize, JsonSchema)]
struct Added {
    #[serde(flatten)]
    attachment: AttachmentInfo,
    /// The same bytes were already on the record: nothing new was added,
    /// and this is the attachment that shows them.
    repeat: bool,
}

struct Add;

#[async_trait]
impl Command for Add {
    type Input = AddInput;
    type Output = Added;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "attachment.add",
            "Attach a file to a record of an entity or a document: a photo, a drawing, a \
             program, a scan. Takes the permission to update the record. The same bytes on the \
             same record again add nothing and return the attachment that shows them, with \
             repeat true. Files are kept by their content hash, once per company; at most 16 \
             MiB. The bytes never reach the audit log or the events: they keep a hash.",
        )
        .label("Attach file")
        .resource("attachment")
        .target(false)
        .redact(&["content", "content_base64"])
        .max_input_bytes(MAX_INPUT_BYTES)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AddInput) -> Result<Added> {
        use base64::Engine as _;
        let owner = owner(ctx, &input.resource, input.record_id, "update").await?;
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
        if bytes.is_empty() {
            return Err(Error::field("content", "is empty"));
        }
        if bytes.len() > MAX_BYTES {
            return Err(Error::field(
                "content",
                format!(
                    "is {} bytes; an attachment holds at most {MAX_BYTES}",
                    bytes.len()
                ),
            ));
        }
        let name = label_text(Some(input.name))
            .ok_or_else(|| Error::field("name", "must not be empty"))?;
        let kind = label_text(input.kind);
        if let Some(kind) = &kind
            && !check_kind(kind)
        {
            return Err(Error::field(
                "kind",
                "must be a lowercase word such as photo or drawing",
            ));
        }
        let media_type = label_text(input.media_type).map(|m| m.to_ascii_lowercase());
        if let Some(media_type) = &media_type
            && (!media_type.contains('/') || media_type.chars().any(char::is_whitespace))
        {
            return Err(Error::field(
                "media_type",
                "is not a media type such as image/jpeg",
            ));
        }

        // The bytes, once per company (per sender for a record of no
        // company), as a payload is.
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let conflict = if owner.company_id.is_some() {
            "ON CONFLICT (channel, company_id, sha256) WHERE company_id IS NOT NULL DO NOTHING"
        } else {
            "ON CONFLICT (channel, received_by, sha256) WHERE company_id IS NULL DO NOTHING"
        };
        sqlx::query(&format!(
            "INSERT INTO payload (id, channel, company_id, sha256, size, content, media_type,
                                  filename, source, received_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, NULL, $9) {conflict}"
        ))
        .bind(new_id())
        .bind(CHANNEL)
        .bind(owner.company_id)
        .bind(&sha256)
        .bind(bytes.len() as i32)
        .bind(&bytes)
        .bind(&media_type)
        .bind(&name)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        let payload_id: Uuid = sqlx::query_scalar(
            "SELECT id FROM payload
             WHERE channel = $1 AND sha256 = $2
               AND CASE WHEN $3::uuid IS NULL THEN company_id IS NULL AND received_by = $4
                        ELSE company_id = $3 END",
        )
        .bind(CHANNEL)
        .bind(&sha256)
        .bind(owner.company_id)
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?;

        ctx.touch(&input.resource, input.record_id);
        // The same bytes already shown on the record.
        let shown: Option<AttachmentInfo> = sqlx::query_as(&format!(
            "{INFO} WHERE a.resource = $1 AND a.record_id = $2 AND a.payload_id = $3
                      AND a.removed_at IS NULL
             ORDER BY a.added_at LIMIT 1"
        ))
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(payload_id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if let Some(attachment) = shown {
            ctx.touch("attachment", attachment.id);
            ctx.no_change();
            return Ok(Added {
                attachment,
                repeat: true,
            });
        }

        let id = new_id();
        sqlx::query(
            "INSERT INTO attachment (id, resource, record_id, company_id, payload_id, name, kind,
                                     media_type, added_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(owner.company_id)
        .bind(payload_id)
        .bind(&name)
        .bind(&kind)
        .bind(&media_type)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("attachment", id);
        let attachment = sqlx::query_as(&format!("{INFO} WHERE a.id = $1"))
            .bind(id)
            .fetch_one(&mut *ctx.conn)
            .await?;
        Ok(Added {
            attachment,
            repeat: false,
        })
    }
}

// ------------------------------------------------------------------ remove

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdInput {
    /// The attachment.
    id: Uuid,
}

struct Remove;

#[async_trait]
impl Command for Remove {
    type Input = IdInput;
    type Output = AttachmentInfo;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "attachment.remove",
            "Remove an attachment from its record: it no longer shows its file, and is kept \
             with who removed it and when. Takes the permission to update the record. The \
             bytes are let go of only when no attachment shows them (attachment.purge).",
        )
        .label("Remove attachment")
        .resource("attachment")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<AttachmentInfo> {
        let info = load(ctx, input.id, "update").await?;
        ctx.touch(&info.resource, info.record_id);
        ctx.touch("attachment", info.id);
        if info.removed_at.is_some() {
            ctx.no_change();
            return Ok(info);
        }
        sqlx::query(
            "UPDATE attachment SET removed_by = $2, removed_at = now()
             WHERE id = $1 AND removed_at IS NULL",
        )
        .bind(info.id)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(sqlx::query_as(&format!("{INFO} WHERE a.id = $1"))
            .bind(info.id)
            .fetch_one(&mut *ctx.conn)
            .await?)
    }
}

// -------------------------------------------------------------------- list

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// The entity or document type of the record.
    resource: String,
    /// The record.
    record_id: Uuid,
    /// Also the attachments that were removed, without their files.
    #[serde(default)]
    include_removed: bool,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Attachments to skip, for paging.
    offset: Option<i64>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Page<AttachmentInfo>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "attachment.list",
            "The files attached to a record, oldest first, without their bytes. Takes the \
             permission to read the record.",
        )
        .label("Attachments")
        .resource("attachment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<AttachmentInfo>> {
        owner(ctx, &input.resource, input.record_id, "read").await?;
        const WHERE: &str = "a.resource = $1 AND a.record_id = $2 AND ($3 OR a.removed_at IS NULL)";
        let total: i64 =
            sqlx::query_scalar(&format!("SELECT count(*) FROM attachment a WHERE {WHERE}"))
                .bind(&input.resource)
                .bind(input.record_id)
                .bind(input.include_removed)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let items = sqlx::query_as(&format!(
            "{INFO} WHERE {WHERE} ORDER BY a.added_at, a.id LIMIT $4 OFFSET $5"
        ))
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(input.include_removed)
        .bind(ctx.actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Page { items, total })
    }
}

// ----------------------------------------------------------------- content

/// An attachment's bytes.
#[derive(Serialize, JsonSchema)]
struct ContentOutput {
    id: Uuid,
    name: String,
    media_type: Option<String>,
    sha256: String,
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
            "attachment.content",
            "An attachment's file, base64-encoded, exactly as it was attached. Takes the \
             permission to read the record. A removed attachment shows no file.",
        )
        .label("Attachment content")
        .resource("attachment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<ContentOutput> {
        use base64::Engine as _;
        let info = load(ctx, input.id, "read").await?;
        if info.removed_at.is_some() {
            return Err(Error::not_found("attachment"));
        }
        let bytes: Vec<u8> = sqlx::query_scalar(
            "SELECT p.content FROM attachment a JOIN payload p ON p.id = a.payload_id
             WHERE a.id = $1",
        )
        .bind(info.id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("attachment"))?;
        Ok(ContentOutput {
            id: info.id,
            name: info.name,
            media_type: info.media_type,
            sha256: info.sha256.unwrap_or_default(),
            content_base64: base64::engine::general_purpose::STANDARD.encode(bytes),
        })
    }
}

// ------------------------------------------------------------------- purge

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PurgeInput {
    /// Only bytes whose last attachment was removed at least this many
    /// days ago: 7 or more.
    older_than_days: u32,
}

#[derive(Serialize, JsonSchema)]
struct Purged {
    /// Files whose bytes were deleted.
    deleted: u64,
}

struct Purge;

#[async_trait]
impl Command for Purge {
    type Input = PurgeInput;
    type Output = Purged;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "attachment.purge",
            "Delete the bytes of attached files that no attachment shows any more: every \
             attachment of them was removed, the last at least older_than_days ago (7 or \
             more). The removed attachments stay, without their files. Takes \
             attachment:purge for all companies.",
        )
        .permission(PURGE)
        .label("Purge attachments")
        .resource("attachment")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PurgeInput) -> Result<Purged> {
        ctx.actor.require_global(PURGE)?;
        if input.older_than_days < MIN_PURGE_DAYS {
            return Err(Error::field(
                "older_than_days",
                format!("must be {MIN_PURGE_DAYS} or more"),
            ));
        }
        // Locked, so that a file attached again meanwhile waits for this
        // and then stores its bytes anew.
        let gone: Vec<Uuid> = sqlx::query_scalar(
            "SELECT p.id FROM payload p
             WHERE p.channel = $1
               AND NOT EXISTS (
                   SELECT 1 FROM attachment a WHERE a.payload_id = p.id
                     AND (a.removed_at IS NULL
                          OR a.removed_at > now() - make_interval(days => $2)))
               AND NOT EXISTS (SELECT 1 FROM queue_item q WHERE q.payload_id = p.id)
             FOR UPDATE OF p",
        )
        .bind(CHANNEL)
        .bind(input.older_than_days.min(100_000) as i32)
        .fetch_all(&mut *ctx.conn)
        .await?;
        if gone.is_empty() {
            ctx.no_change();
            return Ok(Purged { deleted: 0 });
        }
        sqlx::query("SELECT set_config('erpcraft.purge_payload', 'on', true)")
            .execute(&mut *ctx.conn)
            .await?;
        sqlx::query("UPDATE attachment SET payload_id = NULL WHERE payload_id = ANY($1)")
            .bind(&gone)
            .execute(&mut *ctx.conn)
            .await?;
        let deleted = sqlx::query("DELETE FROM payload WHERE id = ANY($1)")
            .bind(&gone)
            .execute(&mut *ctx.conn)
            .await?
            .rows_affected();
        sqlx::query("SELECT set_config('erpcraft.purge_payload', 'off', true)")
            .execute(&mut *ctx.conn)
            .await?;
        Ok(Purged { deleted })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_lowercase_words() {
        assert!(check_kind("photo"));
        assert!(check_kind("setup_sheet2"));
        assert!(!check_kind("Photo"));
        assert!(!check_kind("2d"));
        assert!(!check_kind("a b"));
        assert!(!check_kind(&"x".repeat(41)));
    }

    #[test]
    fn a_full_file_fits_the_input() {
        // Base64 of the largest file, with room for the rest of the input.
        assert!(MAX_INPUT_BYTES >= MAX_BYTES.div_ceil(3) * 4);
    }
}
