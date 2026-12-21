//! Zones, and turning a module off for one company.
//!
//! Modules live in one of two zones (see `ARCHITECTURE.md`, "Wires and
//! zones"):
//!
//! - **Ledger zone**, the default: modules whose work must agree in one
//!   transaction (an invoice, its stock and its entries). They call each
//!   other as declared dependencies, and cannot be turned off.
//! - **Silo zone**: modules that know nothing of each other. They reach
//!   others only through published commands, queries and events, react to
//!   others through wires, and can be turned off per company.
//!
//! A silo-zone module turned off for a company (`module.disable`) has its
//! commands that change something refused for that company, keeps its
//! records readable, and has its subscribers and the wires that run its
//! commands pass that company's events by.

use std::sync::Arc;

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::PgConnection;
use crate::command::{Command, CommandMeta, CommandSpec, Ctx, DynCommand, command};
use crate::registry::Registry;

/// The permission to turn modules off and on for a company, and to see
/// which are.
pub const MANAGE: &str = "module:manage";

/// Which zone a module is in. See the module documentation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Zone {
    /// Bound to the others in one transaction; always on.
    #[default]
    Ledger,
    /// Knows no other module; can be turned off per company.
    Silo,
}

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Disable), command(Enable), command(Status)]
}

/// Whether `module` is turned off for `company`.
pub async fn is_disabled(conn: &mut PgConnection, module: &str, company: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM module_disabled WHERE module = $1 AND company_id = $2)",
    )
    .bind(module)
    .bind(company)
    .fetch_one(&mut *conn)
    .await?)
}

/// Whether `module` is a silo-zone module turned off for `company`. A
/// ledger-zone module never is: only the lookup of the zone is made.
pub async fn is_off(
    registry: &Registry,
    conn: &mut PgConnection,
    module: &str,
    company: Uuid,
) -> Result<bool> {
    if registry.zone_of(module) != Some(Zone::Silo) && !crate::record_type::is_namespace(module) {
        return Ok(false);
    }
    is_disabled(conn, module, company).await
}

/// Whether `module` can be turned off: a silo-zone module, or a namespace
/// of record types (`x_quality`), which is a silo of its own.
fn is_silo(registry: &Registry, module: &str) -> bool {
    registry.zone_of(module) == Some(Zone::Silo) || crate::record_type::is_namespace(module)
}

/// The module that owns the kernel's generic commands (`entity.create`,
/// `attachment.add`, `external_key.set`), which act on whichever module's
/// records their input names.
const KERNEL: &str = "kernel";

/// The module whose records a command writes: for one of the kernel's
/// generic commands, the module of the entity or document type its input
/// names (`entity.create` with `entity`, `attachment.add` or
/// `external_key.set` with `resource`); for any other, the command's own.
/// A module's command that names another module's record (a comment on a
/// warehouse) writes its own module's records, not the other's.
pub fn owner<'a>(registry: &'a Registry, meta: &'a CommandMeta, input: &'a Value) -> &'a str {
    if meta.module != KERNEL {
        return &meta.module;
    }
    // The generic record commands write the records of a type, whose
    // namespace is the silo they belong to.
    if meta.resource == crate::record_type::RESOURCE
        && let Some(ns) = input["type"]
            .as_str()
            .and_then(crate::record_type::namespace_of)
    {
        return ns;
    }
    for name in [&input["entity"], &input["doc_type"], &input["resource"]] {
        let Some(name) = name.as_str() else {
            continue;
        };
        if let Ok(entity) = registry.entity(name) {
            return &entity.module;
        }
        if let Ok(entry) = registry.doc_type(name) {
            return &entry.meta.module;
        }
        if let Some(ns) = crate::record_type::namespace_of(name) {
            return ns;
        }
    }
    &meta.module
}

/// The company a command's input names: its `company_id`, or the
/// `company_id` of the record it sends (`data`).
pub fn company_in(input: &Value) -> Option<Uuid> {
    [&input["company_id"], &input["data"]["company_id"]]
        .into_iter()
        .find_map(|value| value.as_str().and_then(|id| Uuid::parse_str(id).ok()))
}

/// What is known of the company of the record a command acts on.
pub(crate) enum Found {
    /// The record is of this company.
    Company(Uuid),
    /// The record exists and is of no one company.
    NoCompany,
    /// No record is named, or it cannot be told whose it is.
    Unknown,
}

/// Refuse a command that changes something in a silo-zone module turned
/// off for the company it acts in. The company is, for a command on one
/// record (`id`, or `record_id` with `resource`) of an entity, a document
/// or a table the module owns ([`crate::Module::owned_resources`]), that
/// record's, whatever the input says; for a record of no one company, the
/// one the input names, and none at all passes. Else the one the input
/// names. A personal command ([`CommandSpec::personal`]) that names no
/// company passes. While the module is off for any company, a change whose
/// company cannot be told is refused: it fails closed. Called by
/// [`crate::command::run_handler`].
pub(crate) async fn check_write(
    ctx: &mut Ctx<'_>,
    meta: &CommandMeta,
    input: &Value,
) -> Result<()> {
    if meta.read_only {
        return Ok(());
    }
    let registry = ctx.kernel.registry();
    let module = owner(registry, meta, input);
    if !is_silo(registry, module) {
        return Ok(());
    }
    let off: Vec<Uuid> =
        sqlx::query_scalar("SELECT company_id FROM module_disabled WHERE module = $1")
            .bind(module)
            .fetch_all(&mut *ctx.conn)
            .await?;
    if off.is_empty() {
        return Ok(());
    }
    let company = match record_company(ctx, meta, input).await? {
        Found::Company(company) => Some(company),
        Found::NoCompany => match company_in(input) {
            Some(company) => Some(company),
            None => return Ok(()),
        },
        Found::Unknown => match company_in(input) {
            Some(company) => Some(company),
            None if meta.personal => return Ok(()),
            None => None,
        },
    };
    match company {
        Some(company) if off.contains(&company) => Err(Error::state(format!(
            "the module '{module}' is turned off for this company: its records can be read, \
             not changed"
        ))),
        Some(_) => Ok(()),
        None => Err(Error::state(format!(
            "the module '{module}' is turned off for some companies, and this change names no \
             company it acts in"
        ))),
    }
}

fn uuid_at(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|id| Uuid::parse_str(id).ok())
}

/// The company of the record a command acts on. For one of the kernel's
/// generic commands, the record its input names (`id` or `record_id`, of
/// the `entity`, `doc_type` or `resource` it names). For a module's own
/// command, the row of its own resource named by `id`, else the record its
/// input points at (`record_id` with `resource`): a comment acts in the
/// company of the record it is on.
async fn record_company(ctx: &mut Ctx<'_>, meta: &CommandMeta, input: &Value) -> Result<Found> {
    let named = input["entity"]
        .as_str()
        .or_else(|| input["doc_type"].as_str())
        .or_else(|| input["resource"].as_str())
        .or_else(|| {
            input["type"]
                .as_str()
                .filter(|t| crate::record_type::is_type_name(t))
        });
    let mut candidates: Vec<(&str, Uuid)> = vec![];
    if meta.module == KERNEL {
        if let Some(id) = uuid_at(&input["id"]).or_else(|| uuid_at(&input["record_id"])) {
            candidates.push((named.unwrap_or(&meta.resource), id));
        }
    } else {
        if let Some(id) = uuid_at(&input["id"]) {
            candidates.push((&meta.resource, id));
        }
        if let (Some(resource), Some(id)) = (named, uuid_at(&input["record_id"])) {
            candidates.push((resource, id));
        }
    }
    for (resource, id) in candidates {
        match company_of_record(ctx, resource, id).await? {
            Found::Unknown => continue,
            found => return Ok(found),
        }
    }
    Ok(Found::Unknown)
}

/// The company of one record of an entity, a document type or a table a
/// module owns.
async fn company_of_record(ctx: &mut Ctx<'_>, resource: &str, id: Uuid) -> Result<Found> {
    record_company_in(ctx.kernel, &mut *ctx.conn, resource, id).await
}

/// [`company_of_record`], on a connection.
pub(crate) async fn record_company_in(
    kernel: &crate::Kernel,
    conn: &mut PgConnection,
    resource: &str,
    id: Uuid,
) -> Result<Found> {
    let registry = kernel.registry();
    if crate::record_type::is_type_name(resource) {
        return Ok(
            match crate::record_type::company_of(&mut *conn, resource, id).await? {
                Some(Some(company)) => Found::Company(company),
                Some(None) => Found::NoCompany,
                None => Found::Unknown,
            },
        );
    }
    let (table, column) = if registry.doc_type(resource).is_ok() {
        ("document".to_owned(), "company_id".to_owned())
    } else if let Ok(entity) = registry.entity(resource) {
        match &entity.company_field {
            Some(field) => (entity.table.clone(), field.clone()),
            // Of no one company, if it exists: an item, a currency.
            None => {
                let table = &entity.table;
                let exists: bool = sqlx::query_scalar(&format!(
                    "SELECT EXISTS (SELECT 1 FROM \"{table}\" WHERE id = $1)"
                ))
                .bind(id)
                .fetch_one(&mut *conn)
                .await?;
                return Ok(if exists {
                    Found::NoCompany
                } else {
                    Found::Unknown
                });
            }
        }
    } else if let Some((_, owned)) = registry.owned_resource(resource) {
        (owned.table.to_owned(), owned.company_column.to_owned())
    } else {
        return Ok(Found::Unknown);
    };
    // Every name comes from the registry, which allows identifiers only.
    let company: Option<Option<Uuid>> = sqlx::query_scalar(&format!(
        "SELECT \"{column}\" FROM \"{table}\" WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match company {
        Some(Some(company)) => Found::Company(company),
        Some(None) => Found::NoCompany,
        None => Found::Unknown,
    })
}

// --------------------------------------------------------------- commands

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SwitchInput {
    /// The module, by name, as `meta.describe` lists it. Only a module of
    /// the silo zone can be turned off.
    module: String,
    /// The company it is turned off or on for.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
}

/// A module's state for one company.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ModuleState {
    pub module: String,
    pub label: String,
    pub zone: Zone,
    /// False when turned off for the company.
    pub enabled: bool,
}

async fn silo(ctx: &mut Ctx<'_>, module: &str) -> Result<()> {
    if crate::record_type::is_namespace(module) {
        return if crate::record_type::namespace_exists(&mut *ctx.conn, module).await? {
            Ok(())
        } else {
            Err(Error::field(
                "module",
                "must be an installed module or a namespace of record types",
            ))
        };
    }
    match ctx.kernel.registry().zone_of(module) {
        None => Err(Error::field("module", "must be an installed module")),
        Some(Zone::Ledger) => Err(Error::field(
            "module",
            "is in the ledger zone, where modules agree in one transaction; only a module of \
             the silo zone can be turned off",
        )),
        Some(Zone::Silo) => Ok(()),
    }
}

struct Disable;

#[async_trait]
impl Command for Disable {
    type Input = SwitchInput;
    type Output = ModuleState;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "module.disable",
            "Turn a silo-zone module off for a company: its commands that change something are \
             refused for that company, its records stay readable, and its subscribers and the \
             wires that run its commands pass the company's events by. Ledger-zone modules \
             cannot be turned off. Takes module:manage for the company.",
        )
        .permission(MANAGE)
        .label("Turn module off")
        .resource("module")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SwitchInput) -> Result<ModuleState> {
        ctx.require(MANAGE, input.company_id)?;
        silo(ctx, &input.module).await?;
        let inserted = sqlx::query(
            "INSERT INTO module_disabled (module, company_id, disabled_by) VALUES ($1, $2, $3)
             ON CONFLICT DO NOTHING",
        )
        .bind(&input.module)
        .bind(input.company_id)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if inserted == 0 {
            ctx.no_change();
        }
        ctx.touch("company", input.company_id);
        Ok(state(ctx.kernel.registry(), &input.module, false))
    }
}

struct Enable;

#[async_trait]
impl Command for Enable {
    type Input = SwitchInput;
    type Output = ModuleState;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "module.enable",
            "Turn a silo-zone module back on for a company. Events that happened while it was \
             off are not handed to it afterwards. Takes module:manage for the company.",
        )
        .permission(MANAGE)
        .label("Turn module on")
        .resource("module")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SwitchInput) -> Result<ModuleState> {
        ctx.require(MANAGE, input.company_id)?;
        silo(ctx, &input.module).await?;
        let deleted =
            sqlx::query("DELETE FROM module_disabled WHERE module = $1 AND company_id = $2")
                .bind(&input.module)
                .bind(input.company_id)
                .execute(&mut *ctx.conn)
                .await?
                .rows_affected();
        if deleted == 0 {
            ctx.no_change();
        }
        ctx.touch("company", input.company_id);
        Ok(state(ctx.kernel.registry(), &input.module, true))
    }
}

fn state(registry: &Registry, module: &str, enabled: bool) -> ModuleState {
    let info = registry.module(module);
    ModuleState {
        module: module.to_owned(),
        label: info.map_or_else(
            || crate::registry::humanize(module.trim_start_matches("x_")),
            |m| m.label.clone(),
        ),
        zone: info.map_or(Zone::Silo, |m| m.zone),
        enabled,
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusInput {
    /// The company to show the modules of.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
}

struct Status;

#[async_trait]
impl Command for Status {
    type Input = StatusInput;
    type Output = Vec<ModuleState>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "module.status",
            "The installed modules with their zone, and whether each is on for a company. Takes \
             module:manage for the company.",
        )
        .permission(MANAGE)
        .label("Modules")
        .resource("module")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: StatusInput) -> Result<Vec<ModuleState>> {
        ctx.require(MANAGE, input.company_id)?;
        let off: Vec<String> =
            sqlx::query_scalar("SELECT module FROM module_disabled WHERE company_id = $1")
                .bind(input.company_id)
                .fetch_all(&mut *ctx.conn)
                .await?;
        let mut states: Vec<ModuleState> = ctx
            .kernel
            .registry()
            .modules()
            .iter()
            .map(|m| ModuleState {
                enabled: !off.contains(&m.name),
                module: m.name.clone(),
                label: m.label.clone(),
                zone: m.zone,
            })
            .collect();
        // The namespaces of record types, each a silo of its own.
        for ns in crate::record_type::namespaces(&mut *ctx.conn).await? {
            let enabled = !off.contains(&ns);
            states.push(state(ctx.kernel.registry(), &ns, enabled));
        }
        Ok(states)
    }
}
