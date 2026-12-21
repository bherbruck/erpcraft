//! Undoing an import: `import.undo_check` and `import.undo`.
//!
//! A run is undone unit by unit, last first, each through the command a
//! person would use, as the person undoing it and audited with the origin
//! `import:<id>`:
//!
//! - a record the run created is deleted (`entity.delete`, or the
//!   entity's own `<entity>.delete`);
//! - a document the run created is deleted while it is a draft that never
//!   posted (`document.delete`); once posted it is reversed by its type's
//!   `<doc_type>.reverse`, which posts the reversal in every ledger: a
//!   posting is never deleted. One that is locked without posting is
//!   cancelled (`<doc_type>.cancel`);
//! - a record the run changed gets back the values the change sent, as the
//!   record had them before (kept when the run changed it), through the
//!   mapping's `update_command`.
//!
//! Nothing is done while anything stands in the way, and
//! `import.undo_check` lists what does, unit by unit: a document or record
//! that refers to what the run made (found through the database's foreign
//! keys, so every module's references count), a posting of another
//! document on an entry the run posted (a payment settling an imported
//! invoice), a record changed since the run changed it, a unit that waits
//! for an approval, a document no command takes back, and whatever the
//! undoing command itself refuses when it is tried and rolled back (a
//! closed period, a missing right, stock already used).

use std::collections::{BTreeMap, HashMap, HashSet};

use async_trait::async_trait;
use erpcraft_core::{Error, Reason, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{JobRow, RowError, load, reload, runner, start, startable, stop_for};
use crate::command::{Command, CommandSpec, Ctx, Options, Origin, View};
use crate::queue;
use crate::{Actor, Kernel, PgConnection};

/// The most references listed for one record.
const MAX_REFS: i64 = 5;

/// One thing that stands in the way of undoing a unit.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UndoBlocker {
    /// `referenced` (a record or document refers to what the unit made),
    /// `settled` (another document's posting is on an entry the unit
    /// posted), `followed` (a later document follows from it), `changed`
    /// (changed since the run), `approval_pending`, `no_command` (nothing
    /// takes it back), or `refused` (the undoing command refuses it).
    pub kind: String,
    /// A sentence for a person.
    pub message: String,
    /// The document or record that stands in the way, where there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<Value>,
}

impl UndoBlocker {
    fn new(kind: &str, message: impl Into<String>) -> Self {
        UndoBlocker {
            kind: kind.into(),
            message: message.into(),
            by: None,
        }
    }
}

/// What undoing one unit does, or why it cannot.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct UndoRow {
    /// The unit, from 0, in the order of the file.
    pub unit: i32,
    /// The lines of the file it was made of.
    pub lines: Vec<i32>,
    /// The record the unit made or changed.
    pub record_id: Option<Uuid>,
    /// The entity or document type it is of.
    pub resource: Option<String>,
    /// `delete`, `reverse`, `cancel`, `restore`, or `none` when the unit
    /// is taken back already.
    pub action: String,
    /// The command that does it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// `undone` or `failed` once it was undone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo: Option<String>,
    /// What stands in the way: nothing when it can be undone.
    pub blockers: Vec<UndoBlocker>,
}

/// What undoing an import would do.
#[derive(Debug, Serialize, JsonSchema)]
pub struct UndoPlan {
    pub id: Uuid,
    /// How many units each action takes back.
    pub actions: BTreeMap<String, i64>,
    /// How many units something stands in the way of.
    pub blocked: i64,
    /// Nothing stands in the way: import.undo would go ahead.
    pub ready: bool,
    /// The units something stands in the way of, first units first; with
    /// `all`, every unit to undo.
    pub rows: Vec<UndoRow>,
}

/// What a run left of a unit.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(super) struct Done {
    unit: i32,
    lines: Vec<i32>,
    record_id: Option<Uuid>,
    made: bool,
    resource: Option<String>,
    before: Option<Value>,
    changed: Option<Value>,
    after_version: Option<String>,
    outcome: Option<String>,
    undo: Option<String>,
}

/// The units a run made or changed something with, last first.
async fn done_units(conn: &mut PgConnection, job: Uuid) -> Result<Vec<Done>> {
    Ok(sqlx::query_as(
        "SELECT unit, lines, record_id, made, resource, before, changed, after_version,
                outcome, undo
         FROM import_row
         WHERE job_id = $1
           AND ((record_id IS NOT NULL AND (made OR before IS NOT NULL))
                OR outcome = 'approval')
         ORDER BY unit DESC",
    )
    .bind(job)
    .fetch_all(&mut *conn)
    .await?)
}

/// What undoing a unit takes: the command and its input, or why nothing
/// does.
#[derive(Debug, Clone)]
enum Step {
    /// Run this command with this input.
    Run {
        action: &'static str,
        command: String,
        input: Value,
    },
    /// Taken back already.
    Nothing,
    Blocked(UndoBlocker),
}

/// The step that undoes a unit, as the record stands now.
async fn step_for(
    kernel: &Kernel,
    actor: &Actor,
    job: &JobRow,
    update_command: Option<&str>,
    done: &Done,
) -> Result<Step> {
    if done.outcome.as_deref() == Some("approval") {
        return Ok(Step::Blocked(UndoBlocker::new(
            "approval_pending",
            "the unit's command waits for an approval: decide it, or withdraw it, first",
        )));
    }
    let (Some(record), Some(resource)) = (done.record_id, done.resource.as_deref()) else {
        return Ok(Step::Blocked(UndoBlocker::new(
            "no_command",
            "the import does not know what kind of record the unit made",
        )));
    };
    let registry = kernel.registry();
    let current = match super::current(kernel, actor, job, &record.to_string(), resource).await {
        Ok(current) => current,
        // A record that is not there any more: a delete finds it gone,
        // and a restore has nothing to put back. One that is there, but
        // that the person cannot read, they cannot undo.
        Err(Error::NotFound(_)) => {
            let table = table_of(registry, resource)
                .map(|(table, _)| table)
                .or_else(|| {
                    crate::record_type::is_type_name(resource)
                        .then(|| crate::record_type::TABLE.to_owned())
                });
            let there = match table {
                Some(table) => {
                    let mut conn = kernel.pool().acquire().await?;
                    exists(&mut conn, &table, record).await?
                }
                None => !done.made,
            };
            if there {
                return Ok(Step::Blocked(UndoBlocker::new(
                    "refused",
                    format!(
                        "the {resource} is there, but you may not read it: the import is \
                         undone by someone who may read and take back what it made or changed"
                    ),
                )));
            }
            return Ok(Step::Nothing);
        }
        Err(error) => {
            return Ok(Step::Blocked(UndoBlocker::new(
                "refused",
                error.to_string(),
            )));
        }
    };

    if !done.made {
        // A record the run changed: its values from before, if nothing
        // changed it since. Without the version the change left it at,
        // the fields the change wrote are compared with what it wrote.
        let now = super::version_of(&current);
        let since = match (&done.after_version, &done.changed) {
            (Some(after), _) => now.as_deref() != Some(after.as_str()),
            (None, Some(sent)) => !still_as_sent(sent, &current),
            (None, None) => false,
        };
        if since {
            return Ok(Step::Blocked(UndoBlocker::new(
                "changed",
                "the record was changed after the import changed it: put it right by hand",
            )));
        }
        let Some(update) = update_command else {
            return Ok(Step::Blocked(UndoBlocker::new(
                "no_command",
                "the import's mapping names no update command to put the record back with",
            )));
        };
        let (Some(before), Some(sent)) = (&done.before, &done.changed) else {
            return Ok(Step::Nothing);
        };
        let restored = restore_input(sent, before);
        let input = super::update_input(kernel, update, &restored, &record.to_string(), &current)?;
        return Ok(Step::Run {
            action: "restore",
            command: update.to_owned(),
            input,
        });
    }

    if registry.doc_type(resource).is_ok() {
        let status = current["status"].as_str().unwrap_or_default().to_owned();
        let locked = current["locked"].as_bool().unwrap_or(false);
        let postings = current["postings"].as_array().cloned().unwrap_or_default();
        let reversed: HashSet<&str> = postings
            .iter()
            .filter_map(|p| p["reverses_id"].as_str())
            .collect();
        let standing = postings.iter().any(|p| {
            p["reverses_id"].is_null() && !p["id"].as_str().is_some_and(|id| reversed.contains(id))
        });
        let allowed = |name: &str| {
            registry.command(name).ok().filter(|entry| {
                entry.meta.from_states.is_empty() || entry.meta.from_states.contains(&status)
            })
        };
        let input = json!({ "id": record });
        if !locked && postings.is_empty() {
            return Ok(Step::Run {
                action: "delete",
                command: "document.delete".into(),
                input: json!({ "doc_type": resource, "id": record }),
            });
        }
        let reverse = format!("{resource}.reverse");
        let cancel = format!("{resource}.cancel");
        if standing && allowed(&reverse).is_some() {
            return Ok(Step::Run {
                action: "reverse",
                command: reverse,
                input,
            });
        }
        if !standing && matches!(status.as_str(), "cancelled" | "reversed") {
            return Ok(Step::Nothing);
        }
        if allowed(&cancel).is_some() {
            return Ok(Step::Run {
                action: "cancel",
                command: cancel,
                input,
            });
        }
        return Ok(Step::Blocked(UndoBlocker::new(
            "no_command",
            format!(
                "the {resource} is {status}, and no command takes back a {resource} in that state"
            ),
        )));
    }

    match registry.entity(resource) {
        Ok(meta) if !meta.read_only => Ok(Step::Run {
            action: "delete",
            command: "entity.delete".into(),
            input: json!({ "entity": resource, "id": record }),
        }),
        _ if registry.has_command(&format!("{resource}.delete")) => Ok(Step::Run {
            action: "delete",
            command: format!("{resource}.delete"),
            input: json!({ "id": record }),
        }),
        _ => Ok(Step::Blocked(UndoBlocker::new(
            "no_command",
            format!("no command deletes a {resource}"),
        ))),
    }
}

/// The input that puts back what a change sent: the same fields, with the
/// values the record had before. A field under `data` or `body` is read
/// from the record's own fields or its body, a custom field from its
/// custom fields.
fn restore_input(sent: &Value, before: &Value) -> Value {
    let structural = ["id", "version", "entity", "doc_type", "company_id"];
    let field = |name: &str| -> Value {
        [&before[name], &before["body"][name]]
            .into_iter()
            .find(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut out = Map::new();
    let Some(sent) = sent.as_object() else {
        return Value::Object(out);
    };
    for (key, value) in sent {
        if structural.contains(&key.as_str()) {
            out.insert(key.clone(), value.clone());
            continue;
        }
        match (key.as_str(), value) {
            ("data" | "body", Value::Object(inner)) => {
                let mut restored = Map::new();
                for (name, value) in inner {
                    if name == crate::custom_field::KEY
                        && let Value::Object(custom) = value
                    {
                        let mut put = Map::new();
                        for name in custom.keys() {
                            put.insert(
                                name.clone(),
                                before[crate::custom_field::KEY][name].clone(),
                            );
                        }
                        restored.insert(name.clone(), Value::Object(put));
                    } else {
                        restored.insert(name.clone(), field(name));
                    }
                }
                out.insert(key.clone(), Value::Object(restored));
            }
            (crate::custom_field::KEY, Value::Object(custom)) => {
                let mut put = Map::new();
                for name in custom.keys() {
                    put.insert(name.clone(), before[crate::custom_field::KEY][name].clone());
                }
                out.insert(key.clone(), Value::Object(put));
            }
            _ => {
                out.insert(key.clone(), field(key));
            }
        }
    }
    Value::Object(out)
}

/// Whether a record is there, read without the reader's rights.
async fn exists(conn: &mut PgConnection, table: &str, id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM \"{}\" WHERE id = $1)",
        table.replace('"', "\"\"")
    ))
    .bind(id)
    .fetch_one(&mut *conn)
    .await?)
}

/// Whether every field a change sent still has the value it sent, as the
/// record reads now (a field under `data` or `body` from the record's own
/// fields or its body, a custom field from its custom fields). A field the
/// record does not show cannot be compared, and counts as changed.
fn still_as_sent(sent: &Value, current: &Value) -> bool {
    let structural = ["id", "version", "entity", "doc_type", "company_id"];
    let field = |name: &str| -> Option<&Value> {
        current
            .get(name)
            .or_else(|| current.get("body").and_then(|b| b.get(name)))
    };
    let custom = |name: &str| {
        current
            .get(crate::custom_field::KEY)
            .and_then(|c| c.get(name))
    };
    let Some(sent) = sent.as_object() else {
        return true;
    };
    let mut pairs: Vec<(&Value, Option<&Value>)> = vec![];
    for (key, value) in sent {
        if structural.contains(&key.as_str()) {
            continue;
        }
        match (key.as_str(), value) {
            ("data" | "body", Value::Object(inner)) => {
                for (name, value) in inner {
                    if name == crate::custom_field::KEY
                        && let Value::Object(fields) = value
                    {
                        pairs.extend(fields.iter().map(|(n, v)| (v, custom(n))));
                    } else {
                        pairs.push((value, field(name)));
                    }
                }
            }
            (crate::custom_field::KEY, Value::Object(fields)) => {
                pairs.extend(fields.iter().map(|(n, v)| (v, custom(n))));
            }
            _ => pairs.push((value, field(key))),
        }
    }
    pairs
        .into_iter()
        .all(|(sent, now)| now.is_some_and(|now| same_value(sent, now)))
}

/// Two values the same, as a field keeps them: `"10.50"` and `10.5` are.
fn same_value(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let text = |v: &Value| match v {
        Value::String(s) => Some(s.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    };
    match (text(a), text(b)) {
        (Some(x), Some(y)) => {
            x == y
                || matches!(
                    (x.parse::<erpcraft_core::Decimal>(), y.parse::<erpcraft_core::Decimal>()),
                    (Ok(p), Ok(q)) if p == q
                )
        }
        _ => false,
    }
}

// ------------------------------------------------------------ references

/// A foreign key: the table and columns that refer, the columns of the
/// table referred to, and what deleting the row referred to does to them
/// (`a` and `r` refuse). A key may have several columns, such as
/// `(company_id, item_id)` referring to `(company_id, id)`.
#[derive(Debug, Clone, sqlx::FromRow)]
struct ForeignKey {
    child: String,
    /// The referring columns, joined for a message: `company_id, item_id`.
    column: String,
    columns: Vec<String>,
    parent_columns: Vec<String>,
    on_delete: String,
}

impl ForeignKey {
    /// A condition over the referring table, as `c`, that holds for the
    /// rows referring to a row of `parent` whose id is one of `$1`.
    fn matching(&self, parent: &str) -> String {
        if let ([column], [key]) = (self.columns.as_slice(), self.parent_columns.as_slice())
            && key == "id"
        {
            return format!("c.{column} = ANY($1)");
        }
        let list = |alias: &str, columns: &[String]| {
            columns
                .iter()
                .map(|c| format!("{alias}.{c}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "({}) IN (SELECT {} FROM {parent} p WHERE p.id = ANY($1))",
            list("c", &self.columns),
            list("p", &self.parent_columns)
        )
    }
}

/// The database's foreign keys and columns, read once.
#[derive(Default)]
struct Catalog {
    refs: HashMap<String, Vec<ForeignKey>>,
    columns: HashMap<String, HashSet<String>>,
    /// Tables whose rows a posting writes: those with a key to `posting`.
    entry_tables: Option<Vec<String>>,
}

impl Catalog {
    /// The foreign keys that refer to `table`.
    async fn refs(&mut self, conn: &mut PgConnection, table: &str) -> Result<Vec<ForeignKey>> {
        if let Some(found) = self.refs.get(table) {
            return Ok(found.clone());
        }
        let found: Vec<ForeignKey> = sqlx::query_as(
            "SELECT child, array_to_string(columns, ', ') AS column, columns, parent_columns,
                    on_delete
             FROM (
                SELECT cl.relname::text AS child,
                       ARRAY(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY k(n, i)
                             JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n
                             ORDER BY k.i) AS columns,
                       ARRAY(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY k(n, i)
                             JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n
                             ORDER BY k.i) AS parent_columns,
                       c.confdeltype::text AS on_delete
                FROM pg_constraint c
                JOIN pg_class cl ON cl.oid = c.conrelid
                JOIN pg_namespace n ON n.oid = cl.relnamespace
                WHERE c.contype = 'f'
                  AND n.nspname = current_schema()
                  AND c.confrelid = to_regclass($1)
             ) f
             ORDER BY 1, 2",
        )
        .bind(table)
        .fetch_all(&mut *conn)
        .await?;
        self.refs.insert(table.to_owned(), found.clone());
        Ok(found)
    }

    async fn has(&mut self, conn: &mut PgConnection, table: &str, column: &str) -> Result<bool> {
        if !self.columns.contains_key(table) {
            let columns: Vec<String> = sqlx::query_scalar(
                "SELECT column_name::text FROM information_schema.columns
                 WHERE table_schema = current_schema() AND table_name = $1",
            )
            .bind(table)
            .fetch_all(&mut *conn)
            .await?;
            self.columns
                .insert(table.to_owned(), columns.into_iter().collect());
        }
        Ok(self.columns[table].contains(column))
    }

    async fn entry_tables(&mut self, conn: &mut PgConnection) -> Result<Vec<String>> {
        if let Some(tables) = &self.entry_tables {
            return Ok(tables.clone());
        }
        let mut tables = vec![];
        for fk in self.refs(conn, "posting").await? {
            if fk.columns == ["posting_id"]
                && fk.child != "posting"
                && self.has(conn, &fk.child, "id").await?
            {
                tables.push(fk.child);
            }
        }
        tables.dedup();
        self.entry_tables = Some(tables.clone());
        Ok(tables)
    }
}

/// A document, as a blocker names it.
#[derive(sqlx::FromRow)]
struct DocRef {
    id: Uuid,
    doc_type: String,
    number: Option<String>,
    status: String,
}

impl DocRef {
    fn describe(&self) -> String {
        match &self.number {
            Some(number) => format!("{} {number} ({})", self.doc_type, self.status),
            None => format!("a {} ({})", self.doc_type, self.status),
        }
    }

    fn value(&self) -> Value {
        json!({ "doc_type": self.doc_type, "id": self.id, "number": self.number,
                "status": self.status })
    }
}

/// How the rows of `child` that `matching` (a condition over `c`, with the
/// keys as `$1`) picks are named: the
/// documents they belong to, or the records they are. Rows of documents,
/// records or postings in `own` (what the import made, with their
/// postings) are left out.
#[allow(clippy::too_many_arguments)]
async fn referrers(
    conn: &mut PgConnection,
    catalog: &mut Catalog,
    registry: &crate::Registry,
    child: &str,
    matching: &str,
    keys: &[Uuid],
    own: &[Uuid],
    own_postings: &[Uuid],
) -> Result<Vec<(String, Value)>> {
    let mut out = vec![];
    if catalog.has(conn, child, "document_id").await? || child == "document" {
        let document = if child == "document" {
            "c.id"
        } else {
            "c.document_id"
        };
        let rows: Vec<DocRef> = sqlx::query_as(&format!(
            "SELECT DISTINCT d.id, d.doc_type, d.number, d.status
             FROM {child} c JOIN document d ON d.id = {document}
             WHERE {matching} AND d.id <> ALL($2)
             LIMIT {MAX_REFS}"
        ))
        .bind(keys)
        .bind(own)
        .fetch_all(&mut *conn)
        .await?;
        out.extend(rows.into_iter().map(|d| (d.describe(), d.value())));
    } else if catalog.has(conn, child, "posting_id").await? {
        let rows: Vec<DocRef> = sqlx::query_as(&format!(
            "SELECT DISTINCT d.id, d.doc_type, d.number, d.status
             FROM {child} c JOIN posting p ON p.id = c.posting_id
             JOIN document d ON d.id = p.document_id
             WHERE {matching} AND p.id <> ALL($2) AND d.id <> ALL($3)
             LIMIT {MAX_REFS}"
        ))
        .bind(keys)
        .bind(own_postings)
        .bind(own)
        .fetch_all(&mut *conn)
        .await?;
        out.extend(rows.into_iter().map(|d| (d.describe(), d.value())));
    } else if catalog.has(conn, child, "id").await? {
        let ids: Vec<Uuid> = sqlx::query_scalar(&format!(
            "SELECT c.id FROM {child} c WHERE {matching} AND c.id <> ALL($2)
             LIMIT {MAX_REFS}"
        ))
        .bind(keys)
        .bind(own)
        .fetch_all(&mut *conn)
        .await?;
        let entity = registry
            .entities()
            .find(|e| e.table == child)
            .map(|e| e.name.clone());
        let what = entity.clone().unwrap_or_else(|| child.to_owned());
        out.extend(ids.into_iter().map(|id| {
            (
                format!("a {what} record"),
                json!({ "resource": what, "id": id }),
            )
        }));
    } else {
        let count: i64 =
            sqlx::query_scalar(&format!("SELECT count(*) FROM {child} c WHERE {matching}"))
                .bind(keys)
                .fetch_one(&mut *conn)
                .await?;
        if count > 0 {
            out.push((
                format!("{count} rows of {child}"),
                json!({ "table": child, "rows": count }),
            ));
        }
    }
    Ok(out)
}

/// What refers to a record the import made, other than what the import
/// made itself: references that keep it from being deleted, later
/// documents that follow from it, and postings of other documents on the
/// entries it posted.
#[allow(clippy::too_many_arguments)]
async fn references(
    conn: &mut PgConnection,
    catalog: &mut Catalog,
    registry: &crate::Registry,
    table: &str,
    record: Uuid,
    document: bool,
    own: &[Uuid],
) -> Result<Vec<UndoBlocker>> {
    let mut blockers = vec![];
    let own_postings: Vec<Uuid> = if document {
        sqlx::query_scalar("SELECT id FROM posting WHERE document_id = ANY($1)")
            .bind(own)
            .fetch_all(&mut *conn)
            .await?
    } else {
        vec![]
    };
    // What refers to the record and keeps it from being deleted.
    for fk in catalog.refs(conn, table).await? {
        if !matches!(fk.on_delete.as_str(), "a" | "r") || (document && fk.child == "posting") {
            continue;
        }
        let found = referrers(
            conn,
            catalog,
            registry,
            &fk.child,
            &fk.matching(table),
            &[record],
            own,
            &own_postings,
        )
        .await?;
        for (what, by) in found {
            let mut blocker =
                UndoBlocker::new("referenced", format!("{what} refers to it ({})", fk.column));
            blocker.by = Some(by);
            blockers.push(blocker);
        }
    }
    if !document {
        return Ok(blockers);
    }
    // Later documents that follow from it.
    let followed: Vec<DocRef> = sqlx::query_as(&format!(
        "SELECT d.id, d.doc_type, d.number, d.status
         FROM document_link l JOIN document d ON d.id = l.to_id
         WHERE l.from_id = $1 AND d.id <> ALL($2) LIMIT {MAX_REFS}"
    ))
    .bind(record)
    .bind(own)
    .fetch_all(&mut *conn)
    .await?;
    for d in followed {
        let mut blocker = UndoBlocker::new("followed", format!("{} follows from it", d.describe()));
        blocker.by = Some(d.value());
        blockers.push(blocker);
    }
    // Entries its postings wrote that another document's posting is on:
    // a payment settling an imported invoice.
    let postings: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM posting WHERE document_id = $1")
        .bind(record)
        .fetch_all(&mut *conn)
        .await?;
    if postings.is_empty() {
        return Ok(blockers);
    }
    for entries in catalog.entry_tables(conn).await? {
        let ids: Vec<Uuid> = sqlx::query_scalar(&format!(
            "SELECT id FROM {entries} WHERE posting_id = ANY($1)"
        ))
        .bind(&postings)
        .fetch_all(&mut *conn)
        .await?;
        if ids.is_empty() {
            continue;
        }
        for fk in catalog.refs(conn, &entries).await? {
            if fk.child == entries {
                continue;
            }
            let found = referrers(
                conn,
                catalog,
                registry,
                &fk.child,
                &fk.matching(&entries),
                &ids,
                own,
                &own_postings,
            )
            .await?;
            for (what, by) in found {
                let mut blocker = UndoBlocker::new(
                    "settled",
                    format!("{what} has posted on what it posted ({entries})"),
                );
                blocker.by = Some(by);
                blockers.push(blocker);
            }
        }
    }
    Ok(blockers)
}

/// The table a resource's records are in.
fn table_of(registry: &crate::Registry, resource: &str) -> Option<(String, bool)> {
    if registry.doc_type(resource).is_ok() {
        return Some(("document".into(), true));
    }
    registry
        .entity(resource)
        .ok()
        .map(|meta| (meta.table.clone(), false))
}

/// What undoing an import would do, unit by unit, and what stands in the
/// way, with every undoing command tried and rolled back.
pub(super) async fn plan(ctx: &mut Ctx<'_>, job: &JobRow) -> Result<Vec<UndoRow>> {
    let (kernel, actor) = (ctx.kernel, ctx.actor);
    let registry = kernel.registry();
    let update = super::mapping_of(job)?.update_command;
    let units = done_units(ctx.conn, job.id).await?;
    let own: Vec<Uuid> = units
        .iter()
        .filter(|u| u.made)
        .filter_map(|u| u.record_id)
        .collect();
    let mut catalog = Catalog::default();
    let mut rows = vec![];
    for done in units {
        if done.undo.as_deref() == Some("undone") {
            rows.push(UndoRow {
                unit: done.unit,
                lines: done.lines.clone(),
                record_id: done.record_id,
                resource: done.resource.clone(),
                action: "none".into(),
                command: None,
                undo: done.undo.clone(),
                blockers: vec![],
            });
            continue;
        }
        let step = step_for(kernel, actor, job, update.as_deref(), &done).await?;
        let mut blockers = vec![];
        let (action, command) = match &step {
            Step::Run {
                action, command, ..
            } => (action.to_string(), Some(command.clone())),
            Step::Nothing => ("none".to_owned(), None),
            Step::Blocked(blocker) => {
                blockers.push(blocker.clone());
                ("none".to_owned(), None)
            }
        };
        if done.made
            && let (Some(record), Some((table, document))) = (
                done.record_id,
                done.resource.as_deref().and_then(|r| table_of(registry, r)),
            )
            && matches!(step, Step::Run { .. })
        {
            blockers.extend(
                references(
                    ctx.conn,
                    &mut catalog,
                    registry,
                    &table,
                    record,
                    document,
                    &own,
                )
                .await?,
            );
        }
        // What the command itself refuses, tried and rolled back; a
        // reference to the record from another the import made goes once
        // the import's later units are undone, so that refusal is not one.
        if blockers.is_empty()
            && let Step::Run { command, input, .. } = &step
        {
            let tried = crate::command::execute_with(
                kernel,
                actor,
                command,
                input.clone(),
                Options {
                    preview: true,
                    view: View::Header,
                    origin: Origin::Import { id: job.id },
                    idempotency_key: None,
                },
            )
            .await;
            match tried {
                Ok(_) => {}
                Err(Error::Conflict(message)) if message.detail.reason == Some(Reason::InUse) => {}
                Err(error) => {
                    blockers.push(UndoBlocker::new("refused", format!("{command}: {error}")))
                }
            }
        }
        rows.push(UndoRow {
            unit: done.unit,
            lines: done.lines,
            record_id: done.record_id,
            resource: done.resource,
            action,
            command,
            undo: done.undo,
            blockers,
        });
    }
    rows.reverse();
    Ok(rows)
}

fn summary(id: Uuid, rows: Vec<UndoRow>, all: bool) -> UndoPlan {
    let mut actions = BTreeMap::new();
    for row in &rows {
        if row.blockers.is_empty() {
            *actions.entry(row.action.clone()).or_insert(0) += 1;
        }
    }
    let blocked = rows.iter().filter(|r| !r.blockers.is_empty()).count() as i64;
    UndoPlan {
        id,
        actions,
        blocked,
        ready: blocked == 0,
        rows: rows
            .into_iter()
            .filter(|r| all || !r.blockers.is_empty())
            .collect(),
    }
}

fn may_undo(job: &JobRow) -> Result<()> {
    match job.state.as_str() {
        "checking" | "running" | "undoing" => Err(Error::state(format!(
            "the import is {}; stop it (import.stop) before you undo it",
            job.state
        ))),
        _ if job.run_no == 0 => Err(Error::state(
            "the import has not run: there is nothing to undo",
        )),
        _ => Ok(()),
    }
}

// -------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UndoCheckInput {
    /// The import.
    id: Uuid,
    /// List every unit to undo, not only those something stands in the
    /// way of.
    #[serde(default)]
    all: bool,
}

pub(super) struct UndoCheck;

#[async_trait]
impl Command for UndoCheck {
    type Input = UndoCheckInput;
    type Output = UndoPlan;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "import.undo_check",
            "What undoing an import would do, unit by unit (delete what it created, reverse \
             or cancel what it posted, put back what it changed), and exactly what stands in \
             the way of each: documents and records that refer to what it made, later \
             documents that follow from it, payments on what it posted, records changed \
             since, approvals still pending, and whatever the undoing command refuses when \
             tried. Nothing is changed.",
        )
        .label("Check undo")
        .resource("import")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UndoCheckInput) -> Result<UndoPlan> {
        let job = load(ctx, input.id, false).await?;
        may_undo(&job)?;
        let rows = plan(ctx, &job).await?;
        Ok(summary(job.id, rows, input.all))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct UndoInput {
    /// The import.
    id: Uuid,
    /// The import's `mapping_digest`, as `import.get` shows it: needed when
    /// someone else last ran it, since the undo runs with your rights.
    mapping_digest: Option<String>,
}

pub(super) struct Undo;

#[async_trait]
impl Command for Undo {
    type Input = UndoInput;
    type Output = super::ImportView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "import.undo",
            "Undo an import's run where nothing has been built on it: what it created is \
             deleted, or reversed or cancelled through its own commands once posted (a \
             posting is reversed, never deleted), and what it changed gets back the values \
             it had. Refused, with what stands in the way unit by unit, while anything \
             does: import.undo_check lists it all. Runs in the background, last units \
             first, with your rights; import.get shows how far it got. Once undone, the \
             import runs no more: create a new one to load the file again. An import someone \
             else last ran takes its mapping_digest from import.get.",
        )
        .permission(super::RUN)
        .label("Undo")
        .resource("import")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UndoInput) -> Result<super::ImportView> {
        let job = startable(ctx, input.id, input.mapping_digest.as_deref()).await?;
        may_undo(&job)?;
        if job.state == "undone" {
            ctx.no_change();
            return reload(ctx, job.id).await;
        }
        let rows = plan(ctx, &job).await?;
        let blocked: Vec<&UndoRow> = rows.iter().filter(|r| !r.blockers.is_empty()).collect();
        if !blocked.is_empty() {
            let shown: Vec<String> = blocked
                .iter()
                .take(10)
                .map(|row| {
                    let lines = row
                        .lines
                        .iter()
                        .map(i32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    let why = row
                        .blockers
                        .iter()
                        .map(|b| b.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ");
                    format!("line {lines}: {why}")
                })
                .collect();
            return Err(Error::state(format!(
                "{} units of the import stand in the way of undoing it: {}{}",
                blocked.len(),
                shown.join(" | "),
                if blocked.len() > 10 {
                    "; import.undo_check lists them all"
                } else {
                    ""
                }
            )));
        }
        sqlx::query(
            "UPDATE import_row SET undo = NULL, undo_errors = NULL
             WHERE job_id = $1 AND undo = 'failed'",
        )
        .bind(job.id)
        .execute(&mut *ctx.conn)
        .await?;
        start(
            ctx,
            job.id,
            "state = 'undoing', phase = 'undo', next_unit = 0",
        )
        .await?;
        reload(ctx, job.id).await
    }
}

// ------------------------------------------------------------------ work

/// Undo an import's units, last first, from where the work stopped.
pub(super) async fn process(
    kernel: &Kernel,
    job: &JobRow,
    token: Uuid,
    budget: Option<usize>,
) -> Result<usize> {
    let mut actor = match runner(kernel, job).await? {
        Ok(actor) => actor,
        Err(reason) => {
            stop_for(kernel, job, token, &reason).await?;
            return Ok(0);
        }
    };
    let update = super::mapping_of(job)?.update_command;
    let units = {
        let mut conn = kernel.pool().acquire().await?;
        done_units(&mut conn, job.id).await?
    };
    let mut done = 0;
    for (position, unit) in units.iter().enumerate().skip(job.next_unit as usize) {
        if budget.is_some_and(|budget| done >= budget) {
            sqlx::query(
                "UPDATE import_job SET lease_token = NULL, lease_until = NULL
                 WHERE id = $1 AND lease_token = $2",
            )
            .bind(job.id)
            .bind(token)
            .execute(kernel.pool())
            .await?;
            return Ok(done);
        }
        if unit.undo.as_deref() != Some("undone") {
            if done > 0 {
                actor = match runner(kernel, job).await? {
                    Ok(actor) => actor,
                    Err(reason) => {
                        stop_for(kernel, job, token, &reason).await?;
                        return Ok(done);
                    }
                };
            }
            let result = undo_unit(kernel, &actor, job, update.as_deref(), unit).await;
            record(kernel, &actor, job, unit, result).await?;
            done += 1;
        }
        let held = sqlx::query(
            "UPDATE import_job SET next_unit = $3,
                 lease_until = now() + make_interval(secs => $4)
             WHERE id = $1 AND lease_token = $2 AND state = 'undoing'",
        )
        .bind(job.id)
        .bind(token)
        .bind(position as i32 + 1)
        .bind(super::LEASE_SECONDS)
        .execute(kernel.pool())
        .await?
        .rows_affected();
        if held == 0 {
            sqlx::query(
                "UPDATE import_job SET lease_token = NULL, lease_until = NULL
                 WHERE id = $1 AND lease_token = $2",
            )
            .bind(job.id)
            .bind(token)
            .execute(kernel.pool())
            .await?;
            return Ok(done);
        }
    }
    // A unit the run kept after the units were read (it was running when
    // the import was stopped) is undone too, before the end: the job is
    // locked while it is looked for, and the run keeps a unit only with
    // it locked.
    for _ in 0..3 {
        let mut tx = kernel.pool().begin().await?;
        let held: Option<Uuid> = sqlx::query_scalar(
            "SELECT lease_token FROM import_job WHERE id = $1 AND state = 'undoing' FOR UPDATE",
        )
        .bind(job.id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();
        if held != Some(token) {
            return Ok(done);
        }
        let late: Vec<Done> = done_units(&mut tx, job.id)
            .await?
            .into_iter()
            .filter(|u| u.undo.is_none())
            .collect();
        if late.is_empty() {
            // Every unit taken back is the end of the import; one that
            // could not be leaves it done, part undone, for import.undo
            // to try again.
            let left: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM import_row WHERE job_id = $1 AND undo = 'failed'",
            )
            .bind(job.id)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE import_job SET state = $3, error = $4, finished_at = now(),
                     next_unit = unit_count, lease_token = NULL, lease_until = NULL
                 WHERE id = $1 AND lease_token = $2 AND state = 'undoing'",
            )
            .bind(job.id)
            .bind(token)
            .bind(if left == 0 { "undone" } else { "done" })
            .bind((left > 0).then(|| {
                format!(
                    "{left} units could not be undone; see their errors, and run import.undo again"
                )
            }))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(done);
        }
        tx.rollback().await?;
        for unit in &late {
            actor = match runner(kernel, job).await? {
                Ok(actor) => actor,
                Err(reason) => {
                    stop_for(kernel, job, token, &reason).await?;
                    return Ok(done);
                }
            };
            let result = undo_unit(kernel, &actor, job, update.as_deref(), unit).await;
            record(kernel, &actor, job, unit, result).await?;
            done += 1;
        }
    }
    // Units keep coming: let go, for import.undo's next round.
    sqlx::query(
        "UPDATE import_job SET lease_token = NULL, lease_until = NULL
         WHERE id = $1 AND lease_token = $2",
    )
    .bind(job.id)
    .bind(token)
    .execute(kernel.pool())
    .await?;
    Ok(done)
}

/// What undoing a unit did: the action, or the errors.
type Undone = std::result::Result<&'static str, Vec<RowError>>;

async fn undo_unit(
    kernel: &Kernel,
    actor: &Actor,
    job: &JobRow,
    update: Option<&str>,
    unit: &Done,
) -> Undone {
    let error_of = |error: &Error| {
        let json = error.to_json();
        vec![RowError {
            line: unit.lines.first().map(|l| *l as u32),
            column: None,
            field: json["field"].as_str().map(str::to_owned),
            code: json["code"].as_str().unwrap_or("conflict").to_owned(),
            message: json["message"].as_str().unwrap_or_default().to_owned(),
        }]
    };
    let step = match step_for(kernel, actor, job, update, unit).await {
        Ok(step) => step,
        Err(error) => return Err(error_of(&error)),
    };
    match step {
        Step::Nothing => Ok("none"),
        Step::Blocked(blocker) => Err(vec![RowError {
            line: unit.lines.first().map(|l| *l as u32),
            column: None,
            field: None,
            code: blocker.kind,
            message: blocker.message,
        }]),
        Step::Run {
            action,
            command,
            input,
        } => {
            let outcome = crate::command::execute_with(
                kernel,
                actor,
                &command,
                input,
                Options {
                    idempotency_key: Some(format!(
                        "import:{}:undo:{}:{}",
                        job.id, job.run_no, unit.unit
                    )),
                    preview: false,
                    view: View::Header,
                    origin: Origin::Import { id: job.id },
                },
            )
            .await;
            match outcome {
                Ok(outcome) if outcome.pending_approval => Err(vec![RowError {
                    line: unit.lines.first().map(|l| *l as u32),
                    column: None,
                    field: None,
                    code: "approval_pending".into(),
                    message: format!(
                        "{command} waits for an approval; run import.undo again once it is decided"
                    ),
                }]),
                Ok(_) => Ok(action),
                Err(error) => Err(error_of(&error)),
            }
        }
    }
}

/// Keep what undoing a unit came to. A document taken back frees its
/// external keys, so that the file loads it anew; the unit's queue item,
/// if it failed in the run, is closed.
async fn record(
    kernel: &Kernel,
    actor: &Actor,
    job: &JobRow,
    unit: &Done,
    result: Undone,
) -> Result<()> {
    let mut tx = kernel.pool().begin().await?;
    let (status, errors) = match &result {
        Ok(_) => ("undone", None),
        Err(errors) => ("failed", Some(json!(errors))),
    };
    sqlx::query(
        "UPDATE import_row SET undo = $3, undo_errors = $4 WHERE job_id = $1 AND unit = $2",
    )
    .bind(job.id)
    .bind(unit.unit)
    .bind(status)
    .bind(errors)
    .execute(&mut *tx)
    .await?;
    let mut ctx = Ctx::internal(&mut tx, actor, kernel, "import.undo");
    if let (Ok("reverse" | "cancel"), Some(record), Some(resource)) =
        (&result, unit.record_id, unit.resource.as_deref())
    {
        crate::external_key::forget(&mut ctx, resource, record).await?;
    }
    if result.is_ok() {
        queue::close(
            &mut ctx,
            super::QUEUE,
            &format!("import:{}:{}", job.id, unit.unit),
            queue::Closed::Dismissed,
            Some("the import was undone"),
        )
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_put_back_with_the_values_from_before() {
        let sent = json!({ "entity": "item", "id": "x", "version": "5",
                           "data": { "name": "New", "custom": { "colour": "red" } } });
        let before = json!({ "id": "x", "name": "Old", "code": "A1",
                             "custom": { "colour": "blue" } });
        assert_eq!(
            restore_input(&sent, &before),
            json!({ "entity": "item", "id": "x", "version": "5",
                    "data": { "name": "Old", "custom": { "colour": "blue" } } })
        );
    }

    #[test]
    fn without_a_version_a_change_is_seen_field_by_field() {
        let sent = json!({ "entity": "item", "id": "x",
                           "data": { "name": "New", "price": "10.50",
                                     "custom": { "colour": "red" } } });
        let now = json!({ "id": "x", "name": "New", "price": 10.5, "code": "A1",
                          "custom": { "colour": "red" } });
        assert!(still_as_sent(&sent, &now));
        let edited = json!({ "id": "x", "name": "Edited", "price": 10.5,
                             "custom": { "colour": "red" } });
        assert!(!still_as_sent(&sent, &edited));
        let recoloured = json!({ "id": "x", "name": "New", "price": "10.50",
                                 "custom": { "colour": "blue" } });
        assert!(!still_as_sent(&sent, &recoloured));
        // A field the reader is not shown cannot be compared.
        let withheld = json!({ "id": "x", "name": "New", "custom": { "colour": "red" } });
        assert!(!still_as_sent(&sent, &withheld));
    }
}
