//! What a person can do with a scanned code: inspect a lot, report a
//! problem with it, inspect the first piece of an operation from its
//! traveler. Offered only to those who hold the right in the record's
//! company, and only where a plan applies.

use std::sync::Arc;

use erpcraft_kernel::scan::{ScanAction, ScanOffer, Scanned};
use erpcraft_kernel::{Ctx, Result, async_trait};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{INSPECT, RAISE};

pub(crate) fn actions() -> Vec<ScanAction> {
    vec![
        ScanAction::new("stock_lot", "inspection.open", "Inspect")
            .record_field("lot_id")
            .station_field("station")
            .offer(Arc::new(LotInspection)),
        ScanAction::new("stock_lot", "nonconformance.raise", "Report a problem")
            .record_field("lot_id")
            .offer(Arc::new(MayRaise)),
        ScanAction::new(
            "production_order",
            "inspection.open",
            "Inspect the first piece",
        )
        .record_field("order_id")
        .line_field("line_no")
        .station_field("station")
        .offer(Arc::new(FirstPiece)),
    ]
}

/// A lot whose item has active plans: the one plan, or the choice of
/// them left to the person.
struct LotInspection;

#[async_trait]
impl ScanOffer for LotInspection {
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        let Some(company) = scanned.company_id else {
            return Ok(None);
        };
        if !ctx.actor.can(INSPECT, company) {
            return Ok(None);
        }
        let Ok((_, item, _)) = crate::inspection::lot(ctx, scanned.id).await else {
            return Ok(None);
        };
        let plans: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM inspection_plan
             WHERE company_id = $1 AND item_id = $2 AND active
               AND stage IN ('receipt', 'in_process', 'final')
             ORDER BY code LIMIT 2",
        )
        .bind(company)
        .bind(item)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut input = Map::new();
        input.insert("company_id".into(), json!(company));
        match plans.as_slice() {
            [] => Ok(None),
            [one] => {
                input.insert("plan_id".into(), json!(one));
                Ok(Some(input))
            }
            _ => Ok(Some(input)),
        }
    }
}

/// Anyone who may raise a nonconformance in the lot's company.
struct MayRaise;

#[async_trait]
impl ScanOffer for MayRaise {
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        Ok(scanned
            .company_id
            .filter(|company| ctx.actor.can(RAISE, *company))
            .map(|company| {
                let mut input = Map::new();
                input.insert("company_id".into(), json!(company));
                input
            }))
    }
}

/// An operation of a released order whose product has a first-piece
/// plan.
struct FirstPiece;

#[async_trait]
impl ScanOffer for FirstPiece {
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        let Some(company) = scanned.company_id else {
            return Ok(None);
        };
        if scanned.status.as_deref() != Some("released") || !ctx.actor.can(INSPECT, company) {
            return Ok(None);
        }
        let Ok((_, product)) = crate::inspection::product_of(ctx, scanned.id).await else {
            return Ok(None);
        };
        let planned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM inspection_plan
                             WHERE company_id = $1 AND item_id = $2 AND active
                               AND stage = 'first_piece')",
        )
        .bind(company)
        .bind(product)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if !planned {
            return Ok(None);
        }
        let mut input = Map::new();
        input.insert("stage".into(), json!("first_piece"));
        Ok(Some(input))
    }
}
