//! The general ledger's views of the reporting contract
//! (`migrations/0015_report_views.sql`). See
//! [`erpcraft_kernel::report_view`].

use erpcraft_kernel::report_view::{ReportType::*, ReportView};

pub(crate) fn views() -> Vec<ReportView> {
    vec![
        ReportView::v1(
            "account",
            "One row per account of a company's chart of accounts.",
        )
        .company()
        .column("account_id", Uuid, "The account's id.")
        .column("account_code", Text, "The account's number.")
        .column("account_name", Text, "The account's name.")
        .column(
            "account_type",
            Text,
            "asset, liability, equity, income or expense.",
        )
        .column("parent_id", Uuid, "The group account it is under, if any.")
        .column("parent_code", Text, "The number of the group account.")
        .column(
            "is_group",
            Boolean,
            "Whether it groups other accounts and takes no entries itself.",
        )
        .column("is_bank", Boolean, "Whether it is a bank account.")
        .column(
            "currency",
            Text,
            "The only currency it takes entries in, if it is restricted to one.",
        )
        .column("active", Boolean, "Whether it still takes entries.")
        .custom("account"),
        ReportView::v1("fiscal_period", "One row per fiscal period of a company.")
            .company()
            .column("period_id", Uuid, "The period's id.")
            .column("period_name", Text, "The period's name.")
            .column("start_date", Date, "Its first day.")
            .column("end_date", Date, "Its last day.")
            .column("status", Text, "open or closed.")
            .custom("period"),
        ReportView::v1(
            "dimension_value",
            "One row per value of an analysis dimension (a cost center, a project, a job): \
             cost objects are the values with a start date, an end date or a status.",
        )
        .company()
        .column("dimension_id", Uuid, "The dimension's id.")
        .column("dimension_code", Text, "The dimension's code.")
        .column("dimension_name", Text, "The dimension's name.")
        .column("value_id", Uuid, "The value's id.")
        .column("value_code", Text, "The value's code.")
        .column("value_name", Text, "The value's name.")
        .column("active", Boolean, "Whether it may still be chosen.")
        .column(
            "start_date",
            Date,
            "The first day it takes entries, if limited.",
        )
        .column(
            "end_date",
            Date,
            "The last day it takes entries, if limited.",
        )
        .column("status", Text, "open or closed.")
        .column(
            "closed_on",
            Date,
            "The last day it took entries, once closed.",
        )
        .custom("dimension value"),
        ReportView::v1(
            "gl_entry",
            "One row per posted general-ledger entry, with its account, document, period and \
             dimension values (cost objects included). Amounts are in the company's currency; \
             txn_ columns in the transaction currency. A reversal is a posting of its own.",
        )
        .company()
        .column("entry_id", Uuid, "The entry's id.")
        .column("posting_id", Uuid, "The posting it belongs to.")
        .column("line_no", Integer, "Its line within the posting.")
        .column("posting_date", Date, "The date it counts on.")
        .column(
            "period_id",
            Uuid,
            "The fiscal period holding the posting date, if any.",
        )
        .column("period_name", Text, "The fiscal period's name.")
        .column("document_id", Uuid, "The document posted, if any.")
        .column(
            "doc_type",
            Text,
            "The document's type: sales_invoice, journal_entry.",
        )
        .column("document_number", Text, "The document's number.")
        .column(
            "reverses_posting_id",
            Uuid,
            "The posting this one reverses, if it is a reversal.",
        )
        .column("account_id", Uuid, "The account's id.")
        .column("account_code", Text, "The account's number.")
        .column("account_name", Text, "The account's name.")
        .column(
            "account_type",
            Text,
            "asset, liability, equity, income or expense.",
        )
        .column("debit", Numeric, "Debit in the company's currency.")
        .column("credit", Numeric, "Credit in the company's currency.")
        .column("amount", Numeric, "Debit minus credit.")
        .column("currency", Text, "The transaction currency.")
        .column("txn_debit", Numeric, "Debit in the transaction currency.")
        .column("txn_credit", Numeric, "Credit in the transaction currency.")
        .column("fx_rate", Numeric, "The exchange rate used.")
        .column("memo", Text, "The entry's text.")
        .column(
            "dimension_set_id",
            Uuid,
            "The set of dimension values, if any.",
        )
        .column(
            "dimensions",
            Jsonb,
            "The dimension values, as an object from dimension code to value code.",
        )
        .column("created_at", Timestamp, "When it was posted."),
        ReportView::v1(
            "trial_balance",
            "One row per fiscal period and posting account with entries up to the period's \
             end: the balance before the period, its debits and credits, and the balance at \
             its end, in the company's currency.",
        )
        .company()
        .column("period_id", Uuid, "The fiscal period's id.")
        .column("period_name", Text, "The fiscal period's name.")
        .column("start_date", Date, "The period's first day.")
        .column("end_date", Date, "The period's last day.")
        .column("account_id", Uuid, "The account's id.")
        .column("account_code", Text, "The account's number.")
        .column("account_name", Text, "The account's name.")
        .column(
            "account_type",
            Text,
            "asset, liability, equity, income or expense.",
        )
        .column(
            "opening_balance",
            Numeric,
            "Debits minus credits before the period.",
        )
        .column("debit", Numeric, "Debits in the period.")
        .column("credit", Numeric, "Credits in the period.")
        .column(
            "closing_balance",
            Numeric,
            "Debits minus credits up to the period's end.",
        ),
    ]
}
