//! Record types: kinds of records defined at runtime, from a schema,
//! without a build (#15 layer 2).
//!
//! A record type is a row of `record_type`: a name in a namespace
//! (`x_<namespace>.<name>`, so it never meets the name of an entity or a
//! document type), a company scope, fields, display and search fields,
//! unique rules, an optional number series and an optional lifecycle of
//! states with the transitions between them. `record_type.define`,
//! `.update`, `.get` and `.list` manage them.
//!
//! **Fields are custom fields** whose resource is the type's name: the same
//! kinds, settings, rules, permissions, indexes and validation, read and
//! written under `custom`, filtered and sorted as `custom.<name>`, read by
//! conditions as `record.custom.<name>`. Removing a field hides it (its
//! values stay); a field's kind changes only when every stored value
//! converts to the new kind.
//!
//! **Storage** is one shared table, `custom_record`, with the values in one
//! JSON object per record and expression indexes (partial, per type) for
//! indexed fields, built by the custom field index job. No table is created
//! or altered from what a user enters: a definition is data, and a mistake
//! in one cannot touch the ledgers' tables.
//!
//! **Commands** are one generic family that works for every type, named by
//! its `type`: `record.create`, `.get`, `.list`, `.update`, `.delete` and
//! `.transition`. They run through the executor like any command (client
//! policy, audit, outbox, idempotency, approval), so MCP offers six tools
//! however many types there are. Each checks the type's generated
//! permissions, `<type>:read`, `:create`, `:update`, `:delete` and
//! `:transition`, with the record's company and row rules; publishes
//! `<type>.created`, `.updated`, `.deleted` and `.transitioned` for wires;
//! and asks the policy point `record.change`.
//!
//! **A namespace is a silo**: `module.disable` with the namespace
//! (`x_quality`) turns every type of it off for a company, as for a
//! silo-zone module. Records of a type are attachments', comments', tasks'
//! and saved views' resources by the type's name.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Utc};
use erpcraft_core::{Error, Result, new_id};
use erpcraft_db::PgConnection;
use erpcraft_rules::{Bind, ColumnType};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::authz::{Actor, Effect, FieldAccess, RowScope, Target};
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::custom_field::{self, CustomField, FieldDef, Kind, Settings};
use crate::entity::{self, ConditionInputs, Page};
use crate::placeholders::checked;
use crate::registry::{Registry, is_ident};

/// The permission to define and change record types, for all companies.
pub const MANAGE: &str = "record_type:manage";

/// The table every record of every type is kept in.
pub const TABLE: &str = "custom_record";

/// The resource the generic commands are about: `record.create`.
pub const RESOURCE: &str = "record";

/// The actions each type has a permission for: `<type>:<action>`.
pub const ACTIONS: [&str; 5] = ["read", "create", "update", "delete", "transition"];

/// The events each type publishes: `<type>.<event>`.
pub const EVENTS: [&str; 4] = ["created", "updated", "deleted", "transitioned"];

/// The policy point asked for every change to a record of any type.
pub const CHANGE: &str = "record.change";

/// The most fields a unique rule combines.
const MAX_UNIQUE_FIELDS: usize = 3;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Define),
        command(Update),
        command(GetType),
        command(ListTypes),
        command(RecordCreate),
        command(RecordGet),
        command(RecordList),
        command(RecordUpdate),
        command(RecordDelete),
        command(RecordTransition),
    ]
}

pub(crate) fn policy_points() -> Vec<crate::policy::PolicyPoint> {
    vec![
        crate::policy::PolicyPoint::new(
            CHANGE,
            "Asked for every change to a record of a record type defined at runtime: create, \
             update, delete and transition. Unless configured otherwise it is allowed. A rule \
             can refuse a change, or send it for approval, for example when `facts.type == \
             'x_quality.complaint' && facts.state == 'closed'`; `facts.custom` holds the \
             record's fields as the user may read them. Asked for the record's company; a \
             record of no company asks the rules for all companies, and a change to one that a \
             rule sends for approval is refused, since approvals are asked in a company.",
        )
        .text("type", "The record type, such as x_quality.complaint")
        .text("action", "create, update, delete or transition")
        .text(
            "state",
            "The state the record is in after the change; empty without states",
        )
        .text(
            "from_state",
            "For a transition: the state it leaves; else empty",
        )
        .refusal("this change to the record is not allowed"),
    ]
}

// ------------------------------------------------------------------- names

/// Whether `ns` is a namespace of record types: `x_` and up to 30 lower
/// case letters, digits and `_`.
pub fn is_namespace(ns: &str) -> bool {
    ns.strip_prefix("x_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 30
            && rest
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    })
}

/// Whether `name` is the name of a record type: `x_<namespace>.<name>`.
/// Entities and document types never have a dot, so the shape alone
/// tells a record type apart.
pub fn is_type_name(name: &str) -> bool {
    name.split_once('.')
        .is_some_and(|(ns, rest)| is_namespace(ns) && is_ident(rest) && rest.len() <= 40)
}

/// The namespace of a record type's name.
pub fn namespace_of(name: &str) -> Option<&str> {
    is_type_name(name)
        .then(|| name.split_once('.').map(|(ns, _)| ns))
        .flatten()
}

/// Whether a record type of this name is defined.
pub async fn exists(conn: &mut PgConnection, name: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM record_type WHERE name = $1)")
            .bind(name)
            .fetch_one(conn)
            .await?,
    )
}

/// Whether any record type is defined in this namespace.
pub async fn namespace_exists(conn: &mut PgConnection, ns: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM record_type WHERE namespace = $1)")
            .bind(ns)
            .fetch_one(conn)
            .await?,
    )
}

/// The namespaces that have record types.
pub async fn namespaces(conn: &mut PgConnection) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT DISTINCT namespace FROM record_type ORDER BY 1")
            .fetch_all(conn)
            .await?,
    )
}

/// Whether `topic` is an event of a defined record type,
/// `<type>.created` and so on: what a wire may listen to.
pub async fn is_event(conn: &mut PgConnection, topic: &str) -> Result<bool> {
    match topic.rsplit_once('.') {
        Some((name, event)) if is_type_name(name) && EVENTS.contains(&event) => {
            exists(conn, name).await
        }
        _ => Ok(false),
    }
}

/// Whether to offer the generic record commands to an actor: one who
/// holds some right on a record type (or a right on everything). Running
/// one is still checked against the type's permission.
fn holds_record_rights(_registry: &Registry, actor: &Actor) -> bool {
    holds(actor)
}

fn holds(actor: &Actor) -> bool {
    let fits = |permission: &str| {
        permission == "*"
            || permission
                .split_once(':')
                .is_some_and(|(resource, _)| resource == "*" || is_type_name(resource))
    };
    let own = actor.is_admin
        || actor
            .grants
            .iter()
            .flat_map(|grant| grant.rules.iter())
            .any(|rule| rule.effect == Effect::Allow && !rule.broken && fits(&rule.permission));
    let scoped = actor
        .scopes
        .as_ref()
        .is_none_or(|scopes| scopes.iter().any(|s| fits(s)));
    own && scoped && actor.acting.as_ref().is_none_or(|person| holds(person))
}

// ------------------------------------------------------------- definitions

/// Whose records are of a type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Every record belongs to one company, given as `company_id`.
    #[default]
    Company,
    /// Records belong to no company and are shared by all; changing one
    /// takes a grant for all companies.
    Global,
}

impl Scope {
    fn as_str(self) -> &'static str {
        match self {
            Scope::Company => "company",
            Scope::Global => "global",
        }
    }
}

fn yes() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

/// One state of a type's lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StateDef {
    /// What is stored: `open`.
    pub name: String,
    /// What a person reads; the name with a capital when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whether a record's fields can be changed in this state; true when
    /// omitted. A record in a state that is not editable only moves on.
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub editable: bool,
}

/// A move from some states to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TransitionDef {
    /// The states it moves a record from.
    pub from: Vec<String>,
    /// The state it moves a record to.
    pub to: String,
    /// What a button for it says, such as "Close".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// A field of a record type: a custom field of the type, as
/// `custom_field.create` takes one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FieldSpec {
    /// The name it is stored and read under, lowercase with underscores,
    /// such as `severity`. It cannot change.
    pub name: String,
    /// What a person reads, such as "Severity".
    pub label: String,
    /// text, number (with a unit), money, date, choice, yes_no, link (to
    /// an entity, a document type or another record type) or computed.
    pub kind: Kind,
    /// What the kind needs: `options` for a choice, `unit` and `scale` for
    /// a number, `currency` and `scale` for money, `target` for a link,
    /// `expression` for a computed field.
    #[serde(default)]
    pub settings: Settings,
    /// A record a person enters must have it.
    #[serde(default)]
    pub required: bool,
    /// What a new record starts with when it gives none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// One line that tells a person what to enter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// A condition a value must meet when it is written, over `record`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<String>,
    /// What a writer is told when the validation fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_message: Option<String>,
    /// A permission it also takes to read the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_permission: Option<String>,
    /// A permission it also takes to change the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_permission: Option<String>,
    /// Lists filter or sort by it often: keep an index for it.
    #[serde(default)]
    pub indexed: bool,
    /// Its place among the type's fields.
    #[serde(default)]
    pub position: i32,
}

impl FieldSpec {
    /// A field as it is defined now.
    pub(crate) fn of(def: &FieldDef) -> FieldSpec {
        FieldSpec {
            name: def.name.clone(),
            label: def.label.clone(),
            kind: def.kind,
            settings: def.settings.clone(),
            required: def.required,
            default: def.default.clone(),
            help: def.help.clone(),
            validation: def.validation.clone(),
            validation_message: def.validation_message.clone(),
            read_permission: def.read_permission.clone(),
            write_permission: def.write_permission.clone(),
            indexed: def.indexed,
            position: def.position,
        }
    }

    /// The input of `custom_field.create` for this field of `resource`.
    fn create_input(&self, resource: &str) -> Result<Value> {
        let mut input = serde_json::to_value(self).map_err(Error::internal)?;
        input["resource"] = json!(resource);
        Ok(input)
    }

    /// The input of `custom_field.update` that makes field `id` this one,
    /// shown again if it was hidden. Texts left out are cleared.
    fn update_input(&self, id: Uuid) -> Value {
        let text = |value: &Option<String>| json!(value.clone().unwrap_or_default());
        json!({
            "id": id,
            "label": self.label,
            "settings": self.settings,
            "required": self.required,
            "default": self.default,
            "help": text(&self.help),
            "validation": text(&self.validation),
            "validation_message": text(&self.validation_message),
            "read_permission": text(&self.read_permission),
            "write_permission": text(&self.write_permission),
            "indexed": self.indexed,
            "position": self.position,
            "hidden": false,
        })
    }
}

/// A record type as a schema states it: what `record_type.define` takes
/// and a bundle carries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    /// `x_<namespace>.<name>`, lowercase: `x_quality.complaint`. The
    /// namespace keeps it apart from every built-in entity and groups the
    /// types that are turned off together. It cannot change.
    pub name: String,
    /// What one record is called: "Customer complaint".
    pub label: String,
    /// What many are called; the label with an s when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plural: Option<String>,
    /// What the type is for, for people and agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// company (each record belongs to one company; the default) or global
    /// (shared by all). It cannot change.
    #[serde(default)]
    pub scope: Scope,
    /// The fields, as custom fields of the type.
    #[serde(default)]
    pub fields: Vec<FieldSpec>,
    /// The fields a record is shown by, in order: field names, `number` or
    /// `state`.
    #[serde(default)]
    pub display_fields: Vec<String>,
    /// The fields a text search looks in: field names or `number`.
    #[serde(default)]
    pub search_fields: Vec<String>,
    /// The states of the lifecycle, in order. None: records have no state.
    #[serde(default)]
    pub states: Vec<StateDef>,
    /// The moves between states that `record.transition` makes.
    #[serde(default)]
    pub transitions: Vec<TransitionDef>,
    /// The state a new record starts in; the first state when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_state: Option<String>,
    /// Sets of fields whose values together are unique among the records
    /// of a company (of all, for a global type): `[["code"]]`.
    #[serde(default)]
    pub unique: Vec<Vec<String>>,
    /// Number new records `PREFIX-YEAR-00001` per company. Capitals and
    /// digits, at most 10. Only for a company type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number_prefix: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct TypeRow {
    id: Uuid,
    name: String,
    namespace: String,
    label: String,
    plural: Option<String>,
    description: Option<String>,
    scope: String,
    display_fields: Vec<String>,
    search_fields: Vec<String>,
    states: Value,
    transitions: Value,
    initial_state: Option<String>,
    unique_rules: Value,
    number_prefix: Option<String>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    archived_at: Option<DateTime<Utc>>,
}

const TYPE_COLUMNS: &str = "id, name, namespace, label, plural, description, scope,
    display_fields, search_fields, states, transitions, initial_state, unique_rules,
    number_prefix, created_at, updated_at, archived_at";

/// A record type as the server holds it.
#[derive(Debug, Clone)]
pub struct RecordType {
    pub id: Uuid,
    pub name: String,
    pub namespace: String,
    pub label: String,
    pub plural: Option<String>,
    pub description: Option<String>,
    pub scope: Scope,
    pub display_fields: Vec<String>,
    pub search_fields: Vec<String>,
    pub states: Vec<StateDef>,
    pub transitions: Vec<TransitionDef>,
    pub initial_state: Option<String>,
    pub unique: Vec<Vec<String>>,
    pub number_prefix: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Set when a bundle that added it was removed: its records are read
    /// as before, and none is made, changed or deleted.
    pub archived_at: Option<DateTime<Utc>>,
}

impl RecordType {
    fn from_row(row: TypeRow) -> RecordType {
        RecordType {
            id: row.id,
            name: row.name,
            namespace: row.namespace,
            label: row.label,
            plural: row.plural,
            description: row.description,
            scope: if row.scope == "global" {
                Scope::Global
            } else {
                Scope::Company
            },
            display_fields: row.display_fields,
            search_fields: row.search_fields,
            states: serde_json::from_value(row.states).unwrap_or_default(),
            transitions: serde_json::from_value(row.transitions).unwrap_or_default(),
            initial_state: row.initial_state,
            unique: serde_json::from_value(row.unique_rules).unwrap_or_default(),
            number_prefix: row.number_prefix,
            created_at: row.created_at,
            updated_at: row.updated_at,
            archived_at: row.archived_at,
        }
    }

    /// Refuse a change to a record of an archived type.
    fn writable(&self) -> Result<()> {
        match self.archived_at {
            Some(_) => Err(Error::state(format!(
                "the record type '{}' is archived: its records are kept and can be read, and                  none is made, changed or deleted",
                self.name
            ))),
            None => Ok(()),
        }
    }

    fn permission(&self, action: &str) -> String {
        format!("{}:{action}", self.name)
    }

    fn state(&self, name: &str) -> Option<&StateDef> {
        self.states.iter().find(|s| s.name == name)
    }

    /// The type as a schema states it, with these fields.
    pub(crate) fn definition(&self, fields: &[Arc<FieldDef>]) -> Definition {
        Definition {
            name: self.name.clone(),
            label: self.label.clone(),
            plural: self.plural.clone(),
            description: self.description.clone(),
            scope: self.scope,
            fields: fields.iter().map(|d| FieldSpec::of(d)).collect(),
            display_fields: self.display_fields.clone(),
            search_fields: self.search_fields.clone(),
            states: self.states.clone(),
            transitions: self.transitions.clone(),
            initial_state: self.initial_state.clone(),
            unique: self.unique.clone(),
            number_prefix: self.number_prefix.clone(),
        }
    }
}

/// A record type by name, if defined.
pub async fn load(conn: &mut PgConnection, name: &str) -> Result<Option<RecordType>> {
    let row: Option<TypeRow> = sqlx::query_as(&format!(
        "SELECT {TYPE_COLUMNS} FROM record_type WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(RecordType::from_row))
}

/// Every record type, by name.
pub async fn load_all(conn: &mut PgConnection) -> Result<Vec<RecordType>> {
    let rows: Vec<TypeRow> = sqlx::query_as(&format!(
        "SELECT {TYPE_COLUMNS} FROM record_type ORDER BY name"
    ))
    .fetch_all(conn)
    .await?;
    Ok(rows.into_iter().map(RecordType::from_row).collect())
}

/// A record type a command names, or why there is none.
async fn named(ctx: &mut Ctx<'_>, name: &str) -> Result<RecordType> {
    if !is_type_name(name) {
        return Err(Error::field(
            "type",
            "must be the name of a record type, such as x_quality.complaint",
        ));
    }
    load(&mut *ctx.conn, name)
        .await?
        .ok_or_else(|| Error::field("type", format_args!("there is no record type '{name}'")))
}

/// What a definition has besides its fields, checked against the names of
/// the fields it will have.
fn check_shape(
    name: &str,
    label: &str,
    scope: Scope,
    fields: &BTreeMap<String, Kind>,
    rest: &Shape<'_>,
) -> Result<()> {
    if !is_type_name(name) {
        return Err(Error::field(
            "name",
            "must be x_<namespace>.<name>: the namespace up to 30 and the name up to 40 lower \
             case letters, digits and underscores, such as x_quality.complaint",
        ));
    }
    if label.trim().is_empty() {
        return Err(Error::field("label", "is required"));
    }
    let mut seen = BTreeSet::new();
    for state in rest.states {
        if !is_ident(&state.name) || state.name.len() > 40 {
            return Err(Error::field(
                "states",
                format_args!(
                    "'{}' is not a state name: lower case, digits, _",
                    state.name
                ),
            ));
        }
        if !seen.insert(state.name.as_str()) {
            return Err(Error::field(
                "states",
                format_args!("'{}' is given twice", state.name),
            ));
        }
    }
    let known = |state: &str| seen.contains(state);
    if let Some(initial) = rest.initial_state
        && !known(initial)
    {
        return Err(Error::field(
            "initial_state",
            format_args!("'{initial}' is not one of the states"),
        ));
    }
    if rest.states.is_empty() && !rest.transitions.is_empty() {
        return Err(Error::field("transitions", "need states to move between"));
    }
    for transition in rest.transitions {
        if transition.from.is_empty() {
            return Err(Error::field(
                "transitions",
                "a transition names the states it moves from",
            ));
        }
        for state in transition.from.iter().chain([&transition.to]) {
            if !known(state) {
                return Err(Error::field(
                    "transitions",
                    format_args!("'{state}' is not one of the states"),
                ));
            }
        }
    }
    let stored = |name: &str| fields.get(name).is_some_and(|k| *k != Kind::Computed);
    for field in rest.display_fields {
        if !(fields.contains_key(field) || field == "number" || field == "state") {
            return Err(Error::field(
                "display_fields",
                format_args!("'{field}' is not a field of the type, number or state"),
            ));
        }
    }
    for field in rest.search_fields {
        let searchable = field == "number"
            || fields
                .get(field)
                .is_some_and(|k| matches!(k, Kind::Text | Kind::Choice));
        if !searchable {
            return Err(Error::field(
                "search_fields",
                format_args!("'{field}' is not a text or choice field of the type, or number"),
            ));
        }
    }
    for set in rest.unique {
        if set.is_empty() || set.len() > MAX_UNIQUE_FIELDS {
            return Err(Error::field(
                "unique",
                format_args!("a unique rule names 1 to {MAX_UNIQUE_FIELDS} fields"),
            ));
        }
        for field in set {
            if !stored(field) {
                return Err(Error::field(
                    "unique",
                    format_args!("'{field}' is not a stored field of the type"),
                ));
            }
        }
    }
    if let Some(prefix) = rest.number_prefix {
        let well_formed = !prefix.is_empty()
            && prefix.len() <= 10
            && prefix.starts_with(|c: char| c.is_ascii_uppercase())
            && prefix
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        if !well_formed {
            return Err(Error::field(
                "number_prefix",
                "is 1 to 10 capitals and digits, starting with a capital",
            ));
        }
        if scope == Scope::Global {
            return Err(Error::field(
                "number_prefix",
                "numbers are kept per company; a global type has none",
            ));
        }
    }
    Ok(())
}

/// What a definition has besides its name, scope and fields.
struct Shape<'a> {
    display_fields: &'a [String],
    search_fields: &'a [String],
    states: &'a [StateDef],
    transitions: &'a [TransitionDef],
    initial_state: Option<&'a str>,
    unique: &'a [Vec<String>],
    number_prefix: Option<&'a str>,
}

/// The type's fields, hidden ones too, by name.
async fn all_fields(ctx: &mut Ctx<'_>, name: &str) -> Result<Vec<Arc<FieldDef>>> {
    let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
    Ok(defs
        .all()
        .iter()
        .filter(|d| d.resource == name && d.collection.is_none())
        .cloned()
        .collect())
}

/// The type's fields that are shown, in their order.
async fn shown_fields(ctx: &mut Ctx<'_>, name: &str) -> Result<Vec<Arc<FieldDef>>> {
    let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
    Ok(defs.shown(name, None))
}

/// Define a type, or make an existing one match `definition`: what
/// `record_type.define` and `record_type.update` do, and a bundle applies.
/// Fields the definition does not name stay as they are, unless named in
/// `remove`. The caller's right to was checked.
pub(crate) async fn upsert(
    ctx: &mut Ctx<'_>,
    definition: &Definition,
    remove: &[String],
    must_be_new: Option<bool>,
) -> Result<RecordType> {
    let name = definition.name.trim();
    let current = if is_type_name(name) {
        load(&mut *ctx.conn, name).await?
    } else {
        None
    };
    match (must_be_new, &current) {
        (Some(true), Some(_)) => {
            return Err(Error::duplicate(format!(
                "there is a record type '{name}' already; change it with record_type.update"
            ))
            .with_field("name"));
        }
        (Some(false), None) => return Err(Error::not_found("record type")),
        _ => {}
    }
    if let Some(current) = &current
        && current.scope != definition.scope
    {
        return Err(Error::field(
            "scope",
            "cannot change: the records are kept by it",
        ));
    }
    let existing = match &current {
        Some(_) => all_fields(ctx, name).await?,
        None => vec![],
    };
    // The fields it will have: those kept, those sent, less those removed.
    let mut kinds: BTreeMap<String, Kind> = existing
        .iter()
        .filter(|d| !d.hidden)
        .map(|d| (d.name.clone(), d.kind))
        .collect();
    let mut sent = BTreeSet::new();
    for field in &definition.fields {
        if !sent.insert(field.name.as_str()) {
            return Err(Error::field(
                "fields",
                format_args!("'{}' is given twice", field.name),
            ));
        }
        kinds.insert(field.name.clone(), field.kind);
    }
    for field in remove {
        if sent.contains(field.as_str()) {
            return Err(Error::field(
                "remove_fields",
                format_args!("'{field}' is both changed and removed"),
            ));
        }
        if kinds.remove(field).is_none() {
            return Err(Error::field(
                "remove_fields",
                format_args!("'{field}' is not a field of the type"),
            ));
        }
    }
    check_shape(
        name,
        &definition.label,
        definition.scope,
        &kinds,
        &Shape {
            display_fields: &definition.display_fields,
            search_fields: &definition.search_fields,
            states: &definition.states,
            transitions: &definition.transitions,
            initial_state: definition.initial_state.as_deref(),
            unique: &definition.unique,
            number_prefix: definition.number_prefix.as_deref(),
        },
    )?;
    let namespace = namespace_of(name).unwrap_or_default().to_owned();
    let clean = |text: &Option<String>| {
        text.as_ref()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
    };
    let initial = definition
        .initial_state
        .clone()
        .or_else(|| definition.states.first().map(|s| s.name.clone()));
    let states = serde_json::to_value(&definition.states).map_err(Error::internal)?;
    let transitions = serde_json::to_value(&definition.transitions).map_err(Error::internal)?;
    let unique = serde_json::to_value(&definition.unique).map_err(Error::internal)?;
    if let Some(current) = &current {
        // Records in a state the lifecycle no longer has would be stuck.
        let names: Vec<&str> = definition.states.iter().map(|s| s.name.as_str()).collect();
        let stranded: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM custom_record
             WHERE type = $1 AND state IS NOT NULL AND NOT state = ANY($2)",
        )
        .bind(&current.name)
        .bind(&names)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if stranded > 0 {
            return Err(Error::field(
                "states",
                format_args!(
                    "{stranded} records are in a state the definition leaves out; move them \
                     first"
                ),
            ));
        }
        sqlx::query(
            "UPDATE record_type SET label = $2, plural = $3, description = $4,
                 display_fields = $5, search_fields = $6, states = $7, transitions = $8,
                 initial_state = $9, unique_rules = $10, number_prefix = $11, updated_at = now()
             WHERE id = $1",
        )
        .bind(current.id)
        .bind(definition.label.trim())
        .bind(clean(&definition.plural))
        .bind(clean(&definition.description))
        .bind(&definition.display_fields)
        .bind(&definition.search_fields)
        .bind(&states)
        .bind(&transitions)
        .bind(&initial)
        .bind(&unique)
        .bind(&definition.number_prefix)
        .execute(&mut *ctx.conn)
        .await?;
    } else {
        sqlx::query(
            "INSERT INTO record_type (id, name, namespace, label, plural, description, scope,
                 display_fields, search_fields, states, transitions, initial_state, unique_rules,
                 number_prefix, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(new_id())
        .bind(name)
        .bind(&namespace)
        .bind(definition.label.trim())
        .bind(clean(&definition.plural))
        .bind(clean(&definition.description))
        .bind(definition.scope.as_str())
        .bind(&definition.display_fields)
        .bind(&definition.search_fields)
        .bind(&states)
        .bind(&transitions)
        .bind(&initial)
        .bind(&unique)
        .bind(&definition.number_prefix)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
    }
    // The fields, through the custom fields' own checks.
    for field in &definition.fields {
        let at = |error: Error| prefix_error(error, &field.name);
        match existing.iter().find(|d| d.name == field.name) {
            None => {
                custom_field::create_field(ctx, field.create_input(name)?)
                    .await
                    .map_err(at)?;
            }
            Some(def) => {
                if def.kind != field.kind {
                    convert(ctx, name, def, field).await.map_err(at)?;
                }
                let unchanged = !def.hidden && FieldSpec::of(def) == *field;
                if !unchanged {
                    custom_field::update_field(ctx, field.update_input(def.id))
                        .await
                        .map_err(at)?;
                }
            }
        }
    }
    for field in remove {
        if let Some(def) = existing.iter().find(|d| &d.name == field && !d.hidden) {
            custom_field::update_field(ctx, json!({ "id": def.id, "hidden": true })).await?;
        }
    }
    ctx.kernel.custom_fields().invalidate();
    load(&mut *ctx.conn, name)
        .await?
        .ok_or_else(|| Error::internal("a record type just written is gone"))
}

/// An error about a field of a definition, said to be about that field.
fn prefix_error(error: Error, field: &str) -> Error {
    match error {
        Error::Validation(message) => {
            let text = format!("fields.{field}: {}", message.text);
            Error::validation(text).with_field(format!("fields.{field}"))
        }
        other => other,
    }
}

/// Change the kind of a field: refused while a stored value does not
/// convert to the new kind, else every value is rewritten as the new kind
/// stores it, and the field takes the kind.
async fn convert(ctx: &mut Ctx<'_>, name: &str, def: &FieldDef, to: &FieldSpec) -> Result<()> {
    let values: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT id, custom -> $2 FROM custom_record
         WHERE type = $1 AND custom ? $2 AND jsonb_typeof(custom -> $2) <> 'null'",
    )
    .bind(name)
    .bind(&def.name)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if !values.is_empty() && (def.kind == Kind::File) != (to.kind == Kind::File) {
        return Err(Error::validation(format!(
            "{} records hold values for it, and a file field holds attachments only; add a \
             new field instead",
            values.len()
        )));
    }
    if !values.is_empty() && (def.kind == Kind::Computed || to.kind == Kind::Computed) {
        return Err(Error::validation(format!(
            "{} records hold values for it, and a computed field stores none; add a new field \
             instead",
            values.len()
        )));
    }
    let mut converted = Vec::with_capacity(values.len());
    let mut failed = 0;
    for (id, value) in values {
        // Any stored value reads as text.
        let value = match (&to.kind, value) {
            (Kind::Text, Value::Bool(b)) => json!(b.to_string()),
            (Kind::Text, Value::Number(n)) => json!(n.to_string()),
            (_, value) => value,
        };
        match custom_field::normalize_kind(to.kind, &to.settings, &value) {
            Ok(value) => converted.push((id, value)),
            Err(_) => failed += 1,
        }
    }
    if failed > 0 {
        return Err(Error::validation(format!(
            "cannot become {}: {failed} records hold values that do not convert; change them \
             first, or add a new field",
            to.kind.as_str()
        )));
    }
    if !converted.is_empty() {
        let (ids, values): (Vec<Uuid>, Vec<Value>) = converted.into_iter().unzip();
        sqlx::query(
            "UPDATE custom_record r SET custom = jsonb_set(r.custom, ARRAY[$1], v.value)
             FROM unnest($2::uuid[], $3::jsonb[]) AS v(id, value) WHERE r.id = v.id",
        )
        .bind(&def.name)
        .bind(&ids)
        .bind(&values)
        .execute(&mut *ctx.conn)
        .await?;
    }
    custom_field::change_kind(ctx, def.id, to.kind, &to.settings).await
}

// ----------------------------------------------------------------- access

/// The columns a rule over a record of the type may name: its own and
/// its stored fields as `custom.<name>`.
fn rule_columns(fields: &[Arc<FieldDef>]) -> BTreeMap<String, ColumnType> {
    let mut columns: BTreeMap<String, ColumnType> = [
        ("id", ColumnType::Uuid),
        ("company_id", ColumnType::Uuid),
        ("number", ColumnType::Text),
        ("state", ColumnType::Text),
        ("created_by", ColumnType::Uuid),
        ("created_at", ColumnType::Timestamp),
        ("updated_at", ColumnType::Timestamp),
    ]
    .into_iter()
    .map(|(name, ty)| (name.to_owned(), ty))
    .collect();
    columns.extend(
        fields
            .iter()
            .filter_map(|d| Some((d.path(), d.column_type()?))),
    );
    columns
}

/// The columns a role's permission rule on a record type may name when
/// it is saved: the record's own, and any `custom.<field>`, which is
/// checked when the rule is used, since fields come and go.
pub(crate) fn saved_rule_columns(name: &str) -> Option<BTreeMap<String, ColumnType>> {
    is_type_name(name).then(|| rule_columns(&[]))
}

/// The column of a type's records that holds their company, if any.
fn company_column(scope: Scope) -> Option<&'static str> {
    match scope {
        Scope::Company => Some("company_id"),
        Scope::Global => None,
    }
}

/// Which grants count for a record: its company's, or for a record of no
/// company, any grant to read it and a grant for all companies to change
/// it.
fn target(company: Option<Uuid>, writing: bool) -> Target {
    match company {
        Some(company) => Target::Company(company),
        None if writing => Target::Global,
        None => Target::Any,
    }
}

/// The literal condition on a type, so that its partial indexes apply.
/// The name was checked to be a record type's name, which holds lower case
/// letters, digits, `_` and one dot only.
fn type_literal(name: &str) -> Result<String> {
    if !is_type_name(name) {
        return Err(Error::internal("not a record type name"));
    }
    Ok(format!("t.type = '{name}'"))
}

/// Of `ids`, the records of type `name` the actor may `action`, by the
/// same rules as doing it: the type's permission, the record's company and
/// row rules. A type that does not exist has none.
pub async fn reachable(
    ctx: &mut Ctx<'_>,
    name: &str,
    action: &str,
    ids: &[Uuid],
) -> Result<BTreeSet<Uuid>> {
    if ids.is_empty() || !is_type_name(name) {
        return Ok(BTreeSet::new());
    }
    let Some(ty) = load(&mut *ctx.conn, name).await? else {
        return Ok(BTreeSet::new());
    };
    let fields = shown_fields(ctx, name).await?;
    let columns = rule_columns(&fields);
    let scope = RowScope {
        alias: "t",
        columns: &columns,
        company_column: company_column(ty.scope),
    };
    let mut binds = vec![Bind::Texts(ids.iter().map(Uuid::to_string).collect())];
    let mut sql = format!(
        "SELECT t.id FROM {TABLE} AS t WHERE t.id = ANY($1::uuid[]) AND {}",
        type_literal(name)?
    );
    let global = action != "read" && ty.scope == Scope::Global;
    match ctx
        .actor
        .row_filter(&ty.permission(action), &scope, global, &mut binds)
    {
        Ok(Some(filter)) => {
            let _ = write!(sql, " AND {filter}");
        }
        Ok(None) => {}
        Err(Error::Forbidden(_)) => return Ok(BTreeSet::new()),
        Err(error) => return Err(error),
    }
    let found: Vec<Uuid> =
        sqlx::query_scalar_with(&sql, checked(&sql, entity::arguments(&binds)?)?)
            .fetch_all(&mut *ctx.conn)
            .await?;
    Ok(found.into_iter().collect())
}

/// The company of a record the actor may read: `Some(None)` for a record
/// of no company. A record they may not read is not found, in the same
/// words as one that does not exist. For modules that act on a record by
/// its resource name (comments, tasks).
pub async fn read_company(ctx: &mut Ctx<'_>, name: &str, id: Uuid) -> Result<Option<Uuid>> {
    if !reachable(ctx, name, "read", &[id]).await?.contains(&id) {
        return Err(Error::not_found(name));
    }
    let company: Option<Uuid> =
        sqlx::query_scalar("SELECT company_id FROM custom_record WHERE id = $1")
            .bind(id)
            .fetch_one(&mut *ctx.conn)
            .await?;
    Ok(company)
}

/// The company of a record of type `name`, whoever asks: `None` when there
/// is no such record, `Some(None)` for one of no company.
pub(crate) async fn company_of(
    conn: &mut PgConnection,
    name: &str,
    id: Uuid,
) -> Result<Option<Option<Uuid>>> {
    Ok(
        sqlx::query_scalar("SELECT company_id FROM custom_record WHERE id = $1 AND type = $2")
            .bind(id)
            .bind(name)
            .fetch_optional(conn)
            .await?,
    )
}

// ----------------------------------------------------------------- records

#[derive(Debug, Clone, sqlx::FromRow)]
struct Raw {
    id: Uuid,
    #[sqlx(rename = "type")]
    ty: String,
    company_id: Option<Uuid>,
    number: Option<String>,
    state: Option<String>,
    custom: Value,
    version: i32,
    created_by: Option<Uuid>,
    created_at: DateTime<Utc>,
    updated_by: Option<Uuid>,
    updated_at: DateTime<Utc>,
}

impl Raw {
    /// What a change of the record is noted over: see `crate::changes`.
    fn changeable(&self) -> Value {
        json!({ "number": self.number, "state": self.state, "custom": self.custom })
    }
}

const RAW: &str = "t.id, t.type, t.company_id, t.number, t.state, t.custom, t.version,
    t.created_by, t.created_at, t.updated_by, t.updated_at";

impl Raw {
    /// The record as rules see it: amounts as numbers.
    fn rules(&self, fields: &[Arc<FieldDef>]) -> Value {
        let custom = match &self.custom {
            Value::Object(map) => custom_field::rules_view(fields, map),
            _ => json!({}),
        };
        json!({
            "id": self.id,
            "company_id": self.company_id,
            "number": self.number,
            "state": self.state,
            "created_by": self.created_by,
            "custom": custom,
        })
    }
}

/// A record of a record type.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Record {
    pub id: Uuid,
    /// The record type.
    #[serde(rename = "type")]
    pub ty: String,
    /// The company it belongs to; null for a global type.
    pub company_id: Option<Uuid>,
    /// Its number, for a type with a number series.
    pub number: Option<String>,
    /// Its state, for a type with a lifecycle.
    pub state: Option<String>,
    /// Its fields, those the reader may read.
    pub custom: Map<String, Value>,
    /// What it is shown as: its display fields as the reader reads them.
    pub display: String,
    /// Changes with every change; send it back to refuse a change made
    /// over someone else's.
    pub version: i32,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_by: Option<Uuid>,
    pub updated_at: DateTime<Utc>,
    /// What each link field shows, by the id it holds (#11): the linked
    /// record's display name, or "not available" when the reader may not
    /// follow it. Only `record.get` fills it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub link_names: BTreeMap<Uuid, crate::link_name::LinkName>,
}

/// A record as `actor` may read it.
fn present(actor: &Actor, ty: &RecordType, fields: &[Arc<FieldDef>], raw: Raw) -> Record {
    let permission = ty.permission("read");
    let target = target(raw.company_id, false);
    let record = raw.rules(fields);
    let access = if actor.limits_fields(&permission) {
        actor.fields(&permission, target, &record)
    } else {
        FieldAccess::everything()
    };
    let reading = custom_field::Reading {
        actor,
        access: &access,
        target,
        record: &record,
    };
    let mut base = record.clone();
    if let Value::Object(map) = &mut base {
        map.remove("custom");
    }
    let custom = custom_field::present(&reading, fields, Some(&raw.custom), &base, None);
    let display = ty
        .display_fields
        .iter()
        .filter_map(|field| match field.as_str() {
            "number" => raw.number.clone(),
            "state" => raw.state.clone(),
            name => custom.get(name).and_then(|v| match v {
                Value::Null => None,
                Value::String(s) => Some(s.clone()),
                other => Some(other.to_string()),
            }),
        })
        .collect::<Vec<_>>()
        .join(" ");
    Record {
        id: raw.id,
        ty: raw.ty,
        company_id: raw.company_id,
        number: raw.number,
        state: raw.state,
        custom,
        display,
        version: raw.version,
        created_by: raw.created_by,
        created_at: raw.created_at,
        updated_by: raw.updated_by,
        updated_at: raw.updated_at,
        link_names: BTreeMap::new(),
    }
}

/// Blank the links of stored rows that name records the reader may not
/// read, before they are presented.
async fn hide_links(ctx: &mut Ctx<'_>, fields: &[Arc<FieldDef>], rows: &mut [Raw]) -> Result<()> {
    if !fields
        .iter()
        .any(|f| matches!(f.kind, Kind::Link | Kind::File))
    {
        return Ok(());
    }
    let mut maps: Vec<&mut Map<String, Value>> = rows
        .iter_mut()
        .filter_map(|row| row.custom.as_object_mut())
        .collect();
    custom_field::hide_unreadable_links(ctx, fields, &mut maps).await
}

/// One record by id, with the reader's rights, as they may read it; one
/// they may not read is not found.
pub async fn get(ctx: &mut Ctx<'_>, name: &str, id: Uuid) -> Result<Record> {
    let ty = named(ctx, name).await?;
    let fields = shown_fields(ctx, name).await?;
    if !reachable(ctx, name, "read", &[id]).await?.contains(&id) {
        return Err(Error::not_found(name));
    }
    let raw: Raw = sqlx::query_as(&format!("SELECT {RAW} FROM {TABLE} AS t WHERE t.id = $1"))
        .bind(id)
        .fetch_one(&mut *ctx.conn)
        .await?;
    let mut rows = [raw];
    hide_links(ctx, &fields, &mut rows).await?;
    let [raw] = rows;
    Ok(present(ctx.actor, &ty, &fields, raw))
}

/// Of `ids`, the records of type `name` the reader may read, each as
/// [`get`] returns it, with one query for all: for naming many links at
/// once.
pub(crate) async fn get_many(ctx: &mut Ctx<'_>, name: &str, ids: &[Uuid]) -> Result<Vec<Record>> {
    let readable: Vec<Uuid> = reachable(ctx, name, "read", ids)
        .await?
        .into_iter()
        .collect();
    if readable.is_empty() {
        return Ok(vec![]);
    }
    let ty = named(ctx, name).await?;
    let fields = shown_fields(ctx, name).await?;
    let mut rows: Vec<Raw> = sqlx::query_as(&format!(
        "SELECT {RAW} FROM {TABLE} AS t WHERE t.id = ANY($1)"
    ))
    .bind(&readable)
    .fetch_all(&mut *ctx.conn)
    .await?;
    hide_links(ctx, &fields, &mut rows).await?;
    Ok(rows
        .into_iter()
        .map(|raw| present(ctx.actor, &ty, &fields, raw))
        .collect())
}

/// A record locked for a change the actor may `action`; else not found
/// (when they may not read it either) or forbidden.
async fn for_change(
    ctx: &mut Ctx<'_>,
    ty: &RecordType,
    id: Uuid,
    action: &str,
    version: Option<i32>,
) -> Result<Raw> {
    if !reachable(ctx, &ty.name, "read", &[id]).await?.contains(&id) {
        return Err(Error::not_found(ty.name.clone()));
    }
    if !reachable(ctx, &ty.name, action, &[id]).await?.contains(&id) {
        return Err(Error::forbidden(format!(
            "permission '{}' is required",
            ty.permission(action)
        )));
    }
    let raw: Raw = sqlx::query_as(&format!(
        "SELECT {RAW} FROM {TABLE} AS t WHERE t.id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    if let Some(version) = version
        && version != raw.version
    {
        return Err(Error::stale(format!(
            "the record changed since you read it (version {} now, {version} sent)",
            raw.version
        )));
    }
    Ok(raw)
}

/// What a custom field's validation reads: the record with its fields
/// under `custom`.
fn with_custom(record: &Value, custom: &Value) -> Value {
    let mut record = record.clone();
    if let Value::Object(map) = &mut record {
        map.insert(custom_field::KEY.into(), custom.clone());
    }
    json!({ "record": record, "document": null })
}

/// Refuse values that another record of the type (of the same company)
/// already has together, for each unique rule. A lock per rule and values
/// keeps two writers of the same values from both passing.
async fn check_unique(
    ctx: &mut Ctx<'_>,
    ty: &RecordType,
    company: Option<Uuid>,
    custom: &Map<String, Value>,
    except: Option<Uuid>,
) -> Result<()> {
    for set in &ty.unique {
        let values: Vec<Value> = set
            .iter()
            .map(|f| custom.get(f).cloned().unwrap_or(Value::Null))
            .collect();
        // A rule over a field left empty does not hold anyone back.
        if values.iter().any(Value::is_null) {
            continue;
        }
        let key = format!(
            "{}|{}|{}|{}",
            ty.name,
            company.map(|c| c.to_string()).unwrap_or_default(),
            set.join(","),
            Value::Array(values.clone())
        );
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&key)
            .execute(&mut *ctx.conn)
            .await?;
        let wanted: Map<String, Value> = set.iter().cloned().zip(values).collect();
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM custom_record
             WHERE type = $1 AND company_id IS NOT DISTINCT FROM $2 AND custom @> $3
               AND id IS DISTINCT FROM $4)",
        )
        .bind(&ty.name)
        .bind(company)
        .bind(Value::Object(wanted))
        .bind(except)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if taken {
            let path = format!("custom.{}", set[0]);
            return Err(Error::duplicate(format!(
                "another {} has the same {}",
                ty.label,
                set.join(" and ")
            ))
            .with_field(path));
        }
    }
    Ok(())
}

/// Ask `record.change` about a change, once the record is written and
/// touched, so that `facts.custom` reads it as it will be.
async fn ask_policy(
    ctx: &mut Ctx<'_>,
    ty: &RecordType,
    company: Option<Uuid>,
    action: &str,
    state: Option<&str>,
    from_state: Option<&str>,
) -> Result<()> {
    let decided = ctx
        .decide(
            CHANGE,
            company.unwrap_or(Uuid::nil()),
            json!({
                "type": ty.name,
                "action": action,
                "state": state.unwrap_or_default(),
                "from_state": from_state.unwrap_or_default(),
            }),
        )
        .await;
    // An approval is asked in a company; a record of a global type has
    // none, so there is nobody to ask it of.
    if company.is_none() && ctx.approval.lock().needed.iter().any(|n| n.point == CHANGE) {
        return Err(Error::validation(format!(
            "a policy rule asks for approval of this change, but {} is a type for all \
             companies and approvals are asked in a company: limit the rule to types of one \
             company (facts.type) or make it refuse instead",
            ty.name
        )));
    }
    decided
}

/// What `facts.custom` of `record.change` reads: the fields the user may
/// read of the one record of a record type the command touched.
pub(crate) async fn policy_custom(ctx: &mut Ctx<'_>) -> Result<Value> {
    let touched: Vec<(String, Uuid)> = ctx
        .touched
        .iter()
        .filter(|(resource, _)| is_type_name(resource))
        .cloned()
        .collect();
    let [(name, id)] = touched.as_slice() else {
        return Ok(json!({}));
    };
    Ok(match get(ctx, name, *id).await {
        Ok(record) => Value::Object(record.custom),
        Err(Error::NotFound(_) | Error::Forbidden(_)) => json!({}),
        Err(error) => return Err(error),
    })
}

/// The event a change publishes, for wires and webhooks: the record's id,
/// type, company, number and state, and what changed.
async fn publish(
    ctx: &mut Ctx<'_>,
    ty: &RecordType,
    event: &str,
    raw: &Raw,
    extra: Value,
) -> Result<()> {
    let mut payload = json!({
        "id": raw.id,
        "type": ty.name,
        "company_id": raw.company_id,
        "number": raw.number,
        "state": raw.state,
    });
    if let (Value::Object(payload), Value::Object(extra)) = (&mut payload, extra) {
        payload.extend(extra);
    }
    ctx.publish(&format!("{}.{event}", ty.name), payload).await
}

/// What a write returns: the record as the writer may read it, or its id
/// and version alone for a writer who may not read it.
async fn written(ctx: &mut Ctx<'_>, ty: &RecordType, raw: &Raw) -> Result<Value> {
    match get(ctx, &ty.name, raw.id).await {
        Ok(record) => serde_json::to_value(record).map_err(Error::internal),
        Err(Error::NotFound(_)) => Ok(json!({ "id": raw.id, "version": raw.version })),
        Err(error) => Err(error),
    }
}

/// The custom values sent, as an object or nothing.
fn sent_values(custom: Option<Value>) -> Option<Value> {
    custom.filter(|v| !v.is_null())
}

// ---------------------------------------------------------------- commands

fn type_spec(name: &'static str, description: &'static str, read: bool) -> CommandSpec {
    let spec = if read {
        CommandSpec::query(name, description)
    } else {
        CommandSpec::action(name, description)
    };
    spec.resource(RESOURCE).listed_when(holds_record_rights)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    /// The record type, such as `x_quality.complaint` (record_type.list).
    #[serde(rename = "type")]
    ty: String,
    /// The company the record belongs to; required for a company type,
    /// left out for a global one.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The fields, by name: `{"title": "Late delivery", "severity": "high"}`.
    custom: Option<Value>,
}

struct RecordCreate;

#[async_trait]
impl Command for RecordCreate {
    type Input = CreateInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        type_spec(
            "record.create",
            "Create a record of a record type defined at runtime (record_type.list says which \
             there are and their fields). Its fields go under `custom`. It starts in the type's \
             initial state and takes its next number. Takes <type>:create for the company, \
             such as x_quality.complaint:create.",
            false,
        )
        .label("New record")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<Value> {
        let ty = named(ctx, &input.ty).await?;
        ty.writable()?;
        let company = match (ty.scope, input.company_id) {
            (Scope::Company, Some(company)) => Some(company),
            (Scope::Company, None) => return Err(Error::field("company_id", "is required")),
            (Scope::Global, None) => None,
            (Scope::Global, Some(_)) => {
                return Err(Error::field(
                    "company_id",
                    "is for a company type; this one is shared by all companies",
                ));
            }
        };
        let permission = ty.permission("create");
        let target = target(company, true);
        let state = ty.initial_state.clone();
        let base = json!({
            "id": null,
            "company_id": company,
            "number": null,
            "state": state,
            "created_by": ctx.actor.user_id,
            "custom": {},
        });
        if !ctx.actor.can_any(&permission) {
            return Err(Error::forbidden(format!(
                "permission '{permission}' is required"
            )));
        }
        let access = ctx.actor.fields(&permission, target, &base);
        let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
        let custom = custom_field::prepare(
            ctx,
            &defs,
            &custom_field::Writing {
                resource: &ty.name,
                line: None,
                access: &access,
                target,
                record: &base,
                creating: true,
                required: true,
            },
            None,
            sent_values(input.custom),
            |custom| with_custom(&base, custom),
        )
        .await?
        .unwrap_or_default();
        let fields = defs.shown(&ty.name, None);
        let mut record = base.clone();
        record["custom"] = custom_field::rules_view(&fields, &custom);
        ctx.actor.require_on(&permission, target, &record)?;
        check_unique(ctx, &ty, company, &custom, None).await?;
        let number = match (&ty.number_prefix, company) {
            (Some(prefix), Some(company)) => Some(
                crate::numbering::next(&mut *ctx.conn, company, prefix, Utc::now().year()).await?,
            ),
            _ => None,
        };
        let raw: Raw = sqlx::query_as(&format!(
            "INSERT INTO {TABLE} AS t (id, type, company_id, number, state, custom, created_by,
                 updated_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7) RETURNING {RAW}"
        ))
        .bind(new_id())
        .bind(&ty.name)
        .bind(company)
        .bind(&number)
        .bind(&state)
        .bind(Value::Object(custom))
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.touch(&ty.name, raw.id);
        ask_policy(ctx, &ty, company, "create", state.as_deref(), None).await?;
        publish(ctx, &ty, "created", &raw, json!({})).await?;
        written(ctx, &ty, &raw).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetInput {
    /// The record type, such as `x_quality.complaint`.
    #[serde(rename = "type")]
    ty: String,
    /// The record.
    id: Uuid,
}

struct RecordGet;

#[async_trait]
impl Command for RecordGet {
    type Input = GetInput;
    type Output = Record;

    fn spec(&self) -> CommandSpec {
        type_spec(
            "record.get",
            "One record of a record type, with the fields you may read. Takes <type>:read for \
             its company.",
            true,
        )
        .label("Get record")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetInput) -> Result<Record> {
        let mut record = get(ctx, &input.ty, input.id).await?;
        let fields = shown_fields(ctx, &input.ty).await?;
        let mut wanted = crate::link_name::Wanted::default();
        wanted.custom(&fields, &Value::Object(record.custom.clone()));
        record.link_names = wanted.resolve(ctx, record.company_id).await?;
        Ok(record)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// The record type, such as `x_quality.complaint`.
    #[serde(rename = "type")]
    ty: String,
    /// Only the records of this company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// Only the records in this state.
    state: Option<String>,
    /// Text to look for in the type's search fields.
    q: Option<String>,
    /// Field name (or `custom.<name>`) to the exact value it must have.
    #[serde(default)]
    filters: BTreeMap<String, String>,
    /// A condition over `record`, as in permission rules:
    /// `record.custom.severity == 'high' && record.state != 'closed'`.
    #[serde(rename = "where")]
    condition: Option<String>,
    /// Values the condition reads as `params.<name>`.
    #[serde(default)]
    params: Value,
    /// Field names (`custom.<name>`, `number`, `state`, `created_at`,
    /// `updated_at`); a leading `-` sorts descending. Newest first when
    /// omitted.
    #[serde(default)]
    sort: Vec<String>,
    /// At most this many records, 50 when omitted.
    limit: Option<i64>,
    /// Skip this many.
    offset: Option<i64>,
    /// The reader's time zone (IANA), for `today()` in a condition.
    time_zone: Option<String>,
}

struct RecordList;

#[async_trait]
impl Command for RecordList {
    type Input = ListInput;
    type Output = Page<Record>;

    fn spec(&self) -> CommandSpec {
        type_spec(
            "record.list",
            "List the records of a record type you may read: filter by company, state, field \
             values (`filters`), text (`q`) or a condition (`where`), sort by any stored field. \
             Takes <type>:read.",
            true,
        )
        .label("List records")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<Record>> {
        list(ctx, input).await
    }
}

async fn list(ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<Record>> {
    let ty = named(ctx, &input.ty).await?;
    let (kernel, actor) = (ctx.kernel, ctx.actor);
    let permission = ty.permission("read");
    let defs = custom_field::defs(kernel, &mut *ctx.conn).await?;
    let fields = defs.shown(&ty.name, None);
    let columns = rule_columns(&fields);
    let scope = RowScope {
        alias: "t",
        columns: &columns,
        company_column: company_column(ty.scope),
    };
    let mut binds: Vec<Bind> = vec![];
    let mut conditions = type_literal(&ty.name)?;
    if let Some(company) = input.company_id {
        binds.push(Bind::Text(Some(company.to_string())));
        let _ = write!(conditions, " AND t.company_id = ${}::uuid", binds.len());
    }
    if let Some(state) = &input.state {
        binds.push(Bind::Text(Some(state.clone())));
        let _ = write!(conditions, " AND t.state = ${}", binds.len());
    }
    for (name, value) in &input.filters {
        match name.as_str() {
            "number" | "state" => {
                binds.push(Bind::Text(Some(value.clone())));
                let _ = write!(conditions, " AND t.{name} = ${}", binds.len());
            }
            _ => {
                let field = name.strip_prefix("custom.").unwrap_or(name);
                let def = custom_field::queryable(actor, &defs, &ty.name, &permission, field)?;
                let sql = custom_field::filter_sql(ctx, def, value, "t", &mut binds).await?;
                let _ = write!(conditions, " AND {sql}");
            }
        }
    }
    if let Some(q) = input.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
        let mut parts = vec![];
        binds.push(Bind::Text(Some(entity::like_pattern(q))));
        let n = binds.len();
        for field in &ty.search_fields {
            if field == "number" {
                parts.push(format!("t.number ILIKE ${n}"));
            } else if let Some(def) = defs.get(&ty.name, None, field)
                && custom_field::may_query(actor, def, &permission)
            {
                parts.push(format!("{} ILIKE ${n}", def.sql("t")));
            }
        }
        if parts.is_empty() {
            return Err(Error::validation(format!(
                "{} records cannot be searched by text",
                ty.name
            )));
        }
        let _ = write!(conditions, " AND ({})", parts.join(" OR "));
    }
    if let Some(source) = input.condition.as_deref().filter(|c| !c.trim().is_empty()) {
        let mut visible: BTreeMap<String, ColumnType> = columns
            .iter()
            .filter(|(name, _)| !name.starts_with("custom."))
            .map(|(name, ty)| (name.clone(), *ty))
            .collect();
        visible.extend(custom_field::condition_columns(
            kernel.registry(),
            actor,
            &defs,
            &ty.name,
            &permission,
        ));
        entity::check_time_zone(&mut *ctx.conn, input.time_zone.as_deref()).await?;
        let inputs = ConditionInputs {
            params: &input.params,
            time_zone: input.time_zone.as_deref(),
        };
        let sql = entity::caller_condition(actor, source, &visible, inputs, &mut binds)?;
        let _ = write!(conditions, " AND ({sql})");
    }
    match actor.row_filter(&permission, &scope, false, &mut binds) {
        Ok(Some(filter)) => {
            let _ = write!(conditions, " AND {filter}");
        }
        Ok(None) => {}
        Err(error) => return Err(error),
    }
    let mut sort_binds = vec![];
    let mut order = vec![];
    for key in &input.sort {
        let entity::SortKey {
            field,
            direction,
            nulls,
        } = entity::sort_key(key)?;
        match field {
            "number" | "state" | "created_at" | "updated_at" => {
                order.push(format!("t.{field} {direction}{nulls}"));
            }
            _ => {
                let name = field.strip_prefix("custom.").unwrap_or(field);
                let def = custom_field::queryable(actor, &defs, &ty.name, &permission, name)?;
                order.push(format!(
                    "{} {direction}{nulls}",
                    custom_field::sort_sql(def, "t", &mut sort_binds, binds.len())
                ));
            }
        }
    }
    if order.is_empty() {
        order.push("t.created_at DESC".into());
    }
    order.push("t.id".into());
    let count_sql = format!("SELECT count(*) FROM {TABLE} AS t WHERE {conditions}");
    let total: i64 =
        sqlx::query_scalar_with(&count_sql, checked(&count_sql, entity::arguments(&binds)?)?)
            .persistent(false)
            .fetch_one(&mut *ctx.conn)
            .await?;
    binds.extend(sort_binds);
    let sql = format!(
        "SELECT {RAW} FROM {TABLE} AS t WHERE {conditions} ORDER BY {} LIMIT ${} OFFSET ${}",
        order.join(", "),
        binds.len() + 1,
        binds.len() + 2
    );
    let mut arguments = entity::arguments(&binds)?;
    use sqlx::Arguments;
    arguments
        .add(actor.page_limit(input.limit, entity::DEFAULT_LIMIT, entity::MAX_LIMIT))
        .and_then(|()| arguments.add(input.offset.unwrap_or(0).max(0)))
        .map_err(Error::internal)?;
    let mut rows: Vec<Raw> = sqlx::query_as_with(&sql, checked(&sql, arguments)?)
        .persistent(false)
        .fetch_all(&mut *ctx.conn)
        .await?;
    hide_links(ctx, &fields, &mut rows).await?;
    Ok(Page {
        total,
        items: rows
            .into_iter()
            .map(|raw| present(actor, &ty, &fields, raw))
            .collect(),
    })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateRecordInput {
    /// The record type, such as `x_quality.complaint`.
    #[serde(rename = "type")]
    ty: String,
    /// The record.
    id: Uuid,
    /// The fields to change, by name; those not sent stay.
    custom: Option<Value>,
    /// The version last read: the change is refused if the record changed
    /// since.
    version: Option<i32>,
}

struct RecordUpdate;

#[async_trait]
impl Command for RecordUpdate {
    type Input = UpdateRecordInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        type_spec(
            "record.update",
            "Change fields of a record of a record type; the fields not sent stay. Refused in a \
             state that is not editable. Takes <type>:update for its company.",
            false,
        )
        .label("Change record")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateRecordInput) -> Result<Value> {
        let ty = named(ctx, &input.ty).await?;
        ty.writable()?;
        let current = for_change(ctx, &ty, input.id, "update", input.version).await?;
        if let Some(state) = current.state.as_deref().and_then(|s| ty.state(s))
            && !state.editable
        {
            return Err(Error::state(format!(
                "the record is {}: its fields no longer change",
                state.name
            )));
        }
        let permission = ty.permission("update");
        let target = target(current.company_id, true);
        let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
        let fields = defs.shown(&ty.name, None);
        let before = current.rules(&fields);
        let access = ctx.actor.fields(&permission, target, &before);
        let custom = custom_field::prepare(
            ctx,
            &defs,
            &custom_field::Writing {
                resource: &ty.name,
                line: None,
                access: &access,
                target,
                record: &before,
                creating: false,
                required: true,
            },
            Some(&current.custom),
            sent_values(input.custom),
            |custom| with_custom(&before, custom),
        )
        .await?;
        let Some(custom) = custom else {
            ctx.no_change();
            return written(ctx, &ty, &current).await;
        };
        if Value::Object(custom.clone()) == current.custom {
            ctx.no_change();
            return written(ctx, &ty, &current).await;
        }
        check_unique(ctx, &ty, current.company_id, &custom, Some(current.id)).await?;
        let raw: Raw = sqlx::query_as(&format!(
            "UPDATE {TABLE} AS t SET custom = $2, version = t.version + 1, updated_by = $3,
                 updated_at = now()
             WHERE t.id = $1 RETURNING {RAW}"
        ))
        .bind(current.id)
        .bind(Value::Object(custom))
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        // Still a record the writer may change: no one hands a record to a
        // place they have no business with.
        if !ctx.actor.can_on(&permission, target, &raw.rules(&fields)) {
            return Err(Error::forbidden(
                "this change would put the record out of your reach",
            ));
        }
        ctx.touch(&ty.name, raw.id);
        ctx.note_change(&ty.name, raw.id, &current.changeable(), &raw.changeable());
        ask_policy(
            ctx,
            &ty,
            raw.company_id,
            "update",
            raw.state.as_deref(),
            None,
        )
        .await?;
        publish(ctx, &ty, "updated", &raw, json!({})).await?;
        written(ctx, &ty, &raw).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    /// The record type, such as `x_quality.complaint`.
    #[serde(rename = "type")]
    ty: String,
    /// The record.
    id: Uuid,
    /// The version last read: refused if the record changed since.
    version: Option<i32>,
}

struct RecordDelete;

#[async_trait]
impl Command for RecordDelete {
    type Input = DeleteInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        type_spec(
            "record.delete",
            "Delete a record of a record type. Its history stays in the audit log. Takes \
             <type>:delete for its company.",
            false,
        )
        .label("Delete record")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DeleteInput) -> Result<Value> {
        let ty = named(ctx, &input.ty).await?;
        ty.writable()?;
        let current = for_change(ctx, &ty, input.id, "delete", input.version).await?;
        ctx.touch(&ty.name, current.id);
        ask_policy(
            ctx,
            &ty,
            current.company_id,
            "delete",
            current.state.as_deref(),
            None,
        )
        .await?;
        sqlx::query("DELETE FROM custom_record WHERE id = $1")
            .bind(current.id)
            .execute(&mut *ctx.conn)
            .await?;
        publish(ctx, &ty, "deleted", &current, json!({})).await?;
        Ok(json!({ "id": current.id, "deleted": true }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TransitionInput {
    /// The record type, such as `x_quality.complaint`.
    #[serde(rename = "type")]
    ty: String,
    /// The record.
    id: Uuid,
    /// The state to move it to, by one of the type's transitions.
    to: String,
    /// The version last read: refused if the record changed since.
    version: Option<i32>,
}

struct RecordTransition;

#[async_trait]
impl Command for RecordTransition {
    type Input = TransitionInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        type_spec(
            "record.transition",
            "Move a record of a record type to another state, by one of the type's transitions \
             (record_type.get lists them). Takes <type>:transition for its company.",
            false,
        )
        .label("Move record")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TransitionInput) -> Result<Value> {
        let ty = named(ctx, &input.ty).await?;
        ty.writable()?;
        let current = for_change(ctx, &ty, input.id, "transition", input.version).await?;
        let from = current.state.clone().unwrap_or_default();
        if from == input.to {
            ctx.no_change();
            return written(ctx, &ty, &current).await;
        }
        let allowed = ty
            .transitions
            .iter()
            .any(|t| t.to == input.to && t.from.contains(&from));
        if !allowed {
            let reachable: Vec<&str> = ty
                .transitions
                .iter()
                .filter(|t| t.from.contains(&from))
                .map(|t| t.to.as_str())
                .collect();
            return Err(Error::state(if reachable.is_empty() {
                format!("a record that is {from} does not move on")
            } else {
                format!(
                    "a record that is {from} moves to {} only",
                    reachable.join(", ")
                )
            })
            .with_field("to"));
        }
        let raw: Raw = sqlx::query_as(&format!(
            "UPDATE {TABLE} AS t SET state = $2, version = t.version + 1, updated_by = $3,
                 updated_at = now()
             WHERE t.id = $1 RETURNING {RAW}"
        ))
        .bind(current.id)
        .bind(&input.to)
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.touch(&ty.name, raw.id);
        ctx.note_change(&ty.name, raw.id, &current.changeable(), &raw.changeable());
        ask_policy(
            ctx,
            &ty,
            raw.company_id,
            "transition",
            Some(&input.to),
            Some(&from),
        )
        .await?;
        publish(
            ctx,
            &ty,
            "transitioned",
            &raw,
            json!({ "from": from, "to": input.to }),
        )
        .await?;
        written(ctx, &ty, &raw).await
    }
}

// --------------------------------------------------------- type commands

/// A record type as callers see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RecordTypeView {
    pub id: Uuid,
    pub name: String,
    pub namespace: String,
    pub label: String,
    pub plural: Option<String>,
    pub description: Option<String>,
    pub scope: Scope,
    /// Its fields, as custom fields of the type (`custom.<name>`).
    pub fields: Vec<CustomField>,
    pub display_fields: Vec<String>,
    pub search_fields: Vec<String>,
    pub states: Vec<StateDef>,
    pub transitions: Vec<TransitionDef>,
    pub initial_state: Option<String>,
    pub unique: Vec<Vec<String>>,
    pub number_prefix: Option<String>,
    /// The permissions it takes: `<type>:read` and so on.
    pub permissions: Vec<String>,
    /// The events it publishes, for wires: `<type>.created` and so on.
    pub events: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Set when it was archived (a bundle that added it was removed): its
    /// records are read as before, and none is made, changed or deleted.
    pub archived_at: Option<DateTime<Utc>>,
}

async fn view(ctx: &mut Ctx<'_>, ty: RecordType) -> Result<RecordTypeView> {
    let fields = shown_fields(ctx, &ty.name).await?;
    let registry = ctx.kernel.registry();
    Ok(RecordTypeView {
        fields: fields
            .iter()
            .map(|d| CustomField::of(d, registry))
            .collect(),
        permissions: ACTIONS.iter().map(|a| ty.permission(a)).collect(),
        events: EVENTS.iter().map(|e| format!("{}.{e}", ty.name)).collect(),
        id: ty.id,
        name: ty.name,
        namespace: ty.namespace,
        label: ty.label,
        plural: ty.plural,
        description: ty.description,
        scope: ty.scope,
        display_fields: ty.display_fields,
        search_fields: ty.search_fields,
        states: ty.states,
        transitions: ty.transitions,
        initial_state: ty.initial_state,
        unique: ty.unique,
        number_prefix: ty.number_prefix,
        created_at: ty.created_at,
        updated_at: ty.updated_at,
        archived_at: ty.archived_at,
    })
}

/// Archive a type, or bring an archived one back (`archived` false): what
/// removing a bundle that added it does, and applying one again undoes.
/// Its records and fields stay as they are. The caller's right to was
/// checked.
pub(crate) async fn set_archived(ctx: &mut Ctx<'_>, name: &str, archived: bool) -> Result<()> {
    sqlx::query(
        "UPDATE record_type
         SET archived_at = CASE WHEN $2 THEN coalesce(archived_at, now()) END,
             archived_by = CASE WHEN $2 THEN coalesce(archived_by, $3) END,
             updated_at = now()
         WHERE name = $1 AND (archived_at IS NOT NULL) <> $2",
    )
    .bind(name)
    .bind(archived)
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

/// Whether the actor may see a type's definition: they manage types, or
/// hold some right on its records.
fn may_see(actor: &Actor, name: &str) -> bool {
    actor.can_global(MANAGE)
        || ACTIONS
            .iter()
            .any(|action| actor.can_any(&format!("{name}:{action}")))
}

struct Define;

#[async_trait]
impl Command for Define {
    type Input = Definition;
    type Output = RecordTypeView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "record_type.define",
            "Define a new kind of record without a build: a name in a namespace \
             (x_<namespace>.<name>), fields (the custom field kinds, links to entities, \
             documents or other record types), required and unique rules, a company scope, \
             display and search fields, an optional number series and an optional lifecycle of \
             states and transitions. Its records are then created, read, listed, changed, \
             moved and deleted with the record.* commands, under the permissions \
             <type>:read/create/update/delete/transition, and publish <type>.created, \
             .updated, .deleted and .transitioned for wires. A record type never posts to a \
             ledger. Takes record_type:manage for all companies.",
        )
        .permission(MANAGE)
        .label("New record type")
        .resource("record_type")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: Definition) -> Result<RecordTypeView> {
        ctx.actor.require_global(MANAGE)?;
        let ty = upsert(ctx, &input, &[], Some(true)).await?;
        view(ctx, ty).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    /// The record type, such as `x_quality.complaint`.
    name: String,
    /// What one record is called.
    label: Option<String>,
    /// What many are called.
    plural: Option<String>,
    /// What the type is for.
    description: Option<String>,
    /// Fields to add, or to change by name: a field not named stays as it
    /// is. A field's kind changes only when every stored value converts.
    #[serde(default)]
    fields: Vec<FieldSpec>,
    /// Fields to remove: hidden from every reader and writer, their values
    /// kept; naming one in `fields` again shows it with them.
    #[serde(default)]
    remove_fields: Vec<String>,
    /// The fields a record is shown by.
    display_fields: Option<Vec<String>>,
    /// The fields a text search looks in.
    search_fields: Option<Vec<String>>,
    /// The states, in order; no record may be left in one removed.
    states: Option<Vec<StateDef>>,
    /// The moves between states.
    transitions: Option<Vec<TransitionDef>>,
    /// The state a new record starts in.
    initial_state: Option<String>,
    /// The unique rules.
    unique: Option<Vec<Vec<String>>>,
    /// The number series prefix; empty for none.
    number_prefix: Option<String>,
}

struct Update;

#[async_trait]
impl Command for Update {
    type Input = UpdateInput;
    type Output = RecordTypeView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "record_type.update",
            "Change a record type: add fields or change them, remove fields (hidden, their \
             values kept), and change its labels, display and search fields, states, \
             transitions, unique rules or number series. Its name and scope stay. A field's \
             kind changes only when every stored value converts to the new kind. Takes \
             record_type:manage for all companies.",
        )
        .permission(MANAGE)
        .resource("record_type")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateInput) -> Result<RecordTypeView> {
        ctx.actor.require_global(MANAGE)?;
        let Some(current) = (if is_type_name(&input.name) {
            load(&mut *ctx.conn, &input.name).await?
        } else {
            None
        }) else {
            return Err(Error::not_found("record type"));
        };
        let mut definition = current.definition(&[]);
        definition.fields = input.fields;
        if let Some(label) = input.label {
            definition.label = label;
        }
        if input.plural.is_some() {
            definition.plural = input.plural;
        }
        if input.description.is_some() {
            definition.description = input.description;
        }
        if let Some(display) = input.display_fields {
            definition.display_fields = display;
        }
        if let Some(search) = input.search_fields {
            definition.search_fields = search;
        }
        if let Some(states) = input.states {
            definition.states = states;
        }
        if let Some(transitions) = input.transitions {
            definition.transitions = transitions;
        }
        if input.initial_state.is_some() {
            definition.initial_state = input.initial_state;
        } else if definition
            .initial_state
            .as_ref()
            .is_some_and(|s| !definition.states.iter().any(|d| &d.name == s))
        {
            // The states changed and the old initial one is gone: the first.
            definition.initial_state = None;
        }
        if let Some(unique) = input.unique {
            definition.unique = unique;
        }
        if let Some(prefix) = input.number_prefix {
            definition.number_prefix = Some(prefix).filter(|p| !p.trim().is_empty());
        }
        let ty = upsert(ctx, &definition, &input.remove_fields, Some(false)).await?;
        view(ctx, ty).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetTypeInput {
    /// The record type, such as `x_quality.complaint`.
    name: String,
}

struct GetType;

#[async_trait]
impl Command for GetType {
    type Input = GetTypeInput;
    type Output = RecordTypeView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "record_type.get",
            "A record type: its fields, states, transitions, permissions and events. For those \
             who manage record types or hold a right on its records.",
        )
        .resource("record_type")
        .listed_when(holds_record_rights)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetTypeInput) -> Result<RecordTypeView> {
        let missing = || Error::not_found("record type");
        if !is_type_name(&input.name) || !may_see(ctx.actor, &input.name) {
            return Err(missing());
        }
        let ty = load(&mut *ctx.conn, &input.name)
            .await?
            .ok_or_else(missing)?;
        view(ctx, ty).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListTypesInput {
    /// Only the types of this namespace, such as `x_quality`.
    namespace: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct ListTypesOutput {
    items: Vec<RecordTypeView>,
}

struct ListTypes;

#[async_trait]
impl Command for ListTypes {
    type Input = ListTypesInput;
    type Output = ListTypesOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "record_type.list",
            "The record types you manage or hold a right on, with their fields, states and \
             events: what the record.* commands take as `type`.",
        )
        .resource("record_type")
        .listed_when(holds_record_rights)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListTypesInput) -> Result<ListTypesOutput> {
        let types = load_all(&mut *ctx.conn).await?;
        let mut items = vec![];
        for ty in types {
            if input
                .namespace
                .as_ref()
                .is_some_and(|ns| ns != &ty.namespace)
            {
                continue;
            }
            if may_see(ctx.actor, &ty.name) {
                items.push(view(ctx, ty).await?);
            }
        }
        Ok(ListTypesOutput { items })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_told_apart_by_their_shape() {
        assert!(is_type_name("x_quality.complaint"));
        assert!(is_type_name("x_a1.b_2"));
        assert!(!is_type_name("item"));
        assert!(!is_type_name("quality.complaint"));
        assert!(!is_type_name("x_.complaint"));
        assert!(!is_type_name("x_q.Complaint"));
        assert!(!is_type_name("x_q.a.b"));
        assert!(!is_type_name("x_q.c'; drop table x; --"));
        assert_eq!(namespace_of("x_quality.complaint"), Some("x_quality"));
        assert!(is_namespace("x_quality"));
        assert!(!is_namespace("quality"));
        assert!(!is_namespace("x_Q"));
    }
}
