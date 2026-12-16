//! Party views of the reporting contract
//! (`migrations/0009_report_views.sql`). See
//! [`erpcraft_kernel::report_view`].

use erpcraft_kernel::report_view::{ReportType::*, ReportView};

pub(crate) fn views() -> Vec<ReportView> {
    vec![
        ReportView::v1(
            "party",
            "One row per customer and per vendor. Parties belong to no company: a role that \
             may see any company sees them all.",
        )
        .column("party_type", Text, "customer or vendor.")
        .column("party_id", Uuid, "The customer's or vendor's id.")
        .column("party_code", Text, "Its code.")
        .column("party_name", Text, "Its name.")
        .column("legal_name", Text, "Its legal name, if recorded.")
        .column(
            "trading_name",
            Text,
            "The name it trades under, if recorded.",
        )
        .column("active", Boolean, "Whether it may still be used.")
        .custom("customer or vendor"),
        ReportView::v1(
            "open_item",
            "One row per receivable or payable that is not settled in full, aged as of \
             today. Amounts are in the company's currency, txn_ amounts in the item's \
             currency; an amount owed is positive, a credit negative.",
        )
        .company()
        .column("open_item_id", Uuid, "The open item's id.")
        .column("kind", Text, "receivable or payable.")
        .column("party_type", Text, "customer or vendor.")
        .column("party_id", Uuid, "The customer's or vendor's id.")
        .column("party_code", Text, "Its code.")
        .column("party_name", Text, "Its name.")
        .column("account_id", Uuid, "The receivable or payable account.")
        .column("account_code", Text, "The account's number.")
        .column("posting_id", Uuid, "The posting that opened it.")
        .column("document_id", Uuid, "The document that opened it, if any.")
        .column(
            "doc_type",
            Text,
            "The document's type: sales_invoice, vendor_invoice.",
        )
        .column("document_number", Text, "The document's number.")
        .column("doc_date", Date, "The document's date.")
        .column("due_date", Date, "When it falls due.")
        .column("currency", Text, "The item's currency.")
        .column("amount", Numeric, "The amount it opened with.")
        .column("settled", Numeric, "What is settled of it.")
        .column(
            "open_amount",
            Numeric,
            "What is still open: amount less settled.",
        )
        .column("txn_amount", Numeric, "The amount in the item's currency.")
        .column(
            "txn_settled",
            Numeric,
            "What is settled, in the item's currency.",
        )
        .column(
            "txn_open_amount",
            Numeric,
            "What is still open, in the item's currency.",
        )
        .column(
            "days_overdue",
            Integer,
            "Days since it fell due (since its date when it has no due date); zero or less \
             when not yet due.",
        )
        .column(
            "aging_bucket",
            Text,
            "not_due, 1_30, 31_60, 61_90 or over_90 days past due.",
        ),
    ]
}
