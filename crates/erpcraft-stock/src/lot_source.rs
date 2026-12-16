//! Mixed-source lots, lot-transforming documents and lots that continue
//! in another company.
//!
//! A lot is linked to what it came from in three ways, and traces follow
//! all of them:
//!
//! - **Lot-transforming documents.** A document type whose handler says
//!   [`DocumentHandler::transforms_lots`] (production, repacking, a
//!   sorting run, disassembly) makes lots from lots: every lot one consumed
//!   went into every lot it made. Any module can declare its own.
//! - **Sources** (`stock_lot_source`, stock migration 18). A lot filled
//!   from many sources over a time window (a bulk tank fed by many
//!   deliveries in a day, a blend of several lots) names each: a record of
//!   this database by its entity or document type and id, another lot of
//!   the company (`stock_lot`, a blend), or the key of something kept
//!   elsewhere. Each may say how much of the lot it gave, or its share,
//!   and over which window.
//! - **Origin in another company** (`stock_lot.origin_lot_id`, stock
//!   migration 20). Goods sold between companies of one database keep
//!   their lot: the receiving company's lot names the shipping company's.
//!
//! `stock.trace_source` starts from a source (and a window) or from a lot
//! and follows these links both ways and across companies. It shows only
//! what the caller may read: a lot of a company whose stock they may not
//! read is not followed and is counted as hidden, as is a source record
//! they may not read.
//!
//! [`DocumentHandler::transforms_lots`]: erpcraft_kernel::document::DocumentHandler::transforms_lots

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, PgConnection, Result, async_trait,
    new_id, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::lots::Direction;

/// The source type of a lot that went into another lot of the company.
pub const LOT_SOURCE: &str = "stock_lot";

/// The document types whose documents make lots from lots, as their
/// modules declare them.
pub(crate) fn transforming_doc_types(ctx: &Ctx<'_>) -> Vec<String> {
    ctx.kernel
        .registry()
        .doc_types()
        .filter(|entry| entry.handler.transforms_lots())
        .map(|entry| entry.meta.name.clone())
        .collect()
}

/// How one lot was reached from another.
#[derive(Debug, Clone, Copy, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Link {
    /// The lot traced from.
    Start,
    /// A lot-transforming document consumed one and made the other.
    Document,
    /// One is recorded as a source of the other (a blend).
    Source,
    /// The same goods in another company (an intercompany receipt).
    Origin,
}

/// One step of a trace: `(from, to, link)`, from a lot of `frontier` to
/// the lots linked to it in `direction`. Lots of other companies are
/// reached only through [`Link::Origin`].
pub(crate) async fn step(
    conn: &mut PgConnection,
    frontier: &[Uuid],
    direction: Direction,
    doc_types: &[String],
) -> Result<Vec<(Uuid, Uuid, Link)>> {
    let (from_sign, to_sign) = match direction {
        Direction::Forward => (-1, 1),
        Direction::Backward => (1, -1),
    };
    // Documents that consumed a lot of the frontier and made others
    // (forward), or made a lot of the frontier from others (backward).
    let made: Vec<(Uuid, Uuid)> = if doc_types.is_empty() {
        vec![]
    } else {
        sqlx::query_as(
            "SELECT DISTINCT ON (t.lot_id) f.lot_id, t.lot_id
             FROM stock_entry_lot f
             JOIN stock_entry fe ON fe.id = f.entry_id
             JOIN posting fp ON fp.id = fe.posting_id
             JOIN posting tp ON tp.document_id = fp.document_id
             JOIN stock_entry te ON te.posting_id = tp.id
             JOIN stock_entry_lot t ON t.entry_id = te.id
             JOIN document d ON d.id = fp.document_id
             WHERE f.lot_id = ANY ($1)
               AND sign(f.qty) = $2 AND sign(t.qty) = $3
               AND fe.reverses_id IS NULL AND te.reverses_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM stock_entry r WHERE r.reverses_id = fe.id)
               AND NOT EXISTS (SELECT 1 FROM stock_entry r WHERE r.reverses_id = te.id)
               AND t.lot_id <> f.lot_id
               AND d.doc_type = ANY ($4)
             ORDER BY t.lot_id, f.lot_id",
        )
        .bind(frontier)
        .bind(from_sign)
        .bind(to_sign)
        .bind(doc_types)
        .fetch_all(&mut *conn)
        .await?
    };
    let blended: Vec<(Uuid, Uuid)> = sqlx::query_as(match direction {
        Direction::Forward => {
            "SELECT source_id, lot_id FROM stock_lot_source
             WHERE source_type = 'stock_lot' AND source_id = ANY ($1)"
        }
        Direction::Backward => {
            "SELECT lot_id, source_id FROM stock_lot_source
             WHERE source_type = 'stock_lot' AND lot_id = ANY ($1)"
        }
    })
    .bind(frontier)
    .fetch_all(&mut *conn)
    .await?;
    let continued: Vec<(Uuid, Uuid)> = sqlx::query_as(match direction {
        Direction::Forward => {
            "SELECT origin_lot_id, id FROM stock_lot WHERE origin_lot_id = ANY ($1)"
        }
        Direction::Backward => {
            "SELECT id, origin_lot_id FROM stock_lot
             WHERE id = ANY ($1) AND origin_lot_id IS NOT NULL"
        }
    })
    .bind(frontier)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = vec![];
    for (links, link) in [
        (made, Link::Document),
        (blended, Link::Source),
        (continued, Link::Origin),
    ] {
        out.extend(links.into_iter().map(|(from, to)| (from, to, link)));
    }
    Ok(out)
}

/// The company of each of `lots`.
pub(crate) async fn companies_of(
    conn: &mut PgConnection,
    lots: &[Uuid],
) -> Result<HashMap<Uuid, Uuid>> {
    let rows: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id, company_id FROM stock_lot WHERE id = ANY ($1)")
            .bind(lots)
            .fetch_all(&mut *conn)
            .await?;
    Ok(rows.into_iter().collect())
}

/// Link `lot_id`, received by its company from another company of the
/// database, to `origin_lot_id`, the shipping company's lot of the same
/// goods. Once: a lot already linked keeps its origin (true when it is now
/// linked to this one). The caller decides who may; the ledger checks that
/// the origin is a lot of the same item in another company.
pub async fn set_origin(
    conn: &mut PgConnection,
    lot_id: Uuid,
    origin_lot_id: Uuid,
) -> Result<bool> {
    let linked: Option<Uuid> = sqlx::query_scalar(
        "UPDATE stock_lot SET origin_lot_id = $2,
             origin_company_id = (SELECT company_id FROM stock_lot WHERE id = $2)
         WHERE id = $1 AND origin_lot_id IS NULL
         RETURNING origin_lot_id",
    )
    .bind(lot_id)
    .bind(origin_lot_id)
    .fetch_optional(&mut *conn)
    .await?;
    if linked.is_some() {
        return Ok(true);
    }
    let current: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT origin_lot_id FROM stock_lot WHERE id = $1")
            .bind(lot_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(current.flatten() == Some(origin_lot_id))
}

// ------------------------------------------------------------- sources

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceInput {
    /// What kind of source. With `source_id`: an entity or document type
    /// of this database (`vendor`, `purchase_receipt`, ...), or
    /// `stock_lot` for another lot of the company that went into this one.
    /// With `source_key`: any lowercase name for something kept elsewhere
    /// (`supplier_batch`, `machine`, ...).
    source_type: String,
    /// The record's id, for a source of this database.
    source_id: Option<Uuid>,
    /// The key of a source kept elsewhere.
    source_key: Option<String>,
    /// For a source lot of the company (`stock_lot`): its item, with
    /// `lot`, instead of `source_id`.
    item_id: Option<Uuid>,
    /// For a source lot of the company: its code, with `item_id`.
    lot: Option<String>,
    /// How much of the lot came from this source, in the item's stock unit.
    qty: Option<Decimal>,
    /// What share of the lot came from this source, above 0 and at most 1.
    share: Option<Decimal>,
    /// When the source began to fill the lot.
    valid_from: Option<DateTime<Utc>>,
    /// When it stopped.
    valid_to: Option<DateTime<Utc>>,
    /// A note.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordInput {
    /// The company of the lot.
    company_id: Uuid,
    /// The item of the lot.
    item_id: Uuid,
    /// The lot or serial number that came from the sources.
    lot: String,
    /// The sources to record. One recorded already (same type, record or
    /// key, and start) is left as it is.
    sources: Vec<SourceInput>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow, Clone)]
pub(crate) struct LotSource {
    id: Uuid,
    /// The lot the source fed.
    lot_id: Uuid,
    source_type: String,
    source_id: Option<Uuid>,
    source_key: Option<String>,
    qty: Option<Decimal>,
    share: Option<Decimal>,
    valid_from: Option<DateTime<Utc>>,
    valid_to: Option<DateTime<Utc>>,
    note: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct SourcesOutput {
    /// The lot.
    lot_id: Uuid,
    /// Its sources the caller may see, oldest window first.
    sources: Vec<LotSource>,
    /// Sources that are records the caller may not read.
    hidden_sources: i64,
}

/// The lot `code` of `item_id` in `company_id`; not found otherwise.
async fn lot_id(
    conn: &mut PgConnection,
    company_id: Uuid,
    item_id: Uuid,
    code: &str,
) -> Result<Uuid> {
    let found: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM stock_lot WHERE company_id = $1 AND item_id = $2 AND code = $3",
    )
    .bind(company_id)
    .bind(item_id)
    .bind(code)
    .fetch_optional(&mut *conn)
    .await?;
    found.ok_or_else(|| Error::not_found(format!("the item has no lot {code} in this company")))
}

/// What a source of this kind is: a lot, a document, an entity, or
/// something kept elsewhere.
enum Kind {
    Lot,
    Document,
    Entity,
    Outside,
}

fn kind_of(ctx: &Ctx<'_>, source_type: &str) -> Kind {
    let registry = ctx.kernel.registry();
    if source_type == LOT_SOURCE {
        Kind::Lot
    } else if registry.doc_type(source_type).is_ok() {
        Kind::Document
    } else if registry.entity(source_type).is_ok() {
        Kind::Entity
    } else {
        Kind::Outside
    }
}

/// Of `sources`, those the caller may read, and how many they may not. A
/// source lot is read with its company's stock; a document with its type's
/// read permission in its company; an entity by its read rules; a key of
/// something kept elsewhere by anyone who may read the lot.
async fn readable(ctx: &mut Ctx<'_>, sources: Vec<LotSource>) -> Result<(Vec<LotSource>, i64)> {
    let mut by_entity: BTreeMap<String, Vec<Uuid>> = BTreeMap::new();
    let mut documents = vec![];
    let mut lots = vec![];
    for s in &sources {
        let Some(id) = s.source_id else { continue };
        match kind_of(ctx, &s.source_type) {
            Kind::Lot => lots.push(id),
            Kind::Document => documents.push(id),
            Kind::Entity => by_entity.entry(s.source_type.clone()).or_default().push(id),
            Kind::Outside => {}
        }
    }
    let mut seen: BTreeSet<(String, Uuid)> = BTreeSet::new();
    for (entity, ids) in by_entity {
        for id in erpcraft_kernel::entity::readable_ids(ctx, &entity, &ids).await? {
            seen.insert((entity.clone(), id));
        }
    }
    let docs: Vec<(Uuid, String, Uuid)> =
        sqlx::query_as("SELECT id, doc_type, company_id FROM document WHERE id = ANY ($1)")
            .bind(&documents)
            .fetch_all(&mut *ctx.conn)
            .await?;
    for (id, doc_type, company) in docs {
        if ctx.actor.can(&format!("{doc_type}:read"), company) {
            seen.insert((doc_type, id));
        }
    }
    for (id, company) in companies_of(&mut *ctx.conn, &lots).await? {
        if ctx.actor.can("stock_entry:read", company) {
            seen.insert((LOT_SOURCE.to_owned(), id));
        }
    }
    let mut hidden = 0;
    let mut shown = vec![];
    for s in sources {
        match s.source_id {
            Some(id) if !seen.contains(&(s.source_type.clone(), id)) => hidden += 1,
            _ => shown.push(s),
        }
    }
    Ok((shown, hidden))
}

const SOURCE_COLUMNS: &str =
    "id, lot_id, source_type, source_id, source_key, qty, share, valid_from, valid_to, note";

async fn sources_of(conn: &mut PgConnection, lots: &[Uuid]) -> Result<Vec<LotSource>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {SOURCE_COLUMNS} FROM stock_lot_source
         WHERE lot_id = ANY ($1) AND source_type <> 'stock_lot'
         ORDER BY valid_from NULLS FIRST, created_at, id"
    ))
    .bind(lots)
    .fetch_all(&mut *conn)
    .await?)
}

async fn all_sources_of(conn: &mut PgConnection, lot: Uuid) -> Result<Vec<LotSource>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {SOURCE_COLUMNS} FROM stock_lot_source WHERE lot_id = $1
         ORDER BY valid_from NULLS FIRST, created_at, id"
    ))
    .bind(lot)
    .fetch_all(&mut *conn)
    .await?)
}

pub(crate) struct RecordSources;

#[async_trait]
impl Command for RecordSources {
    type Input = RecordInput;
    type Output = SourcesOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock.lot_source_record",
            "Record where a lot came from, beyond the stock it was made of: a lot filled from \
             many sources over a time window (a bulk tank fed by many deliveries, a bin filled \
             from many batches, a blend of lots). Each source is a record of this database \
             (its entity or document type and id, which the caller must be able to read), \
             another lot of the company that went into this one (`stock_lot`), or the key of \
             something kept elsewhere; each may say how much of the lot it gave, its share, \
             and its window. A source recorded already is left as it is. stock.trace_source \
             and stock.trace follow these links.",
        )
        .permission("stock_lot:update")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<SourcesOutput> {
        ctx.require("stock_lot:update", input.company_id)?;
        let lot = lot_id(&mut *ctx.conn, input.company_id, input.item_id, &input.lot).await?;
        if input.sources.is_empty() {
            return Err(Error::validation("name at least one source").with_field("sources"));
        }
        for (n, source) in input.sources.iter().enumerate() {
            let line = n + 1;
            let bad = |field: &str, message: &str| {
                Error::line("sources", line, Some(field), message.to_owned())
            };
            let is_name = !source.source_type.is_empty()
                && source.source_type.len() <= 63
                && source
                    .source_type
                    .starts_with(|c: char| c.is_ascii_lowercase())
                && source
                    .source_type
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
            if !is_name {
                return Err(bad(
                    "source_type",
                    "a source type is a lowercase name of letters, digits and underscores",
                ));
            }
            let kind = kind_of(ctx, &source.source_type);
            let mut source_id = source.source_id;
            if let (Kind::Lot, None, Some(item), Some(code)) =
                (&kind, source_id, source.item_id, source.lot.as_deref())
            {
                source_id = Some(
                    lot_id(&mut *ctx.conn, input.company_id, item, code)
                        .await
                        .map_err(|_| bad("lot", &format!("the item has no lot {code}")))?,
                );
            } else if source.item_id.is_some() || source.lot.is_some() {
                return Err(bad(
                    "lot",
                    "item_id and lot name a source lot (source type stock_lot) without its id",
                ));
            }
            let key = source.source_key.as_deref().map(str::trim);
            match (&kind, source_id, key) {
                (_, Some(_), Some(_)) | (_, None, None) => {
                    return Err(bad(
                        "source_id",
                        "a source is either a record (source_id) or a key kept elsewhere \
                         (source_key)",
                    ));
                }
                (Kind::Outside, Some(_), None) => {
                    return Err(bad(
                        "source_type",
                        "a source with a record id is of an entity or document type of this \
                         database",
                    ));
                }
                (Kind::Lot, None, Some(_)) => {
                    return Err(bad("source_id", "a source lot is named by its id or code"));
                }
                (_, None, Some("")) => {
                    return Err(bad("source_key", "the key is empty"));
                }
                _ => {}
            }
            if source.qty.is_some_and(|q| q <= Decimal::ZERO) {
                return Err(bad("qty", "the quantity is above zero"));
            }
            if source
                .share
                .is_some_and(|s| s <= Decimal::ZERO || s > Decimal::ONE)
            {
                return Err(bad("share", "a share is above 0 and at most 1"));
            }
            if let (Some(from), Some(to)) = (source.valid_from, source.valid_to)
                && to < from
            {
                return Err(bad("valid_to", "the window ends before it starts"));
            }
            // Only a record the caller may read can be named: the link
            // would otherwise tell them it exists.
            if let Some(id) = source_id {
                let probe = LotSource {
                    id: Uuid::nil(),
                    lot_id: lot,
                    source_type: source.source_type.clone(),
                    source_id: Some(id),
                    source_key: None,
                    qty: None,
                    share: None,
                    valid_from: None,
                    valid_to: None,
                    note: None,
                };
                let (_, hidden) = readable(ctx, vec![probe]).await?;
                let exists = match kind {
                    Kind::Lot => true,
                    Kind::Document => sqlx::query_scalar::<_, bool>(
                        "SELECT EXISTS (SELECT 1 FROM document WHERE id = $1 AND doc_type = $2)",
                    )
                    .bind(id)
                    .bind(&source.source_type)
                    .fetch_one(&mut *ctx.conn)
                    .await?,
                    _ => true,
                };
                if hidden > 0 || !exists {
                    return Err(bad(
                        "source_id",
                        &format!("there is no {} with this id", source.source_type),
                    ));
                }
                if matches!(kind, Kind::Lot) && id == lot {
                    return Err(bad("source_id", "a lot is not its own source"));
                }
            }
            sqlx::query(
                "INSERT INTO stock_lot_source (id, company_id, lot_id, source_type, source_id,
                     source_key, qty, share, valid_from, valid_to, note)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                 ON CONFLICT DO NOTHING",
            )
            .bind(new_id())
            .bind(input.company_id)
            .bind(lot)
            .bind(&source.source_type)
            .bind(source_id)
            .bind(key)
            .bind(source.qty)
            .bind(source.share)
            .bind(source.valid_from)
            .bind(source.valid_to)
            .bind(source.note.as_deref())
            .execute(&mut *ctx.conn)
            .await
            .map_err(|e| match Error::from(e) {
                Error::Validation(v) => Error::line("sources", line, None, v.to_string()),
                other => other,
            })?;
        }
        let all = all_sources_of(&mut *ctx.conn, lot).await?;
        let (sources, hidden_sources) = readable(ctx, all).await?;
        Ok(SourcesOutput {
            lot_id: lot,
            sources,
            hidden_sources,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoveInput {
    /// The company of the lot.
    company_id: Uuid,
    /// The recorded source to remove (its id from stock.lot_sources).
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct RemoveOutput {
    /// The source removed.
    id: Uuid,
}

pub(crate) struct RemoveSource;

#[async_trait]
impl Command for RemoveSource {
    type Input = RemoveInput;
    type Output = RemoveOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "stock.lot_source_remove",
            "Remove a source recorded for a lot by mistake. The audit trail keeps that it was \
             recorded.",
        )
        .permission("stock_lot:update")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RemoveInput) -> Result<RemoveOutput> {
        ctx.require("stock_lot:update", input.company_id)?;
        let removed: Option<Uuid> = sqlx::query_scalar(
            "DELETE FROM stock_lot_source WHERE id = $1 AND company_id = $2 RETURNING id",
        )
        .bind(input.id)
        .bind(input.company_id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let id = removed.ok_or_else(|| Error::not_found("there is no such source of a lot"))?;
        Ok(RemoveOutput { id })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourcesInput {
    /// The company of the lot.
    company_id: Uuid,
    /// The item of the lot.
    item_id: Uuid,
    /// The lot or serial number.
    lot: String,
}

pub(crate) struct Sources;

#[async_trait]
impl Command for Sources {
    type Input = SourcesInput;
    type Output = SourcesOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "stock.lot_sources",
            "The sources recorded for a lot (stock.lot_source_record), oldest window first. \
             Sources that are records the caller may not read are counted, not shown.",
        )
        .permission("stock_entry:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SourcesInput) -> Result<SourcesOutput> {
        ctx.require("stock_entry:read", input.company_id)?;
        let lot = lot_id(&mut *ctx.conn, input.company_id, input.item_id, &input.lot).await?;
        let all = all_sources_of(&mut *ctx.conn, lot).await?;
        let (sources, hidden_sources) = readable(ctx, all).await?;
        Ok(SourcesOutput {
            lot_id: lot,
            sources,
            hidden_sources,
        })
    }
}

// ---------------------------------------------------------------- trace

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TraceSourceInput {
    /// Start from a source: its type (as recorded with
    /// stock.lot_source_record). Leave out to start from a lot.
    source_type: Option<String>,
    /// The source's record id.
    source_id: Option<Uuid>,
    /// Or the source's key kept elsewhere.
    source_key: Option<String>,
    /// Only what the source fed from this moment on.
    window_from: Option<DateTime<Utc>>,
    /// Only what the source fed until this moment.
    window_to: Option<DateTime<Utc>>,
    /// Starting from a lot: its company. Starting from a source: only lots
    /// of this company at the start (the trace still follows the goods
    /// into other companies).
    company_id: Option<Uuid>,
    /// Starting from a lot: its item.
    item_id: Option<Uuid>,
    /// Starting from a lot: its code.
    lot: Option<String>,
    /// `forward` (the default): where the goods went. `backward`, from a
    /// lot only: where they came from, down to every source.
    #[serde(default)]
    direction: Direction,
}

#[derive(Serialize, JsonSchema, Clone)]
pub(crate) struct ReachedLot {
    company_id: Uuid,
    lot_id: Uuid,
    item_id: Uuid,
    item_code: String,
    lot: String,
    expiry_date: Option<NaiveDate>,
    /// Steps from where the trace started: 0 for the lots it started from.
    depth: i32,
    /// The lot this one was reached from.
    via_lot_id: Option<Uuid>,
    /// How: start, document (a lot-transforming document), source (a
    /// blend) or origin (the same goods in another company).
    link: Link,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow, Clone)]
pub(crate) struct ReachedMovement {
    company_id: Uuid,
    lot_id: Uuid,
    lot: String,
    item_code: String,
    /// What kind of document moved it.
    doc_type: String,
    document_id: Uuid,
    /// The document's number, for a caller who may read the document.
    number: Option<String>,
    posting_date: NaiveDate,
    warehouse_code: String,
    /// In (positive) or out (negative) of the warehouse.
    qty: Decimal,
    party_type: Option<String>,
    party_id: Option<Uuid>,
    party_name: Option<String>,
}

#[derive(Serialize, JsonSchema, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ReachedParty {
    party_type: String,
    party_id: Uuid,
    name: Option<String>,
}

#[derive(Serialize, JsonSchema, Default)]
pub(crate) struct Hidden {
    /// Lots the trace reached in a company whose stock the caller may not
    /// read; the trace does not go on through them.
    lots: i64,
    /// Sources that are records the caller may not read.
    sources: i64,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct TraceSourceOutput {
    lots: Vec<ReachedLot>,
    /// Forward from a source: the recorded links of the source to the lots
    /// it fed. Backward: every source of every lot reached, other than
    /// lots (which are in `lots`).
    sources: Vec<LotSource>,
    /// Every movement of the lots reached that was not taken back.
    movements: Vec<ReachedMovement>,
    /// Forward: the customers who received any of the lots. Backward: the
    /// vendors who supplied any of them.
    parties: Vec<ReachedParty>,
    /// What the trace reached but the caller may not see.
    hidden: Hidden,
}

pub(crate) struct TraceSource;

#[async_trait]
impl Command for TraceSource {
    type Input = TraceSourceInput;
    type Output = TraceSourceOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "stock.trace_source",
            "Trace goods from a source or a lot, across lot-transforming documents (production \
             and any type a module declares), blends (lots recorded as sources of other lots) \
             and companies (a lot received from another company of the database continues its \
             lot there). Forward from a source (a record or an outside key, optionally within \
             a time window) or a lot: every lot the goods reached, every movement of them and \
             every customer who received any. Backward from a lot: every lot it came from, \
             every source recorded for any of them and every vendor who supplied any. Only \
             what the caller may read is shown: lots the trace reaches, from lots they may \
             read, in a company whose stock they may not read are counted under `hidden` and \
             not followed, as are sources that are records they may not read. Lots a source \
             fed directly in such a company are left out and not counted.",
        )
        .report("Source traceability")
        .permission("stock_entry:read")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TraceSourceInput) -> Result<TraceSourceOutput> {
        let mut hidden = Hidden::default();
        let mut start_sources = vec![];
        let mut start: Vec<Uuid> = vec![];
        let mut readable_company: HashMap<Uuid, bool> = HashMap::new();
        let mut may_read = |ctx: &Ctx<'_>, company: Uuid| {
            *readable_company
                .entry(company)
                .or_insert_with(|| ctx.actor.can("stock_entry:read", company))
        };
        match (&input.source_type, &input.lot) {
            (Some(_), Some(_)) | (None, None) => {
                return Err(Error::validation(
                    "start from a source (source_type with source_id or source_key) or from a \
                     lot (company_id, item_id and lot)",
                ));
            }
            (None, Some(code)) => {
                let company = input.company_id.ok_or_else(|| {
                    Error::validation("the lot's company is needed").with_field("company_id")
                })?;
                let item = input.item_id.ok_or_else(|| {
                    Error::validation("the lot's item is needed").with_field("item_id")
                })?;
                ctx.require("stock_entry:read", company)?;
                start.push(lot_id(&mut *ctx.conn, company, item, code).await?);
            }
            (Some(source_type), None) => {
                if input.direction == Direction::Backward {
                    return Err(Error::validation(
                        "a source is traced forward: to trace backward, start from a lot",
                    )
                    .with_field("direction"));
                }
                if input.source_id.is_some() == input.source_key.is_some() {
                    return Err(Error::validation(
                        "a source is named by its record id (source_id) or its key \
                         (source_key)",
                    )
                    .with_field("source_id"));
                }
                if let Some(company) = input.company_id {
                    ctx.require("stock_entry:read", company)?;
                }
                let rows: Vec<(LotSource, Uuid)> = sqlx::query_as::<_, LotSourceRow>(&format!(
                    "SELECT {SOURCE_COLUMNS}, company_id FROM stock_lot_source
                     WHERE source_type = $1
                       AND source_id IS NOT DISTINCT FROM $2 AND source_key IS NOT DISTINCT FROM $3
                       AND ($4::timestamptz IS NULL OR valid_to IS NULL OR valid_to >= $4)
                       AND ($5::timestamptz IS NULL OR valid_from IS NULL OR valid_from <= $5)
                       AND ($6::uuid IS NULL OR company_id = $6)
                     ORDER BY valid_from NULLS FIRST, created_at, id"
                ))
                .bind(source_type)
                .bind(input.source_id)
                .bind(input.source_key.as_deref().map(str::trim))
                .bind(input.window_from)
                .bind(input.window_to)
                .bind(input.company_id)
                .fetch_all(&mut *ctx.conn)
                .await?
                .into_iter()
                .map(|r| (r.source, r.company_id))
                .collect();
                // Lots the source fed in companies whose stock the caller
                // may not read are neither shown nor counted: a count would
                // tell them what a source fed in a company they have no
                // part in. The trace counts only what it reaches from lots
                // they may read.
                for (source, company) in rows {
                    if may_read(ctx, company) {
                        if !start.contains(&source.lot_id) {
                            start.push(source.lot_id);
                        }
                        start_sources.push(source);
                    }
                }
            }
        }

        // Breadth first over every link, as far as the caller may read.
        let doc_types = transforming_doc_types(ctx);
        let mut reached: BTreeMap<Uuid, (i32, Option<Uuid>, Link)> = BTreeMap::new();
        for lot in &start {
            reached.insert(*lot, (0, None, Link::Start));
        }
        let mut hidden_lots: BTreeSet<Uuid> = BTreeSet::new();
        let mut frontier = start.clone();
        let mut depth = 0;
        while !frontier.is_empty() && depth < 50 {
            depth += 1;
            let next = step(&mut *ctx.conn, &frontier, input.direction, &doc_types).await?;
            let to: Vec<Uuid> = next.iter().map(|(_, to, _)| *to).collect();
            let companies = companies_of(&mut *ctx.conn, &to).await?;
            frontier = vec![];
            for (from, to, link) in next {
                if reached.contains_key(&to) || hidden_lots.contains(&to) {
                    continue;
                }
                let Some(company) = companies.get(&to) else {
                    continue;
                };
                if !may_read(ctx, *company) {
                    hidden_lots.insert(to);
                    continue;
                }
                reached.insert(to, (depth, Some(from), link));
                frontier.push(to);
            }
        }
        hidden.lots += hidden_lots.len() as i64;

        let ids: Vec<Uuid> = reached.keys().copied().collect();
        let described: Vec<(Uuid, Uuid, Uuid, String, String, Option<NaiveDate>)> = sqlx::query_as(
            "SELECT l.id, l.company_id, l.item_id, i.code, l.code, l.expiry_date
                 FROM stock_lot l JOIN item i ON i.id = l.item_id WHERE l.id = ANY ($1)",
        )
        .bind(&ids)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut lots: Vec<ReachedLot> = described
            .into_iter()
            .map(
                |(lot_id, company_id, item_id, item_code, lot, expiry_date)| {
                    let (depth, via_lot_id, link) = reached[&lot_id];
                    ReachedLot {
                        company_id,
                        lot_id,
                        item_id,
                        item_code,
                        lot,
                        expiry_date,
                        depth,
                        via_lot_id,
                        link,
                    }
                },
            )
            .collect();
        lots.sort_by(|a, b| (a.depth, &a.item_code, &a.lot).cmp(&(b.depth, &b.item_code, &b.lot)));

        let sources = match input.direction {
            Direction::Forward => start_sources,
            Direction::Backward => sources_of(&mut *ctx.conn, &ids).await?,
        };
        let (sources, hidden_sources) = readable(ctx, sources).await?;
        hidden.sources = hidden_sources;

        let mut movements: Vec<ReachedMovement> = sqlx::query_as(
            "SELECT e.company_id, el.lot_id, l.code AS lot, i.code AS item_code, d.doc_type,
                    d.id AS document_id, d.number, e.posting_date, w.code AS warehouse_code,
                    el.qty,
                    CASE WHEN d.summary ? 'customer_id' THEN 'customer'
                         WHEN d.summary ? 'vendor_id' THEN 'vendor' END AS party_type,
                    COALESCE(d.summary ->> 'customer_id', d.summary ->> 'vendor_id')::uuid
                        AS party_id,
                    COALESCE(c.name, v.name) AS party_name
             FROM stock_entry_lot el
             JOIN stock_entry e ON e.id = el.entry_id
             JOIN stock_lot l ON l.id = el.lot_id
             JOIN item i ON i.id = l.item_id
             JOIN warehouse w ON w.id = e.warehouse_id
             JOIN posting p ON p.id = e.posting_id
             JOIN document d ON d.id = p.document_id
             LEFT JOIN customer c ON c.id = (d.summary ->> 'customer_id')::uuid
             LEFT JOIN vendor v ON v.id = (d.summary ->> 'vendor_id')::uuid
             WHERE el.lot_id = ANY ($1) AND e.reverses_id IS NULL
               AND NOT EXISTS (SELECT 1 FROM stock_entry r WHERE r.reverses_id = e.id)
             ORDER BY e.seq, el.lot_id",
        )
        .bind(&ids)
        .fetch_all(&mut *ctx.conn)
        .await?;
        // Documents and parties only to whoever may read them.
        for kind in ["customer", "vendor"] {
            let party_ids: Vec<Uuid> = movements
                .iter()
                .filter(|m| m.party_type.as_deref() == Some(kind))
                .filter_map(|m| m.party_id)
                .collect();
            let readable = erpcraft_kernel::entity::readable_ids(ctx, kind, &party_ids).await?;
            for m in movements
                .iter_mut()
                .filter(|m| m.party_type.as_deref() == Some(kind))
            {
                if !m.party_id.is_some_and(|id| readable.contains(&id)) {
                    m.party_type = None;
                    m.party_id = None;
                    m.party_name = None;
                }
            }
        }
        for m in movements.iter_mut() {
            if !ctx.actor.can(&format!("{}:read", m.doc_type), m.company_id) {
                m.number = None;
            }
        }
        let mut parties: Vec<ReachedParty> = movements
            .iter()
            .filter(|m| match input.direction {
                Direction::Forward => {
                    m.party_type.as_deref() == Some("customer") && m.qty.is_sign_negative()
                }
                Direction::Backward => {
                    m.party_type.as_deref() == Some("vendor") && m.qty.is_sign_positive()
                }
            })
            .filter_map(|m| {
                Some(ReachedParty {
                    party_type: m.party_type.clone()?,
                    party_id: m.party_id?,
                    name: m.party_name.clone(),
                })
            })
            .collect();
        parties.sort();
        parties.dedup();
        Ok(TraceSourceOutput {
            lots,
            sources,
            movements,
            parties,
            hidden,
        })
    }
}

#[derive(sqlx::FromRow)]
struct LotSourceRow {
    #[sqlx(flatten)]
    source: LotSource,
    company_id: Uuid,
}

/// Lots of other companies linked to `lots` by origin, one step in
/// `direction`: those the caller may read, and how many they may not.
pub(crate) async fn other_companies(
    ctx: &mut Ctx<'_>,
    lots: &[Uuid],
    direction: Direction,
) -> Result<(Vec<(Uuid, Uuid, Uuid)>, i64)> {
    let rows: Vec<(Uuid, Uuid, Uuid)> = sqlx::query_as(match direction {
        Direction::Forward => {
            "SELECT origin_lot_id, id, company_id FROM stock_lot WHERE origin_lot_id = ANY ($1)"
        }
        Direction::Backward => {
            "SELECT id, origin_lot_id, origin_company_id FROM stock_lot
             WHERE id = ANY ($1) AND origin_lot_id IS NOT NULL"
        }
    })
    .bind(lots)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut shown = vec![];
    let mut hidden = 0;
    for (from, to, company) in rows {
        if ctx.actor.can("stock_entry:read", company) {
            shown.push((from, to, company));
        } else {
            hidden += 1;
        }
    }
    Ok((shown, hidden))
}
