//! What completing a task can require: a photo, a reading or a form, and
//! the check of what a completion brings.

use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{Ctx, Decimal, Error, JsonSchema, Result, schemars};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Task;

/// What completing a task takes.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Requirement {
    /// A photo: an image attached to the record the task is about
    /// (`attachment.add`), named by its attachment id.
    Photo,
    /// A reading: a number, within the bounds given.
    Reading {
        /// What the number is in, such as `bar` or `degC`; shown only.
        unit: Option<String>,
        /// The smallest value accepted.
        min: Option<Decimal>,
        /// The largest value accepted.
        max: Option<Decimal>,
    },
    /// A form: a JSON object that fits the schema, a subset of JSON
    /// Schema (type, properties, required, enum, minimum, maximum,
    /// minLength, maxLength, items, additionalProperties false, title,
    /// description).
    Form {
        /// The schema the form must fit.
        schema: Value,
    },
}

/// What a completion brings, for a requirement.
#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct Evidence {
    /// For a photo: the attachment on the task's record.
    pub attachment_id: Option<Uuid>,
    /// For a reading: the number read.
    pub reading: Option<Decimal>,
    /// For a form: the filled-in form.
    pub form: Option<Value>,
}

/// Check a requirement when a task or template is saved. `about` says
/// whether the task is about a record.
pub fn check(requirement: &Requirement, about: bool, field: &str) -> Result<()> {
    match requirement {
        Requirement::Photo if !about => Err(Error::field(
            field,
            "a photo is attached to the record the task is about: the task needs one",
        )),
        Requirement::Reading {
            min: Some(min),
            max: Some(max),
            ..
        } if min > max => Err(Error::field(field, "the reading's min is above its max")),
        Requirement::Form { schema } => check_schema(schema, 0)
            .map_err(|why| Error::field(field, format!("the form's schema: {why}"))),
        _ => Ok(()),
    }
}

/// The result kept for a completion that meets the task's requirement.
pub async fn met(ctx: &mut Ctx<'_>, task: &Task, evidence: &Evidence) -> Result<Option<Value>> {
    let Some(requirement) = &task.requires else {
        return Ok(None);
    };
    let requirement: Requirement = serde_json::from_value(requirement.clone())
        .map_err(|_| Error::internal("a stored requirement cannot be read"))?;
    match requirement {
        Requirement::Photo => {
            let id = evidence.attachment_id.ok_or_else(|| {
                Error::field("attachment_id", "this task is completed with a photo")
            })?;
            let (Some(resource), Some(record)) = (&task.resource, task.record_id) else {
                return Err(Error::internal("a photo task without a record"));
            };
            photo(ctx, resource, record, id).await?;
            Ok(Some(json!({ "kind": "photo", "attachment_id": id })))
        }
        Requirement::Reading { unit, min, max } => {
            let value = evidence
                .reading
                .ok_or_else(|| Error::field("reading", "this task is completed with a reading"))?;
            if min.is_some_and(|min| value < min) || max.is_some_and(|max| value > max) {
                let bounds = match (min, max) {
                    (Some(min), Some(max)) => format!("between {min} and {max}"),
                    (Some(min), None) => format!("at least {min}"),
                    (None, Some(max)) => format!("at most {max}"),
                    (None, None) => String::new(),
                };
                return Err(Error::field("reading", format!("must be {bounds}")));
            }
            Ok(Some(
                json!({ "kind": "reading", "value": value.to_string(), "unit": unit }),
            ))
        }
        Requirement::Form { schema } => {
            let form = evidence
                .form
                .as_ref()
                .ok_or_else(|| Error::field("form", "this task is completed with a form"))?;
            fits(&schema, form, "form").map_err(|why| Error::field("form", why))?;
            Ok(Some(json!({ "kind": "form", "form": form })))
        }
    }
}

/// The attachment is an image on the record, not removed, and the caller
/// may read it: asked through `attachment.list`, as the caller.
async fn photo(ctx: &mut Ctx<'_>, resource: &str, record: Uuid, id: Uuid) -> Result<()> {
    let refused = || {
        Error::field(
            "attachment_id",
            "must be a photo attached to the task's record",
        )
    };
    let mut offset = 0;
    loop {
        let page = execute(
            ctx.kernel,
            ctx.actor,
            "attachment.list",
            json!({ "resource": resource, "record_id": record, "limit": 500, "offset": offset }),
            Options {
                origin: ctx.origin().clone(),
                ..Options::default()
            },
        )
        .await
        .map_err(|_| refused())?;
        let items = page["items"].as_array().cloned().unwrap_or_default();
        if let Some(found) = items.iter().find(|a| a["id"] == json!(id)) {
            let image = found["media_type"]
                .as_str()
                .is_some_and(|m| m.starts_with("image/"))
                || found["kind"] == "photo";
            return if image { Ok(()) } else { Err(refused()) };
        }
        offset += items.len() as i64;
        if items.is_empty() || offset >= page["total"].as_i64().unwrap_or(0) {
            return Err(refused());
        }
    }
}

// ----------------------------------------------------------- form schemas

const KEYWORDS: &[&str] = &[
    "type",
    "properties",
    "required",
    "enum",
    "minimum",
    "maximum",
    "minLength",
    "maxLength",
    "items",
    "additionalProperties",
    "title",
    "description",
];

/// A schema this module can check, so that nothing in it is ignored.
fn check_schema(schema: &Value, depth: usize) -> std::result::Result<(), String> {
    if depth > 8 {
        return Err("nested too deep".into());
    }
    let Some(map) = schema.as_object() else {
        return Err("a schema is an object".into());
    };
    if let Some(unknown) = map.keys().find(|k| !KEYWORDS.contains(&k.as_str())) {
        return Err(format!("'{unknown}' is not a keyword this check knows"));
    }
    if let Some(ty) = map.get("type") {
        let known = ["object", "string", "number", "integer", "boolean", "array"];
        if !ty.as_str().is_some_and(|t| known.contains(&t)) {
            return Err("type is one of object, string, number, integer, boolean, array".into());
        }
    }
    if let Some(properties) = map.get("properties") {
        let Some(properties) = properties.as_object() else {
            return Err("properties is an object".into());
        };
        for property in properties.values() {
            check_schema(property, depth + 1)?;
        }
    }
    if let Some(required) = map.get("required")
        && !required
            .as_array()
            .is_some_and(|r| r.iter().all(Value::is_string))
    {
        return Err("required is a list of names".into());
    }
    if let Some(values) = map.get("enum")
        && !values.is_array()
    {
        return Err("enum is a list".into());
    }
    for bound in ["minimum", "maximum"] {
        if map.get(bound).is_some_and(|v| !v.is_number()) {
            return Err(format!("{bound} is a number"));
        }
    }
    for bound in ["minLength", "maxLength"] {
        if map.get(bound).is_some_and(|v| !v.is_u64()) {
            return Err(format!("{bound} is a whole number"));
        }
    }
    if let Some(items) = map.get("items") {
        check_schema(items, depth + 1)?;
    }
    if map
        .get("additionalProperties")
        .is_some_and(|v| !v.is_boolean())
    {
        return Err("additionalProperties is true or false".into());
    }
    Ok(())
}

/// Whether `value` fits `schema` (as [`check_schema`] allows it); else
/// what does not, with its path.
pub fn fits(schema: &Value, value: &Value, path: &str) -> std::result::Result<(), String> {
    let wrong = |what: &str| Err(format!("{path}: {what}"));
    if let Some(ty) = schema["type"].as_str() {
        let ok = match ty {
            "object" => value.is_object(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            _ => false,
        };
        if !ok {
            return wrong(&format!("must be {ty}"));
        }
    }
    if let Some(values) = schema["enum"].as_array()
        && !values.contains(value)
    {
        return wrong("is not one of the values allowed");
    }
    if let Some(n) = value.as_f64() {
        if schema["minimum"].as_f64().is_some_and(|min| n < min) {
            return wrong(&format!("must be at least {}", schema["minimum"]));
        }
        if schema["maximum"].as_f64().is_some_and(|max| n > max) {
            return wrong(&format!("must be at most {}", schema["maximum"]));
        }
    }
    if let Some(text) = value.as_str() {
        let length = text.chars().count() as u64;
        if schema["minLength"].as_u64().is_some_and(|min| length < min) {
            return wrong(&format!(
                "must be at least {} characters",
                schema["minLength"]
            ));
        }
        if schema["maxLength"].as_u64().is_some_and(|max| length > max) {
            return wrong(&format!(
                "must be at most {} characters",
                schema["maxLength"]
            ));
        }
    }
    if let Some(object) = value.as_object() {
        for name in schema["required"].as_array().into_iter().flatten() {
            let name = name.as_str().unwrap_or_default();
            if object.get(name).is_none_or(Value::is_null) {
                return Err(format!("{path}.{name}: is required"));
            }
        }
        let properties = schema["properties"].as_object();
        for (name, field) in object {
            match properties.and_then(|p| p.get(name)) {
                Some(property) => fits(property, field, &format!("{path}.{name}"))?,
                None if schema["additionalProperties"] == json!(false) => {
                    return Err(format!("{path}.{name}: is not a field of the form"));
                }
                None => {}
            }
        }
    }
    if let (Some(items), Some(array)) = (schema.get("items"), value.as_array()) {
        for (i, item) in array.iter().enumerate() {
            fits(items, item, &format!("{path}[{i}]"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_is_checked_against_its_schema() {
        let schema = json!({
            "type": "object",
            "required": ["pressure", "ok"],
            "additionalProperties": false,
            "properties": {
                "pressure": { "type": "number", "minimum": 0, "maximum": 10 },
                "ok": { "type": "boolean" },
                "note": { "type": "string", "maxLength": 5 },
                "grade": { "enum": ["a", "b"] },
            },
        });
        assert!(check_schema(&schema, 0).is_ok());
        assert!(fits(&schema, &json!({ "pressure": 4, "ok": true }), "form").is_ok());
        assert!(fits(&schema, &json!({ "pressure": 11, "ok": true }), "form").is_err());
        assert!(fits(&schema, &json!({ "ok": true }), "form").is_err());
        assert!(
            fits(
                &schema,
                &json!({ "pressure": 1, "ok": true, "x": 1 }),
                "form"
            )
            .is_err()
        );
        assert!(
            fits(
                &schema,
                &json!({ "pressure": 1, "ok": true, "note": "toolong" }),
                "form"
            )
            .is_err()
        );
        assert!(
            fits(
                &schema,
                &json!({ "pressure": 1, "ok": true, "grade": "c" }),
                "form"
            )
            .is_err()
        );
        assert!(fits(&schema, &json!([1]), "form").is_err());
    }

    #[test]
    fn a_schema_with_what_is_not_checked_is_refused() {
        assert!(check_schema(&json!({ "type": "string", "pattern": "^a" }), 0).is_err());
        assert!(check_schema(&json!({ "type": "date" }), 0).is_err());
        assert!(check_schema(&json!({ "properties": { "a": { "oneOf": [] } } }), 0).is_err());
    }
}
