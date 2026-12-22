//! Formulation: least-cost recipes against a specification. See
//! "Formulation" in ARCHITECTURE.md.
//!
//! A recipe specification (manufacturing's `recipe_spec`) limits the
//! properties of a mix and the share or quantity of each ingredient.
//! `formulation.solve` reads it (`recipe_spec.get`), the ingredients'
//! property values on a day (`item_property.values`) and their current
//! cost (`stock.on_hand`, unless a cost is given), and finds the mix of
//! least cost by linear programming: the share of each ingredient, the
//! properties the mix comes to, the limits that hold it where it is with
//! what one more unit of each would cost (shadow prices), and, when no mix
//! meets every limit, which limits conflict and by how much each must give.
//! `formulation.save_as_bill` solves and writes the mix as a new version of
//! a bill of materials in force from a day (`bom.create_version`); its
//! preview solves and saves nothing.
//!
//! A silo-zone module: it imports no other module and names only the
//! kernel's tables. Everything it reads or writes of specifications,
//! items, stock and bills goes through their commands, by name, as the
//! caller.

use std::sync::Arc;

use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{
    Ctx, DynCommand, EntityMeta, Error, FieldMeta, FieldType, Migration, Module, Result, command,
};
use serde_json::Value;

mod commands;
pub mod solver;

/// Work recipes out.
pub const SOLVE: &str = "formulation:solve";
/// Save a recipe worked out as a bill of materials.
pub const SAVE: &str = "formulation:save";

pub struct FormulationModule;

impl Module for FormulationModule {
    fn name(&self) -> &'static str {
        "formulation"
    }

    fn label(&self) -> String {
        "Formulation".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![Migration {
            version: 1,
            name: "formulation",
            sql: include_str!("../migrations/0001_formulation.sql"),
        }]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        vec![
            EntityMeta::new("formulation_run", "Formulation")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(FieldMeta::new(
                    "spec_id",
                    "Specification",
                    FieldType::link("recipe_spec"),
                ))
                .field(FieldMeta::new(
                    "item_id",
                    "Product",
                    FieldType::link("item"),
                ))
                .field(FieldMeta::new(
                    "bom_id",
                    "Bill of materials",
                    FieldType::link("bom"),
                ))
                .field(FieldMeta::new("bom_code", "Bill code", FieldType::Text))
                .field(
                    FieldMeta::new("unit_cost", "Cost per unit", FieldType::Decimal).unit_price(),
                )
                .field(
                    FieldMeta::new("result", "Result", FieldType::Json)
                        .help("The problem as read and the mix found."),
                )
                .field(FieldMeta::new(
                    "created_by",
                    "Saved by",
                    FieldType::link("user"),
                ))
                .field(FieldMeta::new("created_at", "Saved", FieldType::Timestamp))
                .order_by(&["created_at"])
                .search(&["bom_code"])
                .company_field("company_id")
                .read_only(),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(commands::Solve), command(commands::SaveAsBill)]
    }
}

/// Run another module's command by name, as the caller, keeping where the
/// run came from; an action is previewed when this run's work will not
/// stay. Refused plainly when no installed module has it.
pub(crate) async fn call(ctx: &Ctx<'_>, name: &str, input: Value, action: bool) -> Result<Value> {
    call_keyed(ctx, name, input, action, None).await
}

/// [`call`] with an idempotency key: the command runs in a transaction of
/// its own, so a retry of the caller sends the same key and gets what the
/// first run did instead of doing it again.
pub(crate) async fn call_keyed(
    ctx: &Ctx<'_>,
    name: &str,
    input: Value,
    action: bool,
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
            preview: action && ctx.is_trial(),
            idempotency_key: key,
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
}
