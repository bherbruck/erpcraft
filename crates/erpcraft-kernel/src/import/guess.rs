//! Guessing a mapping: `import.guess_mapping`.
//!
//! From a file's column headers and the command its rows are to run, a
//! mapping to start from: each column put on the field it most likely
//! means, by rules a person can follow, and nothing else. In order of
//! weight:
//!
//! 1. a saved mapping (`import_mapping`) for the same command and record
//!    type that took a column of the same name;
//! 2. the field's name (`unit_price` for "Unit Price" or "unitPrice");
//! 3. the field's label;
//! 4. the name of a link without its `_id` (`customer` for `customer_id`);
//! 5. the header without the record type's name in front ("Customer
//!    Name" for `name` of a customer);
//! 6. a list of common synonyms ("Qty" and "Quantity" for `qty`, "VAT
//!    number" for a tax identifier, "SKU" for a code);
//! 7. every word of the field's name in the header.
//!
//! Each field takes at most one column, the best; ties go to the column
//! further left. Nothing is saved or run: a person looks at the guess,
//! corrects it, and gives it to `import.create` (with `save_as` to keep it
//! for the next file).

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx};
use crate::registry::{FieldMeta, FieldType};

/// The most columns a guess takes.
const MAX_COLUMNS: usize = 500;

/// Words a header may say for a field, by the field's name in words.
const SYNONYMS: &[(&str, &[&str])] = &[
    (
        "name",
        &[
            "description",
            "title",
            "full name",
            "display name",
            "company name",
        ],
    ),
    (
        "code",
        &[
            "id",
            "no",
            "nr",
            "num",
            "number",
            "sku",
            "ref",
            "reference",
            "key",
            "part number",
            "part no",
            "article",
            "article number",
        ],
    ),
    (
        "email",
        &["e mail", "mail", "email address", "e mail address"],
    ),
    ("phone", &["telephone", "tel", "phone number", "mobile"]),
    (
        "tax id",
        &[
            "vat",
            "vat number",
            "vat id",
            "vat no",
            "tax number",
            "tax no",
            "tin",
            "ein",
            "gst",
            "gst number",
            "abn",
        ],
    ),
    ("uom", &["unit", "units", "unit of measure", "measure"]),
    ("qty", &["quantity", "count", "amount of units"]),
    ("unit price", &["price", "sales price", "rate", "unit rate"]),
    (
        "unit cost",
        &["cost", "cost price", "purchase price", "average cost"],
    ),
    (
        "doc date",
        &[
            "date",
            "document date",
            "invoice date",
            "order date",
            "posting date",
            "entry date",
        ],
    ),
    ("due date", &["due", "payment due", "due on"]),
    ("memo", &["note", "notes", "comment", "comments", "remarks"]),
    ("description", &["text", "details", "line description"]),
    ("debit", &["dr", "debit amount"]),
    ("credit", &["cr", "credit amount"]),
    ("currency", &["ccy", "cur", "currency code"]),
    (
        "account id",
        &[
            "account",
            "gl account",
            "account code",
            "account number",
            "account no",
        ],
    ),
    (
        "item id",
        &[
            "item",
            "product",
            "article",
            "item code",
            "product code",
            "item no",
        ],
    ),
    (
        "customer id",
        &[
            "customer",
            "client",
            "customer code",
            "customer no",
            "customer number",
        ],
    ),
    (
        "vendor id",
        &[
            "vendor",
            "supplier",
            "supplier code",
            "vendor code",
            "supplier no",
        ],
    ),
    ("warehouse id", &["warehouse", "location", "store"]),
    ("postal code", &["zip", "zip code", "postcode", "post code"]),
    ("country", &["country code"]),
    ("active", &["enabled", "is active"]),
];

/// A header or a name as compared: lowercase words, a capital inside a
/// word starting a new one, anything but letters and digits between them.
pub(crate) fn words(text: &str) -> String {
    let mut out = String::new();
    let mut prev: Option<char> = None;
    for c in text.chars() {
        if c.is_alphanumeric() {
            if c.is_uppercase() && prev.is_some_and(char::is_lowercase) {
                out.push(' ');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(' ');
        }
        prev = Some(c);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A field a column can go to.
#[derive(Debug, Clone)]
struct Target {
    path: String,
    name: String,
    label: String,
    kind: Option<&'static str>,
    required: bool,
    link: bool,
}

fn kind_of(ty: &FieldType) -> Option<&'static str> {
    match ty {
        FieldType::Decimal => Some("decimal"),
        FieldType::Int => Some("integer"),
        FieldType::Bool => Some("bool"),
        FieldType::Date => Some("date"),
        FieldType::Json => Some("json"),
        _ => None,
    }
}

fn is_link(ty: &FieldType) -> bool {
    matches!(
        ty,
        FieldType::Link { .. } | FieldType::EntityLink { .. } | FieldType::DocumentLink { .. }
    )
}

fn targets_of(fields: &[FieldMeta], prefix: &str) -> Vec<Target> {
    fields
        .iter()
        .filter(|f| !f.readonly && f.name != "id" && f.name != "line_no")
        .map(|f| Target {
            path: format!("{prefix}{}", f.name),
            name: f.name.clone(),
            label: f.label.clone(),
            kind: kind_of(&f.ty),
            required: f.required,
            link: is_link(&f.ty),
        })
        .collect()
}

fn custom_targets(
    defs: &crate::custom_field::Defs,
    resource: &str,
    collection: Option<&str>,
    prefix: &str,
) -> Vec<Target> {
    defs.shown(resource, collection)
        .into_iter()
        .filter(|d| d.kind != crate::custom_field::Kind::Computed)
        .map(|d| {
            use crate::custom_field::Kind;
            Target {
                path: format!("{prefix}{}.{}", crate::custom_field::KEY, d.name),
                name: d.name.clone(),
                label: d.label.clone(),
                kind: match d.kind {
                    Kind::Number | Kind::Money => Some("decimal"),
                    Kind::Date => Some("date"),
                    Kind::YesNo => Some("bool"),
                    _ => None,
                },
                required: d.required,
                link: matches!(d.kind, Kind::Link),
            }
        })
        .collect()
}

/// The fields of a command's own input, as its schema gives them.
fn schema_targets(schema: &Value) -> Vec<Target> {
    let required: BTreeSet<&str> = schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    schema["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| !name.starts_with('$'))
        .map(|(name, property)| {
            let ty = property["type"].as_str().or_else(|| {
                property["type"]
                    .as_array()
                    .and_then(|t| t.iter().find_map(|v| v.as_str().filter(|s| *s != "null")))
            });
            Target {
                path: name.clone(),
                name: name.clone(),
                label: property["title"]
                    .as_str()
                    .map_or_else(|| crate::registry::humanize(name), str::to_owned),
                kind: match (ty, property["format"].as_str()) {
                    (_, Some("date")) => Some("date"),
                    (Some("integer"), _) => Some("integer"),
                    (Some("number"), _) => Some("decimal"),
                    (Some("boolean"), _) => Some("bool"),
                    _ => None,
                },
                required: required.contains(name.as_str()),
                link: name.ends_with("_id"),
            }
        })
        .collect()
}

/// How well a header names a target, and why: higher is better, 0 not
/// at all. `subject` is the record type in words, as a header may put it
/// in front.
fn score(header: &str, target: &Target, subject: &str) -> (i32, &'static str) {
    let name = words(&target.name);
    let label = words(&target.label);
    let bare = name.strip_suffix(" id").unwrap_or(&name);
    let unprefixed = header
        .strip_prefix(subject)
        .map(str::trim)
        .filter(|rest| !rest.is_empty() && !subject.is_empty());
    if header == name {
        return (95, "name");
    }
    if header == label {
        return (90, "label");
    }
    if target.link && header == bare {
        return (85, "name");
    }
    if let Some(rest) = unprefixed
        && (rest == name || rest == label)
    {
        return (80, "name");
    }
    let synonym = |h: &str| {
        SYNONYMS
            .iter()
            .any(|(field, said)| (*field == name || *field == bare) && said.contains(&h))
    };
    if synonym(header) || unprefixed.is_some_and(synonym) {
        return (70, "synonym");
    }
    let header_words: BTreeSet<&str> = header.split(' ').collect();
    let name_words: Vec<&str> = bare.split(' ').filter(|w| w.len() > 1).collect();
    if !name_words.is_empty() && name_words.iter().all(|w| header_words.contains(w)) {
        return (50, "words");
    }
    (0, "")
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct GuessInput {
    /// The file's column headers, in order, as `import.create` returns
    /// them under `columns`.
    columns: Vec<String>,
    /// The command each row is to run: `entity.create` when omitted.
    command: Option<String>,
    /// For `entity.create` and `entity.update`: the entity.
    entity: Option<String>,
    /// For `document.create`: the document type.
    doc_type: Option<String>,
}

/// What a guess says of one column.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct ColumnGuess {
    column: String,
    /// Where the column goes; absent when nothing fits.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    /// The field's label.
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    /// Why: `saved` (a saved mapping took it), `name`, `label`,
    /// `synonym`, `words`.
    #[serde(skip_serializing_if = "Option::is_none")]
    how: Option<String>,
    /// The field links to another record: the column must hold its id,
    /// or the field an `external` reference to another system's id.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    link: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct GuessOutput {
    /// A mapping to give `import.create`, once a person has looked at it.
    mapping: Value,
    /// Each column, in the file's order, with where it goes.
    columns: Vec<ColumnGuess>,
    /// Fields that must be given and that no column goes to: map them, or
    /// give them a constant `value`.
    missing_required: Vec<String>,
    /// The codes of the saved mappings the guess took columns from.
    saved: Vec<String>,
}

pub(super) struct GuessMapping;

#[async_trait]
impl Command for GuessMapping {
    type Input = GuessInput;
    type Output = GuessOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "import.guess_mapping",
            "Propose a mapping for a file from its column headers: each column on the field \
             it most likely means, by saved mappings for the same command and record type, \
             then field names, labels, the names of links, common synonyms and the words of \
             field names. The same headers always give the same guess. A person corrects it \
             and gives it to import.create; nothing is saved here.",
        )
        .label("Guess mapping")
        .resource("import")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GuessInput) -> Result<GuessOutput> {
        ctx.actor.require_any(super::RUN)?;
        if input.columns.len() > MAX_COLUMNS {
            return Err(Error::field(
                "columns",
                format!("can name at most {MAX_COLUMNS} columns"),
            ));
        }
        let registry = ctx.kernel.registry();
        let command = input.command.unwrap_or_else(|| "entity.create".into());
        let entry = registry
            .command(&command)
            .map_err(|_| Error::field("command", format!("names no command: {command}")))?;
        let defs = crate::custom_field::defs(ctx.kernel, ctx.conn).await?;
        let (constants, targets, subject, resource) = match command.as_str() {
            "entity.create" | "entity.update" => {
                let Some(entity) = input.entity else {
                    return Err(Error::field("entity", format!("is needed for {command}")));
                };
                let meta = registry
                    .entity(&entity)
                    .map_err(|_| Error::field("entity", format!("names no entity: {entity}")))?;
                let mut targets = targets_of(&meta.fields, "data.");
                targets.extend(custom_targets(&defs, &entity, None, "data."));
                (
                    vec![("entity", json!(entity))],
                    targets,
                    words(&meta.label),
                    Some(entity),
                )
            }
            "document.create" => {
                let Some(doc_type) = input.doc_type else {
                    return Err(Error::field("doc_type", "is needed for document.create"));
                };
                let meta = &registry
                    .doc_type(&doc_type)
                    .map_err(|_| {
                        Error::field("doc_type", format!("names no document type: {doc_type}"))
                    })?
                    .meta;
                let mut targets = vec![];
                for (name, label, kind, required) in [
                    ("company_id", "Company", None, true),
                    ("doc_date", "Date", Some("date"), true),
                    ("memo", "Memo", None, false),
                ] {
                    targets.push(Target {
                        path: name.into(),
                        name: name.into(),
                        label: label.into(),
                        kind,
                        required,
                        link: name == "company_id",
                    });
                }
                targets.extend(targets_of(&meta.fields, "body."));
                targets.extend(custom_targets(&defs, &doc_type, None, ""));
                for collection in &meta.collections {
                    let prefix = format!("body.{}[].", collection.name);
                    targets.extend(targets_of(&collection.fields, &prefix));
                    targets.extend(custom_targets(
                        &defs,
                        &doc_type,
                        Some(&collection.name),
                        &prefix,
                    ));
                }
                (
                    vec![("doc_type", json!(doc_type))],
                    targets,
                    words(&meta.label),
                    Some(doc_type),
                )
            }
            _ => (
                vec![],
                schema_targets(&entry.meta.input_schema),
                String::new(),
                entry.meta.creates.clone(),
            ),
        };

        // What saved mappings for the same command and record type did
        // with columns of these names: the first saved, by code, wins.
        let saved_rows: Vec<(Uuid, String, Value)> =
            sqlx::query_as("SELECT id, code, mapping FROM import_mapping ORDER BY code")
                .fetch_all(&mut *ctx.conn)
                .await?;
        let ids: Vec<Uuid> = saved_rows.iter().map(|(id, _, _)| *id).collect();
        let readable = crate::entity::readable_ids(ctx, "import_mapping", &ids).await?;
        let mut saved: BTreeMap<String, (String, String)> = BTreeMap::new();
        for (id, code, mapping) in &saved_rows {
            if !readable.contains(id) || mapping["command"].as_str() != Some(command.as_str()) {
                continue;
            }
            let fields = mapping["fields"].as_array().cloned().unwrap_or_default();
            let constant = |path: &str| {
                fields
                    .iter()
                    .find(|f| f["path"] == path)
                    .and_then(|f| f["value"].as_str().map(str::to_owned))
            };
            let theirs = constant("entity").or_else(|| constant("doc_type"));
            if resource.is_some() && theirs.is_some() && theirs != resource {
                continue;
            }
            for field in &fields {
                if let (Some(column), Some(path)) =
                    (field["column"].as_str(), field["path"].as_str())
                    && targets.iter().any(|t| t.path == path)
                {
                    saved
                        .entry(words(column))
                        .or_insert_with(|| (path.to_owned(), code.clone()));
                }
            }
        }

        // Every pair that fits, best first; a column and a field are each
        // taken once.
        let headers: Vec<String> = input.columns.iter().map(|c| words(c)).collect();
        let mut pairs: Vec<(i32, usize, usize, &'static str)> = vec![];
        for (c, header) in headers.iter().enumerate() {
            if header.is_empty() {
                continue;
            }
            for (t, target) in targets.iter().enumerate() {
                let (mut points, mut how) = score(header, target, &subject);
                if saved
                    .get(header)
                    .is_some_and(|(path, _)| *path == target.path)
                {
                    (points, how) = (100, "saved");
                }
                if points > 0 {
                    pairs.push((points, c, t, how));
                }
            }
        }
        pairs.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
        let mut by_column: BTreeMap<usize, (usize, &'static str)> = BTreeMap::new();
        let mut taken = BTreeSet::new();
        for (_, c, t, how) in pairs {
            if by_column.contains_key(&c) || taken.contains(&t) {
                continue;
            }
            by_column.insert(c, (t, how));
            taken.insert(t);
        }

        let mut fields: Vec<Value> = constants
            .iter()
            .map(|(path, value)| json!({ "path": path, "value": value }))
            .collect();
        let mut columns = vec![];
        let mut used = BTreeSet::new();
        for (c, column) in input.columns.iter().enumerate() {
            match by_column.get(&c) {
                Some((t, how)) => {
                    let target = &targets[*t];
                    let mut field = json!({ "path": target.path, "column": column });
                    if let Some(kind) = target.kind {
                        field["type"] = json!(kind);
                    }
                    fields.push(field);
                    if *how == "saved"
                        && let Some((_, code)) = saved.get(&headers[c])
                    {
                        used.insert(code.clone());
                    }
                    columns.push(ColumnGuess {
                        column: column.clone(),
                        path: Some(target.path.clone()),
                        label: Some(target.label.clone()),
                        how: Some((*how).to_owned()),
                        link: target.link,
                    });
                }
                None => columns.push(ColumnGuess {
                    column: column.clone(),
                    path: None,
                    label: None,
                    how: None,
                    link: false,
                }),
            }
        }
        let missing_required = targets
            .iter()
            .enumerate()
            .filter(|(t, target)| target.required && !taken.contains(t))
            .map(|(_, target)| target.path.clone())
            .filter(|path| !constants.iter().any(|(c, _)| c == path))
            .collect();
        Ok(GuessOutput {
            mapping: json!({ "command": command, "fields": fields }),
            columns,
            missing_required,
            saved: used.into_iter().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str, label: &str, link: bool) -> Target {
        Target {
            path: format!("data.{name}"),
            name: name.into(),
            label: label.into(),
            kind: None,
            required: false,
            link,
        }
    }

    #[test]
    fn headers_become_words() {
        assert_eq!(words("unitPrice"), "unit price");
        assert_eq!(words(" Unit_Price (EUR) "), "unit price eur");
        assert_eq!(words("E-Mail"), "e mail");
    }

    #[test]
    fn a_header_names_a_field_by_name_label_link_prefix_or_synonym() {
        let name = target("name", "Name", false);
        let customer = target("customer_id", "Customer", true);
        let qty = target("qty", "Quantity", false);
        let tax = target("tax_id", "Tax identifier", false);
        assert_eq!(score("name", &name, "customer").1, "name");
        assert_eq!(score("customer name", &name, "customer").1, "name");
        assert!(score("customer", &customer, "invoice").0 >= 85);
        assert_eq!(
            score("customer", &target("customer_id", "Buyer", true), "").1,
            "name"
        );
        assert_eq!(score("quantity", &qty, "").1, "label");
        assert_eq!(score("qty", &qty, "").1, "name");
        assert_eq!(score("vat number", &tax, "").1, "synonym");
        assert_eq!(score("colour", &name, "").0, 0);
    }
}
