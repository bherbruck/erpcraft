//! Shipping: what goes out, what comes in, and what is on its way (#22).
//! See "Shipping" in ARCHITECTURE.md.
//!
//! - A **shipment** ([`shipment`]) is a document: outbound (to a customer,
//!   another site) or inbound (from a vendor), linked to any number of
//!   documents (orders, deliveries, purchase orders). Its lines say what it
//!   carries, its packages how (a box of a package type, or a handling
//!   unit), and its contents which lines are in which package: several
//!   orders in one box, one order in several, and a partial shipment
//!   leaving the rest for the next.
//! - A **carrier account** names a connection of the connectors module and
//!   the names of its actions; rates, labels, pickups, tenders and
//!   tracking go through `connection.call` ([`carrier`]). Shipping speaks
//!   no carrier's protocol.
//! - A **load** ([`load`]) is one trip of one vehicle: its stops with
//!   appointment windows, the shipments it carries at each, how full it is
//!   (floor positions with stacking, weight, volume against its vehicle
//!   type), and its tender to a carrier as states of the load.
//! - Tracking moves expected dates; a late arrival blocks the documents
//!   that need its goods (`document.blockers`); "delivered" asks a person
//!   to count it and never posts a receipt ([`follow`]).
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables. Items, parties, warehouses, handling units and
//! connections are kept as ids, and other modules are reached through
//! their commands, by name, when the registry has them.

#![recursion_limit = "256"]

use std::sync::Arc;

use erpcraft_kernel::scan::{ScanAction, ScanOffer, Scanned};
use erpcraft_kernel::{
    Ctx, DocumentHandler, DynCommand, EntityMeta, FieldMeta, FieldType, Migration, Module,
    OwnedResource, Result, Subscriber, async_trait, command,
};
use serde_json::{Map, Value, json};

mod blockers;
mod carrier;
mod common;
mod events;
mod flow;
mod follow;
mod load;
mod policy;
mod report_views;
mod shipment;
mod views;

/// The module's name.
pub const MODULE: &str = "shipping";

pub struct ShippingModule;

fn entity(name: &str, table: &str, label: &str) -> EntityMeta {
    let mut meta = EntityMeta::new(name, label);
    meta.table = table.into();
    meta
}

fn company() -> FieldMeta {
    FieldMeta::new("company_id", "Company", FieldType::link("company"))
        .required()
        .immutable()
}

fn created() -> FieldMeta {
    FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly()
}

fn dec(name: &str, label: &str) -> FieldMeta {
    FieldMeta::new(name, label, FieldType::Decimal)
}

impl Module for ShippingModule {
    fn name(&self) -> &'static str {
        MODULE
    }

    fn label(&self) -> String {
        "Shipping".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "shipping",
                sql: include_str!("../migrations/0001_shipping.sql"),
            },
            Migration {
                version: 2,
                name: "report_views",
                sql: include_str!("../migrations/0002_report_views.sql"),
            },
            Migration {
                version: 3,
                name: "origin_line_calls",
                sql: include_str!("../migrations/0003_origin_line_calls.sql"),
            },
        ]
    }

    fn owned_resources(&self) -> Vec<OwnedResource> {
        vec![
            OwnedResource::new("shipping_tender", "shipping_tender", "company_id"),
            OwnedResource::new("shipping_exception", "shipping_exception", "company_id"),
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        let active = || FieldMeta::new("active", "Active", FieldType::Bool);
        vec![
            entity(
                "shipping_settings",
                "shipping_settings",
                "Shipping settings",
            )
            .field(company())
            .field(
                FieldMeta::new("post_on_ship", "Post when shipped", FieldType::Bool).help(
                    "When a shipment ships, post the drafts it ships (a delivery) through \
                         their own posting, as the person who shipped.",
                ),
            )
            .field(
                FieldMeta::new(
                    "receiving_role_id",
                    "Receiving role",
                    FieldType::link("role"),
                )
                .help(
                    "Who is asked to count what a carrier says it delivered; the \
                             shipment's maker when empty.",
                ),
            )
            .field(
                FieldMeta::new("label_printer_id", "Label printer", FieldType::Uuid)
                    .help("The printer carrier labels are sent to, by id."),
            )
            .field(
                FieldMeta::new("late_tolerance_days", "Days late tolerated", FieldType::Int).help(
                    "How many days after its promise an arrival may be expected before \
                             the documents that need it are blocked.",
                ),
            )
            .field(created())
            .company_field("company_id"),
            entity("package_type", "shipping_package_type", "Package type")
                .field(company())
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(dec("length", "Length").quantity().scale(4).unit_in("dim_uom"))
                .field(dec("width", "Width").quantity().scale(4).unit_in("dim_uom"))
                .field(dec("height", "Height").quantity().scale(4).unit_in("dim_uom"))
                .field(
                    FieldMeta::new("dim_uom", "Size unit", FieldType::Text)
                        .help("mm, cm, m, in or ft; cm when left out."),
                )
                .field(dec("tare_weight", "Own weight").quantity().scale(4).unit_in("weight_uom"))
                .field(dec("max_weight", "Most it holds").quantity().scale(4).unit_in("weight_uom"))
                .field(
                    FieldMeta::new("weight_uom", "Weight unit", FieldType::Text)
                        .help("g, kg, t, oz or lb; kg when left out."),
                )
                .field(dec("floor_positions", "Floor positions").quantity().scale(3).help(
                    "The floor positions of a vehicle one takes: 1 for a pallet, 0 for a parcel \
                     that rides on others.",
                ))
                .field(
                    FieldMeta::new("stack_limit", "Stack limit", FieldType::Int)
                        .help("How many may stand on one another on one floor position."),
                )
                .field(active())
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .active_field("active")
                .company_field("company_id"),
            entity(
                "carrier_account",
                "shipping_carrier_account",
                "Carrier account",
            )
            .field(company())
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(
                FieldMeta::new("carrier_code", "Carrier code", FieldType::Text)
                    .help("The carrier's own code, such as its standard alpha code."),
            )
            .field(FieldMeta::new(
                "mode",
                "Mode",
                FieldType::options(&[
                    "parcel",
                    "less_than_truckload",
                    "truckload",
                    "courier",
                    "own_fleet",
                    "pickup",
                ]),
            ))
            .field(
                FieldMeta::new("account_number", "Account number", FieldType::Text)
                    .help("The company's account with the carrier; not a secret."),
            )
            .field(
                FieldMeta::new("vendor_id", "Vendor", FieldType::Uuid)
                    .help("The vendor the carrier bills as, by id."),
            )
            .field(
                FieldMeta::new("connection_id", "Connection", FieldType::Uuid)
                    .help("The connection (connectors module) its actions are called on, by id."),
            )
            .field(
                FieldMeta::new("rate_action", "Rate action", FieldType::Text)
                    .help("The connection's action that quotes rates."),
            )
            .field(
                FieldMeta::new("label_action", "Label action", FieldType::Text)
                    .help("The connection's action that makes a label."),
            )
            .field(FieldMeta::new(
                "pickup_action",
                "Pickup action",
                FieldType::Text,
            ))
            .field(FieldMeta::new(
                "tender_action",
                "Tender action",
                FieldType::Text,
            ))
            .field(FieldMeta::new(
                "track_action",
                "Track action",
                FieldType::Text,
            ))
            .field(FieldMeta::new(
                "default_service",
                "Default service",
                FieldType::Text,
            ))
            .field(active())
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name", "carrier_code"])
            .active_field("active")
            .company_field("company_id"),
            entity("vehicle_type", "shipping_vehicle_type", "Vehicle type")
                .field(company())
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(dec("floor_positions", "Floor positions").quantity().scale(3))
                .field(dec("max_weight", "Most weight").quantity().scale(4).unit_in("weight_uom"))
                .field(FieldMeta::new("weight_uom", "Weight unit", FieldType::Text))
                .field(dec("max_volume", "Most volume").quantity().scale(4).unit_in("volume_uom"))
                .field(
                    FieldMeta::new("volume_uom", "Volume unit", FieldType::Text)
                        .help("m3, l or ft3; m3 when left out."),
                )
                .field(FieldMeta::new(
                    "temperature_controlled",
                    "Temperature controlled",
                    FieldType::Bool,
                ))
                .field(active())
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .active_field("active")
                .company_field("company_id"),
        ]
    }

    fn doc_types(&self) -> Vec<Arc<dyn DocumentHandler>> {
        vec![
            Arc::new(shipment::ShipmentHandler),
            Arc::new(load::LoadHandler),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(flow::DraftFrom),
            command(flow::Weigh),
            command(flow::RateShipment),
            command(flow::Book),
            command(flow::RecordLabel),
            command(flow::KeepRates),
            command(flow::RecordPickup),
            command(flow::Unbook),
            command(flow::Ship),
            command(flow::Track),
            command(flow::TrackNumber),
            command(flow::RefreshTracking),
            command(flow::Receive),
            command(flow::ReportException),
            command(flow::Cancel),
            command(flow::FreightBilled),
            command(load::LoadFill),
            command(load::Tender),
            command(load::Respond),
            command(load::Withdraw),
            command(load::Dispatch),
            command(load::RecordStop),
            command(load::LoadTrack),
            command(load::ScanOn),
            command(load::CancelLoad),
            command(views::DockView),
            command(views::OnTimeView),
            command(views::ListExceptions),
            command(views::TrackingView),
            command(views::ListTenders),
            command(views::ListSources),
            command(views::ListLabels),
        ]
    }

    fn policies(&self) -> Vec<erpcraft_kernel::PolicyPoint> {
        policy::points()
    }

    fn events(&self) -> Vec<erpcraft_kernel::events::EventSpec> {
        events::specs()
    }

    fn subscribers(&self) -> Vec<Arc<dyn Subscriber>> {
        vec![Arc::new(follow::Follow)]
    }

    fn blocker_checks(&self) -> Vec<Arc<dyn erpcraft_kernel::blockers::BlockerCheck>> {
        vec![Arc::new(blockers::LateArrival)]
    }

    fn report_views(&self) -> Vec<erpcraft_kernel::report_view::ReportView> {
        report_views::views()
    }

    fn scan_actions(&self) -> Vec<ScanAction> {
        vec![
            ScanAction::new(shipment::SHIPMENT, "shipment.ship", "Ship"),
            ScanAction::new(shipment::SHIPMENT, "shipment.receive", "Received"),
            ScanAction::new(load::LOAD, "load.dispatch", "Dispatch"),
            ScanAction::new("stock_hu", "load.scan_on", "Load onto the truck")
                .record_field("hu_id")
                .station_field("station")
                .offer(Arc::new(LoadAtDock)),
        ]
    }
}

/// A handling unit scanned at a dock door goes onto the load being loaded
/// there: one not dispatched whose dock is the station and that carries
/// the unit's shipment.
struct LoadAtDock;

#[async_trait]
impl ScanOffer for LoadAtDock {
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        let Some(station) = scanned.station.as_deref() else {
            return Ok(None);
        };
        let load: Option<erpcraft_kernel::Uuid> = sqlx::query_scalar(
            "SELECT l.document_id FROM shipping_package p
             JOIN shipping_shipment s ON s.document_id = p.document_id
             JOIN shipping_load l ON l.document_id = s.load_id
             JOIN document d ON d.id = l.document_id
             WHERE p.hu_id = $1 AND l.dock = $2
               AND d.status IN ('planning', 'tendered', 'accepted')
             LIMIT 1",
        )
        .bind(scanned.id)
        .bind(station)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        Ok(load.map(|id| {
            let mut input = Map::new();
            input.insert("id".into(), json!(id));
            input
        }))
    }
}
