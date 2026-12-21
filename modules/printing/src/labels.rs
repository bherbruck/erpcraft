//! Labels (#5): a record's label in ZPL for a label printer, or as a PDF,
//! from a `label_template`, and print jobs that carry labels (or a
//! carrier's label, or a traveler) to a `label_printer`.
//!
//! **Templates.** A template is for one resource (an item, a lot, a
//! handling unit, any entity, document type or record type) and one
//! format. The one asked for is used, else the default for the record's
//! company, else the default for all companies, else a built-in one. It is
//! MiniJinja with:
//!
//! - `record`: the record, as the caller may read it;
//! - `resource`, `id`, `line_no`, `label` (what the record is shown as);
//! - `code`: a code linked to the record (`code.link`), else the value of
//!   a module's scan key on it (a handling unit's code), else nothing;
//! - `gtin`: the GTIN linked to the record, or to the record it is within
//!   (a lot's item);
//! - `gs1`: the GS1 element string for the record, bracketed (`(00)…` for
//!   a handling unit with an SSCC; `(01)…(10)…` for a lot of an item with
//!   a GTIN), and `gs1_data`, the same run together with GS separators;
//! - the filter `yymmdd`, for GS1 dates, and the filter `barcode`, for a
//!   value in a ZPL `^BC` field (its `>` written `><`, so data cannot
//!   switch Code 128 subsets or add FNC1).
//!
//! In ZPL every value printed is escaped for `^FH`: `^`, `~` and `_` are
//! written as `_5E`, `_7E` and `_5F`, so data cannot add commands to the
//! label. Put `^FH` before each `^FD` that prints a value.
//!
//! A PDF template writes lines, each one thing on the label, top to
//! bottom: `text <points> <text>`, `bold <points> <text>`,
//! `barcode <mm high> <data>` (Code 128), `gs1 <mm high> <(01)…>`
//! (GS1-128), `space <mm>`.

use base64::Engine;
use erpcraft_kernel::registry::Registry;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, document, entity, schemars,
};
use minijinja::{AutoEscape, Environment, UndefinedBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::label_pdf::{self, Item};

/// The permission to queue print jobs on a company's printers.
pub const PRINT: &str = "print_job:create";

/// The permission of a print agent: to take any print job's bytes in a
/// company, whatever record it prints.
pub const FETCH: &str = "print_job:fetch";

const ZPL_DEFAULT: &str = "^XA
^CI28
^FO30,30^A0N,36,36^FH^FD{{ label }}^FS
{% if gs1 %}^FO30,80^BY2^BCN,110,Y,N,N,D^FH^FD{{ gs1 | barcode }}^FS
{% elif code %}^FO30,80^BY2^BCN,110,Y,N,N^FH^FD{{ code | barcode }}^FS
{% endif %}^XZ
";

const PDF_DEFAULT: &str = "bold 11 {{ label }}
space 2
{% if gs1 %}gs1 14 {{ gs1 }}
text 8 {{ gs1 }}
{% elif code %}barcode 14 {{ code }}
text 8 {{ code }}
{% endif %}";

/// Escape a value for a ZPL field read with `^FH`.
pub fn zpl_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '_' => out.push_str("_5F"),
            '^' => out.push_str("_5E"),
            '~' => out.push_str("_7E"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// Escape a value for a Code 128 field (`^BC`): `>` starts an invocation
/// code there (a subset switch, FNC1), so a value's own `>` is written
/// `><`, which prints as `>`. Use it as `{{ code | barcode }}` in every
/// `^BC` field.
pub fn zpl_barcode(text: &str) -> String {
    text.replace('>', "><")
}

/// Keep a PDF line's value on its line.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\u{1d}' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

fn yymmdd(value: String) -> String {
    // 2027-01-31 -> 270131
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    if digits.len() >= 8 {
        digits[2..8].to_owned()
    } else {
        String::new()
    }
}

fn environment(format: &str) -> Environment<'static> {
    let mut env = Environment::new();
    env.set_fuel(Some(crate::engine::FUEL));
    env.set_recursion_limit(20);
    env.set_auto_escape_callback(|_| AutoEscape::None);
    env.set_undefined_behavior(UndefinedBehavior::Chainable);
    env.remove_global("debug");
    env.add_filter("yymmdd", yymmdd);
    let zpl = format == "zpl";
    env.add_filter(
        "barcode",
        move |value: String| {
            if zpl { zpl_barcode(&value) } else { value }
        },
    );
    env.set_formatter(move |out, _state, value| {
        let text = if value.is_undefined() || value.is_none() {
            String::new()
        } else {
            value.to_string()
        };
        let text = if zpl {
            zpl_escape(&text)
        } else {
            one_line(&text)
        };
        out.write_str(&text)
            .map_err(|_| minijinja::Error::new(minijinja::ErrorKind::WriteFailure, "write"))
    });
    env
}

/// Why a label template cannot be used.
pub(crate) fn check_source(format: &str, source: &str) -> std::result::Result<(), String> {
    if source.len() > crate::engine::MAX_SOURCE {
        return Err("the template is too long".into());
    }
    environment(format)
        .template_from_str(source)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn render_source(format: &str, source: &str, context: &Value) -> Result<String> {
    let env = environment(format);
    let out = env
        .template_from_str(source)
        .and_then(|t| t.render(minijinja::Value::from(minijinja::value::Serde(context))))
        .map_err(|e| Error::validation(format!("the label template cannot be rendered: {e}")))?;
    if out.len() > crate::engine::MAX_OUTPUT {
        return Err(Error::validation("the label is too large"));
    }
    Ok(out)
}

/// A PDF label's lines laid out on one page.
pub(crate) fn pdf_items(text: &str, width: f32) -> std::result::Result<Vec<Item>, String> {
    let margin = 3.0;
    let mut y = margin;
    let mut items = Vec::new();
    for line in text.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let (word, rest) = line
            .trim_start()
            .split_once(' ')
            .unwrap_or((line.trim(), ""));
        let (size, rest) = rest.split_once(' ').unwrap_or((rest, ""));
        let number = |what: &str| {
            size.parse::<f32>()
                .ok()
                .filter(|n| (0.0..=500.0).contains(n))
                .ok_or_else(|| format!("'{line}': {what} must be a number"))
        };
        match word {
            "text" | "bold" => {
                let points = number("the size in points")?;
                y += points / (72.0 / 25.4);
                items.push(Item::Text {
                    x: margin,
                    y,
                    size: points,
                    bold: word == "bold",
                    text: rest.to_owned(),
                });
                y += 1.0;
            }
            "barcode" | "gs1" => {
                let height = number("the height in mm")?;
                let (data, gs1) = if word == "gs1" {
                    let elements = parse_bracketed(rest)?;
                    let (_, data) = erpcraft_kernel::gs1::encode(&elements)
                        .map_err(|e| format!("'{rest}': {e}"))?;
                    (data, true)
                } else {
                    (rest.to_owned(), false)
                };
                if data.is_empty() {
                    continue;
                }
                // As wide as fits, down to a third of a millimetre.
                let full = label_pdf::barcode_width(&data, gs1, 1.0)
                    .ok_or_else(|| format!("'{rest}' cannot be written as Code 128"))?;
                let module = ((width - 2.0 * margin) / full).clamp(0.19, 0.5);
                items.push(Item::Barcode {
                    x: margin,
                    y,
                    height,
                    module,
                    data,
                    gs1,
                });
                y += height + 1.0;
            }
            "space" => y += number("the space in mm")?,
            other => {
                return Err(format!(
                    "'{other}' is not a label line: text, bold, barcode, gs1 or space"
                ));
            }
        }
    }
    Ok(items)
}

fn parse_bracketed(text: &str) -> std::result::Result<Vec<erpcraft_kernel::gs1::Element>, String> {
    match erpcraft_kernel::gs1::parse(text.trim()) {
        Ok(Some(gs1)) => Ok(gs1.elements),
        Ok(None) => Err(format!("'{text}' is not a GS1 element string")),
        Err(e) => Err(format!("'{text}': {e}")),
    }
}

/// The checks of a label template beyond its fields' types.
pub(crate) fn validate_template(registry: &Registry, data: &Map<String, Value>) -> Result<()> {
    if let Some(resource) = data.get("resource").and_then(Value::as_str) {
        let known = registry.entity(resource).is_ok()
            || registry.doc_type(resource).is_ok()
            || registry.owned_resource(resource).is_some()
            || erpcraft_kernel::record_type::is_type_name(resource);
        if !known {
            return Err(Error::field(
                "resource",
                format!("'{resource}' is not an entity, a document type or a resource"),
            ));
        }
    }
    if let (Some(body), Some(format)) = (
        data.get("body").and_then(Value::as_str),
        data.get("format").and_then(Value::as_str).or(Some("zpl")),
    ) {
        check_source(format, body)
            .map_err(|problem| Error::field("body", format!("cannot be used: {problem}")))?;
    }
    Ok(())
}

/// The checks of a printer beyond its fields' types: a known kind, and
/// what its driver needs.
pub(crate) fn validate_printer(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    let host = data.get("host").and_then(Value::as_str);
    let port = data.get("port").and_then(Value::as_i64).map(|p| p as i32);
    if let Some(kind) = data.get("kind").and_then(Value::as_str) {
        let Some(driver) = crate::printer::driver(kind) else {
            return Err(Error::field(
                "kind",
                format!("must be one of {}", crate::printer::kinds().join(", ")),
            ));
        };
        driver
            .check(host, port)
            .map_err(|e| Error::field("host", e))?;
    } else if let Some(host) = host
        && crate::printer::driver("zpl_tcp")
            .is_some_and(|d| d.check(Some(host), port.or(Some(9100))).is_err())
    {
        return Err(Error::field("host", "must be a host name or an address"));
    }
    Ok(())
}

// --------------------------------------------------------------- context

/// The record as the caller may read it, as JSON.
async fn read_record(ctx: &mut Ctx<'_>, resource: &str, id: Uuid) -> Result<Value> {
    let registry = ctx.kernel.registry();
    if registry.entity(resource).is_ok() {
        return entity::get(ctx, resource, id).await;
    }
    if registry.doc_type(resource).is_ok() {
        let view = document::get(ctx, resource, id).await?;
        return Ok(serde_json::to_value(view).unwrap_or(Value::Null));
    }
    if erpcraft_kernel::record_type::is_type_name(resource) {
        let record = erpcraft_kernel::record_type::get(ctx, resource, id).await?;
        return Ok(serde_json::to_value(record).unwrap_or(Value::Null));
    }
    Ok(json!({ "id": id }))
}

/// The first code linked to the record (and line), of the symbologies
/// given or any.
async fn linked_code(
    ctx: &mut Ctx<'_>,
    resource: &str,
    id: Uuid,
    line_no: Option<i32>,
    symbologies: &[&str],
) -> Result<Option<String>> {
    let symbologies: Vec<String> = symbologies.iter().map(|s| (*s).to_owned()).collect();
    Ok(sqlx::query_scalar(
        "SELECT value FROM code
         WHERE resource = $1 AND record_id = $2 AND COALESCE(line_no, 0) = COALESCE($3, 0)
           AND (cardinality($4::text[]) = 0 OR symbology = ANY($4))
         ORDER BY created_at, id LIMIT 1",
    )
    .bind(resource)
    .bind(id)
    .bind(line_no)
    .bind(&symbologies)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

/// What a label template is rendered with. The record must be readable
/// by the caller; one that is not is not found.
pub(crate) async fn context(
    ctx: &mut Ctx<'_>,
    resource: &str,
    id: Uuid,
    line_no: Option<i32>,
) -> Result<(Value, Option<Uuid>)> {
    let Some(reached) = erpcraft_kernel::code::reach(ctx, resource, id, "read").await? else {
        return Err(Error::not_found(resource));
    };
    let record = read_record(ctx, resource, id).await?;
    let label = erpcraft_kernel::link_name::names(ctx, resource, &[id], None)
        .await?
        .into_iter()
        .next()
        .filter(|n| n.available)
        .map_or_else(|| id.to_string(), |n| n.label);
    let keys: Vec<erpcraft_kernel::scan::ScanKey> = ctx
        .kernel
        .registry()
        .scan_keys()
        .filter(|(_, k)| k.entity == resource)
        .map(|(_, k)| k.clone())
        .collect();
    let field = |name: &str| {
        record
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .filter(|v| !v.is_empty())
    };
    // The code: a linked one, else a plain key's value.
    let mut code = linked_code(ctx, resource, id, line_no, &[]).await?;
    if code.is_none() && line_no.is_none() {
        code = keys.iter().find(|k| k.plain).and_then(|k| field(k.field));
    }
    let mut gtin = if line_no.is_none() {
        linked_code(ctx, resource, id, None, &["gtin"]).await?
    } else {
        None
    };
    let mut elements: Vec<erpcraft_kernel::gs1::Element> = Vec::new();
    let element = |ai: &str, value: String| erpcraft_kernel::gs1::Element {
        ai: ai.to_owned(),
        value,
    };
    if line_no.is_none() {
        let sscc = match linked_code(ctx, resource, id, None, &["sscc"]).await? {
            Some(sscc) => Some(sscc),
            None => keys
                .iter()
                .filter(|k| k.gs1_ai == Some("00") && k.within.is_none())
                .find_map(|k| field(k.field))
                .filter(|v| {
                    v.len() == 18
                        && v.bytes().all(|b| b.is_ascii_digit())
                        && erpcraft_kernel::gs1::valid_check_digit(v)
                }),
        };
        if let Some(sscc) = sscc {
            elements.push(element("00", sscc));
        } else {
            // A key within another record named by its GTIN: a lot of an item.
            for key in keys
                .iter()
                .filter(|k| k.within.is_some_and(|(_, ai)| ai == "01"))
            {
                let (within_field, _) = key.within.expect("filtered");
                let (Some(parent), Some(value)) = (field(within_field), field(key.field)) else {
                    continue;
                };
                let Ok(parent) = Uuid::parse_str(&parent) else {
                    continue;
                };
                let Some(parent_resource) = ctx
                    .kernel
                    .registry()
                    .entity(resource)
                    .ok()
                    .and_then(|m| m.fields.iter().find(|f| f.name == within_field).cloned())
                    .and_then(|f| match f.ty {
                        erpcraft_kernel::FieldType::Link { entity, .. } => Some(entity),
                        _ => None,
                    })
                else {
                    continue;
                };
                if let Some(parent_gtin) =
                    linked_code(ctx, &parent_resource, parent, None, &["gtin"]).await?
                {
                    gtin = Some(parent_gtin.clone());
                    elements = vec![
                        element("01", parent_gtin),
                        element(key.gs1_ai.unwrap_or("10"), value),
                    ];
                    break;
                }
            }
            if elements.is_empty()
                && let Some(gtin) = &gtin
            {
                elements.push(element("01", gtin.clone()));
            }
        }
    }
    let (gs1, gs1_data) = match erpcraft_kernel::gs1::encode(&elements) {
        Ok((human, data)) if !elements.is_empty() => (Some(human), Some(data)),
        _ => (None, None),
    };
    Ok((
        json!({
            "resource": resource,
            "id": id,
            "line_no": line_no,
            "label": label,
            "record": record,
            "code": code,
            "gtin": gtin,
            "gs1": gs1,
            "gs1_data": gs1_data,
        }),
        reached.company_id,
    ))
}

/// The template to use: the one asked for, else the default for the
/// company, else for all companies; `None` for the built-in one.
async fn template(
    ctx: &mut Ctx<'_>,
    template_id: Option<Uuid>,
    resource: &str,
    format: &str,
    company: Option<Uuid>,
) -> Result<Option<(Uuid, String, Option<f32>, Option<f32>, String)>> {
    type Row = (Uuid, String, Option<f64>, Option<f64>, String, String);
    let row: Option<Row> = match template_id {
        Some(id) => {
            let row: Option<Row> = sqlx::query_as(
                "SELECT id, body, width_mm::float8, height_mm::float8, format, resource
                 FROM label_template WHERE id = $1 AND active",
            )
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            let row = row.ok_or_else(|| Error::not_found("label_template"))?;
            if row.5 != resource {
                return Err(Error::field(
                    "template_id",
                    format!("the template labels {}, not {resource}", row.5),
                ));
            }
            Some(row)
        }
        None => {
            sqlx::query_as(
                "SELECT id, body, width_mm::float8, height_mm::float8, format, resource
                 FROM label_template
                 WHERE resource = $1 AND format = $2 AND is_default AND active
                   AND (company_id = $3 OR company_id IS NULL)
                 ORDER BY company_id NULLS LAST LIMIT 1",
            )
            .bind(resource)
            .bind(format)
            .bind(company)
            .fetch_optional(&mut *ctx.conn)
            .await?
        }
    };
    Ok(row.map(|(id, body, w, h, format, _)| {
        (id, body, w.map(|v| v as f32), h.map(|v| v as f32), format)
    }))
}

/// A rendered label.
pub(crate) struct Label {
    pub content_type: String,
    pub data: Vec<u8>,
    pub template_id: Option<Uuid>,
    pub company_id: Option<Uuid>,
}

/// Render the label of a record the caller may read.
pub(crate) async fn render(
    ctx: &mut Ctx<'_>,
    resource: &str,
    id: Uuid,
    line_no: Option<i32>,
    template_id: Option<Uuid>,
    format: Option<&str>,
) -> Result<Label> {
    let format = format.unwrap_or("zpl");
    if !matches!(format, "zpl" | "pdf") {
        return Err(Error::field("format", "must be zpl or pdf"));
    }
    let (context, company) = context(ctx, resource, id, line_no).await?;
    let found = template(ctx, template_id, resource, format, company).await?;
    let (template_id, body, width, height, format) = match found {
        Some((id, body, w, h, format)) => (Some(id), body, w, h, format),
        None => (
            None,
            if format == "zpl" {
                ZPL_DEFAULT
            } else {
                PDF_DEFAULT
            }
            .to_owned(),
            None,
            None,
            format.to_owned(),
        ),
    };
    let text = render_source(&format, &body, &context)?;
    let data = if format == "zpl" {
        text.into_bytes()
    } else {
        let (w, h) = (width.unwrap_or(100.0), height.unwrap_or(50.0));
        let items =
            pdf_items(&text, w).map_err(|e| Error::validation(format!("the label: {e}")))?;
        label_pdf::render(&[items], w, h, &format!("{resource} label"))
            .map_err(|e| Error::validation(format!("the label cannot be drawn: {e}")))?
    };
    Ok(Label {
        content_type: format,
        data,
        template_id,
        company_id: company,
    })
}

/// Queue `data` on a printer the caller may print on. The record printed,
/// if any, must be of the printer's company or of none.
pub(crate) async fn queue(
    ctx: &mut Ctx<'_>,
    printer_id: Uuid,
    content_type: &str,
    data: Vec<u8>,
    copies: i32,
    source: Option<(&str, Uuid, Option<Uuid>)>,
    template_id: Option<Uuid>,
) -> Result<PrintJob> {
    let printer: Option<(Uuid, String, bool)> =
        sqlx::query_as("SELECT company_id, kind, active FROM label_printer WHERE id = $1")
            .bind(printer_id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    let Some((company, kind, active)) = printer else {
        return Err(Error::not_found("label_printer"));
    };
    if !ctx.actor.can("label_printer:read", company) {
        return Err(Error::not_found("label_printer"));
    }
    ctx.require(PRINT, company)?;
    if !active {
        return Err(Error::state("the printer is not active"));
    }
    if let Some((_, _, Some(of))) = source
        && of != company
    {
        return Err(Error::field(
            "printer_id",
            "the printer is of another company than the record",
        ));
    }
    if let Some(driver) = crate::printer::driver(&kind)
        && !driver.accepts().contains(&content_type)
    {
        return Err(Error::field(
            "printer_id",
            format!("printers of kind '{kind}' do not print {content_type}"),
        ));
    }
    if !(1..=999).contains(&copies) {
        return Err(Error::field("copies", "is 1 to 999"));
    }
    if data.is_empty() || data.len() > MAX_DATA {
        return Err(Error::field("data", "is empty or larger than 8 MiB"));
    }
    let id = erpcraft_kernel::new_id();
    let job: PrintJob = sqlx::query_as(&format!(
        "INSERT INTO print_job (id, company_id, printer_id, template_id, resource, record_id,
                                content_type, data, copies, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
         RETURNING {JOB_COLUMNS}"
    ))
    .bind(id)
    .bind(company)
    .bind(printer_id)
    .bind(template_id)
    .bind(source.map(|s| s.0))
    .bind(source.map(|s| s.1))
    .bind(content_type)
    .bind(&data)
    .bind(copies)
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    ctx.touch("print_job", id);
    Ok(job)
}

/// The largest print job.
const MAX_DATA: usize = 8 * 1024 * 1024;

const JOB_COLUMNS: &str = "id, company_id, printer_id, template_id, resource, record_id, \
     content_type, copies, status, attempts, next_attempt_at, last_error, created_by, created_at, \
     sent_at";

/// A print job, without its bytes.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PrintJob {
    pub id: Uuid,
    pub company_id: Uuid,
    pub printer_id: Uuid,
    pub template_id: Option<Uuid>,
    /// The record printed, if any.
    pub resource: Option<String>,
    pub record_id: Option<Uuid>,
    /// zpl or pdf.
    pub content_type: String,
    pub copies: i32,
    /// queued, sending, sent, failed or cancelled.
    pub status: String,
    pub attempts: i32,
    pub next_attempt_at: chrono::DateTime<chrono::Utc>,
    pub last_error: Option<String>,
    pub created_by: Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub sent_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// A print job the caller may read, else not found.
async fn job(ctx: &mut Ctx<'_>, id: Uuid, permission: &str) -> Result<PrintJob> {
    let job: Option<PrintJob> = sqlx::query_as(&format!(
        "SELECT {JOB_COLUMNS} FROM print_job WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    let job = job
        .filter(|j| ctx.actor.can("print_job:read", j.company_id))
        .ok_or_else(|| Error::not_found("print_job"))?;
    ctx.require(permission, job.company_id)?;
    Ok(job)
}

// --------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RenderInput {
    /// What the record is: an entity, a document type, a record type or a
    /// resource, such as item, stock_lot or stock_hu.
    resource: String,
    /// The record.
    id: Uuid,
    /// The line of the record, for a label of one line (an operation).
    line_no: Option<i32>,
    /// The label template; omit for the default one.
    template_id: Option<Uuid>,
    /// zpl or pdf, when no template is given; zpl unless set.
    format: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct RenderedLabel {
    /// zpl or pdf.
    content_type: String,
    /// The ZPL, as text; null for a PDF.
    zpl: Option<String>,
    /// The PDF in base64; null for ZPL.
    pdf: Option<String>,
    /// The template used; null for the built-in one.
    template_id: Option<Uuid>,
}

pub(crate) struct RenderLabel;

#[async_trait]
impl Command for RenderLabel {
    type Input = RenderInput;
    type Output = RenderedLabel;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "label.render",
            "Render the label of a record you may read, in ZPL or as a PDF, with its label \
             template (the one given, else the default for its company, else for all, else the \
             built-in one): its name, its code and, where it has one, its GS1 string (an SSCC, \
             a GTIN with a lot). Nothing is printed; label.print queues it on a printer.",
        )
        .label("Render label")
        .resource("label_template")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RenderInput) -> Result<RenderedLabel> {
        let label = render(
            ctx,
            input.resource.trim(),
            input.id,
            input.line_no,
            input.template_id,
            input.format.as_deref(),
        )
        .await?;
        let zpl = label.content_type == "zpl";
        Ok(RenderedLabel {
            zpl: zpl.then(|| String::from_utf8_lossy(&label.data).into_owned()),
            pdf: (!zpl).then(|| base64::engine::general_purpose::STANDARD.encode(&label.data)),
            content_type: label.content_type,
            template_id: label.template_id,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrintInput {
    /// The printer.
    printer_id: Uuid,
    /// What the record is: an entity, a document type, a record type or a
    /// resource.
    resource: String,
    /// The record.
    id: Uuid,
    /// The line of the record, for a label of one line.
    line_no: Option<i32>,
    /// The label template; omit for the default one for the printer's
    /// format.
    template_id: Option<Uuid>,
    /// How many; 1 unless set.
    copies: Option<i32>,
}

pub(crate) struct PrintLabel;

#[async_trait]
impl Command for PrintLabel {
    type Input = PrintInput;
    type Output = PrintJob;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "label.print",
            "Print the label of a record you may read on a label printer of its company: it is \
             rendered as label.render does and queued as a print job, sent when this commits \
             and tried again if the printer cannot be reached.",
        )
        .permission(PRINT)
        .label("Print label")
        .resource("print_job")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PrintInput) -> Result<PrintJob> {
        let kind: Option<String> =
            sqlx::query_scalar("SELECT kind FROM label_printer WHERE id = $1")
                .bind(input.printer_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let format = match kind.as_deref().and_then(crate::printer::driver) {
            Some(d) if !d.accepts().contains(&"zpl") => "pdf",
            _ => "zpl",
        };
        let resource = input.resource.trim().to_owned();
        let label = render(
            ctx,
            &resource,
            input.id,
            input.line_no,
            input.template_id,
            Some(format),
        )
        .await?;
        queue(
            ctx,
            input.printer_id,
            &label.content_type,
            label.data,
            input.copies.unwrap_or(1),
            Some((&resource, input.id, label.company_id)),
            label.template_id,
        )
        .await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubmitInput {
    /// The printer.
    printer_id: Uuid,
    /// zpl or pdf.
    content_type: String,
    /// What to print, in base64: a carrier's label, a document.
    data_base64: String,
    /// How many; 1 unless set.
    copies: Option<i32>,
    /// The record it is for, if any: an entity, a document type or a
    /// resource. It must be one you may read, of the printer's company.
    resource: Option<String>,
    /// The id of that record.
    record_id: Option<Uuid>,
}

pub(crate) struct Submit;

#[async_trait]
impl Command for Submit {
    type Input = SubmitInput;
    type Output = PrintJob;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "print_job.submit",
            "Queue ready-made ZPL or PDF (a carrier's label, a document) on a printer of a \
             company you may print in. It is sent when this commits, and tried again if the \
             printer cannot be reached.",
        )
        .permission(PRINT)
        .label("Print")
        .resource("print_job")
        .target(false)
        .max_input_bytes(12 * 1024 * 1024)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SubmitInput) -> Result<PrintJob> {
        if !matches!(input.content_type.as_str(), "zpl" | "pdf") {
            return Err(Error::field("content_type", "must be zpl or pdf"));
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(input.data_base64.trim())
            .map_err(|_| Error::field("data_base64", "is not base64"))?;
        let source = match (input.resource.as_deref().map(str::trim), input.record_id) {
            (Some(resource), Some(id)) => {
                let Some(reached) = erpcraft_kernel::code::reach(ctx, resource, id, "read").await?
                else {
                    return Err(Error::not_found(resource));
                };
                Some((resource.to_owned(), id, reached.company_id))
            }
            (None, None) => None,
            _ => {
                return Err(Error::field(
                    "record_id",
                    "is given with resource, or neither is",
                ));
            }
        };
        queue(
            ctx,
            input.printer_id,
            &input.content_type,
            data,
            input.copies.unwrap_or(1),
            source.as_ref().map(|(r, i, c)| (r.as_str(), *i, *c)),
            None,
        )
        .await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct JobRef {
    /// The print job.
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct JobWithData {
    #[serde(flatten)]
    job: PrintJob,
    /// What it prints, in base64: for a spool printer, what the browser or
    /// agent prints.
    data_base64: String,
}

pub(crate) struct GetJob;

#[async_trait]
impl Command for GetJob {
    type Input = JobRef;
    type Output = JobWithData;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "print_job.get",
            "A print job with what it prints, in base64: how a browser or a print agent takes \
             the jobs of a spool printer. Takes print_job:read, and besides either read access \
             to the record printed, or print_job:fetch for a print agent.",
        )
        .permission("print_job:read")
        .label("Print job")
        .resource("print_job")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: JobRef) -> Result<JobWithData> {
        let job = job(ctx, input.id, "print_job:read").await?;
        // What a label prints is the record's data: only who may read the
        // record, or a print agent, takes it.
        if !ctx.actor.can(FETCH, job.company_id)
            && let (Some(resource), Some(record_id)) = (&job.resource, job.record_id)
            && erpcraft_kernel::code::reach(ctx, resource, record_id, "read")
                .await?
                .is_none()
        {
            return Err(Error::not_found("print_job"));
        }
        let data: Vec<u8> = sqlx::query_scalar("SELECT data FROM print_job WHERE id = $1")
            .bind(job.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
        Ok(JobWithData {
            job,
            data_base64: base64::engine::general_purpose::STANDARD.encode(data),
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListInput {
    /// Only this printer's jobs.
    printer_id: Option<Uuid>,
    /// Only jobs in this status: queued, sending, sent, failed or
    /// cancelled.
    status: Option<String>,
    /// At most this many, newest first; 50 unless set, at most 500.
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct JobList {
    items: Vec<PrintJob>,
}

pub(crate) struct ListJobs;

#[async_trait]
impl Command for ListJobs {
    type Input = ListInput;
    type Output = JobList;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "print_job.list",
            "Print jobs of the companies you may see them in, newest first: what was printed \
             where, what waits, and why a job failed.",
        )
        .permission("print_job:read")
        .label("Print jobs")
        .resource("print_job")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<JobList> {
        let limit = input.limit.unwrap_or(50).clamp(1, 500);
        let rows: Vec<PrintJob> = sqlx::query_as(&format!(
            "SELECT {JOB_COLUMNS} FROM print_job
             WHERE ($1::uuid IS NULL OR printer_id = $1) AND ($2::text IS NULL OR status = $2)
             ORDER BY created_at DESC, id LIMIT $3"
        ))
        .bind(input.printer_id)
        .bind(input.status)
        .bind(limit * 4)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let items = rows
            .into_iter()
            .filter(|j| ctx.actor.can("print_job:read", j.company_id))
            .take(limit as usize)
            .collect();
        Ok(JobList { items })
    }
}

pub(crate) struct Retry;

#[async_trait]
impl Command for Retry {
    type Input = JobRef;
    type Output = PrintJob;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "print_job.retry",
            "Send a failed or cancelled print job again, now, with its attempts counted afresh.",
        )
        .permission("print_job:update")
        .label("Retry")
        .resource("print_job")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: JobRef) -> Result<PrintJob> {
        let job = job(ctx, input.id, "print_job:update").await?;
        if matches!(job.status.as_str(), "queued" | "sending") {
            ctx.no_change();
            return Ok(job);
        }
        if job.status == "sent" {
            return Err(Error::state(
                "the job was sent; print it again with a new job",
            ));
        }
        // Only from failed or cancelled: the sender or a cancel may have
        // moved it since it was read.
        let moved = sqlx::query(
            "UPDATE print_job SET status = 'queued', attempts = 0, next_attempt_at = now(),
                    claimed_until = NULL
             WHERE id = $1 AND status IN ('failed', 'cancelled')",
        )
        .bind(job.id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if moved == 0 {
            return Err(Error::state("the job changed meanwhile; look at it again"));
        }
        ctx.touch("print_job", job.id);
        self::job(ctx, job.id, "print_job:read").await
    }
}

pub(crate) struct Cancel;

#[async_trait]
impl Command for Cancel {
    type Input = JobRef;
    type Output = PrintJob;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "print_job.cancel",
            "Cancel a print job that was not sent yet.",
        )
        .permission("print_job:update")
        .label("Cancel")
        .resource("print_job")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: JobRef) -> Result<PrintJob> {
        let job = job(ctx, input.id, "print_job:update").await?;
        match job.status.as_str() {
            "cancelled" => {
                ctx.no_change();
                return Ok(job);
            }
            "sent" => return Err(Error::state("the job was sent already")),
            "sending" => return Err(Error::state("the job is being sent now")),
            _ => {}
        }
        // Only a job not sent and not being sent: the sender may have taken
        // it since it was read.
        let cancelled = sqlx::query(
            "UPDATE print_job SET status = 'cancelled'
             WHERE id = $1 AND status IN ('queued', 'failed')",
        )
        .bind(job.id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if cancelled == 0 {
            return Err(Error::state("the job is being sent or was sent"));
        }
        ctx.touch("print_job", job.id);
        self::job(ctx, job.id, "print_job:read").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zpl_values_cannot_add_commands() {
        assert_eq!(zpl_escape("A^XZ~JR_1"), "A_5EXZ_7EJR_5F1");
        let out = render_source(
            "zpl",
            "^XA^FH^FD{{ label }}^FS^XZ",
            &json!({ "label": "x^FS^XZ^XA" }),
        )
        .unwrap();
        assert_eq!(out, "^XA^FH^FDx_5EFS_5EXZ_5EXA^FS^XZ");
        assert!(check_source("zpl", "{{ unclosed").is_err());
    }

    #[test]
    fn barcode_values_cannot_switch_code128_subsets() {
        assert_eq!(zpl_barcode("A>8B>:C"), "A><8B><:C");
        let out = render_source(
            "zpl",
            ZPL_DEFAULT,
            &json!({ "label": "L", "code": "AB>5123>8" }),
        )
        .unwrap();
        assert!(out.contains("^FDAB><5123><8^FS"), "{out}");
        // Outside a barcode the filter changes nothing in a PDF label.
        let pdf = render_source("pdf", "text 8 {{ v | barcode }}", &json!({ "v": "a>b" })).unwrap();
        assert_eq!(pdf, "text 8 a>b");
    }

    #[test]
    fn pdf_lines_become_items() {
        let items = pdf_items(
            "bold 11 Widget\nspace 2\ngs1 12 (01)09501101530003(10)L1\nbarcode 10 ABC\n",
            100.0,
        )
        .unwrap();
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[1], Item::Barcode { gs1: true, .. }));
        assert!(pdf_items("circle 3", 100.0).is_err());
        assert_eq!(yymmdd("2027-01-31".into()), "270131");
    }
}
