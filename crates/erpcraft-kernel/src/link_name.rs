//! What a link shows: the display name of the record it names, worked out
//! through the registry, whichever module the record belongs to (#11).
//!
//! A link (a custom field of kind `link`, a field of a record type, any
//! reference by id) is kept as the id of the record it names. Shown, it
//! reads as that record's display name: an entity's display fields, a
//! document's number, a record type's display fields. When the module that
//! keeps the record is not installed, or is turned off for the company the
//! record (or the screen showing the link) belongs to, the link still holds
//! its id and reads "not available". A record the reader may not read reads
//! the same, so that the answer never tells whether it exists.
//!
//! No module names another to show its links: `link.names` takes the
//! resource a link targets and the ids, and the registry says which module
//! keeps it and how its records are shown.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};

/// What a link reads as when its record cannot be shown.
pub const NOT_AVAILABLE: &str = "not available";

/// The most ids one call names.
const MAX_IDS: usize = 200;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Names)]
}

/// What one link shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct LinkName {
    /// The id the link holds, always.
    pub id: Uuid,
    /// The record can be shown: its module is here and on, and the reader
    /// may read it.
    pub available: bool,
    /// Its display name, when available and it has one.
    pub name: Option<String>,
    /// What to show: the name; the id when the record has no display
    /// fields; "not available" otherwise.
    pub label: String,
}

impl LinkName {
    fn missing(id: Uuid) -> LinkName {
        LinkName {
            id,
            available: false,
            name: None,
            label: NOT_AVAILABLE.to_owned(),
        }
    }

    fn shown(id: Uuid, name: String) -> LinkName {
        let name = Some(name.trim().to_owned()).filter(|n| !n.is_empty());
        LinkName {
            id,
            available: true,
            label: name.clone().unwrap_or_else(|| id.to_string()),
            name,
        }
    }
}

/// The text of a record's display fields, those the reader reads, joined.
fn joined(record: &Value, fields: &[String]) -> String {
    fields
        .iter()
        .filter_map(|field| {
            let value = field
                .split('.')
                .try_fold(record, |value, key| value.get(key))?;
            match value {
                Value::Null => None,
                Value::String(text) => Some(text.clone()),
                other => Some(other.to_string()),
            }
        })
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether `module` is off for any of `companies`, asked once per company.
async fn off_for(
    ctx: &mut Ctx<'_>,
    module: &str,
    companies: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>> {
    let registry = ctx.kernel.registry();
    let mut off = BTreeSet::new();
    for company in companies {
        if crate::zone::is_off(registry, &mut *ctx.conn, module, *company).await? {
            off.insert(*company);
        }
    }
    Ok(off)
}

/// What each of `ids`, records of `resource` (an entity, a document type
/// or a record type), shows as to the caller, in the order given. `company`
/// is the company of the screen the links are on: a module turned off for
/// it shows none of its records.
pub async fn names(
    ctx: &mut Ctx<'_>,
    resource: &str,
    ids: &[Uuid],
    company: Option<Uuid>,
) -> Result<Vec<LinkName>> {
    let registry = ctx.kernel.registry();
    // What can be shown, by id, with the company each record is of.
    let mut found: BTreeMap<Uuid, (String, Option<Uuid>)> = BTreeMap::new();
    let wanted: Vec<Uuid> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let module: Option<String>;
    if let Ok(meta) = registry.entity(resource) {
        module = Some(meta.module.clone());
        let (display, company_field) = (meta.display.clone(), meta.company_field.clone());
        let readable = crate::entity::readable_ids(ctx, resource, &wanted).await?;
        for id in readable {
            let record = match crate::entity::get(ctx, resource, id).await {
                Ok(record) => record,
                Err(Error::NotFound(_) | Error::Forbidden(_)) => continue,
                Err(error) => return Err(error),
            };
            let of = company_field
                .as_deref()
                .and_then(|f| record.get(f))
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok());
            found.insert(id, (joined(&record, &display), of));
        }
    } else if let Ok(entry) = registry.doc_type(resource) {
        module = Some(entry.meta.module.clone());
        let label = entry.meta.label.clone();
        let rows: Vec<(Uuid, Uuid, Option<String>)> = sqlx::query_as(
            "SELECT id, company_id, number FROM document WHERE id = ANY($1) AND doc_type = $2",
        )
        .bind(&wanted)
        .bind(resource)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let of_type: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
        let readable = crate::document::readable(ctx, &of_type).await?;
        for (id, of, number) in rows {
            if readable.contains(&id) {
                let name = number.unwrap_or_else(|| format!("{label} (no number yet)"));
                found.insert(id, (name, Some(of)));
            }
        }
    } else if crate::record_type::is_type_name(resource)
        && crate::record_type::exists(&mut *ctx.conn, resource).await?
    {
        module = crate::record_type::namespace_of(resource).map(str::to_owned);
        for id in &wanted {
            match crate::record_type::get(ctx, resource, *id).await {
                Ok(record) => {
                    found.insert(*id, (record.display, record.company_id));
                }
                Err(Error::NotFound(_) | Error::Forbidden(_)) => {}
                Err(error) => return Err(error),
            }
        }
    } else {
        // The module that keeps these records is not installed: the links
        // hold their ids and show nothing more.
        module = None;
    }
    if let Some(module) = &module {
        let mut companies: BTreeSet<Uuid> = found.values().filter_map(|(_, c)| *c).collect();
        companies.extend(company);
        let off = off_for(ctx, module, &companies).await?;
        if company.is_some_and(|c| off.contains(&c)) {
            found.clear();
        }
        found.retain(|_, (_, of)| of.is_none_or(|c| !off.contains(&c)));
    }
    Ok(ids
        .iter()
        .map(|id| match found.get(id) {
            Some((name, _)) => LinkName::shown(*id, name.clone()),
            None => LinkName::missing(*id),
        })
        .collect())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NamesInput {
    /// What the links name: an entity, a document type or a record type,
    /// as a link field's `target` gives it.
    resource: String,
    /// The ids the links hold; at most 200.
    ids: Vec<Uuid>,
    /// The company whose screen shows the links: a module turned off for
    /// it shows none of its records.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct NamesOutput {
    /// One per id given, in the same order.
    items: Vec<LinkName>,
}

struct Names;

#[async_trait]
impl Command for Names {
    type Input = NamesInput;
    type Output = NamesOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "link.names",
            "What links show: for ids of records of an entity, a document type or a record \
             type, each record's display name. A link whose module is not installed or is \
             turned off for the company, or whose record you may not read, keeps its id and \
             reads 'not available'. Works for every module through the registry.",
        )
        .label("Link names")
        .resource("link")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: NamesInput) -> Result<NamesOutput> {
        if input.ids.len() > MAX_IDS {
            return Err(Error::field(
                "ids",
                format_args!("names at most {MAX_IDS} ids at once"),
            ));
        }
        let resource = input.resource.trim();
        if resource.is_empty() {
            return Err(Error::field("resource", "is required"));
        }
        Ok(NamesOutput {
            items: names(ctx, resource, &input.ids, input.company_id).await?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_name_is_its_display_fields_and_an_unknown_one_holds_its_id() {
        let record = json!({ "code": "A1", "name": "Anchor", "custom": { "site": "North" } });
        let fields = [
            "code".to_owned(),
            "name".to_owned(),
            "custom.site".to_owned(),
        ];
        assert_eq!(joined(&record, &fields), "A1 Anchor North");
        let id = Uuid::new_v4();
        let missing = LinkName::missing(id);
        assert!(!missing.available);
        assert_eq!(missing.label, NOT_AVAILABLE);
        assert_eq!(LinkName::shown(id, " ".into()).label, id.to_string());
    }
}
