//! Report output as a file: the rows a query command returns, written as
//! CSV or XLSX.
//!
//! A query declares where its rows are in its output
//! ([`crate::CommandSpec::rows`]), or the kernel finds them: the output
//! itself when it is an array, else its only top-level array. The API and
//! the MCP server take `format: "csv" | "xlsx"` on any command that has
//! rows, run it as usual and pass the output here; nothing a command does
//! changes with the format.
//!
//! Each row is one line. A row that is an object gives a column per field,
//! in the order the command writes them, and a nested object a column per
//! field of its own, named with a dot (`group.code`). An array in a row is
//! written as JSON text. Null is an empty cell.
//!
//! CSV is UTF-8 with a header line and CRLF line ends. A text cell that a
//! spreadsheet would take for a formula (it starts with `=`, `+`, `-`,
//! `@`, a tab or a carriage return) is written after an apostrophe, so it
//! is shown, not run; a plain number such as `-12.50` is a number and
//! stays as it is. A spreadsheet set to another list separator (`;` in
//! much of Europe) splits a line at that separator, quotes or not, so a
//! formula character right after a `,` or `;` inside text (spaces between
//! them allowed) also gets an apostrophe in front of it: `a;=1+1` is
//! written `a;'=1+1`. Quoting every cell would not help, since such a
//! spreadsheet does not read the quotes of a field that does not start
//! with one. XLSX has one sheet with a bold, frozen header row;
//! numbers (decimals included, which JSON carries as text) are numbers,
//! and text is always text, never a formula.
//!
//! A file is at most [`MAX_FILE_BYTES`]; a bigger one is refused with a
//! request to filter or page. Over MCP the file travels in base64, and
//! that encoded size is what counts ([`render_encoded`]).

use erpcraft_core::{Error, Result};
use serde_json::{Map, Value};

use crate::command::CommandMeta;

/// The file formats a report can be returned in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Csv,
    Xlsx,
}

/// The largest number of data rows an XLSX sheet holds.
const XLSX_MAX_ROWS: usize = 1_048_575;
/// The longest text an XLSX cell holds.
const XLSX_MAX_TEXT: usize = 32_767;
/// The most columns an XLSX sheet holds.
const XLSX_MAX_COLUMNS: usize = 16_384;

/// The largest report file returned, in bytes: 32 MiB. Over MCP, the
/// base64 text of the file counts.
pub const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;

impl Format {
    /// `csv` or `xlsx`, as a caller gives it.
    pub fn parse(value: &Value) -> Result<Format> {
        match value.as_str().map(str::to_ascii_lowercase).as_deref() {
            Some("csv") => Ok(Format::Csv),
            Some("xlsx") => Ok(Format::Xlsx),
            _ => Err(Error::field("format", "format is csv or xlsx")),
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Format::Csv => "text/csv; charset=utf-8",
            Format::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Xlsx => "xlsx",
        }
    }
}

/// A report written as a file.
#[derive(Debug, Clone)]
pub struct Rendered {
    /// What to save it as: the command's name, `gl_trial_balance.csv`.
    pub filename: String,
    pub content_type: &'static str,
    pub bytes: Vec<u8>,
    /// The rows of data in it, the header not counted.
    pub rows: usize,
}

impl Rendered {
    /// The file's bytes in base64, for a protocol that carries text.
    pub fn base64(&self) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(&self.bytes)
    }
}

/// The JSON Schema description of the `format` input every command with
/// rows takes over HTTP and MCP.
pub const FORMAT_DESCRIPTION: &str = "csv or xlsx: return the rows of the result as a file \
    instead of JSON. Leave it out for JSON.";

/// Take `format` out of a command's input, when the command has rows to
/// return as a file. A command without rows that is given one is refused;
/// a command with an input of its own called `format` keeps it.
pub fn take_format(meta: &CommandMeta, input: &mut Value) -> Result<Option<Format>> {
    let own_format = meta
        .input_schema
        .get("properties")
        .is_some_and(|p| p.get("format").is_some());
    if own_format {
        // The command's own input, such as an export's file format.
        return Ok(None);
    }
    let Some(value) = input.as_object_mut().and_then(|o| o.remove("format")) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    if meta.rows.is_none() {
        return Err(Error::field(
            "format",
            format!("{} returns no rows to write as a file", meta.name),
        ));
    }
    Format::parse(&value).map(Some)
}

/// Write the rows of a command's output as a file, of at most
/// [`MAX_FILE_BYTES`].
pub fn render(meta: &CommandMeta, output: &Value, format: Format) -> Result<Rendered> {
    render_within(meta, output, format, MAX_FILE_BYTES, false)
}

/// As [`render`], for a protocol that carries the file in base64: the
/// encoded file is what must fit in [`MAX_FILE_BYTES`].
pub fn render_encoded(meta: &CommandMeta, output: &Value, format: Format) -> Result<Rendered> {
    render_within(meta, output, format, MAX_FILE_BYTES, true)
}

/// The size of `bytes` in base64, padding included.
fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

fn too_big(meta: &CommandMeta, size: usize, rows: usize, limit: usize) -> Error {
    Error::validation(format!(
        "the {} file would be {size} bytes ({rows} rows); a report file is at most {limit} \
         bytes. Filter the report, or page through it (limit and offset where the command \
         takes them), and ask for each part",
        meta.name
    ))
}

fn render_within(
    meta: &CommandMeta,
    output: &Value,
    format: Format,
    limit: usize,
    encoded: bool,
) -> Result<Rendered> {
    let path = meta.rows.as_deref().ok_or_else(|| {
        Error::field(
            "format",
            format!("{} returns no rows to write as a file", meta.name),
        )
    })?;
    let rows = rows_at(output, path)?;
    let numeric = numeric_columns(&meta.output_schema, path);
    let table = Table::of(rows, &numeric);
    let size = |bytes: usize| if encoded { base64_len(bytes) } else { bytes };
    let bytes = match format {
        Format::Csv => table.csv(),
        Format::Xlsx => {
            // The text alone is a floor for the file's size: refuse before
            // building a workbook that cannot be returned.
            let floor: usize = table
                .rows
                .iter()
                .flatten()
                .map(|cell| match cell {
                    Cell::Text(t) | Cell::Number(t) => t.len(),
                    _ => 0,
                })
                .sum();
            if size(floor) > limit {
                return Err(too_big(meta, size(floor), table.rows.len(), limit));
            }
            let title = meta
                .report
                .as_ref()
                .map_or(meta.name.as_str(), |r| r.title.as_str());
            table.xlsx(title)?
        }
    };
    if size(bytes.len()) > limit {
        return Err(too_big(meta, size(bytes.len()), table.rows.len(), limit));
    }
    Ok(Rendered {
        filename: format!("{}.{}", meta.name.replace('.', "_"), format.extension()),
        content_type: format.content_type(),
        bytes,
        rows: table.rows.len(),
    })
}

/// The rows at a dotted path of the output; the output itself for "".
fn rows_at<'a>(output: &'a Value, path: &str) -> Result<&'a [Value]> {
    let mut at = output;
    for part in path.split('.').filter(|p| !p.is_empty()) {
        at = at.get(part).unwrap_or(&Value::Null);
    }
    match at {
        Value::Array(rows) => Ok(rows),
        Value::Null => Ok(&[]),
        _ => Err(Error::Internal(format!(
            "the rows of the output at '{path}' are not an array"
        ))),
    }
}

/// Where a query's rows are when it does not say: the output itself when
/// it is an array, else its one top-level field that is an array.
pub(crate) fn infer_rows(output_schema: &Value) -> Option<String> {
    if is_array(output_schema) {
        return Some(String::new());
    }
    let properties = output_schema.get("properties")?.as_object()?;
    let mut arrays = properties.iter().filter(|(_, s)| is_array(s));
    match (arrays.next(), arrays.next()) {
        (Some((name, _)), None) => Some(name.clone()),
        _ => None,
    }
}

fn is_array(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(t)) => t == "array",
        Some(Value::Array(types)) => types.iter().any(|t| t == "array"),
        _ => false,
    }
}

/// The columns of the rows that the output schema says are numbers:
/// integers, numbers, and decimals written as text.
fn numeric_columns(schema: &Value, path: &str) -> Vec<String> {
    let defs = schema.get("$defs").cloned().unwrap_or(Value::Null);
    let resolve = |s: &Value| -> Value {
        let mut s = s.clone();
        // A reference, or a nullable one (`anyOf: [{$ref}, {type: null}]`).
        for _ in 0..4 {
            if let Some(reference) = s.get("$ref").and_then(Value::as_str) {
                let name = reference.rsplit('/').next().unwrap_or_default();
                s = defs.get(name).cloned().unwrap_or(Value::Null);
            } else if let Some(any) = s.get("anyOf").and_then(Value::as_array)
                && let Some(first) = any.iter().find(|a| a.get("type") != Some(&"null".into()))
            {
                s = first.clone();
            } else {
                break;
            }
        }
        s
    };
    let mut at = resolve(schema);
    for part in path.split('.').filter(|p| !p.is_empty()) {
        at = resolve(
            at.get("properties")
                .and_then(|p| p.get(part))
                .unwrap_or(&Value::Null),
        );
    }
    let item = resolve(at.get("items").unwrap_or(&Value::Null));
    let mut numeric = vec![];
    collect_numeric(&item, "", &resolve, &mut numeric, 0);
    numeric
}

fn collect_numeric(
    schema: &Value,
    prefix: &str,
    resolve: &dyn Fn(&Value) -> Value,
    out: &mut Vec<String>,
    depth: usize,
) {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    for (name, property) in properties {
        let property = resolve(property);
        let column = format!("{prefix}{name}");
        let types: Vec<&str> = match property.get("type") {
            Some(Value::String(t)) => vec![t.as_str()],
            Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        let decimal_text = types.contains(&"string")
            && (property.get("format").and_then(Value::as_str) == Some("decimal")
                || property
                    .get("pattern")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.contains("[0-9]") || p.contains("\\d")));
        if types.contains(&"number") || types.contains(&"integer") || decimal_text {
            out.push(column);
        } else if types.contains(&"object") && depth < 4 {
            collect_numeric(&property, &format!("{column}."), resolve, out, depth + 1);
        }
    }
}

/// A cell of the table.
#[derive(Debug, Clone, PartialEq)]
enum Cell {
    Empty,
    Text(String),
    /// A number as JSON or the command wrote it, unchanged.
    Number(String),
    Bool(bool),
}

/// Whether text is a plain number: an optional minus, digits, and
/// decimals. Never a formula, so CSV leaves it as it is.
fn is_plain_number(text: &str) -> bool {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let (whole, decimals) = digits.split_once('.').unwrap_or((digits, "0"));
    !whole.is_empty()
        && !decimals.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && decimals.bytes().all(|b| b.is_ascii_digit())
}

struct Table {
    columns: Vec<String>,
    rows: Vec<Vec<Cell>>,
}

impl Table {
    fn of(rows: &[Value], numeric: &[String]) -> Table {
        let mut columns: Vec<String> = vec![];
        let mut flat_rows: Vec<Map<String, Value>> = Vec::with_capacity(rows.len());
        for row in rows {
            let mut flat = Map::new();
            match row {
                Value::Object(object) => flatten("", object, &mut flat, 0),
                other => {
                    flat.insert("value".into(), other.clone());
                }
            }
            for key in flat.keys() {
                if !columns.iter().any(|c| c == key) {
                    columns.push(key.clone());
                }
            }
            flat_rows.push(flat);
        }
        let rows = flat_rows
            .into_iter()
            .map(|flat| {
                columns
                    .iter()
                    .map(|column| match flat.get(column) {
                        None | Some(Value::Null) => Cell::Empty,
                        Some(Value::Bool(b)) => Cell::Bool(*b),
                        Some(Value::Number(n)) => Cell::Number(n.to_string()),
                        Some(Value::String(s))
                            if numeric.contains(column) && is_plain_number(s) =>
                        {
                            Cell::Number(s.clone())
                        }
                        Some(Value::String(s)) => Cell::Text(s.clone()),
                        Some(other) => Cell::Text(other.to_string()),
                    })
                    .collect()
            })
            .collect();
        Table { columns, rows }
    }

    fn csv(&self) -> Vec<u8> {
        let mut out = String::new();
        let line = |out: &mut String, cells: Vec<String>| {
            out.push_str(&cells.join(","));
            out.push_str("\r\n");
        };
        line(
            &mut out,
            self.columns.iter().map(|c| csv_field(c)).collect(),
        );
        for row in &self.rows {
            line(
                &mut out,
                row.iter()
                    .map(|cell| match cell {
                        Cell::Empty => String::new(),
                        Cell::Number(n) => n.clone(),
                        Cell::Bool(b) => b.to_string(),
                        Cell::Text(t) => csv_field(t),
                    })
                    .collect(),
            );
        }
        out.into_bytes()
    }

    fn xlsx(&self, title: &str) -> Result<Vec<u8>> {
        use rust_xlsxwriter::{Format as CellFormat, Workbook};
        if self.rows.len() > XLSX_MAX_ROWS {
            return Err(Error::validation(format!(
                "the report has {} rows; an XLSX sheet holds at most {XLSX_MAX_ROWS}: narrow it \
                 down or ask for CSV",
                self.rows.len()
            )));
        }
        if self.columns.len() > XLSX_MAX_COLUMNS {
            return Err(Error::validation(format!(
                "the report has {} columns; an XLSX sheet holds at most {XLSX_MAX_COLUMNS}",
                self.columns.len()
            )));
        }
        let failed = |e: rust_xlsxwriter::XlsxError| Error::Internal(format!("xlsx: {e}"));
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        sheet.set_name(sheet_name(title)).map_err(failed)?;
        let bold = CellFormat::new().set_bold();
        for (c, column) in self.columns.iter().enumerate() {
            sheet
                .write_string_with_format(0, c as u16, cell_text(column), &bold)
                .map_err(failed)?;
        }
        sheet.set_freeze_panes(1, 0).map_err(failed)?;
        for (r, row) in self.rows.iter().enumerate() {
            let r = (r + 1) as u32;
            for (c, cell) in row.iter().enumerate() {
                let c = c as u16;
                match cell {
                    Cell::Empty => {}
                    Cell::Bool(b) => {
                        sheet.write_boolean(r, c, *b).map_err(failed)?;
                    }
                    Cell::Number(n) => match n.parse::<f64>() {
                        Ok(number) if number.is_finite() => {
                            sheet.write_number(r, c, number).map_err(failed)?;
                        }
                        _ => {
                            sheet.write_string(r, c, cell_text(n)).map_err(failed)?;
                        }
                    },
                    Cell::Text(t) => {
                        sheet.write_string(r, c, cell_text(t)).map_err(failed)?;
                    }
                }
            }
        }
        workbook.save_to_buffer().map_err(failed)
    }
}

/// Fields of nested objects become columns named with a dot.
fn flatten(prefix: &str, object: &Map<String, Value>, out: &mut Map<String, Value>, depth: usize) {
    for (key, value) in object {
        let name = format!("{prefix}{key}");
        match value {
            Value::Object(inner) if depth < 4 && !inner.is_empty() => {
                flatten(&format!("{name}."), inner, out, depth + 1);
            }
            Value::Object(inner) if inner.is_empty() => {
                out.insert(name, Value::Null);
            }
            other => {
                out.insert(name, other.clone());
            }
        }
    }
}

/// Text cut to what an XLSX cell holds.
fn cell_text(text: &str) -> String {
    if text.chars().count() <= XLSX_MAX_TEXT {
        text.to_owned()
    } else {
        text.chars().take(XLSX_MAX_TEXT).collect()
    }
}

/// A sheet name: at most 31 characters, none of `[]:*?/\`, and not
/// starting or ending with an apostrophe.
fn sheet_name(title: &str) -> String {
    let clean: String = title
        .chars()
        .map(|c| if "[]:*?/\\".contains(c) { ' ' } else { c })
        .take(31)
        .collect();
    let clean = clean.trim().trim_matches('\'').trim().to_owned();
    if clean.is_empty() {
        "Report".into()
    } else {
        clean
    }
}

/// The characters that start a formula in a spreadsheet cell.
const FORMULA_START: [char; 6] = ['=', '+', '-', '@', '\t', '\r'];

/// Text with an apostrophe before each formula character that follows a
/// `,` or `;` (spaces between allowed): what a spreadsheet splitting the
/// line at that separator would see as the start of a cell.
fn after_separators(text: &str) -> std::borrow::Cow<'_, str> {
    let starts_cell = |rest: &str| rest.trim_start_matches(' ').starts_with(FORMULA_START);
    if !text
        .match_indices([',', ';'])
        .any(|(at, _)| starts_cell(&text[at + 1..]))
    {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 4);
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        out.push(c);
        if (c == ',' || c == ';') && starts_cell(&text[at + 1..]) {
            while let Some((_, ' ')) = chars.peek() {
                out.push(' ');
                chars.next();
            }
            out.push('\'');
        }
    }
    std::borrow::Cow::Owned(out)
}

/// A CSV field: quoted when it has to be. Text that a spreadsheet would
/// take for a formula (it starts with `=`, `+`, `-`, `@`, a tab or a
/// carriage return) is written after an apostrophe, so that it is shown,
/// not run, and so is a formula character after a `,` or `;` inside it,
/// for a spreadsheet that splits lines at that separator. A plain number
/// is left as it is.
pub fn csv_field(text: &str) -> String {
    let text = if text.starts_with(FORMULA_START) && !is_plain_number(text) {
        std::borrow::Cow::Owned(format!("'{}", after_separators(text)))
    } else {
        after_separators(text)
    };
    if text.contains([',', '"', '\n', '\r']) || text.starts_with(' ') || text.ends_with(' ') {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn formulas_are_not_run_and_numbers_stay_numbers() {
        assert_eq!(csv_field("=1+2"), "'=1+2");
        assert_eq!(csv_field("+1"), "'+1");
        assert_eq!(
            csv_field("-2+3+cmd|' /C calc'!A0"),
            "'-2+3+cmd|' /C calc'!A0"
        );
        assert_eq!(csv_field("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_field("\tx"), "'\tx");
        assert_eq!(csv_field("\rx"), "\"'\rx\"");
        assert_eq!(csv_field("-12.50"), "-12.50");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert!(!is_plain_number("-"));
        assert!(!is_plain_number("1."));
        assert!(is_plain_number("0.5"));
    }

    #[test]
    fn formulas_after_a_separator_are_not_run_either() {
        assert_eq!(csv_field("a;=1+1"), "a;'=1+1");
        assert_eq!(csv_field("a, @SUM(A1)"), "\"a, '@SUM(A1)\"");
        assert_eq!(csv_field("=x;-y"), "'=x;'-y");
        assert_eq!(csv_field("net 30; due"), "net 30; due");
        assert_eq!(csv_field("1,5"), "\"1,5\"");
    }

    #[test]
    fn a_file_over_the_limit_is_refused_and_base64_counts() {
        let meta = crate::report_view::commands()
            .into_iter()
            .map(|c| c.meta())
            .find(|m| m.name == "report_access.list")
            .unwrap();
        assert_eq!(meta.rows.as_deref(), Some("grants"));
        let output =
            json!({ "grants": [{ "role_name": "abcdefghij" }, { "role_name": "klmnopq" }] });
        let csv = render_within(&meta, &output, Format::Csv, 1000, false).unwrap();
        let size = csv.bytes.len();
        assert!(render_within(&meta, &output, Format::Csv, size, false).is_ok());
        let refused = render_within(&meta, &output, Format::Csv, size - 1, false).unwrap_err();
        assert!(refused.to_string().contains("page through it"), "{refused}");
        // In base64 the same file no longer fits.
        assert!(render_within(&meta, &output, Format::Csv, size, true).is_err());
        assert!(render_within(&meta, &output, Format::Csv, base64_len(size), true).is_ok());
        assert!(render_within(&meta, &output, Format::Xlsx, 10, false).is_err());
        assert_eq!(base64_len(3), 4);
        assert_eq!(base64_len(4), 8);
    }

    #[test]
    fn rows_are_flattened_in_order() {
        let rows = [
            json!({"code": "=A", "amount": "-1.5", "group": {"id": 1, "name": "x"}, "tags": [1]}),
            json!({"code": "B", "extra": true}),
        ];
        let table = Table::of(&rows, &["amount".into()]);
        assert_eq!(
            table.columns,
            ["code", "amount", "group.id", "group.name", "tags", "extra"]
        );
        let csv = String::from_utf8(table.csv()).unwrap();
        assert_eq!(
            csv,
            "code,amount,group.id,group.name,tags,extra\r\n'=A,-1.5,1,x,[1],\r\nB,,,,,true\r\n"
        );
        let xlsx = table.xlsx("Test: a/b").unwrap();
        assert_eq!(&xlsx[..2], b"PK");
    }

    #[test]
    fn rows_are_found_in_the_output_schema() {
        assert_eq!(infer_rows(&json!({"type": "array"})), Some(String::new()));
        assert_eq!(
            infer_rows(&json!({"properties": {"rows": {"type": "array"}, "total": {}}})),
            Some("rows".into())
        );
        assert_eq!(
            infer_rows(&json!({"properties": {"a": {"type": "array"}, "b": {"type": "array"}}})),
            None
        );
        assert_eq!(sheet_name("Trial balance [2026]"), "Trial balance  2026");
    }
}
