//! Forms: a short form for one job that runs exactly one command (#15
//! layer 4).
//!
//! A form is data (kernel 0041 `form_def`): its fields, each filling one
//! input of the command (`qty`, or `data.code` inside an object), values
//! fixed in advance, a default per field, when a field shows (a CEL
//! condition over `values`), and a field filled by a scan, which can look
//! the scanned code up to the id of a record. It is laid out for a phone:
//! one column, in order.
//!
//! The form is checked against the command's input schema when it is saved
//! (every field must name an input of a type its kind can fill, every input
//! the command requires must be filled), and again whenever it is opened or
//! sent: a form whose command's input changed under it so that it no longer
//! fits is refused until someone saves it again, rather than sending
//! something the command no longer means.
//!
//! `form.submit` runs the command as the person sending it, through the
//! executor like any call: their rights, client policy, policies and
//! approvals apply, and the audit log has the command as theirs. `preview`
//! runs it and rolls back. A form holds no rights of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use erpcraft_rules::Expression;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, Options, command};

/// The permission to save and delete forms, for all companies.
pub const MANAGE: &str = "form:manage";

/// The names a field's condition reads.
const NAMES: [&str; 1] = ["values"];
/// The most fields one form has.
const MAX_FIELDS: usize = 60;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Save),
        command(Get),
        command(List),
        command(Submit),
        command(Delete),
    ]
}

/// What a field takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    Text,
    /// A number; sent as text where the command takes an exact decimal.
    Number,
    /// `YYYY-MM-DD`.
    Date,
    YesNo,
    /// One of `options`.
    Choice,
    /// Text read by a scanner or a camera, or typed. With `lookup`, the
    /// code is turned into the id of the record it names.
    Scan,
}

/// A scanned code looked up to the id of the one record of `entity` whose
/// `field` equals it, as the person sending the form may read it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Lookup {
    /// The entity the code names a record of, such as `item`.
    pub entity: String,
    /// Its field the code is, such as `code` or `barcode`.
    pub field: String,
}

/// One field of a form.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FormField {
    /// The input of the command it fills: `qty`, or `data.code` for a
    /// field inside an object.
    pub name: String,
    /// What the field is called on the form.
    pub label: String,
    /// What it takes: text, number, date, yes_no, choice or scan.
    pub kind: FieldKind,
    /// The form is not sent without it, when it shows.
    #[serde(default)]
    pub required: bool,
    /// What the field holds when the form opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// A line under the field saying what to fill in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
    /// For a choice: the values offered, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    /// When the field shows, as a condition over `values` (what the form
    /// holds now): `values.reason == 'damaged'`. Always when omitted. A
    /// field that does not show is not sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_when: Option<String>,
    /// For a scan: look the code up to a record's id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookup: Option<Lookup>,
}

/// What a form keeps.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub fields: Vec<FormField>,
    /// Inputs sent as they are whatever is filled in, by input name
    /// (`entity`, `data.kind`).
    #[serde(default)]
    pub fixed: Map<String, Value>,
    /// What the send button says; the command's label when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit_label: Option<String>,
}

/// A form as callers see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Form {
    pub id: Uuid,
    pub name: String,
    pub title: String,
    /// The command it runs.
    pub command: String,
    #[serde(flatten)]
    pub definition: Definition,
    /// The roles whose holders see it; empty for everyone who may run the
    /// command.
    pub shared_with_roles: Vec<Uuid>,
    /// Why the form no longer fits its command's input, when it does not:
    /// it is refused until saved again. Shown to holders of form:manage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broken: Option<String>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    name: String,
    title: String,
    command: String,
    definition: Value,
    shared_with: Vec<Uuid>,
    updated_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, name, title, command, definition, shared_with, updated_at";

impl Row {
    fn form(self, broken: Option<String>) -> Form {
        Form {
            id: self.id,
            name: self.name,
            title: self.title,
            command: self.command,
            definition: serde_json::from_value(self.definition).unwrap_or_default(),
            shared_with_roles: self.shared_with,
            broken,
            updated_at: self.updated_at,
        }
    }
}

/// Is `path` an input name: lowercase identifiers joined by dots?
pub(crate) fn is_input_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= 200 && path.split('.').all(crate::registry::is_ident)
}

// ------------------------------------------------------------ the schema

/// The schema at `#/$defs/<name>` (or `#/definitions/<name>`) of `root`.
fn deref<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let mut schema = schema;
    for _ in 0..16 {
        let Some(reference) = schema.get("$ref").and_then(Value::as_str) else {
            break;
        };
        let target = reference
            .strip_prefix("#/$defs/")
            .map(|name| &root["$defs"][name])
            .or_else(|| {
                reference
                    .strip_prefix("#/definitions/")
                    .map(|name| &root["definitions"][name])
            });
        match target {
            Some(target) if !target.is_null() => schema = target,
            _ => break,
        }
    }
    schema
}

/// The variants a schema stands for: itself, or each of its `anyOf`,
/// `oneOf` or `allOf`, dereferenced, without the `null` one.
fn variants<'a>(root: &'a Value, schema: &'a Value) -> Vec<&'a Value> {
    let schema = deref(root, schema);
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(items) = schema.get(key).and_then(Value::as_array) {
            return items
                .iter()
                .flat_map(|item| variants(root, item))
                .filter(|v| v.get("type").and_then(Value::as_str) != Some("null"))
                .collect();
        }
    }
    vec![schema]
}

/// The JSON types a schema takes; empty when it does not say (anything).
fn types(root: &Value, schema: &Value) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for variant in variants(root, schema) {
        match variant.get("type") {
            Some(Value::String(ty)) => {
                out.insert(ty.clone());
            }
            Some(Value::Array(items)) => {
                out.extend(items.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            _ if variant.get("enum").is_some() || variant.get("const").is_some() => {
                out.insert("string".into());
            }
            // Says nothing: takes anything.
            _ => return BTreeSet::new(),
        }
    }
    out.remove("null");
    out
}

/// The schema of the input at `path`, or why there is none. `Value::Bool
/// (true)` where an object takes any name.
fn at_path(root: &Value, path: &str) -> std::result::Result<Value, String> {
    let mut current = root.clone();
    let mut walked = String::new();
    for segment in path.split('.') {
        let mut next = None;
        let mut open = false;
        let mut is_object = false;
        for variant in variants(root, &current) {
            if let Some(property) = variant.get("properties").and_then(|p| p.get(segment)) {
                next = Some(property.clone());
                break;
            }
            let has_properties = variant.get("properties").is_some();
            let object = has_properties
                || variant.get("type").and_then(Value::as_str) == Some("object")
                || variant.get("additionalProperties").is_some();
            is_object |= object || variant == &Value::Bool(true);
            match variant.get("additionalProperties") {
                Some(Value::Bool(false)) => {}
                Some(extra @ Value::Object(_)) => {
                    next = Some(extra.clone());
                    open = true;
                }
                Some(Value::Bool(true)) => open = true,
                None if !has_properties && object => open = true,
                None if variant == &Value::Bool(true) => open = true,
                _ => {}
            }
        }
        let where_ = if walked.is_empty() {
            "the input".to_owned()
        } else {
            format!("'{walked}'")
        };
        current = match next {
            Some(next) => next,
            None if open => Value::Bool(true),
            None if is_object => return Err(format!("{where_} has no '{segment}'")),
            None => return Err(format!("{where_} is not an object")),
        };
        if !walked.is_empty() {
            walked.push('.');
        }
        walked.push_str(segment);
    }
    Ok(current)
}

/// The JSON types a field of `kind` sends.
fn sends(kind: FieldKind, lookup: bool) -> &'static [&'static str] {
    match kind {
        FieldKind::Text | FieldKind::Choice | FieldKind::Date => &["string"],
        FieldKind::Scan if lookup => &["string"],
        FieldKind::Scan => &["string"],
        FieldKind::Number => &["number", "integer", "string"],
        FieldKind::YesNo => &["boolean"],
    }
}

/// Why `definition` does not fit the input `schema` of `command`, if it
/// does not: every field and fixed value names an input of a type it can
/// fill, a choice offers only values the input takes, and every input the
/// command requires is filled.
pub fn misfit(schema: &Value, definition: &Definition) -> Option<String> {
    let mut filled: Vec<&str> = Vec::new();
    for field in &definition.fields {
        let at = match at_path(schema, &field.name) {
            Ok(at) => at,
            Err(why) => return Some(format!("field '{}': {why}", field.name)),
        };
        let takes = types(schema, &at);
        let can = sends(field.kind, field.lookup.is_some());
        if !takes.is_empty() && !can.iter().any(|ty| takes.contains(*ty)) {
            return Some(format!(
                "field '{}' sends {} where the input takes {}",
                field.name,
                can.join(" or "),
                takes.into_iter().collect::<Vec<_>>().join(" or ")
            ));
        }
        let allowed: Vec<&Value> = variants(schema, &at)
            .into_iter()
            .filter_map(|v| v.get("enum").and_then(Value::as_array))
            .flatten()
            .collect();
        if field.kind == FieldKind::Choice
            && !allowed.is_empty()
            && let Some(option) = field
                .options
                .iter()
                .find(|o| !allowed.contains(&&Value::String((*o).clone())))
        {
            return Some(format!(
                "field '{}' offers '{option}', which the input does not take",
                field.name
            ));
        }
        filled.push(&field.name);
    }
    for (path, value) in &definition.fixed {
        let at = match at_path(schema, path) {
            Ok(at) => at,
            Err(why) => return Some(format!("fixed '{path}': {why}")),
        };
        let takes = types(schema, &at);
        let ty = match value {
            Value::String(_) => "string",
            Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
            Value::Number(_) => "number",
            Value::Bool(_) => "boolean",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
            Value::Null => "null",
        };
        let fits = takes.is_empty()
            || ty == "null"
            || takes.contains(ty)
            || (ty == "integer" && takes.contains("number"));
        if !fits {
            return Some(format!(
                "fixed '{path}' is {ty} where the input takes {}",
                takes.into_iter().collect::<Vec<_>>().join(" or ")
            ));
        }
        filled.push(path);
    }
    required_unfilled(schema, schema, "", &filled)
        .map(|path| format!("the command requires '{path}', which no field or fixed value fills"))
}

/// The first input `schema` requires under `prefix` that nothing in
/// `filled` fills, looking into an object only where something fills a
/// part of it.
fn required_unfilled(
    root: &Value,
    schema: &Value,
    prefix: &str,
    filled: &[&str],
) -> Option<String> {
    for variant in variants(root, schema) {
        let required = variant.get("required").and_then(Value::as_array);
        for name in required.into_iter().flatten().filter_map(Value::as_str) {
            let path = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}.{name}")
            };
            let whole = filled.contains(&path.as_str());
            let inside = filled.iter().any(|f| f.starts_with(&format!("{path}.")));
            if !whole && !inside {
                return Some(path);
            }
            if !whole
                && let Some(property) = variant.get("properties").and_then(|p| p.get(name))
                && let Some(missing) = required_unfilled(root, property, &path, filled)
            {
                return Some(missing);
            }
        }
    }
    None
}

/// Check what a form says, as it is saved, beyond its fit to the command.
async fn check_definition(ctx: &mut Ctx<'_>, definition: &Definition) -> Result<()> {
    if definition.fields.is_empty() || definition.fields.len() > MAX_FIELDS {
        return Err(Error::field("fields", format!("are 1 to {MAX_FIELDS}")));
    }
    let mut seen = BTreeSet::new();
    for (index, field) in definition.fields.iter().enumerate() {
        let at = |message: String| {
            Error::field(
                "fields",
                format!("field {index} ('{}'): {message}", field.name),
            )
        };
        if !is_input_path(&field.name) {
            return Err(at("is not an input name such as qty or data.code".into()));
        }
        if !seen.insert(field.name.as_str()) {
            return Err(at("is named twice".into()));
        }
        if definition.fixed.contains_key(&field.name) {
            return Err(at("is fixed as well".into()));
        }
        if field.label.trim().is_empty() || field.label.chars().count() > 200 {
            return Err(at("a label is 1 to 200 characters".into()));
        }
        match (field.kind, field.options.is_empty()) {
            (FieldKind::Choice, true) => return Err(at("a choice lists its options".into())),
            (FieldKind::Choice, false) => {}
            (_, false) => return Err(at("only a choice has options".into())),
            _ => {}
        }
        if field.lookup.is_some() && field.kind != FieldKind::Scan {
            return Err(at("only a scan looks a code up".into()));
        }
        if let Some(lookup) = &field.lookup {
            let entity = ctx
                .kernel
                .registry()
                .entity(&lookup.entity)
                .map_err(|_| at(format!("'{}' is not an entity", lookup.entity)))?;
            if !entity.fields.iter().any(|f| f.name == lookup.field) {
                return Err(at(format!(
                    "{} has no field '{}'",
                    lookup.entity, lookup.field
                )));
            }
        }
        if let Some(condition) = &field.visible_when {
            Expression::parse(condition, &NAMES)
                .map_err(|error| at(format!("visible_when: {error}")))?;
        }
        if let Some(default) = &field.default
            && let Err(why) = value_of(field, default)
        {
            return Err(at(format!("default: {why}")));
        }
    }
    for path in definition.fixed.keys() {
        if !is_input_path(path) {
            return Err(Error::field(
                "fixed",
                format!("'{path}' is not an input name such as entity or data.kind"),
            ));
        }
    }
    if let Some(label) = &definition.submit_label
        && (label.trim().is_empty() || label.chars().count() > 100)
    {
        return Err(Error::field("submit_label", "is 1 to 100 characters"));
    }
    Ok(())
}

/// The value a field sends for what was filled in, or why it cannot.
/// `None`: nothing was filled in.
fn value_of(field: &FormField, value: &Value) -> std::result::Result<Option<Value>, String> {
    let text = |value: &Value| match value {
        Value::String(text) => Some(text.trim().to_owned()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    };
    match value {
        Value::Null => return Ok(None),
        Value::String(text) if text.trim().is_empty() => return Ok(None),
        _ => {}
    }
    match field.kind {
        FieldKind::Text | FieldKind::Scan => text(value)
            .map(|t| Some(Value::String(t)))
            .ok_or_else(|| "is text".into()),
        FieldKind::Choice => match text(value) {
            Some(t) if field.options.contains(&t) => Ok(Some(Value::String(t))),
            _ => Err(format!("is one of {}", field.options.join(", "))),
        },
        FieldKind::Date => match text(value) {
            Some(t) if chrono::NaiveDate::parse_from_str(&t, "%Y-%m-%d").is_ok() => {
                Ok(Some(Value::String(t)))
            }
            _ => Err("is a date, YYYY-MM-DD".into()),
        },
        FieldKind::Number => match text(value) {
            Some(t) if t.parse::<erpcraft_core::Decimal>().is_ok() => Ok(Some(value.clone())),
            _ => Err("is a number".into()),
        },
        FieldKind::YesNo => match value {
            Value::Bool(_) => Ok(Some(value.clone())),
            _ => Err("is yes or no (true or false)".into()),
        },
    }
}

/// `value` put at `path` of `input`, making the objects on the way.
fn put(input: &mut Map<String, Value>, path: &str, value: Value) {
    let mut parts = path.split('.').peekable();
    let mut current = input;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            current.insert(part.to_owned(), value);
            return;
        }
        let slot = current
            .entry(part.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        current = slot.as_object_mut().expect("an object");
    }
}

/// A number as the input takes it: as text where it takes no number, as a
/// number where it takes no text.
fn number_for(schema: &Value, path: &str, value: Value) -> Value {
    let takes = at_path(schema, path)
        .map(|at| types(schema, &at))
        .unwrap_or_default();
    match &value {
        Value::Number(n)
            if takes.contains("string")
                && !takes.contains("number")
                && !takes.contains("integer") =>
        {
            Value::String(n.to_string())
        }
        Value::String(text) if !takes.contains("string") && !takes.is_empty() => {
            if takes.contains("integer")
                && let Ok(n) = text.parse::<i64>()
            {
                return json!(n);
            }
            text.parse::<f64>().map_or(value.clone(), |n| json!(n))
        }
        _ => value,
    }
}

// ------------------------------------------------------------------ access

/// The roles the actor holds, for any company.
async fn my_roles(ctx: &mut Ctx<'_>) -> Result<Vec<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT DISTINCT role_id FROM role_assignment WHERE user_id = $1")
            .bind(ctx.actor.user_id)
            .fetch_all(&mut *ctx.conn)
            .await?,
    )
}

/// May the actor use a form: it is shared with a role they hold (or with
/// no role in particular), and they may run its command with its fixed
/// input. Holders of form:manage see every form.
fn usable(ctx: &Ctx<'_>, row: &Row, roles: &[Uuid]) -> bool {
    let fixed = serde_json::from_value::<Definition>(row.definition.clone())
        .map(|d| d.fixed)
        .unwrap_or_default();
    (row.shared_with.is_empty() || row.shared_with.iter().any(|r| roles.contains(r)))
        && crate::block::may_run(ctx.kernel.registry(), ctx.actor, &row.command, &fixed)
}

/// A form the actor may use, by name. Any other answers not found, in
/// the same words as one that does not exist.
async fn visible(ctx: &mut Ctx<'_>, name: &str) -> Result<Row> {
    let row: Option<Row> =
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM form_def WHERE name = $1"))
            .bind(name)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    let roles = my_roles(ctx).await?;
    match row {
        Some(row) if usable(ctx, &row, &roles) => Ok(row),
        _ => Err(Error::not_found("form")),
    }
}

/// Why a stored form no longer fits its command, if it does not.
fn broken(ctx: &Ctx<'_>, row: &Row) -> Option<String> {
    let Ok(entry) = ctx.kernel.registry().command(&row.command) else {
        return Some(format!(
            "the command {} is no longer installed",
            row.command
        ));
    };
    // What a form sends back is shown and may be kept with a key: a
    // command that came to handle secrets, or to return what is not kept,
    // after the form was saved is not sent by it.
    if entry.meta.sensitive || entry.meta.redact_output {
        return Some(format!(
            "the command {} handles secrets or returns what is not kept",
            row.command
        ));
    }
    let definition: Definition = match serde_json::from_value(row.definition.clone()) {
        Ok(definition) => definition,
        Err(error) => return Some(format!("the form cannot be read: {error}")),
    };
    misfit(&entry.meta.input_schema, &definition)
}

fn refuse_broken(row: &Row, why: String) -> Error {
    Error::state(format!(
        "the form '{}' no longer fits the input of {}: {why}; it must be saved again",
        row.name, row.command
    ))
}

/// For a block that shows a form: its title and command, when the actor
/// may use it and it still fits. `None` otherwise.
pub(crate) async fn summary_for(ctx: &mut Ctx<'_>, name: &str) -> Result<Option<Value>> {
    match visible(ctx, name).await {
        Ok(row) if broken(ctx, &row).is_none() => Ok(Some(json!({
            "id": row.id,
            "title": row.title,
            "command": row.command,
        }))),
        Ok(_) | Err(Error::NotFound(_)) => Ok(None),
        Err(other) => Err(other),
    }
}

// --------------------------------------------------------------------- save

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveInput {
    /// The form's code: lowercase letters, digits, `_` and `.`. Saving a
    /// name that exists changes that form.
    name: String,
    /// What the form is called on screen.
    title: String,
    /// The one command it runs, such as `stock.adjust`.
    command: String,
    /// The fields, in the order they show.
    fields: Vec<FormField>,
    /// Inputs sent as they are, by input name.
    #[serde(default)]
    fixed: Map<String, Value>,
    /// What the send button says.
    submit_label: Option<String>,
    /// Roles whose holders see the form; empty for everyone who may run
    /// its command.
    #[serde(default)]
    shared_with_roles: Vec<Uuid>,
}

struct Save;

#[async_trait]
impl Command for Save {
    type Input = SaveInput;
    type Output = Form;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "form.save",
            "Save a form that runs one command: its fields (each filling one input), values \
             fixed in advance, defaults, when a field shows (a condition over `values`) and \
             fields filled by a scan. Checked against the command's input schema: refused when \
             a field names an input the command does not take, or of another type, or when an \
             input the command requires is not filled. Takes form:manage.",
        )
        .label("Save form")
        .resource("form")
        .target(false)
        .permission(MANAGE)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SaveInput) -> Result<Form> {
        ctx.actor.require_global(MANAGE)?;
        let name = input.name.trim().to_owned();
        if !is_input_path(&name) || name.len() > 100 {
            return Err(Error::field(
                "name",
                "is a code of lowercase letters, digits, _ and . such as stock.count",
            ));
        }
        let title = input.title.trim().to_owned();
        if title.is_empty() || title.chars().count() > 200 {
            return Err(Error::field("title", "is 1 to 200 characters"));
        }
        let entry = ctx.kernel.registry().command(&input.command).map_err(|_| {
            Error::field("command", format!("'{}' is not a command", input.command))
        })?;
        if entry.meta.read_only || entry.meta.sensitive || entry.meta.redact_output {
            return Err(Error::field(
                "command",
                "is a command that changes something, handles no secrets and returns what may \
                 be kept (not a file or a secret)",
            ));
        }
        let definition = Definition {
            fields: input.fields,
            fixed: input.fixed,
            submit_label: input.submit_label,
        };
        check_definition(ctx, &definition).await?;
        if let Some(why) = misfit(&entry.meta.input_schema, &definition) {
            return Err(Error::validation(format!(
                "the form does not fit the input of {}: {why}",
                input.command
            )));
        }
        let shared: Vec<Uuid> = input
            .shared_with_roles
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if !shared.is_empty() {
            let found: i64 = sqlx::query_scalar("SELECT count(*) FROM role WHERE id = ANY($1)")
                .bind(&shared)
                .fetch_one(&mut *ctx.conn)
                .await?;
            if found != shared.len() as i64 {
                return Err(Error::field(
                    "shared_with_roles",
                    "names a role that does not exist",
                ));
            }
        }
        let definition_json = serde_json::to_value(&definition).map_err(Error::internal)?;
        let row: Row = sqlx::query_as(&format!(
            "INSERT INTO form_def (id, name, title, command, definition, shared_with, created_by,
                 updated_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7)
             ON CONFLICT (name) DO UPDATE SET title = EXCLUDED.title,
                 command = EXCLUDED.command, definition = EXCLUDED.definition,
                 shared_with = EXCLUDED.shared_with, updated_by = EXCLUDED.updated_by,
                 updated_at = now()
             RETURNING {COLUMNS}"
        ))
        .bind(new_id())
        .bind(&name)
        .bind(&title)
        .bind(&input.command)
        .bind(&definition_json)
        .bind(&shared)
        .bind(ctx.actor.user_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(row.form(None))
    }
}

// ---------------------------------------------------------------------- get

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetInput {
    /// The form's name.
    name: String,
}

#[derive(Serialize, JsonSchema)]
struct GetOutput {
    #[serde(flatten)]
    form: Form,
    /// What the send button says.
    submit_label: String,
    /// The fields as they show when the form opens: their defaults
    /// applied, and `visible` worked out from them.
    opening: Vec<OpeningField>,
}

#[derive(Serialize, JsonSchema)]
struct OpeningField {
    name: String,
    visible: bool,
    value: Option<Value>,
}

struct Get;

#[async_trait]
impl Command for Get {
    type Input = GetInput;
    type Output = GetOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "form.get",
            "A form you may use, to fill in: its fields, defaults and when each shows. Refused \
             when its command's input changed so that the form no longer fits.",
        )
        .resource("form")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetInput) -> Result<GetOutput> {
        let row = visible(ctx, &input.name).await?;
        if let Some(why) = broken(ctx, &row) {
            return Err(refuse_broken(&row, why));
        }
        let label = ctx
            .kernel
            .registry()
            .command(&row.command)
            .map(|e| e.meta.label.clone())
            .unwrap_or_default();
        let form = row.form(None);
        let values = defaults(&form.definition);
        let opening = form
            .definition
            .fields
            .iter()
            .map(|field| OpeningField {
                name: field.name.clone(),
                visible: shows(field, &values),
                value: values.get(&field.name).cloned(),
            })
            .collect();
        Ok(GetOutput {
            submit_label: form.definition.submit_label.clone().unwrap_or(label),
            form,
            opening,
        })
    }
}

/// The defaults of a form's fields, by field name.
fn defaults(definition: &Definition) -> Map<String, Value> {
    definition
        .fields
        .iter()
        .filter_map(|f| f.default.clone().map(|d| (f.name.clone(), d)))
        .collect()
}

/// `values` as a condition reads them: nested by input name, so that
/// `values.data.code` reads the field `data.code`.
fn condition_values(values: &Map<String, Value>) -> Value {
    let mut nested = Map::new();
    for (name, value) in values {
        put(&mut nested, name, value.clone());
    }
    Value::Object(nested)
}

/// Whether a field shows for `values`. A condition that cannot be worked
/// out (a value it reads is missing) hides the field.
fn shows(field: &FormField, values: &Map<String, Value>) -> bool {
    match &field.visible_when {
        None => true,
        Some(condition) => Expression::parse_stored(condition, &NAMES)
            .and_then(|e| e.is_true(&json!({ "values": condition_values(values) })))
            .unwrap_or(false),
    }
}

// --------------------------------------------------------------------- list

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only the forms that run this command.
    command: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct ListOutput {
    /// The forms you may use, by title; with form:manage, every form, and
    /// `broken` on one that no longer fits its command.
    items: Vec<Form>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = ListOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "form.list",
            "List the forms you may use: shared with a role you hold or with everyone, whose \
             command you may run. With form:manage, every form, marking those that no longer \
             fit their command's input.",
        )
        .resource("form")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<ListOutput> {
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM form_def WHERE ($1::text IS NULL OR command = $1)
             ORDER BY title, name"
        ))
        .bind(&input.command)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let roles = my_roles(ctx).await?;
        let manager = ctx.actor.can_global(MANAGE);
        let mut items = vec![];
        for row in rows {
            let broken = broken(ctx, &row);
            if manager {
                items.push(row.form(broken));
            } else if broken.is_none() && usable(ctx, &row, &roles) {
                items.push(row.form(None));
            }
        }
        Ok(ListOutput { items })
    }
}

// ------------------------------------------------------------------- submit

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SubmitInput {
    /// The form's name.
    name: String,
    /// What was filled in, by field name. A field left out takes its
    /// default; a field that does not show is not sent.
    #[serde(default)]
    values: Map<String, Value>,
    /// Run the command and roll it back, to see what it would do.
    #[serde(default)]
    preview: bool,
    /// Passed on to the command: sending the form again with the same key
    /// and values runs it once.
    idempotency_key: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct SubmitOutput {
    /// The command that ran.
    command: String,
    /// The input it ran with.
    input: Value,
    /// What it returned.
    output: Value,
    preview: bool,
    /// The command waits for approval instead of having run.
    pending_approval: bool,
    /// The key was used before: this is what the first run returned.
    replayed: bool,
}

struct Submit;

#[async_trait]
impl Command for Submit {
    type Input = SubmitInput;
    type Output = SubmitOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "form.submit",
            "Send a form: run its one command, as you, with what was filled in. Fields that do \
             not show are left out, defaults fill what was left empty, scanned codes are looked \
             up, and the command runs under your rights, policies and approvals, on record as \
             your command. `preview: true` runs it and rolls back. Refused when the command's \
             input changed so that the form no longer fits.",
        )
        .label("Send form")
        .resource("form")
        .target(false)
        // Its own `preview` is passed to the command it runs; a preview of
        // this command would not reach that one.
        .no_preview()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SubmitInput) -> Result<SubmitOutput> {
        // Reached only where a handler is run without the executor, such as
        // the run of an approved request: [`crate::command::execute_with`]
        // sends `form.submit` to [`submit`], which lets go of its
        // connection before the command runs. Here the command runs while
        // this one's transaction holds a connection of its own.
        ctx.no_change();
        let prepared = prepare(ctx, input, None).await?;
        let outcome = crate::command::execute_with(
            ctx.kernel,
            ctx.actor,
            &prepared.command,
            prepared.input.clone(),
            prepared.options.clone(),
        )
        .await?;
        Ok(prepared.output(outcome))
    }
}

/// The name of the command that sends a form.
pub(crate) const SUBMIT: &str = "form.submit";

/// A form made ready to send: the command, its input and how it runs.
struct Prepared {
    command: String,
    input: Value,
    options: Options,
    preview: bool,
}

impl Prepared {
    fn output(self, outcome: crate::command::Outcome) -> SubmitOutput {
        SubmitOutput {
            command: self.command,
            input: self.input,
            output: outcome.output,
            preview: self.preview,
            pending_approval: outcome.pending_approval,
            replayed: outcome.replayed,
        }
    }
}

/// Send a form, as [`crate::command::execute_with`] runs `form.submit`.
///
/// The form is read, checked and filled in on a connection taken from the
/// pool for that alone and given back before its command runs, so that a
/// form sent never holds one connection while waiting for another: with
/// as many forms sent at once as the pool has connections, each would hold
/// one and wait for a second that never comes. The form changes nothing
/// itself, so it needs no transaction: the command it runs is on record,
/// with its own transaction, key and audit. A form refused before its
/// command runs is on record as a failed `form.submit`.
pub(crate) fn submit<'a>(
    kernel: &'a crate::Kernel,
    actor: &'a crate::authz::Actor,
    entry: &'a crate::registry::CommandEntry,
    input: Value,
    options: Options,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<crate::command::Outcome>> + Send + 'a>>
{
    // A boxed future of a named type: the executor awaits this, and this
    // the executor.
    Box::pin(async move {
        let recorded = input.clone();
        let prepared = match prepare_alone(kernel, actor, entry, input, &options).await {
            Ok(prepared) => prepared,
            Err(error) => {
                if !options.preview {
                    crate::command::record_refusal(
                        kernel, actor, SUBMIT, &recorded, &error, &options,
                    )
                    .await;
                }
                return Err(error);
            }
        };
        let outcome = crate::command::execute_with(
            kernel,
            actor,
            &prepared.command,
            prepared.input.clone(),
            prepared.options.clone(),
        )
        .await?;
        let (existing, replayed) = (outcome.existing, outcome.replayed);
        let output = serde_json::to_value(prepared.output(outcome)).map_err(Error::internal)?;
        Ok(crate::command::Outcome {
            output,
            existing,
            // A key sent with the form is the command's key: a replay of
            // the command is a replay of the form.
            replayed,
            // The form was sent; whether its command waits is in its output.
            pending_approval: false,
        })
    })
}

/// [`prepare`] on a connection of its own, returned to the pool when done.
async fn prepare_alone(
    kernel: &crate::Kernel,
    actor: &crate::authz::Actor,
    entry: &crate::registry::CommandEntry,
    input: Value,
    options: &Options,
) -> Result<Prepared> {
    // What the executor checks before any handler runs.
    actor.require_command(SUBMIT)?;
    crate::acting::require_person(actor, &entry.meta)?;
    if options.preview {
        return Err(Error::validation(
            "form.submit cannot be previewed as a call; send it with `preview: true` in its \
             input",
        ));
    }
    let input: SubmitInput = crate::input::parse(input, "input")?;
    let mut conn = kernel.pool().acquire().await?;
    let mut ctx = Ctx::internal(&mut conn, actor, kernel, SUBMIT);
    ctx.origin = options.origin.clone();
    ctx.view = options.view;
    prepare(&mut ctx, input, options.idempotency_key.clone()).await
}

/// Read the form, check it still fits, and fill in its command's input.
/// `outer_key` is the key the form was sent with, used when its input
/// names none.
async fn prepare(
    ctx: &mut Ctx<'_>,
    input: SubmitInput,
    outer_key: Option<String>,
) -> Result<Prepared> {
    let row = visible(ctx, &input.name).await?;
    if let Some(why) = broken(ctx, &row) {
        return Err(refuse_broken(&row, why));
    }
    let command_name = row.command.clone();
    let schema = ctx
        .kernel
        .registry()
        .command(&command_name)?
        .meta
        .input_schema
        .clone();
    let form = row.form(None);
    let fields: BTreeMap<&str, &FormField> = form
        .definition
        .fields
        .iter()
        .map(|f| (f.name.as_str(), f))
        .collect();
    if let Some(unknown) = input
        .values
        .keys()
        .find(|k| !fields.contains_key(k.as_str()))
    {
        return Err(Error::field(
            "values",
            format!("names '{unknown}', which is not a field of the form"),
        ));
    }
    let mut values = defaults(&form.definition);
    for (name, value) in &input.values {
        values.insert(name.clone(), value.clone());
    }
    let mut command_input = Map::new();
    for (path, value) in &form.definition.fixed {
        put(&mut command_input, path, value.clone());
    }
    for field in &form.definition.fields {
        if !shows(field, &values) {
            continue;
        }
        let value = values.get(&field.name).cloned().unwrap_or(Value::Null);
        let value = value_of(field, &value).map_err(|why| Error::field(&field.name, why))?;
        let Some(mut value) = value else {
            if field.required {
                return Err(Error::field(&field.name, "is required"));
            }
            continue;
        };
        if let (Some(lookup), Value::String(code)) = (&field.lookup, &value)
            && Uuid::parse_str(code).is_err()
        {
            value = json!(look_up(ctx, lookup, &field.name, code).await?);
        }
        if field.kind == FieldKind::Number {
            value = number_for(&schema, &field.name, value);
        }
        put(&mut command_input, &field.name, value);
    }
    let options = Options {
        // A key of its own, so that it never meets a key the caller used
        // for anything else.
        idempotency_key: input
            .idempotency_key
            .or(outer_key)
            .map(|key| format!("form:{}:{key}", input.name)),
        preview: input.preview,
        view: ctx.view,
        origin: ctx.origin().clone(),
    };
    Ok(Prepared {
        command: command_name,
        input: Value::Object(command_input),
        options,
        preview: input.preview,
    })
}

/// The id of the one record of `lookup.entity` whose `lookup.field` is
/// `code`, as the actor may read it.
async fn look_up(ctx: &mut Ctx<'_>, lookup: &Lookup, field: &str, code: &str) -> Result<Uuid> {
    let query = crate::entity::ListQuery {
        filters: vec![(lookup.field.clone(), code.to_owned())],
        limit: Some(2),
        skip_total: true,
        ..Default::default()
    };
    let page = crate::entity::list(ctx, &lookup.entity, &query)
        .await
        .map_err(|_| {
            Error::field(
                field,
                format!("'{code}' names no {} you may read", lookup.entity),
            )
        })?;
    match page.items.as_slice() {
        [one] => one["id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| Error::internal("a record without an id")),
        [] => Err(Error::field(
            field,
            format!("'{code}' names no {} you may read", lookup.entity),
        )),
        _ => Err(Error::field(
            field,
            format!("'{code}' names more than one {}", lookup.entity),
        )),
    }
}

// ------------------------------------------------------------------- delete

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    /// The form's name.
    name: String,
}

struct Delete;

#[async_trait]
impl Command for Delete {
    type Input = DeleteInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "form.delete",
            "Delete a form. What it sent stays on record as the commands it ran. Takes \
             form:manage.",
        )
        .resource("form")
        .target(false)
        .destructive()
        .permission(MANAGE)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DeleteInput) -> Result<Value> {
        ctx.actor.require_global(MANAGE)?;
        let deleted: Option<Uuid> =
            sqlx::query_scalar("DELETE FROM form_def WHERE name = $1 RETURNING id")
                .bind(&input.name)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        match deleted {
            Some(id) => Ok(json!({ "deleted": id })),
            None => Err(Error::not_found("form")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(name: &str, kind: FieldKind) -> FormField {
        FormField {
            name: name.into(),
            label: name.into(),
            kind,
            required: false,
            default: None,
            help: None,
            options: vec![],
            visible_when: None,
            lookup: None,
        }
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "qty": { "type": "string" },
                "note": { "type": ["string", "null"] },
                "urgent": { "type": "boolean" },
                "reason": { "$ref": "#/$defs/Reason" },
                "data": { "type": "object", "additionalProperties": true },
            },
            "required": ["qty", "data"],
            "additionalProperties": false,
            "$defs": { "Reason": { "type": "string", "enum": ["damaged", "lost"] } },
        })
    }

    #[test]
    fn a_form_fits_the_input_it_fills() {
        let mut definition = Definition {
            fields: vec![
                field("qty", FieldKind::Number),
                field("data.code", FieldKind::Scan),
            ],
            ..Default::default()
        };
        assert_eq!(misfit(&schema(), &definition), None);
        let mut choice = field("reason", FieldKind::Choice);
        choice.options = vec!["damaged".into(), "stolen".into()];
        definition.fields.push(choice);
        assert!(misfit(&schema(), &definition).unwrap().contains("stolen"));
        definition.fields.pop();
        definition.fields.push(field("urgent", FieldKind::Text));
        assert!(misfit(&schema(), &definition).unwrap().contains("boolean"));
        definition.fields.pop();
        definition.fields.push(field("nope", FieldKind::Text));
        assert!(
            misfit(&schema(), &definition)
                .unwrap()
                .contains("has no 'nope'")
        );
        definition.fields.pop();
        definition.fields.remove(1);
        assert!(
            misfit(&schema(), &definition)
                .unwrap()
                .contains("requires 'data'")
        );
        definition.fixed.insert("data".into(), json!({"kind": "x"}));
        assert_eq!(misfit(&schema(), &definition), None);
    }

    #[test]
    fn a_condition_reads_the_values_nested() {
        let mut f = field("data.code", FieldKind::Text);
        f.visible_when = Some("values.data.kind == 'a'".into());
        let mut values = Map::new();
        assert!(!shows(&f, &values));
        values.insert("data.kind".into(), json!("a"));
        assert!(shows(&f, &values));
    }
}
