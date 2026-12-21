//! Goods held as they are received, before their inspection is opened.
//!
//! The inspections a receipt or production output calls for are opened
//! after it posts, by the module's subscriber; until then the goods would
//! be free to use. `inspection_plan.hold_on_receipt` asks the stock ledger
//! (`stock_receive_hold.set`) to hold them in the posting's own
//! transaction, held by the plan (`quality_plan` and its id): the lots and
//! handling units they go into, or, for loose goods of an untracked item,
//! by receiving them into a quarantine warehouse that is not usable. The
//! inspection, once opened, holds them itself and takes the plan's hold
//! off.

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::holds::PLAN;
use crate::inspection::plan;
use crate::{MANAGE, call};

const SET: &str = "stock_receive_hold.set";
const CLEAR: &str = "stock_receive_hold.clear";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HoldOnReceiptInput {
    /// The inspection plan (receipt or final).
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "inspection_plan", "key": "id" }))]
    id: Uuid,
    /// Hold goods as they are received (the default), or stop.
    on: Option<bool>,
    /// For an untracked item: the warehouse, not usable, that loose goods
    /// are received into instead, since they have nothing to carry a hold.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "warehouse", "key": "id" }))]
    quarantine_warehouse_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct HoldOnReceiptOutput {
    pub plan_id: Uuid,
    /// Whether goods of the plan's item start held when received.
    pub on: bool,
    /// The movements whose goods start held: purchase_receipt or
    /// production.
    pub contexts: Vec<String>,
}

pub struct HoldOnReceipt;

#[async_trait]
impl Command for HoldOnReceipt {
    type Input = HoldOnReceiptInput;
    type Output = HoldOnReceiptOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "inspection_plan.hold_on_receipt",
            "Hold the goods an active receipt or final plan inspects as they are received (a \
             purchase receipt, or production output), in the posting's own transaction, until \
             their inspection is opened and holds them itself (through \
             stock_receive_hold.set). Loose goods of an untracked item cannot carry a hold: \
             name the quarantine warehouse, one that is not usable, they are received into \
             instead; a plan for an untracked item without one is refused. on: false stops \
             it. Takes quality:manage, and the rights stock_receive_hold.set takes.",
        )
        .label("Hold on receipt")
    }

    async fn run(
        &self,
        ctx: &mut Ctx<'_>,
        input: HoldOnReceiptInput,
    ) -> Result<HoldOnReceiptOutput> {
        let found = plan(ctx, input.id).await?.filter(|p| {
            ctx.actor.can(MANAGE, p.company_id) || ctx.actor.can(crate::READ, p.company_id)
        });
        let Some(found) = found else {
            return Err(Error::not_found("inspection plan"));
        };
        ctx.require(MANAGE, found.company_id)?;
        ctx.touch("inspection_plan", found.id);
        let on = input.on.unwrap_or(true);
        let contexts: Vec<String> = match found.stage.as_str() {
            "receipt" => vec!["purchase_receipt".into()],
            "final" => vec!["production".into()],
            _ if !on => vec![],
            _ => {
                return Err(Error::state(
                    "only a receipt or final plan inspects goods as they are received",
                ));
            }
        };
        let mut body = json!({
            "company_id": found.company_id, "item_id": found.item_id,
            "holder_type": PLAN, "holder_id": found.id.to_string(),
        });
        if on {
            if !found.active || !found.hold {
                return Err(Error::state(
                    "the plan holds nothing while it is open (or is not active): goods are held \
                     on receipt only for an active plan that holds them",
                ));
            }
            let item = erpcraft_kernel::entity::get(ctx, "item", found.item_id)
                .await
                .map_err(|_| Error::state("the plan's item is not readable here"))?;
            if item["tracking"].as_str().unwrap_or("none") == "none"
                && input.quarantine_warehouse_id.is_none()
            {
                return Err(Error::field(
                    "quarantine_warehouse_id",
                    "the item is not tracked by lot, so loose goods of it have nothing to carry \
                     a hold: name the quarantine warehouse (not usable) they are received into",
                ));
            }
            body["reason"] = json!(format!("received for inspection by plan {}", found.code));
            body["contexts"] = json!(contexts);
            body["quarantine_warehouse_id"] = json!(input.quarantine_warehouse_id);
        }
        if !ctx.is_trial() {
            call(ctx, if on { SET } else { CLEAR }, body, None).await?;
        }
        Ok(HoldOnReceiptOutput {
            plan_id: found.id,
            on,
            contexts: if on { contexts } else { vec![] },
        })
    }
}
