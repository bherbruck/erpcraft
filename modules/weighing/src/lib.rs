//! Weighing: scales, the vehicles weighed on them, and scale tickets.
//! See "Weighing" in ARCHITECTURE.md.
//!
//! - A **scale** is at a site, weighs up to its capacity in its unit, and
//!   may name a connection (connectors module) and the action its weight
//!   is read through.
//! - A **vehicle** keeps its stored tare (its weight empty, when and where
//!   it was weighed), so that a vehicle that comes in loaded can be
//!   weighed once.
//! - A **scale ticket** ([`ticket`]) is one load weighed: in, out or a
//!   transfer; its gross and tare with the time and scale of each, its net,
//!   and what was measured of it as typed readings. Two passes (one
//!   weight on arrival, the other on leaving) or one against a stored
//!   tare; or recorded whole by a scale's own software, sent by a service
//!   principal with `$external_key` so that a ticket sent twice is one.
//!   It is numbered when opened, voided with a reason, corrected by a new
//!   ticket that replaces it ([`flow`]).
//! - A ticket is linked to the receipt, delivery or transfer it is for;
//!   `scale_ticket.create_receipt` drafts the purchase receipt for its net,
//!   and the receipt works out what is paid for from the discount
//!   schedules of purchasing.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables. Sites, parties, items, warehouses and connections are
//! kept as ids; other modules' documents are reached through the kernel's
//! document functions, as the caller, when the registry has their types.

use std::sync::Arc;

use erpcraft_kernel::{
    DocumentHandler, DynCommand, EntityMeta, FieldMeta, FieldType, Migration, Module, command,
};

mod events;
mod flow;
mod report_views;
mod ticket;
mod units;

/// The module's name.
pub const MODULE: &str = "weighing";

pub struct WeighingModule;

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

fn weight_unit(name: &str, label: &str) -> FieldMeta {
    FieldMeta::new(name, label, FieldType::options(units::UNITS))
        .help("kg, g, t (tonne), lb, oz or ton (2000 lb); kg when left out.")
}

impl Module for WeighingModule {
    fn name(&self) -> &'static str {
        MODULE
    }

    fn label(&self) -> String {
        "Weighing".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "weighing",
                sql: include_str!("../migrations/0001_weighing.sql"),
            },
            Migration {
                version: 2,
                name: "report_views",
                sql: include_str!("../migrations/0002_report_views.sql"),
            },
            Migration {
                version: 3,
                name: "weight_sources",
                sql: include_str!("../migrations/0003_weight_sources.sql"),
            },
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        let active = || FieldMeta::new("active", "Active", FieldType::Bool);
        vec![
            entity(
                "weighing_settings",
                "weighing_settings",
                "Weighing settings",
            )
            .field(company())
            .field(
                FieldMeta::new(
                    "stored_tare_days",
                    "Stored tare valid (days)",
                    FieldType::Int,
                )
                .help(
                    "How many days a vehicle's stored tare may be used after it was \
                             weighed; no limit when empty.",
                ),
            )
            .field(created())
            .company_field("company_id"),
            entity("scale", "weighing_scale", "Scale")
                .field(company())
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(
                    FieldMeta::new("site_id", "Site", FieldType::link("site"))
                        .help("Where the scale is."),
                )
                .field(
                    FieldMeta::new("capacity", "Capacity", FieldType::Decimal)
                        .quantity()
                        .scale(4)
                        .unit_in("weight_uom")
                        .help("The most it weighs; a heavier weight is refused."),
                )
                .field(weight_unit("weight_uom", "Weight unit"))
                .field(
                    FieldMeta::new("division", "Division", FieldType::Decimal)
                        .quantity()
                        .scale(4)
                        .unit_in("weight_uom")
                        .help("The smallest step it reads in."),
                )
                .field(
                    FieldMeta::new("connection_id", "Connection", FieldType::Uuid).help(
                        "The connection (connectors module) its weight is read through, by id.",
                    ),
                )
                .field(
                    FieldMeta::new("read_action", "Read action", FieldType::Text).help(
                        "The connection's action that reads the weight; it answers \
                         {weight, uom, stable}.",
                    ),
                )
                .field(active())
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .active_field("active")
                .company_field("company_id"),
            entity("vehicle", "weighing_vehicle", "Vehicle")
                .field(company())
                .field(
                    FieldMeta::new("code", "Code", FieldType::Text)
                        .required()
                        .help("How it is known at the scale: a plate or a fleet number."),
                )
                .field(FieldMeta::new("name", "Name", FieldType::Text))
                .field(
                    FieldMeta::new("party_id", "Owner", FieldType::Uuid)
                        .help("Its owner or carrier, by id."),
                )
                .field(
                    FieldMeta::new("tare", "Stored tare", FieldType::Decimal)
                        .quantity()
                        .scale(4)
                        .unit_in("tare_uom")
                        .readonly()
                        .help(
                            "Its weight empty, to weigh it once when it comes in loaded. \
                             Kept only by scale_ticket.weigh_out with store_tare, from the \
                             ticket's tare; never typed.",
                        ),
                )
                .field(weight_unit("tare_uom", "Tare unit").readonly())
                .field(FieldMeta::new("tare_at", "Tare weighed", FieldType::Timestamp).readonly())
                .field(
                    FieldMeta::new("tare_scale_id", "Tare scale", FieldType::link("scale"))
                        .readonly(),
                )
                .field(active())
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .active_field("active")
                .company_field("company_id"),
        ]
    }

    fn doc_types(&self) -> Vec<Arc<dyn DocumentHandler>> {
        vec![Arc::new(ticket::TicketHandler)]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(flow::WeighIn),
            command(flow::WeighOut),
            command(flow::Record),
            command(flow::Measure),
            command(flow::Void),
            command(flow::Correct),
            command(flow::Link),
            command(flow::CreateReceipt),
            command(flow::Get),
            command(flow::List),
            command(flow::ReadScale),
        ]
    }

    fn events(&self) -> Vec<erpcraft_kernel::events::EventSpec> {
        events::specs()
    }

    fn report_views(&self) -> Vec<erpcraft_kernel::report_view::ReportView> {
        report_views::views()
    }
}
