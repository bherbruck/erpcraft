//! What a command changed, field by field, with the value before and
//! after: carried by the command's outbox event and its audit entry, so
//! that a wire can react to one field changing (`changes.due_date.before
//! != changes.due_date.after`) and a reader of the log sees what moved.
//!
//! A command notes a change with [`Ctx::note_change`]; the kernel's own
//! updates of entities, records and documents already do. The event
//! carries:
//!
//! - `changes`: `{ field: { before, after } }` for the first record noted
//!   (the command's subject), and `changes_of`: `{ resource, id }`;
//! - `more_changes`: `[{ resource, id, changes }]` for any other record.
//!
//! **Who sees a value.** A field that a field-level read rule of any role
//! can withhold (or a custom field with a read permission of its own) is
//! *restricted*: its change is kept out of the payload, which webhooks
//! send as is and which carries no reader. It is kept beside the event
//! (`outbox_event.restricted_changes`), and a wire sees it only when the
//! user it runs as may read that field ([`for_reader`]). Live updates
//! carry no values at all. The audit entry keeps every change, shown, like
//! the input, only to holders of `audit:read`. A command that handles
//! secrets, or whose output is not kept, publishes no changes.

use std::collections::BTreeMap;

use erpcraft_core::Result;
use erpcraft_db::PgConnection;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::Kernel;
use crate::authz::{Actor, PermissionRule};
use crate::command::Ctx;

/// Keys of a record that change on every write and say nothing.
const IGNORED: &[&str] = &[
    "_version",
    "version",
    "updated_at",
    "updated_by",
    "created_at",
    "created_by",
];

/// Where custom field values are kept in a record.
const CUSTOM: &str = "custom";

/// The changes of one record.
#[derive(Debug, Clone)]
pub(crate) struct RecordChange {
    resource: String,
    id: Uuid,
    /// Field path to (before, after). A custom field is `custom.<name>`.
    fields: BTreeMap<String, (Value, Value)>,
}

/// What a command changed, in the order the records were first noted.
#[derive(Debug, Clone, Default)]
pub(crate) struct Changes(Vec<RecordChange>);

impl Changes {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.iter().all(|r| r.fields.is_empty())
    }

    /// Note that `resource` `id` went from `before` to `after`. Noting the
    /// same record again keeps the first `before`; a field back to where
    /// it was is no change.
    pub(crate) fn note(&mut self, resource: &str, id: Uuid, before: &Value, after: &Value) {
        let diff = diff(before, after);
        if diff.is_empty() {
            return;
        }
        let record = match self
            .0
            .iter_mut()
            .position(|r| r.resource == resource && r.id == id)
        {
            Some(at) => &mut self.0[at],
            None => {
                self.0.push(RecordChange {
                    resource: resource.to_owned(),
                    id,
                    fields: BTreeMap::new(),
                });
                self.0.last_mut().expect("just pushed")
            }
        };
        for (field, (old, new)) in diff {
            match record.fields.remove(&field) {
                Some((first, _)) if first == new => {}
                Some((first, _)) => {
                    record.fields.insert(field, (first, new));
                }
                None => {
                    record.fields.insert(field, (old, new));
                }
            }
        }
    }
}

/// The fields that differ between two records, top-level keys and the
/// custom fields one level down. A key missing on one side reads as null.
pub(crate) fn diff(before: &Value, after: &Value) -> BTreeMap<String, (Value, Value)> {
    let mut out = BTreeMap::new();
    let empty = Map::new();
    let (b, a) = (
        before.as_object().unwrap_or(&empty),
        after.as_object().unwrap_or(&empty),
    );
    let keys: std::collections::BTreeSet<&String> = b.keys().chain(a.keys()).collect();
    for key in keys {
        if IGNORED.contains(&key.as_str()) {
            continue;
        }
        let (old, new) = (
            b.get(key).unwrap_or(&Value::Null),
            a.get(key).unwrap_or(&Value::Null),
        );
        if key == CUSTOM && (old.is_object() || new.is_object()) {
            for (name, (o, n)) in diff(old, new) {
                out.insert(format!("{CUSTOM}.{name}"), (o, n));
            }
            continue;
        }
        if old != new {
            out.insert(key.clone(), (old.clone(), new.clone()));
        }
    }
    out
}

fn pair(before: &Value, after: &Value) -> Value {
    json!({ "before": before, "after": after })
}

/// The read permission of a resource, whose field rules decide who reads a
/// field.
fn read_permission(resource: &str) -> String {
    format!("{resource}:read")
}

/// Whether a rule of `rules` can withhold `field` of `permission` from
/// whoever holds it, by the logic of [`Actor::may_withhold`].
fn withheld_by(rules: &[PermissionRule], permission: &str, field: &str) -> bool {
    let custom = field.strip_prefix("custom.");
    let named = |fields: &Vec<String>| {
        fields
            .iter()
            .any(|f| f == field || (custom.is_some() && f == CUSTOM))
    };
    field != "id"
        && rules.iter().any(|rule| {
            crate::authz::permission_matches(&rule.permission, permission)
                && match (rule.effect, &rule.fields) {
                    (crate::authz::Effect::Deny, Some(fields)) => named(fields),
                    (crate::authz::Effect::Allow, Some(fields)) => !named(fields),
                    _ => false,
                }
        })
}

/// What an event and an audit entry carry of `changes`.
pub(crate) struct Parts {
    /// Members of the payload: `changes`, `changes_of`, `more_changes`.
    pub public: Map<String, Value>,
    /// The restricted changes, for `outbox_event.restricted_changes`; null
    /// when there are none.
    pub restricted: Option<Value>,
    /// Every change, for the audit entry.
    pub all: Value,
}

/// Split `changes` into what every reader of the event may see and what
/// only some may: see the module documentation. `company` is the company
/// the event is about, as [`crate::events::company_of`] reads it from the
/// payload: a webhook of that company is sent the payload, so the changes
/// of another record join it in the open only when that record is of the
/// same company (or of none); else they are all kept beside the event.
pub(crate) async fn parts(
    kernel: &Kernel,
    conn: &mut PgConnection,
    changes: &Changes,
    company: Option<Uuid>,
) -> Result<Option<Parts>> {
    if changes.is_empty() {
        return Ok(None);
    }
    // Every field rule of every role, read once.
    let stored: Vec<Value> = sqlx::query_scalar("SELECT permissions FROM role")
        .fetch_all(&mut *conn)
        .await?;
    let rules: Vec<PermissionRule> = stored
        .iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|item| PermissionRule::from_json(item).ok())
        .filter(|rule| rule.fields.is_some())
        .collect();
    let defs = crate::custom_field::defs(kernel, conn).await?;
    let mut public = Map::new();
    let mut more = vec![];
    let mut restricted = vec![];
    let mut all = vec![];
    for (n, record) in changes
        .0
        .iter()
        .filter(|r| !r.fields.is_empty())
        .enumerate()
    {
        let permission = read_permission(&record.resource);
        // Another record than the command's subject, of another company
        // than the event's: none of its values are sent in the open.
        let foreign = n > 0
            && match crate::zone::record_company_in(kernel, &mut *conn, &record.resource, record.id)
                .await?
            {
                crate::zone::Found::Company(of) => Some(of) != company,
                crate::zone::Found::NoCompany => false,
                crate::zone::Found::Unknown => true,
            };
        let mut open = Map::new();
        let mut kept = Map::new();
        let mut every = Map::new();
        for (field, (before, after)) in &record.fields {
            // A custom field with a read permission of its own, or one not
            // shown (hidden, or unknown), is restricted.
            let own_permission = field.strip_prefix("custom.").is_some_and(|name| {
                !defs
                    .shown(&record.resource, None)
                    .iter()
                    .any(|d| d.name == name && d.read_permission.is_none())
            });
            let value = pair(before, after);
            every.insert(field.clone(), value.clone());
            if foreign || own_permission || withheld_by(&rules, &permission, field) {
                kept.insert(field.clone(), value);
            } else {
                open.insert(field.clone(), value);
            }
        }
        let of = json!({ "resource": record.resource, "id": record.id });
        all.push(json!({ "resource": record.resource, "id": record.id, "changes": every }));
        if !kept.is_empty() {
            restricted.push(json!({
                "resource": record.resource, "id": record.id, "changes": kept,
            }));
        }
        if n == 0 {
            public.insert("changes".into(), Value::Object(open));
            public.insert("changes_of".into(), of);
        } else if !open.is_empty() {
            more.push(json!({
                "resource": record.resource, "id": record.id, "changes": open,
            }));
        }
    }
    if !more.is_empty() {
        public.insert("more_changes".into(), Value::Array(more));
    }
    Ok(Some(Parts {
        public,
        restricted: (!restricted.is_empty()).then(|| Value::Array(restricted)),
        all: Value::Array(all),
    }))
}

/// Add to an event's `view` (its payload) the restricted changes that
/// `actor` may read: of a record they may read (see [`readable_records`]),
/// a field no rule withholds from them, and, for a custom field with a
/// read permission of its own, one they hold.
pub(crate) async fn for_reader(
    kernel: &Kernel,
    actor: &Actor,
    restricted: Option<&Value>,
    view: &mut Value,
) -> Result<()> {
    let Some(records) = restricted.and_then(Value::as_array) else {
        return Ok(());
    };
    let named: Vec<(String, Uuid)> = records
        .iter()
        .filter_map(|r| {
            Some((
                r["resource"].as_str()?.to_owned(),
                r["id"].as_str().and_then(|id| Uuid::parse_str(id).ok())?,
            ))
        })
        .collect();
    let (defs, readable_records) = {
        let mut conn = kernel.pool().acquire().await?;
        let defs = crate::custom_field::defs(kernel, &mut conn).await?;
        let readable = readable_records(kernel, &mut conn, actor, named).await?;
        (defs, readable)
    };
    for record in records {
        let (Some(resource), Some(id), Some(fields)) = (
            record["resource"].as_str(),
            record["id"].as_str(),
            record["changes"].as_object(),
        ) else {
            continue;
        };
        let Ok(record_id) = Uuid::parse_str(id) else {
            continue;
        };
        if !readable_records.contains(&(resource.to_owned(), record_id)) {
            continue;
        }
        let permission = read_permission(resource);
        let readable: Map<String, Value> = fields
            .iter()
            .filter(|(field, _)| match field.strip_prefix("custom.") {
                Some(name) => {
                    !actor.may_withhold_custom(&permission, name)
                        && defs.shown(resource, None).iter().any(|d| {
                            d.name == name
                                && d.read_permission
                                    .as_deref()
                                    .is_none_or(|p| actor.can_any(p))
                        })
                }
                None => !actor.may_withhold(&permission, field),
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if readable.is_empty() {
            continue;
        }
        let first = view["changes_of"]["resource"].as_str() == Some(resource)
            && view["changes_of"]["id"].as_str() == Some(id);
        let target = if first {
            &mut view["changes"]
        } else {
            let more = view
                .as_object_mut()
                .map(|v| v.entry("more_changes").or_insert_with(|| json!([])));
            let Some(Value::Array(more)) = more else {
                continue;
            };
            let at = match more.iter().position(|m| {
                m["resource"].as_str() == Some(resource) && m["id"].as_str() == Some(id)
            }) {
                Some(at) => at,
                None => {
                    more.push(json!({ "resource": resource, "id": id, "changes": {} }));
                    more.len() - 1
                }
            };
            &mut more[at]["changes"]
        };
        if let Value::Object(map) = target {
            map.extend(readable);
        }
    }
    Ok(())
}

/// Of `records`, those `actor` may read: they hold `<resource>:read`
/// somewhere, and may read the record itself, by its company and row rules
/// ([`crate::live::visible`]) for an entity, a document or a record type,
/// or by its company for a table a module owns. A record that cannot be
/// told whose it is (gone since) is read by no one.
async fn readable_records(
    kernel: &Kernel,
    conn: &mut PgConnection,
    actor: &Actor,
    records: Vec<(String, Uuid)>,
) -> Result<std::collections::BTreeSet<(String, Uuid)>> {
    let registry = kernel.registry();
    let records: Vec<(String, Uuid)> = records
        .into_iter()
        .filter(|(resource, _)| actor.can_any(&read_permission(resource)))
        .collect();
    let (checkable, owned): (Vec<_>, Vec<_>) = records.into_iter().partition(|(resource, _)| {
        registry.entity(resource).is_ok()
            || registry.doc_type(resource).is_ok()
            || crate::record_type::is_type_name(resource)
    });
    let mut out = std::collections::BTreeSet::new();
    if !checkable.is_empty() {
        let raw = crate::live::Raw {
            id: Uuid::nil(),
            created_at: chrono::Utc::now(),
            topic: String::new(),
            subjects: checkable,
        };
        for event in
            crate::live::visible(kernel, actor, &crate::live::Filter::default(), vec![raw]).await?
        {
            out.extend(
                event
                    .subjects
                    .into_iter()
                    .map(|s| (s.resource, s.record_id)),
            );
        }
    }
    for (resource, id) in owned {
        let permission = read_permission(&resource);
        let may = match crate::zone::record_company_in(kernel, &mut *conn, &resource, id).await? {
            crate::zone::Found::Company(company) => actor.can(&permission, company),
            crate::zone::Found::NoCompany => actor.can_global(&permission),
            crate::zone::Found::Unknown => false,
        };
        if may {
            out.insert((resource, id));
        }
    }
    Ok(out)
}

impl Ctx<'_> {
    /// Note that this command changed `resource` `id` from `before` to
    /// `after` (each the record as a JSON object, its custom fields under
    /// `custom`). The command's event then carries each changed field with
    /// its value before and after, under `changes`, and so does its audit
    /// entry; see [`crate::changes`]. Keys that change on every write
    /// (`version`, `updated_at`) are skipped. Noting the same record again
    /// keeps the first `before`. The kernel's updates of entities,
    /// records and documents already note theirs.
    pub fn note_change(&mut self, resource: &str, id: Uuid, before: &Value, after: &Value) {
        self.changes.note(resource, id, before, after);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_names_changed_fields_and_custom_ones_by_path() {
        let before = json!({ "a": 1, "b": "x", "_version": "1", "custom": { "c": 1, "d": 2 } });
        let after = json!({ "a": 2, "b": "x", "_version": "2", "custom": { "c": 1, "d": 3 } });
        let diff = diff(&before, &after);
        assert_eq!(diff.len(), 2);
        assert_eq!(diff["a"], (json!(1), json!(2)));
        assert_eq!(diff["custom.d"], (json!(2), json!(3)));
    }

    #[test]
    fn noting_again_keeps_the_first_before_and_drops_a_round_trip() {
        let id = Uuid::new_v4();
        let mut changes = Changes::default();
        changes.note(
            "thing",
            id,
            &json!({ "a": 1, "b": 1 }),
            &json!({ "a": 2, "b": 2 }),
        );
        changes.note(
            "thing",
            id,
            &json!({ "a": 2, "b": 2 }),
            &json!({ "a": 3, "b": 1 }),
        );
        let fields = &changes.0[0].fields;
        assert_eq!(fields["a"], (json!(1), json!(3)));
        assert!(!fields.contains_key("b"));
    }

    #[test]
    fn a_field_rule_of_any_role_restricts_a_field() {
        let rules: Vec<PermissionRule> = [
            json!({ "deny": "thing:read", "fields": ["price"] }),
            json!({ "allow": "other:read", "fields": ["name"] }),
        ]
        .iter()
        .map(|r| PermissionRule::from_json(r).unwrap())
        .collect();
        assert!(withheld_by(&rules, "thing:read", "price"));
        assert!(!withheld_by(&rules, "thing:read", "name"));
        assert!(withheld_by(&rules, "other:read", "price"));
        assert!(!withheld_by(&rules, "other:read", "name"));
    }
}
