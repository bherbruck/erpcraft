//! External keys: the ids other systems know records by.
//!
//! A record of an entity or a document can carry keys, each the id one
//! external system (`external_system`) knows it by. Clients then use their
//! own ids:
//!
//! - **`$external` in any input.** An object whose only key is `$external`,
//!   `{"$external": {"system": "shop", "resource": "item", "id": "SKU-1"}}`,
//!   stands for the id of the record with that key, anywhere in a
//!   command's input. A `company_id` beside `system` says whose record it
//!   is when several companies have one. A key that names no record the
//!   caller may read is refused in the same words as one that names none,
//!   so that nobody learns what exists.
//! - **`$external_key` on a create.** `entity.create`, `document.create`
//!   and every command that declares [`CommandSpec::creates`] take a
//!   top-level `"$external_key": {"system", "id"}`. The record it names is
//!   returned when it exists, with [`Outcome::existing`] set and nothing
//!   run; otherwise the command runs and the key is bound to what it
//!   created. A client that sends a record twice, a day or a year apart,
//!   gets one record.
//!
//! A key is never changed. It is forgotten only with its record (a deleted
//! draft, a deleted record of an entity), so it cannot be bound elsewhere.
//! A service principal with a client policy binds keys only in the systems
//! its policy names (`key_systems`), so that no client can take another's
//! ids first.
//!
//! [`CommandSpec::creates`]: crate::CommandSpec::creates
//! [`Outcome::existing`]: crate::Outcome::existing

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::registry::CommandEntry;

/// The key of a reference in an input.
pub const REFERENCE: &str = "$external";
/// The key of the external key a create is to bind.
pub const CREATE_KEY: &str = "$external_key";
const MAX_LOOKUP: usize = 500;

pub(crate) fn commands() -> Vec<std::sync::Arc<dyn DynCommand>> {
    vec![command(Bind), command(Lookup), command(List)]
}

/// What a key is of: a record of an entity, or a document of a type.
enum Resource {
    Entity,
    Document,
}

fn resource_kind(ctx: &Ctx<'_>, resource: &str) -> Result<Resource> {
    let registry = ctx.kernel.registry();
    if registry.doc_type(resource).is_ok() {
        Ok(Resource::Document)
    } else if registry.entity(resource).is_ok() {
        Ok(Resource::Entity)
    } else {
        Err(Error::field(
            "resource",
            format!("'{resource}' is neither an entity nor a document type"),
        ))
    }
}

/// Of these records of `resource`, those the actor may `action`.
async fn reachable(
    ctx: &mut Ctx<'_>,
    resource: &str,
    action: &str,
    ids: &[Uuid],
) -> Result<Vec<Uuid>> {
    let reached = match resource_kind(ctx, resource)? {
        Resource::Document => {
            let docs = crate::document::reachable(ctx, action, ids).await?;
            // Of this type only.
            let typed: Vec<Uuid> =
                sqlx::query_scalar("SELECT id FROM document WHERE id = ANY($1) AND doc_type = $2")
                    .bind(docs.into_iter().collect::<Vec<_>>())
                    .bind(resource)
                    .fetch_all(&mut *ctx.conn)
                    .await?;
            typed.into_iter().collect()
        }
        Resource::Entity => crate::entity::reachable_ids(ctx, resource, action, ids).await?,
    };
    Ok(ids
        .iter()
        .copied()
        .filter(|id| reached.contains(id))
        .collect())
}

/// The company a record belongs to, as its keys are kept: a document's,
/// an entity's company field, or `None` for a record shared by all
/// companies. `Err` when there is no such record.
async fn record_company(ctx: &mut Ctx<'_>, resource: &str, id: Uuid) -> Result<Option<Uuid>> {
    let missing = || Error::field("record_id", format!("names no {resource}"));
    match resource_kind(ctx, resource)? {
        Resource::Document => {
            let company: Option<Uuid> = sqlx::query_scalar(
                "SELECT company_id FROM document WHERE id = $1 AND doc_type = $2",
            )
            .bind(id)
            .bind(resource)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            company.map(Some).ok_or_else(missing)
        }
        Resource::Entity => {
            let meta = ctx.kernel.registry().entity(resource)?;
            let column = match meta.company_field.as_deref() {
                Some(field) if field != "id" => format!("t.{field}::uuid"),
                _ => "NULL::uuid".to_owned(),
            };
            let row: Option<Option<Uuid>> = sqlx::query_scalar(&format!(
                "SELECT {column} FROM {} AS t WHERE t.id = $1",
                meta.table
            ))
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            row.ok_or_else(missing)
        }
    }
}

/// Does the record still exist? A key outlives a record deleted other than
/// through the kernel; such a key is stale.
async fn exists(ctx: &mut Ctx<'_>, resource: &str, id: Uuid) -> Result<bool> {
    match record_company(ctx, resource, id).await {
        Ok(_) => Ok(true),
        Err(Error::Validation(_)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The keyed records with this key, of any company when `company` is
/// `None`, else of that company or shared by all.
async fn keyed(
    ctx: &mut Ctx<'_>,
    system: &str,
    resource: &str,
    external_id: &str,
    company: Option<Uuid>,
) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT record_id FROM external_key
         WHERE system = $1 AND resource = $2 AND external_id = $3
           AND ($4::uuid IS NULL OR company_id = $4 OR company_id IS NULL)
         ORDER BY company_id NULLS LAST, id",
    )
    .bind(system)
    .bind(resource)
    .bind(external_id)
    .bind(company)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

/// The record with this key that the actor may read, if any. A key of a
/// record the actor may not read reads as none.
pub async fn find(
    ctx: &mut Ctx<'_>,
    system: &str,
    resource: &str,
    external_id: &str,
    company: Option<Uuid>,
) -> Result<Option<Uuid>> {
    let ids = keyed(ctx, system, resource, external_id, company).await?;
    let readable = reachable(ctx, resource, "read", &ids).await?;
    match readable.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(*one)),
        _ => Err(Error::validation(format!(
            "the key {system}/{external_id} names a {resource} of more than one company: \
             say which with company_id"
        ))),
    }
}

/// Refuse a system that is not active, and, for a service principal with
/// a client policy, one its policy does not name in `key_systems`.
async fn may_bind_in(ctx: &mut Ctx<'_>, system: &str) -> Result<()> {
    // A service principal binds only in the systems its client policy
    // names: with no policy, or none named, in none.
    if ctx.actor.principal.is_service()
        && !ctx
            .actor
            .client
            .as_ref()
            .and_then(|policy| policy.key_systems.as_ref())
            .is_some_and(|systems| systems.iter().any(|s| s == system))
    {
        return Err(Error::forbidden(format!(
            "this client may not bind keys in the system {system}: its client policy does not \
             name it in key_systems"
        )));
    }
    let active: Option<bool> =
        sqlx::query_scalar("SELECT active FROM external_system WHERE code = $1")
            .bind(system)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    match active {
        Some(true) => Ok(()),
        Some(false) => Err(Error::field("system", format!("{system} is not active"))),
        None => Err(Error::field(
            "system",
            format!("names no external system: {system}"),
        )),
    }
}

/// Bind a key to a record. The record must be one this command created or
/// touched, or one the actor may update. The key must be free: a key is
/// bound once, to one record.
pub async fn bind(
    ctx: &mut Ctx<'_>,
    system: &str,
    resource: &str,
    external_id: &str,
    record_id: Uuid,
) -> Result<Uuid> {
    check_external_id(external_id)?;
    may_bind_in(ctx, system).await?;
    let company = record_company(ctx, resource, record_id).await?;
    let touched = ctx.touched.contains(&(resource.to_owned(), record_id));
    if !touched
        && reachable(ctx, resource, "update", &[record_id])
            .await?
            .is_empty()
    {
        return Err(Error::forbidden(format!(
            "permission '{resource}:update' is required"
        )));
    }
    let id = new_id();
    let inserted = sqlx::query(
        "INSERT INTO external_key (id, company_id, system, resource, external_id, record_id,
             created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         ON CONFLICT (company_id, system, resource, external_id) DO NOTHING",
    )
    .bind(id)
    .bind(company)
    .bind(system)
    .bind(resource)
    .bind(external_id)
    .bind(record_id)
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        // Whether the record the key is bound to can be read or not, the
        // same words: they tell nothing about that record.
        return Err(Error::duplicate(GENERIC_DUPLICATE));
    }
    ctx.touch("external_key", id);
    Ok(id)
}

/// Forget the keys of a record that is being deleted.
pub async fn forget(ctx: &mut Ctx<'_>, resource: &str, record_id: Uuid) -> Result<()> {
    sqlx::query("SELECT set_config('erpcraft.forget_key', 'on', true)")
        .execute(&mut *ctx.conn)
        .await?;
    let deleted = sqlx::query("DELETE FROM external_key WHERE resource = $1 AND record_id = $2")
        .bind(resource)
        .bind(record_id)
        .execute(&mut *ctx.conn)
        .await;
    sqlx::query("SELECT set_config('erpcraft.forget_key', 'off', true)")
        .execute(&mut *ctx.conn)
        .await?;
    deleted?;
    Ok(())
}

fn check_external_id(external_id: &str) -> Result<()> {
    if external_id.is_empty() || external_id.chars().count() > 200 {
        return Err(Error::field("external_id", "must have 1 to 200 characters"));
    }
    Ok(())
}

// -------------------------------------------------------------- references

/// A reference as an input writes it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    system: String,
    resource: String,
    id: String,
    company_id: Option<Uuid>,
}

/// Where the references of an input are: the JSON pointer of each, and
/// its path as an error names it (`body.lines.0.account_id`).
fn references(value: &Value, pointer: &str, path: &str, found: &mut Vec<(String, String)>) {
    match value {
        Value::Object(map) => {
            if map.contains_key(REFERENCE) {
                found.push((pointer.to_owned(), path.to_owned()));
                return;
            }
            for (key, child) in map {
                // The key a create binds is not a reference.
                if pointer.is_empty() && key == CREATE_KEY {
                    continue;
                }
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                references(child, &format!("{pointer}/{escaped}"), &path, found);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                let path = if path.is_empty() {
                    index.to_string()
                } else {
                    format!("{path}.{index}")
                };
                references(child, &format!("{pointer}/{index}"), &path, found);
            }
        }
        _ => {}
    }
}

/// Replace every `{"$external": ...}` in `input` by the id of the record
/// it names.
pub(crate) async fn resolve_refs(ctx: &mut Ctx<'_>, input: &mut Value) -> Result<()> {
    let mut found = vec![];
    references(input, "", "", &mut found);
    for (pointer, path) in found {
        let field = if path.is_empty() { "input" } else { &path };
        let Some(Value::Object(object)) = input.pointer(&pointer) else {
            continue;
        };
        if object.len() != 1 {
            return Err(Error::field(
                field,
                format!(
                    "has {REFERENCE} beside other keys: a reference is an object of that key alone"
                ),
            ));
        }
        let reference: Reference =
            serde_json::from_value(object[REFERENCE].clone()).map_err(|_| {
                Error::field(
                    field,
                    format!(
                        "is a {REFERENCE} reference without system, resource and id \
                     (and an optional company_id)"
                    ),
                )
            })?;
        resource_kind(ctx, &reference.resource).map_err(|_| {
            Error::field(
                field,
                format!(
                    "names '{}', neither an entity nor a document type",
                    reference.resource
                ),
            )
        })?;
        let found = find(
            ctx,
            &reference.system,
            &reference.resource,
            &reference.id,
            reference.company_id,
        )
        .await
        .map_err(|error| match error {
            Error::Validation(_) => error.with_field(field),
            other => other,
        })?;
        let Some(id) = found else {
            return Err(Error::field(
                field,
                format!(
                    "names no {} with key {}/{}",
                    reference.resource, reference.system, reference.id
                ),
            ));
        };
        if let Some(slot) = input.pointer_mut(&pointer) {
            *slot = json!(id);
        }
    }
    Ok(())
}

// --------------------------------------------------------- create with key

/// A create's `$external_key`, taken out of its input.
pub(crate) struct CreateKey {
    system: String,
    resource: String,
    external_id: String,
    company: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateKeyInput {
    system: String,
    id: String,
}

/// Take `$external_key` out of a command's input, if it has one, and say
/// what it keys. Only a create takes one.
pub(crate) fn take_create_key(
    entry: &CommandEntry,
    input: &mut Value,
) -> Result<Option<CreateKey>> {
    let Some(raw) = input.as_object_mut().and_then(|map| map.remove(CREATE_KEY)) else {
        return Ok(None);
    };
    let meta = &entry.meta;
    let resource = match (meta.name.as_str(), &meta.creates) {
        (_, Some(doc_type)) => Some(doc_type.clone()),
        ("entity.create", _) => input["entity"].as_str().map(str::to_owned),
        ("document.create", _) => input["doc_type"].as_str().map(str::to_owned),
        _ => None,
    };
    let Some(resource) = resource else {
        return Err(Error::field(
            CREATE_KEY,
            format!(
                "is taken only by a command that creates a record (entity.create, \
                 document.create, or one that declares what it creates); {} does not",
                meta.name
            ),
        ));
    };
    let key: CreateKeyInput = serde_json::from_value(raw)
        .map_err(|_| Error::field(CREATE_KEY, "must be {\"system\": ..., \"id\": ...}"))?;
    check_external_id(&key.id).map_err(|e| e.with_field(CREATE_KEY))?;
    let company = [&input["company_id"], &input["data"]["company_id"]]
        .into_iter()
        .find_map(|value| value.as_str().and_then(|id| Uuid::parse_str(id).ok()));
    Ok(Some(CreateKey {
        system: key.system,
        resource,
        external_id: key.id,
        company,
    }))
}

/// Before a create with a key runs: wait for any other create with the
/// same key, and return the record it names if it exists. `Ok(None)`: the
/// create is to run.
pub(crate) async fn existing(ctx: &mut Ctx<'_>, key: &CreateKey) -> Result<Option<Value>> {
    may_bind_in(ctx, &key.system).await?;
    // Two creates with one key at once: the second waits here until the
    // first is done, then finds what it made.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "external_key\n{}\n{}\n{}\n{}",
            key.system,
            key.resource,
            key.external_id,
            key.company.map(|c| c.to_string()).unwrap_or_default()
        ))
        .execute(&mut *ctx.conn)
        .await?;
    let ids = keyed(
        ctx,
        &key.system,
        &key.resource,
        &key.external_id,
        key.company,
    )
    .await?;
    if ids.is_empty() {
        return Ok(None);
    }
    let readable = reachable(ctx, &key.resource, "read", &ids).await?;
    if let Some(id) = readable.first() {
        let output = match resource_kind(ctx, &key.resource)? {
            Resource::Document => {
                serde_json::to_value(crate::document::get(ctx, &key.resource, *id).await?)
                    .map_err(Error::internal)?
            }
            Resource::Entity => crate::entity::get(ctx, &key.resource, *id).await?,
        };
        return Ok(Some(output));
    }
    // A key of a record deleted other than through the kernel is stale:
    // forgotten, and the create runs.
    let mut live = false;
    for id in &ids {
        if exists(ctx, &key.resource, *id).await? {
            live = true;
        } else {
            forget(ctx, &key.resource, *id).await?;
        }
    }
    if live {
        // In the words of any duplicate, naming neither the key nor that
        // it is one: nothing to tell a key in use from any other conflict.
        return Err(Error::duplicate(GENERIC_DUPLICATE));
    }
    Ok(None)
}

/// What a key already in use is refused with, as any other duplicate is.
const GENERIC_DUPLICATE: &str = "a record with the same value already exists";

/// After a create with a key ran: bind the key to what it created.
pub(crate) async fn bind_created(ctx: &mut Ctx<'_>, key: &CreateKey, output: &Value) -> Result<()> {
    let id = output["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| Error::internal("a create with an external key returned no id"))?;
    if !ctx.touched.contains(&(key.resource.clone(), id)) {
        return Err(Error::internal(format!(
            "a create with an external key returned a {} it did not create",
            key.resource
        )));
    }
    bind(ctx, &key.system, &key.resource, &key.external_id, id).await?;
    Ok(())
}

// ---------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BindInput {
    /// The external system's code.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "external_system", "key": "code" }))]
    system: String,
    /// The entity or document type of the record, such as `item`.
    resource: String,
    /// The id the system knows the record by.
    external_id: String,
    /// The record.
    record_id: Uuid,
}

struct Bind;

#[async_trait]
impl Command for Bind {
    type Input = BindInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "external_key.bind",
            "Bind the id an external system knows a record by to an existing record, for \
             example when loading records that exist already. Takes the right to update the \
             record. A key is bound once and never changes; it is forgotten only when its \
             record is deleted. A service principal with a client policy binds keys only in \
             the systems its policy names.",
        )
        .label("Bind external key")
        .resource("external_key")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: BindInput) -> Result<Value> {
        resource_kind(ctx, &input.resource)?;
        let id = bind(
            ctx,
            &input.system,
            &input.resource,
            &input.external_id,
            input.record_id,
        )
        .await?;
        ctx.touch(&input.resource, input.record_id);
        Ok(json!({
            "id": id, "system": input.system, "resource": input.resource,
            "external_id": input.external_id, "record_id": input.record_id,
        }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct LookupInput {
    /// The external system's code.
    system: String,
    /// The entity or document type, such as `item`.
    resource: String,
    /// The ids the system knows the records by: at most 500.
    external_ids: Vec<String>,
    /// Only the records of this company, and those shared by all.
    company_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct Found {
    external_id: String,
    record_id: Uuid,
    /// The record's company; null for one shared by all companies.
    company_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct LookupOutput {
    /// The keys that name a record you may read. A key missing here names
    /// none.
    items: Vec<Found>,
}

struct Lookup;

#[async_trait]
impl Command for Lookup {
    type Input = LookupInput;
    type Output = LookupOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "external_key.lookup",
            "The records an external system's ids name, for the records you may read: to \
             learn which of a batch exist already. A key that names nothing you may read is \
             left out.",
        )
        .label("Look up external keys")
        .resource("external_key")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LookupInput) -> Result<LookupOutput> {
        if input.external_ids.len() > MAX_LOOKUP {
            return Err(Error::field(
                "external_ids",
                format!("can name at most {MAX_LOOKUP} ids"),
            ));
        }
        resource_kind(ctx, &input.resource)?;
        let rows: Vec<(String, Uuid, Option<Uuid>)> = sqlx::query_as(
            "SELECT external_id, record_id, company_id FROM external_key
             WHERE system = $1 AND resource = $2 AND external_id = ANY($3)
               AND ($4::uuid IS NULL OR company_id = $4 OR company_id IS NULL)
             ORDER BY external_id, company_id NULLS LAST",
        )
        .bind(&input.system)
        .bind(&input.resource)
        .bind(&input.external_ids)
        .bind(input.company_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let ids: Vec<Uuid> = rows.iter().map(|(_, id, _)| *id).collect();
        let readable = reachable(ctx, &input.resource, "read", &ids).await?;
        Ok(LookupOutput {
            items: rows
                .into_iter()
                .filter(|(_, id, _)| readable.contains(id))
                .map(|(external_id, record_id, company_id)| Found {
                    external_id,
                    record_id,
                    company_id,
                })
                .collect(),
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// The entity or document type of the record.
    resource: String,
    /// The record.
    record_id: Uuid,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
struct Key {
    id: Uuid,
    system: String,
    external_id: String,
    company_id: Option<Uuid>,
    created_by: Uuid,
    created_at: DateTime<Utc>,
}

#[derive(Serialize, JsonSchema)]
struct ListOutput {
    /// The record's keys, by system.
    items: Vec<Key>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = ListOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "external_key.list",
            "The ids external systems know one record by. Takes the right to read the record.",
        )
        .label("External keys")
        .resource("external_key")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<ListOutput> {
        if reachable(ctx, &input.resource, "read", &[input.record_id])
            .await?
            .is_empty()
        {
            return Err(Error::not_found(input.resource.as_str()));
        }
        let items = sqlx::query_as(
            "SELECT id, system, external_id, company_id, created_by, created_at
             FROM external_key WHERE resource = $1 AND record_id = $2
             ORDER BY system, external_id",
        )
        .bind(&input.resource)
        .bind(input.record_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(ListOutput { items })
    }
}
