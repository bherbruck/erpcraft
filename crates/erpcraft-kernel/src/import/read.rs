//! Reading the rows of an import file: CSV, XLSX or JSON lines, into one
//! shape. The first row of a CSV or a sheet names the columns; a JSON line
//! is an object whose keys are the columns. Every row keeps the line of
//! the file it came from, so that an error can point at it.

use erpcraft_core::{Error, Result};
use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// The formats an import reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Csv,
    Xlsx,
    Jsonl,
}

impl Format {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Xlsx => "xlsx",
            Format::Jsonl => "jsonl",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Format> {
        match text.trim().to_ascii_lowercase().as_str() {
            "csv" | "txt" | "tsv" => Some(Format::Csv),
            "xlsx" | "xlsm" => Some(Format::Xlsx),
            "jsonl" | "ndjson" | "json" => Some(Format::Jsonl),
            _ => None,
        }
    }

    /// The format a file's name says, by its extension.
    pub(crate) fn of_filename(name: &str) -> Option<Format> {
        name.rsplit_once('.')
            .and_then(|(_, ext)| Format::parse(ext))
    }
}

/// The rows of a file.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sheet {
    /// The column names, in the file's order.
    pub columns: Vec<String>,
    pub rows: Vec<Row>,
}

/// One row: its line in the file (from 1; the header is line 1 of a CSV),
/// and a value per column. A CSV cell is text; an XLSX cell is text, a
/// number, a boolean or a date as `YYYY-MM-DD`; a JSON line keeps its
/// values as they are. An empty cell is null.
#[derive(Debug, Clone)]
pub(crate) struct Row {
    pub line: u32,
    pub cells: Vec<Value>,
}

impl Sheet {
    /// The place of a column, by its name.
    pub(crate) fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }
}

/// The most columns a file may have: a header wider than this, or a cell
/// beyond it, is refused rather than read into memory.
pub(crate) const MAX_COLUMNS: usize = 1_000;
/// The most cells (rows times columns) one file is read into.
pub(crate) const MAX_CELLS: usize = 4_000_000;
/// The most bytes one part of an XLSX workbook (a zip entry) may unpack
/// to, and all of its parts together: a small file that unpacks to far
/// more is refused before it is read.
const MAX_XLSX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
const MAX_XLSX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
/// The most parts an XLSX workbook may have.
const MAX_XLSX_ENTRIES: usize = 10_000;

/// Read a file. More than `max_rows` rows is refused.
pub(crate) fn read(
    bytes: &[u8],
    format: Format,
    sheet: Option<&str>,
    delimiter: Option<u8>,
    max_rows: usize,
) -> Result<Sheet> {
    let sheet = match format {
        Format::Csv => read_csv(bytes, delimiter, max_rows)?,
        Format::Xlsx => read_xlsx(bytes, sheet, max_rows)?,
        Format::Jsonl => read_jsonl(bytes, max_rows)?,
    };
    check_columns(&sheet.columns)?;
    Ok(sheet)
}

fn too_wide(columns: usize) -> Error {
    Error::validation(format!(
        "the file has {columns} columns; an import reads at most {MAX_COLUMNS}"
    ))
}

fn too_many_cells() -> Error {
    Error::validation(format!(
        "the file has more than {MAX_CELLS} cells (rows times columns); split it into smaller files"
    ))
}

/// Refuse one more row when the rows so far, with this one, would pass
/// `max_rows` or the cells allowed.
fn room_for_row(rows: usize, columns: usize, max_rows: usize) -> Result<()> {
    if rows >= max_rows {
        return Err(too_many(max_rows));
    }
    if (rows + 1).saturating_mul(columns.max(1)) > MAX_CELLS {
        return Err(too_many_cells());
    }
    Ok(())
}

fn too_many(max_rows: usize) -> Error {
    Error::validation(format!(
        "the file has more than {max_rows} rows; split it into files of at most {max_rows}"
    ))
}

fn check_columns(columns: &[String]) -> Result<()> {
    if columns.is_empty() {
        return Err(Error::validation(
            "the file names no columns: its first row must name them",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for column in columns.iter().filter(|c| !c.is_empty()) {
        if !seen.insert(column) {
            return Err(Error::validation(format!(
                "the file names the column '{column}' twice"
            )));
        }
    }
    Ok(())
}

/// Text of a file: UTF-8 (without a byte order mark), else read as
/// Latin-1, which every byte is, as older systems export.
fn text_of(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// The delimiter of a CSV file, by its first line: whichever of comma,
/// semicolon, tab and bar it holds most of outside quotes.
fn guess_delimiter(text: &str) -> u8 {
    let first = text.lines().next().unwrap_or_default();
    let mut quoted = false;
    let mut counts = [0usize; 4];
    let candidates = [b',', b';', b'\t', b'|'];
    for byte in first.bytes() {
        if byte == b'"' {
            quoted = !quoted;
        } else if !quoted && let Some(i) = candidates.iter().position(|&c| c == byte) {
            counts[i] += 1;
        }
    }
    let best = (0..4).max_by_key(|&i| (counts[i], 4 - i)).unwrap_or(0);
    if counts[best] == 0 {
        b','
    } else {
        candidates[best]
    }
}

fn empty_row(cells: &[Value]) -> bool {
    cells
        .iter()
        .all(|c| c.is_null() || c.as_str().is_some_and(|s| s.trim().is_empty()))
}

fn read_csv(bytes: &[u8], delimiter: Option<u8>, max_rows: usize) -> Result<Sheet> {
    let text = text_of(bytes);
    let delimiter = delimiter.unwrap_or_else(|| guess_delimiter(&text));
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(delimiter)
        .from_reader(text.as_bytes());
    let mut sheet = Sheet::default();
    let mut header = true;
    // The line a record starts on, counted from its byte offset: the
    // reader's own count passes over blank lines.
    let bytes = text.as_bytes();
    let (mut counted_to, mut line_at) = (0usize, 1u32);
    let mut line_of = |offset: usize| {
        // The position may be that of blank lines the reader passed over.
        let mut offset = offset.min(bytes.len());
        while offset < bytes.len() && matches!(bytes[offset], b'\n' | b'\r') {
            offset += 1;
        }
        if offset > counted_to {
            line_at += bytes[counted_to..offset]
                .iter()
                .filter(|&&b| b == b'\n')
                .count() as u32;
            counted_to = offset;
        }
        line_at
    };
    for record in reader.records() {
        let record = record.map_err(|error| {
            let line = error.position().map_or(0, |p| line_of(p.byte() as usize));
            Error::validation(format!("line {line} of the file cannot be read as CSV"))
        })?;
        let line = record.position().map_or(0, |p| line_of(p.byte() as usize));
        if header {
            if record.len() > MAX_COLUMNS {
                return Err(too_wide(record.len()));
            }
            sheet.columns = record.iter().map(|c| c.trim().to_owned()).collect();
            header = false;
            continue;
        }
        let cells: Vec<Value> = (0..sheet.columns.len())
            .map(|i| match record.get(i) {
                Some(cell) if !cell.is_empty() => Value::String(cell.to_owned()),
                _ => Value::Null,
            })
            .collect();
        if empty_row(&cells) {
            continue;
        }
        room_for_row(sheet.rows.len(), sheet.columns.len(), max_rows)?;
        sheet.rows.push(Row { line, cells });
    }
    Ok(sheet)
}

/// An Excel date serial as `YYYY-MM-DD`, with the time when it has one.
/// In the 1900 date system (the usual one) day 1 is 1900-01-01, and Excel
/// counts a 29 February 1900 that never was: serials from 61 on are one
/// day ahead, serial 60 is that day, which is no date, and is returned
/// as it is written so that a date column refuses it. In the 1904 date
/// system (`is_1904`, older Mac workbooks) day 0 is 1904-01-01.
fn excel_date(serial: f64, is_1904: bool) -> Option<String> {
    if !serial.is_finite() || serial < 0.0 {
        return None;
    }
    let days = serial.floor();
    let base = if is_1904 {
        chrono::NaiveDate::from_ymd_opt(1904, 1, 1)?
    } else if days == 60.0 {
        return Some("1900-02-29".into());
    } else if days < 60.0 {
        chrono::NaiveDate::from_ymd_opt(1899, 12, 31)?
    } else {
        chrono::NaiveDate::from_ymd_opt(1899, 12, 30)?
    };
    let date = base.checked_add_signed(chrono::Duration::try_days(days as i64)?)?;
    let seconds = ((serial - days) * 86_400.0).round() as u32;
    if seconds == 0 || seconds >= 86_400 {
        return Some(date.format("%Y-%m-%d").to_string());
    }
    let time = chrono::NaiveTime::from_num_seconds_from_midnight_opt(seconds, 0)?;
    Some(date.and_time(time).format("%Y-%m-%dT%H:%M:%S").to_string())
}

fn xlsx_number(f: f64) -> Value {
    // A whole number is written as one: 12, not 12.0.
    if f.fract() == 0.0 && f.abs() < 9.0e15 {
        Value::from(f as i64)
    } else {
        serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
    }
}

fn xlsx_cell(cell: &calamine::DataRef<'_>, is_1904: bool) -> Value {
    use calamine::DataRef;
    match cell {
        DataRef::Empty => Value::Null,
        DataRef::String(text) => Value::String(text.clone()),
        DataRef::SharedString(text) => Value::String((*text).to_owned()),
        DataRef::Int(n) => Value::from(*n),
        DataRef::Float(f) => xlsx_number(*f),
        DataRef::Bool(b) => Value::Bool(*b),
        DataRef::DateTime(date) => {
            let serial = date.as_f64();
            match excel_date(serial, is_1904) {
                Some(text) => Value::String(text),
                None => xlsx_number(serial),
            }
        }
        DataRef::DateTimeIso(text) | DataRef::DurationIso(text) => Value::String(text.clone()),
        DataRef::Error(error) => Value::String(format!("#{error:?}")),
    }
}

/// Refuse a workbook whose parts unpack to more than an import reads,
/// before any of it is unpacked: the sizes are those its zip directory
/// declares, and reading a part stops at its declared size.
fn check_zip(bytes: &[u8]) -> Result<()> {
    let unreadable = || Error::validation("the file cannot be read as an XLSX workbook");
    let mut archive =
        zip::ZipArchive::new(std::io::Cursor::new(bytes)).map_err(|_| unreadable())?;
    if archive.len() > MAX_XLSX_ENTRIES {
        return Err(Error::validation(format!(
            "the workbook has {} parts; an import reads at most {MAX_XLSX_ENTRIES}",
            archive.len()
        )));
    }
    let mut total = 0u64;
    for index in 0..archive.len() {
        let entry = archive.by_index_raw(index).map_err(|_| unreadable())?;
        let size = entry.size();
        total = total.saturating_add(size);
        if size > MAX_XLSX_ENTRY_BYTES || total > MAX_XLSX_TOTAL_BYTES {
            return Err(Error::validation(format!(
                "the workbook unpacks to more than an import reads ({} MiB a part, {} MiB in \
                 all); save it as CSV or split it",
                MAX_XLSX_ENTRY_BYTES / 1024 / 1024,
                MAX_XLSX_TOTAL_BYTES / 1024 / 1024
            )));
        }
    }
    Ok(())
}

fn read_xlsx(bytes: &[u8], sheet_name: Option<&str>, max_rows: usize) -> Result<Sheet> {
    use calamine::Reader as _;
    check_zip(bytes)?;
    let mut workbook: calamine::Xlsx<_> =
        calamine::open_workbook_from_rs(std::io::Cursor::new(bytes))
            .map_err(|_| Error::validation("the file cannot be read as an XLSX workbook"))?;
    let names = workbook.sheet_names();
    let name = match sheet_name {
        Some(wanted) => names
            .iter()
            .find(|n| n.as_str() == wanted)
            .cloned()
            .ok_or_else(|| {
                Error::field(
                    "sheet",
                    format!(
                        "names no sheet of the workbook; it has {}",
                        names.join(", ")
                    ),
                )
            })?,
        None => names
            .first()
            .cloned()
            .ok_or_else(|| Error::validation("the workbook has no sheets"))?,
    };
    let is_1904 = workbook.has_1904_epoch();
    let unreadable = || Error::validation(format!("the sheet '{name}' cannot be read"));
    // The cells one by one, as the sheet holds them: only those with a
    // value are kept, so a sheet's declared size or one far cell does not
    // make a grid in memory.
    let mut reader = workbook
        .worksheet_cells_reader(&name)
        .map_err(|_| unreadable())?;
    let mut by_row: BTreeMap<u32, Vec<(usize, Value)>> = BTreeMap::new();
    let mut kept = 0usize;
    let mut width = 0usize;
    while let Some(cell) = reader.next_cell().map_err(|_| unreadable())? {
        let value = xlsx_cell(cell.get_value(), is_1904);
        if value.is_null() {
            continue;
        }
        let (row, col) = cell.get_position();
        let col = col as usize;
        if col >= MAX_COLUMNS {
            return Err(Error::validation(format!(
                "the sheet has a value in column {}; an import reads at most {MAX_COLUMNS} columns",
                col + 1
            )));
        }
        kept += 1;
        if kept > MAX_CELLS {
            return Err(too_many_cells());
        }
        width = width.max(col + 1);
        by_row.entry(row).or_default().push((col, value));
    }
    drop(reader);
    let mut sheet = Sheet::default();
    let mut header = true;
    for (row, values) in by_row {
        let line = row.saturating_add(1);
        let mut cells = vec![Value::Null; width];
        for (col, value) in values {
            cells[col] = value;
        }
        if header {
            if empty_row(&cells) {
                continue;
            }
            sheet.columns = cells
                .iter()
                .map(|v| match v {
                    Value::String(s) => s.trim().to_owned(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                })
                .collect();
            header = false;
            continue;
        }
        if empty_row(&cells) {
            continue;
        }
        room_for_row(sheet.rows.len(), sheet.columns.len(), max_rows)?;
        sheet.rows.push(Row { line, cells });
    }
    Ok(sheet)
}

fn read_jsonl(bytes: &[u8], max_rows: usize) -> Result<Sheet> {
    let text = text_of(bytes);
    let mut objects: Vec<(u32, Map<String, Value>)> = vec![];
    let mut sheet = Sheet::default();
    for (index, line) in text.lines().enumerate() {
        let number = index as u32 + 1;
        if line.trim().is_empty() {
            continue;
        }
        let object = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(object)) => object,
            _ => {
                return Err(Error::validation(format!(
                    "line {number} of the file is not a JSON object"
                )));
            }
        };
        for key in object.keys() {
            if !sheet.columns.contains(key) {
                if sheet.columns.len() >= MAX_COLUMNS {
                    return Err(Error::validation(format!(
                        "line {number} of the file names more than {MAX_COLUMNS} keys in all; \
                         an import reads at most {MAX_COLUMNS} columns"
                    )));
                }
                sheet.columns.push(key.clone());
            }
        }
        room_for_row(objects.len(), sheet.columns.len(), max_rows)?;
        objects.push((number, object));
    }
    if objects.len().saturating_mul(sheet.columns.len()) > MAX_CELLS {
        return Err(too_many_cells());
    }
    for (line, mut object) in objects {
        let cells = sheet
            .columns
            .iter()
            .map(|c| object.remove(c).unwrap_or(Value::Null))
            .collect();
        sheet.rows.push(Row { line, cells });
    }
    Ok(sheet)
}

/// A cell as text, for an error file: as it was read, or empty.
pub(crate) fn cell_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_takes_the_delimiter_its_header_uses() {
        let sheet = read(
            "\u{feff}code;name\nA;Apple\n\n\"B;1\";Banana\n".as_bytes(),
            Format::Csv,
            None,
            None,
            10,
        )
        .unwrap();
        assert_eq!(sheet.columns, ["code", "name"]);
        assert_eq!(sheet.rows.len(), 2);
        assert_eq!(sheet.rows[1].cells[0], "B;1");
        assert_eq!(sheet.rows[1].line, 4);
    }

    #[test]
    fn too_many_rows_are_refused() {
        let error = read(b"a\n1\n2\n3\n", Format::Csv, None, None, 2).unwrap_err();
        assert!(error.to_string().contains("more than 2 rows"), "{error}");
    }

    #[test]
    fn json_lines_keep_their_values() {
        let sheet = read(
            b"{\"a\": 1, \"b\": \"x\"}\n\n{\"c\": true}\n",
            Format::Jsonl,
            None,
            None,
            10,
        )
        .unwrap();
        assert_eq!(sheet.columns, ["a", "b", "c"]);
        assert_eq!(
            sheet.rows[0].cells,
            [Value::from(1), "x".into(), Value::Null]
        );
        assert_eq!(sheet.rows[1].line, 3);
        assert!(read(b"[1]\n", Format::Jsonl, None, None, 10).is_err());
    }

    #[test]
    fn latin1_text_is_read() {
        let sheet = read(b"name\nM\xfcller\n", Format::Csv, None, None, 10).unwrap();
        assert_eq!(sheet.rows[0].cells[0], "M\u{fc}ller");
    }

    #[test]
    fn excel_dates_are_iso() {
        assert_eq!(excel_date(46_022.0, false).unwrap(), "2025-12-31");
        assert_eq!(excel_date(46_022.5, false).unwrap(), "2025-12-31T12:00:00");
    }

    #[test]
    fn excel_serials_follow_the_date_system_and_the_1900_leap_day() {
        // Before 1 March 1900 Excel's serials are one day behind the rest.
        assert_eq!(excel_date(1.0, false).unwrap(), "1900-01-01");
        assert_eq!(excel_date(59.0, false).unwrap(), "1900-02-28");
        assert_eq!(excel_date(60.0, false).unwrap(), "1900-02-29");
        assert_eq!(excel_date(61.0, false).unwrap(), "1900-03-01");
        // The 1904 system counts from 1 January 1904.
        assert_eq!(excel_date(0.0, true).unwrap(), "1904-01-01");
        assert_eq!(excel_date(44_560.0, true).unwrap(), "2025-12-31");
        assert!(excel_date(-1.0, false).is_none());
    }

    #[test]
    fn wide_files_are_refused() {
        let mut header = (0..=MAX_COLUMNS)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        header.push('\n');
        let error = read(header.as_bytes(), Format::Csv, None, None, 10).unwrap_err();
        assert!(error.to_string().contains("columns"), "{error}");

        let mut lines = String::new();
        for i in 0..=MAX_COLUMNS {
            lines.push_str(&format!("{{\"k{i}\": 1}}\n"));
        }
        let error = read(lines.as_bytes(), Format::Jsonl, None, None, 10_000).unwrap_err();
        assert!(error.to_string().contains("keys"), "{error}");

        // Rows times columns past the cells allowed.
        let header = (0..MAX_COLUMNS)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let row = vec!["1"; MAX_COLUMNS].join(",");
        let mut file = format!("{header}\n");
        for _ in 0..=(MAX_CELLS / MAX_COLUMNS) {
            file.push_str(&row);
            file.push('\n');
        }
        let error = read(file.as_bytes(), Format::Csv, None, None, 100_000).unwrap_err();
        assert!(error.to_string().contains("cells"), "{error}");
    }

    #[test]
    fn a_column_named_twice_is_refused() {
        assert!(read(b"a,a\n1,2\n", Format::Csv, None, None, 10).is_err());
    }

    #[test]
    fn formats_follow_the_extension() {
        assert_eq!(Format::of_filename("x.XLSX"), Some(Format::Xlsx));
        assert_eq!(Format::of_filename("x.csv"), Some(Format::Csv));
        assert_eq!(Format::of_filename("x"), None);
    }
}
