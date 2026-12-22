//! Item properties (stock migration 27).
//!
//! A property is a numeric measure of an item, defined once
//! (`item_property`: code, name, unit) and valued per item over time
//! (`item_property_value`: the value, the day it holds from, where it came
//! from). Values are added and never changed: the value on a day is the
//! latest recorded on or before it. A person records one with
//! [`Record`]; a quality inspection records the mean of its results when
//! its characteristic names the property; an import may too. What a
//! recipe specification limits (a share of a substance in a mix, a
//! strength, a density) is read with [`Values`].

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, EntityMeta, Error, FieldMeta, FieldType, JsonSchema,
    Origin, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Record a value of a property of an item.
pub const RECORD: &str = "item_property:record";
/// Read the values of items' properties.
pub const READ: &str = "item_property_value:read";

pub(crate) fn entities() -> Vec<EntityMeta> {
    let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
    vec![
        EntityMeta::new("item_property", "Item property")
            .field(
                FieldMeta::new("code", "Code", FieldType::Text)
                    .required()
                    .help("How recipes, specifications and imports name it."),
            )
            .field(FieldMeta::new("name", "Name", FieldType::Text).required())
            .field(
                FieldMeta::new("unit", "Unit", FieldType::Text)
                    .help("What a value counts, such as % or g/kg. Values are not converted."),
            )
            .field(FieldMeta::new(
                "description",
                "Description",
                FieldType::Text,
            ))
            .field(FieldMeta::new("active", "Active", FieldType::Bool))
            .field(created())
            .order_by(&["code"])
            .search(&["code", "name"])
            .active_field("active")
            .plural("Item properties"),
        EntityMeta::new("item_property_value", "Item property value")
            .field(FieldMeta::new("item_id", "Item", FieldType::link("item")))
            .field(FieldMeta::new(
                "property_id",
                "Property",
                FieldType::link("item_property"),
            ))
            .field(FieldMeta::new("value", "Value", FieldType::Decimal).quantity())
            .field(
                FieldMeta::new("as_of", "Holds from", FieldType::Date)
                    .help("The day the value holds from, until a later one."),
            )
            .field(
                FieldMeta::new("source", "Source", FieldType::Text)
                    .help("Where it came from: manual, inspection, import or another word."),
            )
            .field(
                FieldMeta::new("source_ref", "Source record", FieldType::Text)
                    .help("The record it came from, such as an inspection's id."),
            )
            .field(FieldMeta::new("note", "Note", FieldType::Text))
            .field(FieldMeta::new(
                "recorded_by",
                "Recorded by",
                FieldType::link("user"),
            ))
            .field(created())
            .order_by(&["item_id", "property_id", "as_of", "created_at"])
            .child_of("item", "item_id")
            .read_only(),
    ]
}

// ------------------------------------------------------------------ record

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordInput {
    /// The item the value is of.
    item_id: Uuid,
    /// The property's code (`item_property.code`).
    property: String,
    /// The value, in the property's unit.
    value: Decimal,
    /// The day it holds from; today when omitted.
    as_of: Option<NaiveDate>,
    /// Where it came from: manual (the default) or another word.
    /// `inspection` is kept for what a module records when an inspection
    /// passes, and `import` for a unit of an import: sent by anyone else,
    /// they are refused.
    source: Option<String>,
    /// The record it came from, such as an inspection's id. A value from
    /// the same source record for the same item and property is recorded
    /// once: sending it again returns the first.
    source_ref: Option<String>,
    /// A word on it.
    note: Option<String>,
}

/// One recorded value of a property of an item.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct PropertyValue {
    pub id: Uuid,
    pub item_id: Uuid,
    pub property_id: Uuid,
    pub property_code: String,
    pub property_name: String,
    pub unit: Option<String>,
    pub value: Decimal,
    pub as_of: NaiveDate,
    pub source: String,
    pub source_ref: Option<String>,
    pub note: Option<String>,
    pub recorded_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

const COLUMNS: &str = "v.id, v.item_id, v.property_id, p.code AS property_code,
    p.name AS property_name, p.unit, v.value, v.as_of, v.source, v.source_ref, v.note,
    v.recorded_by, v.created_at";

fn word(text: Option<String>, max: usize) -> Option<String> {
    text.map(|t| {
        t.chars()
            .filter(|c| !c.is_control())
            .take(max)
            .collect::<String>()
            .trim()
            .to_owned()
    })
    .filter(|t| !t.is_empty())
}

pub(crate) struct Record;

#[async_trait]
impl Command for Record {
    type Input = RecordInput;
    type Output = PropertyValue;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "item_property.record",
            "Record a value of a property of an item (item_property, by its code), holding \
             from a day (today when omitted). Values are kept as recorded: a new value from a \
             later day takes over from that day, and the value on a day is the latest recorded \
             on or before it. A value from the same source record (source and source_ref) is \
             recorded once; sending it again returns the first. Quality inspections record \
             here when their characteristic names a property; the sources inspection and \
             import are kept for the system.",
        )
        .label("Record value")
        .permission(RECORD)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<PropertyValue> {
        // Items and their properties are shared by all companies.
        ctx.actor.require_global(RECORD)?;
        let property: Option<(Uuid, bool)> =
            sqlx::query_as("SELECT id, active FROM item_property WHERE code = $1")
                .bind(input.property.trim())
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((property_id, active)) = property else {
            return Err(Error::field("property", "no item property has this code"));
        };
        if !active {
            return Err(Error::field("property", "this item property is not active"));
        }
        let item: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM item WHERE id = $1)")
            .bind(input.item_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
        if !item {
            return Err(Error::field("item_id", "no such item"));
        }
        if input.value.normalize().scale() > 6 {
            return Err(Error::field("value", "has at most 6 decimal places"));
        }
        if input.value.abs() >= Decimal::from(100_000_000_000_000i64) {
            return Err(Error::field("value", "is too large"));
        }
        let source = word(input.source, 40).unwrap_or_else(|| "manual".into());
        // The sources the system writes are taken only from the system,
        // so a value said to come from an inspection or an import did.
        let reserved = match source.to_lowercase().as_str() {
            "inspection" => !matches!(ctx.origin(), Origin::Subscriber),
            "import" => !matches!(ctx.origin(), Origin::Import { .. }),
            _ => false,
        };
        if reserved {
            return Err(Error::field(
                "source",
                format!("values from {source} are recorded by the system, not sent"),
            ));
        }
        let source_ref = word(input.source_ref, 200);
        let note = word(input.note, 2000);
        let as_of = input.as_of.unwrap_or_else(|| Utc::now().date_naive());
        if let Some(reference) = &source_ref {
            let found: Option<PropertyValue> = sqlx::query_as(&format!(
                "SELECT {COLUMNS} FROM item_property_value v
                 JOIN item_property p ON p.id = v.property_id
                 WHERE v.item_id = $1 AND v.property_id = $2 AND v.source = $3
                   AND v.source_ref = $4"
            ))
            .bind(input.item_id)
            .bind(property_id)
            .bind(&source)
            .bind(reference)
            .fetch_optional(&mut *ctx.conn)
            .await?;
            if let Some(found) = found {
                ctx.no_change();
                return Ok(found);
            }
        }
        let id = new_id();
        let recorded_by = ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id);
        sqlx::query(
            "INSERT INTO item_property_value (id, item_id, property_id, value, as_of, source,
                 source_ref, note, recorded_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8,
                     (SELECT id FROM app_user WHERE id = $9))",
        )
        .bind(id)
        .bind(input.item_id)
        .bind(property_id)
        .bind(input.value)
        .bind(as_of)
        .bind(&source)
        .bind(&source_ref)
        .bind(&note)
        .bind(recorded_by)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("item", input.item_id);
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM item_property_value v
             JOIN item_property p ON p.id = v.property_id WHERE v.id = $1"
        ))
        .bind(id)
        .fetch_one(&mut *ctx.conn)
        .await?)
    }
}

// ------------------------------------------------------------------ values

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ValuesInput {
    /// The items to give the values of.
    item_ids: Vec<Uuid>,
    /// Only these properties, by code; every property when omitted.
    #[serde(default)]
    properties: Vec<String>,
    /// The day to give the values on; today when omitted.
    on: Option<NaiveDate>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ValuesOutput {
    /// The day the values are of.
    pub on: NaiveDate,
    /// The value in force of each property each item has a value of.
    pub rows: Vec<PropertyValue>,
}

pub(crate) struct Values;

#[async_trait]
impl Command for Values {
    type Input = ValuesInput;
    type Output = ValuesOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "item_property.values",
            "The values of items' properties on a day (today when omitted): per item and \
             property, the latest value recorded on or before it, with where it came from. A \
             property an item has no value of by then is left out.",
        )
        .permission(READ)
        .rows("rows")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ValuesInput) -> Result<ValuesOutput> {
        ctx.actor.require_global(READ)?;
        if input.item_ids.len() > 1000 {
            return Err(Error::field("item_ids", "at most 1000 items at a time"));
        }
        let on = input.on.unwrap_or_else(|| Utc::now().date_naive());
        let codes: Vec<String> = input
            .properties
            .iter()
            .map(|c| c.trim().to_owned())
            .collect();
        let rows = sqlx::query_as(&format!(
            "SELECT DISTINCT ON (v.item_id, v.property_id) {COLUMNS}
             FROM item_property_value v JOIN item_property p ON p.id = v.property_id
             WHERE v.item_id = ANY($1) AND v.as_of <= $2
               AND (cardinality($3::text[]) = 0 OR p.code = ANY($3))
             ORDER BY v.item_id, v.property_id, v.as_of DESC, v.created_at DESC, v.id DESC"
        ))
        .bind(&input.item_ids)
        .bind(on)
        .bind(&codes)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(ValuesOutput { on, rows })
    }
}
