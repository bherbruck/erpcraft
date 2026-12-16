//! Manufacturing views of the reporting contract
//! (`migrations/0011_report_views.sql`). See
//! [`erpcraft_kernel::report_view`].

use erpcraft_kernel::report_view::{ReportType::*, ReportView};

pub(crate) fn views() -> Vec<ReportView> {
    vec![
        ReportView::v1(
            "production_order",
            "One row per production order: what is to be made, how much, by when and where. \
             Drafts and cancelled orders are included: filter on status.",
        )
        .company()
        .column("document_id", Uuid, "The order's id.")
        .column("document_number", Text, "The order's number.")
        .column(
            "status",
            Text,
            "The order's status, such as draft, released, completed or cancelled.",
        )
        .column("doc_date", Date, "The order's date.")
        .column("due_date", Date, "When the output is due.")
        .column("bom_id", Uuid, "The bill of materials made from.")
        .column("bom_code", Text, "The bill of materials' code.")
        .column("item_id", Uuid, "The item made.")
        .column("item_code", Text, "The item's code.")
        .column("item_name", Text, "The item's name.")
        .column("qty", Numeric, "Quantity to make, in the order's unit.")
        .column("uom", Text, "The order's unit.")
        .column("factor", Numeric, "Stock units per unit of the order.")
        .column("warehouse_id", Uuid, "The warehouse the output goes to.")
        .column("warehouse_code", Text, "The warehouse's code.")
        .column(
            "cost_object_id",
            Uuid,
            "The cost object it collects cost on, if any: a value in \
             report_v1.dimension_value.",
        )
        .custom("order's header"),
    ]
}
