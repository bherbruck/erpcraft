//! Weighing views of the reporting contract
//! (`migrations/0002_report_views.sql`). See
//! [`erpcraft_kernel::report_view`].

use erpcraft_kernel::report_view::{ReportType::*, ReportView};

pub(crate) fn views() -> Vec<ReportView> {
    vec![
        ReportView::v1(
            "scale_ticket",
            "One row per scale ticket: the load weighed in or out, its gross, tare and net with \
             when each was weighed, the vehicle and scale, and how many documents it is linked \
             to. Voided tickets are included: filter on status.",
        )
        .company()
        .column("document_id", Uuid, "The ticket's id.")
        .column("document_number", Text, "The ticket's number.")
        .column("status", Text, "open, complete or voided.")
        .column("doc_date", Date, "The day of its first weighing.")
        .column("direction", Text, "in, out or transfer.")
        .column("scale_id", Uuid, "The scale of the first weighing.")
        .column("scale_code", Text, "That scale's code.")
        .column("vehicle_id", Uuid, "The vehicle weighed.")
        .column("vehicle_code", Text, "That vehicle's code.")
        .column("party_entity", Text, "customer or vendor.")
        .column("party_id", Uuid, "The customer or vendor, by id.")
        .column("item_id", Uuid, "The item, by id.")
        .column("warehouse_id", Uuid, "The warehouse, by id.")
        .column("weight_uom", Text, "The unit of its weights.")
        .column("gross", Numeric, "The gross weight.")
        .column("gross_at", Timestamp, "When the gross weight was taken.")
        .column("tare", Numeric, "The tare weight.")
        .column("tare_at", Timestamp, "When the tare weight was taken.")
        .column("tare_source", Text, "weighed, stored or entered.")
        .column("net", Numeric, "Gross less tare.")
        .column("reference", Text, "The reference written on the ticket.")
        .column("source_system", Text, "The system it came from.")
        .column("external_id", Text, "Its id in that system.")
        .column("corrects_id", Uuid, "The ticket it corrects.")
        .column("void_reason", Text, "Why it was voided.")
        .column("documents", Bigint, "How many documents it is linked to.")
        .custom("scale_ticket"),
        ReportView::v1(
            "scale_ticket_reading",
            "One row per attribute measured on a scale ticket: a number or a text, with its \
             unit.",
        )
        .company()
        .column("document_id", Uuid, "The ticket's id.")
        .column("document_number", Text, "The ticket's number.")
        .column("status", Text, "The ticket's status.")
        .column("doc_date", Date, "The ticket's date.")
        .column("attribute", Text, "The attribute's key.")
        .column("value", Numeric, "The value measured, when a number.")
        .column("text_value", Text, "The value measured, when a text.")
        .column("uom", Text, "The unit of the value."),
    ]
}
