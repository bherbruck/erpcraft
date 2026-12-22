//! Bills in force and their versions (manufacturing migration 16).
//!
//! A bill of materials holds from `valid_from` to `valid_to` (both days
//! included, open on a side left empty) and, if it names a `site_id`, at
//! that site only. Versions form a chain: a version names the bill it
//! supersedes and makes the same product. The bill in force for a product
//! on a day at a site is the active one whose dates hold that day, a
//! site's own bill before one for every site, then the latest start, then
//! the latest version ([`in_force`]).
//!
//! Releasing a production order takes the version of its bill's chain in
//! force on the order's date at its warehouse's site ([`pick_at_release`]):
//! an order drafted against last month's version makes this month's. A
//! released order keeps the copy it took. [`CreateVersion`] writes a new
//! version, copying the superseded bill's lines (unless new ones are
//! given), activities and routings, and ends the superseded bill the day
//! before the new one starts.

use chrono::NaiveDate;
use erpcraft_kernel::document::Document;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::{Order, check_qty};

/// The fields migration 16 and 17 add to `bom`, pushed onto its entity.
pub(crate) fn extend_bom(all: &mut [EntityMeta]) {
    let Some(bom) = all.iter_mut().find(|m| m.name == "bom") else {
        return;
    };
    bom.fields.extend([
        FieldMeta::new("valid_from", "Valid from", FieldType::Date)
            .help("The first day the bill is in force; in force from always when empty."),
        FieldMeta::new("valid_to", "Valid to", FieldType::Date)
            .help("The last day the bill is in force; with no end when empty."),
        FieldMeta::new("site_id", "Site", FieldType::link("site")).help(
            "The site the bill is for; every site when empty. A site's own bill comes before \
             one for every site.",
        ),
        FieldMeta::new("supersedes_id", "Supersedes", FieldType::link("bom"))
            .immutable()
            .help("The bill this one is a new version of, making the same product."),
        FieldMeta::new("version", "Version", FieldType::Int)
            .readonly()
            .help("Its place in its chain of versions, from 1."),
        FieldMeta::new("spec_id", "Specification", FieldType::link("recipe_spec"))
            .help("The recipe specification the bill was made to."),
    ]);
}

/// The bill in force for `item_id` on `on` at `site` (any site when
/// `None`: then only bills for every site count), within one chain of
/// versions when `chain` is given. Inactive bills count only when
/// `inactive_too`.
pub async fn in_force(
    conn: &mut PgConnection,
    item_id: Uuid,
    on: NaiveDate,
    site: Option<Uuid>,
    chain: Option<Uuid>,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM bom
         WHERE item_id = $1 AND active
           AND (valid_from IS NULL OR valid_from <= $2)
           AND (valid_to IS NULL OR valid_to >= $2)
           AND (site_id IS NULL OR site_id = $3)
           AND ($4::uuid IS NULL OR chain_id = $4)
         ORDER BY (site_id IS NOT NULL) DESC, valid_from DESC NULLS LAST, version DESC, code
         LIMIT 1",
    )
    .bind(item_id)
    .bind(on)
    .bind(site)
    .bind(chain)
    .fetch_optional(&mut *conn)
    .await?)
}

/// At release: the version of the order's bill's chain in force on the
/// order's date at its warehouse's site replaces the bill it names. With
/// none active in force, the named bill stays if its own dates and site
/// hold (whether an inactive bill may be used is the policy's to say);
/// otherwise the release is refused.
pub(crate) async fn pick_at_release(
    ctx: &mut Ctx<'_>,
    doc: &Document,
    mut order: Order,
) -> Result<Order> {
    let site: Option<Uuid> = sqlx::query_scalar("SELECT site_id FROM warehouse WHERE id = $1")
        .bind(order.warehouse_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
    let (code, chain, holds): (String, Uuid, bool) = sqlx::query_as(
        "SELECT code, chain_id,
                (valid_from IS NULL OR valid_from <= $2) AND (valid_to IS NULL OR valid_to >= $2)
                AND (site_id IS NULL OR site_id IS NOT DISTINCT FROM $3)
         FROM bom WHERE id = $1",
    )
    .bind(order.bom_id)
    .bind(doc.doc_date)
    .bind(site)
    .fetch_one(&mut *ctx.conn)
    .await?;
    match in_force(
        &mut *ctx.conn,
        order.item_id,
        doc.doc_date,
        site,
        Some(chain),
    )
    .await?
    {
        Some(id) if id == order.bom_id => {}
        Some(id) => {
            sqlx::query("UPDATE production_order SET bom_id = $2 WHERE document_id = $1")
                .bind(doc.id)
                .bind(id)
                .execute(&mut *ctx.conn)
                .await?;
            order.bom_id = id;
        }
        None if holds => {}
        None => {
            return Err(Error::validation(format!(
                "no version of bill of materials {code} is in force on {} at the order's site",
                doc.doc_date
            )));
        }
    }
    Ok(order)
}

// --------------------------------------------------------------- in force

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InForceInput {
    /// The product.
    item_id: Uuid,
    /// The day; today when omitted.
    on: Option<NaiveDate>,
    /// The site; only bills for every site count when omitted (and no
    /// warehouse is given).
    site_id: Option<Uuid>,
    /// A warehouse, standing for its site.
    warehouse_id: Option<Uuid>,
    /// Only versions of this bill's chain.
    bom_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct BillInForce {
    pub id: Uuid,
    pub code: String,
    pub name: String,
    pub version: i32,
    pub valid_from: Option<NaiveDate>,
    pub valid_to: Option<NaiveDate>,
    pub site_id: Option<Uuid>,
    pub supersedes_id: Option<Uuid>,
    pub spec_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct InForceOutput {
    pub on: NaiveDate,
    pub site_id: Option<Uuid>,
    /// The bill in force; null when there is none.
    pub bill: Option<BillInForce>,
}

const BILL_COLUMNS: &str =
    "id, code, name, version, valid_from, valid_to, site_id, supersedes_id, spec_id";

pub(crate) struct InForce;

#[async_trait]
impl Command for InForce {
    type Input = InForceInput;
    type Output = InForceOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "bom.in_force",
            "The bill of materials in force for a product on a day (today when omitted) at a \
             site (or a warehouse's site): the active bill whose dates hold that day, a site's \
             own bill before one for every site, then the latest start, then the latest \
             version. bom_id keeps to that bill's chain of versions, as releasing a production \
             order does.",
        )
        .permission("bom:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: InForceInput) -> Result<InForceOutput> {
        ctx.actor.require_global("bom:read")?;
        let on = input.on.unwrap_or_else(|| chrono::Utc::now().date_naive());
        let mut site = input.site_id;
        if let Some(warehouse) = input.warehouse_id {
            let found: Option<Option<Uuid>> =
                sqlx::query_scalar("SELECT site_id FROM warehouse WHERE id = $1")
                    .bind(warehouse)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            // A warehouse the caller may not read is not told apart from
            // one that does not exist.
            let readable = match found {
                Some(_) => {
                    let company: Uuid =
                        sqlx::query_scalar("SELECT company_id FROM warehouse WHERE id = $1")
                            .bind(warehouse)
                            .fetch_one(&mut *ctx.conn)
                            .await?;
                    ctx.actor.can("warehouse:read", company)
                }
                None => false,
            };
            if !readable {
                return Err(Error::field("warehouse_id", "no such warehouse"));
            }
            site = site.or(found.flatten());
        }
        let chain: Option<Uuid> = match input.bom_id {
            Some(bom) => Some(
                sqlx::query_scalar("SELECT chain_id FROM bom WHERE id = $1")
                    .bind(bom)
                    .fetch_optional(&mut *ctx.conn)
                    .await?
                    .ok_or_else(|| Error::field("bom_id", "no such bill of materials"))?,
            ),
            None => None,
        };
        let bill = match in_force(&mut *ctx.conn, input.item_id, on, site, chain).await? {
            Some(id) => Some(
                sqlx::query_as(&format!("SELECT {BILL_COLUMNS} FROM bom WHERE id = $1"))
                    .bind(id)
                    .fetch_one(&mut *ctx.conn)
                    .await?,
            ),
            None => None,
        };
        Ok(InForceOutput {
            on,
            site_id: site,
            bill,
        })
    }
}

// --------------------------------------------------------- create version

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VersionLine {
    /// The component.
    pub item_id: Uuid,
    /// Needed for one run of the bill, in `uom`.
    pub qty: Decimal,
    /// A unit of the component (item_uom); its stock unit when omitted.
    pub uom: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateVersionInput {
    /// The bill this version supersedes. Its lines (unless `lines` are
    /// given), activities, routings and other settings are copied. When
    /// omitted, a new chain starts and `item_id` and `lines` are needed.
    supersedes_id: Option<Uuid>,
    /// The product; the superseded bill's when omitted.
    item_id: Option<Uuid>,
    /// The new bill's code, unique among bills.
    code: String,
    /// Its name; the superseded bill's when omitted.
    name: Option<String>,
    /// The first day it is in force; in force from always when omitted.
    valid_from: Option<NaiveDate>,
    /// The last day it is in force; with no end when omitted.
    valid_to: Option<NaiveDate>,
    /// The site it is for; the superseded bill's when omitted, every
    /// site for a new chain.
    site_id: Option<Uuid>,
    /// How many units of the product one run makes: in the product's
    /// stock unit when lines are given (the superseded bill's output, in
    /// stock units, when omitted), else in the superseded bill's output
    /// unit (its output when omitted); 1 for a new chain when omitted.
    output_qty: Option<Decimal>,
    /// The recipe specification it was made to.
    spec_id: Option<Uuid>,
    /// The components, replacing the superseded bill's.
    lines: Option<Vec<VersionLine>>,
    /// End the superseded bill (for the same site) the day before this one
    /// starts. True when omitted.
    end_superseded: Option<bool>,
}

pub(crate) struct CreateVersion;

/// The columns of `table` that are written, other than those left out.
async fn columns(conn: &mut PgConnection, table: &str, skip: &[&str]) -> Result<Vec<String>> {
    let skip: Vec<String> = skip.iter().map(|s| (*s).to_owned()).collect();
    Ok(sqlx::query_scalar(
        "SELECT column_name::text FROM information_schema.columns
         WHERE table_schema = current_schema() AND table_name = $1
           AND is_generated = 'NEVER' AND NOT (column_name::text = ANY($2))
         ORDER BY ordinal_position",
    )
    .bind(table)
    .bind(&skip)
    .fetch_all(&mut *conn)
    .await?)
}

fn quoted(columns: &[String]) -> String {
    columns
        .iter()
        .map(|c| format!("\"{}\"", c.replace('"', "")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Copy the rows of `table` under one parent to another, every column but
/// the id, the parent and the creation time as they are. A table that does
/// not exist (a module's migration not run) copies nothing.
async fn copy_children(
    conn: &mut PgConnection,
    table: &str,
    parent: &str,
    from: Uuid,
    to: Uuid,
) -> Result<()> {
    let cols = columns(conn, table, &["id", parent, "created_at"]).await?;
    if cols.is_empty() {
        return Ok(());
    }
    let list = quoted(&cols);
    sqlx::query(&format!(
        "INSERT INTO {table} (id, {parent}, {list})
         SELECT gen_random_uuid(), $2, {list} FROM {table} WHERE {parent} = $1
         ORDER BY created_at, id"
    ))
    .bind(from)
    .bind(to)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[async_trait]
impl Command for CreateVersion {
    type Input = CreateVersionInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "bom.create_version",
            "Write a new version of a bill of materials, in force from valid_from (and to \
             valid_to) at a site or every site. It supersedes the bill named, making the same \
             product: its lines (unless lines are given), activities, routings and settings are \
             copied, and the superseded bill, if it is for the same site, ends the day before \
             the new one starts. Without supersedes_id a new chain of versions starts. Orders \
             released from then on take the version in force on their date; released orders \
             keep what they took.",
        )
        .resource("bom")
        .target(false)
        .label("New version")
        .permission("bom:create")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateVersionInput) -> Result<Value> {
        ctx.actor.require_global("bom:create")?;
        let code = input.code.trim().to_owned();
        if code.is_empty() {
            return Err(Error::field("code", "give the new bill a code"));
        }
        if let (Some(from), Some(to)) = (input.valid_from, input.valid_to)
            && to < from
        {
            return Err(Error::field("valid_to", "ends before it starts"));
        }
        if let Some(qty) = input.output_qty {
            check_qty(qty, "the output quantity").map_err(|e| e.with_field("output_qty"))?;
        }
        if let Some(lines) = &input.lines {
            if lines.is_empty() {
                return Err(Error::field("lines", "a bill needs at least one component"));
            }
            for (index, line) in lines.iter().enumerate() {
                check_qty(line.qty, "the quantity")
                    .map_err(|e| Error::line("lines", index + 1, Some("qty"), e.to_string()))?;
            }
        }
        let taken: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM bom WHERE code = $1)")
            .bind(&code)
            .fetch_one(&mut *ctx.conn)
            .await?;
        if taken {
            return Err(Error::field(
                "code",
                "another bill of materials has this code",
            ));
        }
        let id = new_id();
        match input.supersedes_id {
            Some(old) => {
                let found: Option<(Uuid, Option<NaiveDate>, Option<NaiveDate>, Option<Uuid>)> =
                    sqlx::query_as(
                        "SELECT item_id, valid_from, valid_to, site_id FROM bom
                         WHERE id = $1 FOR UPDATE",
                    )
                    .bind(old)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
                let Some((item, old_from, old_to, old_site)) = found else {
                    return Err(Error::field("supersedes_id", "no such bill of materials"));
                };
                if input.item_id.is_some_and(|i| i != item) {
                    return Err(Error::field(
                        "item_id",
                        "a new version makes the same product as the bill it supersedes",
                    ));
                }
                let site = input.site_id.or(old_site);
                // Every setting of the bill is copied, whatever modules
                // added, except what makes this one a new version.
                let fixed = [
                    "id",
                    "item_id",
                    "code",
                    "name",
                    "created_at",
                    "valid_from",
                    "valid_to",
                    "site_id",
                    "supersedes_id",
                    "chain_id",
                    "version",
                    "spec_id",
                    "output_qty",
                    "output_uom",
                    "output_factor",
                    "active",
                ];
                let rest = columns(&mut *ctx.conn, "bom", &fixed).await?;
                let extra = if rest.is_empty() {
                    String::new()
                } else {
                    format!(", {}", quoted(&rest))
                };
                // New lines are written for an output in the product's stock
                // unit, so the output unit is dropped and the superseded
                // output, when kept, converted into stock units; with the
                // lines copied, the output keeps its unit (and the factor
                // is worked out again from it).
                sqlx::query(&format!(
                    "INSERT INTO bom (id, item_id, code, name, valid_from, valid_to, site_id,
                         supersedes_id, spec_id, output_qty, output_uom, active{extra})
                     SELECT $2, item_id, $3, COALESCE($4, name), $5, $6, $7, id,
                            COALESCE($8, spec_id),
                            COALESCE($9, CASE WHEN $10 THEN output_qty * output_factor
                                              ELSE output_qty END),
                            CASE WHEN $10 THEN NULL ELSE output_uom END,
                            true{extra}
                     FROM bom WHERE id = $1"
                ))
                .bind(old)
                .bind(id)
                .bind(&code)
                .bind(
                    input
                        .name
                        .as_deref()
                        .map(str::trim)
                        .filter(|n| !n.is_empty()),
                )
                .bind(input.valid_from)
                .bind(input.valid_to)
                .bind(site)
                .bind(input.spec_id)
                .bind(input.output_qty)
                .bind(input.lines.is_some())
                .execute(&mut *ctx.conn)
                .await?;
                if input.lines.is_none() {
                    copy_children(&mut *ctx.conn, "bom_line", "bom_id", old, id).await?;
                }
                for table in ["bom_activity", "bom_operation", "bom_output"] {
                    copy_children(&mut *ctx.conn, table, "bom_id", old, id).await?;
                }
                let routings: Vec<Uuid> =
                    sqlx::query_scalar("SELECT id FROM routing WHERE bom_id = $1 ORDER BY version")
                        .bind(old)
                        .fetch_all(&mut *ctx.conn)
                        .await?;
                let cols =
                    columns(&mut *ctx.conn, "routing", &["id", "bom_id", "created_at"]).await?;
                let list = quoted(&cols);
                for routing in routings {
                    let copy = new_id();
                    sqlx::query(&format!(
                        "INSERT INTO routing (id, bom_id, {list})
                         SELECT $3, $2, {list} FROM routing WHERE id = $1"
                    ))
                    .bind(routing)
                    .bind(id)
                    .bind(copy)
                    .execute(&mut *ctx.conn)
                    .await?;
                    copy_children(
                        &mut *ctx.conn,
                        "routing_operation",
                        "routing_id",
                        routing,
                        copy,
                    )
                    .await?;
                }
                // The superseded bill ends the day before, at the same site.
                if input.end_superseded.unwrap_or(true)
                    && let Some(from) = input.valid_from
                    && site == old_site
                    && old_to.is_none_or(|to| to >= from)
                {
                    if old_from.is_some_and(|start| start >= from) {
                        return Err(Error::field(
                            "valid_from",
                            "a new version starts after the bill it supersedes started",
                        ));
                    }
                    sqlx::query("UPDATE bom SET valid_to = $2 WHERE id = $1")
                        .bind(old)
                        .bind(from.pred_opt())
                        .execute(&mut *ctx.conn)
                        .await?;
                    ctx.touch("bom", old);
                }
            }
            None => {
                let Some(item) = input.item_id else {
                    return Err(Error::field(
                        "item_id",
                        "name the product, or the bill this version supersedes",
                    ));
                };
                if input.lines.is_none() {
                    return Err(Error::field("lines", "a new bill needs its components"));
                }
                let name = input
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .unwrap_or(&code)
                    .to_owned();
                sqlx::query(
                    "INSERT INTO bom (id, item_id, code, name, valid_from, valid_to, site_id,
                         spec_id, output_qty)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, COALESCE($9, 1))",
                )
                .bind(id)
                .bind(item)
                .bind(&code)
                .bind(&name)
                .bind(input.valid_from)
                .bind(input.valid_to)
                .bind(input.site_id)
                .bind(input.spec_id)
                .bind(input.output_qty)
                .execute(&mut *ctx.conn)
                .await?;
            }
        }
        if let Some(lines) = &input.lines {
            for line in lines {
                sqlx::query(
                    "INSERT INTO bom_line (id, bom_id, item_id, qty, uom)
                     VALUES ($1, $2, $3, $4, $5)",
                )
                .bind(new_id())
                .bind(id)
                .bind(line.item_id)
                .bind(line.qty)
                .bind(line.uom.as_deref().map(str::trim).filter(|u| !u.is_empty()))
                .execute(&mut *ctx.conn)
                .await?;
            }
        }
        ctx.touch("bom", id);
        erpcraft_kernel::entity::get(ctx, "bom", id).await
    }
}
