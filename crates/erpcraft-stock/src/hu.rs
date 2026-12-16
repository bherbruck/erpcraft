//! Handling units: a pallet, a case, a tote or any container that goods are
//! packed in and moved as one, known by its code: a GS1 SSCC-18 or a free
//! licence plate number (LPN).
//!
//! The ledger's rules (stock migration 16) hold whatever a module does:
//! what an HU holds is the running total of the stock entries that name it
//! ([`crate::StockLine::hu_id`]), never below zero; goods packed in HUs are
//! not issued as loose goods; an HU and everything in it, and the HUs
//! inside it, are in one warehouse. HUs carry no value.
//!
//! What is here: SSCC check digits, the HU a document line names (kept in
//! one table for every document type, like its lots), what an HU holds, and
//! the commands to create, nest, find and list HUs. Packing, unpacking and
//! moving goods post documents, which the inventory module provides.

use std::collections::{BTreeMap, HashMap};

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

// ------------------------------------------------------------------ GS1

/// The GS1 check digit of `digits` (the key without its check digit):
/// from the right, digits weigh 3 and 1 in turn. `None` unless all are
/// digits.
pub fn check_digit(digits: &str) -> Option<u8> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sum: u32 = digits
        .bytes()
        .rev()
        .enumerate()
        .map(|(i, b)| u32::from(b - b'0') * if i % 2 == 0 { 3 } else { 1 })
        .sum();
    Some(((10 - sum % 10) % 10) as u8)
}

/// Whether `code` is an SSCC: 18 digits, the last its check digit.
pub fn is_sscc(code: &str) -> bool {
    code.len() == 18
        && code.bytes().all(|b| b.is_ascii_digit())
        && check_digit(&code[..17]) == Some(code.as_bytes()[17] - b'0')
}

/// The SSCC made of an extension digit, a GS1 company prefix and a serial
/// reference, with its check digit. `None` when the parts do not fit in
/// 17 digits.
pub fn sscc(extension: u8, company_prefix: &str, serial: u64) -> Option<String> {
    if extension > 9
        || !(6..=12).contains(&company_prefix.len())
        || !company_prefix.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let width = 16 - company_prefix.len();
    let serial = format!("{serial:0width$}");
    if serial.len() != width {
        return None;
    }
    let body = format!("{extension}{company_prefix}{serial}");
    let check = check_digit(&body)?;
    Some(format!("{body}{check}"))
}

// ------------------------------------------------------------- entities

pub(crate) fn entities() -> Vec<EntityMeta> {
    let company = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .required()
            .immutable()
    };
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    let status = || {
        FieldMeta::new(
            "status",
            "Status",
            FieldType::options(&["released", "hold", "rejected"]),
        )
        .readonly()
        .help("Changed only with its command, which records why.")
    };
    vec![
        EntityMeta::new("stock_hu", "Handling unit")
            .field(company())
            .field(
                FieldMeta::new("code", "Code", FieldType::Text)
                    .required()
                    .immutable()
                    .help("The SSCC or licence plate number on its label."),
            )
            .field(FieldMeta::new("sscc", "SSCC", FieldType::Bool).readonly())
            .field(
                FieldMeta::new("kind", "Kind", FieldType::Text)
                    .help("pallet, case, tote, container: the company's own words."),
            )
            .field(
                FieldMeta::new("parent_id", "Inside", FieldType::link("stock_hu"))
                    .readonly()
                    .help("The handling unit this one sits in. Changed with stock_hu.nest."),
            )
            .field(
                FieldMeta::new("warehouse_id", "Warehouse", FieldType::link("warehouse"))
                    .readonly()
                    .help("Where it is, with everything in it. Changed by moving it."),
            )
            .field(status())
            .field(FieldMeta::new("status_reason", "Why", FieldType::Text).readonly())
            .field(
                FieldMeta::new("status_changed_at", "Status changed", FieldType::Timestamp)
                    .readonly(),
            )
            .field(created())
            .order_by(&["code"])
            .search(&["code"])
            .display(&["code"])
            .read_only()
            .company_field("company_id"),
        EntityMeta::new("stock_hu_setting", "Handling unit numbering")
            .field(company())
            .field(
                FieldMeta::new("gs1_company_prefix", "GS1 company prefix", FieldType::Text)
                    .help("6 to 12 digits; without it the company makes no SSCCs."),
            )
            .field(
                FieldMeta::new("extension_digit", "SSCC extension digit", FieldType::Int)
                    .help("The first digit of the company's SSCCs, 0 to 9."),
            )
            .field(
                FieldMeta::new("lpn_prefix", "Licence plate prefix", FieldType::Text)
                    .help("Put before the serial number of a handling unit that is not an SSCC."),
            )
            .field(
                FieldMeta::new("next_serial", "Next serial number", FieldType::Int)
                    .readonly()
                    .help("Given out by stock_hu.create."),
            )
            .field(created())
            .order_by(&["company_id"])
            .company_field("company_id"),
        EntityMeta::new("stock_status_change", "Stock status change")
            .field(company())
            .field(FieldMeta::new(
                "lot_id",
                "Lot",
                FieldType::link("stock_lot"),
            ))
            .field(FieldMeta::new(
                "hu_id",
                "Handling unit",
                FieldType::link("stock_hu"),
            ))
            .field(FieldMeta::new("from_status", "From", FieldType::Text))
            .field(FieldMeta::new("to_status", "To", FieldType::Text))
            .field(FieldMeta::new("reason", "Reason", FieldType::Text))
            .field(FieldMeta::new("user_id", "By", FieldType::Uuid))
            .field(FieldMeta::new(
                "changed_at",
                "Changed",
                FieldType::Timestamp,
            ))
            .order_by(&["changed_at", "id"])
            .read_only()
            .company_field("company_id"),
    ]
}

// ------------------------------------------------------- document lines

/// The HUs a document line names: the one its goods come out of or go
/// into, and for a transfer the one they arrive in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LineHu {
    pub hu_id: Option<Uuid>,
    pub to_hu_id: Option<Uuid>,
}

/// The `hu_id` field of a document line that moves stock.
pub fn field() -> FieldMeta {
    FieldMeta::new("hu_id", "Handling unit", FieldType::link("stock_hu")).help(
        "The handling unit (pallet, case) the line's goods come out of, or go into. Empty: \
         loose goods. For a tracked item the lots may be left out: they are then taken from \
         what the handling unit holds.",
    )
}

/// The `to_hu_id` field of a transfer line.
pub fn to_field() -> FieldMeta {
    FieldMeta::new(
        "to_hu_id",
        "Into handling unit",
        FieldType::link("stock_hu"),
    )
    .help("The handling unit the goods go into where they arrive. Empty: loose goods.")
}

/// Checks, as a draft is saved, that the HUs named are the company's. No
/// existence oracle: an HU of another company is not named.
pub async fn check(conn: &mut PgConnection, company_id: Uuid, lines: &[LineHu]) -> Result<()> {
    let ids: Vec<Uuid> = lines
        .iter()
        .flat_map(|l| [l.hu_id, l.to_hu_id])
        .flatten()
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let found: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT id) FROM stock_hu WHERE id = ANY ($1) AND company_id = $2",
    )
    .bind(&ids)
    .bind(company_id)
    .fetch_one(&mut *conn)
    .await?;
    let mut distinct = ids.clone();
    distinct.sort();
    distinct.dedup();
    if found as usize != distinct.len() {
        return Err(Error::validation(
            "a handling unit named is not one of the document's company",
        ));
    }
    Ok(())
}

/// Replace the HUs the lines of a document name: `lines` is each line's id
/// and its HUs. Lines not given name none.
pub async fn save(
    conn: &mut PgConnection,
    document_id: Uuid,
    lines: &[(Uuid, LineHu)],
) -> Result<()> {
    sqlx::query("DELETE FROM stock_line_hu WHERE document_id = $1")
        .bind(document_id)
        .execute(&mut *conn)
        .await?;
    let named: Vec<&(Uuid, LineHu)> = lines
        .iter()
        .filter(|(_, hu)| hu.hu_id.is_some() || hu.to_hu_id.is_some())
        .collect();
    if named.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO stock_line_hu (document_id, line_id, hu_id, to_hu_id)
         SELECT $1, * FROM unnest($2::uuid[], $3::uuid[], $4::uuid[])",
    )
    .bind(document_id)
    .bind(named.iter().map(|(id, _)| *id).collect::<Vec<_>>())
    .bind(named.iter().map(|(_, hu)| hu.hu_id).collect::<Vec<_>>())
    .bind(named.iter().map(|(_, hu)| hu.to_hu_id).collect::<Vec<_>>())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The HUs each line of a document names, by line id.
pub async fn of_document(
    conn: &mut PgConnection,
    document_id: Uuid,
) -> Result<HashMap<Uuid, LineHu>> {
    let rows: Vec<(Uuid, Option<Uuid>, Option<Uuid>)> =
        sqlx::query_as("SELECT line_id, hu_id, to_hu_id FROM stock_line_hu WHERE document_id = $1")
            .bind(document_id)
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(line, hu_id, to_hu_id)| (line, LineHu { hu_id, to_hu_id }))
        .collect())
}

/// Put each line's HUs on a loaded body: an object of `body[collection]`
/// whose line names an HU gets `hu_id` (and `to_hu_id`, when `to` is set).
/// Lines that name none are left as they are.
pub async fn attach(
    conn: &mut PgConnection,
    document_id: Uuid,
    body: &mut Value,
    collection: &str,
    to: bool,
) -> Result<()> {
    let named = of_document(conn, document_id).await?;
    if named.is_empty() {
        return Ok(());
    }
    if let Some(lines) = body[collection].as_array_mut() {
        for line in lines {
            let id = line["id"].as_str().and_then(|s| s.parse::<Uuid>().ok());
            if let Some(hu) = id.and_then(|id| named.get(&id)) {
                if hu.hu_id.is_some() {
                    line["hu_id"] = json!(hu.hu_id);
                }
                if to && hu.to_hu_id.is_some() {
                    line["to_hu_id"] = json!(hu.to_hu_id);
                }
            }
        }
    }
    Ok(())
}

/// What an HU holds of an item, by lot code: for a line that names the HU
/// and leaves its lots out ([`crate::lots::take`] then picks from it).
pub async fn lots_in(
    conn: &mut PgConnection,
    hu_id: Uuid,
    item_id: Uuid,
) -> Result<BTreeMap<String, Decimal>> {
    let rows: Vec<(String, Decimal)> = sqlx::query_as(
        "SELECT l.code, v.qty FROM stock_hu_level v JOIN stock_lot l ON l.id = v.lot_id
         WHERE v.hu_id = $1 AND v.item_id = $2 AND v.qty > 0 ORDER BY l.expiry_date NULLS LAST, l.code",
    )
    .bind(hu_id)
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The lots a line going out of an HU names: those given, or else, for a
/// tracked item, as much as the line moves taken from what the HU holds.
pub async fn default_lots(
    conn: &mut PgConnection,
    hu_id: Option<Uuid>,
    item_id: Uuid,
    qty: Decimal,
    given: &[crate::LineLot],
) -> Result<Vec<crate::LineLot>> {
    let Some(hu_id) = hu_id else {
        return Ok(given.to_vec());
    };
    if !given.is_empty() || crate::lots::tracking(conn, item_id).await? == crate::Tracking::None {
        return Ok(given.to_vec());
    }
    let held = lots_in(conn, hu_id, item_id).await?;
    Ok(crate::lots::take(&held, qty.abs()))
}

/// One HU and every HU inside it, at any depth, outermost first.
pub async fn tree(conn: &mut PgConnection, hu_id: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "WITH RECURSIVE down AS (
             SELECT id, 0 AS depth FROM stock_hu WHERE id = $1
             UNION ALL
             SELECT h.id, down.depth + 1 FROM stock_hu h JOIN down ON h.parent_id = down.id
             WHERE down.depth < 20)
         SELECT id FROM down ORDER BY depth, id",
    )
    .bind(hu_id)
    .fetch_all(&mut *conn)
    .await?)
}

/// What one HU holds itself, not counting the HUs inside it.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Content {
    pub hu_id: Uuid,
    pub item_id: Uuid,
    pub item_code: String,
    pub uom: String,
    pub lot_id: Option<Uuid>,
    /// The lot or serial number; none for an untracked item.
    pub lot: Option<String>,
    pub expiry_date: Option<chrono::NaiveDate>,
    pub warehouse_id: Uuid,
    pub qty: Decimal,
}

/// What these HUs hold, each by itself, by item and lot.
pub async fn contents(conn: &mut PgConnection, hu_ids: &[Uuid]) -> Result<Vec<Content>> {
    Ok(sqlx::query_as(
        "SELECT v.hu_id, v.item_id, i.code AS item_code, i.uom, v.lot_id, l.code AS lot,
                l.expiry_date, v.warehouse_id, trim_scale(v.qty) AS qty
         FROM stock_hu_level v JOIN item i ON i.id = v.item_id
         LEFT JOIN stock_lot l ON l.id = v.lot_id
         WHERE v.hu_id = ANY ($1) AND v.qty > 0
         ORDER BY v.hu_id, i.code, l.code",
    )
    .bind(hu_ids)
    .fetch_all(&mut *conn)
    .await?)
}

/// An HU as commands show it.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Hu {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub sscc: bool,
    pub kind: String,
    pub parent_id: Option<Uuid>,
    pub warehouse_id: Uuid,
    pub warehouse_code: String,
    /// released, hold or rejected: its own. Goods in it are held as well
    /// when an HU it sits in is not released.
    pub status: String,
    pub status_reason: Option<String>,
}

const HU_COLUMNS: &str = "h.id, h.company_id, h.code, h.sscc, h.kind, h.parent_id, \
                          h.warehouse_id, w.code AS warehouse_code, h.status, h.status_reason";

/// Load HUs by id, in the order of their codes.
pub async fn load(conn: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<Hu>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {HU_COLUMNS} FROM stock_hu h JOIN warehouse w ON w.id = h.warehouse_id
         WHERE h.id = ANY ($1) ORDER BY h.code"
    ))
    .bind(ids)
    .fetch_all(&mut *conn)
    .await?)
}

/// Load one HU, checking that the caller may `permission` in its company.
/// Missing and forbidden answer the same.
pub async fn load_for(ctx: &mut Ctx<'_>, hu_id: Uuid, permission: &str) -> Result<Hu> {
    let hu = load(&mut *ctx.conn, &[hu_id]).await?.into_iter().next();
    match hu {
        Some(hu) if ctx.actor.can(permission, hu.company_id) => Ok(hu),
        _ => Err(Error::not_found("handling unit")),
    }
}

// ------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateInput {
    /// The company the handling unit is the company's.
    company_id: Uuid,
    /// The warehouse (or location) it stands in.
    warehouse_id: Uuid,
    /// pallet (the default), case, tote, container: the company's own word,
    /// lower case.
    kind: Option<String>,
    /// The code on its label, when it already has one. A code of 18 digits
    /// with a correct check digit is taken as an SSCC. Empty: a new code is
    /// given out.
    code: Option<String>,
    /// With no code: give out an SSCC (needs the company's GS1 company
    /// prefix in its handling unit numbering) rather than a licence plate
    /// number.
    #[serde(default)]
    sscc: bool,
    /// The handling unit it is put in, in the same warehouse.
    parent_id: Option<Uuid>,
}

pub(crate) struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = Hu;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hu.create",
            "Create an empty handling unit (pallet, case, tote) in a warehouse, with the code on \
             its label or a new one: an SSCC-18 with its check digit from the company's GS1 \
             company prefix (sscc true), or a licence plate number. Goods go into it with \
             stock_hu.pack or with documents whose lines name it.",
        )
        .permission("stock_hu:create")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<Hu> {
        ctx.require("stock_hu:create", input.company_id)?;
        if !erpcraft_kernel::company::owns_all(
            &mut *ctx.conn,
            "warehouse",
            &[input.warehouse_id],
            input.company_id,
        )
        .await?
        {
            return Err(
                Error::validation("the warehouse is not one of the company's")
                    .with_field("warehouse_id"),
            );
        }
        let kind = input.kind.unwrap_or_else(|| "pallet".into());
        if kind.is_empty()
            || kind.len() > 32
            || !kind.starts_with(|c: char| c.is_ascii_lowercase())
            || !kind
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            return Err(Error::validation(
                "the kind is one lower-case word, such as pallet or case",
            )
            .with_field("kind"));
        }
        let (code, is_sscc) = match input.code.map(|c| c.trim().to_string()) {
            Some(code) if !code.is_empty() => {
                if code.len() > 64 {
                    return Err(
                        Error::validation("a code has at most 64 characters").with_field("code")
                    );
                }
                if code.len() == 18 && code.bytes().all(|b| b.is_ascii_digit()) && !is_sscc(&code) {
                    return Err(Error::validation(
                        "an SSCC of 18 digits whose check digit is wrong",
                    )
                    .with_field("code"));
                }
                let sscc = is_sscc(&code);
                (code, sscc)
            }
            _ => next_code(&mut *ctx.conn, input.company_id, input.sscc).await?,
        };
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM stock_hu WHERE company_id = $1 AND code = $2)",
        )
        .bind(input.company_id)
        .bind(&code)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if taken {
            return Err(
                Error::validation(format!("handling unit {code} exists already"))
                    .with_field("code"),
            );
        }
        let id = new_id();
        sqlx::query(
            "INSERT INTO stock_hu (id, company_id, code, sscc, kind, parent_id, warehouse_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(id)
        .bind(input.company_id)
        .bind(&code)
        .bind(is_sscc)
        .bind(&kind)
        .bind(input.parent_id)
        .bind(input.warehouse_id)
        .execute(&mut *ctx.conn)
        .await?;
        if let Some(parent) = input.parent_id {
            check_parent(ctx, id, parent).await?;
        }
        ctx.touch("stock_hu", id);
        Ok(load(&mut *ctx.conn, &[id]).await?.remove(0))
    }
}

/// The next code the company gives out: an SSCC or a licence plate number.
async fn next_code(
    conn: &mut PgConnection,
    company_id: Uuid,
    sscc_wanted: bool,
) -> Result<(String, bool)> {
    sqlx::query(
        "INSERT INTO stock_hu_setting (id, company_id) VALUES ($1, $2)
         ON CONFLICT (company_id) DO NOTHING",
    )
    .bind(new_id())
    .bind(company_id)
    .execute(&mut *conn)
    .await?;
    let (prefix, extension, lpn, serial): (Option<String>, i16, String, i64) = sqlx::query_as(
        "UPDATE stock_hu_setting SET next_serial = next_serial + 1 WHERE company_id = $1
         RETURNING gs1_company_prefix, extension_digit, lpn_prefix, next_serial - 1",
    )
    .bind(company_id)
    .fetch_one(&mut *conn)
    .await?;
    if sscc_wanted {
        let prefix = prefix.ok_or_else(|| {
            Error::validation(
                "the company has no GS1 company prefix in its handling unit numbering: it makes \
                 no SSCCs",
            )
        })?;
        let code = sscc(extension as u8, &prefix, serial as u64).ok_or_else(|| {
            Error::validation("the company's SSCC serial numbers are used up for its prefix")
        })?;
        Ok((code, true))
    } else {
        Ok((format!("{lpn}{serial:08}"), false))
    }
}

/// A parent HU: the company's, where the child is. The ledger checks the
/// rest at commit.
async fn check_parent(ctx: &mut Ctx<'_>, hu_id: Uuid, parent_id: Uuid) -> Result<()> {
    let found: Option<(Uuid, Uuid, Uuid)> = sqlx::query_as(
        "SELECT p.company_id, p.warehouse_id, h.warehouse_id
         FROM stock_hu p, stock_hu h WHERE p.id = $1 AND h.id = $2",
    )
    .bind(parent_id)
    .bind(hu_id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    match found {
        Some((company, parent_wh, wh)) if ctx.actor.can("stock_hu:read", company) => {
            if parent_wh != wh {
                return Err(Error::validation(
                    "a handling unit goes into another only where that one is: move it there first",
                )
                .with_field("parent_id"));
            }
            Ok(())
        }
        _ => Err(Error::validation("no such handling unit to put it in").with_field("parent_id")),
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct NestInput {
    /// The handling unit to put in another, or take out.
    hu_id: Uuid,
    /// The handling unit to put it in, in the same warehouse. Empty: take
    /// it out of the one it is in.
    parent_id: Option<Uuid>,
}

pub(crate) struct Nest;

#[async_trait]
impl Command for Nest {
    type Input = NestInput;
    type Output = Hu;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock_hu.nest",
            "Put a handling unit in another one in the same warehouse (a case on a pallet), or \
             take it out (parent_id empty). It then moves with the one it is in. No goods \
             move: nothing is posted. Goods in it that would be held less strictly after (taken \
             out of a handling unit on hold) need the policy stock.status_issue (context \
             nest).",
        )
        .permission("stock_hu:update")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: NestInput) -> Result<Hu> {
        let hu = load_for(ctx, input.hu_id, "stock_hu:update").await?;
        sqlx::query("SELECT 1 FROM stock_hu WHERE id = $1 FOR UPDATE")
            .bind(hu.id)
            .execute(&mut *ctx.conn)
            .await?;
        if hu.parent_id == input.parent_id {
            ctx.no_change();
            return Ok(hu);
        }
        if let Some(parent) = input.parent_id {
            check_parent(ctx, hu.id, parent).await?;
        }
        // Taken off a pallet on hold, what is in it would no longer be.
        crate::lot_status::ask_renest(ctx, hu.company_id, hu.id, input.parent_id, "nest").await?;
        sqlx::query("UPDATE stock_hu SET parent_id = $2 WHERE id = $1")
            .bind(hu.id)
            .bind(input.parent_id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("stock_hu", hu.id);
        Ok(load(&mut *ctx.conn, &[hu.id]).await?.remove(0))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LookupInput {
    /// The company the handling unit is the company's.
    company_id: Uuid,
    /// The code on its label: an SSCC or licence plate number. A scanned
    /// GS1-128 SSCC with its application identifier (00) is read too.
    code: Option<String>,
    /// Or its id.
    hu_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct LookupOutput {
    hu: Hu,
    /// The handling units it sits in, innermost first.
    path: Vec<Hu>,
    /// The handling units inside it, at any depth.
    inside: Vec<Hu>,
    /// What it and the handling units inside it hold, each by itself.
    contents: Vec<Content>,
    /// Whether it and every handling unit it sits in are released.
    released: bool,
    /// For its label: the GS1-128 element string of an SSCC, `(00)` and
    /// the code; the code itself otherwise.
    barcode: String,
}

pub(crate) struct Lookup;

#[async_trait]
impl Command for Lookup {
    type Input = LookupInput;
    type Output = LookupOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "stock_hu.lookup",
            "Find a handling unit by the code on its label (an SSCC, with or without its \
             application identifier 00, or a licence plate number) or its id: where it is, \
             its status, the handling units it sits in and those inside it, and what they \
             hold by item and lot. Also gives what a label shows: its barcode text.",
        )
        .permission("stock_hu:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LookupInput) -> Result<LookupOutput> {
        ctx.require("stock_hu:read", input.company_id)?;
        let id: Option<Uuid> = match (input.hu_id, input.code.as_deref()) {
            (Some(id), _) => Some(id),
            (None, Some(code)) => {
                let code = code.trim();
                let code = code
                    .strip_prefix("(00)")
                    .or_else(|| code.strip_prefix("00").filter(|c| c.len() == 18))
                    .unwrap_or(code);
                sqlx::query_scalar("SELECT id FROM stock_hu WHERE company_id = $1 AND code = $2")
                    .bind(input.company_id)
                    .bind(code)
                    .fetch_optional(&mut *ctx.conn)
                    .await?
            }
            (None, None) => {
                return Err(Error::validation(
                    "give the code or the id of the handling unit",
                ));
            }
        };
        let hu = match id {
            Some(id) => load(&mut *ctx.conn, &[id]).await?.into_iter().next(),
            None => None,
        };
        let hu = hu
            .filter(|h| h.company_id == input.company_id)
            .ok_or_else(|| Error::not_found("handling unit"))?;
        let ids = tree(&mut *ctx.conn, hu.id).await?;
        let inside = load(&mut *ctx.conn, &ids[1..]).await?;
        let up: Vec<Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE up AS (
                 SELECT parent_id AS id, 1 AS depth FROM stock_hu WHERE id = $1
                 UNION ALL
                 SELECT h.parent_id, up.depth + 1 FROM stock_hu h JOIN up ON h.id = up.id
                 WHERE up.depth < 20)
             SELECT id FROM up WHERE id IS NOT NULL ORDER BY depth",
        )
        .bind(hu.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut path = load(&mut *ctx.conn, &up).await?;
        path.sort_by_key(|h| up.iter().position(|u| *u == h.id));
        let contents = contents(&mut *ctx.conn, &ids).await?;
        let released = hu.status == "released" && path.iter().all(|h| h.status == "released");
        let barcode = if hu.sscc {
            format!("(00){}", hu.code)
        } else {
            hu.code.clone()
        };
        Ok(LookupOutput {
            hu,
            path,
            inside,
            contents,
            released,
            barcode,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForDocumentInput {
    /// The document whose postings moved goods in or out of handling units:
    /// a delivery, a receipt, a transfer.
    document_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct DocumentHu {
    #[serde(flatten)]
    hu: Hu,
    /// What the document moved with it, signed: out (below zero) or in.
    moved: Vec<Moved>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct Moved {
    hu_id: Uuid,
    item_id: Uuid,
    item_code: String,
    lot: Option<String>,
    /// The document line the goods were on.
    source_line_id: Option<Uuid>,
    qty: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct ForDocumentOutput {
    /// The handling units its live postings moved goods of, and the ones
    /// they sit in (with nothing moved of their own), in code order.
    hus: Vec<DocumentHu>,
}

pub(crate) struct ForDocument;

#[async_trait]
impl Command for ForDocument {
    type Input = ForDocumentInput;
    type Output = ForDocumentOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "stock_hu.for_document",
            "The handling units a posted document moved goods in or out of, with their codes \
             (SSCCs), kinds and the handling units they sit in, and what moved with each by \
             item, lot and document line. What a despatch advice reads the SSCCs of a \
             delivery from. Postings taken back are left out.",
        )
        .permission("stock_entry:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ForDocumentInput) -> Result<ForDocumentOutput> {
        let readable = erpcraft_kernel::document::readable(ctx, &[input.document_id]).await?;
        let company: Option<Uuid> =
            sqlx::query_scalar("SELECT company_id FROM document WHERE id = $1")
                .bind(input.document_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some(company) = company.filter(|_| readable.contains(&input.document_id)) else {
            return Err(Error::not_found("document"));
        };
        ctx.require("stock_entry:read", company)?;
        let moved: Vec<Moved> = sqlx::query_as(
            "SELECT e.hu_id, e.item_id, i.code AS item_code, l.code AS lot, e.source_line_id,
                    trim_scale(COALESCE(el.qty, e.qty)) AS qty
             FROM stock_entry e
             JOIN posting p ON p.id = e.posting_id
             JOIN item i ON i.id = e.item_id
             LEFT JOIN stock_entry_lot el ON el.entry_id = e.id
             LEFT JOIN stock_lot l ON l.id = el.lot_id
             WHERE p.document_id = $1 AND e.hu_id IS NOT NULL AND e.reverses_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM stock_entry r WHERE r.reverses_id = e.id)
             ORDER BY e.line_no, l.code",
        )
        .bind(input.document_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut ids: Vec<Uuid> = moved.iter().map(|m| m.hu_id).collect();
        ids.sort();
        ids.dedup();
        // And the HUs those sit in, for the packing hierarchy.
        let outer: Vec<Uuid> = sqlx::query_scalar(
            "WITH RECURSIVE up AS (
                 SELECT parent_id AS id, 1 AS depth FROM stock_hu WHERE id = ANY ($1)
                 UNION
                 SELECT h.parent_id, up.depth + 1 FROM stock_hu h JOIN up ON h.id = up.id
                 WHERE up.depth < 20)
             SELECT DISTINCT id FROM up WHERE id IS NOT NULL",
        )
        .bind(&ids)
        .fetch_all(&mut *ctx.conn)
        .await?;
        ids.extend(outer);
        ids.sort();
        ids.dedup();
        let mut by_hu: HashMap<Uuid, Vec<Moved>> = HashMap::new();
        for m in moved {
            by_hu.entry(m.hu_id).or_default().push(m);
        }
        let hus = load(&mut *ctx.conn, &ids)
            .await?
            .into_iter()
            .map(|hu| DocumentHu {
                moved: by_hu.remove(&hu.id).unwrap_or_default(),
                hu,
            })
            .collect();
        Ok(ForDocumentOutput { hus })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sscc_check_digits() {
        // The GS1 general specifications' example.
        assert_eq!(check_digit("37610425002123456"), Some(9));
        assert!(is_sscc("376104250021234569"));
        assert!(!is_sscc("376104250021234568"));
        assert!(!is_sscc("37610425002123456"));
        assert_eq!(
            sscc(3, "7610425", 2123456).as_deref(),
            Some("376104250021234569")
        );
        assert_eq!(sscc(0, "12345", 1), None, "prefix too short");
        assert_eq!(sscc(0, "123456789012", 99999), None, "serial too long");
    }
}
