//! The stock ledger's views of the reporting contract
//! (`migrations/0023_report_views.sql`). See
//! [`erpcraft_kernel::report_view`].

use erpcraft_kernel::report_view::{ReportType::*, ReportView};

fn item(view: ReportView) -> ReportView {
    view.column("item_id", Uuid, "The item's id.")
        .column("item_code", Text, "The item's code.")
        .column("item_name", Text, "The item's name.")
        .column(
            "uom",
            Text,
            "The item's stock unit, which quantities are in.",
        )
}

pub(crate) fn views() -> Vec<ReportView> {
    vec![
        ReportView::v1(
            "item",
            "One row per item. Items belong to no company: a role that may see any company \
             sees them all.",
        )
        .column("item_id", Uuid, "The item's id.")
        .column("item_code", Text, "The item's code.")
        .column("item_name", Text, "The item's name.")
        .column("uom", Text, "Its stock unit.")
        .column("tracking", Text, "none, lot or serial.")
        .column("weight", Numeric, "Its weight per stock unit, if known.")
        .column(
            "shelf_life_days",
            Integer,
            "Days from making to expiry, if it expires.",
        )
        .column("active", Boolean, "Whether it may still be used.")
        .custom("item"),
        ReportView::v1(
            "warehouse",
            "One row per warehouse or storage location of a company.",
        )
        .company()
        .column("warehouse_id", Uuid, "The warehouse's id.")
        .column("warehouse_code", Text, "The warehouse's code.")
        .column("warehouse_name", Text, "The warehouse's name.")
        .column("site_id", Uuid, "The site it is at, if any.")
        .column("site_code", Text, "The site's code.")
        .column("parent_id", Uuid, "The location it is inside, if any.")
        .column("parent_code", Text, "That location's code.")
        .column("transit", Boolean, "Whether it holds goods on their way.")
        .column("usable", Boolean, "Whether stock in it may be used.")
        .column("pickable", Boolean, "Whether stock may be picked from it.")
        .column("active", Boolean, "Whether it is still in use.")
        .custom("warehouse")
        .column(
            "held_by_party_type",
            Text,
            "customer or vendor: the kind of party holding it, if any.",
        )
        .column(
            "held_by_party_id",
            Uuid,
            "The party at whose place the company's goods are kept, if not its own.",
        ),
        item(
            ReportView::v1(
                "stock_on_hand",
                "One row per item and warehouse with stock or stock value: the quantity and \
                 its value in the company's currency.",
            )
            .company(),
        )
        .column("warehouse_id", Uuid, "The warehouse's id.")
        .column("warehouse_code", Text, "The warehouse's code.")
        .column("warehouse_name", Text, "The warehouse's name.")
        .column("qty", Numeric, "Quantity on hand, in the item's unit.")
        .column("value", Numeric, "Its value.")
        .column("last_cost", Numeric, "The unit cost of the last receipt.")
        .column(
            "held_by_party_type",
            Text,
            "customer or vendor: the kind of party holding the warehouse, if any.",
        )
        .column(
            "held_by_party_id",
            Uuid,
            "The party at whose place the goods are kept, if not the company's own.",
        ),
        item(
            ReportView::v1(
                "stock_on_hand_lot",
                "One row per lot, item and warehouse with stock. The lots of an item and \
                 warehouse add up to its tracked quantity in stock_on_hand.",
            )
            .company(),
        )
        .column("warehouse_id", Uuid, "The warehouse's id.")
        .column("warehouse_code", Text, "The warehouse's code.")
        .column("lot_id", Uuid, "The lot's id.")
        .column("lot_code", Text, "The lot's code.")
        .column(
            "lot_status",
            Text,
            "The lot's status, such as released or hold.",
        )
        .column("expiry_date", Date, "When the lot expires, if it does.")
        .column(
            "manufactured_date",
            Date,
            "When the lot was made, if known.",
        )
        .column("qty", Numeric, "Quantity on hand, in the item's unit.")
        .column(
            "lot_custom",
            Jsonb,
            "The custom fields of the lot, by field name.",
        ),
        ReportView::v1(
            "stock_on_hand_hu",
            "One row per handling unit (a pallet, a case), item, lot and warehouse with \
             stock: what is packed where.",
        )
        .company()
        .column("hu_id", Uuid, "The handling unit's id.")
        .column("hu_code", Text, "Its code, such as an SSCC.")
        .column("hu_kind", Text, "What it is: pallet, case.")
        .column("hu_status", Text, "released, hold or rejected.")
        .column(
            "parent_hu_id",
            Uuid,
            "The handling unit it is packed in, if any.",
        )
        .column("parent_hu_code", Text, "That handling unit's code.")
        .column("item_id", Uuid, "The item's id.")
        .column("item_code", Text, "The item's code.")
        .column("item_name", Text, "The item's name.")
        .column(
            "uom",
            Text,
            "The item's stock unit, which quantities are in.",
        )
        .column("warehouse_id", Uuid, "The warehouse's id.")
        .column("warehouse_code", Text, "The warehouse's code.")
        .column(
            "lot_id",
            Uuid,
            "The lot's id, if the item is tracked by lot.",
        )
        .column("lot_code", Text, "The lot's code.")
        .column("qty", Numeric, "Quantity in it, in the item's unit."),
        ReportView::v1(
            "stock_movement",
            "One row per posted stock-ledger entry: a quantity in (positive) or out \
             (negative) of a warehouse, its value in the company's currency, and the \
             balance after it. A reversal is an entry of its own.",
        )
        .company()
        .column("entry_id", Uuid, "The entry's id.")
        .column("posting_id", Uuid, "The posting it belongs to.")
        .column("line_no", Integer, "Its line within the posting.")
        .column("posting_date", Date, "The date it counts on.")
        .column("document_id", Uuid, "The document posted, if any.")
        .column(
            "doc_type",
            Text,
            "The document's type: purchase_receipt, sales_delivery.",
        )
        .column("document_number", Text, "The document's number.")
        .column("item_id", Uuid, "The item's id.")
        .column("item_code", Text, "The item's code.")
        .column("item_name", Text, "The item's name.")
        .column(
            "uom",
            Text,
            "The item's stock unit, which quantities are in.",
        )
        .column("warehouse_id", Uuid, "The warehouse's id.")
        .column("warehouse_code", Text, "The warehouse's code.")
        .column("qty", Numeric, "Quantity in (positive) or out (negative).")
        .column("value", Numeric, "Value in or out.")
        .column("unit_cost", Numeric, "Value per unit.")
        .column(
            "qty_after",
            Numeric,
            "Quantity of the item in the warehouse after it.",
        )
        .column(
            "value_after",
            Numeric,
            "Value of the item in the warehouse after it.",
        )
        .column(
            "variance",
            Numeric,
            "Value that went to a variance account instead.",
        )
        .column("revaluation", Boolean, "Whether it changes value only.")
        .column("hu_id", Uuid, "The handling unit moved, if any.")
        .column("hu_code", Text, "The handling unit's code.")
        .column(
            "cost_object_id",
            Uuid,
            "The cost object it was for, if any: a value in report_v1.dimension_value.",
        )
        .column(
            "reverses_entry_id",
            Uuid,
            "The entry this one reverses, if any.",
        )
        .column(
            "lots",
            Jsonb,
            "The lots moved, as an array of {lot_id, lot_code, qty}.",
        )
        .column("created_at", Timestamp, "When it was posted."),
    ]
}
