//! Purchasing views of the reporting contract
//! (`migrations/0018_report_views.sql`). See
//! [`erpcraft_kernel::report_view`].

use erpcraft_kernel::report_view::{ReportType::*, ReportView};

/// The document header every line row starts with.
fn header(name: &str, description: &str) -> ReportView {
    ReportView::v1(name, description)
        .company()
        .column("document_id", Uuid, "The document's id.")
        .column("document_number", Text, "The document's number.")
        .column(
            "status",
            Text,
            "The document's status, such as draft, open, closed, posted, reversed or cancelled.",
        )
        .column("doc_date", Date, "The document's date.")
}

fn vendor(view: ReportView) -> ReportView {
    view.column("vendor_id", Uuid, "The vendor's id.")
        .column("vendor_code", Text, "The vendor's code.")
        .column("vendor_name", Text, "The vendor's name.")
}

fn item(view: ReportView) -> ReportView {
    view.column("item_id", Uuid, "The item's id, for a line of an item.")
        .column("item_code", Text, "The item's code.")
        .column("item_name", Text, "The item's name.")
}

fn custom(view: ReportView) -> ReportView {
    view.custom("document's header").column(
        "line_custom",
        Jsonb,
        "The custom fields of the line, by field name.",
    )
}

pub(crate) fn views() -> Vec<ReportView> {
    vec![
        custom(
            item(
                vendor(header(
                    "purchase_order_line",
                    "One row per line of a purchase order, with the order's header. Drafts and \
                     cancelled orders are included: filter on status.",
                ))
                .column("currency", Text, "The order's currency.")
                .column("expected_date", Date, "When the goods are expected.")
                .column("line_id", Uuid, "The line's id.")
                .column("line_no", Integer, "The line's number."),
            )
            .column(
                "charge_id",
                Uuid,
                "The charge's id, for a line of a charge.",
            )
            .column("charge_code", Text, "The charge's code.")
            .column("description", Text, "The line's text.")
            .column(
                "warehouse_id",
                Uuid,
                "The warehouse it is to be received into.",
            )
            .column("warehouse_code", Text, "The warehouse's code.")
            .column("qty", Numeric, "Quantity ordered, in the line's unit.")
            .column("uom", Text, "The line's unit.")
            .column("factor", Numeric, "Stock units per unit of the line.")
            .column(
                "unit_price",
                Numeric,
                "Price per unit of the line, in the order's currency.",
            )
            .column("discount_percent", Numeric, "Discount, in percent.")
            .column("discount_amount", Numeric, "Discount, as an amount."),
        ),
        custom(
            item(
                vendor(
                    header(
                        "purchase_receipt_line",
                        "One row per line of a purchase receipt (goods received), with its \
                         order. Value is the stock value received, in the company's currency.",
                    )
                    .column("purchase_order_id", Uuid, "The order received against.")
                    .column(
                        "purchase_order_number",
                        Text,
                        "The order's number.",
                    ),
                )
                .column("line_id", Uuid, "The line's id.")
                .column("line_no", Integer, "The line's number.")
                .column("order_line_id", Uuid, "The order line received."),
            )
            .column("warehouse_id", Uuid, "The warehouse it was received into.")
            .column("warehouse_code", Text, "The warehouse's code.")
            .column(
                "qty",
                Numeric,
                "Quantity received, in the order line's unit.",
            )
            .column("uom", Text, "The order line's unit.")
            .column("value", Numeric, "Stock value received.")
            .column(
                "cost_object_id",
                Uuid,
                "The cost object it was for, if any: a value in report_v1.dimension_value.",
            ),
        ),
        custom(
            item(
                vendor(header(
                    "vendor_invoice_line",
                    "One row per line of a vendor invoice, with its header. Amounts are in \
                     the invoice's currency; fx_rate converts them to the company's.",
                ))
                .column("vendor_reference", Text, "The vendor's own invoice number.")
                .column("currency", Text, "The invoice's currency.")
                .column(
                    "fx_rate",
                    Numeric,
                    "Company currency per unit of the invoice's.",
                )
                .column("purchase_order_id", Uuid, "The order invoiced, if any.")
                .column("purchase_order_number", Text, "The order's number.")
                .column("line_id", Uuid, "The line's id.")
                .column("line_no", Integer, "The line's number.")
                .column("order_line_id", Uuid, "The order line invoiced, if any."),
            )
            .column(
                "charge_id",
                Uuid,
                "The charge's id, for a line of a charge.",
            )
            .column("charge_code", Text, "The charge's code.")
            .column(
                "account_id",
                Uuid,
                "The expense account, when the line names one.",
            )
            .column("account_code", Text, "The account's number.")
            .column("description", Text, "The line's text.")
            .column("qty", Numeric, "Quantity invoiced.")
            .column("unit_price", Numeric, "Price per unit.")
            .column("discount_percent", Numeric, "Discount, in percent.")
            .column("discount_amount", Numeric, "Discount, as an amount.")
            .column("net_amount", Numeric, "The line's amount before tax.")
            .column("tax_code_id", Uuid, "The tax code's id.")
            .column("tax_code", Text, "The tax code.")
            .column("tax_amount", Numeric, "The line's tax."),
        ),
    ]
}
