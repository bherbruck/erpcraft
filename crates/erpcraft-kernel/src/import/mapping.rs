//! A mapping: how the rows of a file become the input of a command.
//!
//! Each field of the mapping writes one path of the input from a column
//! or a constant, after simple steps: trim, a value map (code to code), a
//! type (decimal with a decimal comma, a date in a stated format, a whole
//! number, yes/no, JSON), and an `$external` reference for a link to a
//! record another system's id names. A path with `[]` in it is a line:
//! `body.lines[].qty` writes `qty` of one line per row. Rows that share
//! the value of the `group_by` column are one unit: one command with the
//! header from the first row and a line from each row. A `key` makes the
//! create `$external_key`, so that a file run twice creates its records
//! once.

use std::collections::BTreeMap;

use erpcraft_core::{Decimal, Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::read::{Sheet, cell_text};
use crate::registry::Registry;

/// The most fields a mapping has.
const MAX_FIELDS: usize = 500;

/// How the rows of a file become commands.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    /// The command each unit runs: a create, an update or an upsert, such
    /// as `entity.create`, `document.create` or a module's command.
    pub command: String,
    /// The command that changes a record a `key` already names, when
    /// `on_existing` is `update`: `entity.update`, `document.update` or a
    /// module's. It takes the fields of the mapped input that it knows,
    /// and the record's `id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_command: Option<String>,
    /// What a row whose key names a record already does: `skip` (the
    /// default) leaves the record as it is; `update` runs
    /// `update_command` on it.
    #[serde(default)]
    pub on_existing: OnExisting,
    /// The id the other system knows each record by, made the create's
    /// `$external_key`: a second run of the file creates nothing twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<KeySpec>,
    /// A column whose equal values make one unit: a document from its
    /// rows, the header from the first, a line from each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<String>,
    /// Commands run after each unit's command, each with the `id` of the
    /// record it made or found, such as `journal_entry.post`. One the
    /// record's state no longer allows is not run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub then: Vec<String>,
    /// Where each part of the input comes from.
    pub fields: Vec<FieldMap>,
}

/// See [`Mapping::on_existing`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnExisting {
    #[default]
    Skip,
    Update,
}

/// See [`Mapping::key`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeySpec {
    /// The external system's code (an `external_system` record).
    pub system: String,
    /// The column holding the id.
    pub column: String,
}

/// One part of the input.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FieldMap {
    /// Where the value goes, dotted: `data.code`, `doc_date`,
    /// `body.lines[].qty` for a field of each line.
    pub path: String,
    /// The column the value comes from. Give this or `value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<String>,
    /// A constant, the same for every row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// What the text becomes: `text` (the default), `decimal`, `integer`,
    /// `bool`, `date` or `json`.
    #[serde(default, rename = "type")]
    pub kind: Kind,
    /// Strip spaces around the text; on unless false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trim: Option<bool>,
    /// For a date: the format it is written in, such as `%d.%m.%Y`;
    /// `%Y-%m-%d` when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_format: Option<String>,
    /// For a decimal: a comma separates the decimals and a point the
    /// thousands, `1.234,5`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub decimal_comma: bool,
    /// Values replaced by others, such as an old code by a new one. A
    /// value not in the map is an error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<Map<String, Value>>,
    /// What an empty cell becomes. Without it, an empty cell leaves the
    /// path out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    /// An empty cell is an error.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// The value is another system's id of a record: it becomes an
    /// `$external` reference to that record.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalRef>,
}

/// See [`FieldMap::kind`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    #[default]
    Text,
    Decimal,
    Integer,
    Bool,
    Date,
    Json,
}

/// See [`FieldMap::external`].
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalRef {
    /// The external system's code.
    pub system: String,
    /// The entity or document type the id names, such as `item`.
    pub resource: String,
    /// The company of the record, when the key is per company.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub company_id: Option<uuid::Uuid>,
}

/// What went wrong with a row, as an import reports it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct RowError {
    /// The line of the file, counted from 1 with the header as line 1.
    /// None: the whole unit.
    pub line: Option<u32>,
    /// The column, when the error is about one.
    pub column: Option<String>,
    /// The field of the command's input.
    pub field: Option<String>,
    /// A stable code: `validation`, `forbidden`, `not_found`, `conflict`,
    /// `mapping`.
    pub code: String,
    pub message: String,
}

impl RowError {
    fn mapping(line: u32, field: &FieldMap, message: impl Into<String>) -> RowError {
        RowError {
            line: Some(line),
            column: field.column.clone(),
            field: Some(field.path.clone()),
            code: "mapping".into(),
            message: message.into(),
        }
    }
}

/// One unit of a file: the rows (by index) that make one command.
#[derive(Debug, Clone)]
pub(crate) struct Unit {
    pub rows: Vec<usize>,
}

/// A path split at its `[]`: the array, and the path in each element.
fn split_line_path(path: &str) -> Option<(&str, &str)> {
    path.split_once("[]")
        .map(|(array, rest)| (array, rest.trim_start_matches('.')))
}

fn valid_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split("[]").collect();
    if parts.len() > 2 || path.is_empty() {
        return false;
    }
    let segments = |text: &str| {
        text.split('.')
            .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    };
    match parts.as_slice() {
        [whole] => segments(whole) && !whole.starts_with('$'),
        [array, rest] => segments(array) && segments(rest.trim_start_matches('.')),
        _ => false,
    }
}

impl Mapping {
    /// The resource a create of this mapping keys: the entity, the
    /// document type, or what its command declares it creates.
    pub(crate) fn created_resource(&self, registry: &Registry) -> Option<String> {
        let constant = |path: &str| {
            self.fields
                .iter()
                .find(|f| f.path == path)
                .and_then(|f| f.value.as_ref())
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        match self.command.as_str() {
            "entity.create" => constant("entity"),
            "document.create" => constant("doc_type"),
            other => registry
                .command(other)
                .ok()
                .and_then(|entry| entry.meta.creates.clone()),
        }
    }

    /// Check the mapping on its own, and, given the file's columns, that
    /// every column it names is there.
    pub(crate) fn check(&self, registry: &Registry, columns: Option<&[String]>) -> Result<()> {
        let field = |name: &str, message: String| Err(Error::field(name, message));
        let command = |name: &str, what: &str| -> Result<()> {
            match registry.command(name) {
                Ok(entry) if !entry.meta.read_only => Ok(()),
                Ok(_) => field(
                    what,
                    format!(
                        "names {name}, which only reads; an import runs a command that changes something"
                    ),
                ),
                Err(_) => field(what, format!("names no command: {name}")),
            }
        };
        command(&self.command, "mapping.command")?;
        if let Some(update) = &self.update_command {
            command(update, "mapping.update_command")?;
        }
        for then in &self.then {
            command(then, "mapping.then")?;
        }
        if self.on_existing == OnExisting::Update {
            if self.update_command.is_none() {
                return field(
                    "mapping.update_command",
                    "is needed when on_existing is update".into(),
                );
            }
            if self.key.is_none() {
                return field(
                    "mapping.key",
                    "is needed when on_existing is update: the key says which record a row is"
                        .into(),
                );
            }
        }
        if let Some(key) = &self.key {
            if key.system.trim().is_empty() {
                return field("mapping.key.system", "is empty".into());
            }
            if self.created_resource(registry).is_none() {
                return field(
                    "mapping.key",
                    format!(
                        "is taken only by a command that creates a record (entity.create or \
                         document.create with a constant entity or doc_type, or one that \
                         declares what it creates); {} does not",
                        self.command
                    ),
                );
            }
        }
        if self.fields.is_empty() || self.fields.len() > MAX_FIELDS {
            return field(
                "mapping.fields",
                format!("must hold 1 to {MAX_FIELDS} fields"),
            );
        }
        let mut paths = std::collections::BTreeSet::new();
        for (index, f) in self.fields.iter().enumerate() {
            let name = format!("mapping.fields.{index}");
            if !valid_path(&f.path) {
                return field(
                    &name,
                    format!(
                        "has the path '{}'; a path is dotted names with at most one [] for a \
                         line, such as data.code or body.lines[].qty",
                        f.path
                    ),
                );
            }
            if !paths.insert(f.path.as_str()) {
                return field(&name, format!("writes '{}' a second time", f.path));
            }
            if f.column.is_some() == f.value.is_some() {
                return field(&name, "takes a column or a value, one of the two".into());
            }
            if let Some(format) = &f.date_format
                && chrono::format::StrftimeItems::new(format)
                    .any(|item| matches!(item, chrono::format::Item::Error))
            {
                return field(
                    &name,
                    format!("has the date format '{format}', which is not one"),
                );
            }
            if let Some(external) = &f.external
                && (external.system.trim().is_empty() || external.resource.trim().is_empty())
            {
                return field(&name, "needs the external system and resource".into());
            }
        }
        if let Some(columns) = columns {
            let mut named: Vec<(&str, String)> = self
                .fields
                .iter()
                .enumerate()
                .filter_map(|(i, f)| {
                    f.column
                        .as_deref()
                        .map(|c| (c, format!("mapping.fields.{i}")))
                })
                .collect();
            if let Some(key) = &self.key {
                named.push((&key.column, "mapping.key.column".into()));
            }
            if let Some(group) = &self.group_by {
                named.push((group, "mapping.group_by".into()));
            }
            for (column, at) in named {
                if !columns.iter().any(|c| c == column) {
                    return field(
                        &at,
                        format!(
                            "names the column '{column}', which the file does not have; it has {}",
                            columns.join(", ")
                        ),
                    );
                }
            }
        }
        Ok(())
    }

    /// The units of a file: one per row, or one per value of `group_by`
    /// in the order each first appears.
    pub(crate) fn units(&self, sheet: &Sheet) -> Vec<Unit> {
        let Some(column) = self.group_by.as_deref().and_then(|c| sheet.column(c)) else {
            return (0..sheet.rows.len())
                .map(|i| Unit { rows: vec![i] })
                .collect();
        };
        let mut order: Vec<Unit> = vec![];
        let mut by_value: BTreeMap<String, usize> = BTreeMap::new();
        for (index, row) in sheet.rows.iter().enumerate() {
            let value = cell_text(&row.cells[column]).trim().to_owned();
            // A row without a group value is a unit of its own, and fails.
            if value.is_empty() {
                order.push(Unit { rows: vec![index] });
                continue;
            }
            match by_value.get(&value) {
                Some(&at) => order[at].rows.push(index),
                None => {
                    by_value.insert(value, order.len());
                    order.push(Unit { rows: vec![index] });
                }
            }
        }
        order
    }

    /// The command input of a unit, and the external id it is keyed by,
    /// or what is wrong with its rows.
    pub(crate) fn build(
        &self,
        sheet: &Sheet,
        unit: &Unit,
    ) -> std::result::Result<(Value, Option<String>), Vec<RowError>> {
        let mut errors = vec![];
        let mut input = Value::Object(Map::new());
        let first = &sheet.rows[unit.rows[0]];
        if let Some(group) = self.group_by.as_deref().and_then(|c| sheet.column(c))
            && cell_text(&first.cells[group]).trim().is_empty()
        {
            errors.push(RowError {
                line: Some(first.line),
                column: self.group_by.clone(),
                field: None,
                code: "mapping".into(),
                message: "the column that groups the rows is empty".into(),
            });
        }
        // The header: from the first row, the same in every row.
        for f in self
            .fields
            .iter()
            .filter(|f| split_line_path(&f.path).is_none())
        {
            let mut value = None;
            for (n, &index) in unit.rows.iter().enumerate() {
                let row = &sheet.rows[index];
                match self.value_of(sheet, row, f) {
                    Err(error) => {
                        errors.push(error);
                        break;
                    }
                    Ok(v) if n == 0 => value = Some(v),
                    Ok(v) => {
                        if Some(&v) != value.as_ref() {
                            errors.push(RowError::mapping(
                                row.line,
                                f,
                                "differs from the first row of its group; a field of the header \
                                 is the same in every row",
                            ));
                            break;
                        }
                    }
                }
            }
            if let Some(Some(value)) = value {
                set_path(&mut input, &f.path, value);
            }
        }
        // The lines: one per row, in each array a field names.
        let mut arrays: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
        for &index in &unit.rows {
            let row = &sheet.rows[index];
            let mut elements: BTreeMap<&str, Value> = BTreeMap::new();
            for f in &self.fields {
                let Some((array, rest)) = split_line_path(&f.path) else {
                    continue;
                };
                match self.value_of(sheet, row, f) {
                    Err(error) => errors.push(error),
                    Ok(None) => {}
                    Ok(Some(value)) => set_path(
                        elements.entry(array).or_insert_with(|| json!({})),
                        rest,
                        value,
                    ),
                }
            }
            for f in &self.fields {
                if let Some((array, _)) = split_line_path(&f.path) {
                    let element = elements.remove(array);
                    if let Some(element) = element {
                        arrays.entry(array).or_default().push(element);
                    }
                }
            }
        }
        for (array, elements) in arrays {
            set_path(&mut input, array, Value::Array(elements));
        }
        let key = match &self.key {
            None => None,
            Some(key) => {
                let id = sheet
                    .column(&key.column)
                    .map(|c| cell_text(&first.cells[c]).trim().to_owned())
                    .unwrap_or_default();
                if id.is_empty() {
                    errors.push(RowError {
                        line: Some(first.line),
                        column: Some(key.column.clone()),
                        field: Some("$external_key".into()),
                        code: "mapping".into(),
                        message: "the key column is empty".into(),
                    });
                    None
                } else {
                    input["$external_key"] = json!({ "system": key.system, "id": id });
                    Some(id)
                }
            }
        };
        if errors.is_empty() {
            Ok((input, key))
        } else {
            Err(errors)
        }
    }

    /// The value one field takes from one row: `None` to leave it out.
    fn value_of(
        &self,
        sheet: &Sheet,
        row: &super::read::Row,
        f: &FieldMap,
    ) -> std::result::Result<Option<Value>, RowError> {
        let raw = match (&f.value, &f.column) {
            (Some(value), _) => return Ok(Some(value.clone())),
            (None, Some(column)) => sheet
                .column(column)
                .map_or(Value::Null, |c| row.cells[c].clone()),
            (None, None) => Value::Null,
        };
        let raw = match raw {
            Value::String(text) if f.trim != Some(false) => Value::String(text.trim().to_owned()),
            other => other,
        };
        let empty = raw.is_null() || raw.as_str().is_some_and(str::is_empty);
        if empty {
            if f.required {
                return Err(RowError::mapping(
                    row.line,
                    f,
                    "is empty, and a value is needed",
                ));
            }
            return Ok(f.default.clone());
        }
        if let Some(map) = &f.map {
            let text = cell_text(&raw);
            return match map.get(&text) {
                Some(value) => Ok(Some(self.external(f, value.clone()))),
                None => Err(RowError::mapping(
                    row.line,
                    f,
                    format!("has the value '{text}', which the mapping's value map does not name"),
                )),
            };
        }
        let value = convert(&raw, f).map_err(|message| RowError::mapping(row.line, f, message))?;
        Ok(Some(self.external(f, value)))
    }

    fn external(&self, f: &FieldMap, value: Value) -> Value {
        match &f.external {
            None => value,
            Some(external) => {
                let mut reference = json!({
                    "system": external.system,
                    "resource": external.resource,
                    "id": cell_text(&value),
                });
                if let Some(company) = external.company_id {
                    reference["company_id"] = json!(company);
                }
                json!({ "$external": reference })
            }
        }
    }

    /// The column a field of the command's input comes from, by its path
    /// as an error names it (`data.code`, `code`, `lines.2.qty`).
    pub(crate) fn column_of(&self, field: &str) -> Option<String> {
        let plain: Vec<&str> = field
            .split('.')
            .filter(|s| s.parse::<usize>().is_err())
            .collect();
        let plain = plain.join(".");
        self.fields
            .iter()
            .find(|f| {
                let path = f.path.replace("[]", "");
                path == plain || path.ends_with(&format!(".{plain}"))
            })
            .and_then(|f| f.column.clone())
    }
}

/// Text to a typed value.
fn convert(raw: &Value, f: &FieldMap) -> std::result::Result<Value, String> {
    let text = cell_text(raw);
    match f.kind {
        Kind::Text => Ok(match raw {
            Value::String(_) | Value::Number(_) => Value::String(text),
            other => other.clone(),
        }),
        Kind::Decimal => {
            let parsed = match raw {
                // A number the file holds as one (a sheet's, a JSON line's).
                Value::Number(_) => text
                    .parse::<Decimal>()
                    .or_else(|_| Decimal::from_scientific(&text))
                    .ok(),
                _ => parse_decimal(&text, f.decimal_comma),
            };
            let parsed = parsed.ok_or_else(|| {
                if f.decimal_comma {
                    format!(
                        "has '{text}', which is not a number written with a decimal comma \
                         (thousands may be grouped by threes with . ' or a space)"
                    )
                } else {
                    format!(
                        "has '{text}', which is not a number written with a decimal point \
                         (thousands may be grouped by threes with , ' or a space); \
                         a decimal comma needs decimal_comma"
                    )
                }
            })?;
            Ok(Value::String(parsed.normalize().to_string()))
        }
        Kind::Integer => {
            let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
            cleaned
                .parse::<i64>()
                .map(Value::from)
                .map_err(|_| format!("has '{text}', which is not a whole number"))
        }
        Kind::Bool => match raw {
            Value::Bool(b) => Ok(Value::Bool(*b)),
            _ => match text.to_ascii_lowercase().as_str() {
                "true" | "yes" | "y" | "1" | "x" | "on" => Ok(Value::Bool(true)),
                "false" | "no" | "n" | "0" | "off" => Ok(Value::Bool(false)),
                _ => Err(format!("has '{text}', which is neither yes nor no")),
            },
        },
        Kind::Date => {
            let format = f.date_format.as_deref().unwrap_or("%Y-%m-%d");
            // A sheet's date cell is read as YYYY-MM-DD, whatever it shows.
            let date = chrono::NaiveDate::parse_from_str(&text, format)
                .or_else(|_| chrono::NaiveDate::parse_from_str(&text, "%Y-%m-%d"))
                .or_else(|_| {
                    chrono::NaiveDateTime::parse_from_str(&text, "%Y-%m-%dT%H:%M:%S")
                        .map(|t| t.date())
                })
                .map_err(|_| format!("has '{text}', which is not a date written as {format}"))?;
            Ok(Value::String(date.format("%Y-%m-%d").to_string()))
        }
        Kind::Json => match raw {
            Value::String(text) => {
                serde_json::from_str(text).map_err(|_| format!("has '{text}', which is not JSON"))
            }
            other => Ok(other.clone()),
        },
    }
}

/// A number as text: a sign before it or after it, a decimal point (a
/// comma with `decimal_comma`), and thousands grouped by threes with the
/// other of the two, an apostrophe or a space. Grouping that is not by
/// threes is refused rather than guessed at: `1,5` is not fifteen.
fn parse_decimal(text: &str, decimal_comma: bool) -> Option<Decimal> {
    let (mark, groups): (char, &[char]) = if decimal_comma {
        (',', &['.', '\'', ' ', '\u{a0}', '\u{202f}'])
    } else {
        ('.', &[',', '\'', ' ', '\u{a0}', '\u{202f}'])
    };
    let mut text = text.trim().to_owned();
    // A sign after the number, as some systems write it.
    if let Some(number) = text.strip_suffix('-') {
        text = format!("-{}", number.trim_end());
    }
    let (sign, body) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.strip_prefix('+').unwrap_or(&text)),
    };
    if body.contains(['e', 'E']) {
        // Scientific notation: no grouping.
        if body.contains(groups) {
            return None;
        }
        let plain = body.replace(mark, ".");
        return Decimal::from_scientific(&format!("{sign}{plain}")).ok();
    }
    let mut parts = body.split(mark);
    let whole = parts.next().unwrap_or_default();
    let fraction = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let digits = |s: &str| s.chars().all(|c| c.is_ascii_digit());
    if let Some(fraction) = fraction
        && !digits(fraction)
    {
        return None;
    }
    let whole_digits = match whole.chars().find(|c| groups.contains(c)) {
        None if digits(whole) => whole.to_owned(),
        None => return None,
        Some(separator) => {
            let mut groups_of = whole.split(separator);
            let first = groups_of.next().unwrap_or_default();
            if first.is_empty() || first.len() > 3 || !digits(first) {
                return None;
            }
            let mut out = first.to_owned();
            for group in groups_of {
                if group.len() != 3 || !digits(group) {
                    return None;
                }
                out.push_str(group);
            }
            out
        }
    };
    let fraction = fraction.unwrap_or_default();
    if whole_digits.is_empty() && fraction.is_empty() {
        return None;
    }
    let whole_digits = if whole_digits.is_empty() {
        "0".to_owned()
    } else {
        whole_digits
    };
    let plain = if fraction.is_empty() {
        format!("{sign}{whole_digits}")
    } else {
        format!("{sign}{whole_digits}.{fraction}")
    };
    plain.parse::<Decimal>().ok()
}

/// Write `value` at a dotted path, making the objects on the way.
pub(crate) fn set_path(target: &mut Value, path: &str, value: Value) {
    let mut at = target;
    let mut parts = path.split('.').peekable();
    while let Some(part) = parts.next() {
        if !at.is_object() {
            *at = json!({});
        }
        let map = at.as_object_mut().expect("an object");
        if parts.peek().is_none() {
            map.insert(part.to_owned(), value);
            return;
        }
        at = map.entry(part.to_owned()).or_insert_with(|| json!({}));
    }
}

#[cfg(test)]
mod tests {
    use super::super::read::{Format, read};
    use super::*;

    fn mapping(value: Value) -> Mapping {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn rows_grouped_make_a_header_and_lines() {
        let sheet = read(
            b"order,date,item,qty\nA,31.12.2025,X,\"1.234,5\"\nB,01.01.2026,Y,2\nA,31.12.2025,Z,3\n",
            Format::Csv,
            None,
            None,
            100,
        )
        .unwrap();
        let m = mapping(json!({
            "command": "document.create",
            "group_by": "order",
            "key": { "system": "old", "column": "order" },
            "fields": [
                { "path": "doc_type", "value": "sales_order" },
                { "path": "doc_date", "column": "date", "type": "date", "date_format": "%d.%m.%Y" },
                { "path": "body.lines[].item_id", "column": "item",
                  "external": { "system": "old", "resource": "item" } },
                { "path": "body.lines[].qty", "column": "qty", "type": "decimal",
                  "decimal_comma": true },
            ],
        }));
        let units = m.units(&sheet);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].rows, [0, 2]);
        let (input, key) = m.build(&sheet, &units[0]).unwrap();
        assert_eq!(key.as_deref(), Some("A"));
        assert_eq!(input["doc_date"], "2025-12-31");
        assert_eq!(input["body"]["lines"][0]["qty"], "1234.5");
        assert_eq!(input["body"]["lines"][1]["qty"], "3");
        assert_eq!(input["body"]["lines"][1]["item_id"]["$external"]["id"], "Z");
        assert_eq!(input["$external_key"]["id"], "A");
        assert_eq!(m.column_of("lines.1.qty").as_deref(), Some("qty"));
    }

    #[test]
    fn a_header_field_that_differs_within_a_group_is_an_error() {
        let sheet = read(b"o,d\nA,1\nA,2\n", Format::Csv, None, None, 10).unwrap();
        let m = mapping(json!({
            "command": "document.create", "group_by": "o",
            "fields": [{ "path": "memo", "column": "d" }],
        }));
        let errors = m.build(&sheet, &m.units(&sheet)[0]).unwrap_err();
        assert_eq!(errors[0].line, Some(3));
        assert_eq!(errors[0].column.as_deref(), Some("d"));
    }

    #[test]
    fn values_are_mapped_typed_and_checked() {
        let sheet = read(
            b"code,unit,active,n\n A ,EA,yes,x\n",
            Format::Csv,
            None,
            None,
            10,
        )
        .unwrap();
        let m = mapping(json!({
            "command": "entity.create",
            "fields": [
                { "path": "data.code", "column": "code" },
                { "path": "data.unit", "column": "unit", "map": { "EA": "each" } },
                { "path": "data.active", "column": "active", "type": "bool" },
                { "path": "data.n", "column": "n", "type": "integer" },
                { "path": "data.note", "column": "code", "required": true, "trim": false },
            ],
        }));
        let errors = m.build(&sheet, &m.units(&sheet)[0]).unwrap_err();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].field.as_deref(), Some("data.n"));
        assert!(errors[0].message.contains("whole number"), "{errors:?}");
        let m = mapping(json!({
            "command": "entity.create",
            "fields": [
                { "path": "data.code", "column": "code" },
                { "path": "data.unit", "column": "unit", "map": { "EA": "each" } },
                { "path": "data.active", "column": "active", "type": "bool" },
            ],
        }));
        let (input, _) = m.build(&sheet, &m.units(&sheet)[0]).unwrap();
        assert_eq!(
            input,
            json!({ "data": { "code": "A", "unit": "each", "active": true } })
        );
    }

    #[test]
    fn decimals_group_by_threes_or_are_refused() {
        let point = |t: &str| parse_decimal(t, false).map(|d| d.normalize().to_string());
        let comma = |t: &str| parse_decimal(t, true).map(|d| d.normalize().to_string());
        assert_eq!(point("1,234.5").as_deref(), Some("1234.5"));
        assert_eq!(point("1 234 567").as_deref(), Some("1234567"));
        assert_eq!(point("12'345.75-").as_deref(), Some("-12345.75"));
        assert_eq!(point(".5").as_deref(), Some("0.5"));
        assert_eq!(point("1.5E3").as_deref(), Some("1500"));
        // A comma not grouping by threes is no thousands separator.
        assert_eq!(point("1,5"), None);
        assert_eq!(point("1,23,456"), None);
        assert_eq!(point("1.2.3"), None);
        assert_eq!(point("12a"), None);
        assert_eq!(comma("1.234,5").as_deref(), Some("1234.5"));
        assert_eq!(comma("1,5").as_deref(), Some("1.5"));
        assert_eq!(comma("1.5"), None);
        assert_eq!(comma("-0,25").as_deref(), Some("-0.25"));

        let sheet = read(b"q\n\"1,5\"\n", Format::Csv, None, None, 10).unwrap();
        let m = mapping(json!({
            "command": "entity.create",
            "fields": [{ "path": "data.q", "column": "q", "type": "decimal" }],
        }));
        let errors = m.build(&sheet, &m.units(&sheet)[0]).unwrap_err();
        assert!(errors[0].message.contains("decimal_comma"), "{errors:?}");
    }

    #[test]
    fn paths_are_checked() {
        assert!(valid_path("data.code"));
        assert!(valid_path("body.lines[].qty"));
        assert!(!valid_path("body.lines[].x[].y"));
        assert!(!valid_path("$external_key"));
        assert!(!valid_path("data..code"));
    }
}
