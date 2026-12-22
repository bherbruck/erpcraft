//! Forecast versions and their entries: the records, the commands that
//! keep them (a version is created, filled in bulk by whatever generates
//! it, made active, archived) and the comparisons, forecast against what
//! happened and one version against another. See ARCHITECTURE.md,
//! "Forecasts".

use std::collections::{BTreeMap, BTreeSet, HashSet};

use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::forecast::Kind;
use crate::mrp_run::FORECAST_READ;

const CREATE: &str = "forecast_version:create";
const UPDATE: &str = "forecast_version:update";
const ACTIVATE: &str = "forecast_version:activate";
const DELETE: &str = "forecast_version:delete";

/// The most entries one load takes. A larger forecast is loaded a date
/// range at a time (`from` and `to`).
pub const MAX_ENTRIES: usize = 50_000;
/// The largest load request, in bytes.
const MAX_INPUT_BYTES: usize = 32 * 1024 * 1024;
/// The longest note, in characters.
const MAX_NOTE: usize = 2000;
/// The largest quantity an entry holds (what the table's numeric(20, 6)
/// stores): less than 10^14.
const MAX_QTY: i64 = 100_000_000_000_000;
/// The years an entry may be dated in.
const YEARS: std::ops::RangeInclusive<i32> = 1900..=9999;
/// Rows written by one statement of a load.
const CHUNK: usize = 10_000;
/// The most rows a comparison returns.
const MAX_ROWS: usize = 20_000;

// ---------------------------------------------------------------- entities

pub fn version_entity() -> EntityMeta {
    EntityMeta::new("forecast_version", "Forecast version")
        .field(
            FieldMeta::new("company_id", "Company", FieldType::link("company"))
                .required()
                .immutable(),
        )
        .field(FieldMeta::new("code", "Code", FieldType::Text).required())
        .field(
            FieldMeta::new("name", "Scenario", FieldType::Text)
                .required()
                .help("What the version assumes, for people."),
        )
        .field(
            FieldMeta::new(
                "status",
                "Status",
                FieldType::labelled(&[
                    ("draft", "Draft"),
                    ("active", "Active"),
                    ("archived", "Archived"),
                ]),
            )
            .readonly()
            .help("Planning reads the active version of each source."),
        )
        .field(
            FieldMeta::new("source_system", "Source", FieldType::Text)
                .help("What generated it; empty for a version kept by hand."),
        )
        .field(
            FieldMeta::new("consume_back_days", "Consume back (days)", FieldType::Int).help(
                "How many days after a demand entry's period a sales order still consumes it.",
            ),
        )
        .field(
            FieldMeta::new(
                "consume_forward_days",
                "Consume forward (days)",
                FieldType::Int,
            )
            .help("How many days before a demand entry's period a sales order consumes it."),
        )
        .field(FieldMeta::new("note", "Note", FieldType::Text))
        .field(FieldMeta::new("entry_count", "Entries", FieldType::Int).readonly())
        .field(FieldMeta::new("loaded_at", "Last loaded", FieldType::Timestamp).readonly())
        .field(FieldMeta::new("created_by", "Created by", FieldType::link("user")).readonly())
        .field(FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly())
        .order_by(&["code"])
        .search(&["code", "name"])
        .state_field("status")
        .read_only()
        .company_field("company_id")
}

pub fn entry_entity() -> EntityMeta {
    EntityMeta::new("forecast_entry", "Forecast entry")
        .field(
            FieldMeta::new("version_id", "Version", FieldType::link("forecast_version"))
                .required()
                .immutable(),
        )
        .field(
            FieldMeta::new("company_id", "Company", FieldType::link("company"))
                .required()
                .immutable(),
        )
        .field(
            FieldMeta::new("source_key", "Source key", FieldType::Text)
                .help("The generator's own key for the entry, unique in the version."),
        )
        .field(FieldMeta::new("item_id", "Item", FieldType::link("item")).required())
        .field(FieldMeta::new(
            "warehouse_id",
            "Warehouse",
            FieldType::link("warehouse"),
        ))
        .field(FieldMeta::new("site_id", "Site", FieldType::link("site")))
        .field(
            FieldMeta::new("date", "From", FieldType::Date)
                .required()
                .help("The first day of the period, or the day."),
        )
        .field(
            FieldMeta::new("period_end", "To", FieldType::Date).help("The last day of the period."),
        )
        .field(
            FieldMeta::new("qty", "Quantity", FieldType::Decimal)
                .quantity()
                .unit_of("item_id", "uom")
                .required(),
        )
        .field(
            FieldMeta::new(
                "kind",
                "Kind",
                FieldType::labelled(&[("demand", "Demand"), ("supply", "Supply")]),
            )
            .required(),
        )
        .field(FieldMeta::new(
            "cost_object_id",
            "Cost object",
            FieldType::link("dimension_value"),
        ))
        .field(FieldMeta::new(
            "party_type",
            "Party type",
            FieldType::labelled(&[("customer", "Customer"), ("vendor", "Vendor")]),
        ))
        .field(FieldMeta::new("party_id", "Party", FieldType::Uuid))
        .field(FieldMeta::new("note", "Note", FieldType::Text))
        .field(FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly())
        .field(FieldMeta::new("updated_at", "Changed", FieldType::Timestamp).readonly())
        .order_by(&["date", "item_id"])
        .plural("Forecast entries")
        .child_of("forecast_version", "version_id")
        .read_only()
        .company_field("company_id")
}

// ----------------------------------------------------------------- version

#[derive(Debug, Clone, sqlx::FromRow, Serialize, JsonSchema)]
pub struct Version {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    /// The scenario's name.
    pub name: String,
    /// `draft`, `active` or `archived`.
    pub status: String,
    /// What generated it; none for a version kept by hand.
    pub source_system: Option<String>,
    /// Days after a demand entry's period that a sales order still
    /// consumes it.
    pub consume_back_days: i32,
    /// Days before a demand entry's period that a sales order consumes it.
    pub consume_forward_days: i32,
    pub note: Option<String>,
    /// How many entries it holds.
    pub entry_count: i32,
    /// When its entries last changed by a load.
    pub loaded_at: Option<DateTime<Utc>>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

const VERSION: &str = "SELECT id, company_id, code, name, status, source_system, consume_back_days,
            consume_forward_days, note, entry_count, loaded_at, created_by, created_at
     FROM forecast_version";

/// A version the caller may read, locked for the transaction when `lock`;
/// not found (in the same words as one that does not exist) otherwise. The
/// company is checked before anything is locked: a caller locks no version
/// it may not read.
async fn version(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<Version> {
    let missing = || Error::not_found("forecast version");
    let company: Option<Uuid> =
        sqlx::query_scalar("SELECT company_id FROM forecast_version WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    let company = company
        .filter(|c| ctx.actor.can(FORECAST_READ, *c))
        .ok_or_else(missing)?;
    let sql = format!(
        "{VERSION} WHERE id = $1 AND company_id = $2{}",
        if lock { " FOR UPDATE" } else { "" }
    );
    let found: Option<Version> = sqlx::query_as(&sql)
        .bind(id)
        .bind(company)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    found.ok_or_else(missing)
}

fn days(field: &str, value: Option<i32>) -> Result<Option<i32>> {
    match value {
        Some(d) if !(0..=366).contains(&d) => {
            Err(Error::field(field, "is a number of days from 0 to 366"))
        }
        other => Ok(other),
    }
}

fn text(value: Option<String>) -> Option<String> {
    value.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

/// A note, trimmed, none when empty; refused when longer than [`MAX_NOTE`].
fn note(value: Option<String>) -> std::result::Result<Option<String>, String> {
    let value = text(value);
    if value.as_ref().is_some_and(|n| n.chars().count() > MAX_NOTE) {
        return Err(format!("is at most {MAX_NOTE} characters"));
    }
    Ok(value)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateVersionInput {
    /// The company the forecast is of.
    company_id: Uuid,
    /// The version's code, unique in the company. Creating a code that
    /// exists, from the same source, returns that version unchanged.
    code: String,
    /// The scenario's name: what the version assumes.
    name: String,
    /// What generates the version, as it names itself; empty for one kept
    /// by hand. One version per company and source is active.
    source_system: Option<String>,
    /// Days after a demand entry's period that a sales order still
    /// consumes it; 0 when omitted.
    consume_back_days: Option<i32>,
    /// Days before a demand entry's period that a sales order consumes it;
    /// 0 when omitted.
    consume_forward_days: Option<i32>,
    /// A note for people, at most 2000 characters.
    note: Option<String>,
    /// A version of the same company whose entries the new one starts with:
    /// a scenario built on another.
    copy_from: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct CreateVersionOutput {
    #[serde(flatten)]
    pub version: Version,
    /// The version existed already: nothing was changed.
    pub existing: bool,
}

pub struct CreateVersion;

#[async_trait]
impl Command for CreateVersion {
    type Input = CreateVersionInput;
    type Output = CreateVersionOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "forecast.create_version",
            "Create a forecast version, a draft: a scenario of dated supply and demand per item \
             and warehouse or site, to fill with forecast.replace_entries and make active with \
             forecast.activate. The code is unique in the company; creating a code that exists, \
             from the same source, returns that version unchanged (existing), so a generator \
             may send it every time. copy_from starts it with another version's entries. The \
             consumption window says how far before and after a demand entry's period a sales \
             order consumes it.",
        )
        .permission(CREATE)
        .resource("forecast_version")
        .target(false)
    }

    async fn run(
        &self,
        ctx: &mut Ctx<'_>,
        input: CreateVersionInput,
    ) -> Result<CreateVersionOutput> {
        let company = input.company_id;
        ctx.require(CREATE, company)?;
        let code = input.code.trim().to_owned();
        if code.is_empty() {
            return Err(Error::field("code", "must not be empty"));
        }
        let name = input.name.trim().to_owned();
        if name.is_empty() {
            return Err(Error::field("name", "must not be empty"));
        }
        let source = text(input.source_system);
        let back = days("consume_back_days", input.consume_back_days)?.unwrap_or(0);
        let forward = days("consume_forward_days", input.consume_forward_days)?.unwrap_or(0);
        let note = note(input.note).map_err(|e| Error::field("note", e))?;
        // One create at a time per company and code.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('forecast.version'), hashtext($1))")
            .bind(format!("{company}/{code}"))
            .execute(&mut *ctx.conn)
            .await?;
        let existing: Option<Version> =
            sqlx::query_as(&format!("{VERSION} WHERE company_id = $1 AND code = $2"))
                .bind(company)
                .bind(&code)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        if let Some(version) = existing {
            // What it holds is for those who may read forecasts.
            ctx.require(FORECAST_READ, company)?;
            if version.source_system != source {
                return Err(Error::duplicate(format!(
                    "the company has a forecast version {code} from another source"
                ))
                .with_field("code"));
            }
            ctx.no_change();
            return Ok(CreateVersionOutput {
                version,
                existing: true,
            });
        }
        let from = match input.copy_from {
            Some(id) => {
                let from = version(ctx, id, false).await?;
                if from.company_id != company {
                    return Err(Error::field("copy_from", "is a version of another company"));
                }
                Some(from.id)
            }
            None => None,
        };
        let id = new_id();
        sqlx::query(
            "INSERT INTO forecast_version (id, company_id, code, name, source_system,
                 consume_back_days, consume_forward_days, note, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(company)
        .bind(&code)
        .bind(&name)
        .bind(&source)
        .bind(back)
        .bind(forward)
        .bind(note)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        if let Some(from) = from {
            sqlx::query(
                "INSERT INTO forecast_entry (id, version_id, company_id, source_key, item_id,
                     warehouse_id, site_id, date, period_end, qty, kind, cost_object_id,
                     party_type, party_id, note)
                 SELECT gen_random_uuid(), $1, company_id, source_key, item_id, warehouse_id,
                        site_id, date, period_end, qty, kind, cost_object_id, party_type,
                        party_id, note
                 FROM forecast_entry WHERE version_id = $2",
            )
            .bind(id)
            .bind(from)
            .execute(&mut *ctx.conn)
            .await?;
            recount(ctx, id).await?;
        }
        ctx.touch("forecast_version", id);
        Ok(CreateVersionOutput {
            version: version(ctx, id, false).await?,
            existing: false,
        })
    }
}

async fn recount(ctx: &mut Ctx<'_>, id: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE forecast_version SET loaded_at = now(),
             entry_count = (SELECT count(*) FROM forecast_entry WHERE version_id = $1)
         WHERE id = $1",
    )
    .bind(id)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateVersionInput {
    /// The version to change.
    id: Uuid,
    /// The scenario's new name.
    name: Option<String>,
    /// Days after a demand entry's period that a sales order still
    /// consumes it.
    consume_back_days: Option<i32>,
    /// Days before a demand entry's period that a sales order consumes it.
    consume_forward_days: Option<i32>,
    /// A note for people, at most 2000 characters; an empty one removes it.
    note: Option<String>,
}

pub struct UpdateVersion;

#[async_trait]
impl Command for UpdateVersion {
    type Input = UpdateVersionInput;
    type Output = Version;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "forecast.update_version",
            "Change a draft or active forecast version's name, note or consumption window (how \
             far before and after a demand entry's period a sales order consumes it). Fields \
             left out stay as they are. An archived version does not change.",
        )
        .permission(UPDATE)
        .resource("forecast_version")
        .from_states(&["draft", "active"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateVersionInput) -> Result<Version> {
        let v = version(ctx, input.id, true).await?;
        ctx.require(UPDATE, v.company_id)?;
        if v.status == "archived" {
            return Err(Error::state(format!(
                "forecast version {} is archived",
                v.code
            )));
        }
        let name = match input.name {
            Some(n) if n.trim().is_empty() => {
                return Err(Error::field("name", "must not be empty"));
            }
            Some(n) => n.trim().to_owned(),
            None => v.name.clone(),
        };
        let back =
            days("consume_back_days", input.consume_back_days)?.unwrap_or(v.consume_back_days);
        let forward = days("consume_forward_days", input.consume_forward_days)?
            .unwrap_or(v.consume_forward_days);
        let note = match input.note {
            Some(n) => note(Some(n)).map_err(|e| Error::field("note", e))?,
            None => v.note.clone(),
        };
        if (&name, back, forward, &note)
            == (
                &v.name,
                v.consume_back_days,
                v.consume_forward_days,
                &v.note,
            )
        {
            ctx.no_change();
            return Ok(v);
        }
        sqlx::query(
            "UPDATE forecast_version SET name = $2, consume_back_days = $3,
                 consume_forward_days = $4, note = $5
             WHERE id = $1",
        )
        .bind(v.id)
        .bind(&name)
        .bind(back)
        .bind(forward)
        .bind(&note)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("forecast_version", v.id);
        version(ctx, v.id, false).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdInput {
    /// The forecast version.
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub struct ActivateOutput {
    #[serde(flatten)]
    pub version: Version,
    /// The version of the same source that was active before, archived now.
    pub archived_id: Option<Uuid>,
}

pub struct Activate;

#[async_trait]
impl Command for Activate {
    type Input = IdInput;
    type Output = ActivateOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "forecast.activate",
            "Make a draft or archived forecast version the active one of its source: MRP and \
             stock availability plan with it from now on. The version of the same company and \
             source that was active is archived (archived_id). Activating the active version \
             changes nothing.",
        )
        .permission(ACTIVATE)
        .resource("forecast_version")
        .from_states(&["draft", "archived"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<ActivateOutput> {
        let v = version(ctx, input.id, true).await?;
        ctx.require(ACTIVATE, v.company_id)?;
        if v.status == "active" {
            ctx.no_change();
            return Ok(ActivateOutput {
                version: v,
                archived_id: None,
            });
        }
        // One activation at a time per company and source: two at once
        // would both find the old version to archive, and the second would
        // break the one-active rule.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('forecast.activate'), hashtext($1))")
            .bind(format!(
                "{}/{}",
                v.company_id,
                v.source_system.as_deref().unwrap_or("")
            ))
            .execute(&mut *ctx.conn)
            .await?;
        let archived: Option<Uuid> = sqlx::query_scalar(
            "UPDATE forecast_version SET status = 'archived'
             WHERE company_id = $1 AND COALESCE(source_system, '') = COALESCE($2, '')
               AND status = 'active'
             RETURNING id",
        )
        .bind(v.company_id)
        .bind(&v.source_system)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        sqlx::query("UPDATE forecast_version SET status = 'active' WHERE id = $1")
            .bind(v.id)
            .execute(&mut *ctx.conn)
            .await?;
        if let Some(old) = archived {
            ctx.touch("forecast_version", old);
        }
        ctx.touch("forecast_version", v.id);
        Ok(ActivateOutput {
            version: version(ctx, v.id, false).await?,
            archived_id: archived,
        })
    }
}

pub struct Archive;

#[async_trait]
impl Command for Archive {
    type Input = IdInput;
    type Output = Version;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "forecast.archive",
            "Archive a draft or active forecast version: planning no longer reads it, and its \
             entries no longer change. It can still be compared, and made active again.",
        )
        .permission(ACTIVATE)
        .resource("forecast_version")
        .from_states(&["draft", "active"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Version> {
        let v = version(ctx, input.id, true).await?;
        ctx.require(ACTIVATE, v.company_id)?;
        if v.status == "archived" {
            ctx.no_change();
            return Ok(v);
        }
        sqlx::query("UPDATE forecast_version SET status = 'archived' WHERE id = $1")
            .bind(v.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("forecast_version", v.id);
        version(ctx, v.id, false).await
    }
}

#[derive(Serialize, JsonSchema)]
pub struct DeleteOutput {
    /// The version deleted.
    pub id: Uuid,
    /// How many entries went with it.
    pub entries: i64,
}

pub struct DeleteVersion;

#[async_trait]
impl Command for DeleteVersion {
    type Input = IdInput;
    type Output = DeleteOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "forecast.delete_version",
            "Delete a draft or archived forecast version with its entries. The active version \
             is archived first.",
        )
        .permission(DELETE)
        .resource("forecast_version")
        .from_states(&["draft", "archived"])
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<DeleteOutput> {
        let v = version(ctx, input.id, true).await?;
        ctx.require(DELETE, v.company_id)?;
        if v.status == "active" {
            return Err(Error::state(format!(
                "forecast version {} is active: archive it first",
                v.code
            )));
        }
        let entries: i64 =
            sqlx::query_scalar("SELECT count(*) FROM forecast_entry WHERE version_id = $1")
                .bind(v.id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        sqlx::query("DELETE FROM forecast_version WHERE id = $1")
            .bind(v.id)
            .execute(&mut *ctx.conn)
            .await?;
        ctx.touch("forecast_version", v.id);
        Ok(DeleteOutput { id: v.id, entries })
    }
}

// -------------------------------------------------------------------- load

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartyType {
    Customer,
    Vendor,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EntryIn {
    /// The generator's own key for the entry, unique in the version (at
    /// most 200 characters): a later load with the same key changes the
    /// entry in place.
    source_key: String,
    /// The item.
    item_id: Uuid,
    /// The warehouse; or leave it out and name the site.
    warehouse_id: Option<Uuid>,
    /// The site, when the generator knows no warehouse: planning places the
    /// entry at a warehouse of the site (the one with a reorder rule for
    /// the item first, then by code).
    site_id: Option<Uuid>,
    /// The first day of the period, or the day; in the years 1900 to 9999.
    date: NaiveDate,
    /// The last day of the period, less than a year on and by the end of
    /// 9999; the date when omitted.
    period_end: Option<NaiveDate>,
    /// In the item's stock unit, zero or more and less than 10^14, at most
    /// 6 decimal places.
    qty: Decimal,
    /// `demand` or `supply`.
    kind: Kind,
    /// The cost object it is for (a general-ledger dimension value of the
    /// company).
    cost_object_id: Option<Uuid>,
    /// With party_id: whether the party is a customer or a vendor.
    party_type: Option<PartyType>,
    /// The customer or vendor it is expected from or for.
    party_id: Option<Uuid>,
    /// A note for people, at most 2000 characters.
    note: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplaceInput {
    /// The draft or active version to load.
    version_id: Uuid,
    /// Replace only the entries dated on or after this day; every entry
    /// sent must be dated within. All dates when omitted.
    from: Option<NaiveDate>,
    /// Replace only the entries dated on or before this day; every entry
    /// sent must be dated within. All dates when omitted.
    to: Option<NaiveDate>,
    /// The entries the version (within from and to) is to hold, at most
    /// 50000. Entries of the version not among them are removed.
    entries: Vec<EntryIn>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReplaceOutput {
    pub version_id: Uuid,
    /// Entries new to the version.
    pub inserted: u64,
    /// Entries whose key was there and whose values changed.
    pub updated: u64,
    /// Entries whose key was there with the same values.
    pub unchanged: u64,
    /// Entries of the version (within from and to) not sent, removed.
    pub deleted: u64,
    /// What the version holds now.
    pub entry_count: i64,
}

pub struct ReplaceEntries;

/// One entry, checked, as it is written.
struct Row {
    key: String,
    item: Uuid,
    warehouse: Option<Uuid>,
    site: Option<Uuid>,
    date: NaiveDate,
    end: NaiveDate,
    qty: Decimal,
    kind: &'static str,
    cost_object: Option<Uuid>,
    party_type: Option<&'static str>,
    party: Option<Uuid>,
    note: Option<String>,
}

fn bad(line: usize, field: Option<&str>, msg: impl std::fmt::Display) -> Error {
    Error::line("entries", line, field, msg)
}

/// The first line whose value of `of` is not among `found`.
fn missing(
    rows: &[Row],
    of: impl Fn(&Row) -> Option<Uuid>,
    found: &HashSet<Uuid>,
    field: &str,
    what: &str,
) -> Result<()> {
    if let Some((i, _)) = rows
        .iter()
        .enumerate()
        .find(|(_, r)| of(r).is_some_and(|id| !found.contains(&id)))
    {
        return Err(bad(i + 1, Some(field), format!("there is no such {what}")));
    }
    Ok(())
}

async fn ids(
    ctx: &mut Ctx<'_>,
    sql: &str,
    wanted: Vec<Uuid>,
    company: Uuid,
) -> Result<HashSet<Uuid>> {
    if wanted.is_empty() {
        return Ok(HashSet::new());
    }
    let found: Vec<Uuid> = sqlx::query_scalar(sql)
        .bind(&wanted)
        .bind(company)
        .fetch_all(&mut *ctx.conn)
        .await?;
    Ok(found.into_iter().collect())
}

#[async_trait]
impl Command for ReplaceEntries {
    type Input = ReplaceInput;
    type Output = ReplaceOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "forecast.replace_entries",
            "Load a forecast version in bulk, as a generator does: the entries sent become the \
             version's entries (within from and to, when given), each by its source_key. An \
             entry whose key is there is changed in place and keeps its id; a new key is \
             added; an entry of the version not sent is removed. Sending the same entries \
             again changes nothing. Each entry: an item, a warehouse (or a site), a day or a \
             period (date to period_end), a quantity in the item's stock unit, demand or \
             supply, and optionally a cost object, a customer or vendor and a note. At most \
             50000 entries (32 MiB) a call: load a larger forecast a date range at a time. All or \
             nothing. A draft or active version; an archived one does not change.",
        )
        .permission(UPDATE)
        .resource("forecast_version")
        .target(false)
        .from_states(&["draft", "active"])
        .max_input_bytes(MAX_INPUT_BYTES)
        .redact(&["entries"])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReplaceInput) -> Result<ReplaceOutput> {
        let v = version(ctx, input.version_id, true).await?;
        let company = v.company_id;
        ctx.require(UPDATE, company)?;
        if v.status == "archived" {
            return Err(Error::state(format!(
                "forecast version {} is archived",
                v.code
            )));
        }
        if input.entries.len() > MAX_ENTRIES {
            return Err(Error::field(
                "entries",
                format!(
                    "holds {} entries; at most {MAX_ENTRIES} a call: load a date range at a time",
                    input.entries.len()
                ),
            ));
        }
        if let (Some(from), Some(to)) = (input.from, input.to)
            && to < from
        {
            return Err(Error::field("to", "is before from"));
        }

        // Each entry on its own.
        let mut keys: HashSet<String> = HashSet::with_capacity(input.entries.len());
        let mut rows: Vec<Row> = Vec::with_capacity(input.entries.len());
        for (i, e) in input.entries.into_iter().enumerate() {
            let line = i + 1;
            let key = e.source_key.trim().to_owned();
            if key.is_empty() || key.chars().count() > 200 {
                return Err(bad(line, Some("source_key"), "is 1 to 200 characters"));
            }
            if !keys.insert(key.clone()) {
                return Err(bad(
                    line,
                    Some("source_key"),
                    format!("{key} is sent twice"),
                ));
            }
            if e.warehouse_id.is_none() && e.site_id.is_none() {
                return Err(bad(
                    line,
                    Some("warehouse_id"),
                    "names no warehouse and no site",
                ));
            }
            if input.from.is_some_and(|f| e.date < f) || input.to.is_some_and(|t| e.date > t) {
                return Err(bad(line, Some("date"), "is outside from and to"));
            }
            if !YEARS.contains(&e.date.year()) {
                return Err(bad(line, Some("date"), "is in the years 1900 to 9999"));
            }
            let end = e.period_end.unwrap_or(e.date);
            if !YEARS.contains(&end.year()) {
                return Err(bad(
                    line,
                    Some("period_end"),
                    "is in the years 1900 to 9999",
                ));
            }
            if end < e.date
                || e.date
                    .checked_add_days(Days::new(366))
                    .is_none_or(|y| end >= y)
            {
                return Err(bad(
                    line,
                    Some("period_end"),
                    "is on or after the date and less than a year on",
                ));
            }
            if e.qty < Decimal::ZERO {
                return Err(bad(line, Some("qty"), "is negative"));
            }
            if e.qty.normalize().scale() > 6 {
                return Err(bad(line, Some("qty"), "has more than 6 decimal places"));
            }
            if e.qty >= Decimal::from(MAX_QTY) {
                return Err(bad(line, Some("qty"), "is 10^14 or more"));
            }
            let entry_note = note(e.note).map_err(|msg| bad(line, Some("note"), msg))?;
            if e.party_type.is_some() != e.party_id.is_some() {
                return Err(bad(
                    line,
                    Some("party_id"),
                    "party_type and party_id go together",
                ));
            }
            rows.push(Row {
                key,
                item: e.item_id,
                warehouse: e.warehouse_id,
                site: e.site_id,
                date: e.date,
                end,
                qty: e.qty.normalize(),
                kind: e.kind.as_str(),
                cost_object: e.cost_object_id,
                party_type: e.party_type.map(|p| match p {
                    PartyType::Customer => "customer",
                    PartyType::Vendor => "vendor",
                }),
                party: e.party_id,
                note: entry_note,
            });
        }

        // What they name, all at once.
        let distinct = |of: &dyn Fn(&Row) -> Option<Uuid>| -> Vec<Uuid> {
            rows.iter()
                .filter_map(of)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        };
        let items = distinct(&|r: &Row| Some(r.item));
        let warehouses = distinct(&|r: &Row| r.warehouse);
        let sites = distinct(&|r: &Row| r.site);
        let cost_objects = distinct(&|r: &Row| r.cost_object);
        let customers = distinct(&|r: &Row| r.party.filter(|_| r.party_type == Some("customer")));
        let vendors = distinct(&|r: &Row| r.party.filter(|_| r.party_type == Some("vendor")));
        let found = ids(
            ctx,
            "SELECT id FROM item WHERE id = ANY($1) AND $2::uuid IS NOT NULL",
            items,
            company,
        )
        .await?;
        missing(&rows, |r| Some(r.item), &found, "item_id", "item")?;
        let found_sites = ids(
            ctx,
            "SELECT id FROM site WHERE id = ANY($1) AND company_id = $2",
            sites,
            company,
        )
        .await?;
        missing(
            &rows,
            |r| r.site,
            &found_sites,
            "site_id",
            "site of the company",
        )?;
        let placed: Vec<(Uuid, Option<Uuid>)> = if warehouses.is_empty() {
            vec![]
        } else {
            sqlx::query_as(
                "SELECT id, site_id FROM warehouse WHERE id = ANY($1) AND company_id = $2",
            )
            .bind(&warehouses)
            .bind(company)
            .fetch_all(&mut *ctx.conn)
            .await?
        };
        let site_of: BTreeMap<Uuid, Option<Uuid>> = placed.into_iter().collect();
        let found: HashSet<Uuid> = site_of.keys().copied().collect();
        missing(
            &rows,
            |r| r.warehouse,
            &found,
            "warehouse_id",
            "warehouse of the company",
        )?;
        if let Some((i, _)) = rows.iter().enumerate().find(|(_, r)| {
            matches!((r.warehouse, r.site), (Some(w), Some(s)) if site_of.get(&w) != Some(&Some(s)))
        }) {
            return Err(bad(i + 1, Some("site_id"), "is not the warehouse's site"));
        }
        let found = ids(
            ctx,
            "SELECT id FROM dimension_value WHERE id = ANY($1) AND company_id = $2",
            cost_objects,
            company,
        )
        .await?;
        missing(
            &rows,
            |r| r.cost_object,
            &found,
            "cost_object_id",
            "cost object of the company",
        )?;
        let found = ids(
            ctx,
            "SELECT id FROM customer WHERE id = ANY($1) AND $2::uuid IS NOT NULL",
            customers,
            company,
        )
        .await?;
        missing(
            &rows,
            |r| r.party.filter(|_| r.party_type == Some("customer")),
            &found,
            "party_id",
            "customer",
        )?;
        let found = ids(
            ctx,
            "SELECT id FROM vendor WHERE id = ANY($1) AND $2::uuid IS NOT NULL",
            vendors,
            company,
        )
        .await?;
        missing(
            &rows,
            |r| r.party.filter(|_| r.party_type == Some("vendor")),
            &found,
            "party_id",
            "vendor",
        )?;

        // Written a chunk at a time; a key that is there changes in place,
        // and only when a value differs.
        let (mut inserted, mut updated) = (0u64, 0u64);
        for chunk in rows.chunks(CHUNK) {
            let written: Vec<bool> = sqlx::query_scalar(
                "INSERT INTO forecast_entry AS f (id, version_id, company_id, source_key, item_id,
                     warehouse_id, site_id, date, period_end, qty, kind, cost_object_id,
                     party_type, party_id, note)
                 SELECT u.id, $1, $2, u.key, u.item, u.wh, u.site, u.d, u.e, u.qty, u.kind,
                        u.co, u.pt, u.pid, u.note
                 FROM unnest($3::uuid[], $4::text[], $5::uuid[], $6::uuid[], $7::uuid[],
                             $8::date[], $9::date[], $10::numeric[], $11::text[], $12::uuid[],
                             $13::text[], $14::uuid[], $15::text[])
                      AS u(id, key, item, wh, site, d, e, qty, kind, co, pt, pid, note)
                 ON CONFLICT (version_id, source_key) DO UPDATE SET
                     item_id = EXCLUDED.item_id, warehouse_id = EXCLUDED.warehouse_id,
                     site_id = EXCLUDED.site_id, date = EXCLUDED.date,
                     period_end = EXCLUDED.period_end, qty = EXCLUDED.qty, kind = EXCLUDED.kind,
                     cost_object_id = EXCLUDED.cost_object_id,
                     party_type = EXCLUDED.party_type, party_id = EXCLUDED.party_id,
                     note = EXCLUDED.note, updated_at = now()
                 WHERE (f.item_id, f.warehouse_id, f.site_id, f.date, f.period_end, f.qty, f.kind,
                        f.cost_object_id, f.party_type, f.party_id, f.note)
                       IS DISTINCT FROM
                       (EXCLUDED.item_id, EXCLUDED.warehouse_id, EXCLUDED.site_id, EXCLUDED.date,
                        EXCLUDED.period_end, EXCLUDED.qty, EXCLUDED.kind, EXCLUDED.cost_object_id,
                        EXCLUDED.party_type, EXCLUDED.party_id, EXCLUDED.note)
                 RETURNING (xmax = 0)",
            )
            .bind(v.id)
            .bind(company)
            .bind(chunk.iter().map(|_| new_id()).collect::<Vec<Uuid>>())
            .bind(chunk.iter().map(|r| r.key.clone()).collect::<Vec<String>>())
            .bind(chunk.iter().map(|r| r.item).collect::<Vec<Uuid>>())
            .bind(
                chunk
                    .iter()
                    .map(|r| r.warehouse)
                    .collect::<Vec<Option<Uuid>>>(),
            )
            .bind(chunk.iter().map(|r| r.site).collect::<Vec<Option<Uuid>>>())
            .bind(chunk.iter().map(|r| r.date).collect::<Vec<NaiveDate>>())
            .bind(chunk.iter().map(|r| r.end).collect::<Vec<NaiveDate>>())
            .bind(chunk.iter().map(|r| r.qty).collect::<Vec<Decimal>>())
            .bind(chunk.iter().map(|r| r.kind).collect::<Vec<&str>>())
            .bind(
                chunk
                    .iter()
                    .map(|r| r.cost_object)
                    .collect::<Vec<Option<Uuid>>>(),
            )
            .bind(
                chunk
                    .iter()
                    .map(|r| r.party_type)
                    .collect::<Vec<Option<&str>>>(),
            )
            .bind(chunk.iter().map(|r| r.party).collect::<Vec<Option<Uuid>>>())
            .bind(
                chunk
                    .iter()
                    .map(|r| r.note.clone())
                    .collect::<Vec<Option<String>>>(),
            )
            .fetch_all(&mut *ctx.conn)
            .await?;
            for new in written {
                if new {
                    inserted += 1;
                } else {
                    updated += 1;
                }
            }
        }
        let keys: Vec<String> = rows.into_iter().map(|r| r.key).collect();
        let sent = keys.len() as u64;
        let deleted = sqlx::query(
            "DELETE FROM forecast_entry f
             WHERE f.version_id = $1
               AND ($2::date IS NULL OR f.date >= $2) AND ($3::date IS NULL OR f.date <= $3)
               AND NOT EXISTS (SELECT 1 FROM unnest($4::text[]) k(key) WHERE k.key = f.source_key)",
        )
        .bind(v.id)
        .bind(input.from)
        .bind(input.to)
        .bind(&keys)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if inserted + updated + deleted == 0 {
            ctx.no_change();
        } else {
            recount(ctx, v.id).await?;
            ctx.touch("forecast_version", v.id);
        }
        let entry_count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM forecast_entry WHERE version_id = $1")
                .bind(v.id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        Ok(ReplaceOutput {
            version_id: v.id,
            inserted,
            updated,
            unchanged: sent - inserted - updated,
            deleted,
            entry_count,
        })
    }
}

// ----------------------------------------------------------------- compare

/// How dates are bucketed in a comparison.
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    Day,
    Week,
    #[default]
    Month,
    Quarter,
    Year,
}

impl Period {
    fn sql(self) -> &'static str {
        match self {
            Period::Day => "day",
            Period::Week => "week",
            Period::Month => "month",
            Period::Quarter => "quarter",
            Period::Year => "year",
        }
    }
}

/// Item and warehouse codes for a caller who may read them.
async fn codes(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    items: Vec<Uuid>,
) -> Result<(BTreeMap<Uuid, String>, BTreeMap<Uuid, String>)> {
    let items: BTreeMap<Uuid, String> = if ctx.actor.can_any("item:read") {
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, code FROM item WHERE id = ANY($1)")
            .bind(&items)
            .fetch_all(&mut *ctx.conn)
            .await?
            .into_iter()
            .collect()
    } else {
        BTreeMap::new()
    };
    let warehouses: BTreeMap<Uuid, String> = if ctx.actor.can("warehouse:read", company) {
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, code FROM warehouse WHERE company_id = $1")
            .bind(company)
            .fetch_all(&mut *ctx.conn)
            .await?
            .into_iter()
            .collect()
    } else {
        BTreeMap::new()
    };
    Ok((items, warehouses))
}

/// The forecast per item, warehouse, period and kind, of these versions.
#[allow(clippy::too_many_arguments)]
async fn forecast_totals(
    ctx: &mut Ctx<'_>,
    versions: &[Uuid],
    period: Period,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    item: Option<Uuid>,
    warehouse: Option<Uuid>,
    kind: Option<Kind>,
) -> Result<Vec<(Uuid, Uuid, Option<Uuid>, NaiveDate, String, Decimal)>> {
    Ok(sqlx::query_as(
        "SELECT * FROM (
             SELECT f.version_id, f.item_id,
                    forecast_warehouse(f.company_id, f.item_id, f.warehouse_id, f.site_id) AS wh,
                    date_trunc($2, f.date::timestamp)::date AS period, f.kind, sum(f.qty)
             FROM forecast_entry f
             WHERE f.version_id = ANY($1)
               AND ($3::date IS NULL OR f.date >= $3) AND ($4::date IS NULL OR f.date <= $4)
               AND ($5::uuid IS NULL OR f.item_id = $5) AND ($7::text IS NULL OR f.kind = $7)
             GROUP BY 1, 2, 3, 4, 5
         ) t
         WHERE $6::uuid IS NULL OR t.wh = $6",
    )
    .bind(versions)
    .bind(period.sql())
    .bind(from)
    .bind(to)
    .bind(item)
    .bind(warehouse)
    .bind(kind.map(Kind::as_str))
    .fetch_all(&mut *ctx.conn)
    .await?)
}

/// What an actual demand is measured by.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DemandActual {
    /// What sales orders (open and closed) asked for, by requested date.
    #[default]
    Ordered,
    /// What left the warehouse: deliveries, consumption, issues; moves
    /// between warehouses left out.
    Issued,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareActualInput {
    /// The company.
    company_id: Uuid,
    /// The version to compare; the company's active versions when omitted.
    version_id: Option<Uuid>,
    /// `day`, `week` (from Monday), `month` (the default), `quarter` or
    /// `year`.
    #[serde(default)]
    period: Period,
    /// The first day compared; the earliest entry's when omitted.
    from: Option<NaiveDate>,
    /// The last day compared; the latest entry's period end when omitted.
    to: Option<NaiveDate>,
    /// Only this item.
    item_id: Option<Uuid>,
    /// Only this warehouse.
    warehouse_id: Option<Uuid>,
    /// Only `demand` or only `supply`.
    kind: Option<Kind>,
    /// What actual demand is: `ordered` on sales orders (the default) or
    /// `issued` from stock.
    #[serde(default)]
    demand_actual: DemandActual,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CompareActualRow {
    pub item_id: Uuid,
    /// Absent for a caller who may not read items.
    pub item_code: Option<String>,
    /// Absent for an entry whose site has no warehouse to place it at.
    pub warehouse_id: Option<Uuid>,
    /// Absent for a caller who may not read warehouses.
    pub warehouse_code: Option<String>,
    /// The first day of the period.
    pub period: NaiveDate,
    /// `demand` or `supply`.
    pub kind: Kind,
    /// As forecast, in stock units.
    pub forecast: Decimal,
    /// What happened: demand ordered or issued, supply received or made
    /// (into stock, moves between warehouses left out).
    pub actual: Decimal,
    /// Actual less forecast.
    pub difference: Decimal,
    /// Actual as a percentage of the forecast, one place; none for no
    /// forecast.
    pub percent: Option<Decimal>,
}

#[derive(Serialize, JsonSchema)]
pub struct CompareActualOutput {
    pub company_id: Uuid,
    /// The versions compared.
    pub version_ids: Vec<Uuid>,
    pub rows: Vec<CompareActualRow>,
    /// More rows than one answer holds: narrow by item, warehouse or dates.
    pub truncated: bool,
}

fn percent(actual: Decimal, forecast: Decimal) -> Option<Decimal> {
    (forecast > Decimal::ZERO).then(|| {
        (actual * Decimal::from(100) / forecast)
            .round_dp(1)
            .normalize()
    })
}

pub struct CompareActual;

#[async_trait]
impl Command for CompareActual {
    type Input = CompareActualInput;
    type Output = CompareActualOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "forecast.compare_actual",
            "Forecast against what happened, per item, warehouse, period (day, week, month, \
             quarter or year) and kind, for a version or the company's active versions: the \
             forecast, the actual, the difference and the actual as a percentage of the \
             forecast. Actual demand is what sales orders asked for (ordered, by requested \
             date) or what left the warehouse (issued); actual supply is what came into it, \
             received or made. Moves between warehouses count for neither. Only the items and \
             warehouses the forecast names are compared. Takes the rights to read forecasts, \
             sales orders and stock entries.",
        )
        .report("Forecast against actual")
        .permission(FORECAST_READ)
        .resource("forecast_version")
        .target(false)
    }

    async fn run(
        &self,
        ctx: &mut Ctx<'_>,
        input: CompareActualInput,
    ) -> Result<CompareActualOutput> {
        let company = input.company_id;
        for right in [FORECAST_READ, "sales_order:read", "stock_entry:read"] {
            ctx.require(right, company)?;
        }
        let versions: Vec<Uuid> =
            match input.version_id {
                Some(id) => {
                    let v = version(ctx, id, false).await?;
                    if v.company_id != company {
                        return Err(Error::not_found("forecast version"));
                    }
                    vec![v.id]
                }
                None => sqlx::query_scalar(
                    "SELECT id FROM forecast_version WHERE company_id = $1 AND status = 'active'
                 ORDER BY code",
                )
                .bind(company)
                .fetch_all(&mut *ctx.conn)
                .await?,
            };
        let forecast = forecast_totals(
            ctx,
            &versions,
            input.period,
            input.from,
            input.to,
            input.item_id,
            input.warehouse_id,
            input.kind,
        )
        .await?;
        let span: Option<(NaiveDate, NaiveDate)> = sqlx::query_as(
            "SELECT min(date), max(period_end) FROM forecast_entry
             WHERE version_id = ANY($1) HAVING count(*) > 0",
        )
        .bind(&versions)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let mut table: BTreeMap<(Uuid, Option<Uuid>, NaiveDate, Kind), (Decimal, Decimal)> =
            BTreeMap::new();
        for (_, item, wh, period, kind, qty) in forecast {
            table
                .entry((item, wh, period, Kind::parse(&kind)))
                .or_default()
                .0 += qty;
        }
        // The nodes the forecast names, and what happened there.
        let nodes: BTreeSet<(Uuid, Uuid)> = table
            .keys()
            .filter_map(|(item, wh, _, _)| wh.map(|w| (*item, w)))
            .collect();
        if let (Some((first, last)), false) = (span, nodes.is_empty()) {
            let from = input.from.unwrap_or(first);
            let to = input.to.unwrap_or(last);
            let node_items: Vec<Uuid> = nodes.iter().map(|n| n.0).collect();
            let node_warehouses: Vec<Uuid> = nodes.iter().map(|n| n.1).collect();
            let want = |kind: Kind| input.kind.is_none_or(|k| k == kind);
            let mut actual: Vec<(Uuid, Uuid, NaiveDate, Kind, Decimal)> = vec![];
            if want(Kind::Demand) && input.demand_actual == DemandActual::Ordered {
                let ordered: Vec<(Uuid, Uuid, NaiveDate, Decimal)> = sqlx::query_as(
                    "SELECT l.item_id, l.warehouse_id,
                            date_trunc($5, COALESCE(l.requested_date, o.requested_date,
                                d.doc_date)::timestamp)::date,
                            sum(CASE WHEN d.status = 'open'
                                     THEN GREATEST(l.qty, COALESCE(p.qty_delivered - p.qty_returned, 0))
                                     ELSE GREATEST(COALESCE(p.qty_delivered - p.qty_returned, 0), 0)
                                END * l.factor)
                     FROM sales_order_line l
                     JOIN sales_order o ON o.document_id = l.document_id
                     JOIN document d ON d.id = l.document_id
                     JOIN unnest($2::uuid[], $3::uuid[]) n(item, wh)
                          ON n.item = l.item_id AND n.wh = l.warehouse_id
                     LEFT JOIN sales_order_progress p ON p.line_id = l.id
                     WHERE d.company_id = $1 AND d.status IN ('open', 'closed')
                       AND COALESCE(l.requested_date, o.requested_date, d.doc_date)
                           BETWEEN $4 AND $6
                     GROUP BY 1, 2, 3",
                )
                .bind(company)
                .bind(&node_items)
                .bind(&node_warehouses)
                .bind(from)
                .bind(input.period.sql())
                .bind(to)
                .fetch_all(&mut *ctx.conn)
                .await?;
                actual.extend(
                    ordered
                        .into_iter()
                        .map(|(i, w, p, q)| (i, w, p, Kind::Demand, q)),
                );
            }
            // The stock ledger: in and out by the sign of the movement (a
            // reversal by the sign of what it reverses); a posting that
            // moves the item both in and out is a move between places.
            let moved: Vec<(Uuid, Uuid, NaiveDate, Decimal, Decimal)> = sqlx::query_as(
                "SELECT e.item_id, e.warehouse_id, date_trunc($5, e.posting_date::timestamp)::date,
                        COALESCE(sum(e.qty) FILTER (WHERE COALESCE(r.qty, e.qty) > 0), 0),
                        COALESCE(-sum(e.qty) FILTER (WHERE COALESCE(r.qty, e.qty) < 0), 0)
                 FROM stock_entry e
                 JOIN unnest($2::uuid[], $3::uuid[]) n(item, wh)
                      ON n.item = e.item_id AND n.wh = e.warehouse_id
                 LEFT JOIN stock_entry r ON r.id = e.reverses_id
                 WHERE e.company_id = $1 AND e.posting_date BETWEEN $4 AND $6
                   AND NOT EXISTS (
                       SELECT 1 FROM stock_entry m
                       WHERE m.posting_id = COALESCE(r.posting_id, e.posting_id)
                         AND m.item_id = e.item_id AND m.reverses_id IS NULL
                         AND sign(m.qty) = -sign(COALESCE(r.qty, e.qty)))
                 GROUP BY 1, 2, 3",
            )
            .bind(company)
            .bind(&node_items)
            .bind(&node_warehouses)
            .bind(from)
            .bind(input.period.sql())
            .bind(to)
            .fetch_all(&mut *ctx.conn)
            .await?;
            for (item, wh, period, inward, outward) in moved {
                if want(Kind::Supply) {
                    actual.push((item, wh, period, Kind::Supply, inward));
                }
                if want(Kind::Demand) && input.demand_actual == DemandActual::Issued {
                    actual.push((item, wh, period, Kind::Demand, outward));
                }
            }
            // Only the kinds forecast at each node.
            let kinds: BTreeSet<(Uuid, Option<Uuid>, Kind)> =
                table.keys().map(|(i, w, _, k)| (*i, *w, *k)).collect();
            for (item, wh, period, kind, qty) in actual {
                if qty != Decimal::ZERO && kinds.contains(&(item, Some(wh), kind)) {
                    table.entry((item, Some(wh), period, kind)).or_default().1 += qty;
                }
            }
        }
        let truncated = table.len() > MAX_ROWS;
        let items: Vec<Uuid> = table
            .keys()
            .map(|k| k.0)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let (item_codes, warehouse_codes) = codes(ctx, company, items).await?;
        let rows = table
            .into_iter()
            .take(MAX_ROWS)
            .map(
                |((item_id, warehouse_id, period, kind), (forecast, actual))| CompareActualRow {
                    item_code: item_codes.get(&item_id).cloned(),
                    warehouse_code: warehouse_id.and_then(|w| warehouse_codes.get(&w).cloned()),
                    item_id,
                    warehouse_id,
                    period,
                    kind,
                    forecast: forecast.normalize(),
                    actual: actual.normalize(),
                    difference: (actual - forecast).normalize(),
                    percent: percent(actual, forecast),
                },
            )
            .collect();
        Ok(CompareActualOutput {
            company_id: company,
            version_ids: versions,
            rows,
            truncated,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompareVersionsInput {
    /// The first version, the base.
    version_id: Uuid,
    /// The second version, compared with the first; of the same company.
    other_version_id: Uuid,
    /// `day`, `week` (from Monday), `month` (the default), `quarter` or
    /// `year`.
    #[serde(default)]
    period: Period,
    /// The first day compared; every entry's when omitted.
    from: Option<NaiveDate>,
    /// The last day compared; every entry's when omitted.
    to: Option<NaiveDate>,
    /// Only this item.
    item_id: Option<Uuid>,
    /// Only this warehouse.
    warehouse_id: Option<Uuid>,
    /// Only `demand` or only `supply`.
    kind: Option<Kind>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct CompareVersionsRow {
    pub item_id: Uuid,
    /// Absent for a caller who may not read items.
    pub item_code: Option<String>,
    /// Absent for an entry whose site has no warehouse to place it at.
    pub warehouse_id: Option<Uuid>,
    /// Absent for a caller who may not read warehouses.
    pub warehouse_code: Option<String>,
    /// The first day of the period.
    pub period: NaiveDate,
    /// `demand` or `supply`.
    pub kind: Kind,
    /// In the first version, in stock units.
    pub qty: Decimal,
    /// In the second version.
    pub other_qty: Decimal,
    /// The second less the first.
    pub difference: Decimal,
}

#[derive(Serialize, JsonSchema)]
pub struct CompareVersionsOutput {
    pub version_id: Uuid,
    pub other_version_id: Uuid,
    pub rows: Vec<CompareVersionsRow>,
    /// More rows than one answer holds: narrow by item, warehouse or dates.
    pub truncated: bool,
}

pub struct CompareVersions;

#[async_trait]
impl Command for CompareVersions {
    type Input = CompareVersionsInput;
    type Output = CompareVersionsOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "forecast.compare_versions",
            "One forecast version against another of the same company, per item, warehouse, \
             period (day, week, month, quarter or year) and kind: the quantity in each and the \
             difference. For scenarios side by side, or this load against the last. Takes the \
             right to read forecasts.",
        )
        .report("Forecast versions compared")
        .permission(FORECAST_READ)
        .resource("forecast_version")
        .target(false)
    }

    async fn run(
        &self,
        ctx: &mut Ctx<'_>,
        input: CompareVersionsInput,
    ) -> Result<CompareVersionsOutput> {
        let a = version(ctx, input.version_id, false).await?;
        let b = version(ctx, input.other_version_id, false).await?;
        if a.id == b.id {
            return Err(Error::field(
                "other_version_id",
                "is the version itself: compare it with another",
            ));
        }
        if a.company_id != b.company_id {
            return Err(Error::field(
                "other_version_id",
                "is a version of another company",
            ));
        }
        let totals = forecast_totals(
            ctx,
            &[a.id, b.id],
            input.period,
            input.from,
            input.to,
            input.item_id,
            input.warehouse_id,
            input.kind,
        )
        .await?;
        let mut table: BTreeMap<(Uuid, Option<Uuid>, NaiveDate, Kind), (Decimal, Decimal)> =
            BTreeMap::new();
        for (version, item, wh, period, kind, qty) in totals {
            let cell = table
                .entry((item, wh, period, Kind::parse(&kind)))
                .or_default();
            if version == a.id {
                cell.0 += qty;
            } else {
                cell.1 += qty;
            }
        }
        let truncated = table.len() > MAX_ROWS;
        let items: Vec<Uuid> = table
            .keys()
            .map(|k| k.0)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let (item_codes, warehouse_codes) = codes(ctx, a.company_id, items).await?;
        let rows = table
            .into_iter()
            .take(MAX_ROWS)
            .map(
                |((item_id, warehouse_id, period, kind), (qty, other))| CompareVersionsRow {
                    item_code: item_codes.get(&item_id).cloned(),
                    warehouse_code: warehouse_id.and_then(|w| warehouse_codes.get(&w).cloned()),
                    item_id,
                    warehouse_id,
                    period,
                    kind,
                    qty: qty.normalize(),
                    other_qty: other.normalize(),
                    difference: (other - qty).normalize(),
                },
            )
            .collect();
        Ok(CompareVersionsOutput {
            version_id: a.id,
            other_version_id: b.id,
            rows,
            truncated,
        })
    }
}
