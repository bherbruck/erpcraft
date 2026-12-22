//! What the module does by itself when something happened elsewhere:
//!
//! - goods came in by a purchase receipt or from production: the
//!   inspections their items' plans call for are opened
//!   (`inspection.open_for`), and what they inspect is held;
//! - a signature task about an inspection was completed: the inspection
//!   completes (`inspection.complete`);
//! - an inspection passed: what its results set of item properties is
//!   recorded (`item_property.record`, see [`crate::properties`]).
//!
//! All run as the user the company's quality settings name. While a
//! company with plans names nobody, its receipts wait in the outbox (an
//! error says why) and are taken up once someone is named; a signed
//! inspection is then left for a person to complete.

use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{Options, Origin, execute};
use erpcraft_kernel::{Error, Event, Kernel, Result, Subscriber, async_trait};
use serde_json::json;
use uuid::Uuid;

pub struct Inspector;

/// The topics that bring goods in, with the document type and the stages
/// they may call for.
fn bringing_in(topic: &str) -> Option<(&'static str, &'static [&'static str])> {
    match topic {
        "purchase_receipt.post" => Some(("purchase_receipt", &["receipt"])),
        "production_report.post" => Some(("production_report", &["final", "first_piece"])),
        "production_order.complete" => Some(("production_order", &["final"])),
        _ => None,
    }
}

const TASK_COMPLETE: &str = "task.complete";
const INSPECTION_COMPLETE: &str = "inspection.complete";

#[async_trait]
impl Subscriber for Inspector {
    fn name(&self) -> &'static str {
        "quality"
    }

    fn wants(&self, topic: &str) -> bool {
        topic == TASK_COMPLETE || topic == INSPECTION_COMPLETE || bringing_in(topic).is_some()
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        let output = &event.payload["output"];
        let uuid = |v: &serde_json::Value| v.as_str().and_then(|v| Uuid::parse_str(v).ok());
        if event.topic == INSPECTION_COMPLETE {
            return match uuid(&output["id"]) {
                Some(inspection) => crate::properties::record_passed(kernel, inspection).await,
                None => Ok(()),
            };
        }
        let Some(company) = erpcraft_kernel::events::company_of(&event.payload) else {
            return Ok(());
        };
        if event.topic == TASK_COMPLETE {
            if output["resource"] != "inspection" {
                return Ok(());
            }
            let (Some(task), Some(inspection)) = (uuid(&output["id"]), uuid(&output["record_id"]))
            else {
                return Ok(());
            };
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM inspection
                                 WHERE id = $1 AND task_id = $2 AND status = 'awaiting_signature')",
            )
            .bind(inspection)
            .bind(task)
            .fetch_one(kernel.pool())
            .await?;
            if !waiting {
                return Ok(());
            }
            // As the quality settings' user, never as whoever signed: the
            // event does not carry the device or the token's scopes the
            // signer acted through, so acting as them here would act with
            // more than they had. The signer is checked by the command
            // (it may not have recorded the results, and must hold the
            // rights to complete it). With nobody named, a person completes
            // it.
            let Some(user) = run_as(kernel, company).await? else {
                return Ok(());
            };
            let actor = load_actor(kernel.pool(), user, None).await?;
            let ran = execute(
                kernel,
                &actor,
                "inspection.complete",
                json!({ "id": inspection }),
                Options {
                    idempotency_key: Some(format!("quality:{}", event.id)),
                    origin: Origin::Subscriber,
                    ..Options::default()
                },
            )
            .await;
            return match ran {
                Ok(_) => Ok(()),
                Err(error @ Error::Internal(_)) => Err(error),
                Err(error) if error.is_retry() => Err(error),
                // Refused: left for a person to complete.
                Err(_) => Ok(()),
            };
        }
        let Some((doc_type, stages)) = bringing_in(&event.topic) else {
            return Ok(());
        };
        let Some(document) = uuid(&output["id"]) else {
            return Ok(());
        };
        let stages: Vec<String> = stages.iter().map(|s| (*s).to_owned()).collect();
        let planned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM inspection_plan
                             WHERE company_id = $1 AND active AND stage = ANY($2))",
        )
        .bind(company)
        .bind(&stages)
        .fetch_one(kernel.pool())
        .await?;
        if !planned {
            return Ok(());
        }
        let user = run_as(kernel, company).await?.ok_or_else(|| {
            Error::state(
                "the company has inspection plans, and its quality settings name no user to \
                 open inspections as (quality.configure)",
            )
        })?;
        let actor = load_actor(kernel.pool(), user, None).await?;
        execute(
            kernel,
            &actor,
            "inspection.open_for",
            json!({ "doc_type": doc_type, "id": document }),
            Options {
                idempotency_key: Some(format!("quality:{}", event.id)),
                origin: Origin::Subscriber,
                ..Options::default()
            },
        )
        .await?;
        Ok(())
    }
}

async fn run_as(kernel: &Kernel, company: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT run_as_id FROM quality_settings WHERE company_id = $1",
    )
    .bind(company)
    .fetch_optional(kernel.pool())
    .await?
    .flatten())
}
