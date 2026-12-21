//! An action's request and result as data: path and header templates,
//! mappings for the query, the body and the result.
//!
//! A mapping is written as a wire's is (`erpcraft_kernel::wire::Mapping`):
//! a field path of what is made, to where its value comes from, `from` a
//! path or an `expr` in CEL. The request's mappings read the call's input
//! (`input.order.number`, or `order.number`); the result's mapping reads
//! the response (`response.status`, `response.body.id`,
//! `response.headers.location`).
//!
//! A template (the path, a header) is text with `{field}` in it, replaced by
//! the input's field at that path, which must be a string, a number or true
//! or false. In the path the value is percent-encoded, so it cannot add a
//! segment or a query, and a value that would make a `.` or `..` segment is
//! refused. A header's rendered value must be one a header can hold.

use erpcraft_kernel::expression::Expression;
use erpcraft_kernel::wire::Mapping;
use erpcraft_kernel::{Error, Result};
use serde_json::{Map, Value, json};

/// The most fields one mapping sets.
pub const MAX_MAPPING: usize = 100;
/// The most headers one action sets.
pub const MAX_HEADERS: usize = 30;

/// Headers an action may not set: the client sets them, or sign-in does.
const RESERVED_HEADERS: [&str; 8] = [
    "authorization",
    "proxy-authorization",
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
];

fn well_formed_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('.')
            .all(|segment| !segment.is_empty() && !segment.contains(char::is_whitespace))
}

/// Check a mapping as it is saved: `root` is the one name its expressions
/// may use (`input` or `response`).
pub fn check_mapping(field: &str, mapping: &Mapping, root: &str) -> Result<()> {
    if mapping.len() > MAX_MAPPING {
        return Err(Error::field(
            field,
            format!("has {} fields; at most {MAX_MAPPING}", mapping.len()),
        ));
    }
    for (target, source) in mapping {
        if !well_formed_path(target) {
            return Err(Error::field(
                field,
                format!("'{target}' is not a field path such as order.number"),
            ));
        }
        match (&source.from, &source.expr) {
            (Some(path), None) => {
                if !well_formed_path(path) {
                    return Err(Error::field(
                        field,
                        format!("{target}: '{path}' is not a field path such as {root}.id"),
                    ));
                }
            }
            (None, Some(expr)) => {
                Expression::parse(expr, &[root])
                    .map_err(|e| Error::field(field, format!("{target}: {e}")))?;
            }
            _ => {
                return Err(Error::field(
                    field,
                    format!("{target}: give exactly one of `from` and `expr`"),
                ));
            }
        }
    }
    Ok(())
}

/// The value at a path (`order.lines.0.qty`), with a leading `root.`
/// allowed.
fn lookup<'a>(value: &'a Value, root: &str, path: &str) -> Option<&'a Value> {
    let path = path
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix('.'))
        .unwrap_or(path);
    let mut value = value;
    for segment in path.split('.') {
        value = match value {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(value)
}

/// Put `value` at a path of `target`, making the objects on the way.
fn place(target: &mut Map<String, Value>, path: &str, value: Value) -> Result<()> {
    let mut segments: Vec<&str> = path.split('.').collect();
    let last = segments.pop().unwrap_or_default();
    let mut object = target;
    for segment in segments {
        let next = object
            .entry(segment.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        object = next.as_object_mut().ok_or_else(|| {
            Error::validation(format!("mapping of '{path}': '{segment}' is not an object"))
        })?;
    }
    object.insert(last.to_owned(), value);
    Ok(())
}

/// A whole number an expression worked out as floating point, as an
/// integer again.
fn whole(value: Value) -> Value {
    match &value {
        Value::Number(n) if n.is_f64() => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => {
                Value::from(f as i64)
            }
            _ => value,
        },
        Value::Array(items) => Value::Array(items.iter().cloned().map(whole).collect()),
        _ => value,
    }
}

/// Apply a mapping to `value`, known to its expressions as `root`. A
/// `from` path the value lacks is an error, unless `optional`: then the
/// field is left out (a query parameter not given).
pub fn apply(mapping: &Mapping, root: &str, value: &Value, optional: bool) -> Result<Value> {
    let mut out = Map::new();
    let variables = json!({ root: value });
    for (target, source) in mapping {
        let found = match (&source.from, &source.expr) {
            (Some(path), _) => match lookup(value, root, path) {
                Some(found) => found.clone(),
                None if optional => continue,
                None => {
                    return Err(Error::validation(format!(
                        "mapping of '{target}': the {root} has no '{path}'"
                    )));
                }
            },
            (None, Some(expr)) => whole(
                Expression::parse_stored(expr, &[root])?
                    .evaluate(&variables)
                    .map_err(|e| Error::validation(format!("mapping of '{target}': {e}")))?,
            ),
            (None, None) => {
                return Err(Error::validation(format!(
                    "mapping of '{target}' names no source"
                )));
            }
        };
        place(&mut out, target, found)?;
    }
    Ok(Value::Object(out))
}

/// The `{field}` placeholders of a template, in order, or why it cannot be
/// read.
fn placeholders(template: &str) -> std::result::Result<Vec<(usize, usize, &str)>, String> {
    let mut found = vec![];
    let mut rest = 0;
    while let Some(open) = template[rest..].find(['{', '}']).map(|at| at + rest) {
        if template.as_bytes()[open] == b'}' {
            return Err("has a '}' without its '{'".into());
        }
        let close = template[open..]
            .find('}')
            .map(|at| at + open)
            .ok_or("has a '{' without its '}'")?;
        let name = &template[open + 1..close];
        if !well_formed_path(name) || name.contains('{') {
            return Err(format!(
                "'{{{name}}}' is not a field such as {{order.number}}"
            ));
        }
        found.push((open, close, name));
        rest = close + 1;
    }
    Ok(found)
}

/// Check a template as it is saved.
pub fn check_template(field: &str, template: &str) -> Result<()> {
    if template.len() > 2000 {
        return Err(Error::field(field, "is longer than 2000 characters"));
    }
    if template.contains(['\r', '\n']) {
        return Err(Error::field(field, "cannot hold a line break"));
    }
    placeholders(template)
        .map(|_| ())
        .map_err(|why| Error::field(field, why))
}

/// Characters a path segment keeps as they are.
fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

/// Percent-encode a value for one path segment.
pub fn encode_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if unreserved(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A scalar as text, for a template or a query parameter.
pub fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Fill a template from the input; in a path (`encode`), each value is
/// percent-encoded.
pub fn fill(template: &str, input: &Value, encode: bool) -> Result<String> {
    let found = placeholders(template).map_err(Error::validation)?;
    let mut out = String::with_capacity(template.len());
    let mut at = 0;
    for (open, close, name) in found {
        out.push_str(&template[at..open]);
        let value = lookup(input, "input", name)
            .ok_or_else(|| Error::validation(format!("the input has no '{name}'")))?;
        let text = scalar_text(value).ok_or_else(|| {
            Error::validation(format!(
                "the input's '{name}' must be a string, a number or true or false"
            ))
        })?;
        if text.contains(['\r', '\n']) {
            return Err(Error::validation(format!(
                "the input's '{name}' cannot hold a line break"
            )));
        }
        if encode {
            out.push_str(&encode_segment(&text));
        } else {
            out.push_str(&text);
        }
        at = close + 1;
    }
    out.push_str(&template[at..]);
    // A value of '.' or '..' would make a dot segment, which every URL
    // parser resolves (percent-encoded too: '%2E%2E' is '..' to them), so
    // the request would go to another path than the action names.
    if encode && out.split('/').any(dot_segment) {
        return Err(Error::validation(
            "a value in the path cannot be '.' or '..': it would change which path is called",
        ));
    }
    Ok(out)
}

/// Whether a path segment is `.` or `..`, as a URL parser reads it.
fn dot_segment(segment: &str) -> bool {
    matches!(
        segment.to_ascii_lowercase().as_str(),
        "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."
    )
}

/// Check a header value as it is rendered: what an HTTP client will send
/// (visible ASCII and tabs). Refused here, so that a bad value is the
/// caller's error now, not a failed delivery later.
pub fn check_header_value(name: &str, value: &str) -> Result<()> {
    reqwest::header::HeaderValue::from_str(value)
        .map(|_| ())
        .map_err(|_| {
            Error::validation(format!(
                "the header '{name}' would hold characters a header cannot: only visible ASCII \
                 characters and spaces"
            ))
        })
}

/// Check a header's name as it is saved.
pub fn check_header_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 100
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !valid {
        return Err(Error::field(
            "headers",
            format!("'{name}' is not a header name such as X-Request-Source"),
        ));
    }
    if RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
        return Err(Error::field(
            "headers",
            format!(
                "'{name}' is set by the connection's sign-in or by the client, not by an action"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use erpcraft_kernel::wire::Source;

    fn from(path: &str) -> Source {
        Source {
            from: Some(path.into()),
            expr: None,
        }
    }

    fn expr(e: &str) -> Source {
        Source {
            from: None,
            expr: Some(e.into()),
        }
    }

    #[test]
    fn templates_fill_and_encode() {
        let input = json!({ "order": { "no": "A/1 2" }, "n": 3, "ok": true, "list": [1] });
        assert_eq!(
            fill("/orders/{order.no}/lines/{n}", &input, true).unwrap(),
            "/orders/A%2F1%202/lines/3"
        );
        assert_eq!(fill("v{ok}", &input, false).unwrap(), "vtrue");
        assert!(fill("/{missing}", &input, true).is_err());
        assert!(fill("/{list}", &input, true).is_err());
        assert!(check_template("path", "/a/{b").is_err());
        assert!(check_template("path", "/a/}b").is_err());
        assert!(check_template("path", "/a/{ b }").is_err());
        assert!(check_template("path", "/a/{b}/{c.d}").is_ok());
        assert!(check_template("path", "/a\nb").is_err());
        let broken = json!({ "x": "a\r\nInjected: 1" });
        assert!(fill("{x}", &broken, false).is_err());
        // A value that would be a dot segment is refused.
        for dots in [".", ".."] {
            let input = json!({ "id": dots });
            assert!(fill("/orders/{id}/lines", &input, true).is_err(), "{dots}");
            // Outside a path, it is only text.
            assert_eq!(fill("{id}", &input, false).unwrap(), dots);
        }
        // Spelled percent-encoded, its '%' is encoded: no dot segment.
        assert_eq!(
            fill("/orders/{id}", &json!({ "id": ".%2E" }), true).unwrap(),
            "/orders/.%252E"
        );
        // Dots inside a segment are kept.
        let input = json!({ "id": "v1.2..3", "a": ".", "b": "x" });
        assert_eq!(fill("/f/{id}", &input, true).unwrap(), "/f/v1.2..3");
        assert_eq!(fill("/f/{a}{b}", &input, true).unwrap(), "/f/.x");
        let two = json!({ "a": ".", "b": "." });
        assert!(fill("/f/{a}{b}", &two, true).is_err());
    }

    #[test]
    fn header_values_are_checked_as_rendered() {
        assert!(check_header_value("X-Source", "erp A-1\twith tab").is_ok());
        assert!(check_header_value("X-Source", "bell\u{7}").is_err());
        assert!(check_header_value("X-Source", "nul\0").is_err());
    }

    #[test]
    fn mappings_read_from_paths_and_expressions() {
        let mut mapping = Mapping::new();
        mapping.insert("shipment.ref".into(), from("input.order.no"));
        mapping.insert("weight".into(), from("weight"));
        mapping.insert("pieces".into(), expr("input.count * 2"));
        check_mapping("body", &mapping, "input").unwrap();
        let out = apply(
            &mapping,
            "input",
            &json!({ "order": { "no": "A1" }, "weight": "1.50", "count": 2 }),
            false,
        )
        .unwrap();
        assert_eq!(
            out,
            json!({ "shipment": { "ref": "A1" }, "weight": "1.50", "pieces": 4 })
        );
        assert!(apply(&mapping, "input", &json!({ "count": 1 }), false).is_err());
        let partial = apply(
            &mapping,
            "input",
            &json!({ "count": 1, "order": { "no": "B" } }),
            true,
        )
        .unwrap();
        assert!(partial.get("weight").is_none());
        // An expression over a name it may not use.
        let mut bad = Mapping::new();
        bad.insert("x".into(), expr("event.id"));
        assert!(check_mapping("body", &bad, "input").is_err());
    }

    #[test]
    fn reserved_headers_are_refused() {
        assert!(check_header_name("Authorization").is_err());
        assert!(check_header_name("Host").is_err());
        assert!(check_header_name("X Bad").is_err());
        assert!(check_header_name("X-Request-Source").is_ok());
    }
}
