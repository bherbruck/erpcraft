//! The `load` document: one trip of one vehicle, with its stops, the
//! shipments it carries at each, and how full it is; and its tender to a
//! carrier, as states of the load (tendered, accepted, rejected) with each
//! offer kept in `shipping_tender`.
//!
//! A load is planned (editable), tendered to a carrier (locked), accepted
//! or rejected by it (rejected is editable again, to change the carrier or
//! the load), re-tendered when it changes after acceptance (the accepted
//! tender is superseded), dispatched (its shipments ship) and completed.
//! A load the company drives itself, or one the customer picks up, is
//! dispatched without a tender.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::document::{self, Document, DocumentHandler, DocumentView};
use erpcraft_kernel::{
    CollectionMeta, Command, CommandSpec, Ctx, Decimal, DocTypeMeta, Error, FieldMeta, FieldType,
    JsonSchema, PgConnection, Result, StateMeta, Uuid, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::common::{Account, IdInput, account, account_of};
use crate::events;
use crate::flow::{self, TrackEvent};
use crate::shipment::{BOOKED, DRAFT, SHIPMENT};

pub(crate) const LOAD: &str = "load";

pub(crate) const PLANNING: &str = "planning";
pub(crate) const TENDERED: &str = "tendered";
pub(crate) const ACCEPTED: &str = "accepted";
pub(crate) const REJECTED: &str = "rejected";
pub(crate) const DISPATCHED: &str = "dispatched";
pub(crate) const COMPLETED: &str = "completed";
pub(crate) const CANCELLED: &str = "cancelled";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    carrier_account_id: Option<Uuid>,
    vehicle_type_id: Option<Uuid>,
    planned_date: Option<NaiveDate>,
    dock: Option<String>,
    trailer_number: Option<String>,
    seal_number: Option<String>,
    temperature_min: Option<Decimal>,
    temperature_max: Option<Decimal>,
    notes: Option<String>,
    #[serde(default)]
    stops: Vec<StopInput>,
    #[serde(default)]
    shipments: Vec<ShipmentInput>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StopInput {
    id: Option<Uuid>,
    stop_no: i32,
    kind: Option<String>,
    party_id: Option<Uuid>,
    party_entity: Option<String>,
    address: Option<String>,
    appointment_from: Option<DateTime<Utc>>,
    appointment_to: Option<DateTime<Utc>>,
    reference: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ShipmentInput {
    id: Option<Uuid>,
    shipment_id: Uuid,
    stop_no: i32,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Header {
    pub carrier_account_id: Option<Uuid>,
    pub vehicle_type_id: Option<Uuid>,
    pub planned_date: Option<NaiveDate>,
    pub dock: Option<String>,
    pub trailer_number: Option<String>,
    pub seal_number: Option<String>,
    pub temperature_min: Option<Decimal>,
    pub temperature_max: Option<Decimal>,
    pub rate: Option<Decimal>,
    pub currency: Option<String>,
    pub carrier_reference: Option<String>,
    pub dispatched_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub notes: Option<String>,
}

pub(crate) async fn header(conn: &mut PgConnection, id: Uuid) -> Result<Header> {
    sqlx::query_as(
        "SELECT carrier_account_id, vehicle_type_id, planned_date, dock, trailer_number,
                seal_number, temperature_min, temperature_max, rate, currency,
                carrier_reference, dispatched_at, completed_at, notes
         FROM shipping_load WHERE document_id = $1",
    )
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| Error::not_found(LOAD))
}

#[derive(Debug, Clone, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Stop {
    pub id: Uuid,
    pub stop_no: i32,
    pub kind: String,
    pub party_id: Option<Uuid>,
    pub party_entity: Option<String>,
    pub address: Option<String>,
    pub appointment_from: Option<DateTime<Utc>>,
    pub appointment_to: Option<DateTime<Utc>>,
    pub reference: Option<String>,
    pub arrived_at: Option<DateTime<Utc>>,
    pub departed_at: Option<DateTime<Utc>>,
}

pub(crate) async fn stops(conn: &mut PgConnection, id: Uuid) -> Result<Vec<Stop>> {
    Ok(sqlx::query_as(
        "SELECT id, stop_no, kind, party_id, party_entity, address, appointment_from,
                appointment_to,
                reference, arrived_at, departed_at
         FROM shipping_load_stop WHERE document_id = $1 ORDER BY stop_no",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

/// The shipments on a load: (row id, shipment, stop).
pub(crate) async fn on_load(conn: &mut PgConnection, id: Uuid) -> Result<Vec<(Uuid, Uuid, i32)>> {
    Ok(sqlx::query_as(
        "SELECT id, shipment_id, stop_no FROM shipping_load_shipment
         WHERE document_id = $1 ORDER BY line_no",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?)
}

pub(crate) struct LoadHandler;

#[async_trait]
impl DocumentHandler for LoadHandler {
    fn meta(&self) -> DocTypeMeta {
        let dec = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::Decimal);
        let ts = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::Timestamp);
        DocTypeMeta {
            name: LOAD.into(),
            module: String::new(),
            label: "Load".into(),
            number_prefix: "LD".into(),
            fields: vec![
                FieldMeta::new(
                    "carrier_account_id",
                    "Carrier",
                    FieldType::link("carrier_account"),
                ),
                FieldMeta::new(
                    "vehicle_type_id",
                    "Vehicle type",
                    FieldType::link("vehicle_type"),
                )
                .help("What it travels in: how many floor positions, how much weight and volume."),
                FieldMeta::new("planned_date", "Planned", FieldType::Date),
                FieldMeta::new("dock", "Dock", FieldType::Text)
                    .help("The dock door it is loaded at: the station that scans goods onto it."),
                FieldMeta::new("trailer_number", "Trailer", FieldType::Text),
                FieldMeta::new("seal_number", "Seal", FieldType::Text),
                dec("temperature_min", "Lowest temperature")
                    .quantity()
                    .scale(3),
                dec("temperature_max", "Highest temperature")
                    .quantity()
                    .scale(3),
                dec("rate", "Rate")
                    .money()
                    .readonly()
                    .help("What the carrier accepted it for."),
                FieldMeta::new("currency", "Currency", FieldType::Text).readonly(),
                FieldMeta::new("carrier_reference", "Carrier reference", FieldType::Text)
                    .readonly(),
                ts("dispatched_at", "Dispatched").readonly(),
                ts("completed_at", "Completed").readonly(),
                FieldMeta::new("notes", "Notes", FieldType::Text),
            ],
            collections: vec![
                CollectionMeta {
                    name: "stops".into(),
                    label: "Stops".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new("stop_no", "Stop", FieldType::Int).required(),
                        FieldMeta::new("kind", "Kind", FieldType::options(&["delivery", "pickup"])),
                        FieldMeta::new(
                            "party_entity",
                            "Party kind",
                            FieldType::options(&["customer", "vendor"]),
                        )
                        .help("What the party is; customer at a delivery, vendor at a pickup."),
                        FieldMeta::new(
                            "party_id",
                            "Party",
                            FieldType::EntityLink {
                                entity_field: "party_entity".into(),
                            },
                        )
                        .help("Who is at the stop."),
                        FieldMeta::new("address", "Address", FieldType::Text),
                        ts("appointment_from", "Appointment from"),
                        ts("appointment_to", "Appointment to"),
                        FieldMeta::new("reference", "Reference", FieldType::Text)
                            .help("The appointment's confirmation, the receiver's reference."),
                        ts("arrived_at", "Arrived").readonly(),
                        ts("departed_at", "Departed").readonly(),
                    ],
                },
                CollectionMeta {
                    name: "shipments".into(),
                    label: "Shipments".into(),
                    fields: vec![
                        FieldMeta::line_id(),
                        FieldMeta::line_no(),
                        FieldMeta::new(
                            "shipment_id",
                            "Shipment",
                            FieldType::document_in(SHIPMENT, &[DRAFT, BOOKED]),
                        )
                        .required(),
                        FieldMeta::new("stop_no", "Stop", FieldType::Int).required(),
                    ],
                },
            ],
            states: vec![
                StateMeta::editable(PLANNING, "Planning"),
                StateMeta::locked(TENDERED, "Tendered"),
                StateMeta::locked(ACCEPTED, "Accepted"),
                StateMeta::editable(REJECTED, "Rejected"),
                StateMeta::locked(DISPATCHED, "Dispatched"),
                StateMeta::locked(COMPLETED, "Completed"),
                StateMeta::locked(CANCELLED, "Cancelled").unnumbered(),
            ],
            initial_state: PLANNING.into(),
            transitions: [
                (PLANNING, TENDERED),
                (REJECTED, TENDERED),
                (ACCEPTED, TENDERED),
                (TENDERED, ACCEPTED),
                (TENDERED, REJECTED),
                (TENDERED, PLANNING),
                (ACCEPTED, PLANNING),
                (PLANNING, DISPATCHED),
                (ACCEPTED, DISPATCHED),
                (DISPATCHED, COMPLETED),
                (PLANNING, CANCELLED),
                (REJECTED, CANCELLED),
                (TENDERED, CANCELLED),
                (ACCEPTED, CANCELLED),
            ]
            .iter()
            .map(|(a, b)| ((*a).into(), (*b).into()))
            .collect(),
            summary: vec![
                FieldMeta::new("planned_date", "Planned", FieldType::Date).readonly(),
                FieldMeta::new("stops", "Stops", FieldType::Int).readonly(),
                FieldMeta::new("shipments", "Shipments", FieldType::Int).readonly(),
            ],
            summary_version: 1,
            ..DocTypeMeta::default()
        }
    }

    async fn save_body(&self, ctx: &mut Ctx<'_>, doc: &Document, body: &Value) -> Result<()> {
        let body: Body = erpcraft_kernel::input::parse(body.clone(), "load body")?;
        if let Some(account) = body.carrier_account_id {
            account_of(
                &mut *ctx.conn,
                doc.company_id,
                account,
                "carrier_account_id",
            )
            .await?;
        }
        if let Some(vehicle) = body.vehicle_type_id {
            let ok: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM shipping_vehicle_type
                 WHERE id = $1 AND company_id = $2)",
            )
            .bind(vehicle)
            .bind(doc.company_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            if !ok {
                return Err(Error::field(
                    "vehicle_type_id",
                    "is not a vehicle type of this company",
                ));
            }
        }
        if let (Some(lo), Some(hi)) = (body.temperature_min, body.temperature_max)
            && lo > hi
        {
            return Err(Error::field(
                "temperature_max",
                "is below the lowest temperature",
            ));
        }
        let mut numbers = BTreeSet::new();
        for (n, stop) in body.stops.iter().enumerate() {
            if stop.stop_no <= 0 || !numbers.insert(stop.stop_no) {
                return Err(
                    Error::field("stop_no", "is a number above zero, once per load")
                        .with_line("stops", n + 1),
                );
            }
            if let Some(kind) = &stop.kind
                && !["delivery", "pickup"].contains(&kind.as_str())
            {
                return Err(Error::field("kind", "is delivery or pickup").with_line("stops", n + 1));
            }
            if let (Some(a), Some(b)) = (stop.appointment_from, stop.appointment_to)
                && a > b
            {
                return Err(
                    Error::field("appointment_to", "is before the appointment starts")
                        .with_line("stops", n + 1),
                );
            }
        }
        let mut seen = BTreeSet::new();
        for (n, s) in body.shipments.iter().enumerate() {
            if !numbers.contains(&s.stop_no) {
                return Err(Error::field("stop_no", "names no stop of the load")
                    .with_line("shipments", n + 1));
            }
            if !seen.insert(s.shipment_id) {
                return Err(Error::field("shipment_id", "is on the load once")
                    .with_line("shipments", n + 1));
            }
            let row: Option<(Uuid, String, Option<Uuid>)> = sqlx::query_as(
                "SELECT d.company_id, d.status, s.load_id FROM document d
                 JOIN shipping_shipment s ON s.document_id = d.id
                 WHERE d.id = $1",
            )
            .bind(s.shipment_id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            match row {
                Some((company, status, on))
                    if company == doc.company_id
                        && [DRAFT, BOOKED].contains(&status.as_str())
                        && on.is_none_or(|l| l == doc.id) => {}
                Some((company, _, Some(_))) if company == doc.company_id => {
                    return Err(Error::field("shipment_id", "is on another load")
                        .with_line("shipments", n + 1));
                }
                Some((company, status, _)) if company == doc.company_id => {
                    return Err(Error::field(
                        "shipment_id",
                        format!("is {status}: only a shipment that has not left goes on a load"),
                    )
                    .with_line("shipments", n + 1));
                }
                _ => {
                    return Err(
                        Error::field("shipment_id", "is not a shipment of this company")
                            .with_line("shipments", n + 1),
                    );
                }
            }
        }
        sqlx::query(
            "INSERT INTO shipping_load (document_id, carrier_account_id, vehicle_type_id,
                 planned_date, dock, trailer_number, seal_number, temperature_min,
                 temperature_max, notes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (document_id) DO UPDATE SET
                carrier_account_id = EXCLUDED.carrier_account_id,
                vehicle_type_id = EXCLUDED.vehicle_type_id,
                planned_date = EXCLUDED.planned_date, dock = EXCLUDED.dock,
                trailer_number = EXCLUDED.trailer_number, seal_number = EXCLUDED.seal_number,
                temperature_min = EXCLUDED.temperature_min,
                temperature_max = EXCLUDED.temperature_max, notes = EXCLUDED.notes",
        )
        .bind(doc.id)
        .bind(body.carrier_account_id)
        .bind(body.vehicle_type_id)
        .bind(body.planned_date)
        .bind(
            body.dock
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty()),
        )
        .bind(&body.trailer_number)
        .bind(&body.seal_number)
        .bind(body.temperature_min)
        .bind(body.temperature_max)
        .bind(&body.notes)
        .execute(&mut *ctx.conn)
        .await?;
        let stop_ids = document::line_ids(
            &mut *ctx.conn,
            "shipping_load_stop",
            doc.id,
            body.stops.iter().map(|s| s.id),
        )
        .await?;
        let row_ids = document::line_ids(
            &mut *ctx.conn,
            "shipping_load_shipment",
            doc.id,
            body.shipments.iter().map(|s| s.id),
        )
        .await?;
        let before: BTreeMap<i32, Stop> = stops(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .map(|s| (s.stop_no, s))
            .collect();
        sqlx::query(
            "UPDATE shipping_shipment SET load_id = NULL, stop_no = NULL WHERE load_id = $1",
        )
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
        for table in ["shipping_load_shipment", "shipping_load_stop"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE document_id = $1"))
                .bind(doc.id)
                .execute(&mut *ctx.conn)
                .await?;
        }
        for (stop, id) in body.stops.iter().zip(&stop_ids) {
            let old = before.get(&stop.stop_no);
            sqlx::query(
                "INSERT INTO shipping_load_stop (id, document_id, stop_no, kind, party_id, address,
                     appointment_from, appointment_to, reference, arrived_at, departed_at,
                     party_entity)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            )
            .bind(id)
            .bind(doc.id)
            .bind(stop.stop_no)
            .bind(stop.kind.as_deref().unwrap_or("delivery"))
            .bind(stop.party_id)
            .bind(&stop.address)
            .bind(stop.appointment_from)
            .bind(stop.appointment_to)
            .bind(&stop.reference)
            .bind(old.and_then(|o| o.arrived_at))
            .bind(old.and_then(|o| o.departed_at))
            .bind(crate::shipment::party_entity(
                stop.party_id,
                stop.party_entity.clone(),
                stop.kind.as_deref().unwrap_or("delivery"),
            )?)
            .execute(&mut *ctx.conn)
            .await?;
        }
        for (n, (s, id)) in body.shipments.iter().zip(&row_ids).enumerate() {
            sqlx::query(
                "INSERT INTO shipping_load_shipment (id, document_id, line_no, shipment_id, stop_no)
                 VALUES ($1, $2, $3, $4, $5)",
            )
            .bind(id)
            .bind(doc.id)
            .bind(n as i32 + 1)
            .bind(s.shipment_id)
            .bind(s.stop_no)
            .execute(&mut *ctx.conn)
            .await?;
            sqlx::query(
                "UPDATE shipping_shipment SET load_id = $2, stop_no = $3 WHERE document_id = $1",
            )
            .bind(s.shipment_id)
            .bind(doc.id)
            .bind(s.stop_no)
            .execute(&mut *ctx.conn)
            .await?;
        }
        Ok(())
    }

    async fn load_body(&self, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
        let Ok(h) = header(conn, doc.id).await else {
            return Ok(json!({ "stops": [], "shipments": [] }));
        };
        let stops = stops(conn, doc.id).await?;
        let shipments = on_load(conn, doc.id).await?;
        Ok(json!({
            "carrier_account_id": h.carrier_account_id,
            "vehicle_type_id": h.vehicle_type_id,
            "planned_date": h.planned_date,
            "dock": h.dock,
            "trailer_number": h.trailer_number,
            "seal_number": h.seal_number,
            "temperature_min": h.temperature_min,
            "temperature_max": h.temperature_max,
            "rate": h.rate,
            "currency": h.currency,
            "carrier_reference": h.carrier_reference,
            "dispatched_at": h.dispatched_at,
            "completed_at": h.completed_at,
            "notes": h.notes,
            "stops": stops.iter().enumerate().map(|(n, s)| {
                let mut row = serde_json::to_value(s).unwrap_or_default();
                row["line_no"] = json!(n + 1);
                row
            }).collect::<Vec<_>>(),
            "shipments": shipments.iter().enumerate().map(|(n, (id, s, stop))| json!({
                "id": id, "line_no": n + 1, "shipment_id": s, "stop_no": stop,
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
            "planned_date": body["planned_date"],
            "stops": document::body::lines(body, "stops").len(),
            "shipments": document::body::lines(body, "shipments").len(),
        }))
    }
}

// ------------------------------------------------------------------- fill

/// Figures of how full a load is.
#[derive(Debug, Default, Clone, Serialize, JsonSchema)]
pub struct Figures {
    pub floor_positions: Decimal,
    pub weight: Decimal,
    pub volume: Decimal,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct StopFill {
    pub stop_no: i32,
    pub shipments: usize,
    pub used: Figures,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Fill {
    pub load_id: Uuid,
    /// The vehicle type's code; none when the load names none.
    pub vehicle_type: Option<String>,
    pub used: Figures,
    /// What the vehicle takes; a figure it does not say is null.
    pub capacity: Option<Capacity>,
    /// Each figure as a percent of the vehicle's.
    pub percent: BTreeMap<String, Decimal>,
    /// What is over the vehicle's: floor_positions, weight or volume.
    pub over: Vec<String>,
    /// Shipments counted from their planned figures, not packed yet.
    pub estimated: Vec<Uuid>,
    pub by_stop: Vec<StopFill>,
    pub weight_uom: String,
    pub volume_uom: String,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Capacity {
    pub floor_positions: Option<Decimal>,
    pub weight: Option<Decimal>,
    pub volume: Option<Decimal>,
}

/// Kilograms in one unit of weight; none for a unit not known.
fn kg_per(unit: &str) -> Option<Decimal> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "kg" => Decimal::ONE,
        "g" => Decimal::new(1, 3),
        "t" => Decimal::new(1000, 0),
        "lb" => Decimal::new(45359237, 8),
        "oz" => Decimal::new(28349523125, 12),
        _ => return None,
    })
}

/// Metres in one unit of length.
fn m_per(unit: &str) -> Option<Decimal> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "m" => Decimal::ONE,
        "cm" => Decimal::new(1, 2),
        "mm" => Decimal::new(1, 3),
        "in" => Decimal::new(254, 4),
        "ft" => Decimal::new(3048, 4),
        _ => return None,
    })
}

/// Cubic metres in one unit of volume.
fn m3_per(unit: &str) -> Option<Decimal> {
    Some(match unit.to_ascii_lowercase().as_str() {
        "m3" => Decimal::ONE,
        "l" => Decimal::new(1, 3),
        "ft3" => Decimal::new(28316846592, 12),
        _ => return None,
    })
}

/// `value` in `from` as `to`, through `per`; as it is when either unit
/// is not known.
fn convert(value: Decimal, from: &str, to: &str, per: fn(&str) -> Option<Decimal>) -> Decimal {
    match (per(from), per(to)) {
        (Some(a), Some(b)) if !b.is_zero() => value * a / b,
        _ => value,
    }
}

#[derive(sqlx::FromRow)]
struct PackageFill {
    shipment_id: Uuid,
    weight: Option<Decimal>,
    weight_uom: Option<String>,
    length: Option<Decimal>,
    width: Option<Decimal>,
    height: Option<Decimal>,
    dim_uom: Option<String>,
    floor_positions: Option<Decimal>,
    stack_limit: Option<i32>,
}

/// How full a load is: the floor positions its packages take (stacked as
/// high as their type lets them), their weight and their volume, against
/// what its vehicle takes. A shipment not packed yet counts by its
/// planned figures.
pub(crate) async fn fill(conn: &mut PgConnection, id: Uuid) -> Result<Fill> {
    let h = header(conn, id).await?;
    #[derive(sqlx::FromRow)]
    struct Vehicle {
        code: String,
        floor_positions: Option<Decimal>,
        max_weight: Option<Decimal>,
        max_volume: Option<Decimal>,
        weight_uom: String,
        volume_uom: String,
    }
    let vehicle: Option<Vehicle> = match h.vehicle_type_id {
        Some(v) => {
            sqlx::query_as(
                "SELECT code, floor_positions, max_weight, max_volume, weight_uom, volume_uom
             FROM shipping_vehicle_type WHERE id = $1",
            )
            .bind(v)
            .fetch_optional(&mut *conn)
            .await?
        }
        None => None,
    };
    let weight_uom = vehicle
        .as_ref()
        .map_or("kg", |v| v.weight_uom.as_str())
        .to_owned();
    let volume_uom = vehicle
        .as_ref()
        .map_or("m3", |v| v.volume_uom.as_str())
        .to_owned();
    let shipments = on_load(conn, id).await?;
    let ids: Vec<Uuid> = shipments.iter().map(|(_, s, _)| *s).collect();
    let packages: Vec<PackageFill> = sqlx::query_as(
        "SELECT p.document_id AS shipment_id,
                COALESCE(p.weight, t.tare_weight) AS weight,
                COALESCE(p.weight_uom, t.weight_uom) AS weight_uom,
                COALESCE(p.length, t.length) AS length, COALESCE(p.width, t.width) AS width,
                COALESCE(p.height, t.height) AS height,
                COALESCE(p.dim_uom, t.dim_uom) AS dim_uom,
                COALESCE(p.floor_positions, t.floor_positions) AS floor_positions,
                COALESCE(p.stack_limit, t.stack_limit) AS stack_limit
         FROM shipping_package p
         LEFT JOIN shipping_package_type t ON t.id = p.package_type_id
         WHERE p.document_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    type Planned = (Uuid, Option<Decimal>, Option<Decimal>, Option<Decimal>);
    let planned: Vec<Planned> = sqlx::query_as(
        "SELECT document_id, planned_positions, planned_weight, planned_volume
         FROM shipping_shipment WHERE document_id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *conn)
    .await?;
    let stop_of: BTreeMap<Uuid, i32> = shipments.iter().map(|(_, s, n)| (*s, *n)).collect();
    // Per stop: packages grouped by how they stand (positions, stack).
    let mut stacks: BTreeMap<i32, BTreeMap<(Decimal, i32), i64>> = BTreeMap::new();
    let mut per_stop: BTreeMap<i32, Figures> = BTreeMap::new();
    let mut counted: BTreeMap<i32, BTreeSet<Uuid>> = BTreeMap::new();
    let packed: BTreeSet<Uuid> = packages.iter().map(|p| p.shipment_id).collect();
    for p in &packages {
        let stop = stop_of.get(&p.shipment_id).copied().unwrap_or(0);
        counted.entry(stop).or_default().insert(p.shipment_id);
        let figures = per_stop.entry(stop).or_default();
        if let Some(w) = p.weight {
            figures.weight += convert(
                w,
                p.weight_uom.as_deref().unwrap_or("kg"),
                &weight_uom,
                kg_per,
            );
        }
        if let (Some(l), Some(w), Some(hh)) = (p.length, p.width, p.height) {
            let unit = p.dim_uom.as_deref().unwrap_or("cm");
            let side = m_per(unit).unwrap_or(Decimal::ONE);
            let m3 = (l * side) * (w * side) * (hh * side);
            figures.volume += convert(m3, "m3", &volume_uom, m3_per);
        }
        let positions = p.floor_positions.unwrap_or_default();
        if positions > Decimal::ZERO {
            *stacks
                .entry(stop)
                .or_default()
                .entry((positions, p.stack_limit.unwrap_or(1).max(1)))
                .or_default() += 1;
        }
    }
    for (stop, groups) in &stacks {
        let figures = per_stop.entry(*stop).or_default();
        for ((positions, stack), count) in groups {
            let piles = (count + *stack as i64 - 1) / *stack as i64;
            figures.floor_positions += *positions * Decimal::from(piles);
        }
    }
    let mut estimated = vec![];
    for (shipment, pos, weight, volume) in planned {
        if packed.contains(&shipment) {
            continue;
        }
        let stop = stop_of.get(&shipment).copied().unwrap_or(0);
        counted.entry(stop).or_default().insert(shipment);
        estimated.push(shipment);
        let figures = per_stop.entry(stop).or_default();
        figures.floor_positions += pos.unwrap_or_default();
        figures.weight += weight.unwrap_or_default();
        figures.volume += volume.unwrap_or_default();
    }
    let mut used = Figures::default();
    for f in per_stop.values() {
        used.floor_positions += f.floor_positions;
        used.weight += f.weight;
        used.volume += f.volume;
    }
    let mut percent = BTreeMap::new();
    let mut over = vec![];
    let capacity = vehicle.as_ref().map(|v| Capacity {
        floor_positions: v.floor_positions,
        weight: v.max_weight,
        volume: v.max_volume,
    });
    if let Some(c) = &capacity {
        for (name, value, cap) in [
            ("floor_positions", used.floor_positions, c.floor_positions),
            ("weight", used.weight, c.weight),
            ("volume", used.volume, c.volume),
        ] {
            if let Some(cap) = cap.filter(|c| !c.is_zero()) {
                percent.insert(
                    name.to_owned(),
                    (value * Decimal::ONE_HUNDRED / cap).round_dp(1),
                );
                if value > cap {
                    over.push(name.to_owned());
                }
            }
        }
    }
    let round = |f: &Figures| Figures {
        floor_positions: f.floor_positions.round_dp(3).normalize(),
        weight: f.weight.round_dp(3).normalize(),
        volume: f.volume.round_dp(3).normalize(),
    };
    Ok(Fill {
        load_id: id,
        vehicle_type: vehicle.map(|v| v.code),
        used: round(&used),
        capacity,
        percent,
        over,
        estimated,
        by_stop: per_stop
            .iter()
            .map(|(stop, f)| StopFill {
                stop_no: *stop,
                shipments: counted.get(stop).map_or(0, BTreeSet::len),
                used: round(f),
            })
            .collect(),
        weight_uom,
        volume_uom,
    })
}

pub struct LoadFill;

#[async_trait]
impl Command for LoadFill {
    type Input = IdInput;
    type Output = Fill;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "load.fill",
            "How full a load is: the floor positions its packages take (stacked as high as \
             each package type allows), their weight and their volume, per stop and in all, \
             against what its vehicle type takes, with what is over. A shipment not packed yet \
             counts by its planned figures. Takes load:read.",
        )
        .label("Fill")
        .resource(LOAD)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Fill> {
        let doc = document::header(ctx, LOAD, input.id).await?;
        fill(&mut *ctx.conn, doc.id).await
    }
}

// ----------------------------------------------------------------- tender

async fn lock(ctx: &mut Ctx<'_>, id: Uuid, action: &str) -> Result<Document> {
    document::lock(ctx, LOAD, id, action).await
}

fn refuse(doc: &Document, what: &str) -> Error {
    Error::state(format!("a load that is {} cannot be {what}", doc.status))
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct TenderRow {
    pub id: Uuid,
    pub carrier_account_id: Uuid,
    pub status: String,
    pub rate: Option<Decimal>,
    pub currency: Option<String>,
    pub respond_by: Option<DateTime<Utc>>,
    pub channel: String,
    pub reason: Option<String>,
}

async fn live_tender(ctx: &mut Ctx<'_>, load: Uuid) -> Result<Option<TenderRow>> {
    Ok(sqlx::query_as(
        "SELECT id, carrier_account_id, status, rate, currency, respond_by, channel, reason
         FROM shipping_tender WHERE load_id = $1 AND status IN ('sent', 'accepted')",
    )
    .bind(load)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

async fn publish_tender(
    ctx: &mut Ctx<'_>,
    topic: &str,
    doc: &Document,
    tender: &TenderRow,
    account: Option<&Account>,
) -> Result<()> {
    let payload = events::Tender {
        company_id: doc.company_id,
        load_id: doc.id,
        number: doc.number.clone(),
        tender_id: tender.id,
        carrier_account_id: tender.carrier_account_id,
        carrier_code: account.and_then(|a| a.carrier_code.clone()),
        status: tender.status.clone(),
        channel: tender.channel.clone(),
        rate: tender.rate,
        currency: tender.currency.clone(),
        reason: tender.reason.clone(),
        respond_by: tender.respond_by,
    };
    ctx.publish(
        topic,
        serde_json::to_value(payload).map_err(Error::internal)?,
    )
    .await
}

/// End the live tender of a load, if it has one, as `status`.
async fn end_tender(ctx: &mut Ctx<'_>, doc: &Document, status: &str) -> Result<()> {
    if let Some(mut tender) = live_tender(ctx, doc.id).await? {
        sqlx::query("UPDATE shipping_tender SET status = $2 WHERE id = $1")
            .bind(tender.id)
            .bind(status)
            .execute(&mut *ctx.conn)
            .await?;
        tender.status = status.to_owned();
        let account = account(&mut *ctx.conn, tender.carrier_account_id).await?;
        publish_tender(
            ctx,
            events::TENDER_WITHDRAWN,
            doc,
            &tender,
            account.as_ref(),
        )
        .await?;
    }
    Ok(())
}

async fn over_capacity(ctx: &mut Ctx<'_>, doc: &Document, allow: bool) -> Result<()> {
    let fill = fill(&mut *ctx.conn, doc.id).await?;
    if fill.over.is_empty() {
        return Ok(());
    }
    if !allow {
        return Err(Error::validation(format!(
            "the load is over what its vehicle takes ({}): see load.fill, or say allow_over",
            fill.over.join(", ")
        )));
    }
    let payload = events::OverCapacity {
        company_id: doc.company_id,
        load_id: doc.id,
        number: doc.number.clone(),
        over: fill.over,
    };
    ctx.publish(
        events::LOAD_OVER_CAPACITY,
        serde_json::to_value(payload).map_err(Error::internal)?,
    )
    .await
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TenderInput {
    /// The load.
    id: Uuid,
    /// The carrier account; the load's when omitted.
    carrier_account_id: Option<Uuid>,
    /// The rate offered.
    rate: Option<Decimal>,
    /// The rate's currency.
    currency: Option<String>,
    /// When the carrier must answer by.
    respond_by: Option<DateTime<Utc>>,
    /// Tender it although it is over what its vehicle takes.
    #[serde(default)]
    allow_over: bool,
}

pub struct Tender;

#[async_trait]
impl Command for Tender {
    type Input = TenderInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.tender",
            "Offer a load to a carrier: the load is tendered. When the carrier account has a \
             tender action on its connection, the tender is sent after commit; otherwise it \
             is kept for a person to send (shipping.tendered, channel manual). A load already \
             accepted is tendered again when it changed (re-tendered): its accepted tender is \
             superseded. Refused when the load is over what its vehicle takes, unless \
             allow_over. Takes load:tender.",
        )
        .label("Tender")
        .permission("load:tender")
        .from_states(&[PLANNING, REJECTED, ACCEPTED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TenderInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "tender").await?;
        if ![PLANNING, REJECTED, ACCEPTED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "tendered"));
        }
        let h = header(&mut *ctx.conn, doc.id).await?;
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
        if on_load(&mut *ctx.conn, doc.id).await?.is_empty() {
            return Err(Error::validation("the load carries no shipment"));
        }
        over_capacity(ctx, &doc, input.allow_over).await?;
        end_tender(ctx, &doc, "superseded").await?;
        let tender = TenderRow {
            id: new_id(),
            carrier_account_id: account.id,
            status: "sent".into(),
            rate: input.rate,
            currency: input.currency.clone(),
            respond_by: input.respond_by,
            channel: if account.action("tender").is_some() {
                "connection".into()
            } else {
                "manual".into()
            },
            reason: None,
        };
        sqlx::query(
            "INSERT INTO shipping_tender (id, company_id, load_id, carrier_account_id, rate,
                 currency, respond_by, channel, sent_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(tender.id)
        .bind(doc.company_id)
        .bind(doc.id)
        .bind(account.id)
        .bind(tender.rate)
        .bind(&tender.currency)
        .bind(tender.respond_by)
        .bind(&tender.channel)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        sqlx::query(
            "UPDATE shipping_load SET carrier_account_id = $2, rate = NULL, currency = NULL,
                 carrier_reference = NULL
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(account.id)
        .execute(&mut *ctx.conn)
        .await?;
        document::transition(ctx, &mut doc, TENDERED).await?;
        publish_tender(ctx, events::TENDERED, &doc, &tender, Some(&account)).await?;
        document::view(ctx, doc).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RespondInput {
    /// The load.
    id: Uuid,
    /// The tender answered: the load's live one (load.tenders lists it).
    /// An answer to a tender withdrawn or superseded since is refused.
    tender_id: Uuid,
    /// The carrier took it (true) or turned it down (false).
    accepted: bool,
    /// The carrier's reference for it.
    carrier_reference: Option<String>,
    /// The rate it was accepted for, when it differs from the offer.
    rate: Option<Decimal>,
    /// The rate's currency.
    currency: Option<String>,
    /// Why it was turned down.
    reason: Option<String>,
}

pub struct Respond;

#[async_trait]
impl Command for Respond {
    type Input = RespondInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.respond",
            "Keep a carrier's answer to a tender: accepted (the load can be dispatched) or \
             rejected (the load can be changed and tendered again, to this carrier or \
             another). A carrier's connection, its inbound message, or a person who took the \
             answer by phone records it here. Takes load:respond.",
        )
        .label("Carrier's answer")
        .permission("load:respond")
        .from_states(&[TENDERED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RespondInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "respond").await?;
        if doc.status != TENDERED {
            return Err(refuse(&doc, "answered"));
        }
        let mut tender = live_tender(ctx, doc.id)
            .await?
            .filter(|t| t.status == "sent")
            .ok_or_else(|| Error::state("the load has no tender waiting for an answer"))?;
        if tender.id != input.tender_id {
            return Err(Error::field(
                "tender_id",
                "is not the tender waiting for an answer",
            ));
        }
        tender.status = if input.accepted {
            "accepted"
        } else {
            "rejected"
        }
        .into();
        tender.reason = input.reason.clone();
        if input.rate.is_some() {
            tender.rate = input.rate;
            tender.currency = input.currency.clone().or(tender.currency);
        }
        sqlx::query(
            "UPDATE shipping_tender SET status = $2, carrier_reference = $3, rate = $4,
                 currency = $5, reason = $6, responded_by = $7, responded_at = now()
             WHERE id = $1",
        )
        .bind(tender.id)
        .bind(&tender.status)
        .bind(&input.carrier_reference)
        .bind(tender.rate)
        .bind(&tender.currency)
        .bind(&tender.reason)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        if input.accepted {
            sqlx::query(
                "UPDATE shipping_load SET rate = $2, currency = $3, carrier_reference = $4
                 WHERE document_id = $1",
            )
            .bind(doc.id)
            .bind(tender.rate)
            .bind(&tender.currency)
            .bind(&input.carrier_reference)
            .execute(&mut *ctx.conn)
            .await?;
        }
        document::transition(
            ctx,
            &mut doc,
            if input.accepted { ACCEPTED } else { REJECTED },
        )
        .await?;
        let account = account(&mut *ctx.conn, tender.carrier_account_id).await?;
        publish_tender(
            ctx,
            events::TENDER_ANSWERED,
            &doc,
            &tender,
            account.as_ref(),
        )
        .await?;
        document::view(ctx, doc).await
    }
}

pub struct Withdraw;

#[async_trait]
impl Command for Withdraw {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.withdraw",
            "Take a tendered or accepted load back to planning, to change it: its tender is \
             withdrawn and shipping.tender_withdrawn tells whoever tells the carrier. Takes \
             load:tender.",
        )
        .label("Withdraw tender")
        .permission("load:tender")
        .from_states(&[TENDERED, ACCEPTED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "tender").await?;
        if ![TENDERED, ACCEPTED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "withdrawn"));
        }
        end_tender(ctx, &doc, "withdrawn").await?;
        sqlx::query(
            "UPDATE shipping_load SET rate = NULL, currency = NULL, carrier_reference = NULL
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
        document::transition(ctx, &mut doc, PLANNING).await?;
        document::view(ctx, doc).await
    }
}

// --------------------------------------------------------------- dispatch

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchInput {
    /// The load.
    id: Uuid,
    /// The trailer it left in.
    trailer_number: Option<String>,
    /// The seal on the trailer's doors.
    seal_number: Option<String>,
    /// Dispatch it although it is over what its vehicle takes.
    #[serde(default)]
    allow_over: bool,
}

pub struct Dispatch;

#[async_trait]
impl Command for Dispatch {
    type Input = DispatchInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.dispatch",
            "The load left: each of its shipments ships (as shipment.ship: in transit, \
             shipping.shipped, freight by policy) and shipping.load_dispatched is published. \
             A load tendered to a carrier must be accepted first; one the company drives \
             itself or the customer picks up needs no tender. Takes load:dispatch and \
             shipment:ship.",
        )
        .label("Dispatch")
        .permission("load:dispatch")
        .from_states(&[PLANNING, ACCEPTED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DispatchInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "dispatch").await?;
        if ![PLANNING, ACCEPTED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "dispatched"));
        }
        let h = header(&mut *ctx.conn, doc.id).await?;
        if doc.status == PLANNING {
            let mode = match h.carrier_account_id {
                Some(a) => account(&mut *ctx.conn, a).await?.map(|a| a.mode),
                None => None,
            };
            if !matches!(mode.as_deref(), None | Some("own_fleet" | "pickup")) {
                return Err(Error::state(
                    "the load goes with a carrier: tender it, and dispatch it once accepted",
                ));
            }
        }
        let shipments = on_load(&mut *ctx.conn, doc.id).await?;
        if shipments.is_empty() {
            return Err(Error::validation("the load carries no shipment"));
        }
        over_capacity(ctx, &doc, input.allow_over).await?;
        sqlx::query(
            "UPDATE shipping_load SET trailer_number = COALESCE($2, trailer_number),
                 seal_number = COALESCE($3, seal_number), dispatched_by = $4,
                 dispatched_at = now()
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(&input.trailer_number)
        .bind(&input.seal_number)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        let mut ids = vec![];
        for (_, shipment_id, _) in &shipments {
            let mut s = flow::lock(ctx, *shipment_id, "ship").await?;
            flow::ship_one(ctx, &mut s, None).await.map_err(|e| {
                Error::validation(format!(
                    "shipment {}: {e}",
                    s.number.clone().unwrap_or_else(|| s.id.to_string())
                ))
            })?;
            ids.push(*shipment_id);
        }
        document::transition(ctx, &mut doc, DISPATCHED).await?;
        let h = header(&mut *ctx.conn, doc.id).await?;
        let payload = events::LoadDispatched {
            company_id: doc.company_id,
            load_id: doc.id,
            number: doc.number.clone(),
            carrier_account_id: h.carrier_account_id,
            trailer_number: h.trailer_number,
            seal_number: h.seal_number,
            shipment_ids: ids,
        };
        ctx.publish(
            events::LOAD_DISPATCHED,
            serde_json::to_value(payload).map_err(Error::internal)?,
        )
        .await?;
        document::view(ctx, doc).await
    }
}

// ------------------------------------------------------------------- stops

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordStopInput {
    /// The load.
    id: Uuid,
    /// The stop, by its number.
    stop_no: i32,
    /// When the vehicle arrived at it.
    arrived_at: Option<DateTime<Utc>>,
    /// When it left: the shipments of a delivery stop are delivered then.
    departed_at: Option<DateTime<Utc>>,
}

pub struct RecordStop;

#[async_trait]
impl Command for RecordStop {
    type Input = RecordStopInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.record_stop",
            "Record when a dispatched load arrived at a stop and left it. Leaving a delivery \
             stop delivers its shipments (as a driver's tracking event). The load is completed \
             when it has left its last stop. Takes load:dispatch.",
        )
        .label("Record stop")
        .permission("load:dispatch")
        .from_states(&[DISPATCHED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordStopInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "dispatch").await?;
        if doc.status != DISPATCHED {
            return Err(refuse(&doc, "tracked"));
        }
        let stop: Option<String> = sqlx::query_scalar(
            "UPDATE shipping_load_stop SET arrived_at = COALESCE($3, arrived_at),
                 departed_at = COALESCE($4, departed_at)
             WHERE document_id = $1 AND stop_no = $2 RETURNING kind",
        )
        .bind(doc.id)
        .bind(input.stop_no)
        .bind(input.arrived_at)
        .bind(input.departed_at)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let kind = stop.ok_or_else(|| Error::field("stop_no", "names no stop of the load"))?;
        if let (Some(at), "delivery") = (input.departed_at, kind.as_str()) {
            let shipments: Vec<Uuid> = sqlx::query_scalar(
                "SELECT shipment_id FROM shipping_load_shipment
                 WHERE document_id = $1 AND stop_no = $2 ORDER BY line_no",
            )
            .bind(doc.id)
            .bind(input.stop_no)
            .fetch_all(&mut *ctx.conn)
            .await?;
            for id in shipments {
                let mut s = flow::lock(ctx, id, "track").await?;
                let event: TrackEvent = serde_json::from_value(json!({
                    "status": "delivered", "occurred_at": at,
                    "description": format!("left stop {}", input.stop_no),
                }))
                .map_err(Error::internal)?;
                flow::record_tracking(ctx, &mut s, vec![event], "driver", None).await?;
            }
        }
        let open: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM shipping_load_stop WHERE document_id = $1 AND departed_at IS NULL",
        )
        .bind(doc.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if open == 0 {
            sqlx::query("UPDATE shipping_load SET completed_at = now() WHERE document_id = $1")
                .bind(doc.id)
                .execute(&mut *ctx.conn)
                .await?;
            document::transition(ctx, &mut doc, COMPLETED).await?;
        } else {
            sqlx::query("UPDATE document SET updated_at = now() WHERE id = $1")
                .bind(doc.id)
                .execute(&mut *ctx.conn)
                .await?;
        }
        document::get(ctx, LOAD, doc.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadTrackInput {
    /// The load.
    id: Uuid,
    /// What a driver or a device said: a position, a delay, a temperature.
    events: Vec<LoadEvent>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadEvent {
    /// in_transit, delayed, exception, temperature or note.
    status: String,
    description: Option<String>,
    location: Option<String>,
    occurred_at: DateTime<Utc>,
    /// A temperature read in the vehicle.
    temperature: Option<Decimal>,
    /// driver, device, carrier or person; person when omitted.
    source: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct LoadTracked {
    pub load_id: Uuid,
    pub recorded: usize,
    /// Temperatures outside the load's range.
    pub out_of_range: Vec<Decimal>,
}

pub struct LoadTrack;

#[async_trait]
impl Command for LoadTrack {
    type Input = LoadTrackInput;
    type Output = LoadTracked;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.track",
            "Record what happened to a dispatched load on the way: a position, a delay, a \
             temperature read in the vehicle (one outside the load's range is reported). \
             Takes load:dispatch.",
        )
        .label("Track load")
        .permission("load:dispatch")
        .from_states(&[DISPATCHED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LoadTrackInput) -> Result<LoadTracked> {
        let doc = lock(ctx, input.id, "dispatch").await?;
        if doc.status != DISPATCHED {
            return Err(refuse(&doc, "tracked"));
        }
        let h = header(&mut *ctx.conn, doc.id).await?;
        let mut out = vec![];
        for (n, e) in input.events.iter().enumerate() {
            if !["in_transit", "delayed", "exception", "temperature", "note"]
                .contains(&e.status.as_str())
            {
                return Err(Error::field(
                    "status",
                    "is in_transit, delayed, exception, temperature or note",
                )
                .with_line("events", n + 1));
            }
            let source = e.source.as_deref().unwrap_or("person");
            if !["carrier", "person", "driver", "device"].contains(&source) {
                return Err(
                    Error::field("source", "is carrier, person, driver or device")
                        .with_line("events", n + 1),
                );
            }
            if let Some(t) = e.temperature
                && (h.temperature_min.is_some_and(|lo| t < lo)
                    || h.temperature_max.is_some_and(|hi| t > hi))
            {
                out.push(t);
            }
            sqlx::query(
                "INSERT INTO shipping_tracking_event (id, company_id, load_id, status,
                     description, location, occurred_at, temperature, source, recorded_by)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            )
            .bind(new_id())
            .bind(doc.company_id)
            .bind(doc.id)
            .bind(&e.status)
            .bind(&e.description)
            .bind(&e.location)
            .bind(e.occurred_at)
            .bind(e.temperature)
            .bind(source)
            .bind(ctx.actor.user_id)
            .execute(&mut *ctx.conn)
            .await?;
        }
        Ok(LoadTracked {
            load_id: doc.id,
            recorded: input.events.len(),
            out_of_range: out,
        })
    }
}

// ---------------------------------------------------------------- scan on

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScanOnInput {
    /// The load.
    id: Uuid,
    /// The handling unit scanned, by id.
    hu_id: Option<Uuid>,
    /// Or a package's tracking number.
    tracking_number: Option<String>,
    /// The station (dock door) it was scanned at; kept with the command in
    /// the audit log.
    #[allow(dead_code)]
    station: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ScannedOn {
    pub load_id: Uuid,
    pub shipment_id: Uuid,
    pub package_no: i32,
    /// It was on already: nothing changed.
    pub repeat: bool,
    /// Packages of the load not yet scanned on.
    pub remaining: i64,
}

pub struct ScanOn;

#[async_trait]
impl Command for ScanOn {
    type Input = ScanOnInput;
    type Output = ScannedOn;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.scan_on",
            "A package or a handling unit was scanned onto a load's vehicle at the dock. Only \
             a package of a shipment on the load is taken; a wrong one is refused with what it \
             belongs to. Says how many are left to load. Takes load:dispatch.",
        )
        .label("Load")
        .permission("load:dispatch")
        .from_states(&[PLANNING, TENDERED, ACCEPTED])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ScanOnInput) -> Result<ScannedOn> {
        let doc = lock(ctx, input.id, "dispatch").await?;
        if ![PLANNING, TENDERED, ACCEPTED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "loaded"));
        }
        if input.hu_id.is_none() == input.tracking_number.is_none() {
            return Err(Error::validation(
                "give the handling unit or the tracking number",
            ));
        }
        let found: Option<(
            Uuid,
            i32,
            Option<DateTime<Utc>>,
            Option<Uuid>,
            Option<String>,
        )> = sqlx::query_as(
            "SELECT p.document_id, p.package_no, p.loaded_at, s.load_id, d.number
                 FROM shipping_package p
                 JOIN shipping_shipment s ON s.document_id = p.document_id
                 JOIN document d ON d.id = p.document_id
                 WHERE d.company_id = $1 AND d.status NOT IN ('cancelled', 'received')
                   AND (p.hu_id = $2 OR p.tracking_number = $3)
                 ORDER BY (s.load_id = $4) DESC NULLS LAST LIMIT 1",
        )
        .bind(doc.company_id)
        .bind(input.hu_id)
        .bind(&input.tracking_number)
        .bind(doc.id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some((shipment_id, package_no, loaded_at, load_id, number)) = found else {
            return Err(Error::validation(
                "no package of an open shipment has this code",
            ));
        };
        if load_id != Some(doc.id) {
            return Err(Error::validation(format!(
                "this package belongs to shipment {}, which is not on this load",
                number.unwrap_or_else(|| shipment_id.to_string())
            )));
        }
        if loaded_at.is_none() {
            sqlx::query(
                "UPDATE shipping_package SET loaded_at = now()
                 WHERE document_id = $1 AND package_no = $2",
            )
            .bind(shipment_id)
            .bind(package_no)
            .execute(&mut *ctx.conn)
            .await?;
        } else {
            ctx.no_change();
        }
        ctx.touch(SHIPMENT, shipment_id);
        let remaining: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM shipping_package p
             JOIN shipping_load_shipment l ON l.shipment_id = p.document_id
             WHERE l.document_id = $1 AND p.loaded_at IS NULL",
        )
        .bind(doc.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(ScannedOn {
            load_id: doc.id,
            shipment_id,
            package_no,
            repeat: loaded_at.is_some(),
            remaining,
        })
    }
}

// ----------------------------------------------------------------- cancel

pub struct CancelLoad;

#[async_trait]
impl Command for CancelLoad {
    type Input = IdInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "load.cancel",
            "Cancel a load that has not left: its tender is withdrawn and its shipments are \
             free for another load. Takes load:cancel.",
        )
        .label("Cancel")
        .permission("load:cancel")
        .from_states(&[PLANNING, REJECTED, TENDERED, ACCEPTED])
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "cancel").await?;
        if ![PLANNING, REJECTED, TENDERED, ACCEPTED].contains(&doc.status.as_str()) {
            return Err(refuse(&doc, "cancelled"));
        }
        end_tender(ctx, &doc, "withdrawn").await?;
        sqlx::query(
            "UPDATE shipping_shipment SET load_id = NULL, stop_no = NULL WHERE load_id = $1",
        )
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
        sqlx::query("DELETE FROM shipping_load_shipment WHERE document_id = $1")
            .bind(doc.id)
            .execute(&mut *ctx.conn)
            .await?;
        document::transition(ctx, &mut doc, CANCELLED).await?;
        document::view(ctx, doc).await
    }
}
