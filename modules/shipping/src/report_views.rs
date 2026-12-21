//! Shipping views of the reporting contract
//! (`migrations/0002_report_views.sql`). See
//! [`erpcraft_kernel::report_view`].

use erpcraft_kernel::report_view::{ReportType::*, ReportView};

fn header(name: &str, description: &str) -> ReportView {
    ReportView::v1(name, description)
        .company()
        .column("document_id", Uuid, "The document's id.")
        .column("document_number", Text, "The document's number.")
        .column("status", Text, "The document's status.")
        .column("doc_date", Date, "The document's date.")
}

pub(crate) fn views() -> Vec<ReportView> {
    vec![
        header(
            "shipment",
            "One row per shipment, outbound or inbound, with when it was promised, shipped, \
             delivered and received: on-time performance by vendor or customer. Cancelled \
             shipments are included: filter on status.",
        )
        .column("direction", Text, "outbound or inbound.")
        .column("party_id", Uuid, "The customer or vendor, by id.")
        .column("carrier_account_id", Uuid, "The carrier account's id.")
        .column("carrier_code", Text, "The carrier account's code.")
        .column("service", Text, "The carrier's service level.")
        .column("tracking_number", Text, "The carrier's tracking number.")
        .column(
            "warehouse_id",
            Uuid,
            "The warehouse it leaves or reaches, by id.",
        )
        .column("promised_date", Date, "When it was promised to arrive.")
        .column("expected_date", Date, "When it is expected now.")
        .column("shipped_at", Timestamp, "When it left.")
        .column("delivered_at", Timestamp, "When the carrier delivered it.")
        .column(
            "received_at",
            Timestamp,
            "When it was counted and received.",
        )
        .column(
            "days_late",
            Integer,
            "Days it was delivered after its promise; negative when early.",
        )
        .column("packages", Bigint, "How many packages it has.")
        .column("weight", Numeric, "The packages' weight, as entered.")
        .column("freight_amount", Numeric, "What the freight costs.")
        .column("freight_currency", Text, "The freight's currency.")
        .column(
            "freight_to",
            Text,
            "Where the freight went: invoice, expense or none.",
        )
        .column("load_id", Uuid, "The load it travelled on.")
        .column(
            "exceptions",
            Bigint,
            "Damage, shortages and wrong goods reported.",
        )
        .custom("shipment"),
        header(
            "load",
            "One row per load: its carrier, vehicle, rate, when it was tendered, accepted, \
             dispatched and completed: carrier response time.",
        )
        .column("planned_date", Date, "When it is planned to leave.")
        .column("carrier_account_id", Uuid, "The carrier account's id.")
        .column("carrier_code", Text, "The carrier account's code.")
        .column("vehicle_type_code", Text, "The vehicle type's code.")
        .column("rate", Numeric, "What the carrier accepted it for.")
        .column("currency", Text, "The rate's currency.")
        .column("dispatched_at", Timestamp, "When it left.")
        .column("completed_at", Timestamp, "When it left its last stop.")
        .column("stops", Bigint, "How many stops it has.")
        .column("shipments", Bigint, "How many shipments it carries.")
        .column("tenders", Bigint, "How many times it was tendered.")
        .column(
            "first_tendered_at",
            Timestamp,
            "When it was first tendered.",
        )
        .column("accepted_at", Timestamp, "When a carrier accepted it.")
        .custom("load"),
    ]
}
