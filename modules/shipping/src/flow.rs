//! A shipment's steps: drafting it from documents, weighing, rating,
//! booking with a carrier, the label, shipping, tracking, arrival, receipt
//! and what was found wrong on arrival.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::document::{self, Document, DocumentView};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, Uuid, async_trait, new_id,
    schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::carrier::{self, Answer};
use crate::common::{IdInput, LINK_KIND, account_of, dec, linked};
use crate::shipment::{
    self, BOOKED, CANCELLED, DELIVERED, DRAFT, IN_TRANSIT, RECEIVED, SHIPMENT, packed,
};
use crate::{events, policy};

/// Lock a shipment for `action`, checking `shipment:<action>`.
pub(crate) async fn lock(ctx: &mut Ctx<'_>, id: Uuid, action: &str) -> Result<Document> {
    document::lock(ctx, SHIPMENT, id, action).await
}

fn refuse(doc: &Document, what: &str) -> Error {
    Error::state(format!(
        "a shipment that is {} cannot be {what}",
        doc.status.replace('_', " ")
    ))
}

// ------------------------------------------------------------ draft_from

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DraftFromInput {
    /// The company.
    company_id: Uuid,
    /// `outbound` (to a customer, another site) or `inbound` (from a
    /// vendor).
    direction: String,
    /// The documents the goods are for: orders, deliveries, purchase
    /// orders, transfers. Each line of theirs with an item and a quantity
    /// becomes a line, with what is not yet on another shipment.
    #[serde(default)]
    document_ids: Vec<Uuid>,
    /// The carrier account.
    carrier_account_id: Option<Uuid>,
    /// The carrier's service level.
    service: Option<String>,
    /// For an inbound shipment: the carrier's tracking number, to follow.
    tracking_number: Option<String>,
    /// When it is expected to arrive.
    expected_date: Option<NaiveDate>,
    /// Who it goes to or comes from, by id.
    party_id: Option<Uuid>,
    /// Where it goes, as written on the label.
    ship_to: Option<String>,
    /// The shipment's date; today when omitted.
    doc_date: Option<NaiveDate>,
}

/// The lines of a document's body that carry goods: any row of any
/// collection with a quantity and an item, or with a quantity and a
/// `..._line_id` naming a line (with an item) of a document the body refers
/// to (a delivery's order), whose item, unit and description it takes.
///
/// Each row also gets `_origin_line_id` and `_origin_qty`: the line the
/// goods were first ordered on (the line its `..._line_id` names, or the
/// row itself) and how much that line has. With `lock`, the documents the
/// body refers to are locked for reading, so that what is left of their
/// lines cannot change underneath.
pub(crate) async fn goods_rows(
    ctx: &mut Ctx<'_>,
    body: &Value,
    lock: bool,
) -> Result<Vec<serde_json::Map<String, Value>>> {
    let Value::Object(fields) = body else {
        return Ok(vec![]);
    };
    let refers = |row: &serde_json::Map<String, Value>| {
        row.iter()
            .any(|(k, v)| k.ends_with("_line_id") && v.as_str().is_some())
    };
    let mut rows = vec![];
    let mut wanting = false;
    for value in fields.values() {
        for row in value.as_array().into_iter().flatten() {
            let Value::Object(row) = row else { continue };
            if row.get("qty").and_then(dec).is_none() {
                continue;
            }
            let has_item = row.get("item_id").and_then(Value::as_str).is_some();
            if has_item || refers(row) {
                wanting |= refers(row);
                rows.push(row.clone());
            }
        }
    }
    // The lines of the documents the body refers to, by id, read as the
    // caller.
    let mut referred: BTreeMap<Uuid, serde_json::Map<String, Value>> = BTreeMap::new();
    if wanting {
        for (key, value) in fields {
            let Some(id) = (key.ends_with("_id"))
                .then(|| value.as_str()?.parse::<Uuid>().ok())
                .flatten()
            else {
                continue;
            };
            let doc_type: Option<String> =
                sqlx::query_scalar("SELECT doc_type FROM document WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            let Some(doc_type) = doc_type else { continue };
            if doc_type == SHIPMENT || doc_type == crate::load::LOAD {
                continue;
            }
            if lock && document::lock(ctx, &doc_type, id, "read").await.is_err() {
                continue;
            }
            let Ok(view) = document::get(ctx, &doc_type, id).await else {
                continue;
            };
            let Value::Object(other) = &view.body else {
                continue;
            };
            for value in other.values() {
                for line in value.as_array().into_iter().flatten() {
                    if let Value::Object(line) = line
                        && line.get("item_id").and_then(Value::as_str).is_some()
                        && let Some(line_id) = line
                            .get("id")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse().ok())
                    {
                        referred.insert(line_id, line.clone());
                    }
                }
            }
        }
    }
    Ok(rows
        .into_iter()
        .filter_map(|mut row| {
            let found = row
                .iter()
                .filter(|(k, _)| k.ends_with("_line_id"))
                .find_map(|(_, v)| {
                    let id = v.as_str()?.parse::<Uuid>().ok()?;
                    Some((id, referred.get(&id)?))
                })
                .map(|(id, line)| (id, line.clone()));
            let has_item = row.get("item_id").and_then(Value::as_str).is_some();
            if !has_item && found.is_none() {
                return None;
            }
            let own_qty = row.get("qty").cloned().unwrap_or(Value::Null);
            let (origin, origin_qty) = match &found {
                Some((id, line)) => (
                    json!(id),
                    line.get("qty").cloned().unwrap_or_else(|| own_qty.clone()),
                ),
                None => (row.get("id").cloned().unwrap_or(Value::Null), own_qty),
            };
            if let Some((_, line)) = &found {
                for field in ["item_id", "uom", "description"] {
                    if row.get(field).is_none_or(Value::is_null)
                        && let Some(v) = line.get(field)
                    {
                        row.insert(field.into(), v.clone());
                    }
                }
            }
            row.insert("_origin_line_id".into(), origin);
            row.insert("_origin_qty".into(), origin_qty);
            Some(row)
        })
        .collect())
}

/// A line of a source document as shipments count it.
#[derive(Debug, Clone)]
pub(crate) struct SourceLine {
    pub qty: Decimal,
    /// The line the goods were first ordered on: the line the row's
    /// `..._line_id` names, or the row itself.
    pub origin: Uuid,
    pub origin_qty: Decimal,
}

/// The goods lines of a source document, by id, with the document (and the
/// documents it refers to) locked for reading as the caller: two shipments
/// planned at once for the same goods wait for one another.
pub(crate) async fn source_lines(
    ctx: &mut Ctx<'_>,
    doc_type: &str,
    id: Uuid,
) -> Result<BTreeMap<Uuid, SourceLine>> {
    document::lock(ctx, doc_type, id, "read").await?;
    let view = document::get(ctx, doc_type, id).await?;
    let mut out = BTreeMap::new();
    for row in goods_rows(ctx, &view.body, true).await? {
        let uuid_of = |key: &str| {
            row.get(key)
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<Uuid>().ok())
        };
        let Some(line_id) = uuid_of("id") else {
            continue;
        };
        let qty = row.get("qty").and_then(dec).unwrap_or_default();
        let origin = uuid_of("_origin_line_id").unwrap_or(line_id);
        let origin_qty = row.get("_origin_qty").and_then(dec).unwrap_or(qty);
        out.insert(
            line_id,
            SourceLine {
                qty,
                origin,
                origin_qty,
            },
        );
    }
    Ok(out)
}

/// What shipments that are not cancelled (other than `except`) hold of
/// each source line, and of each line the goods were first ordered on.
pub(crate) async fn on_other_shipments(
    ctx: &mut Ctx<'_>,
    line_ids: &[Uuid],
    origins: &[Uuid],
    except: Option<Uuid>,
) -> Result<(BTreeMap<Uuid, Decimal>, BTreeMap<Uuid, Decimal>)> {
    let by_source: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT l.source_line_id, sum(l.qty) FROM shipping_shipment_line l
         JOIN document d ON d.id = l.document_id
         WHERE l.source_line_id = ANY($1) AND d.status <> 'cancelled'
           AND ($2::uuid IS NULL OR l.document_id <> $2)
         GROUP BY l.source_line_id",
    )
    .bind(line_ids)
    .bind(except)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let by_origin: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT l.origin_line_id, sum(l.qty) FROM shipping_shipment_line l
         JOIN document d ON d.id = l.document_id
         WHERE l.origin_line_id = ANY($1) AND d.status <> 'cancelled'
           AND ($2::uuid IS NULL OR l.document_id <> $2)
         GROUP BY l.origin_line_id",
    )
    .bind(origins)
    .bind(except)
    .fetch_all(&mut *ctx.conn)
    .await?;
    Ok((
        by_source.into_iter().collect(),
        by_origin.into_iter().collect(),
    ))
}

pub struct DraftFrom;

#[async_trait]
impl Command for DraftFrom {
    type Input = DraftFromInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.draft_from",
            "Draft a shipment for documents: outbound for orders or deliveries, inbound for \
             purchase orders. Every line of theirs with an item and a quantity becomes a line, \
             with what is not yet on another shipment, so a second shipment of the same order \
             takes the rest (a partial shipment); lines of several documents can share one \
             shipment and one package. The documents are linked to it. Takes shipment:create \
             and the right to read each document.",
        )
        .label("Draft shipment")
        .permission("shipment:create")
        .creates(SHIPMENT)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DraftFromInput) -> Result<DocumentView> {
        ctx.require("shipment:create", input.company_id)?;
        if !["outbound", "inbound"].contains(&input.direction.as_str()) {
            return Err(Error::field("direction", "is outbound or inbound"));
        }
        let mut lines = vec![];
        let mut sources = vec![];
        // What this shipment takes, by source line and by the line the
        // goods were first ordered on: an order and its delivery named
        // together give their goods once.
        let mut taken: BTreeMap<Uuid, Decimal> = BTreeMap::new();
        let mut document_ids = input.document_ids.clone();
        let mut seen = std::collections::BTreeSet::new();
        document_ids.retain(|id| seen.insert(*id));
        for id in &document_ids {
            let doc_type: Option<(String, Uuid)> =
                sqlx::query_as("SELECT doc_type, company_id FROM document WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            let Some((doc_type, company)) = doc_type else {
                return Err(Error::field("document_ids", format!("no document {id}")));
            };
            if doc_type == SHIPMENT || doc_type == crate::load::LOAD {
                return Err(Error::field(
                    "document_ids",
                    "a shipment is not for a shipment",
                ));
            }
            // Locked and read as the caller: a document they may not read
            // is not found.
            document::lock(ctx, &doc_type, *id, "read")
                .await
                .map_err(|_| Error::field("document_ids", format!("no document {id}")))?;
            let view = document::get(ctx, &doc_type, *id)
                .await
                .map_err(|_| Error::field("document_ids", format!("no document {id}")))?;
            if company != input.company_id {
                return Err(Error::field(
                    "document_ids",
                    "every document is of the shipment's company",
                ));
            }
            let rows = goods_rows(ctx, &view.body, true).await?;
            let uuid_at = |row: &serde_json::Map<String, Value>, key: &str| {
                row.get(key)
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<Uuid>().ok())
            };
            let ids: Vec<Uuid> = rows.iter().filter_map(|r| uuid_at(r, "id")).collect();
            let origins: Vec<Uuid> = rows
                .iter()
                .filter_map(|r| uuid_at(r, "_origin_line_id"))
                .collect();
            let (by_source, by_origin) = on_other_shipments(ctx, &ids, &origins, None).await?;
            for row in rows {
                let line_id = uuid_at(&row, "id");
                let origin = uuid_at(&row, "_origin_line_id");
                let qty = row.get("qty").and_then(dec).unwrap_or_default();
                let held = |map: &BTreeMap<Uuid, Decimal>, key: Option<Uuid>| {
                    key.map(|k| {
                        map.get(&k).copied().unwrap_or_default()
                            + taken.get(&k).copied().unwrap_or_default()
                    })
                    .unwrap_or_default()
                };
                let mut left = qty - held(&by_source, line_id);
                if origin.is_some() && origin != line_id {
                    let origin_qty = row.get("_origin_qty").and_then(dec).unwrap_or(qty);
                    left = left.min(origin_qty - held(&by_origin, origin));
                } else if origin.is_some() {
                    left = left.min(qty - held(&by_origin, origin));
                }
                if left <= Decimal::ZERO {
                    continue;
                }
                for key in [line_id, origin]
                    .into_iter()
                    .flatten()
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    *taken.entry(key).or_default() += left;
                }
                lines.push(json!({
                    "source_document_id": id,
                    "source_line_id": line_id,
                    "item_id": row.get("item_id"),
                    "description": row.get("description"),
                    "qty": left.normalize().to_string(),
                    "uom": row.get("uom"),
                }));
            }
            sources.push(*id);
        }
        if !document_ids.is_empty() && lines.is_empty() {
            return Err(Error::validation(
                "everything on these documents is on shipments already",
            ));
        }
        let created = document::create(
            ctx,
            document::NewDocument {
                doc_type: SHIPMENT.into(),
                company_id: input.company_id,
                doc_date: input.doc_date.unwrap_or_else(|| Utc::now().date_naive()),
                memo: None,
                body: json!({
                    "direction": input.direction,
                    "carrier_account_id": input.carrier_account_id,
                    "service": input.service,
                    "party_id": input.party_id,
                    "ship_to": input.ship_to,
                    "expected_date": input.expected_date,
                    "lines": lines,
                }),
            },
        )
        .await?;
        let id = created.header.id;
        for source in sources {
            document::link(ctx, source, id, LINK_KIND).await?;
        }
        if let Some(number) = input
            .tracking_number
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
        {
            sqlx::query("UPDATE shipping_shipment SET tracking_number = $2 WHERE document_id = $1")
                .bind(id)
                .bind(number)
                .execute(&mut *ctx.conn)
                .await?;
        }
        document::get(ctx, SHIPMENT, id).await
    }
}

// ------------------------------------------------------------------ weigh

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WeighInput {
    /// The shipment.
    id: Uuid,
    /// The package, by its number on the shipment.
    package_no: i32,
    /// Its gross weight.
    weight: Decimal,
    /// The unit of the weight; the package type's when omitted.
    weight_uom: Option<String>,
    /// `scale` (read from a scale) or `manual`; scale when omitted.
    source: Option<String>,
    /// Which scale: a device or a station.
    scale: Option<String>,
}

pub struct Weigh;

#[async_trait]
impl Command for Weigh {
    type Input = WeighInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.weigh",
            "Set the weight of a package of a draft shipment, as a scale read it or as a person \
             entered it. A scale or a station posts it here. Takes shipment:update.",
        )
        .label("Weigh")
        .permission("shipment:update")
        .from_states(&[DRAFT])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: WeighInput) -> Result<DocumentView> {
        let doc = lock(ctx, input.id, "update").await?;
        if doc.status != DRAFT {
            return Err(refuse(&doc, "weighed"));
        }
        if input.weight <= Decimal::ZERO {
            return Err(Error::field("weight", "must be more than zero"));
        }
        let source = input.source.unwrap_or_else(|| "scale".into());
        if !["scale", "manual"].contains(&source.as_str()) {
            return Err(Error::field("source", "is scale or manual"));
        }
        let done = sqlx::query(
            "UPDATE shipping_package p SET weight = $3, weight_source = $4, weighed_at = now(),
                 scale = $5,
                 weight_uom = COALESCE($6, p.weight_uom,
                     (SELECT t.weight_uom FROM shipping_package_type t
                      WHERE t.id = p.package_type_id))
             WHERE p.document_id = $1 AND p.package_no = $2",
        )
        .bind(doc.id)
        .bind(input.package_no)
        .bind(input.weight)
        .bind(&source)
        .bind(&input.scale)
        .bind(&input.weight_uom)
        .execute(&mut *ctx.conn)
        .await?;
        if done.rows_affected() == 0 {
            return Err(Error::field(
                "package_no",
                "names no package of the shipment",
            ));
        }
        let mut doc = doc;
        sqlx::query("UPDATE document SET version = version + 1, updated_at = now() WHERE id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        document::refresh_summary(ctx, &mut doc).await?;
        document::get(ctx, SHIPMENT, doc.id).await
    }
}

// ------------------------------------------------------------------- rate

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RateInput {
    /// The shipment.
    id: Uuid,
    /// The carrier accounts to ask; every active account of the company
    /// with a rate action when omitted.
    #[serde(default)]
    carrier_account_ids: Vec<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Rate {
    pub carrier_account_id: Uuid,
    pub service: String,
    pub amount: Decimal,
    pub currency: Option<String>,
    pub transit_days: Option<i32>,
    pub delivery_date: Option<NaiveDate>,
    pub quoted_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Rates {
    /// The rates quoted now and before, cheapest first.
    pub rates: Vec<Rate>,
    /// Carriers asked whose answer comes later (their rates are added when
    /// it does).
    pub pending: Vec<Uuid>,
    /// Carriers that could not be asked, and why.
    pub failed: Vec<Value>,
    /// A preview: no carrier was asked.
    pub preview: bool,
}

/// Keep what a carrier quoted, in place of what it quoted before.
pub(crate) async fn keep_rates(
    conn: &mut erpcraft_kernel::PgConnection,
    shipment: Uuid,
    company: Uuid,
    account: Uuid,
    answer: &Value,
) -> Result<()> {
    sqlx::query("DELETE FROM shipping_rate WHERE shipment_id = $1 AND carrier_account_id = $2")
        .bind(shipment)
        .bind(account)
        .execute(&mut *conn)
        .await?;
    for rate in answer["rates"].as_array().into_iter().flatten() {
        let (Some(service), Some(amount)) = (rate["service"].as_str(), dec(&rate["amount"])) else {
            continue;
        };
        sqlx::query(
            "INSERT INTO shipping_rate (id, shipment_id, company_id, carrier_account_id, service,
                 amount, currency, transit_days, delivery_date)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(new_id())
        .bind(shipment)
        .bind(company)
        .bind(account)
        .bind(service)
        .bind(amount)
        .bind(rate["currency"].as_str())
        .bind(rate["transit_days"].as_i64().map(|d| d as i32))
        .bind(
            rate["delivery_date"]
                .as_str()
                .and_then(|d| d.get(..10)?.parse::<NaiveDate>().ok()),
        )
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

// ------------------------------------------------------------ keep_rates

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuotedRate {
    /// The carrier's service level.
    service: String,
    /// What it costs.
    amount: Decimal,
    /// The currency of the amount.
    currency: Option<String>,
    /// Days in transit.
    transit_days: Option<i32>,
    /// When it would arrive.
    delivery_date: Option<NaiveDate>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeepRatesInput {
    /// The shipment.
    id: Uuid,
    /// The carrier account that quoted them.
    carrier_account_id: Uuid,
    /// Its rates; they replace what the account quoted before.
    #[serde(default)]
    rates: Vec<QuotedRate>,
}

pub struct KeepRates;

#[async_trait]
impl Command for KeepRates {
    type Input = KeepRatesInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.keep_rates",
            "Keep what a carrier account quoted for a shipment, replacing what it quoted \
             before. Shipping keeps a connection's later answer to shipment.rate this way by \
             itself; a person keys in rates taken by phone the same way. Takes \
             shipment:update.",
        )
        .label("Keep rates")
        .permission("shipment:update")
        .from_states(&[DRAFT, BOOKED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: KeepRatesInput) -> Result<DocumentView> {
        let doc = lock(ctx, input.id, "update").await?;
        if ![DRAFT, BOOKED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "rated"));
        }
        account_of(
            &mut *ctx.conn,
            doc.company_id,
            input.carrier_account_id,
            "carrier_account_id",
        )
        .await?;
        let answer = json!({
            "rates": input.rates.iter().map(|r| json!({
                "service": r.service, "amount": r.amount.normalize().to_string(),
                "currency": r.currency, "transit_days": r.transit_days,
                "delivery_date": r.delivery_date,
            })).collect::<Vec<_>>(),
        });
        keep_rates(
            &mut *ctx.conn,
            doc.id,
            doc.company_id,
            input.carrier_account_id,
            &answer,
        )
        .await?;
        document::get(ctx, SHIPMENT, doc.id).await
    }
}

// --------------------------------------------------------- record_pickup

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordPickupInput {
    /// The shipment.
    id: Uuid,
    /// The carrier's confirmation of the pickup.
    confirmation: Option<String>,
    /// The carrier refused the pickup: why.
    error: Option<String>,
}

pub struct RecordPickup;

#[async_trait]
impl Command for RecordPickup {
    type Input = RecordPickupInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.record_pickup",
            "Keep a carrier's answer to a pickup asked for when the shipment was booked: its \
             confirmation, or why it was refused. Shipping records a connection's answer this \
             way by itself; a person keys in one taken by phone the same way. Takes \
             shipment:update.",
        )
        .label("Record pickup")
        .permission("shipment:update")
        .from_states(&[BOOKED, IN_TRANSIT])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordPickupInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "update").await?;
        if ![BOOKED, IN_TRANSIT].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "picked up"));
        }
        let value = match (&input.error, &input.confirmation) {
            (Some(error), _) => format!("failed: {error}"),
            (None, Some(c)) if !c.trim().is_empty() => c.trim().to_owned(),
            _ => "confirmed".to_owned(),
        };
        sqlx::query("UPDATE shipping_shipment SET pickup_confirmation = $2 WHERE document_id = $1")
            .bind(doc.id)
            .bind(value.chars().take(1000).collect::<String>())
            .execute(&mut *ctx.conn)
            .await?;
        sqlx::query("UPDATE document SET version = version + 1, updated_at = now() WHERE id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        document::refresh_summary(ctx, &mut doc).await?;
        document::get(ctx, SHIPMENT, doc.id).await
    }
}

pub struct RateShipment;

#[async_trait]
impl Command for RateShipment {
    type Input = RateInput;
    type Output = Rates;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.rate",
            "Ask carriers what a shipment costs, by service: each carrier account's rate \
             action on its connection, with the shipment and its packages. A connection that \
             answers inline gives its rates now; another's come when it answers. The rates are \
             kept on the shipment. A preview asks no carrier. Takes shipment:update.",
        )
        .label("Rates")
        .permission("shipment:update")
        .from_states(&[DRAFT, BOOKED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RateInput) -> Result<Rates> {
        let doc = lock(ctx, input.id, "update").await?;
        if ![DRAFT, BOOKED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "rated"));
        }
        let accounts: Vec<Uuid> = if input.carrier_account_ids.is_empty() {
            sqlx::query_scalar(
                "SELECT id FROM shipping_carrier_account
                 WHERE company_id = $1 AND active AND connection_id IS NOT NULL
                   AND COALESCE(rate_action, '') <> '' ORDER BY code",
            )
            .bind(doc.company_id)
            .fetch_all(&mut *ctx.conn)
            .await?
        } else {
            input.carrier_account_ids.clone()
        };
        let (mut pending, mut failed) = (vec![], vec![]);
        for id in accounts {
            let account =
                account_of(&mut *ctx.conn, doc.company_id, id, "carrier_account_ids").await?;
            let request = carrier::shipment_request(&mut *ctx.conn, doc.id, &account).await?;
            match carrier::call(ctx, &account, "rate", doc.id, request).await {
                Ok(Answer::Now(answer)) => {
                    keep_rates(&mut *ctx.conn, doc.id, doc.company_id, id, &answer).await?
                }
                Ok(Answer::Later) => pending.push(id),
                Ok(Answer::Preview) => {}
                Err(error) if !crate::common::transient(&error) => failed.push(json!({
                    "carrier_account_id": id, "error": error.to_string(),
                })),
                Err(error) => return Err(error),
            }
        }
        let rates = sqlx::query_as(
            "SELECT carrier_account_id, service, amount, currency, transit_days, delivery_date,
                    quoted_at
             FROM shipping_rate WHERE shipment_id = $1 ORDER BY amount, transit_days NULLS LAST",
        )
        .bind(doc.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Rates {
            rates,
            pending,
            failed,
            preview: ctx.is_trial(),
        })
    }
}

// ------------------------------------------------------------------- book

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BookInput {
    /// The shipment.
    id: Uuid,
    /// The carrier account; the shipment's when omitted.
    carrier_account_id: Option<Uuid>,
    /// The service level; the shipment's, else the account's default.
    service: Option<String>,
    /// What the freight costs, when known now (a quoted rate).
    freight_amount: Option<Decimal>,
    /// The freight's currency.
    freight_currency: Option<String>,
    /// Ask the carrier to come and pick it up as well.
    #[serde(default)]
    pickup: bool,
}

/// Check that a shipment with packages has all its goods in them, and
/// every package a weight.
async fn check_packed(ctx: &mut Ctx<'_>, id: Uuid, need_weights: bool) -> Result<()> {
    let lines = shipment::lines(&mut *ctx.conn, id).await?;
    let packages = shipment::packages(&mut *ctx.conn, id).await?;
    if packages.is_empty() {
        if need_weights {
            return Err(Error::validation(
                "the shipment has no packages: pack it before a carrier labels it",
            ));
        }
        return Ok(());
    }
    let held = packed(&shipment::contents(&mut *ctx.conn, id).await?);
    for line in &lines {
        let in_packages = held.get(&line.line_no).copied().unwrap_or_default();
        if in_packages != line.qty {
            return Err(Error::validation(format!(
                "line {} has {} and its packages hold {}: pack all of it, or ship less",
                line.line_no,
                line.qty.normalize(),
                in_packages.normalize()
            ))
            .with_line("lines", line.line_no as usize));
        }
    }
    if need_weights && let Some(p) = packages.iter().find(|p| p.weight.is_none()) {
        return Err(Error::validation(format!(
            "package {} has no weight: weigh it (shipment.weigh)",
            p.package_no
        ))
        .with_line("packages", p.package_no as usize));
    }
    Ok(())
}

pub struct Book;

#[async_trait]
impl Command for Book {
    type Input = BookInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.book",
            "Book a packed shipment with a carrier: it is locked, and when the carrier account \
             has a label action, the label is asked for after commit (and a pickup, with \
             pickup true). The label and the tracking number come back on the shipment, the \
             label as an attachment sent to the label printer. Every line must be packed in \
             full, and every package weighed. Takes shipment:book.",
        )
        .label("Book")
        .permission("shipment:book")
        .from_states(&[DRAFT])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: BookInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "book").await?;
        if doc.status != DRAFT {
            return Err(refuse(&doc, "booked"));
        }
        let h = shipment::header(&mut *ctx.conn, doc.id).await?;
        if h.direction != "outbound" {
            return Err(Error::validation(
                "an inbound shipment is booked by its sender; follow it with shipment.track",
            ));
        }
        let account_id = input
            .carrier_account_id
            .or(h.carrier_account_id)
            .ok_or_else(|| Error::field("carrier_account_id", "name the carrier"))?;
        let account = account_of(
            &mut *ctx.conn,
            doc.company_id,
            account_id,
            "carrier_account_id",
        )
        .await?;
        let labels = account.action("label").is_some();
        check_packed(ctx, doc.id, labels).await?;
        if input.pickup && account.action("pickup").is_none() {
            return Err(Error::field(
                "pickup",
                format!("the carrier account {} has no pickup action", account.code),
            ));
        }
        sqlx::query(
            "UPDATE shipping_shipment SET carrier_account_id = $2,
                 service = COALESCE($3, service, $4),
                 freight_amount = COALESCE($5, freight_amount),
                 freight_currency = COALESCE($6, freight_currency),
                 booked_by = $7, booked_at = now(), label_pending = $8, label_error = NULL,
                 pickup_confirmation = CASE WHEN $9 THEN 'requested' END
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(account.id)
        .bind(&input.service)
        .bind(&account.default_service)
        .bind(input.freight_amount)
        .bind(&input.freight_currency)
        .bind(ctx.actor.user_id)
        .bind(labels)
        .bind(input.pickup)
        .execute(&mut *ctx.conn)
        .await?;
        document::transition(ctx, &mut doc, BOOKED).await?;
        document::view(ctx, doc).await
    }
}

// ----------------------------------------------------------- record_label

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LabelPackage {
    /// The package, by its number.
    package_no: i32,
    /// Its own tracking number, when the carrier gives one per package.
    tracking_number: Option<String>,
    /// The label, already attached to the shipment.
    label_attachment_id: Option<Uuid>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordLabelInput {
    /// The shipment.
    id: Uuid,
    /// The tracking number of the shipment.
    tracking_number: Option<String>,
    /// Per package: its tracking number and its label.
    #[serde(default)]
    packages: Vec<LabelPackage>,
    /// What the carrier charges.
    freight_amount: Option<Decimal>,
    /// The currency of what the carrier charges.
    freight_currency: Option<String>,
    /// The carrier refused: why. The shipment stays booked without a
    /// label; unbook it to change it.
    error: Option<String>,
}

pub struct RecordLabel;

#[async_trait]
impl Command for RecordLabel {
    type Input = RecordLabelInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.record_label",
            "Keep a carrier's answer to a booking: the tracking number, each package's label \
             (attached to the shipment first) and tracking number, the freight. Shipping \
             records the answer of a carrier's connection this way by itself; a person keys \
             in one made on a carrier's site the same way. Takes shipment:update.",
        )
        .label("Record label")
        .permission("shipment:update")
        .from_states(&[BOOKED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordLabelInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "update").await?;
        if doc.status != BOOKED {
            return Err(refuse(&doc, "labeled"));
        }
        if let Some(error) = &input.error {
            sqlx::query(
                "UPDATE shipping_shipment SET label_pending = false, label_error = $2
                 WHERE document_id = $1",
            )
            .bind(doc.id)
            .bind(error.chars().take(1000).collect::<String>())
            .execute(&mut *ctx.conn)
            .await?;
        } else {
            for p in &input.packages {
                if let Some(attachment) = p.label_attachment_id {
                    let on: Option<(String, Uuid)> = sqlx::query_as(
                        "SELECT resource, record_id FROM attachment
                         WHERE id = $1 AND removed_at IS NULL",
                    )
                    .bind(attachment)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
                    if on != Some((SHIPMENT.to_owned(), doc.id)) {
                        return Err(Error::field(
                            "label_attachment_id",
                            "is not an attachment of this shipment",
                        ));
                    }
                }
                let done = sqlx::query(
                    "UPDATE shipping_package SET
                         tracking_number = COALESCE($3, tracking_number),
                         label_attachment_id = COALESCE($4, label_attachment_id)
                     WHERE document_id = $1 AND package_no = $2",
                )
                .bind(doc.id)
                .bind(p.package_no)
                .bind(&p.tracking_number)
                .bind(p.label_attachment_id)
                .execute(&mut *ctx.conn)
                .await?;
                if done.rows_affected() == 0 {
                    return Err(Error::field(
                        "package_no",
                        "names no package of the shipment",
                    ));
                }
            }
            let tracking = input.tracking_number.clone().or_else(|| {
                input
                    .packages
                    .iter()
                    .find_map(|p| p.tracking_number.clone())
            });
            sqlx::query(
                "UPDATE shipping_shipment SET label_pending = false, label_error = NULL,
                     tracking_number = COALESCE($2, tracking_number),
                     freight_amount = COALESCE($3, freight_amount),
                     freight_currency = COALESCE($4, freight_currency)
                 WHERE document_id = $1",
            )
            .bind(doc.id)
            .bind(tracking)
            .bind(input.freight_amount)
            .bind(&input.freight_currency)
            .execute(&mut *ctx.conn)
            .await?;
        }
        sqlx::query("UPDATE document SET version = version + 1, updated_at = now() WHERE id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        document::refresh_summary(ctx, &mut doc).await?;
        document::get(ctx, SHIPMENT, doc.id).await
    }
}

// ----------------------------------------------------------------- unbook

pub struct Unbook;

#[async_trait]
impl Command for Unbook {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.unbook",
            "Take a booked shipment back to draft, to change it or book it with another \
             carrier. Its labels and tracking numbers are dropped: void them with the carrier. \
             Takes shipment:book.",
        )
        .label("Unbook")
        .permission("shipment:book")
        .from_states(&[BOOKED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "book").await?;
        if doc.status != BOOKED {
            return Err(refuse(&doc, "unbooked"));
        }
        sqlx::query(
            "UPDATE shipping_shipment SET label_pending = false, label_error = NULL,
                 tracking_number = NULL, booked_at = NULL, booked_by = NULL,
                 pickup_confirmation = NULL
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
        sqlx::query(
            "UPDATE shipping_package SET tracking_number = NULL, label_attachment_id = NULL
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
        document::transition(ctx, &mut doc, DRAFT).await?;
        document::view(ctx, doc).await
    }
}

// ------------------------------------------------------------------- ship

/// Ship one outbound shipment: decide where its freight goes, move it in
/// transit and publish `shipping.shipped`. For `shipment.ship` and for a
/// load's dispatch.
pub(crate) async fn ship_one(
    ctx: &mut Ctx<'_>,
    doc: &mut Document,
    freight: Option<Decimal>,
) -> Result<()> {
    if ![DRAFT, BOOKED].contains(&doc.status.as_str()) {
        return Err(refuse(doc, "shipped"));
    }
    let h = shipment::header(&mut *ctx.conn, doc.id).await?;
    if h.direction != "outbound" {
        return Err(Error::validation(
            "an inbound shipment is not shipped from here: it arrives",
        ));
    }
    if h.label_pending {
        return Err(Error::state(
            "the carrier has not sent the label yet: ship once it has, or unbook",
        ));
    }
    check_packed(ctx, doc.id, false).await?;
    let account = match h.carrier_account_id {
        Some(id) => crate::common::account(&mut *ctx.conn, id).await?,
        None => None,
    };
    let amount = freight.or(h.freight_amount);
    let freight_to = policy::freight_to(
        ctx,
        doc.company_id,
        &h.direction,
        account.as_ref(),
        amount,
        h.freight_currency.as_deref(),
    )
    .await?;
    sqlx::query(
        "UPDATE shipping_shipment SET freight_amount = $2, freight_to = $3, shipped_by = $4,
             shipped_at = now()
         WHERE document_id = $1",
    )
    .bind(doc.id)
    .bind(amount)
    .bind(&freight_to)
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?;
    document::transition(ctx, doc, IN_TRANSIT).await?;
    let packages = shipment::packages(&mut *ctx.conn, doc.id).await?;
    let documents = linked(&mut *ctx.conn, doc.id).await?;
    let payload = events::Shipped {
        company_id: doc.company_id,
        shipment_id: doc.id,
        number: doc.number.clone(),
        direction: h.direction,
        party_id: h.party_id,
        carrier_account_id: h.carrier_account_id,
        carrier_code: account.as_ref().and_then(|a| a.carrier_code.clone()),
        service: h.service,
        tracking_number: h.tracking_number,
        packages: packages
            .iter()
            .map(|p| events::ShippedPackage {
                package_no: p.package_no,
                tracking_number: p.tracking_number.clone(),
                weight: p.weight,
                weight_uom: p.weight_uom.clone(),
                hu_id: p.hu_id,
            })
            .collect(),
        documents,
        freight: events::Freight {
            amount,
            currency: h.freight_currency,
            to: freight_to,
        },
        load_id: h.load_id,
        expected_date: h.expected_date,
    };
    ctx.publish(
        events::SHIPPED,
        serde_json::to_value(payload).map_err(Error::internal)?,
    )
    .await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShipInput {
    /// The shipment.
    id: Uuid,
    /// What the freight costs, when it is known now and was not before.
    freight_amount: Option<Decimal>,
}

pub struct Ship;

#[async_trait]
impl Command for Ship {
    type Input = ShipInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.ship",
            "The shipment has left: it is in transit, and shipping.shipped is published with \
             its tracking (a wire tells the customer). Where its freight goes (the invoice, \
             expense or neither) is decided now by the policy shipment.freight. When the \
             company's shipping settings say so, the drafts it ships (a delivery) are posted \
             after commit. Takes shipment:ship.",
        )
        .label("Ship")
        .permission("shipment:ship")
        .from_states(&[DRAFT, BOOKED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ShipInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "ship").await?;
        if input.freight_amount.is_some_and(|f| f < Decimal::ZERO) {
            return Err(Error::field("freight_amount", "must not be negative"));
        }
        let on_load: Option<Uuid> =
            sqlx::query_scalar("SELECT load_id FROM shipping_shipment WHERE document_id = $1")
                .bind(doc.id)
                .fetch_optional(&mut *ctx.conn)
                .await?
                .flatten();
        if on_load.is_some() {
            return Err(Error::state(
                "the shipment travels on a load: it ships when the load is dispatched",
            ));
        }
        ship_one(ctx, &mut doc, input.freight_amount).await?;
        document::view(ctx, doc).await
    }
}

// ------------------------------------------------------------------ track

#[derive(Deserialize, JsonSchema, Clone)]
#[serde(deny_unknown_fields)]
pub struct TrackEvent {
    /// picked_up, in_transit, out_for_delivery, delayed, exception,
    /// delivered, or note.
    status: String,
    /// The carrier's own code for it.
    code: Option<String>,
    description: Option<String>,
    location: Option<String>,
    /// When it happened.
    occurred_at: DateTime<Utc>,
    /// When the shipment is now expected to arrive.
    expected_date: Option<NaiveDate>,
    /// A temperature read on the way.
    temperature: Option<Decimal>,
    /// The carrier's id for the event: the same id twice is kept once.
    external_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackInput {
    /// The shipment.
    id: Uuid,
    /// What happened, in any order.
    events: Vec<TrackEvent>,
    /// carrier, person, driver or device; person when omitted.
    source: Option<String>,
    /// When the shipment is now expected, without an event.
    expected_date: Option<NaiveDate>,
}

const STATUSES: [&str; 7] = [
    "picked_up",
    "in_transit",
    "out_for_delivery",
    "delayed",
    "exception",
    "delivered",
    "note",
];

/// Parse tracking events from a carrier's answer (see [`crate::carrier`]).
/// The rates of a carrier's answer, as shipment.keep_rates takes them:
/// those with a service and an amount.
pub(crate) fn rates_of(answer: &Value) -> Vec<Value> {
    answer["rates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let service = r["service"].as_str()?;
            let amount = dec(&r["amount"])?;
            Some(json!({
                "service": service,
                "amount": amount.normalize().to_string(),
                "currency": r["currency"].as_str(),
                "transit_days": r["transit_days"].as_i64().and_then(|d| i32::try_from(d).ok()),
                "delivery_date": r["delivery_date"]
                    .as_str()
                    .and_then(|d| d.get(..10)?.parse::<NaiveDate>().ok()),
            }))
        })
        .collect()
}

pub(crate) fn events_of(answer: &Value) -> Vec<Value> {
    answer["events"].as_array().cloned().unwrap_or_default()
}

/// Record tracking on a locked shipment: keep the events, move the
/// expected date, and move the shipment on (in transit, delivered),
/// publishing what changed.
pub(crate) async fn record_tracking(
    ctx: &mut Ctx<'_>,
    doc: &mut Document,
    events_in: Vec<TrackEvent>,
    source: &str,
    expected: Option<NaiveDate>,
) -> Result<()> {
    if [RECEIVED, CANCELLED].contains(&doc.status.as_str()) {
        return Err(refuse(doc, "tracked"));
    }
    if !["carrier", "person", "driver", "device"].contains(&source) {
        return Err(Error::field(
            "source",
            "is carrier, person, driver or device",
        ));
    }
    let h = shipment::header(&mut *ctx.conn, doc.id).await?;
    let mut events_in = events_in;
    events_in.sort_by_key(|e| e.occurred_at);
    let mut latest_expected = expected;
    let mut delivered_at = None;
    let mut moving = false;
    for (n, e) in events_in.iter().enumerate() {
        if !STATUSES.contains(&e.status.as_str()) {
            return Err(
                Error::field("status", format!("is one of {}", STATUSES.join(", ")))
                    .with_line("events", n + 1),
            );
        }
        let kept = sqlx::query(
            "INSERT INTO shipping_tracking_event (id, company_id, shipment_id, status, code,
                 description, location, occurred_at, expected_date, temperature, source,
                 external_id, recorded_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON CONFLICT (shipment_id, external_id)
                WHERE external_id IS NOT NULL AND shipment_id IS NOT NULL DO NOTHING",
        )
        .bind(new_id())
        .bind(doc.company_id)
        .bind(doc.id)
        .bind(&e.status)
        .bind(&e.code)
        .bind(&e.description)
        .bind(&e.location)
        .bind(e.occurred_at)
        .bind(e.expected_date)
        .bind(e.temperature)
        .bind(source)
        .bind(&e.external_id)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        if kept.rows_affected() == 0 {
            continue;
        }
        if e.expected_date.is_some() {
            latest_expected = e.expected_date;
        }
        match e.status.as_str() {
            "delivered" => delivered_at = Some(e.occurred_at),
            "picked_up" | "in_transit" | "out_for_delivery" | "delayed" => moving = true,
            _ => {}
        }
    }
    // The expected date moves; the promise stays.
    if let Some(new) = latest_expected
        && h.expected_date != Some(new)
    {
        sqlx::query(
            "UPDATE shipping_shipment SET expected_date = $2,
                 promised_date = COALESCE(promised_date, expected_date, $2)
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(new)
        .execute(&mut *ctx.conn)
        .await?;
        let promised = h.promised_date.or(h.expected_date);
        let payload = events::EtaChanged {
            company_id: doc.company_id,
            shipment_id: doc.id,
            number: doc.number.clone(),
            direction: h.direction.clone(),
            before: h.expected_date,
            expected_date: new,
            promised_date: promised,
            late_by_days: promised.map(|p| (new - p).num_days()).filter(|d| *d > 0),
            documents: linked(&mut *ctx.conn, doc.id).await?,
        };
        ctx.publish(
            events::ETA_CHANGED,
            serde_json::to_value(payload).map_err(Error::internal)?,
        )
        .await?;
    }
    if moving && [DRAFT, BOOKED].contains(&doc.status.as_str()) {
        if h.direction == "outbound" {
            // An outbound shipment is shipped by a person or a load: the
            // carrier's scan does not decide where its freight goes.
            if doc.status == BOOKED && h.load_id.is_none() {
                ship_one(ctx, doc, None).await?;
            }
        } else {
            document::transition(ctx, doc, IN_TRANSIT).await?;
        }
    }
    if let Some(at) = delivered_at
        && [DRAFT, BOOKED, IN_TRANSIT].contains(&doc.status.as_str())
    {
        sqlx::query("UPDATE shipping_shipment SET delivered_at = $2 WHERE document_id = $1")
            .bind(doc.id)
            .bind(at)
            .execute(&mut *ctx.conn)
            .await?;
        document::transition(ctx, doc, DELIVERED).await?;
        let h = shipment::header(&mut *ctx.conn, doc.id).await?;
        let payload = events::Delivered {
            company_id: doc.company_id,
            shipment_id: doc.id,
            number: doc.number.clone(),
            direction: h.direction,
            party_id: h.party_id,
            delivered_at: at,
            promised_date: h.promised_date,
            tracking_number: h.tracking_number,
            documents: linked(&mut *ctx.conn, doc.id).await?,
        };
        ctx.publish(
            events::DELIVERED,
            serde_json::to_value(payload).map_err(Error::internal)?,
        )
        .await?;
    }
    sqlx::query("UPDATE document SET updated_at = now() WHERE id = $1")
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
    Ok(())
}

pub struct Track;

#[async_trait]
impl Command for Track {
    type Input = TrackInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.track",
            "Record what a carrier, a driver or a person says happened to a shipment. A new \
             expected date moves the shipment's (the promise stays) and publishes \
             shipping.eta_changed, which moves the expected date of the purchase orders it \
             brings; documents that need its goods show it as a blocker while it is late. An \
             inbound shipment on its way is in transit; one delivered is delivered (never \
             received: a person counts it, and a task asks them to) and publishes \
             shipping.delivered. An event with the same external_id twice is kept once. Takes \
             shipment:track.",
        )
        .label("Track")
        .permission("shipment:track")
        .from_states(&[DRAFT, BOOKED, IN_TRANSIT, DELIVERED, RECEIVED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TrackInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "track").await?;
        let source = input.source.unwrap_or_else(|| "person".into());
        record_tracking(ctx, &mut doc, input.events, &source, input.expected_date).await?;
        document::get(ctx, SHIPMENT, doc.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackNumberInput {
    /// The company.
    company_id: Uuid,
    /// The carrier's tracking number of a shipment or of one of its
    /// packages.
    tracking_number: String,
    /// What happened.
    events: Vec<TrackEvent>,
    /// When the shipment is now expected, without an event.
    expected_date: Option<NaiveDate>,
}

pub struct TrackNumber;

#[async_trait]
impl Command for TrackNumber {
    type Input = TrackNumberInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.track_number",
            "shipment.track, for a carrier's message that knows only its tracking number: \
             what a connection's inbound webhook maps a carrier's status message to. The \
             source is the carrier. Takes shipment:track.",
        )
        .label("Track by number")
        .permission("shipment:track")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TrackNumberInput) -> Result<DocumentView> {
        ctx.require("shipment:track", input.company_id)?;
        let number = input.tracking_number.trim();
        let found: Vec<Uuid> = sqlx::query_scalar(
            "SELECT DISTINCT s.document_id FROM shipping_shipment s
             JOIN document d ON d.id = s.document_id
             LEFT JOIN shipping_package p ON p.document_id = s.document_id
             WHERE d.company_id = $1 AND d.status NOT IN ('received', 'cancelled')
               AND (s.tracking_number = $2 OR p.tracking_number = $2)
             LIMIT 2",
        )
        .bind(input.company_id)
        .bind(number)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let id = match found.as_slice() {
            [one] => *one,
            [] => return Err(Error::not_found("shipment")),
            _ => {
                return Err(Error::conflict(
                    "two open shipments have this tracking number: track each by its id",
                ));
            }
        };
        let mut doc = lock(ctx, id, "track").await?;
        record_tracking(ctx, &mut doc, input.events, "carrier", input.expected_date).await?;
        document::get(ctx, SHIPMENT, doc.id).await
    }
}

pub struct RefreshTracking;

#[async_trait]
impl Command for RefreshTracking {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.refresh_tracking",
            "Ask the carrier where a shipment is, through its account's track action, and \
             record what it says as shipment.track does. An inline connection answers now; \
             another's answer is recorded when it comes. A preview asks nothing. Takes \
             shipment:track.",
        )
        .label("Refresh tracking")
        .permission("shipment:track")
        .from_states(&[DRAFT, BOOKED, IN_TRANSIT, DELIVERED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "track").await?;
        let h = shipment::header(&mut *ctx.conn, doc.id).await?;
        if h.tracking_number.is_none() {
            return Err(Error::validation(
                "the shipment has no tracking number to follow",
            ));
        }
        let account_id = h
            .carrier_account_id
            .ok_or_else(|| Error::validation("the shipment names no carrier"))?;
        let account = account_of(
            &mut *ctx.conn,
            doc.company_id,
            account_id,
            "carrier_account_id",
        )
        .await?;
        let request = carrier::shipment_request(&mut *ctx.conn, doc.id, &account).await?;
        if let Answer::Now(answer) = carrier::call(ctx, &account, "track", doc.id, request).await? {
            let events_in: Vec<TrackEvent> = events_of(&answer)
                .into_iter()
                .filter_map(|e| serde_json::from_value(e).ok())
                .collect();
            let expected = answer["expected_date"]
                .as_str()
                .and_then(|d| d.get(..10)?.parse().ok());
            record_tracking(ctx, &mut doc, events_in, "carrier", expected).await?;
        }
        document::get(ctx, SHIPMENT, doc.id).await
    }
}

// ---------------------------------------------------------------- receive

pub struct Receive;

#[async_trait]
impl Command for Receive {
    type Input = ReceiveInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.receive",
            "An inbound shipment was counted and taken in: it is received. Posting a receipt \
             of a document it brings does this by itself, once the posted receipts cover its \
             lines. It posts nothing: the receipt is the purchasing module's. Takes \
             shipment:receive.",
        )
        .label("Received")
        .permission("shipment:receive")
        .from_states(&[DRAFT, IN_TRANSIT, DELIVERED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReceiveInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "receive").await?;
        if doc.status == RECEIVED {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if ![DRAFT, IN_TRANSIT, DELIVERED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "received"));
        }
        let h = shipment::header(&mut *ctx.conn, doc.id).await?;
        if h.direction != "inbound" {
            return Err(Error::validation("only an inbound shipment is received"));
        }
        if let Some(receipt) = input.receipt_id {
            receipts_cover(ctx, doc.id, receipt).await?;
        }
        sqlx::query(
            "UPDATE shipping_shipment SET received_at = now(),
                 delivered_at = COALESCE(delivered_at, now())
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
        document::transition(ctx, &mut doc, RECEIVED).await?;
        document::view(ctx, doc).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReceiveInput {
    /// The shipment.
    id: Uuid,
    /// A posted receipt of a document the shipment brings. With it, the
    /// shipment is received only when that receipt is one, and the posted
    /// receipts of its documents take in all its lines (with those of the
    /// shipments received before).
    receipt_id: Option<Uuid>,
}

/// Check that `receipt` is a posted receipt of a document `shipment`
/// brings, and that the posted receipts of those documents cover the
/// shipment's lines: per line the goods were first ordered on, at least
/// what this shipment and the inbound shipments received before hold.
async fn receipts_cover(ctx: &mut Ctx<'_>, shipment: Uuid, receipt: Uuid) -> Result<()> {
    let not_yet = || Error::state("the posted receipts do not take in this shipment's goods yet");
    let receipts: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT DISTINCT r.id, r.doc_type FROM document_link s
         JOIN document_link f ON f.from_id = s.from_id AND f.kind = 'receipt'
         JOIN document r ON r.id = f.to_id AND r.status = 'posted'
         WHERE s.to_id = $1 AND s.kind = $2",
    )
    .bind(shipment)
    .bind(LINK_KIND)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if !receipts.iter().any(|(id, _)| *id == receipt) {
        return Err(not_yet());
    }
    let wanted: Vec<(Uuid, Decimal)> = sqlx::query_as(
        "SELECT l.origin_line_id, sum(l.qty) FROM shipping_shipment_line l
         JOIN shipping_shipment s ON s.document_id = l.document_id AND s.direction = 'inbound'
         JOIN document d ON d.id = l.document_id
         WHERE l.origin_line_id IN (SELECT origin_line_id FROM shipping_shipment_line
                                    WHERE document_id = $1 AND origin_line_id IS NOT NULL)
           AND (l.document_id = $1 OR d.status = 'received')
         GROUP BY l.origin_line_id",
    )
    .bind(shipment)
    .fetch_all(&mut *ctx.conn)
    .await?;
    if wanted.is_empty() {
        return Ok(());
    }
    let mut taken: BTreeMap<Uuid, Decimal> = BTreeMap::new();
    for (id, doc_type) in receipts {
        let Ok(view) = document::get(ctx, &doc_type, id).await else {
            continue;
        };
        for row in goods_rows(ctx, &view.body, false).await? {
            let origin = row
                .iter()
                .filter(|(k, _)| k.ends_with("_line_id"))
                .chain(row.get_key_value("_origin_line_id"))
                .filter_map(|(_, v)| v.as_str()?.parse::<Uuid>().ok())
                .collect::<std::collections::BTreeSet<_>>();
            let qty = row.get("qty").and_then(dec).unwrap_or_default();
            for o in origin {
                *taken.entry(o).or_default() += qty;
            }
        }
    }
    for (origin, qty) in wanted {
        if taken.get(&origin).copied().unwrap_or_default() < qty {
            return Err(not_yet());
        }
    }
    Ok(())
}

// ------------------------------------------------------- report_exception

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExceptionLine {
    /// damaged, short or wrong.
    kind: String,
    /// The item, by id.
    item_id: Option<Uuid>,
    /// How much.
    qty: Decimal,
    /// The document the goods were for, such as a purchase order; the
    /// shipment's only one when omitted.
    source_document_id: Option<Uuid>,
    /// What was found.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReportExceptionInput {
    /// The shipment.
    id: Uuid,
    /// What was found.
    lines: Vec<ExceptionLine>,
    /// Photos, attached to the shipment first (attachment.add).
    #[serde(default)]
    photo_ids: Vec<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct ExceptionRow {
    pub id: Uuid,
    pub kind: String,
    pub item_id: Option<Uuid>,
    pub qty: Decimal,
    pub source_document_id: Option<Uuid>,
    pub note: Option<String>,
    pub photo_ids: Vec<Uuid>,
    pub return_document_id: Option<Uuid>,
    pub return_error: Option<String>,
    pub reported_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Exceptions {
    pub shipment_id: Uuid,
    /// Every exception reported on the shipment.
    pub rows: Vec<ExceptionRow>,
}

pub(crate) async fn exceptions(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Vec<ExceptionRow>> {
    Ok(sqlx::query_as(
        "SELECT id, kind, item_id, qty, source_document_id, note, photo_ids,
                return_document_id, return_error, reported_at
         FROM shipping_exception WHERE shipment_id = $1 ORDER BY reported_at, id",
    )
    .bind(id)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

pub struct ReportException;

#[async_trait]
impl Command for ReportException {
    type Input = ReportExceptionInput;
    type Output = Exceptions;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.report_exception",
            "Report damage, a shortage or the wrong goods on an inbound shipment, with photos. \
             It publishes shipping.exception_reported; for damaged or wrong goods of a \
             document with a return step (a purchase order's purchase_order.return), a return \
             to the vendor is drafted after commit, with those goods only, for a person to \
             check and post. Takes shipment:receive.",
        )
        .label("Report damage")
        .permission("shipment:receive")
        .from_states(&[IN_TRANSIT, DELIVERED, RECEIVED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReportExceptionInput) -> Result<Exceptions> {
        let doc = lock(ctx, input.id, "receive").await?;
        if ![IN_TRANSIT, DELIVERED, RECEIVED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "reported on"));
        }
        let h = shipment::header(&mut *ctx.conn, doc.id).await?;
        if h.direction != "inbound" {
            return Err(Error::validation(
                "damage is reported on an inbound shipment",
            ));
        }
        if input.lines.is_empty() {
            return Err(Error::field("lines", "say what was found"));
        }
        if !input.photo_ids.is_empty() {
            let on: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM attachment WHERE id = ANY($1) AND resource = $2
                   AND record_id = $3 AND removed_at IS NULL",
            )
            .bind(&input.photo_ids)
            .bind(SHIPMENT)
            .bind(doc.id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if on != input.photo_ids.len() as i64 {
                return Err(Error::field(
                    "photo_ids",
                    "every photo is an attachment of this shipment",
                ));
            }
        }
        let documents = linked(&mut *ctx.conn, doc.id).await?;
        let mut ids = vec![];
        for (n, line) in input.lines.iter().enumerate() {
            if !["damaged", "short", "wrong"].contains(&line.kind.as_str()) {
                return Err(
                    Error::field("kind", "is damaged, short or wrong").with_line("lines", n + 1)
                );
            }
            if line.qty <= Decimal::ZERO {
                return Err(Error::field("qty", "must be more than zero").with_line("lines", n + 1));
            }
            let source = match line.source_document_id {
                Some(s) if documents.iter().any(|d| d.id == s) => Some(s),
                Some(_) => {
                    return Err(Error::field(
                        "source_document_id",
                        "is not a document of this shipment",
                    )
                    .with_line("lines", n + 1));
                }
                None if documents.len() == 1 => Some(documents[0].id),
                None => None,
            };
            let id = new_id();
            sqlx::query(
                "INSERT INTO shipping_exception (id, company_id, shipment_id, kind, item_id, qty,
                     source_document_id, note, photo_ids, reported_by)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            )
            .bind(id)
            .bind(doc.company_id)
            .bind(doc.id)
            .bind(&line.kind)
            .bind(line.item_id)
            .bind(line.qty)
            .bind(source)
            .bind(&line.note)
            .bind(&input.photo_ids)
            .bind(ctx.actor.user_id)
            .execute(&mut *ctx.conn)
            .await?;
            ids.push(id);
        }
        ctx.touch(SHIPMENT, doc.id);
        let payload = events::ExceptionReported {
            company_id: doc.company_id,
            shipment_id: doc.id,
            number: doc.number.clone(),
            party_id: h.party_id,
            exception_ids: ids,
        };
        ctx.publish(
            events::EXCEPTION_REPORTED,
            serde_json::to_value(payload).map_err(Error::internal)?,
        )
        .await?;
        Ok(Exceptions {
            shipment_id: doc.id,
            rows: exceptions(ctx, doc.id).await?,
        })
    }
}

// ----------------------------------------------------------------- cancel

pub struct Cancel;

#[async_trait]
impl Command for Cancel {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.cancel",
            "Cancel a shipment that has not left. What it held is free for another shipment. \
             Takes shipment:cancel.",
        )
        .label("Cancel")
        .permission("shipment:cancel")
        .from_states(&[DRAFT, BOOKED])
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "cancel").await?;
        if ![DRAFT, BOOKED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "cancelled"));
        }
        let on_load: Option<Uuid> =
            sqlx::query_scalar("SELECT load_id FROM shipping_shipment WHERE document_id = $1")
                .bind(doc.id)
                .fetch_optional(&mut *ctx.conn)
                .await?
                .flatten();
        if on_load.is_some() {
            return Err(Error::state("take the shipment off its load first"));
        }
        sqlx::query("UPDATE shipping_shipment SET label_pending = false WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        document::transition(ctx, &mut doc, CANCELLED).await?;
        document::view(ctx, doc).await
    }
}

// ---------------------------------------------------------- freight_billed

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FreightBilledInput {
    /// The shipment.
    id: Uuid,
    /// The document the freight went on: an invoice, a vendor invoice.
    document_id: Uuid,
}

pub struct FreightBilled;

#[async_trait]
impl Command for FreightBilled {
    type Input = FreightBilledInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "shipment.freight_billed",
            "Note the document a shipment's freight went on (the customer's invoice, or the \
             carrier's bill), so it is billed once. What bills it (a wire on \
             shipping.shipped, the order-to-cash flow) calls this. Takes shipment:update.",
        )
        .label("Freight billed")
        .permission("shipment:update")
        .from_states(&[IN_TRANSIT, DELIVERED, RECEIVED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: FreightBilledInput) -> Result<DocumentView> {
        let doc = lock(ctx, input.id, "update").await?;
        let h = shipment::header(&mut *ctx.conn, doc.id).await?;
        if h.freight_billed_document_id == Some(input.document_id) {
            ctx.no_change();
            return document::view(ctx, doc).await;
        }
        if h.freight_billed_document_id.is_some() {
            return Err(Error::conflict("the shipment's freight was billed already"));
        }
        if !matches!(h.freight_to.as_deref(), Some("invoice" | "expense")) {
            return Err(Error::state("the shipment's freight is not billed"));
        }
        if document::readable(ctx, &[input.document_id])
            .await?
            .is_empty()
        {
            return Err(Error::field("document_id", "names no document"));
        }
        sqlx::query(
            "UPDATE shipping_shipment SET freight_billed_document_id = $2 WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(input.document_id)
        .execute(&mut *ctx.conn)
        .await?;
        document::view(ctx, doc).await
    }
}
