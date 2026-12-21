//! What a person may do with what they scan (`scan.resolve` offers it):
//! put a handling unit away, start picking a wave, reorder or refill a
//! kanban card, say a supply is running low. Each offer only says whether
//! the action fits now; the kernel checks the rights.

use std::sync::Arc;

use erpcraft_kernel::scan::{ScanAction, ScanOffer, Scanned};
use erpcraft_kernel::{Ctx, Result, async_trait};
use serde_json::{Map, Value, json};

/// Put away a handling unit: offered with its company.
struct WithCompany;

#[async_trait]
impl ScanOffer for WithCompany {
    async fn offer(
        &self,
        _: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        Ok(scanned.company_id.map(|c| {
            let mut input = Map::new();
            input.insert("company_id".into(), json!(c));
            input
        }))
    }
}

/// Offered while a row of this module's table has this status.
struct WhenStatus {
    table: &'static str,
    status: &'static str,
}

#[async_trait]
impl ScanOffer for WhenStatus {
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        // The table names come from this module's own declarations below.
        let status: Option<String> =
            sqlx::query_scalar(&format!("SELECT status FROM {} WHERE id = $1", self.table))
                .bind(scanned.id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        Ok((status.as_deref() == Some(self.status)).then(Map::new))
    }
}

/// A supply's level, one step on: enough to low, low to out, out back to
/// enough (filled again).
struct SupplyNext;

#[async_trait]
impl ScanOffer for SupplyNext {
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>> {
        let level: Option<String> =
            sqlx::query_scalar("SELECT level FROM supply_item WHERE id = $1")
                .bind(scanned.id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        Ok(level.map(|level| {
            let next = match level.as_str() {
                "enough" => "low",
                "low" => "out",
                _ => "enough",
            };
            let mut input = Map::new();
            input.insert("level".into(), json!(next));
            input
        }))
    }
}

pub(crate) fn actions() -> Vec<ScanAction> {
    vec![
        ScanAction::new("stock_hu", "putaway.suggest", "Where does it go?")
            .record_field("hu_id")
            .offer(Arc::new(WithCompany)),
        ScanAction::new("pick_wave", "pick.claim", "Start picking")
            .record_field("wave_id")
            .offer(Arc::new(WhenStatus {
                table: "pick_wave",
                status: "open",
            })),
        ScanAction::new("pick_wave", "pick_wave.deliver", "Hand over to delivery").offer(Arc::new(
            WhenStatus {
                table: "pick_wave",
                status: "picked",
            },
        )),
        ScanAction::new("kanban_card", "kanban.scan", "Empty: order again").offer(Arc::new(
            WhenStatus {
                table: "kanban_card",
                status: "full",
            },
        )),
        ScanAction::new("kanban_card", "kanban.refill", "Filled").offer(Arc::new(WhenStatus {
            table: "kanban_card",
            status: "empty",
        })),
        ScanAction::new(
            "supply_item",
            "supply.report",
            "Running low, out, or filled again",
        )
        .offer(Arc::new(SupplyNext)),
    ]
}
