//! Bundles: a set of definitions in one versioned JSON file, exported from
//! one installation or company and applied to another (#15 layer 5, #11).
//!
//! A bundle holds definitions only, never data rows and never secrets:
//! record types (with their fields), custom fields of built-in entities
//! and document types, saved views, wires, policy rules, schedules and
//! number series. Everything in it names what it refers to by code or
//! name, never by id: a record type by its name, a role by its name, a
//! wire and a schedule by their code. The one id a definition may need,
//! its company's, is written `$company` and becomes the company the
//! bundle is applied to.
//!
//! - `bundle.export` writes the definitions asked for as a bundle.
//! - `bundle.preview` says, item by item, what applying it would add,
//!   change or leave as it is, changing nothing, and gives the plan's
//!   `digest`.
//! - `bundle.apply` applies exactly the plan that was previewed: it takes
//!   the digest and refuses when the plan is no longer the same. Every
//!   item is written by its own command's checks, as the caller, in one
//!   transaction: all of it or nothing. It asks the policy point
//!   `bundle.apply`, which a company can set to need approval.
//!
//! Applying is idempotent: an item that already matches is left alone,
//! and a bundle applied twice changes nothing the second time. Applying
//! never removes anything: a field or a wire the target has and the
//! bundle does not stays.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{Datelike, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::custom_field::{self, FieldDef};
use crate::record_type::{self, Definition, FieldSpec};

/// The permission to export, preview and apply bundles, for all
/// companies. Each item still takes its own command's permission.
pub const MANAGE: &str = "bundle:manage";

/// The policy point asked before a bundle is applied.
pub const APPLY: &str = "bundle.apply";

/// What a bundle file says it is.
pub const FORMAT: &str = "erpcraft.bundle";

/// The version of the format this server writes and reads.
pub const FORMAT_VERSION: u32 = 1;

/// How a bundle writes the id of the company it is applied to.
const COMPANY: &str = "$company";

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Export), command(Preview), command(Apply)]
}

pub(crate) fn policy_points() -> Vec<crate::policy::PolicyPoint> {
    vec![
        crate::policy::PolicyPoint::new(
            APPLY,
            "Asked before a bundle of definitions (record types, fields, views, wires, policy \
             rules, schedules) is applied. Unless configured otherwise it is allowed. A company \
             that wants a second person to agree sends it for approval, for example when \
             `facts.changes > 0`. Asked for the company the bundle is applied to; without one, \
             the rules for all companies apply, and a bundle a rule sends for approval needs a \
             company to ask it in.",
        )
        .text("name", "The bundle's name")
        .text("version", "The bundle's version")
        .number("adds", "How many items it adds")
        .number("changes", "How many existing items it changes")
        .refusal("this bundle may not be applied"),
    ]
}

// ------------------------------------------------------------------ format

fn format_name() -> String {
    FORMAT.to_owned()
}

fn format_version() -> u32 {
    FORMAT_VERSION
}

fn yes() -> bool {
    true
}

/// A bundle of definitions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    /// Always `erpcraft.bundle`.
    #[serde(default = "format_name")]
    pub format: String,
    /// The version of the format; 1.
    #[serde(default = "format_version")]
    pub format_version: u32,
    /// The bundle's name: lower case letters, digits and `_ . -`.
    pub name: String,
    /// The bundle's own version, such as `1.0.0`.
    pub version: String,
    /// What the bundle sets up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Record types, with their fields.
    #[serde(default)]
    pub record_types: Vec<Definition>,
    /// Custom fields of built-in entities and document types.
    #[serde(default)]
    pub custom_fields: Vec<BundleField>,
    /// Saved views, made the applying person's own.
    #[serde(default)]
    pub saved_views: Vec<BundleView>,
    /// Wires, run as the user the apply names.
    #[serde(default)]
    pub wires: Vec<BundleWire>,
    /// Policy rules.
    #[serde(default)]
    pub policy_rules: Vec<BundleRule>,
    /// Schedules, run as the user the apply names.
    #[serde(default)]
    pub schedules: Vec<BundleSchedule>,
    /// Number series the bundle's types number records in.
    #[serde(default)]
    pub number_series: Vec<BundleSeries>,
}

/// A custom field of a built-in entity or document type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleField {
    /// The entity or document type, such as `item`.
    pub resource: String,
    /// For a field of a document's lines: the collection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// The field.
    pub field: FieldSpec,
}

/// A saved view, by its list and name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleView {
    /// The entity, document type or record type it lists.
    pub resource: String,
    /// Its name.
    pub name: String,
    /// table, board or calendar.
    pub view_type: crate::saved_view::ViewType,
    /// What it keeps of its list: columns, filters, where, sort, group_by,
    /// date_field.
    #[serde(default)]
    pub definition: Value,
    /// The roles it is shared with, by name.
    #[serde(default)]
    pub shared_with_roles: Vec<String>,
}

/// A wire, by its code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleWire {
    /// Its code. For a wire of one company, the code it is installed under
    /// gets the company's code after a dot.
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The event it listens to.
    pub topic: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// The command it runs.
    pub command: String,
    /// The fixed input; `$company` stands for the company's id.
    #[serde(default)]
    pub input: Map<String, Value>,
    /// The input mapping.
    #[serde(default)]
    pub mapping: Value,
    #[serde(default = "yes")]
    pub active: bool,
    /// Listens to the events of the company it is applied to only.
    #[serde(default)]
    pub per_company: bool,
}

/// A policy rule, by its point, effect and condition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleRule {
    pub point: String,
    /// allow, refuse, approve or value.
    pub effect: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default = "priority")]
    pub priority: i32,
    #[serde(default = "yes")]
    pub active: bool,
    /// For approve: the role that approves, by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approver_permission: Option<String>,
    #[serde(default = "one")]
    pub approvals_needed: i32,
    #[serde(default = "fortnight")]
    pub approval_days: i32,
    /// For the company it is applied to only; else for all companies.
    #[serde(default)]
    pub per_company: bool,
}

fn priority() -> i32 {
    100
}

fn one() -> i32 {
    1
}

fn fortnight() -> i32 {
    14
}

/// A schedule, by its code.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleSchedule {
    /// Its code; for one of a company, installed with the company's code
    /// after a dot.
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub command: String,
    /// The input; `$company` stands for the company's id.
    #[serde(default)]
    pub input: Map<String, Value>,
    pub cron: String,
    #[serde(default = "utc")]
    pub time_zone: String,
    #[serde(default)]
    pub active: bool,
    /// For the company it is applied to.
    #[serde(default)]
    pub per_company: bool,
}

fn utc() -> String {
    "UTC".to_owned()
}

/// A number series, by its prefix; the counter is data and never travels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleSeries {
    /// The prefix, as a record type's `number_prefix`.
    pub prefix: String,
}

// ----------------------------------------------------------------- helpers

/// Text trimmed, and nothing for empty text: as the commands keep it.
fn clean(text: &Option<String>) -> Option<String> {
    text.as_ref()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
}

/// A field as the custom fields keep it, for comparing.
fn clean_field(field: &FieldSpec) -> FieldSpec {
    let mut field = field.clone();
    field.name = field.name.trim().to_owned();
    field.label = field.label.trim().to_owned();
    field.help = clean(&field.help);
    field.validation = clean(&field.validation);
    field.validation_message = clean(&field.validation_message);
    field.read_permission = clean(&field.read_permission);
    field.write_permission = clean(&field.write_permission);
    field.default = field.default.filter(|v| !v.is_null());
    field
}

/// A definition as a type keeps it, for comparing.
fn clean_definition(definition: &Definition) -> Definition {
    let mut definition = definition.clone();
    definition.name = definition.name.trim().to_owned();
    definition.label = definition.label.trim().to_owned();
    definition.plural = clean(&definition.plural);
    definition.description = clean(&definition.description);
    if definition.initial_state.is_none() {
        definition.initial_state = definition.states.first().map(|s| s.name.clone());
    }
    definition.fields = definition.fields.iter().map(clean_field).collect();
    definition
}

/// The top-level keys whose values differ between two items.
fn differences(current: &Value, wanted: &Value) -> Vec<String> {
    let empty = Map::new();
    let a = current.as_object().unwrap_or(&empty);
    let b = wanted.as_object().unwrap_or(&empty);
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter(|k| a.get(*k).unwrap_or(&Value::Null) != b.get(*k).unwrap_or(&Value::Null))
        .cloned()
        .collect()
}

fn to_value(item: &impl Serialize) -> Result<Value> {
    serde_json::to_value(item).map_err(Error::internal)
}

/// `value` with the company's id written `$company`; any other id is
/// refused, since a bundle names what it refers to by code.
fn without_ids(value: &Value, company: Option<Uuid>, path: &str) -> Result<Value> {
    Ok(match value {
        Value::String(text) => match Uuid::parse_str(text) {
            Ok(id) if Some(id) == company => json!(COMPANY),
            Ok(_) => {
                return Err(Error::validation(format!(
                    "{path} names a record by its id ({text}); a bundle refers to records by \
                     code, so it cannot carry this item"
                )));
            }
            Err(_) if embeds_id(text) => {
                return Err(Error::validation(format!(
                    "{path} names a record by its id ({text}); a bundle refers to records by \
                     code, so it cannot carry this item"
                )));
            }
            Err(_) => value.clone(),
        },
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| without_ids(v, company, path))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), without_ids(v, company, &format!("{path}.{k}"))?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// Whether text has an id (a UUID) inside it, such as a condition
/// `record.custom.site == '<id>'`.
fn embeds_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.windows(36).any(|w| {
        w.iter().enumerate().all(|(at, c)| {
            if matches!(at, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    })
}

/// Text of a definition (a condition, a value, a message) that travels as
/// it is: refused when it names a record by id.
fn text_without_ids(text: &Option<String>, path: &str) -> Result<Option<String>> {
    match text {
        Some(text) if embeds_id(text) => Err(Error::validation(format!(
            "{path} names a record by its id; a bundle refers to records by code, so it cannot \
             carry this item"
        ))),
        other => Ok(other.clone()),
    }
}

/// Words in a key or a condition that say a value is a secret.
const SECRET_WORDS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "apikey",
    "authorization",
    "credential",
    "privatekey",
];

/// Whether a key names a secret: `api_key`, `X-Auth-Token`, `password`.
fn secret_key(key: &str) -> bool {
    let key: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    SECRET_WORDS.iter().any(|word| key.contains(word))
}

/// Whether text carries credentials: a URL with a user (and password)
/// before its host, or an HTTP authorization value.
fn secret_text(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    if lower.starts_with("bearer ") || lower.starts_with("basic ") {
        return true;
    }
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        rest = &rest[at + 3..];
        let authority = rest
            .split(|c: char| c == '/' || c == '?' || c == '#' || c.is_whitespace())
            .next()
            .unwrap_or_default();
        if authority.contains('@') {
            return true;
        }
    }
    false
}

/// Where a value looks like it holds a secret: a key named like one with
/// a value, or text with credentials.
fn find_secret(value: &Value, path: &str) -> Option<String> {
    match value {
        Value::String(text) if secret_text(text) => Some(path.to_owned()),
        Value::Array(items) => items.iter().find_map(|v| find_secret(v, path)),
        Value::Object(map) => map.iter().find_map(|(key, v)| {
            let at = format!("{path}.{key}");
            let filled = !matches!(v, Value::Null) && v != &json!("");
            if secret_key(key) && filled {
                Some(at)
            } else {
                find_secret(v, &at)
            }
        }),
        _ => None,
    }
}

/// Whether a condition looks like it compares with a secret: credentials
/// in it, or a secret's name next to a literal.
fn secret_condition(condition: &str) -> bool {
    if secret_text(condition) {
        return true;
    }
    let has_literal = condition.contains('\'') || condition.contains('"');
    has_literal
        && condition
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(secret_key)
}

/// Refuse what looks like a secret unless the exporter said literals go.
fn refuse_secret(found: Option<String>, include_literals: bool) -> Result<()> {
    match found {
        Some(path) if !include_literals => Err(Error::field(
            "include_literals",
            format!(
                "{path} looks like it holds a secret (a key named like a token, secret, \
                 password, API key or authorization, or a URL with credentials). A bundle \
                 carries no secrets: keep them out of the definition (a secret store, a \
                 connection setting), or pass include_literals: true if it is not one"
            ),
        )),
        _ => Ok(()),
    }
}

/// `value` with `$company` replaced by the company's id.
fn with_company(value: &Value, company: Option<Uuid>) -> Result<Value> {
    Ok(match value {
        Value::String(text) if text == COMPANY => match company {
            Some(company) => json!(company),
            None => {
                return Err(Error::field(
                    "company_id",
                    "is required: the bundle has definitions of one company",
                ));
            }
        },
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| with_company(v, company))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), with_company(v, company)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

/// A company's code as part of a wire's or a schedule's code.
fn slug(code: &str) -> String {
    code.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

async fn company_code(ctx: &mut Ctx<'_>, company: Uuid) -> Result<String> {
    let code: Option<String> = sqlx::query_scalar("SELECT code FROM company WHERE id = $1")
        .bind(company)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    code.map(|c| slug(&c))
        .ok_or_else(|| Error::field("company_id", "names no company"))
}

/// The code an item of one company is installed under.
async fn installed_code(
    ctx: &mut Ctx<'_>,
    code: &str,
    per_company: bool,
    company: Option<Uuid>,
) -> Result<String> {
    if !per_company {
        return Ok(code.to_owned());
    }
    let company = company.ok_or_else(|| {
        Error::field(
            "company_id",
            "is required: the bundle has definitions of one company",
        )
    })?;
    Ok(format!("{code}.{}", company_code(ctx, company).await?))
}

/// Run a command's handler inside this command's transaction, through
/// the checks every command passes, as the caller.
async fn run(ctx: &mut Ctx<'_>, name: &str, mut input: Value) -> Result<Value> {
    let kernel = ctx.kernel;
    let entry = kernel.registry().command(name)?;
    let outcome = crate::command::run_handler(ctx, entry, &mut input).await?;
    Ok(outcome.output)
}

async fn role_id(ctx: &mut Ctx<'_>, name: &str) -> Result<Uuid> {
    let id: Option<Uuid> = sqlx::query_scalar("SELECT id FROM role WHERE name = $1")
        .bind(name)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    id.ok_or_else(|| {
        Error::validation(format!(
            "the bundle names the role '{name}', which this installation does not have; \
             create it first"
        ))
    })
}

async fn role_name(ctx: &mut Ctx<'_>, id: Uuid) -> Result<String> {
    Ok(sqlx::query_scalar("SELECT name FROM role WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *ctx.conn)
        .await?)
}

// ------------------------------------------------------------------ export

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ExportInput {
    /// The bundle's name: lower case letters, digits and `_ . -`.
    name: String,
    /// The bundle's version, such as `1.0.0`.
    version: String,
    /// What the bundle sets up.
    description: Option<String>,
    /// Every record type of these namespaces, such as `x_quality`.
    #[serde(default)]
    namespaces: Vec<String>,
    /// These record types, by name.
    #[serde(default)]
    record_types: Vec<String>,
    /// The custom fields of these built-in entities and document types.
    #[serde(default)]
    custom_fields_of: Vec<String>,
    /// These wires, by code. The wires listening to the events of the
    /// bundle's record types come with them.
    #[serde(default)]
    wires: Vec<String>,
    /// These schedules, by code.
    #[serde(default)]
    schedules: Vec<String>,
    /// The policy rules of these points (for all companies, and those of
    /// `company_id`).
    #[serde(default)]
    policy_points: Vec<String>,
    /// Take your saved views of the bundle's record types and of the
    /// resources in `custom_fields_of`; true when omitted.
    #[serde(default = "yes")]
    saved_views: bool,
    /// The company whose definitions of one company (wires, schedules,
    /// policy rules) are taken; its id is written `$company`.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// Export wire and schedule inputs and conditions that look like they
    /// hold a secret (a key named like a token or a password, a URL with
    /// credentials), after checking that they do not. Refused when false,
    /// the default.
    #[serde(default)]
    include_literals: bool,
}

struct Export;

#[async_trait]
impl Command for Export {
    type Input = ExportInput;
    type Output = Bundle;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "bundle.export",
            "Write definitions as one versioned bundle to install elsewhere: record types with \
             their fields, custom fields of built-in resources, your saved views, wires, policy \
             rules, schedules and number series. No data rows and no secrets travel; what an \
             item refers to is named by code, and the company's id is written $company. Takes \
             bundle:manage and the right to manage each kind of item taken.",
        )
        .permission(MANAGE)
        .label("Export bundle")
        .resource("bundle")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ExportInput) -> Result<Bundle> {
        ctx.actor.require_global(MANAGE)?;
        export(ctx, input).await
    }
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && name.len() <= 81
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
}

async fn export(ctx: &mut Ctx<'_>, input: ExportInput) -> Result<Bundle> {
    if !valid_name(&input.name) {
        return Err(Error::field(
            "name",
            "must be lower case letters, digits and '_ . -', starting with a letter",
        ));
    }
    if input.version.trim().is_empty() {
        return Err(Error::field("version", "is required"));
    }
    let company = input.company_id;
    let mut bundle = Bundle {
        format: format_name(),
        format_version: FORMAT_VERSION,
        name: input.name,
        version: input.version.trim().to_owned(),
        description: clean(&input.description),
        record_types: vec![],
        custom_fields: vec![],
        saved_views: vec![],
        wires: vec![],
        policy_rules: vec![],
        schedules: vec![],
        number_series: vec![],
    };

    // Record types.
    let mut names: Vec<String> = input.record_types.clone();
    for ns in &input.namespaces {
        if !record_type::is_namespace(ns) {
            return Err(Error::field(
                "namespaces",
                format_args!("'{ns}' is not a namespace"),
            ));
        }
        let types: Vec<String> =
            sqlx::query_scalar("SELECT name FROM record_type WHERE namespace = $1 ORDER BY name")
                .bind(ns)
                .fetch_all(&mut *ctx.conn)
                .await?;
        names.extend(types);
    }
    names.sort();
    names.dedup();
    if !names.is_empty() {
        ctx.actor.require_global(record_type::MANAGE)?;
    }
    let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
    for name in &names {
        let ty = record_type::load(&mut *ctx.conn, name)
            .await?
            .ok_or_else(|| {
                Error::field(
                    "record_types",
                    format_args!("there is no record type '{name}'"),
                )
            })?;
        let fields: Vec<Arc<FieldDef>> = defs.shown(name, None);
        if let Some(prefix) = &ty.number_prefix
            && !bundle.number_series.iter().any(|s| &s.prefix == prefix)
        {
            bundle.number_series.push(BundleSeries {
                prefix: prefix.clone(),
            });
        }
        bundle.record_types.push(ty.definition(&fields));
    }

    // Custom fields of built-in resources.
    if !input.custom_fields_of.is_empty() {
        ctx.actor.require_global(custom_field::MANAGE)?;
    }
    for resource in &input.custom_fields_of {
        let registry = ctx.kernel.registry();
        if registry.entity(resource).is_err() && registry.doc_type(resource).is_err() {
            return Err(Error::field(
                "custom_fields_of",
                format_args!("'{resource}' is neither an entity nor a document type"),
            ));
        }
        for def in defs
            .all()
            .iter()
            .filter(|d| &d.resource == resource && !d.hidden)
        {
            bundle.custom_fields.push(BundleField {
                resource: resource.clone(),
                collection: def.collection.clone(),
                field: FieldSpec::of(def),
            });
        }
    }

    // Saved views: the exporter's own, of what the bundle lists.
    if input.saved_views {
        let mut resources = names.clone();
        resources.extend(input.custom_fields_of.iter().cloned());
        let rows: Vec<(String, String, String, Value, Vec<Uuid>)> = sqlx::query_as(
            "SELECT resource, name, view_type, definition, shared_with FROM saved_view
             WHERE owner_id = $1 AND resource = ANY($2) ORDER BY resource, name",
        )
        .bind(ctx.actor.user_id)
        .bind(&resources)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for (resource, name, view_type, definition, shared) in rows {
            let mut roles = vec![];
            for id in shared {
                roles.push(role_name(ctx, id).await?);
            }
            roles.sort();
            let path = format!("saved view {resource}/{name}");
            let definition = without_ids(&definition, company, &path)?;
            bundle.saved_views.push(BundleView {
                resource,
                name,
                view_type: serde_json::from_value(json!(view_type)).map_err(Error::internal)?,
                definition,
                shared_with_roles: roles,
            });
        }
    }

    // Wires: those named, and those on the events of the bundle's types.
    let mut codes = input.wires.clone();
    let topics: Vec<String> = names
        .iter()
        .flat_map(|n| record_type::EVENTS.iter().map(move |e| format!("{n}.{e}")))
        .collect();
    let on_types: Vec<String> =
        sqlx::query_scalar("SELECT code FROM wire WHERE topic = ANY($1) ORDER BY code")
            .bind(&topics)
            .fetch_all(&mut *ctx.conn)
            .await?;
    codes.extend(on_types);
    codes.sort();
    codes.dedup();
    if !codes.is_empty() {
        ctx.actor.require_global(crate::wire::MANAGE)?;
    }
    let suffix = match company {
        Some(company) => Some(format!(".{}", company_code(ctx, company).await?)),
        None => None,
    };
    for code in &codes {
        let row: Option<WireRow> = sqlx::query_as(
            "SELECT code, description, company_id, topic, condition, command, input, mapping,
                 active
             FROM wire WHERE code = $1",
        )
        .bind(code)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let row =
            row.ok_or_else(|| Error::field("wires", format_args!("there is no wire '{code}'")))?;
        let per_company = row.company_id.is_some();
        if per_company && row.company_id != company {
            return Err(Error::field(
                "wires",
                format_args!(
                    "the wire '{code}' is of one company: export with that company as company_id"
                ),
            ));
        }
        let bare = match (&suffix, per_company) {
            (Some(suffix), true) => code
                .strip_suffix(suffix.as_str())
                .unwrap_or(code)
                .to_owned(),
            _ => code.clone(),
        };
        let path = format!("wire {code}");
        refuse_secret(
            find_secret(&row.input, &format!("{path}.input"))
                .or_else(|| find_secret(&row.mapping, &format!("{path}.mapping")))
                .or_else(|| {
                    row.condition
                        .as_deref()
                        .filter(|c| secret_condition(c))
                        .map(|_| format!("{path}.condition"))
                }),
            input.include_literals,
        )?;
        let condition = text_without_ids(&row.condition, &format!("{path}.condition"))?;
        bundle.wires.push(BundleWire {
            code: bare,
            description: row.description,
            topic: row.topic,
            condition,
            command: row.command,
            input: match without_ids(&row.input, company, &path)? {
                Value::Object(map) => map,
                _ => Map::new(),
            },
            mapping: without_ids(&row.mapping, company, &path)?,
            active: row.active,
            per_company,
        });
    }

    // Schedules.
    if !input.schedules.is_empty() {
        ctx.actor.require_global(crate::scheduler::MANAGE)?;
    }
    for code in &input.schedules {
        let row: Option<ScheduleRow> = sqlx::query_as(
            "SELECT code, description, company_id, command, input, cron, time_zone, active
             FROM scheduled_command WHERE code = $1",
        )
        .bind(code)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let row = row.ok_or_else(|| {
            Error::field("schedules", format_args!("there is no schedule '{code}'"))
        })?;
        let per_company = row.company_id.is_some();
        if per_company && row.company_id != company {
            return Err(Error::field(
                "schedules",
                format_args!(
                    "the schedule '{code}' is of one company: export with that company as \
                     company_id"
                ),
            ));
        }
        let bare = match (&suffix, per_company) {
            (Some(suffix), true) => code
                .strip_suffix(suffix.as_str())
                .unwrap_or(code)
                .to_owned(),
            _ => code.clone(),
        };
        refuse_secret(
            find_secret(&row.input, &format!("schedule {code}.input")),
            input.include_literals,
        )?;
        let mut scheduled = match without_ids(&row.input, company, &format!("schedule {code}"))? {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        // The company is given to the schedule, not kept in its input.
        if per_company && scheduled.get("company_id") == Some(&json!(COMPANY)) {
            scheduled.remove("company_id");
        }
        bundle.schedules.push(BundleSchedule {
            code: bare,
            description: row.description,
            command: row.command,
            input: scheduled,
            cron: row.cron,
            time_zone: row.time_zone,
            active: row.active,
            per_company,
        });
    }

    // Policy rules of the points named: for all companies, and of the
    // company given.
    if !input.policy_points.is_empty() {
        ctx.actor.require_global("policy_rule:read")?;
    }
    let rules: Vec<RuleRow> = sqlx::query_as(
        "SELECT id, company_id, point, effect, condition, value, message, priority, active,
             approver_role_id, approver_permission, approvals_needed, approval_days
         FROM policy_rule
         WHERE point = ANY($1) AND (company_id IS NULL OR company_id = $2)
         ORDER BY point, priority, created_at",
    )
    .bind(&input.policy_points)
    .bind(company)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for row in rules {
        let approver_role = match row.approver_role_id {
            Some(id) => Some(role_name(ctx, id).await?),
            None => None,
        };
        let path = format!("policy rule {} {}", row.point, row.effect);
        refuse_secret(
            [&row.condition, &row.value]
                .into_iter()
                .flatten()
                .any(|text| secret_condition(text))
                .then(|| path.clone()),
            input.include_literals,
        )?;
        let condition = text_without_ids(&row.condition, &format!("{path} condition"))?;
        let value = text_without_ids(&row.value, &format!("{path} value"))?;
        let message = text_without_ids(&row.message, &format!("{path} message"))?;
        bundle.policy_rules.push(BundleRule {
            point: row.point,
            effect: row.effect,
            condition,
            value,
            message,
            priority: row.priority,
            active: row.active,
            approver_role,
            approver_permission: row.approver_permission,
            approvals_needed: row.approvals_needed,
            approval_days: row.approval_days,
            per_company: row.company_id.is_some(),
        });
    }
    Ok(bundle)
}

#[derive(sqlx::FromRow)]
struct WireRow {
    code: String,
    description: Option<String>,
    company_id: Option<Uuid>,
    topic: String,
    condition: Option<String>,
    command: String,
    input: Value,
    mapping: Value,
    active: bool,
}

#[derive(sqlx::FromRow)]
struct ScheduleRow {
    code: String,
    description: Option<String>,
    company_id: Option<Uuid>,
    command: String,
    input: Value,
    cron: String,
    time_zone: String,
    active: bool,
}

#[derive(sqlx::FromRow)]
struct RuleRow {
    id: Uuid,
    company_id: Option<Uuid>,
    point: String,
    effect: String,
    condition: Option<String>,
    value: Option<String>,
    message: Option<String>,
    priority: i32,
    active: bool,
    approver_role_id: Option<Uuid>,
    approver_permission: Option<String>,
    approvals_needed: i32,
    approval_days: i32,
}

// -------------------------------------------------------------------- plan

/// What applying a bundle does to one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// It is not there yet and is added.
    Add,
    /// It is there and differs: it is changed to the bundle's.
    Change,
    /// It is there as the bundle has it: nothing is done.
    Same,
}

/// One item of a plan.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PlanItem {
    /// record_type, custom_field, saved_view, wire, policy_rule, schedule
    /// or number_series.
    pub kind: String,
    /// What it is known by: a type's name, `resource.field`, a code.
    pub key: String,
    pub action: Action,
    /// For a change: what differs, such as `label` or `fields.severity`.
    pub changes: Vec<String>,
}

/// What applying a bundle would do.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Plan {
    pub name: String,
    pub version: String,
    /// The company it would be applied to.
    pub company_id: Option<Uuid>,
    pub items: Vec<PlanItem>,
    pub adds: usize,
    pub changes: usize,
    pub same: usize,
    /// What `bundle.apply` takes to apply exactly this plan.
    pub digest: String,
}

/// How an item is applied.
enum Step {
    None,
    RecordType(Box<Definition>),
    Command(&'static str, Value),
    Series(Uuid, String),
}

struct Planned {
    item: PlanItem,
    step: Step,
}

fn planned(kind: &str, key: String, changes: Option<Vec<String>>, step: Step) -> Planned {
    let action = match &changes {
        None => Action::Add,
        Some(changes) if changes.is_empty() => Action::Same,
        Some(_) => Action::Change,
    };
    Planned {
        item: PlanItem {
            kind: kind.to_owned(),
            key,
            action,
            changes: changes.unwrap_or_default(),
        },
        step: if action == Action::Same {
            Step::None
        } else {
            step
        },
    }
}

fn check_format(bundle: &Bundle) -> Result<()> {
    if bundle.format != FORMAT {
        return Err(Error::field(
            "bundle",
            format_args!("is not an {FORMAT} file"),
        ));
    }
    if bundle.format_version != FORMAT_VERSION {
        return Err(Error::field(
            "bundle",
            format_args!(
                "is of format version {}; this server reads version {FORMAT_VERSION}",
                bundle.format_version
            ),
        ));
    }
    if !valid_name(&bundle.name) {
        return Err(Error::field(
            "bundle",
            "has a name that is not lower case letters, digits and '_ . -'",
        ));
    }
    if bundle.version.trim().is_empty() {
        return Err(Error::field("bundle", "has no version"));
    }
    Ok(())
}

/// Work out what applying a bundle to `company` would do, as `run_as` for
/// its wires and schedules.
async fn plan(
    ctx: &mut Ctx<'_>,
    bundle: &Bundle,
    company: Option<Uuid>,
    run_as: Uuid,
) -> Result<Vec<Planned>> {
    check_format(bundle)?;
    let mut out = vec![];
    let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;

    for wanted in &bundle.record_types {
        let wanted = clean_definition(wanted);
        let current = match record_type::is_type_name(&wanted.name) {
            true => record_type::load(&mut *ctx.conn, &wanted.name).await?,
            false => None,
        };
        let changes = match current {
            None => None,
            Some(ty) => {
                // Only the fields the bundle names: others the target added
                // stay as they are.
                let fields: Vec<Arc<FieldDef>> = defs
                    .all()
                    .iter()
                    .filter(|d| d.resource == ty.name && d.collection.is_none())
                    .cloned()
                    .collect();
                let mut have = ty.definition(&[]);
                have.fields = vec![];
                let mut want = wanted.clone();
                want.fields = vec![];
                let mut changes = differences(&to_value(&have)?, &to_value(&want)?);
                for field in &wanted.fields {
                    let same = fields
                        .iter()
                        .find(|d| d.name == field.name)
                        .is_some_and(|d| !d.hidden && FieldSpec::of(d) == *field);
                    if !same {
                        changes.push(format!("fields.{}", field.name));
                    }
                }
                Some(changes)
            }
        };
        out.push(planned(
            "record_type",
            wanted.name.clone(),
            changes,
            Step::RecordType(Box::new(wanted)),
        ));
    }

    for wanted in &bundle.custom_fields {
        let field = clean_field(&wanted.field);
        let key = format!("{}.{}", wanted.resource, field.name);
        let current = defs.all().iter().find(|d| {
            d.resource == wanted.resource
                && d.collection == wanted.collection
                && d.name == field.name
        });
        let (changes, step) = match current {
            None => {
                let mut input = to_value(&field)?;
                input["resource"] = json!(wanted.resource);
                if let Some(collection) = &wanted.collection {
                    input["collection"] = json!(collection);
                }
                (None, Step::Command("custom_field.create", input))
            }
            Some(def) => {
                if def.kind != field.kind {
                    return Err(Error::validation(format!(
                        "the custom field {key} is a {} here and a {} in the bundle; a field's \
                         kind does not change",
                        def.kind.as_str(),
                        field.kind.as_str()
                    )));
                }
                let mut changes = differences(&to_value(&FieldSpec::of(def))?, &to_value(&field)?);
                if def.hidden {
                    changes.push("hidden".to_owned());
                }
                let text = |v: &Option<String>| json!(v.clone().unwrap_or_default());
                let input = json!({
                    "id": def.id, "label": field.label, "settings": field.settings,
                    "required": field.required, "default": field.default,
                    "help": text(&field.help), "validation": text(&field.validation),
                    "validation_message": text(&field.validation_message),
                    "read_permission": text(&field.read_permission),
                    "write_permission": text(&field.write_permission),
                    "indexed": field.indexed, "position": field.position, "hidden": false,
                });
                (Some(changes), Step::Command("custom_field.update", input))
            }
        };
        out.push(planned("custom_field", key, changes, step));
    }

    for wanted in &bundle.saved_views {
        let key = format!("{}/{}", wanted.resource, wanted.name);
        let mut shared = vec![];
        for role in &wanted.shared_with_roles {
            shared.push(role_id(ctx, role).await?);
        }
        let row: Option<(Uuid, String, Value, Vec<Uuid>)> = sqlx::query_as(
            "SELECT id, view_type, definition, shared_with FROM saved_view
             WHERE owner_id = $1 AND resource = $2 AND name = $3",
        )
        .bind(ctx.actor.user_id)
        .bind(&wanted.resource)
        .bind(&wanted.name)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let definition: crate::saved_view::Definition =
            serde_json::from_value(with_company(&wanted.definition, company)?)
                .map_err(|error| Error::validation(format!("the saved view {key}: {error}")))?;
        let mut input = to_value(&definition)?;
        input["resource"] = json!(wanted.resource);
        input["name"] = json!(wanted.name);
        input["view_type"] = to_value(&wanted.view_type)?;
        input["shared_with_roles"] = json!(shared);
        let changes = match &row {
            None => None,
            Some((id, view_type, stored, roles)) => {
                input["id"] = json!(id);
                let mut changes = vec![];
                if to_value(&wanted.view_type)? != json!(view_type) {
                    changes.push("view_type".to_owned());
                }
                let stored: crate::saved_view::Definition =
                    serde_json::from_value(stored.clone()).unwrap_or_default();
                if to_value(&stored)? != to_value(&definition)? {
                    changes.push("definition".to_owned());
                }
                let (mut a, mut b) = (roles.clone(), shared.clone());
                a.sort();
                b.sort();
                if a != b {
                    changes.push("shared_with_roles".to_owned());
                }
                Some(changes)
            }
        };
        out.push(planned(
            "saved_view",
            key,
            changes,
            Step::Command("view.save", input),
        ));
    }

    for wanted in &bundle.wires {
        let code = installed_code(ctx, &wanted.code, wanted.per_company, company).await?;
        let input = with_company(&Value::Object(wanted.input.clone()), company)?;
        let mapping = with_company(&wanted.mapping, company)?;
        let wire_company = if wanted.per_company { company } else { None };
        let row: Option<(Uuid, WireRow)> = sqlx::query_as::<_, WireIdRow>(
            "SELECT id, code, description, company_id, topic, condition, command, input,
                 mapping, active
             FROM wire WHERE code = $1",
        )
        .bind(&code)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .map(WireIdRow::split);
        let mut body = json!({
            "code": code,
            "description": clean(&wanted.description),
            "topic": wanted.topic,
            "condition": clean(&wanted.condition),
            "command": wanted.command,
            "input": input,
            "mapping": if mapping.is_null() { json!({}) } else { mapping.clone() },
            "company_id": wire_company,
            "active": wanted.active,
        });
        let (changes, step) = match row {
            None => {
                body["run_as"] = json!(run_as);
                (None, Step::Command("wire.create", body))
            }
            Some((id, row)) => {
                let have = json!({
                    "code": row.code, "description": row.description, "topic": row.topic,
                    "condition": row.condition, "command": row.command, "input": row.input,
                    "mapping": row.mapping, "company_id": row.company_id, "active": row.active,
                });
                let changes = differences(&have, &body);
                let mut update = body.clone();
                update["id"] = json!(id);
                if update["condition"].is_null() {
                    update["condition"] = json!("");
                }
                if let Some(map) = update.as_object_mut() {
                    map.retain(|k, v| k == "condition" || !v.is_null());
                }
                (Some(changes), Step::Command("wire.update", update))
            }
        };
        out.push(planned("wire", code, changes, step));
    }

    for wanted in &bundle.policy_rules {
        let rule_company = if wanted.per_company {
            Some(company.ok_or_else(|| {
                Error::field(
                    "company_id",
                    "is required: the bundle has policy rules of one company",
                )
            })?)
        } else {
            None
        };
        let approver = match &wanted.approver_role {
            Some(name) => Some(role_id(ctx, name).await?),
            None => None,
        };
        let condition = clean(&wanted.condition);
        let key = format!(
            "{} {} {}",
            wanted.point,
            wanted.effect,
            condition.as_deref().unwrap_or("always")
        );
        let row: Option<RuleRow> = sqlx::query_as(
            "SELECT id, company_id, point, effect, condition, value, message, priority, active,
                 approver_role_id, approver_permission, approvals_needed, approval_days
             FROM policy_rule
             WHERE point = $1 AND effect = $2 AND coalesce(condition, '') = coalesce($3, '')
               AND company_id IS NOT DISTINCT FROM $4
             ORDER BY created_at LIMIT 1",
        )
        .bind(&wanted.point)
        .bind(&wanted.effect)
        .bind(&condition)
        .bind(rule_company)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let mut data = json!({
            "point": wanted.point,
            "effect": wanted.effect,
            "condition": condition,
            "value": clean(&wanted.value),
            "message": clean(&wanted.message),
            "priority": wanted.priority,
            "active": wanted.active,
            "approver_role_id": approver,
            "approver_permission": clean(&wanted.approver_permission),
            "approvals_needed": wanted.approvals_needed,
            "approval_days": wanted.approval_days,
        });
        let (changes, step) = match row {
            None => {
                if let Some(company) = rule_company {
                    data["company_id"] = json!(company);
                }
                (
                    None,
                    Step::Command(
                        "entity.create",
                        json!({ "entity": "policy_rule", "data": data }),
                    ),
                )
            }
            Some(row) => {
                let have = json!({
                    "point": row.point, "effect": row.effect, "condition": row.condition,
                    "value": row.value, "message": row.message, "priority": row.priority,
                    "active": row.active, "approver_role_id": row.approver_role_id,
                    "approver_permission": row.approver_permission,
                    "approvals_needed": row.approvals_needed, "approval_days": row.approval_days,
                });
                let changes = differences(&have, &data);
                (
                    Some(changes),
                    Step::Command(
                        "entity.update",
                        json!({ "entity": "policy_rule", "id": row.id, "data": data }),
                    ),
                )
            }
        };
        out.push(planned("policy_rule", key, changes, step));
    }

    for wanted in &bundle.schedules {
        let code = installed_code(ctx, &wanted.code, wanted.per_company, company).await?;
        let schedule_company = if wanted.per_company { company } else { None };
        let mut input = with_company(&Value::Object(wanted.input.clone()), company)?;
        let row: Option<(Uuid, ScheduleRow)> = sqlx::query_as::<_, ScheduleIdRow>(
            "SELECT id, code, description, company_id, command, input, cron, time_zone, active
             FROM scheduled_command WHERE code = $1",
        )
        .bind(&code)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .map(ScheduleIdRow::split);
        if let (Some(company), Some(map)) = (schedule_company, input.as_object_mut()) {
            map.insert("company_id".into(), json!(company));
        }
        let body = json!({
            "code": code,
            "description": clean(&wanted.description),
            "command": wanted.command,
            "input": input,
            "cron": wanted.cron.trim(),
            "time_zone": wanted.time_zone.trim(),
            "company_id": schedule_company,
            "active": wanted.active,
        });
        let (changes, step) = match row {
            None => {
                let mut body = body.clone();
                body["run_as"] = json!(run_as);
                (None, Step::Command("schedule.create", body))
            }
            Some((id, row)) => {
                let have = json!({
                    "code": row.code, "description": row.description, "command": row.command,
                    "input": row.input, "cron": row.cron, "time_zone": row.time_zone,
                    "company_id": row.company_id, "active": row.active,
                });
                let changes = differences(&have, &body);
                let mut update = body.clone();
                update["id"] = json!(id);
                if let Some(map) = update.as_object_mut() {
                    map.retain(|_, v| !v.is_null());
                }
                (Some(changes), Step::Command("schedule.update", update))
            }
        };
        out.push(planned("schedule", code, changes, step));
    }

    for wanted in &bundle.number_series {
        let prefix = wanted.prefix.trim().to_owned();
        let Some(company) = company else {
            // Series are kept per company: nothing to reserve without one.
            out.push(planned("number_series", prefix, Some(vec![]), Step::None));
            continue;
        };
        let series = format!("{prefix}-{}", Utc::now().year());
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM number_series WHERE company_id = $1 AND series = $2)",
        )
        .bind(company)
        .bind(&series)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let changes = exists.then(Vec::new);
        out.push(planned(
            "number_series",
            prefix,
            changes,
            Step::Series(company, series),
        ));
    }
    Ok(out)
}

#[derive(sqlx::FromRow)]
struct WireIdRow {
    id: Uuid,
    #[sqlx(flatten)]
    row: WireRow,
}

impl WireIdRow {
    fn split(self) -> (Uuid, WireRow) {
        (self.id, self.row)
    }
}

#[derive(sqlx::FromRow)]
struct ScheduleIdRow {
    id: Uuid,
    #[sqlx(flatten)]
    row: ScheduleRow,
}

impl ScheduleIdRow {
    fn split(self) -> (Uuid, ScheduleRow) {
        (self.id, self.row)
    }
}

/// The plan as callers see it, with the digest of the bundle and of what
/// it would do where.
fn summarize(bundle: &Bundle, company: Option<Uuid>, planned: &[Planned]) -> Result<Plan> {
    let items: Vec<PlanItem> = planned.iter().map(|p| p.item.clone()).collect();
    let count = |action: Action| items.iter().filter(|i| i.action == action).count();
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(bundle).map_err(Error::internal)?);
    hasher.update(serde_json::to_vec(&company).map_err(Error::internal)?);
    hasher.update(serde_json::to_vec(&items).map_err(Error::internal)?);
    Ok(Plan {
        name: bundle.name.clone(),
        version: bundle.version.clone(),
        company_id: company,
        adds: count(Action::Add),
        changes: count(Action::Change),
        same: count(Action::Same),
        items,
        digest: format!("{:x}", hasher.finalize()),
    })
}

// --------------------------------------------------------- preview, apply

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PreviewInput {
    /// The bundle, as bundle.export wrote it.
    bundle: Bundle,
    /// The company to apply it to: its definitions of one company (wires,
    /// schedules, policy rules, number series) are for this company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The user its wires and schedules run as: you when omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
}

struct Preview;

#[async_trait]
impl Command for Preview {
    type Input = PreviewInput;
    type Output = Plan;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "bundle.preview",
            "Say what applying a bundle would do, item by item: add, change (with what \
             differs) or leave as it is. Changes nothing. Its digest is what bundle.apply takes \
             to apply exactly this plan. Takes bundle:manage.",
        )
        .permission(MANAGE)
        .label("Preview bundle")
        .resource("bundle")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PreviewInput) -> Result<Plan> {
        ctx.actor.require_global(MANAGE)?;
        if let Some(company) = input.company_id {
            ctx.actor.require(MANAGE, company)?;
        }
        let run_as = input.run_as.unwrap_or(ctx.actor.user_id);
        let planned = plan(ctx, &input.bundle, input.company_id, run_as).await?;
        summarize(&input.bundle, input.company_id, &planned)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ApplyInput {
    /// The bundle, as bundle.export wrote it.
    bundle: Bundle,
    /// The company to apply it to, as previewed.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The user its wires and schedules run as, as previewed: you when
    /// omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
    /// The digest bundle.preview gave: the plan applied must be the one
    /// that was looked at.
    digest: String,
}

/// What applying did.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Applied {
    #[serde(flatten)]
    pub plan: Plan,
    /// The record of this application; null when nothing changed.
    pub applied_id: Option<Uuid>,
}

struct Apply;

#[async_trait]
impl Command for Apply {
    type Input = ApplyInput;
    type Output = Applied;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "bundle.apply",
            "Apply a bundle exactly as bundle.preview showed it (give its digest): add what is \
             missing, change what differs, leave what matches; nothing is removed. Every item \
             goes through its own command's checks, as you, all in one transaction. Applying \
             the same bundle again changes nothing. Asks the policy point bundle.apply, which \
             can require approval. Takes bundle:manage and the right to manage each kind of \
             item.",
        )
        .permission(MANAGE)
        .label("Apply bundle")
        .resource("bundle")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ApplyInput) -> Result<Applied> {
        ctx.actor.require_global(MANAGE)?;
        if let Some(company) = input.company_id {
            ctx.actor.require(MANAGE, company)?;
        }
        let run_as = input.run_as.unwrap_or(ctx.actor.user_id);
        let company = input.company_id;
        let planned = plan(ctx, &input.bundle, company, run_as).await?;
        let summary = summarize(&input.bundle, company, &planned)?;
        if summary.digest != input.digest.trim() {
            return Err(Error::stale(
                "the bundle, or what it would change here, is not what was previewed; preview \
                 it again",
            )
            .with_field("digest"));
        }
        if summary.adds + summary.changes == 0 {
            ctx.no_change();
            return Ok(Applied {
                plan: summary,
                applied_id: None,
            });
        }
        let decided = ctx
            .decide(
                APPLY,
                company.unwrap_or(Uuid::nil()),
                json!({
                    "name": summary.name,
                    "version": summary.version,
                    "adds": summary.adds,
                    "changes": summary.changes,
                }),
            )
            .await;
        // An approval is asked in a company; without one there is nobody
        // to ask it of.
        if company.is_none() && ctx.approval.lock().needed.iter().any(|n| n.point == APPLY) {
            return Err(Error::field(
                "company_id",
                "is required: a policy rule asks for approval to apply this bundle, and \
                 approvals are asked in a company",
            ));
        }
        decided?;
        // Record types first, bare, so that their fields can link to one
        // another whatever their order; then each in full.
        let new_types: Vec<&Definition> = planned
            .iter()
            .filter(|p| p.item.action == Action::Add)
            .filter_map(|p| match &p.step {
                Step::RecordType(definition) => Some(&**definition),
                _ => None,
            })
            .collect();
        if !planned
            .iter()
            .all(|p| !matches!(p.step, Step::RecordType(_)))
        {
            ctx.actor.require_global(record_type::MANAGE)?;
        }
        for definition in new_types {
            let bare = Definition {
                fields: vec![],
                display_fields: vec![],
                search_fields: vec![],
                unique: vec![],
                ..definition.clone()
            };
            record_type::upsert(ctx, &bare, &[], Some(true)).await?;
        }
        for item in &planned {
            let at = |error: Error| match error {
                Error::Validation(message) => Error::validation(format!(
                    "{} {}: {}",
                    item.item.kind, item.item.key, message.text
                )),
                other => other,
            };
            match &item.step {
                Step::None => {}
                Step::RecordType(definition) => {
                    record_type::upsert(ctx, definition, &[], None)
                        .await
                        .map_err(at)?;
                }
                Step::Command(name, input) => {
                    run(ctx, name, input.clone()).await.map_err(at)?;
                }
                Step::Series(company, series) => {
                    sqlx::query(
                        "INSERT INTO number_series (company_id, series, last_value)
                         VALUES ($1, $2, 0) ON CONFLICT DO NOTHING",
                    )
                    .bind(company)
                    .bind(series)
                    .execute(&mut *ctx.conn)
                    .await?;
                }
            }
        }
        // A command run inside may have said it changed nothing.
        ctx.changed = true;
        let id = new_id();
        sqlx::query(
            "INSERT INTO bundle_applied (id, name, version, company_id, digest, summary,
                 applied_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(&summary.name)
        .bind(&summary.version)
        .bind(company)
        .bind(&summary.digest)
        .bind(json!({ "adds": summary.adds, "changes": summary.changes, "same": summary.same }))
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(Applied {
            plan: summary,
            applied_id: Some(id),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_company_id_travels_as_a_placeholder_and_no_other_id_does() {
        let company = Uuid::new_v4();
        let input = json!({ "company_id": company.to_string(), "kind": "x" });
        let out = without_ids(&input, Some(company), "wire").unwrap();
        assert_eq!(out, json!({ "company_id": COMPANY, "kind": "x" }));
        let other = Uuid::new_v4();
        assert_eq!(
            with_company(&out, Some(other)).unwrap(),
            json!({ "company_id": other.to_string(), "kind": "x" })
        );
        let stray = json!({ "account_id": Uuid::new_v4().to_string() });
        assert!(without_ids(&stray, Some(company), "wire").is_err());
        assert!(with_company(&out, None).is_err());
    }

    #[test]
    fn ids_inside_text_do_not_travel() {
        let condition = json!("record.custom.site == '0b7e2c1a-5d3f-4e8b-9a6c-1f2e3d4c5b6a'");
        assert!(without_ids(&condition, None, "view").is_err());
        assert!(!embeds_id("record.custom.site == 'north'"));
        assert!(
            text_without_ids(
                &Some("facts.id == '0b7e2c1a-5d3f-4e8b-9a6c-1f2e3d4c5b6a'".into()),
                "rule"
            )
            .is_err()
        );
    }

    #[test]
    fn what_looks_like_a_secret_is_found() {
        assert!(secret_key("api_key") && secret_key("X-Auth-Token") && secret_key("Password"));
        assert!(!secret_key("company_id") && !secret_key("title"));
        assert!(secret_text("https://user:pw@example.com/hook"));
        assert!(secret_text("Bearer abc"));
        assert!(!secret_text("https://example.com/a@b"));
        assert_eq!(
            find_secret(&json!({"headers": {"Authorization": "x"}}), "wire w.input"),
            Some("wire w.input.headers.Authorization".into())
        );
        assert_eq!(
            find_secret(&json!({"token": null, "title": "a"}), "w"),
            None
        );
        assert!(secret_condition("event.payload.api_token == 'abc'"));
        assert!(!secret_condition("facts.type == 'x_quality.complaint'"));
        assert!(refuse_secret(Some("w".into()), true).is_ok());
        assert!(refuse_secret(Some("w".into()), false).is_err());
    }

    #[test]
    fn differences_name_the_keys_that_differ() {
        let a = json!({ "a": 1, "b": 2, "c": null });
        let b = json!({ "a": 1, "b": 3, "d": 4 });
        assert_eq!(differences(&a, &b), vec!["b", "d"]);
    }

    #[test]
    fn company_codes_become_part_of_a_code() {
        assert_eq!(slug("ACME Inc"), "acme-inc");
        assert_eq!(slug("de_01"), "de_01");
    }
}
