//! The `shipment` document: goods going out or coming in, what they are
//! (lines, each of a source document or of none), and the packages they
//! travel in.
//!
//! A draft is edited as any document. Booking it with a carrier locks it;
//! the carrier's label and tracking number are kept on it after that by
//! the commands that receive them. See `crate::flow` for its steps.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::document::{self, Document, DocumentHandler};
use erpcraft_kernel::{
    CollectionMeta, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType, Lookup, PgConnection,
    Result, StateMeta, Uuid, async_trait,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::common::account_of;

pub(crate) const SHIPMENT: &str = "shipment";

/// The states a shipment goes through.
pub(crate) const DRAFT: &str = "draft";
pub(crate) const BOOKED: &str = "booked";
pub(crate) const IN_TRANSIT: &str = "in_transit";
pub(crate) const DELIVERED: &str = "delivered";
pub(crate) const RECEIVED: &str = "received";
pub(crate) const CANCELLED: &str = "cancelled";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    direction: String,
    carrier_account_id: Option<Uuid>,
    service: Option<String>,
    party_id: Option<Uuid>,
    party_entity: Option<String>,
    ship_to: Option<String>,
    ship_from: Option<String>,
    warehouse_id: Option<Uuid>,
    reference: Option<String>,
    expected_date: Option<NaiveDate>,
    promised_date: Option<NaiveDate>,
    planned_positions: Option<Decimal>,
    planned_weight: Option<Decimal>,
    planned_volume: Option<Decimal>,
    freight_amount: Option<Decimal>,
    freight_currency: Option<String>,
    notes: Option<String>,
    #[serde(default)]
    lines: Vec<LineInput>,
    #[serde(default)]
    packages: Vec<PackageInput>,
    #[serde(default)]
    contents: Vec<ContentInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LineInput {
    id: Option<Uuid>,
    source_document_id: Option<Uuid>,
    source_line_id: Option<Uuid>,
    /// Derived when saved; what is sent is ignored.
    #[serde(default)]
    #[allow(dead_code)]
    origin_line_id: Option<Uuid>,
    item_id: Option<Uuid>,
    description: Option<String>,
    qty: Decimal,
    uom: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageInput {
    id: Option<Uuid>,
    package_no: i32,
    package_type_id: Option<Uuid>,
    hu_id: Option<Uuid>,
    weight: Option<Decimal>,
    weight_uom: Option<String>,
    length: Option<Decimal>,
    width: Option<Decimal>,
    height: Option<Decimal>,
    dim_uom: Option<String>,
    floor_positions: Option<Decimal>,
    stack_limit: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ContentInput {
    id: Option<Uuid>,
    package_no: i32,
    /// The shipment's line the goods are of.
    #[serde(rename = "shipment_line_no")]
    line_no: i32,
    qty: Decimal,
}

/// A shipment's header, as stored.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Header {
    pub direction: String,
    pub carrier_account_id: Option<Uuid>,
    pub service: Option<String>,
    pub party_id: Option<Uuid>,
    pub party_entity: Option<String>,
    pub ship_to: Option<String>,
    pub ship_from: Option<String>,
    pub warehouse_id: Option<Uuid>,
    pub reference: Option<String>,
    pub expected_date: Option<NaiveDate>,
    pub promised_date: Option<NaiveDate>,
    pub tracking_number: Option<String>,
    pub planned_positions: Option<Decimal>,
    pub planned_weight: Option<Decimal>,
    pub planned_volume: Option<Decimal>,
    pub freight_amount: Option<Decimal>,
    pub freight_currency: Option<String>,
    pub freight_to: Option<String>,
    pub freight_billed_document_id: Option<Uuid>,
    pub load_id: Option<Uuid>,
    pub stop_no: Option<i32>,
    pub booked_at: Option<DateTime<Utc>>,
    pub label_pending: bool,
    pub label_error: Option<String>,
    pub pickup_confirmation: Option<String>,
    pub shipped_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub received_at: Option<DateTime<Utc>>,
    pub notes: Option<String>,
}

pub(crate) async fn header(conn: &mut PgConnection, id: Uuid) -> Result<Header> {
    sqlx::query_as("SELECT * FROM shipping_shipment WHERE document_id = $1")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::not_found(SHIPMENT))
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Line {
    pub id: Uuid,
    pub line_no: i32,
    pub source_document_id: Option<Uuid>,
    pub source_line_id: Option<Uuid>,
    pub origin_line_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub description: Option<String>,
    pub qty: Decimal,
    pub uom: Option<String>,
}

pub(crate) async fn lines(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Line>> {
    Ok(sqlx::query_as(
        "SELECT id, line_no, source_document_id, source_line_id, origin_line_id, item_id,
             description, qty, uom
         FROM shipping_shipment_line WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Package {
    pub id: Uuid,
    pub package_no: i32,
    pub package_type_id: Option<Uuid>,
    pub hu_id: Option<Uuid>,
    pub weight: Option<Decimal>,
    pub weight_uom: Option<String>,
    pub weight_source: Option<String>,
    pub weighed_at: Option<DateTime<Utc>>,
    pub scale: Option<String>,
    pub length: Option<Decimal>,
    pub width: Option<Decimal>,
    pub height: Option<Decimal>,
    pub dim_uom: Option<String>,
    pub floor_positions: Option<Decimal>,
    pub stack_limit: Option<i32>,
    pub tracking_number: Option<String>,
    pub label_attachment_id: Option<Uuid>,
    pub loaded_at: Option<DateTime<Utc>>,
}

pub(crate) async fn packages(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Package>> {
    Ok(sqlx::query_as(
        "SELECT id, package_no, package_type_id, hu_id, weight, weight_uom, weight_source,
                weighed_at, scale, length, width, height, dim_uom, floor_positions, stack_limit,
                tracking_number, label_attachment_id, loaded_at
         FROM shipping_package WHERE document_id = $1 ORDER BY package_no",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Content {
    pub id: Uuid,
    pub package_no: i32,
    pub line_no: i32,
    pub qty: Decimal,
}

pub(crate) async fn contents(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Content>> {
    Ok(sqlx::query_as(
        "SELECT id, package_no, line_no, qty FROM shipping_package_content
         WHERE document_id = $1 ORDER BY package_no, line_no",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

/// How much of each line the packages hold, by line number.
pub(crate) fn packed(contents: &[Content]) -> BTreeMap<i32, Decimal> {
    let mut packed = BTreeMap::new();
    for c in contents {
        *packed.entry(c.line_no).or_insert(Decimal::ZERO) += c.qty;
    }
    packed
}

fn text(value: Option<String>, field: &str, max: usize) -> Result<Option<String>> {
    let value = value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    if value.as_ref().is_some_and(|v| v.chars().count() > max) {
        return Err(Error::field(
            field,
            format!("is longer than {max} characters"),
        ));
    }
    Ok(value)
}

fn positive(value: Option<Decimal>, field: &str) -> Result<Option<Decimal>> {
    if value.is_some_and(|v| v <= Decimal::ZERO) {
        return Err(Error::field(field, "must be more than zero"));
    }
    Ok(value)
}

pub(crate) struct ShipmentHandler;

/// The entity a party is a record of: the one given, else customer for
/// an outbound shipment or a delivery stop and vendor otherwise.
pub(crate) fn party_entity(
    party: Option<Uuid>,
    given: Option<String>,
    direction: &str,
) -> Result<Option<String>> {
    if let Some(given) = &given
        && !["customer", "vendor"].contains(&given.as_str())
    {
        return Err(Error::field("party_entity", "is customer or vendor"));
    }
    Ok(party.map(|_| {
        given.unwrap_or_else(|| {
            if matches!(direction, "outbound" | "delivery") {
                "customer"
            } else {
                "vendor"
            }
            .into()
        })
    }))
}

#[async_trait]
impl DocumentHandler for ShipmentHandler {
    fn meta(&self) -> DocTypeMeta {
        let dec = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::Decimal);
        DocTypeMeta {
            name: SHIPMENT.into(),
            module: String::new(),
            label: "Shipment".into(),
            number_prefix: "SHP".into(),
            fields: vec![
                FieldMeta::new(
                    "direction",
                    "Direction",
                    FieldType::options(&["outbound", "inbound"]),
                )
                .required()
                .immutable(),
                FieldMeta::new(
                    "carrier_account_id",
                    "Carrier",
                    FieldType::link("carrier_account"),
                ),
                FieldMeta::new("service", "Service", FieldType::Text)
                    .help("The carrier's service level, as the carrier names it."),
                FieldMeta::new(
                    "party_entity",
                    "Party kind",
                    FieldType::options(&["customer", "vendor"]),
                )
                .help("What the party is; customer outbound and vendor inbound when left out."),
                FieldMeta::new(
                    "party_id",
                    "Party",
                    FieldType::EntityLink {
                        entity_field: "party_entity".into(),
                    },
                )
                .help("Who it goes to or comes from."),
                FieldMeta::new("ship_to", "Ship to", FieldType::Text)
                    .help("Where it goes, as written on the label."),
                FieldMeta::new("ship_from", "Ship from", FieldType::Text),
                FieldMeta::new("warehouse_id", "Warehouse", FieldType::link("warehouse"))
                    .help("The warehouse it leaves or reaches."),
                FieldMeta::new("reference", "Reference", FieldType::Text)
                    .help("The customer's or vendor's reference, printed on the label."),
                FieldMeta::new("expected_date", "Expected", FieldType::Date)
                    .help("When it is expected to arrive; carriers' tracking moves it."),
                FieldMeta::new("promised_date", "Promised", FieldType::Date).help(
                    "When it was promised to arrive; the expected date when left out. On-time \
                     performance is measured against it.",
                ),
                FieldMeta::new("tracking_number", "Tracking number", FieldType::Text)
                    .readonly()
                    .help("Set by the carrier's label, or by shipment.record_label."),
                dec("planned_positions", "Planned floor positions")
                    .quantity()
                    .scale(3)
                    .help(
                        "Before it is packed: the floor positions a planner expects it to take on \
                     a vehicle.",
                    ),
                dec("planned_weight", "Planned weight").quantity().scale(4),
                dec("planned_volume", "Planned volume").quantity().scale(4),
                dec("freight_amount", "Freight").money(),
                FieldMeta::new("freight_currency", "Freight currency", FieldType::Text),
                FieldMeta::new("freight_to", "Freight to", FieldType::Text)
                    .readonly()
                    .help(
                        "Where the freight goes, decided when it ships: invoice, expense or none.",
                    ),
                FieldMeta::new("load_id", "Load", FieldType::document("load")).readonly(),
                FieldMeta::new("stop_no", "Stop", FieldType::Int).readonly(),
                FieldMeta::new("label_pending", "Waiting for label", FieldType::Bool).readonly(),
                FieldMeta::new("label_error", "Label error", FieldType::Text).readonly(),
                FieldMeta::new("pickup_confirmation", "Pickup", FieldType::Text).readonly(),
                FieldMeta::new("shipped_at", "Shipped", FieldType::Timestamp).readonly(),
                FieldMeta::new("delivered_at", "Delivered", FieldType::Timestamp).readonly(),
                FieldMeta::new("received_at", "Received", FieldType::Timestamp).readonly(),
                FieldMeta::new("notes", "Notes", FieldType::Text),
            ],
            collections: vec![
                CollectionMeta {
                    name: "lines".into(),
                    label: "Lines".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new(
                            "source_document_id",
                            "Document",
                            FieldType::Lookup(
                                Lookup::new("shipment.sources", "documents", "id")
                                    .display(&["doc_type", "number"])
                                    .field("id", "id")
                                    .by_keys("ids"),
                            ),
                        )
                        .help("The document the goods are for: an order, a delivery."),
                        FieldMeta::new(
                            "source_line_id",
                            "Document line",
                            FieldType::Lookup(
                                Lookup::new("shipment.sources", "lines", "id")
                                    .display(&["document_number", "line_no", "description"])
                                    .field("id", "id")
                                    .by_keys("ids"),
                            ),
                        )
                        .help("The line of that document."),
                        FieldMeta::new(
                            "origin_line_id",
                            "Ordered line",
                            FieldType::Lookup(
                                Lookup::new("shipment.sources", "lines", "id")
                                    .display(&["document_number", "line_no", "description"])
                                    .field("id", "id")
                                    .by_keys("ids"),
                            ),
                        )
                        .readonly()
                        .help(
                            "The line the goods were first ordered on: the line the \
                                 document's line names (a delivery's order line), or that \
                                 line itself.",
                        ),
                        FieldMeta::new("item_id", "Item", FieldType::link("item")),
                        FieldMeta::new("description", "Description", FieldType::Text),
                        FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                            .quantity()
                            .required(),
                        FieldMeta::new("uom", "Unit", FieldType::Text),
                    ],
                },
                CollectionMeta {
                    name: "packages".into(),
                    label: "Packages".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("package_no", "Package", FieldType::Int).required(),
                        FieldMeta::new(
                            "package_type_id",
                            "Package type",
                            FieldType::link("package_type"),
                        ),
                        FieldMeta::new("hu_id", "Handling unit", FieldType::link("stock_hu"))
                            .help("The handling unit it is."),
                        dec("weight", "Weight")
                            .quantity()
                            .scale(4)
                            .unit_in("weight_uom")
                            .help("Gross weight, from a scale or entered."),
                        FieldMeta::new("weight_uom", "Weight unit", FieldType::Text),
                        FieldMeta::new("weight_source", "Weighed by", FieldType::Text).readonly(),
                        dec("length", "Length")
                            .quantity()
                            .scale(4)
                            .unit_in("dim_uom"),
                        dec("width", "Width").quantity().scale(4).unit_in("dim_uom"),
                        dec("height", "Height")
                            .quantity()
                            .scale(4)
                            .unit_in("dim_uom"),
                        FieldMeta::new("dim_uom", "Size unit", FieldType::Text),
                        dec("floor_positions", "Floor positions")
                            .quantity()
                            .scale(3)
                            .help("Overrides the package type's."),
                        FieldMeta::new("stack_limit", "Stack limit", FieldType::Int)
                            .help("Overrides the package type's."),
                        FieldMeta::new("tracking_number", "Tracking number", FieldType::Text)
                            .readonly(),
                        // An attachment of the shipment, not of the package.
                        FieldMeta::new(
                            "label_attachment_id",
                            "Label",
                            FieldType::Lookup(
                                Lookup::new("shipment.labels", "items", "id")
                                    .display(&["name"])
                                    .by_keys("ids"),
                            ),
                        )
                        .readonly()
                        .help("The label, attached to the shipment."),
                        FieldMeta::new("loaded_at", "Loaded", FieldType::Timestamp).readonly(),
                    ],
                },
                CollectionMeta {
                    name: "contents".into(),
                    label: "Contents".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("package_no", "Package", FieldType::Int).required(),
                        FieldMeta::new("shipment_line_no", "Shipment line", FieldType::Int)
                            .required()
                            .help("The shipment's line the goods are of."),
                        FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                            .quantity()
                            .required(),
                    ],
                },
            ],
            states: vec![
                StateMeta::editable(DRAFT, "Draft"),
                StateMeta::locked(BOOKED, "Booked"),
                StateMeta::locked(IN_TRANSIT, "In transit"),
                StateMeta::locked(DELIVERED, "Delivered"),
                StateMeta::locked(RECEIVED, "Received"),
                StateMeta::locked(CANCELLED, "Cancelled").unnumbered(),
            ],
            initial_state: DRAFT.into(),
            transitions: [
                (DRAFT, BOOKED),
                (BOOKED, DRAFT),
                (DRAFT, IN_TRANSIT),
                (BOOKED, IN_TRANSIT),
                (IN_TRANSIT, DELIVERED),
                (DRAFT, DELIVERED),
                (BOOKED, DELIVERED),
                (DELIVERED, RECEIVED),
                (IN_TRANSIT, RECEIVED),
                (DRAFT, RECEIVED),
                (DRAFT, CANCELLED),
                (BOOKED, CANCELLED),
            ]
            .iter()
            .map(|(a, b)| ((*a).into(), (*b).into()))
            .collect(),
            summary: vec![
                FieldMeta::new("direction", "Direction", FieldType::Text).readonly(),
                FieldMeta::new("tracking_number", "Tracking number", FieldType::Text).readonly(),
                FieldMeta::new("expected_date", "Expected", FieldType::Date).readonly(),
                FieldMeta::new("packages", "Packages", FieldType::Int).readonly(),
                FieldMeta::new("weight", "Weight", FieldType::Decimal)
                    .quantity()
                    .scale(4)
                    .readonly(),
            ],
            summary_version: 1,
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "shipment body")?;
        if !["outbound", "inbound"].contains(&body.direction.as_str()) {
            return Err(Error::field("direction", "is outbound or inbound"));
        }
        let stored: Option<String> =
            sqlx::query_scalar("SELECT direction FROM shipping_shipment WHERE document_id = $1")
                .bind(doc.id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        if stored.is_some_and(|d| d != body.direction) {
            return Err(Error::field("direction", "cannot change"));
        }
        if let Some(account) = body.carrier_account_id {
            account_of(
                &mut *ctx.conn,
                doc.company_id,
                account,
                "carrier_account_id",
            )
            .await?;
        }
        for (value, field) in [
            (body.planned_positions, "planned_positions"),
            (body.planned_weight, "planned_weight"),
            (body.planned_volume, "planned_volume"),
        ] {
            if value.is_some_and(|v| v < Decimal::ZERO) {
                return Err(Error::field(field, "must not be negative"));
            }
        }
        if body.freight_amount.is_some_and(|v| v < Decimal::ZERO) {
            return Err(Error::field("freight_amount", "must not be negative"));
        }
        sqlx::query(
            "INSERT INTO shipping_shipment (document_id, direction, carrier_account_id, service,
                 party_id, ship_to, ship_from, warehouse_id, reference, expected_date,
                 promised_date, planned_positions, planned_weight, planned_volume,
                 freight_amount, freight_currency, notes, party_entity)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
                 $18)
             ON CONFLICT (document_id) DO UPDATE SET
                carrier_account_id = EXCLUDED.carrier_account_id, service = EXCLUDED.service,
                party_id = EXCLUDED.party_id, party_entity = EXCLUDED.party_entity,
                ship_to = EXCLUDED.ship_to,
                ship_from = EXCLUDED.ship_from, warehouse_id = EXCLUDED.warehouse_id,
                reference = EXCLUDED.reference, expected_date = EXCLUDED.expected_date,
                promised_date = EXCLUDED.promised_date,
                planned_positions = EXCLUDED.planned_positions,
                planned_weight = EXCLUDED.planned_weight,
                planned_volume = EXCLUDED.planned_volume,
                freight_amount = EXCLUDED.freight_amount,
                freight_currency = EXCLUDED.freight_currency, notes = EXCLUDED.notes",
        )
        .bind(doc.id)
        .bind(&body.direction)
        .bind(body.carrier_account_id)
        .bind(text(body.service, "service", 100)?)
        .bind(body.party_id)
        .bind(text(body.ship_to, "ship_to", 2000)?)
        .bind(text(body.ship_from, "ship_from", 2000)?)
        .bind(body.warehouse_id)
        .bind(text(body.reference, "reference", 200)?)
        .bind(body.expected_date)
        .bind(body.promised_date.or(body.expected_date))
        .bind(body.planned_positions)
        .bind(body.planned_weight)
        .bind(body.planned_volume)
        .bind(body.freight_amount)
        .bind(text(body.freight_currency, "freight_currency", 3)?)
        .bind(text(body.notes, "notes", 4000)?)
        .bind(party_entity(
            body.party_id,
            body.party_entity,
            &body.direction,
        )?)
        .execute(&mut *ctx.conn)
        .await?;

        // Lines.
        for (n, line) in body.lines.iter().enumerate() {
            if line.qty <= Decimal::ZERO {
                return Err(Error::field("qty", "must be more than zero").with_line("lines", n + 1));
            }
            if line.source_line_id.is_some() && line.source_document_id.is_none() {
                return Err(Error::field(
                    "source_document_id",
                    "a line of a document names the document too",
                )
                .with_line("lines", n + 1));
            }
            if line.item_id.is_none() && line.description.is_none() {
                return Err(
                    Error::field("item_id", "a line names an item or describes the goods")
                        .with_line("lines", n + 1),
                );
            }
        }
        let sources: BTreeSet<Uuid> = body
            .lines
            .iter()
            .filter_map(|l| l.source_document_id)
            .collect();
        if !sources.is_empty() {
            let sources: Vec<Uuid> = sources.into_iter().collect();
            let same: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM document WHERE id = ANY($1) AND company_id = $2",
            )
            .bind(&sources)
            .bind(doc.company_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if same != sources.len() as i64 {
                return Err(Error::validation(
                    "every line's document is a document of the shipment's company",
                ));
            }
        }
        // A line of a source document is shipped once: with the document
        // (and what it refers to) locked, this shipment and every other one
        // not cancelled hold no more of the line, nor of the line its goods
        // were first ordered on, than it has.
        let mut origins: Vec<Option<Uuid>> = vec![None; body.lines.len()];
        let mut known: BTreeMap<Uuid, crate::flow::SourceLine> = BTreeMap::new();
        let mut locked = BTreeSet::new();
        for (n, line) in body.lines.iter().enumerate() {
            let (Some(source), Some(line_id)) = (line.source_document_id, line.source_line_id)
            else {
                continue;
            };
            if locked.insert(source) {
                let doc_type: Option<String> =
                    sqlx::query_scalar("SELECT doc_type FROM document WHERE id = $1")
                        .bind(source)
                        .fetch_optional(&mut *ctx.conn)
                        .await?;
                let not_found = || {
                    Error::field("source_document_id", "names no document")
                        .with_line("lines", n + 1)
                };
                let doc_type = doc_type.ok_or_else(not_found)?;
                if doc_type == SHIPMENT || doc_type == crate::load::LOAD {
                    return Err(not_found());
                }
                let found = crate::flow::source_lines(ctx, &doc_type, source)
                    .await
                    .map_err(|_| not_found())?;
                known.extend(found);
            }
            let Some(found) = known.get(&line_id) else {
                return Err(Error::field(
                    "source_line_id",
                    "names no line with goods of that document",
                )
                .with_line("lines", n + 1));
            };
            origins[n] = Some(found.origin);
        }
        if !known.is_empty() {
            let mut mine: BTreeMap<Uuid, Decimal> = BTreeMap::new();
            let mut mine_origin: BTreeMap<Uuid, Decimal> = BTreeMap::new();
            for (line, origin) in body.lines.iter().zip(&origins) {
                if let (Some(l), Some(o)) = (line.source_line_id, origin) {
                    *mine.entry(l).or_default() += line.qty;
                    *mine_origin.entry(*o).or_default() += line.qty;
                }
            }
            let ids: Vec<Uuid> = mine.keys().copied().collect();
            let origin_ids: Vec<Uuid> = mine_origin.keys().copied().collect();
            let (others, others_origin) =
                crate::flow::on_other_shipments(ctx, &ids, &origin_ids, Some(doc.id)).await?;
            for (n, line) in body.lines.iter().enumerate() {
                let (Some(l), Some(o)) = (line.source_line_id, origins[n]) else {
                    continue;
                };
                let found = &known[&l];
                let held = mine[&l] + others.get(&l).copied().unwrap_or_default();
                let held_origin =
                    mine_origin[&o] + others_origin.get(&o).copied().unwrap_or_default();
                let over = if held > found.qty {
                    Some((held, found.qty))
                } else if held_origin > found.origin_qty {
                    Some((held_origin, found.origin_qty))
                } else {
                    None
                };
                if let Some((held, has)) = over {
                    return Err(Error::validation(format!(
                        "shipments would hold {} of a line that has {}",
                        held.normalize(),
                        has.normalize()
                    ))
                    .with_field("qty")
                    .with_line("lines", n + 1));
                }
            }
        }
        let line_ids = document::line_ids(
            &mut *ctx.conn,
            "shipping_shipment_line",
            doc.id,
            body.lines.iter().map(|l| l.id),
        )
        .await?;

        // Packages keep what was set on them since (weighing, labels).
        let before: BTreeMap<i32, Package> = packages(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .map(|p| (p.package_no, p))
            .collect();
        let mut numbers = BTreeSet::new();
        for (n, p) in body.packages.iter().enumerate() {
            if p.package_no <= 0 || !numbers.insert(p.package_no) {
                return Err(Error::field(
                    "package_no",
                    "is a number above zero, once per shipment",
                )
                .with_line("packages", n + 1));
            }
            for (value, field) in [
                (p.weight, "weight"),
                (p.length, "length"),
                (p.width, "width"),
                (p.height, "height"),
            ] {
                positive(value, field).map_err(|e| e.with_line("packages", n + 1))?;
            }
            if p.floor_positions.is_some_and(|v| v < Decimal::ZERO) {
                return Err(Error::field("floor_positions", "must not be negative")
                    .with_line("packages", n + 1));
            }
            if p.stack_limit.is_some_and(|v| v < 1) {
                return Err(
                    Error::field("stack_limit", "is at least 1").with_line("packages", n + 1)
                );
            }
        }
        let types: Vec<Uuid> = body
            .packages
            .iter()
            .filter_map(|p| p.package_type_id)
            .collect();
        if !types.is_empty() {
            let known: i64 = sqlx::query_scalar(
                "SELECT count(DISTINCT id) FROM shipping_package_type
                 WHERE id = ANY($1) AND company_id = $2",
            )
            .bind(&types)
            .bind(doc.company_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            let distinct: BTreeSet<&Uuid> = types.iter().collect();
            if known != distinct.len() as i64 {
                return Err(Error::field(
                    "package_type_id",
                    "is not a package type of this company",
                ));
            }
        }
        let package_ids = document::line_ids(
            &mut *ctx.conn,
            "shipping_package",
            doc.id,
            body.packages.iter().map(|p| p.id),
        )
        .await?;
        let content_ids = document::line_ids(
            &mut *ctx.conn,
            "shipping_package_content",
            doc.id,
            body.contents.iter().map(|c| c.id),
        )
        .await?;

        // Contents name a package and a line of this body; together they
        // hold no more of a line than it has.
        let mut held: BTreeMap<i32, Decimal> = BTreeMap::new();
        for (n, c) in body.contents.iter().enumerate() {
            if !numbers.contains(&c.package_no) {
                return Err(
                    Error::field("package_no", "names no package of the shipment")
                        .with_line("contents", n + 1),
                );
            }
            if c.line_no < 1 || c.line_no as usize > body.lines.len() {
                return Err(
                    Error::field("shipment_line_no", "names no line of the shipment")
                        .with_line("contents", n + 1),
                );
            }
            if c.qty <= Decimal::ZERO {
                return Err(
                    Error::field("qty", "must be more than zero").with_line("contents", n + 1)
                );
            }
            *held.entry(c.line_no).or_insert(Decimal::ZERO) += c.qty;
        }
        for (line_no, qty) in &held {
            let line = &body.lines[*line_no as usize - 1];
            if *qty > line.qty {
                return Err(Error::validation(format!(
                    "the packages hold {qty} of line {line_no}, which has {}",
                    line.qty
                ))
                .with_field("qty"));
            }
        }

        for table in [
            "shipping_package_content",
            "shipping_package",
            "shipping_shipment_line",
        ] {
            sqlx::query(&format!("DELETE FROM {table} WHERE document_id = $1"))
                .bind(doc.id)
                .execute(&mut *ctx.conn)
                .await?;
        }
        for (n, (line, id)) in body.lines.iter().zip(&line_ids).enumerate() {
            sqlx::query(
                "INSERT INTO shipping_shipment_line (id, document_id, line_no, source_document_id,
                     source_line_id, item_id, description, qty, uom, origin_line_id)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            )
            .bind(id)
            .bind(doc.id)
            .bind(n as i32 + 1)
            .bind(line.source_document_id)
            .bind(line.source_line_id)
            .bind(line.item_id)
            .bind(&line.description)
            .bind(line.qty)
            .bind(&line.uom)
            .bind(origins[n])
            .execute(&mut *ctx.conn)
            .await?;
        }
        for (p, id) in body.packages.iter().zip(&package_ids) {
            let old = before.get(&p.package_no);
            // A weight entered by hand is manual; one left as it was keeps
            // its source.
            let (source, weighed_at, scale) = match (old, p.weight) {
                (Some(old), Some(w)) if old.weight == Some(w) => {
                    (old.weight_source.clone(), old.weighed_at, old.scale.clone())
                }
                (_, Some(_)) => (Some("manual".to_owned()), Some(Utc::now()), None),
                (_, None) => (None, None, None),
            };
            sqlx::query(
                "INSERT INTO shipping_package (id, document_id, package_no, package_type_id, hu_id,
                     weight, weight_uom, weight_source, weighed_at, scale, length, width, height,
                     dim_uom, floor_positions, stack_limit, tracking_number, label_attachment_id,
                     loaded_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                         $17, $18, $19)",
            )
            .bind(id)
            .bind(doc.id)
            .bind(p.package_no)
            .bind(p.package_type_id)
            .bind(p.hu_id)
            .bind(p.weight)
            .bind(&p.weight_uom)
            .bind(source)
            .bind(weighed_at)
            .bind(scale)
            .bind(p.length)
            .bind(p.width)
            .bind(p.height)
            .bind(&p.dim_uom)
            .bind(p.floor_positions)
            .bind(p.stack_limit)
            .bind(old.and_then(|o| o.tracking_number.clone()))
            .bind(old.and_then(|o| o.label_attachment_id))
            .bind(old.and_then(|o| o.loaded_at))
            .execute(&mut *ctx.conn)
            .await?;
        }
        for (c, id) in body.contents.iter().zip(&content_ids) {
            sqlx::query(
                "INSERT INTO shipping_package_content (id, document_id, package_no, line_no, qty)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(id)
            .bind(doc.id)
            .bind(c.package_no)
            .bind(c.line_no)
            .bind(c.qty)
            .execute(&mut *ctx.conn)
            .await?;
        }
        Ok(())
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let Ok(h) = header(conn, doc.id).await else {
            return Ok(json!({ "lines": [], "packages": [], "contents": [] }));
        };
        let lines = lines(conn, doc.id).await?;
        let packages = packages(conn, doc.id).await?;
        let contents = contents(conn, doc.id).await?;
        Ok(json!({
            "direction": h.direction,
            "carrier_account_id": h.carrier_account_id,
            "service": h.service,
            "party_id": h.party_id,
            "party_entity": h.party_entity,
            "ship_to": h.ship_to,
            "ship_from": h.ship_from,
            "warehouse_id": h.warehouse_id,
            "reference": h.reference,
            "expected_date": h.expected_date,
            "promised_date": h.promised_date,
            "tracking_number": h.tracking_number,
            "planned_positions": h.planned_positions,
            "planned_weight": h.planned_weight,
            "planned_volume": h.planned_volume,
            "freight_amount": h.freight_amount,
            "freight_currency": h.freight_currency,
            "freight_to": h.freight_to,
            "load_id": h.load_id,
            "stop_no": h.stop_no,
            "label_pending": h.label_pending,
            "label_error": h.label_error,
            "pickup_confirmation": h.pickup_confirmation,
            "shipped_at": h.shipped_at,
            "delivered_at": h.delivered_at,
            "received_at": h.received_at,
            "notes": h.notes,
            "lines": lines.iter().map(|l| json!({
                "id": l.id, "line_no": l.line_no, "source_document_id": l.source_document_id,
                "source_line_id": l.source_line_id, "origin_line_id": l.origin_line_id,
                "item_id": l.item_id,
                "description": l.description, "qty": l.qty, "uom": l.uom,
            })).collect::<Vec<_>>(),
            "packages": packages.iter().enumerate().map(|(n, p)| json!({
                "id": p.id, "line_no": n + 1, "package_no": p.package_no, "package_type_id": p.package_type_id,
                "hu_id": p.hu_id, "weight": p.weight, "weight_uom": p.weight_uom,
                "weight_source": p.weight_source, "length": p.length, "width": p.width,
                "height": p.height, "dim_uom": p.dim_uom, "floor_positions": p.floor_positions,
                "stack_limit": p.stack_limit, "tracking_number": p.tracking_number,
                "label_attachment_id": p.label_attachment_id, "loaded_at": p.loaded_at,
            })).collect::<Vec<_>>(),
            "contents": contents.iter().enumerate().map(|(n, c)| json!({
                "id": c.id, "line_no": n + 1, "package_no": c.package_no,
                "shipment_line_no": c.line_no, "qty": c.qty,
            })).collect::<Vec<_>>(),
        }))
    }

    async fn summary_of(
        &self,
        _conn: &mut PgConnection,
        _doc: &Document,
        body: &Value,
    ) -> Result<Value> {
        let packages = document::body::lines(body, "packages");
        let weight: Option<Decimal> = packages
            .iter()
            .map(|p| document::body::decimal(&p["weight"]))
            .sum();
        Ok(json!({
            "direction": body["direction"],
            "tracking_number": body["tracking_number"],
            "expected_date": body["expected_date"],
            "packages": packages.len(),
            "weight": weight,
        }))
    }
}
