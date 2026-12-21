//! Holding and releasing what an inspection or a nonconformance is about,
//! through the commands of the modules that keep it: a lot or a handling
//! unit through the stock ledger's holds (`stock_hold.place`,
//! `stock_hold.release`), an operation through the production order's
//! (`production_order.hold_operation`, `production_order.release_operation`).
//!
//! Each record holds as itself, a holder of its own (`quality_inspection`
//! or `quality_nonconformance` and its id), and releases only its own hold:
//! the ledger keeps what is on hold while any holder remains, whether a
//! person, another inspection or another module. A rejected lot or
//! handling unit stays rejected.
//!
//! The commands run as the caller, each in a transaction of its own, so
//! the caller needs the rights they take. They are idempotent by holder,
//! so a command retried after a failure holds or releases nothing twice.
//! They are not sent from a run whose work will not stay (a preview, a
//! trial, a run waiting for approval).

use erpcraft_kernel::{Ctx, Result};
use serde_json::json;
use uuid::Uuid;

use crate::call;

pub(crate) const HOLD_OPERATION: &str = "production_order.hold_operation";
pub(crate) const RELEASE_OPERATION: &str = "production_order.release_operation";
const PLACE: &str = "stock_hold.place";
const RELEASE: &str = "stock_hold.release";

/// The holder a plan is for goods it holds as they are received, before
/// their inspection is opened (`stock_receive_hold.set`).
pub(crate) const PLAN: &str = "quality_plan";

/// What a stock hold is on.
#[derive(Clone, Copy)]
pub(crate) enum Goods {
    Lot,
    Hu,
}

impl Goods {
    fn field(self) -> &'static str {
        match self {
            Goods::Lot => "lot_id",
            Goods::Hu => "hu_id",
        }
    }
}

/// Who holds: a record of this module, or a plan.
#[derive(Clone, Copy)]
pub(crate) enum Holder {
    Inspection(Uuid),
    Nonconformance(Uuid),
    Plan(Uuid),
}

impl Holder {
    fn kind(self) -> &'static str {
        match self {
            Holder::Inspection(_) => "quality_inspection",
            Holder::Nonconformance(_) => "quality_nonconformance",
            Holder::Plan(_) => PLAN,
        }
    }

    fn id(self) -> String {
        match self {
            Holder::Inspection(id) | Holder::Nonconformance(id) | Holder::Plan(id) => {
                id.to_string()
            }
        }
    }
}

/// Hold a lot or handling unit by `holder`, saying why. Whether it is
/// held by it now.
pub(crate) async fn hold(
    ctx: &mut Ctx<'_>,
    goods: Goods,
    id: Uuid,
    holder: Holder,
    reason: &str,
) -> Result<bool> {
    if !ctx.is_trial() {
        let mut input = json!({
            "holder_type": holder.kind(), "holder_id": holder.id(), "reason": reason,
        });
        input[goods.field()] = json!(id);
        call(ctx, PLACE, input, None).await?;
    }
    Ok(true)
}

/// Take `holder`'s hold off a lot or handling unit. Others' holds stay.
pub(crate) async fn release(
    ctx: &mut Ctx<'_>,
    goods: Goods,
    id: Uuid,
    holder: Holder,
    reason: &str,
) -> Result<()> {
    if !ctx.is_trial() {
        let mut input = json!({
            "holder_type": holder.kind(), "holder_id": holder.id(), "reason": reason,
        });
        input[goods.field()] = json!(id);
        call(ctx, RELEASE, input, None).await?;
    }
    Ok(())
}

/// Hold an operation of a production order by `holder`. Whether it is
/// held: false when no module that keeps production orders offers holds.
pub(crate) async fn hold_step(
    ctx: &mut Ctx<'_>,
    order: Uuid,
    line_no: i32,
    holder: Holder,
    reason: &str,
) -> Result<bool> {
    if !ctx.kernel.registry().has_command(HOLD_OPERATION) {
        return Ok(false);
    }
    if !ctx.is_trial() {
        call(
            ctx,
            HOLD_OPERATION,
            json!({ "id": order, "line_no": line_no, "reason": reason,
                    "holder_type": holder.kind(), "holder_id": holder.id() }),
            None,
        )
        .await?;
    }
    Ok(true)
}

/// Take `holder`'s hold off an operation. Others' holds stay.
pub(crate) async fn release_step(
    ctx: &mut Ctx<'_>,
    order: Uuid,
    line_no: i32,
    holder: Holder,
    reason: &str,
) -> Result<()> {
    if !ctx.kernel.registry().has_command(RELEASE_OPERATION) || ctx.is_trial() {
        return Ok(());
    }
    call(
        ctx,
        RELEASE_OPERATION,
        json!({ "id": order, "line_no": line_no, "reason": reason,
                "holder_type": holder.kind(), "holder_id": holder.id() }),
        None,
    )
    .await?;
    Ok(())
}
