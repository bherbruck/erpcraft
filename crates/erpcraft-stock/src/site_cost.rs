//! Standard cost per site.
//!
//! An item kept at standard has a standard per company (`item_standard`)
//! and may have its own at a site (`item_site_standard`, stock migration
//! 19). Stock in a warehouse at that site is valued at the site's
//! standard, elsewhere at the company's: the ledger's trigger asks
//! `stock_standard_cost(company, item, warehouse)`. Both are written only
//! by activating a cost version, which revalues the stock on hand to them
//! in the same transaction. A site standard stays until a version sets
//! another or clears it (a line with `clear_site`): a version with only
//! the company's standard of an item leaves its site standards as they are.

use erpcraft_kernel::{Decimal, EntityMeta, Error, FieldMeta, FieldType, PgConnection, Result};
use uuid::Uuid;

use crate::costing::{Revaluation, Standard};
use crate::lock_levels;

/// The standard of `item_id` in `warehouse_id`: its site's, else the
/// company's; `None` when it has neither.
pub async fn standard_at(
    conn: &mut PgConnection,
    company_id: Uuid,
    item_id: Uuid,
    warehouse_id: Uuid,
) -> Result<Option<Standard>> {
    Ok(sqlx::query_as(
        "SELECT unit_cost, material_cost, labour_cost, overhead_cost FROM (
             SELECT 1 AS rank, s.unit_cost, s.material_cost, s.labour_cost, s.overhead_cost
             FROM item_site_standard s JOIN warehouse w ON w.site_id = s.site_id
             WHERE w.id = $3 AND s.company_id = $1 AND s.item_id = $2
             UNION ALL
             SELECT 2, unit_cost, material_cost, labour_cost, overhead_cost FROM item_standard
             WHERE company_id = $1 AND item_id = $2) found
         ORDER BY rank LIMIT 1",
    )
    .bind(company_id)
    .bind(item_id)
    .bind(warehouse_id)
    .fetch_optional(&mut *conn)
    .await?)
}

/// Write the standard of `item_id` at `site_id` (within
/// [`crate::costing::begin_activation`]).
pub async fn set_site_standard(
    conn: &mut PgConnection,
    company_id: Uuid,
    item_id: Uuid,
    site_id: Uuid,
    standard: &Standard,
    version_id: Uuid,
    since: chrono::NaiveDate,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO item_site_standard (company_id, item_id, site_id, unit_cost, material_cost,
             labour_cost, overhead_cost, version_id, since)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (company_id, item_id, site_id) DO UPDATE SET unit_cost = EXCLUDED.unit_cost,
             material_cost = EXCLUDED.material_cost, labour_cost = EXCLUDED.labour_cost,
             overhead_cost = EXCLUDED.overhead_cost, version_id = EXCLUDED.version_id,
             since = EXCLUDED.since",
    )
    .bind(company_id)
    .bind(item_id)
    .bind(site_id)
    .bind(standard.unit_cost)
    .bind(standard.material_cost)
    .bind(standard.labour_cost)
    .bind(standard.overhead_cost)
    .bind(version_id)
    .bind(since)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Remove the standard of `item_id` at `site_id` (within
/// [`crate::costing::begin_activation`]): stock there then takes the
/// company's standard. Whether there was one.
pub async fn clear_site_standard(
    conn: &mut PgConnection,
    company_id: Uuid,
    item_id: Uuid,
    site_id: Uuid,
) -> Result<bool> {
    Ok(sqlx::query(
        "DELETE FROM item_site_standard WHERE company_id = $1 AND item_id = $2 AND site_id = $3",
    )
    .bind(company_id)
    .bind(item_id)
    .bind(site_id)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        > 0)
}

/// Every level of `item_id` in `company_id` with stock, locked, and what it
/// is worth at the standard that applies to its warehouse now (its site's,
/// else the company's), rounded to `decimals`. Call it after writing the
/// new standards. A level with stock where no standard applies is refused,
/// naming the warehouse: it could not be valued at standard.
pub async fn levels_to_revalue(
    conn: &mut PgConnection,
    company_id: Uuid,
    item_id: Uuid,
    decimals: u32,
) -> Result<Vec<Revaluation>> {
    let pairs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT item_id, warehouse_id FROM stock_level
         WHERE company_id = $1 AND item_id = $2 AND qty <> 0",
    )
    .bind(company_id)
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await?;
    if pairs.is_empty() {
        return Ok(vec![]);
    }
    lock_levels(conn, company_id, pairs).await?;
    let rows: Vec<(Uuid, Decimal, Decimal, Option<Decimal>, String, String)> = sqlx::query_as(
        "SELECT l.warehouse_id, l.qty, l.value,
                stock_standard_cost(l.company_id, l.item_id, l.warehouse_id), i.code, w.code
         FROM stock_level l JOIN item i ON i.id = l.item_id JOIN warehouse w ON w.id = l.warehouse_id
         WHERE l.company_id = $1 AND l.item_id = $2 AND l.qty <> 0 ORDER BY l.warehouse_id",
    )
    .bind(company_id)
    .bind(item_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = vec![];
    for (warehouse_id, qty, value, unit_cost, item, warehouse) in rows {
        let Some(unit_cost) = unit_cost else {
            return Err(Error::validation(format!(
                "item {item} has stock in warehouse {warehouse}, where no standard applies: give \
                 it a standard for the company or for that warehouse's site"
            )));
        };
        out.push(Revaluation {
            item_id,
            warehouse_id,
            qty,
            value,
            new_value: (qty * unit_cost).round_dp(decimals),
        });
    }
    Ok(out)
}

pub(crate) fn entity() -> EntityMeta {
    let cost = |name: &str, label: &str| {
        FieldMeta::new(name, label, FieldType::Decimal)
            .unit_price()
            .readonly()
    };
    EntityMeta::new("item_site_standard", "Standard cost at a site")
        .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).readonly())
        .field(FieldMeta::new("item_id", "Item", FieldType::link("item")).readonly())
        .field(
            FieldMeta::new("site_id", "Site", FieldType::link("site"))
                .readonly()
                .help("Stock in the site's warehouses is valued at this standard."),
        )
        .field(cost("unit_cost", "Standard cost"))
        .field(cost("material_cost", "Material"))
        .field(cost("labour_cost", "Labour"))
        .field(cost("overhead_cost", "Overhead"))
        .field(
            FieldMeta::new("version_id", "Cost version", FieldType::Uuid)
                .readonly()
                .help("The cost version whose activation set it."),
        )
        .field(FieldMeta::new("since", "Since", FieldType::Date).readonly())
        .order_by(&["item_id", "site_id"])
        .read_only()
        .company_field("company_id")
}
