//! Bundles: a set of definitions in one versioned JSON file, exported from
//! one installation or company and applied to another (#15 layer 5, #11).
//!
//! A bundle holds definitions only, never data rows and never secrets:
//! record types (with their fields), custom fields of built-in entities
//! and document types, saved views, wires, policy rules, schedules,
//! number series, forms and role home pages. Everything in it names what it refers to by code or
//! name, never by id: a record type by its name, a role by its name, a
//! wire and a schedule by their code, a policy rule by its code where it
//! has one, a saved view by its list and name (whoever made it), a form by
//! its name, a home page by its role's name and the views its blocks
//! show by `<resource>/<name>`. The one id a definition may need,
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
//!
//! **Updates keep the company's changes.** Applying records, per item,
//! what the bundle installed (`bundle_item`: the item in the form items
//! are compared in, and its hash) and where the bundle is installed
//! (`bundle_install`). A later version compares three things: what was
//! installed, the item here now, and the new version's. An item nobody
//! changed here takes the new version; an item changed here (or taken
//! away) that the new version has otherwise is a `conflict`, kept as it
//! is here unless the apply's `choices` say `take_theirs` for it under
//! `<kind>:<key>`. The digest covers the choices.
//!
//! **Removing** (`bundle.preview_remove`, then `bundle.remove` with its
//! digest) takes away what the bundle installed and nobody changed since,
//! and never deletes data: a record type is archived (its records stay
//! readable, none is made or changed), a custom field hidden (its values
//! stay), wires, schedules and policy rules are turned off (their logs
//! stay), saved views are deleted. What was changed here is kept as the
//! company's own. Items of the whole installation stay while the bundle
//! is installed for another company. Number series are counters, which
//! are data: they stay.

use std::collections::{BTreeMap, HashMap};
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

/// The policy point asked before a bundle is removed.
pub const REMOVE: &str = "bundle.remove";

/// What a bundle file says it is.
pub const FORMAT: &str = "erpcraft.bundle";

/// The version of the format this server writes and reads.
pub const FORMAT_VERSION: u32 = 1;

/// How a bundle writes the id of the company it is applied to.
const COMPANY: &str = "$company";

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Export),
        command(Preview),
        command(Apply),
        command(PreviewRemove),
        command(Remove),
    ]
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
        .number(
            "conflicts",
            "How many items changed here since the bundle installed them it has otherwise",
        )
        .refusal("this bundle may not be applied"),
        crate::policy::PolicyPoint::new(
            REMOVE,
            "Asked before an installed bundle is removed. Unless configured otherwise it is \
             allowed. Removing never deletes data, but it archives record types, hides fields \
             and turns wires, schedules and policy rules off; a company that wants a second \
             person to agree sends it for approval. Asked for the company the bundle is removed \
             from.",
        )
        .text("name", "The bundle's name")
        .text("version", "The version installed")
        .number("removes", "How many items it takes away")
        .number("kept", "How many items it keeps")
        .refusal("this bundle may not be removed"),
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
    /// Forms, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forms: Vec<BundleForm>,
    /// Home pages of roles, by the role's name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub home_pages: Vec<BundleHome>,
}

/// A form that runs one command, by its name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleForm {
    /// The form's code, as `form.save` takes it.
    pub name: String,
    /// What it is called on screen.
    pub title: String,
    /// The one command it runs.
    pub command: String,
    /// Its fields, as `form.save` takes them.
    #[serde(default)]
    pub fields: Vec<Value>,
    /// Inputs sent as they are; `$company` stands for the company's id.
    #[serde(default)]
    pub fixed: Map<String, Value>,
    /// What the send button says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_label: Option<String>,
    /// The roles whose holders see it, by name; empty for everyone who may
    /// run its command.
    #[serde(default)]
    pub shared_with_roles: Vec<String>,
}

/// The home page of a role, by the role's name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleHome {
    /// The role whose holders see the page.
    pub role: String,
    /// What the page is called.
    pub title: String,
    /// The blocks, as `home.save` takes them, except that a block showing a
    /// saved view names it as `"view": "<resource>/<name>"` instead of by
    /// its id.
    pub blocks: Vec<Value>,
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
    /// table, board, calendar or gallery.
    pub view_type: crate::saved_view::ViewType,
    /// What it keeps of its list: columns, filters, where, sort, group_by,
    /// date_field, image_field.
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

/// A policy rule, by its code; one without a code by its point, effect
/// and condition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BundleRule {
    /// A stable name for the rule: what it is matched by, so that a new
    /// version that changes its condition updates it in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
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
    /// These forms, by name.
    #[serde(default)]
    forms: Vec<String>,
    /// The home pages of these roles, by the role's name. The saved views
    /// their blocks show are named by `<resource>/<name>`, and come with
    /// the bundle.
    #[serde(default)]
    home_pages: Vec<String>,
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
        forms: vec![],
        home_pages: vec![],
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
        let types: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM record_type WHERE namespace = $1 AND archived_at IS NULL
                 ORDER BY name",
        )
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
        "SELECT id, company_id, code, point, effect, condition, value, message, priority,
             active, approver_role_id, approver_permission, approvals_needed, approval_days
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
            code: row.code,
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

    // Forms, by name.
    if !input.forms.is_empty() {
        ctx.actor.require_global(crate::form::MANAGE)?;
    }
    for name in &input.forms {
        let row: Option<(String, String, Value, Vec<Uuid>)> = sqlx::query_as(
            "SELECT title, command, definition, shared_with FROM form_def WHERE name = $1",
        )
        .bind(name)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let (title, command, definition, shared) =
            row.ok_or_else(|| Error::field("forms", format_args!("there is no form '{name}'")))?;
        let path = format!("form {name}");
        refuse_secret(find_secret(&definition, &path), input.include_literals)?;
        let definition: crate::form::Definition =
            serde_json::from_value(without_ids(&definition, company, &path)?)
                .map_err(Error::internal)?;
        let mut roles = vec![];
        for id in shared {
            roles.push(role_name(ctx, id).await?);
        }
        roles.sort();
        bundle.forms.push(BundleForm {
            name: name.clone(),
            title,
            command,
            fields: definition
                .fields
                .iter()
                .map(to_value)
                .collect::<Result<_>>()?,
            fixed: definition.fixed,
            submit_label: definition.submit_label,
            shared_with_roles: roles,
        });
    }

    // Home pages, by role, with the views they show.
    if !input.home_pages.is_empty() {
        ctx.actor.require_global(crate::home::MANAGE)?;
    }
    for role in &input.home_pages {
        let row: Option<(String, Value)> = sqlx::query_as(
            "SELECT h.title, h.blocks FROM home_page h JOIN role r ON r.id = h.role_id
             WHERE r.name = $1",
        )
        .bind(role)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let (title, stored) = row.ok_or_else(|| {
            Error::field(
                "home_pages",
                format_args!("the role '{role}' has no home page"),
            )
        })?;
        let path = format!("home page {role}");
        refuse_secret(find_secret(&stored, &path), input.include_literals)?;
        // The views it shows travel with it.
        let ids: Vec<Uuid> = stored
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["view_id"].as_str().and_then(|t| Uuid::parse_str(t).ok()))
            .collect();
        let views: Vec<(String, String, String, Value, Vec<Uuid>)> = sqlx::query_as(
            "SELECT resource, name, view_type, definition, shared_with FROM saved_view
             WHERE id = ANY($1) ORDER BY resource, name",
        )
        .bind(&ids)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for (resource, name, view_type, definition, shared) in views {
            if bundle
                .saved_views
                .iter()
                .any(|v| v.resource == resource && v.name == name)
            {
                continue;
            }
            let mut roles = vec![];
            for id in shared {
                roles.push(role_name(ctx, id).await?);
            }
            roles.sort();
            let path = format!("saved view {resource}/{name}");
            bundle.saved_views.push(BundleView {
                definition: without_ids(&definition, company, &path)?,
                resource,
                name,
                view_type: serde_json::from_value(json!(view_type)).map_err(Error::internal)?,
                shared_with_roles: roles,
            });
        }
        let blocks = blocks_with_keys(ctx, &stored).await?;
        let blocks = blocks
            .iter()
            .map(|b| without_ids(b, company, &path))
            .collect::<Result<_>>()?;
        bundle.home_pages.push(BundleHome {
            role: role.clone(),
            title,
            blocks,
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
    code: Option<String>,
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
    /// It is there and differs: it is changed to the bundle's. Either the
    /// bundle never installed it, or nobody changed it here since it did.
    Change,
    /// It is there as the bundle has it: nothing is done.
    Same,
    /// It was changed here (or taken away) since the bundle installed it,
    /// and the bundle has it otherwise: kept as it is here unless the apply
    /// chooses `take_theirs` for it.
    Conflict,
}

/// What applying does with a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    /// Keep the item as it is here; the default.
    KeepMine,
    /// Make it the bundle's, undoing what was changed here.
    TakeTheirs,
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
    /// For a change or a conflict: what differs between the item here and
    /// the bundle's, such as `label` or `fields.severity`.
    pub changes: Vec<String>,
    /// For a conflict: what was changed here since the bundle installed
    /// it; `removed` when it is no longer here.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed_here: Vec<String>,
    /// For a conflict: what applying does with it, as `choices` says under
    /// `<kind>:<key>`; keep_mine when it says nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub choice: Option<Choice>,
}

/// What applying a bundle would do.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Plan {
    pub name: String,
    pub version: String,
    /// The company it would be applied to.
    pub company_id: Option<Uuid>,
    /// The version installed there now, if it is.
    pub installed_version: Option<String>,
    pub items: Vec<PlanItem>,
    pub adds: usize,
    pub changes: usize,
    pub same: usize,
    /// Items changed here since the bundle installed them, which the
    /// bundle has otherwise; each is kept unless chosen otherwise.
    pub conflicts: usize,
    /// What `bundle.apply` takes to apply exactly this plan, with these
    /// choices.
    pub digest: String,
}

/// How an item is applied.
enum Step {
    None,
    RecordType(Box<Definition>),
    Command(&'static str, Value),
    Series(Uuid, String),
    /// A saved view another person made, updated in place.
    View {
        id: Uuid,
        resource: String,
        view_type: crate::saved_view::ViewType,
        definition: Box<crate::saved_view::Definition>,
        shared: Vec<Uuid>,
    },
    /// A home page, its blocks' views named by `<resource>/<name>` until
    /// they are found, once the views the bundle adds are there.
    Home {
        role_id: Uuid,
        title: String,
        blocks: Vec<Value>,
    },
}

/// What is recorded of an item once applied: the bundle's version of it,
/// in the form items are compared in.
struct Track {
    company: Option<Uuid>,
    target: Option<Uuid>,
    /// The bundle's version of the item.
    installed: Value,
    /// What is recorded when nothing is written to the item: the item here
    /// for one that is the same, what was installed before for a conflict
    /// kept. An item written is read back after it is.
    record: Value,
}

struct Planned {
    item: PlanItem,
    step: Step,
    track: Option<Track>,
}

/// What a bundle recorded of one item it installed.
#[derive(Debug, Clone, sqlx::FromRow)]
struct ItemRow {
    kind: String,
    key: String,
    company_id: Option<Uuid>,
    target_id: Option<Uuid>,
    version: String,
    installed: Value,
    installed_hash: String,
    /// The bundle made the row, rather than taking over one already here;
    /// `None` for what was recorded before this was kept.
    created: Option<bool>,
}

/// The items a bundle recorded, for a company and for the installation.
async fn installed_items(
    ctx: &mut Ctx<'_>,
    name: &str,
    company: Option<Uuid>,
) -> Result<Vec<ItemRow>> {
    Ok(sqlx::query_as(
        "SELECT kind, key, company_id, target_id, version, installed, installed_hash, created
         FROM bundle_item
         WHERE bundle = $1 AND (company_id IS NULL OR company_id = $2)
         ORDER BY kind, key",
    )
    .bind(name)
    .bind(company)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

fn find_base<'a>(
    rows: &'a [ItemRow],
    kind: &str,
    key: &str,
    company: Option<Uuid>,
) -> Option<&'a ItemRow> {
    rows.iter()
        .find(|r| r.kind == kind && r.key == key && r.company_id == company)
}

/// A value with its keys in order, at every depth: what is hashed.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), sorted(&map[k])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// The hash of an item as it is compared.
fn hash(value: &Value) -> String {
    format!("{:x}", Sha256::digest(sorted(value).to_string().as_bytes()))
}

/// An item here, cut to what a bundle compares: of a record type, only
/// the fields the bundle's versions name; fields added here stay out.
fn project(kind: &str, have: Value, keep: &[&Value]) -> Value {
    if kind != "record_type" {
        return have;
    }
    let Value::Object(map) = have else {
        return have;
    };
    Value::Object(
        map.into_iter()
            .filter(|(k, _)| {
                !k.starts_with("fields.") || keep.iter().any(|v| v.get(k.as_str()).is_some())
            })
            .collect(),
    )
}

/// The key a choice names an item by: `<kind>:<key>`.
fn choice_key(kind: &str, key: &str) -> String {
    format!("{kind}:{key}")
}

/// Decide what applying does to one item: compare the item here (`have`),
/// the bundle's (`want`) and what the bundle installed (`base`).
#[allow(clippy::too_many_arguments)]
fn decide(
    kind: &str,
    key: String,
    have: Option<Value>,
    want: Value,
    base: Option<&ItemRow>,
    choices: &BTreeMap<String, Choice>,
    step: Step,
    target: Option<Uuid>,
    company: Option<Uuid>,
    before: Before,
) -> Planned {
    let mut keep: Vec<&Value> = vec![&want];
    if let Some(base) = base {
        keep.push(&base.installed);
    }
    let have = have.map(|h| project(kind, h, &keep));
    let (action, changes, changed_here) = match (&have, base) {
        (None, None) => (Action::Add, vec![], vec![]),
        (Some(have), None) => {
            let changes = differences(have, &want);
            if changes.is_empty() {
                (Action::Same, changes, vec![])
            } else if before.of(company) {
                // Applied here before with nothing recorded of this item
                // (an install from before items were recorded, or an item
                // made here that a later version also has): whether it was
                // changed here cannot be told, so it is kept unless chosen
                // otherwise.
                (Action::Conflict, changes, vec![UNRECORDED.to_owned()])
            } else {
                (Action::Change, changes, vec![])
            }
        }
        (None, Some(_)) => (Action::Conflict, vec![], vec!["removed".to_owned()]),
        (Some(have), Some(base)) => {
            let changes = differences(have, &want);
            let here = differences(&base.installed, have);
            if changes.is_empty() {
                (Action::Same, changes, vec![])
            } else if here.is_empty() {
                (Action::Change, changes, vec![])
            } else {
                (Action::Conflict, changes, here)
            }
        }
    };
    let choice = (action == Action::Conflict).then(|| {
        choices
            .get(&choice_key(kind, &key))
            .copied()
            .unwrap_or(Choice::KeepMine)
    });
    let runs = match action {
        Action::Add | Action::Change => true,
        Action::Same => false,
        Action::Conflict => choice == Some(Choice::TakeTheirs),
    };
    Planned {
        item: PlanItem {
            kind: kind.to_owned(),
            key,
            action,
            changes,
            changed_here,
            choice,
        },
        step: if runs { step } else { Step::None },
        track: Some(Track {
            company,
            target,
            // A conflict kept keeps what was installed as the base the
            // company's changes are told from.
            record: match (&have, action, base) {
                (Some(have), Action::Same, _) => project(kind, have.clone(), &[&want]),
                (_, Action::Conflict, Some(base)) => base.installed.clone(),
                _ => want.clone(),
            },
            installed: want,
        }),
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

// The forms items are compared in: one flat object per item, the same
// for the item here, the bundle's and what a bundle installed.

/// A record type here: its definition without fields, whether it is
/// archived, and each field shown as `fields.<name>`.
fn type_value(ty: &record_type::RecordType, defs: &custom_field::Defs) -> Result<Value> {
    let mut value = to_value(&ty.definition(&[]))?;
    if let Value::Object(map) = &mut value {
        map.remove("fields");
        map.insert("archived".into(), json!(ty.archived_at.is_some()));
        for def in defs.shown(&ty.name, None) {
            map.insert(
                format!("fields.{}", def.name),
                to_value(&FieldSpec::of(&def))?,
            );
        }
    }
    Ok(value)
}

/// A record type as a bundle has it, in the same form.
fn wanted_type(definition: &Definition) -> Result<Value> {
    let mut value = to_value(definition)?;
    if let Value::Object(map) = &mut value {
        map.remove("fields");
        map.insert("archived".into(), json!(false));
        for field in &definition.fields {
            map.insert(format!("fields.{}", field.name), to_value(field)?);
        }
    }
    Ok(value)
}

fn field_value(spec: &FieldSpec, hidden: bool) -> Result<Value> {
    let mut value = to_value(spec)?;
    value["hidden"] = json!(hidden);
    Ok(value)
}

fn view_value(
    view_type: Value,
    definition: &crate::saved_view::Definition,
    roles: &[Uuid],
) -> Result<Value> {
    let mut roles = roles.to_vec();
    roles.sort();
    Ok(json!({
        "view_type": view_type,
        "definition": to_value(definition)?,
        "shared_with_roles": roles,
    }))
}

fn wire_value(row: &WireRow) -> Value {
    json!({
        "code": row.code, "description": row.description, "topic": row.topic,
        "condition": row.condition, "command": row.command, "input": row.input,
        "mapping": row.mapping, "company_id": row.company_id, "active": row.active,
    })
}

fn schedule_value(row: &ScheduleRow) -> Value {
    json!({
        "code": row.code, "description": row.description, "command": row.command,
        "input": row.input, "cron": row.cron, "time_zone": row.time_zone,
        "company_id": row.company_id, "active": row.active,
    })
}

fn rule_value(row: &RuleRow) -> Value {
    json!({
        "code": row.code,
        "point": row.point, "effect": row.effect, "condition": row.condition,
        "value": row.value, "message": row.message, "priority": row.priority,
        "active": row.active, "approver_role_id": row.approver_role_id,
        "approver_permission": row.approver_permission,
        "approvals_needed": row.approvals_needed, "approval_days": row.approval_days,
    })
}

const RULE_COLUMNS: &str =
    "id, company_id, code, point, effect, condition, value, message, priority,
    active, approver_role_id, approver_permission, approvals_needed, approval_days";

/// Work out what applying a bundle to `company` would do, as `run_as` for
/// its wires and schedules, with `choices` for its conflicts.
async fn plan(
    ctx: &mut Ctx<'_>,
    bundle: &Bundle,
    company: Option<Uuid>,
    run_as: Uuid,
    choices: &BTreeMap<String, Choice>,
) -> Result<Vec<Planned>> {
    check_format(bundle)?;
    let mut out = vec![];
    let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
    let installed = installed_items(ctx, &bundle.name, company).await?;
    let before = applied_before(ctx, &bundle.name, company).await?;

    for wanted in &bundle.record_types {
        let wanted = clean_definition(wanted);
        let current = match record_type::is_type_name(&wanted.name) {
            true => record_type::load(&mut *ctx.conn, &wanted.name).await?,
            false => None,
        };
        let (have, target) = match &current {
            Some(ty) => (Some(type_value(ty, &defs)?), Some(ty.id)),
            None => (None, None),
        };
        let base = find_base(&installed, "record_type", &wanted.name, None);
        out.push(decide(
            "record_type",
            wanted.name.clone(),
            have,
            wanted_type(&wanted)?,
            base,
            choices,
            Step::RecordType(Box::new(wanted)),
            target,
            None,
            before,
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
        let (have, step, target) = match current {
            None => {
                let mut input = to_value(&field)?;
                input["resource"] = json!(wanted.resource);
                if let Some(collection) = &wanted.collection {
                    input["collection"] = json!(collection);
                }
                (None, Step::Command("custom_field.create", input), None)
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
                (
                    Some(field_value(&FieldSpec::of(def), def.hidden)?),
                    Step::Command("custom_field.update", input),
                    Some(def.id),
                )
            }
        };
        let base = find_base(&installed, "custom_field", &key, None);
        out.push(decide(
            "custom_field",
            key,
            have,
            field_value(&field, false)?,
            base,
            choices,
            step,
            target,
            None,
            before,
        ));
    }

    for wanted in &bundle.saved_views {
        let key = format!("{}/{}", wanted.resource, wanted.name);
        let mut shared = vec![];
        for role in &wanted.shared_with_roles {
            shared.push(role_id(ctx, role).await?);
        }
        // The view the bundle installed, whoever installed it; else the
        // caller's own of that list and name. Never another person's view,
        // shared or not: the bundle makes its own beside it.
        let base_view = find_base(&installed, "saved_view", &key, None).and_then(|b| b.target_id);
        let row: Option<(Uuid, Uuid, String, Value, Vec<Uuid>)> = sqlx::query_as(
            "SELECT id, owner_id, view_type, definition, shared_with FROM saved_view
             WHERE resource = $2 AND name = $3 AND (id = $4 OR owner_id = $1)
             ORDER BY id = $4 DESC, created_at
             LIMIT 1",
        )
        .bind(ctx.actor.user_id)
        .bind(&wanted.resource)
        .bind(&wanted.name)
        .bind(base_view.unwrap_or(Uuid::nil()))
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let definition: crate::saved_view::Definition =
            serde_json::from_value(with_company(&wanted.definition, company)?)
                .map_err(|error| Error::validation(format!("the saved view {key}: {error}")))?;
        // As view.save will keep it, where it can be told now (a view of a
        // type the bundle adds cannot, until the type is there).
        let mut kept = definition.clone();
        let definition = match crate::saved_view::check(
            ctx,
            &wanted.resource,
            wanted.view_type,
            &mut kept,
        )
        .await
        {
            Ok(()) => kept,
            Err(_) => definition,
        };
        let mut input = to_value(&definition)?;
        input["resource"] = json!(wanted.resource);
        input["name"] = json!(wanted.name);
        input["view_type"] = to_value(&wanted.view_type)?;
        input["shared_with_roles"] = json!(shared);
        let (have, target, step) = match &row {
            None => (None, None, Step::Command("view.save", input)),
            Some((id, owner, view_type, stored, roles)) => {
                let stored: crate::saved_view::Definition =
                    serde_json::from_value(stored.clone()).unwrap_or_default();
                let step = if *owner == ctx.actor.user_id {
                    input["id"] = json!(id);
                    Step::Command("view.save", input)
                } else {
                    // Another person installed it: the bundle's manager
                    // updates it in place, checked as view.save checks.
                    Step::View {
                        id: *id,
                        resource: wanted.resource.clone(),
                        view_type: wanted.view_type,
                        definition: Box::new(definition.clone()),
                        shared: shared.clone(),
                    }
                };
                (
                    Some(view_value(json!(view_type), &stored, roles)?),
                    Some(*id),
                    step,
                )
            }
        };
        let want = view_value(to_value(&wanted.view_type)?, &definition, &shared)?;
        let base = find_base(&installed, "saved_view", &key, None);
        out.push(decide(
            "saved_view",
            key,
            have,
            want,
            base,
            choices,
            step,
            target,
            None,
            before,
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
        let body = json!({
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
        let (have, step, target) = match row {
            None => {
                let mut create = body.clone();
                create["run_as"] = json!(run_as);
                (None, Step::Command("wire.create", create), None)
            }
            Some((id, row)) => {
                let mut update = body.clone();
                update["id"] = json!(id);
                if update["condition"].is_null() {
                    update["condition"] = json!("");
                }
                if let Some(map) = update.as_object_mut() {
                    map.retain(|k, v| k == "condition" || !v.is_null());
                }
                (
                    Some(wire_value(&row)),
                    Step::Command("wire.update", update),
                    Some(id),
                )
            }
        };
        let base = find_base(&installed, "wire", &code, wire_company);
        out.push(decide(
            "wire",
            code,
            have,
            body,
            base,
            choices,
            step,
            target,
            wire_company,
            before,
        ));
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
        let code = clean(&wanted.code);
        // A rule with a code is known by it, whatever its condition.
        let key = match &code {
            Some(code) => code.clone(),
            None => format!(
                "{} {} {}",
                wanted.point,
                wanted.effect,
                condition.as_deref().unwrap_or("always")
            ),
        };
        let base = find_base(&installed, "policy_rule", &key, rule_company);
        // The rule the bundle installed, by its id, however it was changed
        // here since; else one that matches.
        let mut row: Option<RuleRow> = match base.and_then(|b| b.target_id) {
            Some(id) => {
                sqlx::query_as(&format!(
                    "SELECT {RULE_COLUMNS} FROM policy_rule WHERE id = $1"
                ))
                .bind(id)
                .fetch_optional(&mut *ctx.conn)
                .await?
            }
            None => None,
        };
        if row.is_none()
            && let Some(code) = &code
        {
            row = sqlx::query_as(&format!(
                "SELECT {RULE_COLUMNS} FROM policy_rule
                 WHERE code = $1 AND company_id IS NOT DISTINCT FROM $2"
            ))
            .bind(code)
            .bind(rule_company)
            .fetch_optional(&mut *ctx.conn)
            .await?;
        }
        if row.is_none() {
            // A rule without a code that matches takes the bundle's code.
            row = sqlx::query_as(&format!(
                "SELECT {RULE_COLUMNS} FROM policy_rule
                 WHERE point = $1 AND effect = $2 AND coalesce(condition, '') = coalesce($3, '')
                   AND company_id IS NOT DISTINCT FROM $4
                   AND (code IS NULL OR code IS NOT DISTINCT FROM $5)
                 ORDER BY created_at LIMIT 1"
            ))
            .bind(&wanted.point)
            .bind(&wanted.effect)
            .bind(&condition)
            .bind(rule_company)
            .bind(&code)
            .fetch_optional(&mut *ctx.conn)
            .await?;
        }
        let mut data = json!({
            "code": code,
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
        let want = data.clone();
        let (have, step, target) = match row {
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
                    None,
                )
            }
            Some(row) => (
                Some(rule_value(&row)),
                Step::Command(
                    "entity.update",
                    json!({ "entity": "policy_rule", "id": row.id, "data": data }),
                ),
                Some(row.id),
            ),
        };
        out.push(decide(
            "policy_rule",
            key,
            have,
            want,
            base,
            choices,
            step,
            target,
            rule_company,
            before,
        ));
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
        let (have, step, target) = match row {
            None => {
                let mut create = body.clone();
                create["run_as"] = json!(run_as);
                (None, Step::Command("schedule.create", create), None)
            }
            Some((id, row)) => {
                let mut update = body.clone();
                update["id"] = json!(id);
                if let Some(map) = update.as_object_mut() {
                    map.retain(|_, v| !v.is_null());
                }
                (
                    Some(schedule_value(&row)),
                    Step::Command("schedule.update", update),
                    Some(id),
                )
            }
        };
        let base = find_base(&installed, "schedule", &code, schedule_company);
        out.push(decide(
            "schedule",
            code,
            have,
            body,
            base,
            choices,
            step,
            target,
            schedule_company,
            before,
        ));
    }

    for wanted in &bundle.number_series {
        let prefix = wanted.prefix.trim().to_owned();
        let same = |prefix: String, step: Step, exists: bool| Planned {
            item: PlanItem {
                kind: "number_series".to_owned(),
                key: prefix,
                action: if exists { Action::Same } else { Action::Add },
                changes: vec![],
                changed_here: vec![],
                choice: None,
            },
            step: if exists { Step::None } else { step },
            // A series' counter is data: it is never taken away.
            track: None,
        };
        let Some(company) = company else {
            // Series are kept per company: nothing to reserve without one.
            out.push(same(prefix, Step::None, true));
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
        out.push(same(prefix, Step::Series(company, series), exists));
    }

    for wanted in &bundle.forms {
        let key = wanted.name.trim().to_owned();
        let mut shared = vec![];
        for role in &wanted.shared_with_roles {
            shared.push(role_id(ctx, role).await?);
        }
        shared.sort();
        shared.dedup();
        let fixed = with_company(&Value::Object(wanted.fixed.clone()), company)?;
        let definition: crate::form::Definition = serde_json::from_value(json!({
            "fields": wanted.fields, "fixed": fixed, "submit_label": clean(&wanted.submit_label),
        }))
        .map_err(|error| Error::validation(format!("the form {key}: {error}")))?;
        let row: Option<(Uuid, String, String, Value, Vec<Uuid>)> = sqlx::query_as(
            "SELECT id, title, command, definition, shared_with FROM form_def WHERE name = $1",
        )
        .bind(&key)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let (have, target) = match row {
            None => (None, None),
            Some((id, title, command, stored, roles)) => {
                let stored: crate::form::Definition =
                    serde_json::from_value(stored).unwrap_or_default();
                (
                    Some(form_value(&title, &command, &stored, &roles)?),
                    Some(id),
                )
            }
        };
        let title = wanted.title.trim();
        let want = form_value(title, &wanted.command, &definition, &shared)?;
        let mut input = to_value(&definition)?;
        input["name"] = json!(key);
        input["title"] = json!(title);
        input["command"] = json!(wanted.command);
        input["shared_with_roles"] = json!(shared);
        if input["submit_label"].is_null()
            && let Some(map) = input.as_object_mut()
        {
            map.remove("submit_label");
        }
        let base = find_base(&installed, "form", &key, None);
        out.push(decide(
            "form",
            key,
            have,
            want,
            base,
            choices,
            Step::Command("form.save", input),
            target,
            None,
            before,
        ));
    }

    for wanted in &bundle.home_pages {
        let key = wanted.role.trim().to_owned();
        let role = role_id(ctx, &key).await?;
        let blocks = normal_blocks(&wanted.blocks)?;
        let row: Option<(String, Value)> =
            sqlx::query_as("SELECT title, blocks FROM home_page WHERE role_id = $1")
                .bind(role)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let have = match row {
            None => None,
            Some((title, stored)) => {
                Some(home_value(&title, &blocks_with_keys(ctx, &stored).await?))
            }
        };
        let title = wanted.title.trim().to_owned();
        let want = home_value(&title, &blocks);
        let base = find_base(&installed, "home_page", &key, None);
        out.push(decide(
            "home_page",
            key,
            have,
            want,
            base,
            choices,
            Step::Home {
                role_id: role,
                title,
                blocks,
            },
            Some(role),
            None,
            before,
        ));
    }

    // A choice names a conflict of this plan, or it is a mistake.
    for key in choices.keys() {
        let names_conflict = out.iter().any(|p| {
            p.item.action == Action::Conflict && choice_key(&p.item.kind, &p.item.key) == *key
        });
        if !names_conflict {
            return Err(Error::field(
                "choices",
                format_args!(
                    "'{key}' names no conflict of this plan; a choice is given as \
                     <kind>:<key> of an item whose action is conflict"
                ),
            ));
        }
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

/// What a plan item's `changed_here` says of an item the bundle installed
/// without a record of what it installed.
const UNRECORDED: &str = "not recorded";

/// Whether the bundle is installed (applied and not removed since),
/// whether or not what it installed was recorded item by item.
#[derive(Clone, Copy)]
struct Before {
    /// For this company (or, applied to the installation, for it).
    here: bool,
    /// For any company or the installation: what an item of the whole
    /// installation is told by.
    anywhere: bool,
}

impl Before {
    /// For an item of `company`, or of the installation.
    fn of(self, company: Option<Uuid>) -> bool {
        if company.is_some() {
            self.here
        } else {
            self.anywhere
        }
    }
}

async fn applied_before(ctx: &mut Ctx<'_>, name: &str, company: Option<Uuid>) -> Result<Before> {
    // An apply is in `bundle_applied` as well as a removal (its summary
    // has `removed`): a bundle removed since is not installed.
    let (here, anywhere): (bool, bool) = sqlx::query_as(
        "WITH last AS (
             SELECT DISTINCT ON (company_id) company_id, NOT summary ? 'removed' AS live
             FROM bundle_applied WHERE name = $1
             ORDER BY company_id, applied_at DESC
         )
         SELECT
             EXISTS (SELECT 1 FROM bundle_install
                     WHERE name = $1 AND company_id IS NOT DISTINCT FROM $2)
             OR EXISTS (SELECT 1 FROM last WHERE live AND company_id IS NOT DISTINCT FROM $2),
             EXISTS (SELECT 1 FROM bundle_install WHERE name = $1)
             OR EXISTS (SELECT 1 FROM last WHERE live)",
    )
    .bind(name)
    .bind(company)
    .fetch_one(&mut *ctx.conn)
    .await?;
    Ok(Before { here, anywhere })
}

/// The version of a bundle installed for a company (or the installation).
async fn installed_version(
    ctx: &mut Ctx<'_>,
    name: &str,
    company: Option<Uuid>,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT version FROM bundle_install WHERE name = $1 AND company_id IS NOT DISTINCT FROM $2",
    )
    .bind(name)
    .bind(company)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

/// The plan as callers see it, with the digest of the bundle, of what it
/// would do where and of the choices made.
fn summarize(
    bundle: &Bundle,
    company: Option<Uuid>,
    planned: &[Planned],
    choices: &BTreeMap<String, Choice>,
    installed_version: Option<String>,
) -> Result<Plan> {
    let items: Vec<PlanItem> = planned.iter().map(|p| p.item.clone()).collect();
    let count = |action: Action| items.iter().filter(|i| i.action == action).count();
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(bundle).map_err(Error::internal)?);
    hasher.update(serde_json::to_vec(&company).map_err(Error::internal)?);
    hasher.update(serde_json::to_vec(&items).map_err(Error::internal)?);
    hasher.update(serde_json::to_vec(choices).map_err(Error::internal)?);
    hasher.update(serde_json::to_vec(&installed_version).map_err(Error::internal)?);
    Ok(Plan {
        name: bundle.name.clone(),
        version: bundle.version.clone(),
        company_id: company,
        installed_version,
        adds: count(Action::Add),
        changes: count(Action::Change),
        same: count(Action::Same),
        conflicts: count(Action::Conflict),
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
    /// For each conflict, by `<kind>:<key>` (`record_type:x_quality.complaint`):
    /// keep_mine (the default) or take_theirs.
    #[serde(default)]
    choices: BTreeMap<String, Choice>,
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
             differs), leave as it is, or, for an item changed here since the bundle installed \
             it, a conflict kept as it is here unless `choices` takes the bundle's. Changes \
             nothing. Its digest, which covers the choices, is what bundle.apply takes to apply \
             exactly this plan. Takes bundle:manage.",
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
        let planned = plan(ctx, &input.bundle, input.company_id, run_as, &input.choices).await?;
        let version = installed_version(ctx, &input.bundle.name, input.company_id).await?;
        summarize(
            &input.bundle,
            input.company_id,
            &planned,
            &input.choices,
            version,
        )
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
    /// The choices for the conflicts, as previewed.
    #[serde(default)]
    choices: BTreeMap<String, Choice>,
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

/// The id of what a step wrote, from its command's output.
fn written_id(output: &Value) -> Option<Uuid> {
    [
        &output["id"],
        &output["record"]["id"],
        &output["data"]["id"],
    ]
    .into_iter()
    .find_map(|v| v.as_str().and_then(|id| Uuid::parse_str(id).ok()))
}

#[async_trait]
impl Command for Apply {
    type Input = ApplyInput;
    type Output = Applied;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "bundle.apply",
            "Apply a bundle exactly as bundle.preview showed it (give its digest and the same \
             choices): add what is missing, change what differs and was not changed here, keep \
             what was changed here since the bundle installed it unless the choice for it is \
             take_theirs, leave what matches; nothing is removed. Records what was installed, \
             so that the next version keeps the company's changes. Every item goes through its \
             own command's checks, as you, all in one transaction. Applying the same bundle \
             again changes nothing. Asks the policy point bundle.apply, which can require \
             approval. Takes bundle:manage and the right to manage each kind of item.",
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
        let planned = plan(ctx, &input.bundle, company, run_as, &input.choices).await?;
        let version = installed_version(ctx, &input.bundle.name, company).await?;
        let summary = summarize(&input.bundle, company, &planned, &input.choices, version)?;
        if summary.digest != input.digest.trim() {
            return Err(Error::stale(
                "the bundle, or what it would change here, is not what was previewed; preview \
                 it again",
            )
            .with_field("digest"));
        }
        let writes = planned
            .iter()
            .filter(|p| !matches!(p.step, Step::None))
            .count();
        // What is recorded changes too: a new version, an item not yet
        // recorded.
        let installed = installed_items(ctx, &summary.name, company).await?;
        let recorded = planned.iter().all(|p| match &p.track {
            None => true,
            Some(track) => find_base(&installed, &p.item.kind, &p.item.key, track.company)
                .is_some_and(|r| {
                    r.version == summary.version
                        && r.installed_hash == hash(&track.record)
                        && r.target_id == track.target
                }),
        });
        if writes == 0
            && recorded
            && summary.installed_version.as_deref() == Some(summary.version.as_str())
        {
            ctx.no_change();
            return Ok(Applied {
                plan: summary,
                applied_id: None,
            });
        }
        if writes > 0 {
            let decided = ctx
                .decide(
                    APPLY,
                    company.unwrap_or(Uuid::nil()),
                    json!({
                        "name": summary.name,
                        "version": summary.version,
                        "adds": summary.adds,
                        "changes": summary.changes,
                        "conflicts": summary.conflicts,
                    }),
                )
                .await;
            // An approval is asked in a company; without one there is
            // nobody to ask it of.
            if company.is_none() && ctx.approval.lock().needed.iter().any(|n| n.point == APPLY) {
                return Err(Error::field(
                    "company_id",
                    "is required: a policy rule asks for approval to apply this bundle, and \
                     approvals are asked in a company",
                ));
            }
            decided?;
        }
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
        if planned
            .iter()
            .any(|p| matches!(p.step, Step::RecordType(_)))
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
        let mut targets: Vec<Option<Uuid>> = Vec::with_capacity(planned.len());
        for item in &planned {
            let at = |error: Error| match error {
                Error::Validation(message) => Error::validation(format!(
                    "{} {}: {}",
                    item.item.kind, item.item.key, message.text
                )),
                other => other,
            };
            let target = item.track.as_ref().and_then(|t| t.target);
            match &item.step {
                Step::None => targets.push(target),
                Step::RecordType(definition) => {
                    let ty = record_type::upsert(ctx, definition, &[], None)
                        .await
                        .map_err(at)?;
                    // A type the bundle took away comes back.
                    record_type::set_archived(ctx, &ty.name, false).await?;
                    targets.push(Some(ty.id));
                }
                Step::Command(name, input) => {
                    let output = run(ctx, name, input.clone()).await.map_err(at)?;
                    targets.push(written_id(&output).or(target));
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
                    targets.push(None);
                }
                Step::View {
                    id,
                    resource,
                    view_type,
                    definition,
                    shared,
                } => {
                    update_view(ctx, *id, resource, *view_type, definition, shared)
                        .await
                        .map_err(at)?;
                    targets.push(Some(*id));
                }
                Step::Home {
                    role_id,
                    title,
                    blocks,
                } => {
                    // The views this bundle installed: written in this run,
                    // else as recorded before.
                    let mut views: HashMap<String, Uuid> = installed
                        .iter()
                        .filter(|r| r.kind == "saved_view")
                        .filter_map(|r| Some((r.key.clone(), r.target_id?)))
                        .collect();
                    for (done, id) in planned.iter().zip(&targets) {
                        if let (true, Some(id)) = (done.item.kind == "saved_view", id) {
                            views.insert(done.item.key.clone(), *id);
                        }
                    }
                    let blocks = blocks_with_ids(ctx, blocks, &views).await.map_err(at)?;
                    run(
                        ctx,
                        "home.save",
                        json!({ "role_id": role_id, "title": title, "blocks": blocks }),
                    )
                    .await
                    .map_err(at)?;
                    targets.push(Some(*role_id));
                }
            }
        }
        // What the bundle installed, as this version has it: an item
        // written, read back as it now is.
        let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
        for (item, target) in planned.iter().zip(targets) {
            let Some(track) = &item.track else {
                continue;
            };
            let mut installed = track.record.clone();
            if !matches!(item.step, Step::None) {
                let written = ItemRow {
                    kind: item.item.kind.clone(),
                    key: item.item.key.clone(),
                    company_id: track.company,
                    target_id: target,
                    version: String::new(),
                    installed: Value::Null,
                    installed_hash: String::new(),
                    created: None,
                };
                if let Some((now, ..)) = current_of(ctx, &defs, &written).await? {
                    installed = project(&item.item.kind, now, &[&track.installed]);
                }
            }
            // Whether this run made the row: a view saved without an id.
            // The same row as recorded before keeps what was recorded.
            let created = matches!(&item.step, Step::Command("view.save", input)
                if input.get("id").is_none());
            sqlx::query(
                "INSERT INTO bundle_item (bundle, kind, key, company_id, target_id, version,
                     installed, installed_hash, installed_by, created)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
                 ON CONFLICT (bundle, kind, key, company_id) DO UPDATE SET
                     target_id = EXCLUDED.target_id, version = EXCLUDED.version,
                     installed = EXCLUDED.installed, installed_hash = EXCLUDED.installed_hash,
                     installed_by = EXCLUDED.installed_by, installed_at = now(),
                     created = CASE
                         WHEN bundle_item.target_id IS NOT DISTINCT FROM EXCLUDED.target_id
                         THEN bundle_item.created OR EXCLUDED.created
                         ELSE EXCLUDED.created END",
            )
            .bind(&summary.name)
            .bind(&item.item.kind)
            .bind(&item.item.key)
            .bind(track.company)
            .bind(target)
            .bind(&summary.version)
            .bind(&installed)
            .bind(hash(&installed))
            .bind(ctx.actor.user_id)
            .bind(created)
            .execute(&mut *ctx.conn)
            .await?;
        }
        sqlx::query(
            "INSERT INTO bundle_install (name, company_id, version, digest, installed_by)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (name, company_id) DO UPDATE SET
                 version = EXCLUDED.version, digest = EXCLUDED.digest,
                 installed_by = EXCLUDED.installed_by, installed_at = now()",
        )
        .bind(&summary.name)
        .bind(company)
        .bind(&summary.version)
        .bind(&summary.digest)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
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
        .bind(json!({
            "adds": summary.adds, "changes": summary.changes, "same": summary.same,
            "conflicts": summary.conflicts,
        }))
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(Applied {
            plan: summary,
            applied_id: Some(id),
        })
    }
}

// ------------------------------------------------------- views, forms, homes

/// Update in place a saved view another person made, as `view.save` would
/// check it: its list's fields, and the right to share where the sharing
/// changes.
async fn update_view(
    ctx: &mut Ctx<'_>,
    id: Uuid,
    resource: &str,
    view_type: crate::saved_view::ViewType,
    definition: &crate::saved_view::Definition,
    shared: &[Uuid],
) -> Result<()> {
    let mut definition = definition.clone();
    crate::saved_view::check(ctx, resource, view_type, &mut definition).await?;
    let current: Vec<Uuid> =
        sqlx::query_scalar("SELECT shared_with FROM saved_view WHERE id = $1 FOR UPDATE")
            .bind(id)
            .fetch_one(&mut *ctx.conn)
            .await?;
    let sorted = |ids: &[Uuid]| {
        ids.iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
    };
    if sorted(&current) != sorted(shared) {
        ctx.actor.require_global(crate::saved_view::SHARE)?;
    }
    sqlx::query(
        "UPDATE saved_view SET view_type = $2, definition = $3, shared_with = $4,
             updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .bind(to_value(&view_type)?.as_str().unwrap_or("table").to_owned())
    .bind(to_value(&definition)?)
    .bind(shared)
    .execute(&mut *ctx.conn)
    .await?;
    sqlx::query(
        "DELETE FROM saved_view_default
         WHERE view_id = $1 AND role_id IS NOT NULL AND NOT (role_id = ANY($2::uuid[]))",
    )
    .bind(id)
    .bind(shared)
    .execute(&mut *ctx.conn)
    .await?;
    ctx.touch("saved_view", id);
    Ok(())
}

/// The id of the saved view a bundle names `<resource>/<name>`, by the
/// rule a bundle adopts a view by: the one the bundle installed (`views`,
/// by key), else the caller's own. Never another person's view.
async fn view_id_of(
    ctx: &mut Ctx<'_>,
    key: &str,
    views: &HashMap<String, Uuid>,
) -> Result<Option<Uuid>> {
    let Some((resource, name)) = key.split_once('/') else {
        return Ok(None);
    };
    Ok(sqlx::query_scalar(
        "SELECT id FROM saved_view
         WHERE resource = $1 AND name = $2 AND (id = $4 OR owner_id = $3)
         ORDER BY id = $4 DESC, created_at
         LIMIT 1",
    )
    .bind(resource)
    .bind(name)
    .bind(ctx.actor.user_id)
    .bind(views.get(key).copied().unwrap_or(Uuid::nil()))
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

/// Blocks as a bundle has them, `view` named by key, made what `home.save`
/// takes: each view found by its key.
async fn blocks_with_ids(
    ctx: &mut Ctx<'_>,
    blocks: &[Value],
    views: &HashMap<String, Uuid>,
) -> Result<Vec<Value>> {
    let mut out = vec![];
    for (index, block) in blocks.iter().enumerate() {
        let mut block = block.clone();
        if let Some(map) = block.as_object_mut()
            && let Some(key) = map.remove("view")
        {
            let key = key.as_str().unwrap_or_default().to_owned();
            let id = view_id_of(ctx, &key, views).await?.ok_or_else(|| {
                Error::validation(format!(
                    "home page block {index} names the view '{key}', which is not here; put it \
                     in the bundle, or save it as your own first"
                ))
            })?;
            map.insert("view_id".into(), json!(id));
        }
        out.push(block);
    }
    Ok(out)
}

/// Blocks as stored, made what a bundle has: a view named by its key.
async fn blocks_with_keys(ctx: &mut Ctx<'_>, blocks: &Value) -> Result<Vec<Value>> {
    let mut out = vec![];
    for block in blocks.as_array().into_iter().flatten() {
        let mut block = block.clone();
        if let Some(map) = block.as_object_mut()
            && let Some(id) = map.remove("view_id")
        {
            let found: Option<(String, String)> =
                sqlx::query_as("SELECT resource, name FROM saved_view WHERE id = $1")
                    .bind(id.as_str().and_then(|t| Uuid::parse_str(t).ok()))
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            let key = found.map_or_else(
                || "(a view no longer here)".to_owned(),
                |(r, n)| format!("{r}/{n}"),
            );
            map.insert("view".into(), json!(key));
        }
        out.push(block);
    }
    Ok(out)
}

/// Blocks of a bundle as `home.save` keeps them, for comparing: each read
/// as a block and written again, so that what it leaves out by default
/// reads the same as what is stored.
fn normal_blocks(blocks: &[Value]) -> Result<Vec<Value>> {
    blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let mut block = block.clone();
            let key = block.as_object_mut().and_then(|m| m.remove("view"));
            if key.is_some()
                && let Some(map) = block.as_object_mut()
            {
                map.insert("view_id".into(), json!(Uuid::nil()));
            }
            let parsed: crate::block::Block = serde_json::from_value(block)
                .map_err(|error| Error::validation(format!("home page block {index}: {error}")))?;
            let mut block = to_value(&parsed)?;
            if let (Some(key), Some(map)) = (key, block.as_object_mut()) {
                map.remove("view_id");
                map.insert("view".into(), key);
            }
            Ok(block)
        })
        .collect()
}

/// A form as a bundle compares it.
fn form_value(
    title: &str,
    command: &str,
    definition: &crate::form::Definition,
    roles: &[Uuid],
) -> Result<Value> {
    let mut roles = roles.to_vec();
    roles.sort();
    Ok(json!({
        "title": title, "command": command, "definition": to_value(definition)?,
        "shared_with_roles": roles,
    }))
}

/// A home page as a bundle compares it.
fn home_value(title: &str, blocks: &[Value]) -> Value {
    json!({ "title": title, "blocks": blocks })
}

// ------------------------------------------------------------------ remove

/// What removing a bundle does to one item it installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RemoveAction {
    /// It is as the bundle installed it: it is taken away, without its
    /// data. A record type is archived (its records stay and are read), a
    /// custom field hidden (its values stay), a wire, a schedule or a
    /// policy rule turned off (its log stays), a saved view deleted.
    Remove,
    /// It is kept: it was changed here since, or it is still installed for
    /// another company, or it is another person's view.
    Keep,
    /// It is no longer here: nothing to do.
    Gone,
}

/// One item of a removal.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RemoveItem {
    pub kind: String,
    pub key: String,
    pub action: RemoveAction,
    /// For a removal: how (archive, hide, turn_off, delete). For an item
    /// kept: why.
    pub detail: String,
    /// What was changed here since the bundle installed it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed_here: Vec<String>,
}

/// What removing a bundle would do.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RemovePlan {
    pub name: String,
    /// The version installed.
    pub version: String,
    pub company_id: Option<Uuid>,
    pub items: Vec<RemoveItem>,
    pub removes: usize,
    pub kept: usize,
    /// What `bundle.remove` takes to carry out exactly this plan.
    pub digest: String,
}

/// What a removal does to one item.
enum Undo {
    None,
    Archive(String),
    Command(&'static str, Value),
    /// A saved view the bundle installed, whoever installed it.
    DeleteView(Uuid),
}

struct Removal {
    item: RemoveItem,
    undo: Undo,
    /// The bundle forgets the item: it was taken away, kept as the
    /// company's own, or gone. An item still installed for another
    /// company stays recorded.
    forget: bool,
    company: Option<Uuid>,
}

/// The item a bundle installed, as it is here now, and how it would be
/// taken away.
async fn current_of(
    ctx: &mut Ctx<'_>,
    defs: &custom_field::Defs,
    row: &ItemRow,
) -> Result<Option<(Value, Undo, &'static str, Option<Uuid>)>> {
    let id = row.target_id;
    Ok(match row.kind.as_str() {
        "record_type" => match record_type::load(&mut *ctx.conn, &row.key).await? {
            Some(ty) => Some((
                type_value(&ty, defs)?,
                Undo::Archive(ty.name.clone()),
                "archive",
                None,
            )),
            None => None,
        },
        "custom_field" => match defs.all().iter().find(|d| Some(d.id) == id) {
            Some(def) => Some((
                field_value(&FieldSpec::of(def), def.hidden)?,
                Undo::Command("custom_field.hide", json!({ "id": def.id })),
                "hide",
                None,
            )),
            None => None,
        },
        "saved_view" => {
            let found: Option<(Uuid, Uuid, String, Value, Vec<Uuid>)> = sqlx::query_as(
                "SELECT id, owner_id, view_type, definition, shared_with FROM saved_view
                 WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            match found {
                Some((id, owner, view_type, stored, roles)) => {
                    let stored: crate::saved_view::Definition =
                        serde_json::from_value(stored).unwrap_or_default();
                    // The bundle's view, whoever installed it: the
                    // bundle's manager takes it away.
                    let _ = owner;
                    Some((
                        view_value(json!(view_type), &stored, &roles)?,
                        Undo::DeleteView(id),
                        "delete",
                        None,
                    ))
                }
                None => None,
            }
        }
        "wire" => {
            let found: Option<(Uuid, WireRow)> = sqlx::query_as::<_, WireIdRow>(
                "SELECT id, code, description, company_id, topic, condition, command, input,
                     mapping, active
                 FROM wire WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .map(WireIdRow::split);
            found.map(|(id, row)| {
                (
                    wire_value(&row),
                    Undo::Command("wire.update", json!({ "id": id, "active": false })),
                    "turn_off",
                    None,
                )
            })
        }
        "schedule" => {
            let found: Option<(Uuid, ScheduleRow)> = sqlx::query_as::<_, ScheduleIdRow>(
                "SELECT id, code, description, company_id, command, input, cron, time_zone,
                     active
                 FROM scheduled_command WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .map(ScheduleIdRow::split);
            found.map(|(id, row)| {
                (
                    schedule_value(&row),
                    Undo::Command("schedule.update", json!({ "id": id, "active": false })),
                    "turn_off",
                    None,
                )
            })
        }
        "policy_rule" => {
            let found: Option<RuleRow> = sqlx::query_as(&format!(
                "SELECT {RULE_COLUMNS} FROM policy_rule WHERE id = $1"
            ))
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            found.map(|row| {
                (
                    rule_value(&row),
                    Undo::Command(
                        "entity.update",
                        json!({ "entity": "policy_rule", "id": row.id,
                                "data": { "active": false } }),
                    ),
                    "turn_off",
                    None,
                )
            })
        }
        "form" => {
            let found: Option<(Uuid, String, String, String, Value, Vec<Uuid>)> = sqlx::query_as(
                "SELECT id, name, title, command, definition, shared_with FROM form_def
                 WHERE id = $1",
            )
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            match found {
                Some((_, name, title, command, stored, roles)) => {
                    let stored: crate::form::Definition =
                        serde_json::from_value(stored).unwrap_or_default();
                    Some((
                        form_value(&title, &command, &stored, &roles)?,
                        Undo::Command("form.delete", json!({ "name": name })),
                        "delete",
                        None,
                    ))
                }
                None => None,
            }
        }
        "home_page" => {
            let found: Option<(Uuid, String, Value)> =
                sqlx::query_as("SELECT role_id, title, blocks FROM home_page WHERE role_id = $1")
                    .bind(id)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            match found {
                Some((role, title, stored)) => {
                    let blocks = blocks_with_keys(ctx, &stored).await?;
                    Some((
                        home_value(&title, &blocks),
                        Undo::Command(
                            "home.save",
                            json!({ "role_id": role, "title": title, "blocks": [] }),
                        ),
                        "delete",
                        None,
                    ))
                }
                None => None,
            }
        }
        _ => None,
    })
}

/// Work out what removing the bundle `name` from `company` (or from the
/// installation) would do.
async fn plan_removal(
    ctx: &mut Ctx<'_>,
    name: &str,
    company: Option<Uuid>,
) -> Result<(String, Vec<Removal>)> {
    let Some(version) = installed_version(ctx, name, company).await? else {
        return Err(Error::field(
            "name",
            match company {
                Some(_) => "is not installed for this company",
                None => {
                    "is not installed for the whole installation; give the company it is \
                         installed for"
                }
            },
        ));
    };
    // The items of the installation stay while the bundle is installed
    // anywhere else.
    let elsewhere: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM bundle_install
                        WHERE name = $1 AND company_id IS DISTINCT FROM $2)",
    )
    .bind(name)
    .bind(company)
    .fetch_one(&mut *ctx.conn)
    .await?;
    let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
    let rows: Vec<ItemRow> = installed_items(ctx, name, company)
        .await?
        .into_iter()
        .filter(|r| r.company_id == company || r.company_id.is_none())
        .collect();
    // Views before what they show, types last.
    let order = |kind: &str| match kind {
        "home_page" => 0,
        "form" => 1,
        "saved_view" => 2,
        "wire" => 3,
        "schedule" => 4,
        "policy_rule" => 5,
        "custom_field" => 6,
        _ => 7,
    };
    let mut rows = rows;
    rows.sort_by(|a, b| {
        (order(&a.kind), &a.key, a.company_id).cmp(&(order(&b.kind), &b.key, b.company_id))
    });
    let mut out = vec![];
    for row in rows {
        let item = |action, detail: &str, changed_here: Vec<String>| RemoveItem {
            kind: row.kind.clone(),
            key: row.key.clone(),
            action,
            detail: detail.to_owned(),
            changed_here,
        };
        if row.company_id.is_none() && elsewhere {
            out.push(Removal {
                item: item(
                    RemoveAction::Keep,
                    "still installed for another company",
                    vec![],
                ),
                undo: Undo::None,
                forget: false,
                company: row.company_id,
            });
            continue;
        }
        let removal = match current_of(ctx, &defs, &row).await? {
            None => Removal {
                item: item(RemoveAction::Gone, "no longer here", vec![]),
                undo: Undo::None,
                forget: true,
                company: row.company_id,
            },
            Some((have, undo, how, owner)) => {
                let have = project(&row.kind, have, &[&row.installed]);
                let here = differences(&row.installed, &have);
                if !here.is_empty() {
                    Removal {
                        item: item(
                            RemoveAction::Keep,
                            "changed here since it was installed",
                            here,
                        ),
                        undo: Undo::None,
                        forget: true,
                        company: row.company_id,
                    }
                } else if row.kind == "saved_view" && row.created != Some(true) {
                    Removal {
                        item: item(
                            RemoveAction::Keep,
                            "a view that was here before the bundle: it stays",
                            vec![],
                        ),
                        undo: Undo::None,
                        forget: true,
                        company: row.company_id,
                    }
                } else if owner.is_some_and(|o| o != ctx.actor.user_id) {
                    Removal {
                        item: item(
                            RemoveAction::Keep,
                            "another person's view: they delete it",
                            vec![],
                        ),
                        undo: Undo::None,
                        forget: true,
                        company: row.company_id,
                    }
                } else {
                    Removal {
                        item: item(RemoveAction::Remove, how, vec![]),
                        undo,
                        forget: true,
                        company: row.company_id,
                    }
                }
            }
        };
        out.push(removal);
    }
    Ok((version, out))
}

fn summarize_removal(
    name: &str,
    version: String,
    company: Option<Uuid>,
    planned: &[Removal],
) -> Result<RemovePlan> {
    let items: Vec<RemoveItem> = planned.iter().map(|r| r.item.clone()).collect();
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    hasher.update(version.as_bytes());
    hasher.update(serde_json::to_vec(&company).map_err(Error::internal)?);
    hasher.update(serde_json::to_vec(&items).map_err(Error::internal)?);
    Ok(RemovePlan {
        name: name.to_owned(),
        version,
        company_id: company,
        removes: items
            .iter()
            .filter(|i| i.action == RemoveAction::Remove)
            .count(),
        kept: items
            .iter()
            .filter(|i| i.action == RemoveAction::Keep)
            .count(),
        items,
        digest: format!("{:x}", hasher.finalize()),
    })
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PreviewRemoveInput {
    /// The bundle's name.
    name: String,
    /// The company it is installed for; omit for one installed for the
    /// whole installation.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
}

struct PreviewRemove;

#[async_trait]
impl Command for PreviewRemove {
    type Input = PreviewRemoveInput;
    type Output = RemovePlan;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "bundle.preview_remove",
            "Say what removing an installed bundle would do, item by item: take away what is \
             as the bundle installed it, keep what was changed here since (or is still \
             installed for another company). Removing never deletes data: a record type is \
             archived with its records readable, a custom field hidden with its values kept, \
             wires, schedules and policy rules turned off. Changes nothing; its digest is what \
             bundle.remove takes. Takes bundle:manage.",
        )
        .permission(MANAGE)
        .label("Preview bundle removal")
        .resource("bundle")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PreviewRemoveInput) -> Result<RemovePlan> {
        ctx.actor.require_global(MANAGE)?;
        if let Some(company) = input.company_id {
            ctx.actor.require(MANAGE, company)?;
        }
        let name = input.name.trim();
        let (version, planned) = plan_removal(ctx, name, input.company_id).await?;
        summarize_removal(name, version, input.company_id, &planned)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RemoveInput {
    /// The bundle's name.
    name: String,
    /// The company it is installed for, as previewed.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The digest bundle.preview_remove gave.
    digest: String,
}

/// What removing did.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Removed {
    #[serde(flatten)]
    pub plan: RemovePlan,
    /// The record of this removal.
    pub applied_id: Uuid,
}

struct Remove;

#[async_trait]
impl Command for Remove {
    type Input = RemoveInput;
    type Output = Removed;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "bundle.remove",
            "Remove an installed bundle exactly as bundle.preview_remove showed it (give its \
             digest): take away the definitions it added that are as it installed them, keep \
             those changed here as the company's own. No data is deleted: a record type is \
             archived and its records stay readable, a custom field is hidden and its values \
             stay, wires, schedules and policy rules are turned off with their logs kept, saved \
             views are deleted. Every item goes through its own command's checks, as you, in \
             one transaction. Asks the policy point bundle.remove. Takes bundle:manage and the \
             right to manage each kind of item.",
        )
        .permission(MANAGE)
        .label("Remove bundle")
        .resource("bundle")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RemoveInput) -> Result<Removed> {
        ctx.actor.require_global(MANAGE)?;
        if let Some(company) = input.company_id {
            ctx.actor.require(MANAGE, company)?;
        }
        let name = input.name.trim().to_owned();
        let company = input.company_id;
        let (version, planned) = plan_removal(ctx, &name, company).await?;
        let summary = summarize_removal(&name, version, company, &planned)?;
        if summary.digest != input.digest.trim() {
            return Err(Error::stale(
                "what removing the bundle would do is not what was previewed; preview it again",
            )
            .with_field("digest"));
        }
        let decided = ctx
            .decide(
                REMOVE,
                company.unwrap_or(Uuid::nil()),
                json!({
                    "name": summary.name,
                    "version": summary.version,
                    "removes": summary.removes,
                    "kept": summary.kept,
                }),
            )
            .await;
        if company.is_none() && ctx.approval.lock().needed.iter().any(|n| n.point == REMOVE) {
            return Err(Error::field(
                "company_id",
                "is required: a policy rule asks for approval to remove this bundle, and \
                 approvals are asked in a company",
            ));
        }
        decided?;
        for removal in &planned {
            let at = |error: Error| match error {
                Error::Validation(message) => Error::validation(format!(
                    "{} {}: {}",
                    removal.item.kind, removal.item.key, message.text
                )),
                other => other,
            };
            match &removal.undo {
                Undo::None => {}
                Undo::Archive(type_name) => {
                    ctx.actor.require_global(record_type::MANAGE)?;
                    record_type::set_archived(ctx, type_name, true).await?;
                }
                Undo::Command(command, input) => {
                    run(ctx, command, input.clone()).await.map_err(at)?;
                }
                Undo::DeleteView(id) => {
                    // Another person's view, shared with roles, takes the
                    // right to share views to take away.
                    let owner: Option<Uuid> =
                        sqlx::query_scalar("SELECT owner_id FROM saved_view WHERE id = $1")
                            .bind(id)
                            .fetch_optional(&mut *ctx.conn)
                            .await?;
                    if owner.is_some_and(|o| o != ctx.actor.user_id) {
                        ctx.actor.require_global(crate::saved_view::SHARE)?;
                    }
                    sqlx::query("DELETE FROM saved_view WHERE id = $1")
                        .bind(id)
                        .execute(&mut *ctx.conn)
                        .await?;
                    ctx.touch("saved_view", *id);
                }
            }
            if removal.forget {
                sqlx::query(
                    "DELETE FROM bundle_item
                     WHERE bundle = $1 AND kind = $2 AND key = $3
                       AND company_id IS NOT DISTINCT FROM $4",
                )
                .bind(&name)
                .bind(&removal.item.kind)
                .bind(&removal.item.key)
                .bind(removal.company)
                .execute(&mut *ctx.conn)
                .await?;
            }
        }
        sqlx::query(
            "DELETE FROM bundle_install WHERE name = $1 AND company_id IS NOT DISTINCT FROM $2",
        )
        .bind(&name)
        .bind(company)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.changed = true;
        let id = new_id();
        sqlx::query(
            "INSERT INTO bundle_applied (id, name, version, company_id, digest, summary,
                 applied_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(&name)
        .bind(&summary.version)
        .bind(company)
        .bind(&summary.digest)
        .bind(json!({ "removed": summary.removes, "kept": summary.kept }))
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(Removed {
            plan: summary,
            applied_id: id,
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
