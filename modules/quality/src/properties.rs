//! Results that set item properties (quality migrations 2 and 3).
//!
//! A characteristic may name an item property by its code
//! (`property_code`). When an
//! inspection by its plan passes, the mean of the characteristic's latest
//! results is recorded as the inspected item's value of that property,
//! through `item_property.record` (run by name when a module that keeps
//! item properties is installed).
//!
//! The value is recorded once the pass has committed, by the module's
//! subscriber on the `inspection.complete` event, as the user the
//! company's quality settings name: a completion that fails, or waits for
//! approval, records nothing. Each value names its inspection and
//! characteristic (`<inspection>:<characteristic>`) as its source record,
//! so two characteristics with the same code each record theirs, and a
//! delivery that runs again changes nothing. Completing a pass that would
//! record is refused up front when the person could not record property
//! values, when the settings name nobody to record them as, or when a code
//! is of no item property or of an inactive one (looked up through
//! `entity.list` as that user).
//!
//! A failed inspection records nothing: goods that are not used should not
//! move what recipes are worked out with.

use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{Options, Origin, execute};
use erpcraft_kernel::{Ctx, Decimal, Error, Kernel, Result};
use serde_json::json;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::inspection::Inspection;

/// The command that records an item property's value.
const RECORD: &str = "item_property.record";
/// Its permission.
const RECORD_PERMISSION: &str = "item_property:record";
/// The entity of item properties, listed by code.
const PROPERTY_ENTITY: &str = "item_property";

/// One value to record: the characteristic, its property's code, the mean
/// of its latest results.
struct Reading {
    characteristic_id: Uuid,
    code: String,
    mean: Decimal,
}

/// What an inspection's results record as item property values.
async fn readings(conn: &mut PgConnection, inspection: &Inspection) -> Result<Vec<Reading>> {
    let rows: Vec<(Uuid, String, Decimal)> = sqlx::query_as(
        "WITH latest AS (
             SELECT DISTINCT ON (characteristic_id, sample_no) characteristic_id, sample_no, value
             FROM inspection_result WHERE inspection_id = $2
             ORDER BY characteristic_id, sample_no, recorded_at DESC, id DESC)
         SELECT c.id, c.property_code, round(avg(l.value), 6)
         FROM inspection_characteristic c
         JOIN inspection_plan p ON p.id = c.plan_id
         JOIN latest l ON l.characteristic_id = c.id
         WHERE c.plan_id = $1 AND c.property_code IS NOT NULL AND c.kind = 'measure'
           AND l.value IS NOT NULL AND l.sample_no <= COALESCE(c.sample_size, p.sample_size)
         GROUP BY c.id, c.property_code, c.position, c.name
         ORDER BY c.position, c.name",
    )
    .bind(inspection.plan_id)
    .bind(inspection.id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(characteristic_id, code, mean)| Reading {
            characteristic_id,
            code,
            mean,
        })
        .collect())
}

/// Refuse a pass up front when what it would record could not be: the
/// caller may not record property values, or the company's quality
/// settings name nobody to record them as. Nothing to check when no
/// installed module keeps item properties.
pub(crate) async fn check(ctx: &mut Ctx<'_>, inspection: &Inspection) -> Result<()> {
    if !ctx.kernel.registry().has_command(RECORD) {
        return Ok(());
    }
    let readings = readings(&mut *ctx.conn, inspection).await?;
    if readings.is_empty() {
        return Ok(());
    }
    if !ctx.actor.can_global(RECORD_PERMISSION) {
        return Err(Error::forbidden(format!(
            "this inspection's results set item properties, which takes {RECORD_PERMISSION}"
        )));
    }
    let run_as: Option<Uuid> = sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT run_as_id FROM quality_settings WHERE company_id = $1",
    )
    .bind(inspection.company_id)
    .fetch_optional(&mut *ctx.conn)
    .await?
    .flatten();
    let Some(user) = run_as else {
        return Err(Error::state(
            "this inspection's results set item properties, and the company's quality \
             settings name no user to record them as (quality.configure)",
        ));
    };
    // Each property named must be one that user could record a value of
    // now: it exists and is active. Asked through the generic list, as
    // that user, since this module reads no other module's tables.
    let actor = load_actor(ctx.kernel.pool(), user, None).await?;
    let mut codes: Vec<String> = readings.iter().map(|r| r.code.clone()).collect();
    codes.sort();
    codes.dedup();
    for code in codes {
        let page = execute(
            ctx.kernel,
            &actor,
            "entity.list",
            json!({ "entity": PROPERTY_ENTITY, "filters": { "code": code }, "limit": 1 }),
            Options {
                origin: ctx.origin().clone(),
                ..Options::default()
            },
        )
        .await?;
        let found = page["items"].as_array().and_then(|items| items.first());
        match found {
            None => {
                return Err(Error::validation(format!(
                    "a characteristic of this plan sets the item property {code}, and no \
                     item property has that code: correct the characteristic"
                )));
            }
            Some(property) if property["active"] == json!(false) => {
                return Err(Error::validation(format!(
                    "a characteristic of this plan sets the item property {code}, which is \
                     not active: correct the characteristic or reactivate the property"
                )));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Record what a passed inspection measured, once its completion has
/// committed. Run by the subscriber for each `inspection.complete` event;
/// anything but a passed inspection records nothing.
pub(crate) async fn record_passed(kernel: &Kernel, inspection_id: Uuid) -> Result<()> {
    if !kernel.registry().has_command(RECORD) {
        return Ok(());
    }
    let mut conn = kernel.pool().acquire().await?;
    let found: Option<Inspection> = sqlx::query_as(&format!(
        "SELECT {} FROM inspection WHERE id = $1 AND status = 'passed'",
        crate::inspection::COLUMNS
    ))
    .bind(inspection_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(inspection) = found else {
        return Ok(());
    };
    let readings = readings(&mut conn, &inspection).await?;
    if readings.is_empty() {
        return Ok(());
    }
    let (plan_code, run_as): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT p.code, s.run_as_id FROM inspection_plan p
         LEFT JOIN quality_settings s ON s.company_id = $2
         WHERE p.id = $1",
    )
    .bind(inspection.plan_id)
    .bind(inspection.company_id)
    .fetch_one(&mut *conn)
    .await?;
    drop(conn);
    let user = run_as.ok_or_else(|| {
        Error::state(
            "a passed inspection sets item properties, and the company's quality settings \
             name no user to record them as (quality.configure)",
        )
    })?;
    let actor = load_actor(kernel.pool(), user, None).await?;
    let as_of = inspection
        .decided_at
        .map(|at| at.date_naive())
        .unwrap_or_else(|| chrono::Utc::now().date_naive());
    for reading in readings {
        let source_ref = format!("{}:{}", inspection.id, reading.characteristic_id);
        let ran = execute(
            kernel,
            &actor,
            RECORD,
            json!({
                "item_id": inspection.item_id,
                "property": reading.code,
                "value": reading.mean,
                "as_of": as_of,
                "source": "inspection",
                "source_ref": source_ref,
                "note": format!("Inspection by plan {plan_code}"),
            }),
            Options {
                idempotency_key: Some(format!("quality:property:{source_ref}")),
                origin: Origin::Subscriber,
                ..Options::default()
            },
        )
        .await;
        match ran {
            // Refused for what was sent (the property was retired since):
            // that value is not recorded, the others are.
            Err(Error::Validation(_)) => {}
            // Anything else (no right to record, a failure) waits in the
            // outbox, and is tried again, saying why.
            Err(error) => return Err(error),
            Ok(_) => {}
        }
    }
    Ok(())
}
