//! Containers (a tote, a pallet, a cart) are the stock ledger's handling
//! units: a record of their own with a current location, not a place. A
//! container moves as one with what is inside it, and one can hold
//! another. These commands take what a person scans (the container's
//! code, the location's code) and run the stock ledger's handling unit
//! commands, as the caller, under keys made from the state they change: a
//! request sent again after it went through finds the container where it
//! was to go and changes nothing.

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, Uuid, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::CONTAINER;
use crate::ask::{self, Locations, uuid};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveInput {
    /// The company the container is the company's.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// What was scanned on the container: its code (an SSCC or a licence
    /// plate number) or its id.
    container: String,
    /// What was scanned at the location it goes to: its code.
    location: String,
}

#[derive(Serialize, JsonSchema)]
pub struct ContainerOutput {
    hu_id: Uuid,
    /// Where it is now.
    location_id: Uuid,
    /// The handling unit as the stock ledger shows it after (none in a
    /// preview).
    hu: Option<Value>,
}

pub struct MoveContainer;

#[async_trait]
impl Command for MoveContainer {
    type Input = MoveInput;
    type Output = ContainerOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "container.move",
            "Move a container (a handling unit) to the location scanned, with everything in it \
             and the containers inside it (stock_hu.move, one posted document).",
        )
        .permission(CONTAINER)
        .resource("container")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: MoveInput) -> Result<ContainerOutput> {
        ctx.require(CONTAINER, input.company_id)?;
        let (hu, at, _) = ask::hu(ctx, input.company_id, &input.container).await?;
        let locations = Locations::load(ctx, input.company_id).await?;
        let to = locations.scanned(&input.location).ok_or_else(|| {
            Error::field(
                "location",
                format!("names no location: {}", input.location.trim()),
            )
        })?;
        // A retry after the move went through finds it there: done.
        if to.id == at {
            ctx.no_change();
            return Ok(ContainerOutput {
                hu_id: hu,
                location_id: at,
                hu: Some(ask::hu(ctx, input.company_id, &hu.to_string()).await?.2["hu"].clone()),
            });
        }
        // Keyed by the state it moves from, so that the same request sent
        // twice moves it once.
        let target = to.id;
        let moved = state_keyed(
            ctx,
            input.company_id,
            hu,
            "stock_hu.move",
            json!({ "hu_id": hu, "to_warehouse_id": target }),
            format!("warehouse:container:move:{hu}:{at}:{target}"),
            |found| uuid(&found["hu"]["warehouse_id"]) == Some(target),
        )
        .await?;
        Ok(ContainerOutput {
            hu_id: hu,
            location_id: to.id,
            hu: moved.map(|m| m["hu"].clone()),
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackInput {
    /// The company the containers are the company's.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// What was scanned on the container put in: its code or id.
    container: String,
    /// What was scanned on the container it goes into, in the same place;
    /// empty to take it out of the one it is in.
    into: Option<String>,
}

pub struct PackContainer;

#[async_trait]
impl Command for PackContainer {
    type Input = PackInput;
    type Output = ContainerOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "container.pack",
            "Put a container in another one in the same place (a case on a pallet, a tote on a \
             cart), or take it out with no into: it then moves with the one it is in \
             (stock_hu.nest; no goods move).",
        )
        .permission(CONTAINER)
        .resource("container")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PackInput) -> Result<ContainerOutput> {
        ctx.require(CONTAINER, input.company_id)?;
        let (hu, at, _) = ask::hu(ctx, input.company_id, &input.container).await?;
        let parent: Option<Uuid> = match &input.into {
            Some(into) => Some(ask::hu(ctx, input.company_id, into).await?.0),
            None => None,
        };
        let (_, _, found) = ask::hu(ctx, input.company_id, &hu.to_string()).await?;
        let now = uuid(&found["hu"]["parent_id"]);
        // A retry after it went through finds it so: done.
        if now == parent {
            ctx.no_change();
            return Ok(ContainerOutput {
                hu_id: hu,
                location_id: at,
                hu: Some(found["hu"].clone()),
            });
        }
        let show = |p: Option<Uuid>| p.map_or_else(|| "none".to_owned(), |p| p.to_string());
        let nested = state_keyed(
            ctx,
            input.company_id,
            hu,
            "stock_hu.nest",
            json!({ "hu_id": hu, "parent_id": parent }),
            format!(
                "warehouse:container:nest:{hu}:{}:{}",
                show(now),
                show(parent)
            ),
            |found| uuid(&found["hu"]["parent_id"]) == parent,
        )
        .await?;
        Ok(ContainerOutput {
            hu_id: hu,
            location_id: at,
            hu: nested,
        })
    }
}

/// Run a handling unit command under a key made from the state it changes:
/// the same request sent twice by the same person runs once. A replay of
/// a request whose change is no longer there (the unit was moved away
/// and back since) is a new request, and runs under a key of its own;
/// `there` says, from `stock_hu.lookup`, whether the change is there.
async fn state_keyed(
    ctx: &Ctx<'_>,
    company: Uuid,
    hu: Uuid,
    command: &str,
    input: Value,
    key: String,
    there: impl Fn(&Value) -> bool,
) -> Result<Option<Value>> {
    match ask::act_with(ctx, command, input.clone(), key).await? {
        Some(outcome) if outcome.replayed => {
            let (_, _, found) = ask::hu(ctx, company, &hu.to_string()).await?;
            if there(&found) {
                Ok(Some(outcome.output))
            } else {
                ask::act(
                    ctx,
                    command,
                    input,
                    format!("warehouse:container:{}", new_id()),
                )
                .await
            }
        }
        other => Ok(other.map(|o| o.output)),
    }
}
