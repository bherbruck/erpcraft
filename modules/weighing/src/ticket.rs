//! The `scale_ticket` document: one load weighed, with what was measured
//! of it. An open ticket has its first weighing; a complete one has both
//! (or a stored tare) and its net; a voided one stays as it was, with why.
//!
//! The body a person edits is who and what the load is (party, item,
//! warehouse, vehicle, reference) and its readings. The weights and their
//! times are set by the weighing commands only (`crate::flow`), never by
//! an edit of the body.

use std::collections::BTreeSet;

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::document::{self, Document, DocumentHandler};
use erpcraft_kernel::{
    CollectionMeta, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, Result, StateMeta, Uuid, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub(crate) const SCALE_TICKET: &str = "scale_ticket";

pub(crate) const OPEN: &str = "open";
pub(crate) const COMPLETE: &str = "complete";
pub(crate) const VOIDED: &str = "voided";

/// The kind of link from a ticket to the document it is for.
pub(crate) const LINK_KIND: &str = "scale_ticket";

/// The kind of link from a ticket to the ticket that corrects it.
pub(crate) const CORRECTION: &str = "correction";

/// Most readings one ticket may carry.
const MAX_READINGS: usize = 50;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Body {
    pub direction: String,
    pub scale_id: Uuid,
    pub vehicle_id: Option<Uuid>,
    pub party_entity: Option<String>,
    pub party_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub warehouse_id: Option<Uuid>,
    pub reference: Option<String>,
    pub notes: Option<String>,
    #[serde(default)]
    pub readings: Vec<ReadingInput>,
    // Set by the commands; what is sent is ignored.
    #[serde(default)]
    #[allow(dead_code)]
    weight_uom: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    gross: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    gross_at: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    gross_scale_id: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    gross_source: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    tare: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    tare_at: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    tare_scale_id: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    tare_source: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    net: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    source_system: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    external_id: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    corrects_id: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    void_reason: Option<Value>,
    #[serde(default)]
    #[allow(dead_code)]
    voided_at: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadingInput {
    /// The id of the stored row, when it was read before; ignored.
    #[serde(default)]
    #[schemars(skip)]
    pub id: Option<Uuid>,
    /// Its place on the ticket; ignored.
    #[serde(default)]
    #[schemars(skip)]
    pub line_no: Option<i32>,
    /// The attribute's key: lower case, digits and _ (`moisture`,
    /// `butterfat`, `grade`).
    pub attribute: String,
    /// The value measured, when a number.
    pub value: Option<Decimal>,
    /// The value measured, when a text (a grade, a class).
    pub text_value: Option<String>,
    /// The unit of the value (`%`, `lb/bu`).
    pub uom: Option<String>,
}

/// A reading as stored.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Reading {
    pub attribute: String,
    pub value: Option<Decimal>,
    pub text_value: Option<String>,
    pub uom: Option<String>,
}

/// A document a ticket is linked to.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Linked {
    pub id: Uuid,
    pub doc_type: String,
    pub number: Option<String>,
    pub status: String,
}

/// A scale ticket as it is read and as its events carry it.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Ticket {
    pub id: Uuid,
    pub number: Option<String>,
    pub company_id: Uuid,
    pub doc_date: NaiveDate,
    /// open (first weighing only), complete or voided.
    pub status: String,
    /// in, out or transfer.
    pub direction: String,
    pub scale_id: Uuid,
    pub vehicle_id: Option<Uuid>,
    /// customer or vendor.
    pub party_entity: Option<String>,
    pub party_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub warehouse_id: Option<Uuid>,
    /// The unit of its weights.
    pub weight_uom: String,
    pub gross: Option<Decimal>,
    pub gross_at: Option<DateTime<Utc>>,
    pub gross_scale_id: Option<Uuid>,
    /// weighed (read from a scale or reported by a scale's system) or
    /// entered (typed by a person).
    pub gross_source: Option<String>,
    pub tare: Option<Decimal>,
    pub tare_at: Option<DateTime<Utc>>,
    pub tare_scale_id: Option<Uuid>,
    /// weighed, stored (the vehicle's stored tare) or entered.
    pub tare_source: Option<String>,
    /// Gross less tare, once both are known.
    pub net: Option<Decimal>,
    pub reference: Option<String>,
    pub notes: Option<String>,
    pub source_system: Option<String>,
    pub external_id: Option<String>,
    /// The ticket this one corrects.
    pub corrects_id: Option<Uuid>,
    pub void_reason: Option<String>,
    pub voided_at: Option<DateTime<Utc>>,
    #[sqlx(skip)]
    pub readings: Vec<Reading>,
    /// The documents it is linked to that the reader may read: the
    /// receipt, delivery or transfer it is for.
    #[sqlx(skip)]
    pub documents: Vec<Linked>,
    /// The purchase receipt it is for, if any and not reversed.
    #[sqlx(skip)]
    pub receipt_id: Option<Uuid>,
}

pub(crate) const TICKET_SELECT: &str = "SELECT d.id, d.number, d.company_id, d.doc_date, d.status,
        t.direction, t.scale_id, t.vehicle_id, t.party_entity, t.party_id, t.item_id,
        t.warehouse_id, t.weight_uom, t.gross, t.gross_at, t.gross_scale_id, t.gross_source, t.tare, t.tare_at,
        t.tare_scale_id, t.tare_source, t.net, t.reference, t.notes, t.source_system,
        t.external_id, t.corrects_id, t.void_reason, t.voided_at
     FROM weighing_ticket t JOIN document d ON d.id = t.document_id";

/// A ticket's stored row, without its readings and documents.
pub(crate) async fn row(conn: &mut PgConnection, id: Uuid) -> Result<Ticket> {
    sqlx::query_as(&format!("{TICKET_SELECT} WHERE t.document_id = $1"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::not_found(SCALE_TICKET))
}

pub(crate) async fn readings(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Reading>> {
    Ok(sqlx::query_as(
        "SELECT attribute, value, text_value, uom FROM weighing_reading
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

/// The documents a ticket is linked to, readable or not.
pub(crate) async fn linked(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Linked>> {
    Ok(sqlx::query_as(
        "SELECT d.id, d.doc_type, d.number, d.status FROM document_link l
         JOIN document d ON d.id = l.to_id
         WHERE l.from_id = $1 AND l.kind = $2 ORDER BY d.created_at, d.id",
    )
    .bind(id)
    .bind(LINK_KIND)
    .fetch_all(&mut *conn)
    .await?)
}

/// A ticket with its readings and the documents the reader may read.
pub(crate) async fn full(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Ticket> {
    let mut ticket = row(&mut *ctx.conn, id).await?;
    complete_view(ctx, &mut ticket).await?;
    Ok(ticket)
}

/// Fill in a ticket's readings and documents.
pub(crate) async fn complete_view(ctx: &mut Ctx<'_>, ticket: &mut Ticket) -> Result<()> {
    ticket.readings = readings(&mut *ctx.conn, ticket.id).await?;
    let documents = linked(&mut *ctx.conn, ticket.id).await?;
    let ids: Vec<Uuid> = documents.iter().map(|d| d.id).collect();
    let readable = document::readable(ctx, &ids).await?;
    ticket.documents = documents
        .into_iter()
        .filter(|d| readable.contains(&d.id))
        .collect();
    ticket.receipt_id = ticket
        .documents
        .iter()
        .rev()
        .find(|d| {
            d.doc_type == "purchase_receipt"
                && !["reversed", "cancelled"].contains(&d.status.as_str())
        })
        .map(|d| d.id);
    Ok(())
}

pub(crate) fn text(value: Option<String>, field: &str, max: usize) -> Result<Option<String>> {
    let value = value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    if value.as_ref().is_some_and(|v| v.chars().count() > max) {
        return Err(Error::field(
            field,
            format!("is longer than {max} characters"),
        ));
    }
    Ok(value)
}

/// The entity a party is a record of: the one given, else vendor for goods
/// coming in and customer for goods going out; none for a transfer.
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
    Ok(party.and_then(|_| {
        given.or(match direction {
            "in" => Some("vendor".into()),
            "out" => Some("customer".into()),
            _ => None,
        })
    }))
}

/// Check readings: keys as attributes are named, each once, a value each.
pub(crate) fn check_readings(readings: &[ReadingInput]) -> Result<()> {
    if readings.len() > MAX_READINGS {
        return Err(Error::field(
            "readings",
            format!("at most {MAX_READINGS} per ticket"),
        ));
    }
    let mut seen = BTreeSet::new();
    for (n, r) in readings.iter().enumerate() {
        let at = |e: Error| e.with_line("readings", n + 1);
        let key = &r.attribute;
        let ok = !key.is_empty()
            && key.len() <= 63
            && key.starts_with(|c: char| c.is_ascii_lowercase())
            && key
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !ok {
            return Err(at(Error::field(
                "attribute",
                "is a key of lower case letters, digits and _",
            )));
        }
        if !seen.insert(key.clone()) {
            return Err(at(Error::field("attribute", "is measured once per ticket")));
        }
        if r.value.is_none() && r.text_value.as_deref().is_none_or(|t| t.trim().is_empty()) {
            return Err(at(Error::field("value", "a reading has a value or a text")));
        }
        text(r.text_value.clone(), "text_value", 200).map_err(at)?;
        text(r.uom.clone(), "uom", 20).map_err(at)?;
    }
    Ok(())
}

/// Replace a ticket's readings.
pub(crate) async fn save_readings(
    conn: &mut PgConnection,
    id: Uuid,
    readings: &[ReadingInput],
) -> Result<()> {
    check_readings(readings)?;
    sqlx::query("DELETE FROM weighing_reading WHERE document_id = $1")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    for (n, r) in readings.iter().enumerate() {
        sqlx::query(
            "INSERT INTO weighing_reading (id, document_id, line_no, attribute, value,
                 text_value, uom)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(new_id())
        .bind(id)
        .bind(n as i32 + 1)
        .bind(&r.attribute)
        .bind(r.value)
        .bind(text(r.text_value.clone(), "text_value", 200)?)
        .bind(text(r.uom.clone(), "uom", 20)?)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// A scale of the company, active.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Scale {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub capacity: Option<Decimal>,
    pub weight_uom: String,
    pub connection_id: Option<Uuid>,
    pub read_action: Option<String>,
    pub active: bool,
}

pub(crate) async fn scale_of(
    conn: &mut PgConnection,
    company: Uuid,
    id: Uuid,
    field: &str,
) -> Result<Scale> {
    let found: Option<Scale> = sqlx::query_as(
        "SELECT id, company_id, code, capacity, weight_uom, connection_id, read_action, active
         FROM weighing_scale WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    match found {
        Some(s) if s.company_id == company && s.active => Ok(s),
        Some(s) if s.company_id == company => Err(Error::field(
            field,
            format!("the scale {} is not active", s.code),
        )),
        _ => Err(Error::field(field, "is not a scale of this company")),
    }
}

/// A vehicle of the company, active.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Vehicle {
    pub company_id: Uuid,
    pub code: String,
    pub tare: Option<Decimal>,
    pub tare_uom: String,
    pub tare_at: Option<DateTime<Utc>>,
    pub active: bool,
}

pub(crate) async fn vehicle_of(
    conn: &mut PgConnection,
    company: Uuid,
    id: Uuid,
) -> Result<Vehicle> {
    let found: Option<Vehicle> = sqlx::query_as(
        "SELECT company_id, code, tare, tare_uom, tare_at, active
         FROM weighing_vehicle WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    match found {
        Some(v) if v.company_id == company && v.active => Ok(v),
        Some(v) if v.company_id == company => Err(Error::field(
            "vehicle_id",
            format!("the vehicle {} is not active", v.code),
        )),
        _ => Err(Error::field(
            "vehicle_id",
            "is not a vehicle of this company",
        )),
    }
}

pub(crate) struct TicketHandler;

#[async_trait]
impl DocumentHandler for TicketHandler {
    fn meta(&self) -> DocTypeMeta {
        let dec = |name: &str, label: &str| {
            FieldMeta::new(name, label, FieldType::Decimal)
                .quantity()
                .scale(4)
                .unit_in("weight_uom")
                .readonly()
        };
        DocTypeMeta {
            name: SCALE_TICKET.into(),
            module: String::new(),
            label: "Scale ticket".into(),
            number_prefix: "WT".into(),
            fields: vec![
                FieldMeta::new(
                    "direction",
                    "Direction",
                    FieldType::options(&["in", "out", "transfer"]),
                )
                .required()
                .immutable()
                .help(
                    "Goods coming in (from a vendor), going out (to a customer), or moving \
                       between the company's own places.",
                ),
                FieldMeta::new("scale_id", "Scale", FieldType::link("scale"))
                    .required()
                    .immutable()
                    .help("The scale of the first weighing."),
                FieldMeta::new("vehicle_id", "Vehicle", FieldType::link("vehicle")),
                FieldMeta::new(
                    "party_entity",
                    "Party kind",
                    FieldType::options(&["customer", "vendor"]),
                )
                .help("What the party is; vendor in and customer out when left out."),
                FieldMeta::new(
                    "party_id",
                    "Party",
                    FieldType::EntityLink {
                        entity_field: "party_entity".into(),
                    },
                )
                .help("Who the goods come from or go to."),
                FieldMeta::new("item_id", "Item", FieldType::link("item")),
                FieldMeta::new("warehouse_id", "Warehouse", FieldType::link("warehouse"))
                    .help("Where the goods are taken from or put."),
                FieldMeta::new("weight_uom", "Weight unit", FieldType::Text)
                    .readonly()
                    .help("The unit of its weights: its first scale's."),
                dec("gross", "Gross"),
                FieldMeta::new("gross_at", "Gross weighed", FieldType::Timestamp).readonly(),
                FieldMeta::new("gross_scale_id", "Gross scale", FieldType::link("scale"))
                    .readonly(),
                FieldMeta::new("gross_source", "Gross from", FieldType::Text)
                    .readonly()
                    .help("weighed (on a scale) or entered (typed by a person)."),
                dec("tare", "Tare"),
                FieldMeta::new("tare_at", "Tare weighed", FieldType::Timestamp).readonly(),
                FieldMeta::new("tare_scale_id", "Tare scale", FieldType::link("scale")).readonly(),
                FieldMeta::new("tare_source", "Tare from", FieldType::Text)
                    .readonly()
                    .help("weighed, stored (the vehicle's stored tare) or entered."),
                dec("net", "Net"),
                FieldMeta::new("reference", "Reference", FieldType::Text)
                    .help("A reference written on the ticket: an order, a bill of lading."),
                FieldMeta::new("notes", "Notes", FieldType::Text),
                FieldMeta::new("source_system", "Source system", FieldType::Text)
                    .readonly()
                    .help("The system the ticket came from (the scale's software)."),
                FieldMeta::new("external_id", "Source id", FieldType::Text)
                    .readonly()
                    .help("Its id in that system."),
                FieldMeta::new("corrects_id", "Corrects", FieldType::document(SCALE_TICKET))
                    .readonly(),
                FieldMeta::new("void_reason", "Why voided", FieldType::Text).readonly(),
                FieldMeta::new("voided_at", "Voided", FieldType::Timestamp).readonly(),
            ],
            collections: vec![CollectionMeta {
                name: "readings".into(),
                label: "Readings".into(),
                fields: vec![
                    FieldMeta::line_id(),
                    FieldMeta::line_no(),
                    FieldMeta::new("attribute", "Attribute", FieldType::Text)
                        .required()
                        .help("The attribute's key: lower case, digits and _."),
                    FieldMeta::new("value", "Value", FieldType::Decimal)
                        .rate(6)
                        .help("The value measured, when a number."),
                    FieldMeta::new("text_value", "Text", FieldType::Text)
                        .help("The value measured, when a text (a grade)."),
                    FieldMeta::new("uom", "Unit", FieldType::Text),
                ],
            }],
            states: vec![
                StateMeta::editable(OPEN, "Open"),
                StateMeta::locked(COMPLETE, "Complete"),
                StateMeta::locked(VOIDED, "Voided"),
            ],
            initial_state: OPEN.into(),
            transitions: [(OPEN, COMPLETE), (OPEN, VOIDED), (COMPLETE, VOIDED)]
                .iter()
                .map(|(a, b)| ((*a).into(), (*b).into()))
                .collect(),
            summary: vec![
                FieldMeta::new("direction", "Direction", FieldType::Text).readonly(),
                FieldMeta::new("party_id", "Party", FieldType::Uuid).readonly(),
                FieldMeta::new("item_id", "Item", FieldType::link("item")).readonly(),
                FieldMeta::new("net", "Net", FieldType::Decimal)
                    .quantity()
                    .scale(4)
                    .readonly(),
                FieldMeta::new("weight_uom", "Weight unit", FieldType::Text).readonly(),
            ],
            summary_version: 1,
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "scale ticket body")?;
        if !["in", "out", "transfer"].contains(&body.direction.as_str()) {
            return Err(Error::field("direction", "is in, out or transfer"));
        }
        let stored: Option<(String, Uuid)> = sqlx::query_as(
            "SELECT direction, scale_id FROM weighing_ticket WHERE document_id = $1",
        )
        .bind(doc.id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if let Some((direction, scale)) = &stored {
            if *direction != body.direction {
                return Err(Error::field("direction", "cannot change"));
            }
            if *scale != body.scale_id {
                return Err(Error::field("scale_id", "cannot change"));
            }
        }
        let scale = match &stored {
            Some(_) => None,
            None => {
                Some(scale_of(&mut *ctx.conn, doc.company_id, body.scale_id, "scale_id").await?)
            }
        };
        if let Some(vehicle) = body.vehicle_id {
            vehicle_of(&mut *ctx.conn, doc.company_id, vehicle).await?;
        }
        let entity = party_entity(body.party_id, body.party_entity.clone(), &body.direction)?;
        if body.party_id.is_some() && entity.is_none() {
            return Err(Error::field(
                "party_entity",
                "names what the party is: customer or vendor",
            ));
        }
        check_readings(&body.readings)?;
        sqlx::query(
            "INSERT INTO weighing_ticket (document_id, company_id, direction, scale_id, vehicle_id,
                 party_entity, party_id, item_id, warehouse_id, weight_uom, reference, notes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (document_id) DO UPDATE SET
                vehicle_id = EXCLUDED.vehicle_id, party_entity = EXCLUDED.party_entity,
                party_id = EXCLUDED.party_id, item_id = EXCLUDED.item_id,
                warehouse_id = EXCLUDED.warehouse_id, reference = EXCLUDED.reference,
                notes = EXCLUDED.notes",
        )
        .bind(doc.id)
        .bind(doc.company_id)
        .bind(&body.direction)
        .bind(body.scale_id)
        .bind(body.vehicle_id)
        .bind(entity)
        .bind(body.party_id)
        .bind(body.item_id)
        .bind(body.warehouse_id)
        .bind(scale.map(|s| s.weight_uom).unwrap_or_default())
        .bind(text(body.reference, "reference", 200)?)
        .bind(text(body.notes, "notes", 4000)?)
        .execute(&mut *ctx.conn)
        .await?;
        save_readings(&mut *ctx.conn, doc.id, &body.readings).await
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let Ok(t) = row(conn, doc.id).await else {
            return Ok(json!({ "readings": [] }));
        };
        let readings = readings(conn, doc.id).await?;
        Ok(json!({
            "direction": t.direction,
            "scale_id": t.scale_id,
            "vehicle_id": t.vehicle_id,
            "party_entity": t.party_entity,
            "party_id": t.party_id,
            "item_id": t.item_id,
            "warehouse_id": t.warehouse_id,
            "weight_uom": t.weight_uom,
            "gross": t.gross,
            "gross_at": t.gross_at,
            "gross_scale_id": t.gross_scale_id,
            "gross_source": t.gross_source,
            "tare": t.tare,
            "tare_at": t.tare_at,
            "tare_scale_id": t.tare_scale_id,
            "tare_source": t.tare_source,
            "net": t.net,
            "reference": t.reference,
            "notes": t.notes,
            "source_system": t.source_system,
            "external_id": t.external_id,
            "corrects_id": t.corrects_id,
            "void_reason": t.void_reason,
            "voided_at": t.voided_at,
            "readings": readings.iter().enumerate().map(|(n, r)| json!({
                "line_no": n + 1, "attribute": r.attribute, "value": r.value,
                "text_value": r.text_value, "uom": r.uom,
            })).collect::<Vec<_>>(),
        }))
    }

    async fn summary_of(
        &self,
        _conn: &mut PgConnection,
        _doc: &Document,
        body: &Value,
    ) -> Result<Value> {
        Ok(json!({
            "direction": body["direction"],
            "party_id": body["party_id"],
            "item_id": body["item_id"],
            "net": body["net"],
            "weight_uom": body["weight_uom"],
        }))
    }
}
