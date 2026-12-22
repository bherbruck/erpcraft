//! Changes of estimate and the units of units-of-production depreciation.
//!
//! A revision says how an asset is depreciated from a month on: what is
//! left of its cost (less salvage) over what is left of its life or of its
//! units. Nothing depreciated before that month changes; the months before
//! it must be depreciated, the month itself and later ones not yet. A
//! disposal of some of the units of a group makes a revision as well, for
//! the units that stay.

use std::collections::BTreeMap;

use chrono::{Duration, NaiveDate};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    PgConnection, Result, async_trait, entity, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::plan::{Method, Params, first_of, month_end, months_between, next_month};
use crate::{Asset, METHODS, Settings, current, locked, posted_since, settings, shown};

pub(crate) fn revision_entity() -> EntityMeta {
    let money = |name: &str, label: &str| FieldMeta::new(name, label, FieldType::Decimal).money();
    EntityMeta::new("asset_revision", "Asset revision")
        .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
        .field(FieldMeta::new(
            "asset_id",
            "Asset",
            FieldType::link("asset"),
        ))
        .field(FieldMeta::new("revision_no", "Revision", FieldType::Int))
        .field(FieldMeta::new("from_month", "From month", FieldType::Date))
        .field(FieldMeta::new(
            "kind",
            "Kind",
            FieldType::options(&["estimate", "partial_disposal"]),
        ))
        .field(FieldMeta::new(
            "document_id",
            "Disposal",
            FieldType::document("asset_disposal"),
        ))
        .field(FieldMeta::new("reason", "Reason", FieldType::Text))
        .field(FieldMeta::new(
            "method",
            "Depreciation method",
            FieldType::options(METHODS),
        ))
        .field(
            FieldMeta::new(
                "declining_rate",
                "Declining rate (% a year)",
                FieldType::Decimal,
            )
            .percent(4),
        )
        .field(FieldMeta::new(
            "remaining_life_months",
            "Remaining life (months)",
            FieldType::Int,
        ))
        .field(FieldMeta::new("remaining_units", "Remaining units", FieldType::Decimal).quantity())
        .field(money("salvage_value", "Salvage value"))
        .field(money("cost_basis", "Cost"))
        .field(money("accumulated_basis", "Accumulated depreciation"))
        .field(FieldMeta::new("quantity", "Quantity", FieldType::Decimal).quantity())
        .field(FieldMeta::new("reversed", "Reversed", FieldType::Bool))
        .field(FieldMeta::new(
            "created_at",
            "Created",
            FieldType::Timestamp,
        ))
        .order_by(&["asset_id", "revision_no"])
        .display(&["revision_no", "from_month"])
        .read_only()
        .company_field("company_id")
}

pub(crate) fn usage_entity() -> EntityMeta {
    EntityMeta::new("asset_usage", "Asset units")
        .plural("Asset units")
        .field(FieldMeta::new("company_id", "Company", FieldType::link("company")).immutable())
        .field(FieldMeta::new(
            "asset_id",
            "Asset",
            FieldType::link("asset"),
        ))
        .field(FieldMeta::new("month", "Month", FieldType::Date))
        .field(FieldMeta::new("units", "Units", FieldType::Decimal).quantity())
        .field(FieldMeta::new(
            "created_at",
            "Created",
            FieldType::Timestamp,
        ))
        .order_by(&["asset_id", "month"])
        .display(&["month", "units"])
        .read_only()
        .company_field("company_id")
}

/// A revision as the depreciation reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Revision {
    pub from_month: NaiveDate,
    pub method: String,
    pub declining_rate: Option<Decimal>,
    pub remaining_life_months: Option<i32>,
    pub remaining_units: Option<Decimal>,
    pub salvage_value: Decimal,
    pub cost_basis: Decimal,
    pub accumulated_basis: Decimal,
    pub quantity: Option<Decimal>,
}

/// The asset's latest revision that stands.
pub(crate) async fn latest(conn: &mut PgConnection, asset: Uuid) -> Result<Option<Revision>> {
    Ok(sqlx::query_as(
        "SELECT from_month, method, declining_rate, remaining_life_months, remaining_units,
                salvage_value, cost_basis, accumulated_basis, quantity
         FROM asset_revision WHERE asset_id = $1 AND NOT reversed
         ORDER BY revision_no DESC LIMIT 1",
    )
    .bind(asset)
    .fetch_optional(&mut *conn)
    .await?)
}

/// The units of every month from the plan's basis to the last month that
/// ended by `through`, in order; a month without units has zero.
pub(crate) async fn units_by_month(
    conn: &mut PgConnection,
    asset: &Asset,
    p: &Params,
    through: NaiveDate,
) -> Result<Vec<(NaiveDate, Decimal)>> {
    let mut months = Vec::new();
    let mut month = p.basis;
    while month_end(month) <= through {
        months.push(month);
        month = next_month(month);
    }
    let (Some(first), Some(last)) = (months.first().copied(), months.last().copied()) else {
        return Ok(vec![]);
    };
    let by: BTreeMap<NaiveDate, Decimal> = match asset.units_source.as_deref() {
        Some("stated") => sqlx::query_as::<_, (NaiveDate, Decimal)>(
            "SELECT month, units FROM asset_usage
             WHERE asset_id = $1 AND month BETWEEN $2 AND $3",
        )
        .bind(asset.id)
        .bind(first)
        .bind(last)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect(),
        Some("statistic") => {
            let value = asset.units_value_id.or(asset.cost_object_id);
            sqlx::query_as::<_, (NaiveDate, Decimal)>(
                "SELECT date_trunc('month', s.posting_date)::date, sum(s.qty)
                 FROM statistical_entry s
                 WHERE s.company_id = $1 AND s.statistical_account_id = $2
                   AND s.posting_date BETWEEN $3 AND $4
                   AND ($5::uuid IS NULL OR EXISTS (
                        SELECT 1 FROM dimension_set_value sv
                        WHERE sv.set_id = s.dimension_set_id AND sv.value_id = $5))
                 GROUP BY 1",
            )
            .bind(asset.company_id)
            .bind(asset.units_account_id)
            .bind(first)
            .bind(month_end(last))
            .bind(value)
            .fetch_all(&mut *conn)
            .await?
            .into_iter()
            .collect()
        }
        Some("days") => {
            let start = asset.in_service_date.unwrap_or(first);
            months
                .iter()
                .map(|m| {
                    let from = (*m).max(start);
                    let days = ((month_end(*m) - from).num_days() + 1).max(0);
                    (*m, Decimal::from(days) * p.quantity)
                })
                .collect()
        }
        _ => BTreeMap::new(),
    };
    Ok(months
        .into_iter()
        .map(|m| (m, by.get(&m).copied().unwrap_or_default()))
        .collect())
}

/// Where the asset stands at the start of `from_month`, for a revision
/// from it: the months before are depreciated, it and later ones not.
pub(crate) struct Snapshot {
    pub accumulated: Decimal,
    pub remaining_life: i32,
    pub remaining_units: Decimal,
}

pub(crate) async fn snapshot(
    conn: &mut PgConnection,
    asset: &Asset,
    settings: &Settings,
    p: &Params,
    from_month: NaiveDate,
    field: &str,
) -> Result<Snapshot> {
    if from_month < p.basis {
        return Err(Error::field(
            field,
            format!(
                "is before {}, from which the asset's depreciation is worked out: a revision \
                 goes forward",
                p.basis
            ),
        ));
    }
    let later: Option<NaiveDate> = sqlx::query_scalar(
        "SELECT max(month) FROM asset_depreciation
         WHERE asset_id = $1 AND NOT reversed AND month >= $2",
    )
    .bind(asset.id)
    .bind(from_month)
    .fetch_one(&mut *conn)
    .await?;
    if let Some(month) = later {
        return Err(Error::field(
            field,
            format!(
                "the asset is depreciated up to {} already, which is not restated: revise from \
                 the month after",
                month_end(month)
            ),
        ));
    }
    let before = from_month - Duration::days(1);
    let places = p.places;
    let due = crate::due(&mut *conn, asset, settings, places, before).await?;
    if let Some((month, _)) = due.first() {
        return Err(Error::state(format!(
            "the asset's depreciation for {} is not posted yet: depreciate up to {before} first",
            month_end(*month)
        )));
    }
    let posted = posted_since(&mut *conn, asset.id, p.basis).await?;
    let remaining_life = (p.life - p.elapsed - months_between(p.basis, from_month)).max(0);
    let remaining_units = if p.method == Method::UnitsOfProduction {
        let used: Decimal = units_by_month(&mut *conn, asset, p, before)
            .await?
            .iter()
            .map(|(_, u)| *u)
            .sum();
        (p.total_units - used).max(Decimal::ZERO)
    } else {
        p.total_units
    };
    Ok(Snapshot {
        accumulated: p.accumulated + posted,
        remaining_life,
        remaining_units,
    })
}

/// What a revision holds.
pub(crate) struct NewRevision<'a> {
    pub from_month: NaiveDate,
    pub kind: &'a str,
    pub document_id: Option<Uuid>,
    pub reason: Option<String>,
    pub method: Method,
    pub declining_rate: Option<Decimal>,
    pub remaining_life: i32,
    pub remaining_units: Decimal,
    pub salvage_value: Decimal,
    pub cost_basis: Decimal,
    pub accumulated_basis: Decimal,
    pub quantity: Option<Decimal>,
}

pub(crate) async fn insert(ctx: &mut Ctx<'_>, asset: &Asset, rev: NewRevision<'_>) -> Result<()> {
    sqlx::query(
        "INSERT INTO asset_revision (id, company_id, asset_id, revision_no, from_month, kind,
             document_id, reason, method, declining_rate, remaining_life_months,
             remaining_units, salvage_value, cost_basis, accumulated_basis, quantity, created_by)
         VALUES ($1, $2, $3,
             (SELECT COALESCE(max(revision_no), 0) + 1 FROM asset_revision WHERE asset_id = $3),
             $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
    )
    .bind(new_id())
    .bind(asset.company_id)
    .bind(asset.id)
    .bind(rev.from_month)
    .bind(rev.kind)
    .bind(rev.document_id)
    .bind(rev.reason)
    .bind(rev.method.as_str())
    .bind(rev.declining_rate)
    .bind(rev.remaining_life)
    .bind(rev.remaining_units)
    .bind(rev.salvage_value)
    .bind(rev.cost_basis)
    .bind(rev.accumulated_basis)
    .bind(rev.quantity)
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

// ------------------------------------------------------------------ revise

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReviseInput {
    /// The asset, in service or fully depreciated.
    id: Uuid,
    /// The revision holds from the month of this day. That month must not
    /// be depreciated yet, and every month before it must be.
    from: NaiveDate,
    /// Months of life left from that month on. What is left of the life
    /// worked out so far when omitted.
    remaining_life_months: Option<i32>,
    /// For units of production: the units still expected from that month
    /// on. What is left of the estimate so far when omitted.
    remaining_units: Option<Decimal>,
    /// The salvage value from then on; the current one when omitted.
    salvage_value: Option<Decimal>,
    /// The method from then on: straight_line, declining_balance,
    /// units_of_production or none. The current one when omitted.
    method: Option<String>,
    /// For declining_balance: percent of the book value a year.
    declining_rate: Option<Decimal>,
    /// For units of production, where the months' units come from from
    /// then on: stated, statistic or days. The current one when omitted.
    units_source: Option<String>,
    /// For units from statistics: the statistical account to read from
    /// then on. The current one when omitted.
    units_account_id: Option<Uuid>,
    /// For units from statistics: the dimension value to read from then
    /// on. The current one (or the cost object) when omitted.
    units_value_id: Option<Uuid>,
    /// Why the estimate changed, kept with the revision.
    reason: Option<String>,
}

pub(crate) struct Revise;

#[async_trait]
impl Command for Revise {
    type Input = ReviseInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "asset.revise_estimate",
            "Change an asset's estimate from a month on, without restating what was \
             depreciated: its remaining life, the units still expected, its salvage value or \
             its method, and where its units come from (units_source, units_account_id, \
             units_value_id, which no longer change on the asset once it is depreciated). From \
             that month the book value less the salvage value is spread over what is left. The months before must be depreciated and the month itself not yet. \
             The revision is kept (entity asset_revision) and asset.schedule shows the plan \
             it gives.",
        )
        .permission("asset:revise")
        .label("Revise estimate")
        .from_states(&["in_service", "fully_depreciated"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReviseInput) -> Result<Value> {
        let asset = locked(ctx, input.id, "asset:revise").await?;
        if asset.status != "in_service" && asset.status != "fully_depreciated" {
            return Err(Error::state(format!(
                "the asset is {}: only an asset in service has an estimate to revise",
                asset.status
            )));
        }
        let settings = settings(&mut *ctx.conn, asset.company_id).await?;
        let places =
            erpcraft_kernel::company::currency_decimals(&mut *ctx.conn, asset.company_id).await?;
        let p = current(&mut *ctx.conn, &asset, &settings, places)
            .await?
            .ok_or_else(|| Error::state("the asset is not in service"))?;
        let from_month = first_of(input.from);
        let snap = snapshot(&mut *ctx.conn, &asset, &settings, &p, from_month, "from").await?;

        let method = match input.method.as_deref() {
            Some(text) if METHODS.contains(&text) => Method::parse(text),
            Some(_) => {
                return Err(Error::field(
                    "method",
                    format!("must be one of {}", METHODS.join(", ")),
                ));
            }
            None => p.method,
        };
        let declining_rate = match (method, input.declining_rate) {
            (Method::DecliningBalance, Some(rate)) => Some(rate),
            (Method::DecliningBalance, None) if p.method == Method::DecliningBalance => {
                Some(p.rate * Decimal::from(100))
            }
            (Method::DecliningBalance, None) => {
                return Err(Error::field(
                    "declining_rate",
                    "is needed for the declining balance",
                ));
            }
            _ => None,
        };
        if declining_rate.is_some_and(|r| r <= Decimal::ZERO || r > Decimal::ONE_HUNDRED) {
            return Err(Error::field(
                "declining_rate",
                "is a percent above 0, at most 100",
            ));
        }
        let remaining_life = input.remaining_life_months.unwrap_or(snap.remaining_life);
        if !(0..=1200).contains(&remaining_life) {
            return Err(Error::field(
                "remaining_life_months",
                "is from 0 to 1200 months",
            ));
        }
        let remaining_units = input.remaining_units.unwrap_or(snap.remaining_units);
        if remaining_units < Decimal::ZERO {
            return Err(Error::field("remaining_units", "cannot be below zero"));
        }
        let units = units_change(&mut *ctx.conn, &asset, &input).await?;
        if method == Method::UnitsOfProduction {
            if remaining_units <= Decimal::ZERO {
                return Err(Error::field(
                    "remaining_units",
                    "is needed: the units still expected",
                ));
            }
            if units
                .as_ref()
                .map_or(&asset.units_source, |u| &u.0)
                .is_none()
            {
                return Err(Error::field(
                    "units_source",
                    "is needed: where each month's units come from",
                ));
            }
        }
        let salvage = input.salvage_value.unwrap_or(p.salvage);
        crate::check_places(&mut *ctx.conn, asset.company_id, "salvage_value", salvage).await?;
        let book = p.cost - snap.accumulated;
        if salvage < Decimal::ZERO || salvage > book {
            return Err(Error::field(
                "salvage_value",
                format!(
                    "is from zero to the book value at the time, {}",
                    shown(book)
                ),
            ));
        }
        insert(
            ctx,
            &asset,
            NewRevision {
                from_month,
                kind: "estimate",
                document_id: None,
                reason: input
                    .reason
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty()),
                method,
                declining_rate,
                remaining_life,
                remaining_units,
                salvage_value: salvage,
                cost_basis: p.cost,
                accumulated_basis: snap.accumulated,
                quantity: Some(p.quantity),
            },
        )
        .await?;
        // The units so far were read from the old source (the snapshot
        // above); the months from the revision on read the new one.
        if let Some((source, account, value)) = units {
            crate::allow_rewrite(&mut *ctx.conn, asset.id).await?;
            sqlx::query(
                "UPDATE asset SET units_source = $2, units_account_id = $3, units_value_id = $4
                 WHERE id = $1",
            )
            .bind(asset.id)
            .bind(source)
            .bind(account)
            .bind(value)
            .execute(&mut *ctx.conn)
            .await?;
        }
        crate::run::refresh_status(ctx, std::iter::once(asset.id)).await?;
        entity::get(ctx, "asset", asset.id).await
    }
}

/// Where the units come from after a revision that names any of it:
/// source, statistical account and dimension value; `None` when the
/// revision leaves them as they are.
async fn units_change(
    conn: &mut PgConnection,
    asset: &Asset,
    input: &ReviseInput,
) -> Result<Option<(Option<String>, Option<Uuid>, Option<Uuid>)>> {
    if input.units_source.is_none()
        && input.units_account_id.is_none()
        && input.units_value_id.is_none()
    {
        return Ok(None);
    }
    let source = input
        .units_source
        .clone()
        .or_else(|| asset.units_source.clone());
    if let Some(text) = input.units_source.as_deref()
        && !["stated", "statistic", "days"].contains(&text)
    {
        return Err(Error::field(
            "units_source",
            "must be one of stated, statistic, days",
        ));
    }
    let account = input.units_account_id.or(asset.units_account_id);
    let value = input.units_value_id.or(asset.units_value_id);
    if let Some(id) = input.units_account_id {
        let ok: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM statistical_account WHERE id = $1 AND company_id = $2)",
        )
        .bind(id)
        .bind(asset.company_id)
        .fetch_one(&mut *conn)
        .await?;
        if !ok {
            return Err(Error::field(
                "units_account_id",
                "must be a statistical account of the asset's company",
            ));
        }
    }
    if let Some(id) = input.units_value_id {
        let ok: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM dimension_value WHERE id = $1 AND company_id = $2)",
        )
        .bind(id)
        .bind(asset.company_id)
        .fetch_one(&mut *conn)
        .await?;
        if !ok {
            return Err(Error::field(
                "units_value_id",
                "must be a dimension value of the asset's company",
            ));
        }
    }
    if source.as_deref() == Some("statistic") && account.is_none() {
        return Err(Error::field(
            "units_account_id",
            "is needed for units from statistics",
        ));
    }
    Ok(Some((source, account, value)))
}

// ------------------------------------------------------------ record units

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecordUnitsInput {
    /// The asset, depreciated by units of production with units stated.
    id: Uuid,
    /// A day of the month the units are for.
    month: NaiveDate,
    /// The units the asset gave that month; replaces what was stated.
    units: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct RecordUnitsOutput {
    asset_id: Uuid,
    /// The first day of the month.
    month: NaiveDate,
    units: Decimal,
}

pub(crate) struct RecordUnits;

#[async_trait]
impl Command for RecordUnits {
    type Input = RecordUnitsInput;
    type Output = RecordUnitsOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "asset.record_units",
            "State the units an asset gave in a month (output, distance, hours), for \
             units-of-production depreciation with units_source stated. Stating a month again \
             replaces it. The next depreciation run takes them; units stated late for a month \
             already depreciated are caught up by the next month depreciated, never restated.",
        )
        .permission("asset:record_units")
        .label("Record units")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordUnitsInput) -> Result<RecordUnitsOutput> {
        let asset = locked(ctx, input.id, "asset:record_units").await?;
        if asset.status == "disposed" {
            return Err(Error::state("the asset is disposed of"));
        }
        if asset.units_source.as_deref() != Some("stated") {
            return Err(Error::state(
                "the asset's units are not stated by hand: set units_source to stated",
            ));
        }
        if input.units < Decimal::ZERO {
            return Err(Error::field("units", "cannot be below zero"));
        }
        let month = first_of(input.month);
        sqlx::query(
            "INSERT INTO asset_usage (id, company_id, asset_id, month, units)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (asset_id, month) DO UPDATE SET units = EXCLUDED.units",
        )
        .bind(new_id())
        .bind(asset.company_id)
        .bind(asset.id)
        .bind(month)
        .bind(input.units)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(RecordUnitsOutput {
            asset_id: asset.id,
            month,
            units: input.units,
        })
    }
}
