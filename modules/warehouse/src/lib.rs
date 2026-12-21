//! erpcraft warehouse: put away, pick, move and replenish (#21). See
//! "Warehouse work" in ARCHITECTURE.md.
//!
//! The stock ledger knows what is where; this module is the walking part:
//! which shelf, in what order, and proof it was done. It keeps location
//! details (kind, capacity, map position, walking order, photo), put-away
//! rules, waves of picks and their tasks, replenishment rules, two-bin and
//! kanban cards, and supplies kept only as a level.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables. What it knows of stock, items, locations and orders it
//! asks through published commands (`stock.on_hand`, `stock.lots`,
//! `stock.lot_proposal`, `stock.reservations`, `entity.list`,
//! `document.get`), as the caller; every movement is a stock command run
//! as the caller (`stock_transfer.post`, `stock_hu.*`, `stock_count.start`,
//! `sales_order.deliver`), so the caller's rights, the ledger's checks and
//! its holds apply. Containers are the stock ledger's handling units.

use std::sync::Arc;

use erpcraft_kernel::events::EventSpec;
use erpcraft_kernel::scan::{ScanAction, ScanKey};
use erpcraft_kernel::screen::ScreenSpec;
use erpcraft_kernel::{
    DynCommand, EntityMeta, Error, FieldMeta, FieldType, Migration, Module, Registry, Result,
    command,
};
use serde_json::{Map, Value};

mod ask;
mod container;
mod kanban;
mod moves;
mod pick;
mod putaway;
mod replenish;
mod scan;
mod screens;
mod supply;
mod task;

pub use task::TaskView;

/// Release orders to be picked.
pub const RELEASE: &str = "pick_wave:release";
/// Hand a picked wave over to delivery.
pub const DELIVER: &str = "pick_wave:deliver";
/// Claim, confirm and short tasks: pick and replenish.
pub const WORK: &str = "warehouse_task:work";
/// Give back anyone's task and cancel tasks.
pub const SUPERVISE: &str = "warehouse_task:supervise";
/// Put goods away.
pub const PUT_AWAY: &str = "putaway:confirm";
/// Make replenishment tasks.
pub const REPLENISH: &str = "replenishment_rule:run";
/// Move and nest containers.
pub const CONTAINER: &str = "container:move";
/// Scan a kanban card empty or full.
pub const KANBAN: &str = "kanban_card:scan";
/// Report a supply's level.
pub const SUPPLY: &str = "supply_item:report";
/// Read location details and the floor map.
pub const READ: &str = "location_detail:read";

pub struct WarehouseModule;

impl Module for WarehouseModule {
    fn name(&self) -> &'static str {
        "warehouse"
    }

    fn label(&self) -> String {
        "Warehouse".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "warehouse",
                sql: include_str!("../migrations/0001_warehouse.sql"),
            },
            Migration {
                version: 2,
                name: "replenish",
                sql: include_str!("../migrations/0002_replenish.sql"),
            },
            Migration {
                version: 3,
                name: "moves",
                sql: include_str!("../migrations/0003_moves.sql"),
            },
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        entities()
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(putaway::Suggest),
            command(putaway::Confirm),
            command(pick::Release),
            command(task::Claim),
            command(task::ConfirmPick),
            command(task::ConfirmReplenish),
            command(task::Short),
            command(task::Unclaim),
            command(task::Cancel),
            command(pick::Deliver),
            command(replenish::Run),
            command(kanban::ScanCard),
            command(kanban::Refill),
            command(supply::Report),
            command(container::MoveContainer),
            command(container::PackContainer),
            command(screens::Map),
        ]
    }

    fn events(&self) -> Vec<EventSpec> {
        vec![
            EventSpec::new(
                "warehouse.wave_picked",
                "Every task of a pick wave is done or short: its goods wait in their handling \
                 units for pick_wave.deliver.",
            )
            .payload::<task::WavePicked>()
            .emitted_by(&["pick.confirm", "pick.short", "warehouse_task.cancel"]),
            EventSpec::new(
                "warehouse.pick_short",
                "A pick found less than it was sent for. `short` is what is missing at the \
                 location; `count_id` the stock count started there, if one was.",
            )
            .payload::<task::PickShort>()
            .emitted_by(&["pick.short"]),
            EventSpec::new(
                "warehouse.kanban_empty",
                "A kanban or two-bin card was scanned empty and its quantity ordered again: \
                 `task_id` for a move from another location, `order_id` for a draft purchase \
                 order.",
            )
            .payload::<kanban::KanbanEmpty>()
            .emitted_by(&["kanban.scan"]),
            EventSpec::new(
                "warehouse.supply_level",
                "A supply's level changed: enough, low or out. A wire can tell whoever buys \
                 it.",
            )
            .payload::<supply::SupplyLevel>()
            .emitted_by(&["supply.report"]),
        ]
    }

    fn screens(&self) -> Vec<ScreenSpec> {
        screens::screens()
    }

    fn scan_actions(&self) -> Vec<ScanAction> {
        scan::actions()
    }

    fn scan_keys(&self) -> Vec<ScanKey> {
        vec![
            ScanKey::new("pick_wave", "code"),
            ScanKey::new("kanban_card", "code"),
            ScanKey::new("supply_item", "code"),
        ]
    }
}

fn entities() -> Vec<EntityMeta> {
    let company = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .required()
            .immutable()
    };
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    let location =
        |name: &str, label: &str| FieldMeta::new(name, label, FieldType::link("warehouse"));
    let item = || FieldMeta::new("item_id", "Item", FieldType::link("item"));
    let qty = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::Decimal).quantity();
    let user =
        |name: &str, label: &str| FieldMeta::new(name, label, FieldType::link("user")).readonly();
    vec![
        EntityMeta::new("location_detail", "Location details")
            .field(company())
            .field(
                location("location_id", "Location")
                    .required()
                    .immutable()
                    .help("The stock location (a warehouse or a bin inside one) this describes."),
            )
            .field(
                FieldMeta::new(
                    "kind",
                    "Kind",
                    FieldType::options(&[
                        "storage",
                        "pick",
                        "bulk",
                        "staging",
                        "dock",
                        "component_bin",
                    ]),
                )
                .help(
                    "pick: picked from; bulk: reserve that fills picking locations; staging and \
                     dock: goods wait there and are never proposed for picking or put away; \
                     component_bin: a bin at a work place, filled by replenishment.",
                ),
            )
            .field(qty("capacity", "Capacity").help(
                "How much it holds, in stock units of whatever is in it; no limit when empty. \
                 Put away suggests only locations with room.",
            ))
            .field(
                FieldMeta::new("map_x", "Map x", FieldType::Decimal)
                    .quantity()
                    .help("Across, on the floor map."),
            )
            .field(
                FieldMeta::new("map_y", "Map y", FieldType::Decimal)
                    .quantity()
                    .help("Down, on the floor map."),
            )
            .field(
                FieldMeta::new("floor", "Floor", FieldType::Text)
                    .help("Which map: a floor or a hall."),
            )
            .field(
                FieldMeta::new("walk_seq", "Walking order", FieldType::Int)
                    .help("Its place on the walking route: picks are sorted by it, lowest first."),
            )
            .field(
                FieldMeta::new("photo_attachment_id", "Photo", FieldType::Uuid)
                    .help("The id of an attachment (attachment.add) showing the location."),
            )
            .field(FieldMeta::new("note", "Note", FieldType::Text))
            .field(created())
            .order_by(&["walk_seq", "created_at"])
            .company_field("company_id")
            .validator(validate_detail),
        EntityMeta::new("putaway_rule", "Put-away rule")
            .field(company())
            .field(item().help("The item it is for; every item when empty."))
            .field(location("location_id", "Location").required())
            .field(
                FieldMeta::new("priority", "Priority", FieldType::Int)
                    .help("Lower first, when several rules name an item."),
            )
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["priority", "created_at"])
            .active_field("active")
            .company_field("company_id"),
        EntityMeta::new("putaway", "Put away")
            .field(company())
            .field(item())
            .field(FieldMeta::new(
                "hu_id",
                "Handling unit",
                FieldType::link("stock_hu"),
            ))
            .field(qty("qty", "Quantity"))
            .field(FieldMeta::new("lots", "Lots", FieldType::Json))
            .field(location("from_location_id", "From"))
            .field(location("to_location_id", "To"))
            .field(location("suggested_location_id", "Suggested"))
            .field(FieldMeta::new(
                "moved_by_id",
                "Moved by document",
                FieldType::Uuid,
            ))
            .field(user("done_by", "Done by"))
            .field(
                FieldMeta::new("status", "Status", FieldType::options(&["pending", "done"]))
                    .help("pending: its move was asked for and not yet recorded done."),
            )
            .field(created())
            .order_by(&["created_at"])
            .read_only()
            .company_field("company_id"),
        EntityMeta::new("pick_wave", "Pick wave")
            .field(company())
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new(
                "status",
                "Status",
                FieldType::options(&["open", "picked", "handed_over", "delivered", "cancelled"]),
            ))
            .field(FieldMeta::new("order_ids", "Orders", FieldType::Json))
            .field(FieldMeta::new("deliveries", "Deliveries", FieldType::Json))
            .field(user("created_by", "Released by"))
            .field(created())
            .field(FieldMeta::new(
                "delivered_at",
                "Delivered",
                FieldType::Timestamp,
            ))
            .order_by(&["created_at"])
            .search(&["code"])
            .display(&["code"])
            .read_only()
            .company_field("company_id"),
        EntityMeta::new("warehouse_task", "Warehouse task")
            .field(company())
            .field(FieldMeta::new(
                "kind",
                "Kind",
                FieldType::options(&["pick", "replenish"]),
            ))
            .field(FieldMeta::new(
                "wave_id",
                "Wave",
                FieldType::link("pick_wave"),
            ))
            .field(FieldMeta::new("seq", "Step", FieldType::Int))
            .field(FieldMeta::new("order_id", "Order", FieldType::Uuid))
            .field(FieldMeta::new(
                "order_number",
                "Order number",
                FieldType::Text,
            ))
            .field(FieldMeta::new(
                "order_line_id",
                "Order line",
                FieldType::Uuid,
            ))
            .field(item())
            .field(FieldMeta::new("item_code", "Item code", FieldType::Text))
            .field(FieldMeta::new("lot", "Lot", FieldType::Text))
            .field(FieldMeta::new("expiry_date", "Expires", FieldType::Date))
            .field(location("from_location_id", "From"))
            .field(FieldMeta::new(
                "from_location_code",
                "From code",
                FieldType::Text,
            ))
            .field(location("to_location_id", "To"))
            .field(FieldMeta::new(
                "to_location_code",
                "To code",
                FieldType::Text,
            ))
            .field(FieldMeta::new(
                "rule_id",
                "Rule",
                FieldType::link("replenishment_rule"),
            ))
            .field(FieldMeta::new(
                "card_id",
                "Card",
                FieldType::link("kanban_card"),
            ))
            .field(qty("qty", "Quantity"))
            .field(qty("qty_done", "Done"))
            .field(qty("qty_short", "Short"))
            .field(FieldMeta::new(
                "status",
                "Status",
                FieldType::options(&["open", "done", "short", "cancelled"]),
            ))
            .field(user("claimed_by", "Claimed by"))
            .field(FieldMeta::new(
                "claimed_at",
                "Claimed",
                FieldType::Timestamp,
            ))
            .field(FieldMeta::new(
                "confirmations",
                "Confirmations",
                FieldType::Json,
            ))
            .field(FieldMeta::new("count_id", "Stock count", FieldType::Uuid))
            .field(FieldMeta::new("done_at", "Done", FieldType::Timestamp))
            .field(user("cancelled_by", "Cancelled by"))
            .field(FieldMeta::new(
                "cancel_reason",
                "Why cancelled",
                FieldType::Text,
            ))
            .field(created())
            .order_by(&["wave_id", "seq"])
            .search(&["item_code", "order_number", "from_location_code"])
            .read_only()
            .company_field("company_id"),
        EntityMeta::new("replenishment_rule", "Replenishment rule")
            .field(company())
            .field(item().required())
            .field(
                location("location_id", "Fill")
                    .required()
                    .help("The picking location or component bin kept filled."),
            )
            .field(
                location("from_location_id", "From")
                    .required()
                    .help("Where its goods come from: bulk reserve, a store."),
            )
            .field(
                qty("min_qty", "Low mark").required().help(
                    "replenish.run makes a task when less than this is there and on its way.",
                ),
            )
            .field(
                qty("max_qty", "Full mark")
                    .required()
                    .help("What the task fills it up to."),
            )
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["created_at"])
            .active_field("active")
            .company_field("company_id")
            .validator(validate_rule),
        EntityMeta::new("kanban_card", "Kanban card")
            .field(company())
            .field(
                FieldMeta::new("code", "Code", FieldType::Text)
                    .required()
                    .help("What is printed on the card and scanned."),
            )
            .field(item().required())
            .field(location("location_id", "Bin").required())
            .field(
                qty("qty", "Quantity")
                    .required()
                    .help("What one card orders."),
            )
            .field(
                FieldMeta::new(
                    "source",
                    "Comes from",
                    FieldType::options(&["transfer", "purchase"]),
                )
                .help(
                    "transfer: a task moves it from from_location_id; purchase: a draft \
                         purchase order to vendor_id.",
                ),
            )
            .field(location("from_location_id", "From"))
            .field(FieldMeta::new(
                "vendor_id",
                "Vendor",
                FieldType::link("vendor"),
            ))
            .field(FieldMeta::new("unit_price", "Unit price", FieldType::Decimal).unit_price())
            .field(
                FieldMeta::new("status", "Status", FieldType::options(&["full", "empty"]))
                    .readonly(),
            )
            .field(FieldMeta::new("emptied_at", "Emptied", FieldType::Timestamp).readonly())
            .field(FieldMeta::new("times_emptied", "Times emptied", FieldType::Int).readonly())
            .field(FieldMeta::new("order_id", "Order", FieldType::Uuid).readonly())
            .field(FieldMeta::new("task_id", "Task", FieldType::link("warehouse_task")).readonly())
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code"])
            .display(&["code"])
            .active_field("active")
            .company_field("company_id")
            .validator(validate_card),
        EntityMeta::new("supply_item", "Supply")
            .field(company())
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(FieldMeta::new("place", "Kept at", FieldType::Text))
            .field(
                FieldMeta::new(
                    "level",
                    "Level",
                    FieldType::options(&["enough", "low", "out"]),
                )
                .readonly()
                .help("Changed with supply.report, which tells whoever listens."),
            )
            .field(
                FieldMeta::new("level_changed_at", "Level changed", FieldType::Timestamp)
                    .readonly(),
            )
            .field(user("level_changed_by", "Changed by"))
            .field(FieldMeta::new("note", "Note", FieldType::Text))
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name"])
            .display(&["name"])
            .active_field("active")
            .company_field("company_id"),
    ]
}

// ------------------------------------------------------------- validators

fn number(data: &Map<String, Value>, field: &str) -> Option<f64> {
    match data.get(field)? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_f64(),
        _ => None,
    }
}

fn validate_detail(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    if number(data, "capacity").is_some_and(|c| c < 0.0) {
        return Err(Error::field("capacity", "must not be below zero"));
    }
    Ok(())
}

fn validate_rule(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    if let (Some(min), Some(max)) = (number(data, "min_qty"), number(data, "max_qty"))
        && max <= min
    {
        return Err(Error::field("max_qty", "must be above the low mark"));
    }
    if number(data, "min_qty").is_some_and(|m| m < 0.0) {
        return Err(Error::field("min_qty", "must not be below zero"));
    }
    if let (Some(a), Some(b)) = (data.get("location_id"), data.get("from_location_id"))
        && !a.is_null()
        && a == b
    {
        return Err(Error::field(
            "from_location_id",
            "must be another location than the one it fills",
        ));
    }
    Ok(())
}

fn validate_card(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    if number(data, "qty").is_some_and(|q| q <= 0.0) {
        return Err(Error::field("qty", "must be above zero"));
    }
    let given = |f: &str| data.get(f).is_some_and(|v| !v.is_null());
    match data.get("source").and_then(Value::as_str) {
        Some("purchase") if !given("vendor_id") => Err(Error::field(
            "vendor_id",
            "is needed for a card bought from a vendor",
        )),
        Some("transfer") | None if data.contains_key("source") && !given("from_location_id") => {
            Err(Error::field(
                "from_location_id",
                "is needed for a card filled from another location",
            ))
        }
        _ => Ok(()),
    }
}
