//! Quality: inspection plans, inspections, nonconformances and their
//! dispositions (#7). See "Quality" in ARCHITECTURE.md.
//!
//! An inspection plan says what to check of an item (its characteristics:
//! a measure against a nominal and tolerances, or an attribute that passes
//! or fails, with a unit, a method and a sample size) and when: at
//! receipt, on the first piece of an operation, in process or on the
//! finished goods. An inspection is one check by a plan: results are
//! recorded per characteristic and sample, kept as recorded, and
//! completing it passes or fails it. A plan can require a person's
//! signature to complete, through a task (when a module that keeps tasks
//! is installed).
//!
//! While an inspection is open, what it inspects is held, through the
//! stock ledger's holds (`stock_hold.place`) or, for a first piece,
//! through the production order's (`production_order.hold_operation`): a
//! held lot cannot be issued, and a held operation takes no report. Each
//! inspection and nonconformance holds as a holder of its own and releases
//! only its own hold, so a person's hold and other records' holds stay. A
//! pass releases it. A failure opens a nonconformance, which holds the
//! goods (and a first piece's operation) in the inspection's place. A
//! nonconformance is disposed of, in parts if need be: use as is (by
//! someone who had no hand in finding it; releases the hold), scrap (posts
//! a stock adjustment), return to the vendor (posts a purchase return) or
//! rework (opens an inspection of the reworked goods, whose pass releases
//! them). A plan can also hold goods as they are received, in the
//! posting's own transaction (`inspection_plan.hold_on_receipt`).
//!
//! When goods come in by a purchase receipt or by production, the module's
//! subscriber opens the inspections the item's plans call for, as the user
//! the company's quality settings name.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables. Everything it does to stock, purchasing, production
//! and tasks goes through their commands, by name, when installed.

use std::sync::Arc;

use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{
    Actor, Ctx, DynCommand, EntityMeta, Error, FieldMeta, FieldType, Migration, Module, Registry,
    Result, Subscriber, command,
};
use serde_json::{Map, Value};
use uuid::Uuid;

mod disposition;
mod holds;
mod inspection;
mod properties;
mod receive;
mod scan;
mod settings;
mod subscriber;

/// Change the company's quality settings and plans, and cancel
/// inspections.
pub const MANAGE: &str = "quality:manage";
/// Open inspections, record their results and complete them.
pub const INSPECT: &str = "inspection:record";
/// Raise a nonconformance by hand.
pub const RAISE: &str = "nonconformance:raise";
/// Decide what becomes of nonconforming goods.
pub const DISPOSE: &str = "nonconformance:dispose";
/// Read inspections.
pub const READ: &str = "inspection:read";

/// The stages an inspection plan applies at.
pub const STAGES: [&str; 4] = ["receipt", "first_piece", "in_process", "final"];

pub struct QualityModule;

impl Module for QualityModule {
    fn name(&self) -> &'static str {
        "quality"
    }

    fn label(&self) -> String {
        "Quality".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    /// Signatures are asked of a module that keeps tasks; the rest is
    /// asked by command name of whatever keeps stock, purchasing and
    /// production.
    fn optional_dependencies(&self) -> Vec<&'static str> {
        vec!["tasks"]
    }

    fn owned_resources(&self) -> Vec<erpcraft_kernel::OwnedResource> {
        vec![erpcraft_kernel::OwnedResource::new(
            "quality_settings",
            "quality_settings",
            "company_id",
        )]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "quality",
                sql: include_str!("../migrations/0001_quality.sql"),
            },
            Migration {
                version: 2,
                name: "property_results",
                sql: include_str!("../migrations/0002_property_results.sql"),
            },
        ]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        entities()
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(settings::Configure),
            command(settings::Show),
            command(inspection::Open),
            command(inspection::OpenFor),
            command(inspection::Record),
            command(inspection::Complete),
            command(inspection::Cancel),
            command(disposition::Raise),
            command(disposition::Dispose),
            command(receive::HoldOnReceipt),
        ]
    }

    fn subscribers(&self) -> Vec<Arc<dyn Subscriber>> {
        vec![Arc::new(subscriber::Inspector)]
    }

    fn scan_actions(&self) -> Vec<erpcraft_kernel::scan::ScanAction> {
        scan::actions()
    }
}

fn entities() -> Vec<EntityMeta> {
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    let company = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .required()
            .immutable()
    };
    let inherited = || {
        FieldMeta::new("company_id", "Company", FieldType::link("company"))
            .immutable()
            .help("The parent's company; filled in from it.")
    };
    let stage = || {
        FieldMeta::new(
            "stage",
            "Stage",
            FieldType::labelled(&[
                ("receipt", "Receipt"),
                ("first_piece", "First piece"),
                ("in_process", "In process"),
                ("final", "Final"),
            ]),
        )
    };
    let user = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::link("user"));
    let goods = |meta: EntityMeta| {
        meta.field(FieldMeta::new("item_id", "Item", FieldType::link("item")))
            .field(FieldMeta::new("source_type", "Source", FieldType::Text))
            .field(FieldMeta::new(
                "source_id",
                "Source document",
                FieldType::Uuid,
            ))
            .field(FieldMeta::new(
                "order_id",
                "Production order",
                FieldType::Uuid,
            ))
            .field(FieldMeta::new("line_no", "Operation", FieldType::Int))
            .field(FieldMeta::new(
                "warehouse_id",
                "Warehouse",
                FieldType::link("warehouse"),
            ))
            .field(FieldMeta::new(
                "lot_id",
                "Lot",
                FieldType::link("stock_lot"),
            ))
            .field(FieldMeta::new("lot_code", "Lot number", FieldType::Text))
            .field(FieldMeta::new(
                "hu_id",
                "Handling unit",
                FieldType::link("stock_hu"),
            ))
            .field(FieldMeta::new("qty", "Quantity", FieldType::Decimal).quantity())
    };
    vec![
        EntityMeta::new("inspection_plan", "Inspection plan")
            .field(company())
            .field(FieldMeta::new("code", "Code", FieldType::Text).required())
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(
                FieldMeta::new("item_id", "Item", FieldType::link("item"))
                    .required()
                    .help("The item it inspects."),
            )
            .field(stage().required().help(
                "When it applies: receipt (goods received from a vendor), first_piece (the \
                 first unit of an operation), in_process (during an operation, opened by \
                 hand) or final (goods received from production).",
            ))
            .field(
                FieldMeta::new("operation_seq", "Operation", FieldType::Int).help(
                    "For first_piece and in_process: the operation's sequence number on the \
                     routing; every operation when empty.",
                ),
            )
            .field(
                FieldMeta::new("sample_size", "Sample size", FieldType::Int)
                    .help("Samples to record for each characteristic; 1 when left out."),
            )
            .field(
                FieldMeta::new("hold", "Hold while open", FieldType::Bool).help(
                    "Hold the goods (their lot or handling unit) or, for a first piece, the \
                 operation while the inspection is open. On unless turned off.",
                ),
            )
            .field(
                FieldMeta::new("sign_off", "Signature", FieldType::Bool).help(
                    "Completing an inspection takes a person's signature, given on a task to \
                 whoever holds the signer role. Needs a module that keeps tasks.",
                ),
            )
            .field(
                FieldMeta::new("signer_role_id", "Signer role", FieldType::link("role"))
                    .help("Who signs an inspection off: whoever holds this role."),
            )
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name"])
            .active_field("active")
            .company_field("company_id")
            .validator(validate_plan),
        EntityMeta::new("inspection_characteristic", "Characteristic")
            .field(
                FieldMeta::new("plan_id", "Plan", FieldType::link("inspection_plan"))
                    .required()
                    .immutable(),
            )
            .field(FieldMeta::new("position", "Position", FieldType::Int))
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(
                FieldMeta::new(
                    "kind",
                    "Kind",
                    FieldType::labelled(&[("measure", "Measure"), ("attribute", "Attribute")]),
                )
                .help(
                    "measure: a number against the nominal and its tolerances; attribute: \
                     passes or fails. measure when left out.",
                ),
            )
            .field(
                FieldMeta::new("nominal", "Nominal", FieldType::Decimal)
                    .quantity()
                    .unit_in("unit")
                    .help("The value aimed at; required for a measure."),
            )
            .field(
                FieldMeta::new("tolerance_minus", "Tolerance below", FieldType::Decimal)
                    .quantity()
                    .unit_in("unit")
                    .help("How far below the nominal a measure may be; 0 when empty."),
            )
            .field(
                FieldMeta::new("tolerance_plus", "Tolerance above", FieldType::Decimal)
                    .quantity()
                    .unit_in("unit")
                    .help("How far above the nominal a measure may be; 0 when empty."),
            )
            .field(FieldMeta::new("unit", "Unit", FieldType::Text))
            .field(
                FieldMeta::new("method", "Method", FieldType::Text)
                    .help("How to check it: the gauge, the test, the standard."),
            )
            .field(
                FieldMeta::new("sample_size", "Sample size", FieldType::Int)
                    .help("Samples to record; the plan's sample size when empty."),
            )
            .field(
                FieldMeta::new("property_code", "Sets property", FieldType::Text).help(
                    "The code of an item property this characteristic measures: when an \
                     inspection by the plan passes, the mean of its results becomes the \
                     item's value of that property (item_property.record).",
                ),
            )
            .field(
                FieldMeta::new("required", "Required", FieldType::Bool).help(
                    "Every sample must be recorded before the inspection completes. On \
                     unless turned off.",
                ),
            )
            .field(inherited())
            .field(created())
            .order_by(&["plan_id", "position"])
            .search(&["name"])
            .child_of("inspection_plan", "plan_id")
            .company_field("company_id")
            .validator(validate_characteristic),
        goods(
            EntityMeta::new("inspection", "Inspection")
                .field(company())
                .field(FieldMeta::new(
                    "plan_id",
                    "Plan",
                    FieldType::link("inspection_plan"),
                ))
                .field(stage())
                .field(FieldMeta::new(
                    "status",
                    "Status",
                    FieldType::labelled(&[
                        ("open", "Open"),
                        ("awaiting_signature", "Awaiting signature"),
                        ("passed", "Passed"),
                        ("failed", "Failed"),
                        ("cancelled", "Cancelled"),
                    ]),
                )),
        )
        .field(FieldMeta::new("held_lot", "Holds the lot", FieldType::Bool))
        .field(FieldMeta::new(
            "held_hu",
            "Holds the handling unit",
            FieldType::Bool,
        ))
        .field(FieldMeta::new(
            "held_step",
            "Holds the operation",
            FieldType::Bool,
        ))
        .field(FieldMeta::new(
            "reinspects_id",
            "Inspects again",
            FieldType::link("inspection"),
        ))
        .field(FieldMeta::new("task_id", "Signature task", FieldType::Uuid))
        .field(user("signed_by", "Signed by"))
        .field(FieldMeta::new("note", "Note", FieldType::Text))
        .field(user("opened_by", "Opened by"))
        .field(FieldMeta::new("opened_at", "Opened", FieldType::Timestamp))
        .field(user("decided_by", "Decided by"))
        .field(FieldMeta::new(
            "decided_at",
            "Decided",
            FieldType::Timestamp,
        ))
        .order_by(&["opened_at"])
        .search(&["lot_code", "note"])
        .company_field("company_id")
        .read_only(),
        EntityMeta::new("inspection_result", "Inspection result")
            .field(FieldMeta::new(
                "inspection_id",
                "Inspection",
                FieldType::link("inspection"),
            ))
            .field(FieldMeta::new(
                "characteristic_id",
                "Characteristic",
                FieldType::link("inspection_characteristic"),
            ))
            .field(FieldMeta::new("sample_no", "Sample", FieldType::Int))
            .field(FieldMeta::new("value", "Value", FieldType::Decimal).quantity())
            .field(FieldMeta::new("passed", "Passed", FieldType::Bool))
            .field(FieldMeta::new("note", "Note", FieldType::Text))
            .field(user("recorded_by", "Recorded by"))
            .field(user("acting_user_id", "Person at the device"))
            .field(FieldMeta::new(
                "recorded_at",
                "Recorded",
                FieldType::Timestamp,
            ))
            .field(inherited())
            .order_by(&["inspection_id", "recorded_at"])
            .child_of("inspection", "inspection_id")
            .company_field("company_id")
            .read_only(),
        goods(
            EntityMeta::new("nonconformance", "Nonconformance")
                .field(company())
                .field(FieldMeta::new(
                    "inspection_id",
                    "Inspection",
                    FieldType::link("inspection"),
                ))
                .field(FieldMeta::new(
                    "description",
                    "Description",
                    FieldType::Text,
                ))
                .field(FieldMeta::new(
                    "status",
                    "Status",
                    FieldType::labelled(&[("open", "Open"), ("closed", "Closed")]),
                )),
        )
        .field(FieldMeta::new("held_lot", "Holds the lot", FieldType::Bool))
        .field(FieldMeta::new(
            "held_hu",
            "Holds the handling unit",
            FieldType::Bool,
        ))
        .field(FieldMeta::new(
            "held_step",
            "Holds the operation",
            FieldType::Bool,
        ))
        .field(user("raised_by", "Raised by"))
        .field(FieldMeta::new("raised_at", "Raised", FieldType::Timestamp))
        .field(FieldMeta::new("closed_at", "Closed", FieldType::Timestamp))
        .order_by(&["raised_at"])
        .search(&["description", "lot_code"])
        .company_field("company_id")
        .read_only(),
        EntityMeta::new("disposition", "Disposition")
            .field(FieldMeta::new(
                "nonconformance_id",
                "Nonconformance",
                FieldType::link("nonconformance"),
            ))
            .field(FieldMeta::new(
                "kind",
                "Kind",
                FieldType::labelled(&[
                    ("use_as_is", "Use as is"),
                    ("rework", "Rework"),
                    ("return_to_vendor", "Return to vendor"),
                    ("scrap", "Scrap"),
                ]),
            ))
            .field(FieldMeta::new("qty", "Quantity", FieldType::Decimal).quantity())
            .field(FieldMeta::new("reason", "Reason", FieldType::Text))
            .field(FieldMeta::new("document_id", "Document", FieldType::Uuid))
            .field(FieldMeta::new(
                "reinspection_id",
                "Inspection of the rework",
                FieldType::link("inspection"),
            ))
            .field(user("decided_by", "Decided by"))
            .field(user("acting_user_id", "Person at the device"))
            .field(FieldMeta::new(
                "decided_at",
                "Decided",
                FieldType::Timestamp,
            ))
            .field(inherited())
            .order_by(&["nonconformance_id", "decided_at"])
            .child_of("nonconformance", "nonconformance_id")
            .company_field("company_id")
            .read_only(),
    ]
}

// ------------------------------------------------------------- validators

fn given(data: &Map<String, Value>, field: &str) -> bool {
    data.get(field).is_some_and(|v| !v.is_null())
}

fn validate_plan(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    check_plan(data)
}

fn check_plan(data: &Map<String, Value>) -> Result<()> {
    if let Some(stage) = data.get("stage").and_then(Value::as_str)
        && given(data, "operation_seq")
        && !["first_piece", "in_process"].contains(&stage)
    {
        return Err(Error::field(
            "operation_seq",
            "only a first_piece or in_process plan names an operation",
        ));
    }
    if data.get("sign_off").and_then(Value::as_bool) == Some(true)
        && data.contains_key("signer_role_id")
        && !given(data, "signer_role_id")
    {
        return Err(Error::field(
            "signer_role_id",
            "a plan that takes a signature names the role that signs",
        ));
    }
    if let Some(size) = data.get("sample_size").and_then(Value::as_i64)
        && !(1..=1000).contains(&size)
    {
        return Err(Error::field("sample_size", "must be between 1 and 1000"));
    }
    Ok(())
}

fn validate_characteristic(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    check_characteristic(data)
}

fn check_characteristic(data: &Map<String, Value>) -> Result<()> {
    let attribute = data.get("kind").and_then(Value::as_str) == Some("attribute");
    if !attribute && data.contains_key("nominal") && !given(data, "nominal") {
        return Err(Error::field("nominal", "a measure needs a nominal value"));
    }
    if let Some(size) = data.get("sample_size").and_then(Value::as_i64)
        && !(1..=1000).contains(&size)
    {
        return Err(Error::field("sample_size", "must be between 1 and 1000"));
    }
    Ok(())
}

// ----------------------------------------------------------------- people

/// The person behind the actor: the person at a device, else the actor.
pub(crate) fn person(actor: &Actor) -> Uuid {
    actor.acting_user_id().unwrap_or(actor.user_id)
}

/// Text from a person: control characters out, at most `max` characters,
/// trimmed; `None` when nothing is left.
pub(crate) fn clean(text: Option<String>, max: usize) -> Option<String> {
    text.map(|t| {
        t.chars()
            .filter(|c| !c.is_control())
            .take(max)
            .collect::<String>()
            .trim()
            .to_owned()
    })
    .filter(|t| !t.is_empty())
}

/// Run another module's command by name, as the caller, in a transaction
/// of its own, keeping where the run came from. Refused plainly when no
/// installed module has it.
pub(crate) async fn call(
    ctx: &Ctx<'_>,
    name: &str,
    input: Value,
    key: Option<String>,
) -> Result<Value> {
    if !ctx.kernel.registry().has_command(name) {
        return Err(Error::state(format!(
            "no installed module provides {name}: this cannot be done here"
        )));
    }
    execute(
        ctx.kernel,
        ctx.actor,
        name,
        input,
        Options {
            idempotency_key: key,
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_plan_names_an_operation_only_for_an_operation() {
        let registry_free = |v| check_plan(&map(v));
        assert!(registry_free(json!({ "stage": "first_piece", "operation_seq": 10 })).is_ok());
        assert!(registry_free(json!({ "stage": "receipt", "operation_seq": 10 })).is_err());
        assert!(registry_free(json!({ "sign_off": true, "signer_role_id": null })).is_err());
        assert!(registry_free(json!({ "sample_size": 0 })).is_err());
    }

    #[test]
    fn a_measure_needs_its_nominal() {
        let check = |v| check_characteristic(&map(v));
        assert!(check(json!({ "kind": "measure", "nominal": null })).is_err());
        assert!(check(json!({ "kind": "attribute", "nominal": null })).is_ok());
        assert!(check(json!({ "nominal": "10.0" })).is_ok());
    }
}
