//! Codes (#5): text on a label, a badge or a traveler, linked to the
//! record it names so that a scan finds it (`scan.resolve`, see
//! [`crate::scan`]).
//!
//! A code names a record of an entity, a document type, a record type or
//! a module's own table ([`crate::OwnedResource`]), and optionally one
//! numbered line of it: an operation of a production order on a traveler.
//! Items, lots, serial numbers, locations, machines, people's badges and
//! fixtures all take codes this way; a module whose records already carry
//! a code in a field (a handling unit's SSCC) declares that field instead
//! ([`crate::scan::ScanKey`]) and needs no code row.
//!
//! **Permissions follow the record.** Whoever may read the record sees its
//! codes and finds it by scanning one; whoever may update it links and
//! unlinks them. A record the caller may not read is answered as one that
//! does not exist. One text may name several records, so linking a text
//! never tells whether it names a record the caller cannot see.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::authz::Target;
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};

/// The longest code.
pub const MAX_LEN: usize = 512;

/// The symbologies a code is kept under.
pub const SYMBOLOGIES: &[&str] = &[
    "code128",
    "gs1_128",
    "qr",
    "gs1_qr",
    "datamatrix",
    "gs1_datamatrix",
    "gtin",
    "sscc",
    "code39",
    "other",
];

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Link), command(Unlink), command(List)]
}

/// A code, as the code commands return it.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct CodeInfo {
    pub id: Uuid,
    /// The text, as read: trimmed; a GTIN as its 14 digits.
    pub value: String,
    pub symbology: String,
    /// The entity, document type, record type or resource it names.
    pub resource: String,
    pub record_id: Uuid,
    /// The line of the record it names, if any.
    pub line_no: Option<i32>,
    /// The record's company; none for a record of no one company.
    pub company_id: Option<Uuid>,
    pub note: Option<String>,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
}

const INFO: &str = "SELECT id, value, symbology, resource, record_id, line_no, company_id, note, \
                    created_by, created_at FROM code";

/// A record the caller may reach, as a code or a scan sees it.
#[derive(Debug, Clone)]
pub struct Reached {
    /// Its company; none for a record of no one company.
    pub company_id: Option<Uuid>,
    /// A document's status.
    pub status: Option<String>,
    /// The module that keeps it.
    pub module: Option<String>,
}

/// Whether the caller may `action` (`read` or `update`) the record
/// `id` of `resource`, and what it is. A record the caller may not read,
/// that does not exist, or whose module is turned off for its company, is
/// `Ok(None)`; a readable one the caller may not update is
/// [`Error::Forbidden`].
pub async fn reach(
    ctx: &mut Ctx<'_>,
    resource: &str,
    id: Uuid,
    action: &str,
) -> Result<Option<Reached>> {
    let registry = ctx.kernel.registry();
    let forbidden = || Error::forbidden(format!("permission '{resource}:{action}' is required"));
    let reached = if let Ok(meta) = registry.entity(resource) {
        let (table, company_field, module) = (
            meta.table.clone(),
            meta.company_field.clone(),
            meta.module.clone(),
        );
        if !crate::entity::readable_ids(ctx, resource, &[id])
            .await?
            .contains(&id)
        {
            return Ok(None);
        }
        if action != "read"
            && !crate::entity::reachable_ids(ctx, resource, action, &[id])
                .await?
                .contains(&id)
        {
            return Err(forbidden());
        }
        let company_id = match company_field {
            Some(field) => sqlx::query_scalar::<_, Option<Uuid>>(&format!(
                "SELECT t.{field}::uuid FROM {table} AS t WHERE t.id = $1"
            ))
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .flatten(),
            None => None,
        };
        Reached {
            company_id,
            status: None,
            module: Some(module),
        }
    } else if let Ok(entry) = registry.doc_type(resource) {
        let module = entry.meta.module.clone();
        let row: Option<(Uuid, String)> = sqlx::query_as(
            "SELECT company_id, status FROM document WHERE id = $1 AND doc_type = $2",
        )
        .bind(id)
        .bind(resource)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some((company_id, status)) = row else {
            return Ok(None);
        };
        if !crate::document::readable(ctx, &[id]).await?.contains(&id) {
            return Ok(None);
        }
        if action != "read"
            && !crate::document::reachable(ctx, action, &[id])
                .await?
                .contains(&id)
        {
            return Err(forbidden());
        }
        Reached {
            company_id: Some(company_id),
            status: Some(status),
            module: Some(module),
        }
    } else if crate::record_type::is_type_name(resource) {
        let company_id = match crate::record_type::read_company(ctx, resource, id).await {
            Ok(company) => company,
            Err(Error::NotFound(_) | Error::Forbidden(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        if action != "read"
            && !crate::record_type::reachable(ctx, resource, action, &[id])
                .await?
                .contains(&id)
        {
            return Err(forbidden());
        }
        Reached {
            company_id,
            status: None,
            module: crate::record_type::namespace_of(resource).map(str::to_owned),
        }
    } else if let Some((module, owned)) = registry.owned_resource(resource) {
        let row: Option<Option<Uuid>> = sqlx::query_scalar(&format!(
            "SELECT t.{}::uuid FROM {} AS t WHERE t.id = $1",
            owned.company_column, owned.table
        ))
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some(company_id) = row else {
            return Ok(None);
        };
        let holds = |action: &str| {
            let permission = format!("{resource}:{action}");
            match company_id {
                Some(company) => ctx.actor.can_on(
                    &permission,
                    Target::Company(company),
                    &serde_json::Value::Null,
                ),
                None => ctx.actor.can_any(&permission),
            }
        };
        if !holds("read") {
            return Ok(None);
        }
        if action != "read" && !holds(action) {
            return Err(forbidden());
        }
        Reached {
            company_id,
            status: None,
            module: Some(module.to_owned()),
        }
    } else {
        return Ok(None);
    };
    if let (Some(module), Some(company)) = (&reached.module, reached.company_id)
        && crate::zone::is_off(registry, &mut *ctx.conn, module, company).await?
    {
        return Ok(None);
    }
    Ok(Some(reached))
}

/// The text as a code of `symbology` is kept: trimmed; a GTIN (of 8, 12,
/// 13 or 14 digits) as 14 digits under `gtin`; an SSCC checked.
pub fn normalize(value: &str, symbology: &str) -> Result<(String, String)> {
    let value = value.trim();
    if value.is_empty() {
        return Err(Error::field("value", "is required"));
    }
    if value.chars().count() > MAX_LEN {
        return Err(Error::field(
            "value",
            format_args!("is longer than {MAX_LEN} characters"),
        ));
    }
    if value.chars().any(|c| c.is_control() && c != crate::gs1::GS) {
        return Err(Error::field("value", "holds control characters"));
    }
    let symbology = symbology.trim();
    if !SYMBOLOGIES.contains(&symbology) {
        return Err(Error::field(
            "symbology",
            format_args!("must be one of {}", SYMBOLOGIES.join(", ")),
        ));
    }
    match symbology {
        "gtin" => crate::gs1::gtin14(value)
            .map(|v| (v, "gtin".to_owned()))
            .ok_or_else(|| {
                Error::field(
                    "value",
                    "is not a GTIN: 8, 12, 13 or 14 digits with a valid check digit",
                )
            }),
        "sscc" => {
            let ok = value.len() == 18
                && value.bytes().all(|b| b.is_ascii_digit())
                && crate::gs1::valid_check_digit(value);
            if ok {
                Ok((value.to_owned(), "sscc".to_owned()))
            } else {
                Err(Error::field(
                    "value",
                    "is not an SSCC: 18 digits with a valid check digit",
                ))
            }
        }
        other => Ok((value.to_owned(), other.to_owned())),
    }
}

/// A code to link.
#[derive(Debug, Clone)]
pub struct NewCode {
    pub value: String,
    pub symbology: String,
    pub resource: String,
    pub record_id: Uuid,
    pub line_no: Option<i32>,
    pub note: Option<String>,
}

/// Link `new` to its record, as the caller, who must be able to update
/// the record. Linking the same text to the same record (and line) again
/// returns the code already there and changes nothing.
pub async fn link(ctx: &mut Ctx<'_>, new: NewCode) -> Result<CodeInfo> {
    let (value, symbology) = normalize(&new.value, &new.symbology)?;
    if new.line_no.is_some_and(|n| n < 1) {
        return Err(Error::field("line_no", "must be 1 or more"));
    }
    if new.note.as_deref().is_some_and(|n| n.chars().count() > 500) {
        return Err(Error::field("note", "is longer than 500 characters"));
    }
    let Some(record) = reach(ctx, &new.resource, new.record_id, "update").await? else {
        return Err(Error::not_found(&new.resource));
    };
    if let Some(existing) = sqlx::query_as::<_, CodeInfo>(&format!(
        "{INFO} WHERE value = $1 AND resource = $2 AND record_id = $3
           AND COALESCE(line_no, 0) = COALESCE($4, 0)"
    ))
    .bind(&value)
    .bind(&new.resource)
    .bind(new.record_id)
    .bind(new.line_no)
    .fetch_optional(&mut *ctx.conn)
    .await?
    {
        ctx.no_change();
        return Ok(existing);
    }
    let id = new_id();
    let info: CodeInfo = sqlx::query_as(
        "INSERT INTO code (id, value, symbology, resource, record_id, line_no, company_id, \
                           note, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         RETURNING id, value, symbology, resource, record_id, line_no, company_id, note, \
                   created_by, created_at",
    )
    .bind(id)
    .bind(&value)
    .bind(&symbology)
    .bind(&new.resource)
    .bind(new.record_id)
    .bind(new.line_no)
    .bind(record.company_id)
    .bind(new.note.as_deref().map(str::trim).filter(|n| !n.is_empty()))
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    ctx.touch("code", id);
    Ok(info)
}

/// The code of `symbology` that names the record (and line), made with
/// `prefix` and a random part when there is none yet: for labels and
/// travelers that print a code for a record that has none. The caller
/// must be able to update the record to make one.
pub async fn ensure(
    ctx: &mut Ctx<'_>,
    resource: &str,
    record_id: Uuid,
    line_no: Option<i32>,
    symbology: &str,
    prefix: &str,
) -> Result<CodeInfo> {
    if reach(ctx, resource, record_id, "read").await?.is_none() {
        return Err(Error::not_found(resource));
    }
    if let Some(existing) = sqlx::query_as::<_, CodeInfo>(&format!(
        "{INFO} WHERE resource = $1 AND record_id = $2 AND COALESCE(line_no, 0) = COALESCE($3, 0)
           AND symbology = $4 ORDER BY created_at, id LIMIT 1"
    ))
    .bind(resource)
    .bind(record_id)
    .bind(line_no)
    .bind(symbology)
    .fetch_optional(&mut *ctx.conn)
    .await?
    {
        return Ok(existing);
    }
    let random = new_id().simple().to_string().to_uppercase();
    link(
        ctx,
        NewCode {
            value: format!("{prefix}{}", &random[..12]),
            symbology: symbology.to_owned(),
            resource: resource.to_owned(),
            record_id,
            line_no,
            note: None,
        },
    )
    .await
}

// ------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LinkInput {
    /// The text as the scanner reads it. A GTIN is kept as 14 digits.
    value: String,
    /// How it is printed or read: code128, gs1_128, qr, gs1_qr,
    /// datamatrix, gs1_datamatrix, gtin, sscc, code39 or other.
    symbology: String,
    /// What it names: an entity, a document type, a record type or a
    /// module's resource.
    resource: String,
    /// The record it names.
    record_id: Uuid,
    /// The line of the record it names (an operation's line number), if
    /// any.
    line_no: Option<i32>,
    /// Why it was linked, for people.
    note: Option<String>,
}

struct Link;

#[async_trait]
impl Command for Link {
    type Input = LinkInput;
    type Output = CodeInfo;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "code.link",
            "Link a code (the text a scanner reads from a label, a badge or a traveler) to the \
             record it names, so that scanning it finds the record. Needs the right to update \
             the record. One text may name several records; linking the same text to the same \
             record again changes nothing.",
        )
        .label("Link code")
        .resource("code")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LinkInput) -> Result<CodeInfo> {
        let resource = input.resource.trim().to_owned();
        if resource.is_empty() {
            return Err(Error::field("resource", "is required"));
        }
        link(
            ctx,
            NewCode {
                value: input.value,
                symbology: input.symbology,
                resource,
                record_id: input.record_id,
                line_no: input.line_no,
                note: input.note,
            },
        )
        .await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UnlinkInput {
    /// The code.
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct UnlinkOutput {
    /// The code that was unlinked.
    id: Uuid,
}

struct Unlink;

#[async_trait]
impl Command for Unlink {
    type Input = UnlinkInput;
    type Output = UnlinkOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "code.unlink",
            "Unlink a code from its record: scanning it no longer finds the record. Needs the \
             right to update the record.",
        )
        .label("Unlink code")
        .resource("code")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UnlinkInput) -> Result<UnlinkOutput> {
        let row: Option<(String, Uuid)> =
            sqlx::query_as("SELECT resource, record_id FROM code WHERE id = $1 FOR UPDATE")
                .bind(input.id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((resource, record_id)) = row else {
            return Err(Error::not_found("code"));
        };
        if reach(ctx, &resource, record_id, "update").await?.is_none() {
            return Err(Error::not_found("code"));
        }
        sqlx::query("DELETE FROM code WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("code", input.id);
        Ok(UnlinkOutput { id: input.id })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// The entity, document type, record type or resource of the record.
    resource: String,
    /// The record whose codes to list.
    record_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
struct ListOutput {
    /// Its codes, oldest first.
    items: Vec<CodeInfo>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = ListOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "code.list",
            "The codes linked to a record you may read, with the line of the record each names.",
        )
        .label("Codes")
        .resource("code")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<ListOutput> {
        let resource = input.resource.trim();
        if reach(ctx, resource, input.record_id, "read")
            .await?
            .is_none()
        {
            return Err(Error::not_found(resource));
        }
        let items = sqlx::query_as(&format!(
            "{INFO} WHERE resource = $1 AND record_id = $2 ORDER BY created_at, id"
        ))
        .bind(resource)
        .bind(input.record_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(ListOutput { items })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_kept_trimmed_and_gtins_as_fourteen_digits() {
        assert_eq!(
            normalize(" BIN-1 ", "code128").unwrap(),
            ("BIN-1".into(), "code128".into())
        );
        assert_eq!(
            normalize("9501101530003", "gtin").unwrap().0,
            "09501101530003"
        );
        assert!(normalize("9501101530004", "gtin").is_err());
        assert!(normalize("x", "ean99").is_err());
        assert!(normalize("", "qr").is_err());
        assert!(normalize("a\nb", "qr").is_err());
    }
}
