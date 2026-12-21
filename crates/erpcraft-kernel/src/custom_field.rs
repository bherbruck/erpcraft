//! Custom fields: fields a company adds to an entity, to the header of a
//! document type, or to the lines of one of its collections, without a
//! build.
//!
//! A definition is a row of `custom_field`; `custom_field.create`,
//! `.update`, `.hide` and `.list` manage them. Every server keeps the
//! definitions in memory ([`Cache`]) and reloads them when another server
//! (or this one) changed them: `custom_field_state.generation` changes in
//! the same transaction as the definitions, and a server asks for it at
//! most once a second, and at once after it changed a definition itself.
//!
//! Values live in one JSON object per record, `custom`: the column
//! `custom` of an entity's table (added to every entity table when the
//! kernel migrates, see [`add_columns`]), `document.custom` for a
//! document's header and `document.line_custom` for its lines, by
//! collection and line id. Callers read and write them under `custom`:
//! `data.custom` of `entity.create`, `custom` of `document.create`, and
//! `custom` of each line of a body. Lists filter, sort and search by them
//! as `custom.<name>`, and conditions read them as `record.custom.<name>`.
//!
//! A field people filter on can be `indexed`: the kernel then keeps an
//! expression index for it (`erp_cf_<id>`), built with `CREATE INDEX
//! CONCURRENTLY` by the job `custom_field.indexes` (or [`sync_indexes`]),
//! outside any transaction, so that building it never holds a lock that
//! stops the table being written. No other DDL runs from what a user
//! enters.
//!
//! Every path that reads or writes a record applies a field's rules:
//! the record's own permission, field rules of roles (which name a
//! custom field as `custom.<name>`, or all of them as `custom`), and the
//! field's own `read_permission` and `write_permission`. A link field
//! shows null to a reader who may not read the record it names, and can
//! be set only to a record the writer may read. A hidden field is read by
//! nobody, and its values stay.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_core::{Decimal, Error, Result, new_id};
use erpcraft_db::PgConnection;
use erpcraft_rules::{ColumnType, Expression, Rule};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::Kernel;
use crate::authz::{Actor, FieldAccess, Target};
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::registry::{DecimalMeta, DecimalRole, FieldType, Registry, ValueSource, is_ident};

/// The permission to define, change and hide custom fields, for all
/// companies.
pub const MANAGE: &str = "custom_field:manage";

/// The key records carry their custom fields under.
pub const KEY: &str = "custom";

/// How long a server trusts the definitions it holds before it asks the
/// database whether they changed.
const FRESH_FOR: Duration = Duration::from_secs(1);

/// The names a computed field's expression and a validation can read:
/// the record (or the line) with its custom fields under `custom`, and for
/// a line the document's header.
const NAMES: [&str; 2] = ["record", "document"];

/// The most choices a choice field has.
const MAX_CHOICES: usize = 200;

/// The longest text a text field keeps.
const MAX_TEXT: usize = 4000;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Create),
        command(Update),
        command(Hide),
        command(List),
    ]
}

// --------------------------------------------------------------- definitions

/// What kind of value a custom field holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Free text.
    Text,
    /// An exact number, with a unit of measure when `settings.unit` names
    /// one. Written as a string such as `"12.5"`.
    Number,
    /// An amount of money, in `settings.currency` or else the company's
    /// accounting currency. Written as a string such as `"12.50"`.
    Money,
    /// A day, written as `2026-03-15`.
    Date,
    /// One of `settings.options`.
    Choice,
    /// True or false.
    YesNo,
    /// The id of a record of the entity, or of a document of the type,
    /// that `settings.target` names.
    Link,
    /// Worked out when the record is read, from `settings.expression`, an
    /// expression over `record` (and `document`, for a line). Never set
    /// and never stored; a list cannot filter or sort by it.
    Computed,
    /// A file: the id of an attachment (`attachment.add`), which keeps the
    /// bytes, their hash and size limit, and whose record's permissions
    /// decide who sees it. `settings.accept` can limit the media types,
    /// such as `image/` for pictures.
    File,
}

impl Kind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Kind::Text => "text",
            Kind::Number => "number",
            Kind::Money => "money",
            Kind::Date => "date",
            Kind::Choice => "choice",
            Kind::YesNo => "yes_no",
            Kind::Link => "link",
            Kind::Computed => "computed",
            Kind::File => "file",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<Kind> {
        Some(match text {
            "text" => Kind::Text,
            "number" => Kind::Number,
            "money" => Kind::Money,
            "date" => Kind::Date,
            "choice" => Kind::Choice,
            "yes_no" => Kind::YesNo,
            "link" => Kind::Link,
            "computed" => Kind::Computed,
            "file" => Kind::File,
            _ => return None,
        })
    }
}

/// One value a choice field can take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    /// What is stored: `high`.
    pub value: String,
    /// What a person reads: "High". The value with a capital and spaces
    /// when omitted.
    #[serde(default)]
    pub label: Option<String>,
}

/// What a kind of field needs beyond its kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// For a choice: the values it can take, in the order to offer them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<Choice>,
    /// For a number: the unit it is in, such as `kg` or `h`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// For a number or money: the most decimal places a value has (a
    /// number 6, money 4 when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scale: Option<u32>,
    /// For money: the currency code of every amount. The company's
    /// accounting currency when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
    /// For a link: the entity or document type it refers to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// For a computed field: an expression over `record` (with its custom
    /// fields under `record.custom`) and, for a line, `document`:
    /// `record.custom.length * record.custom.width`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expression: Option<String>,
    /// For a file: the media types it takes, whole (`application/pdf`) or
    /// as a prefix ending in `/` (`image/`). Any when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept: Vec<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct Row {
    id: Uuid,
    resource: String,
    collection: Option<String>,
    name: String,
    label: String,
    kind: String,
    settings: Value,
    required: bool,
    default_value: Option<Value>,
    help: Option<String>,
    validation: Option<String>,
    validation_message: Option<String>,
    read_permission: Option<String>,
    write_permission: Option<String>,
    indexed: bool,
    position: i32,
    hidden: bool,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    index_error: Option<String>,
    index_retry_at: Option<DateTime<Utc>>,
}

const COLUMNS: &str = "id, resource, collection, name, label, kind, settings, required,
        default_value, help, validation, validation_message, read_permission, write_permission,
        indexed, position, hidden, created_at, updated_at, index_error, index_retry_at";

/// A custom field as the server holds it.
#[derive(Debug)]
pub struct FieldDef {
    pub id: Uuid,
    pub resource: String,
    pub collection: Option<String>,
    pub name: String,
    pub label: String,
    pub kind: Kind,
    pub settings: Settings,
    pub required: bool,
    pub default: Option<Value>,
    pub help: Option<String>,
    pub validation: Option<String>,
    pub validation_message: Option<String>,
    pub read_permission: Option<String>,
    pub write_permission: Option<String>,
    pub indexed: bool,
    pub position: i32,
    pub hidden: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Why the last build of its index failed.
    pub index_error: Option<String>,
    /// When its index is next tried, after a build failed.
    pub index_retry_at: Option<DateTime<Utc>>,
    /// The parsed expression of a computed field; an error once stored
    /// rules no longer parse.
    computed: Option<std::result::Result<Expression, String>>,
    /// The parsed validation.
    check: Option<std::result::Result<Expression, String>>,
}

impl FieldDef {
    fn from_row(row: Row) -> FieldDef {
        let settings: Settings = serde_json::from_value(row.settings).unwrap_or_default();
        let parse = |source: &str| {
            Expression::parse_stored(source, &NAMES).map_err(|error| error.to_string())
        };
        let kind = Kind::parse(&row.kind).unwrap_or(Kind::Text);
        FieldDef {
            computed: (kind == Kind::Computed)
                .then(|| settings.expression.as_deref().map(parse))
                .flatten(),
            check: row.validation.as_deref().map(parse),
            id: row.id,
            resource: row.resource,
            collection: row.collection,
            name: row.name,
            label: row.label,
            kind,
            settings,
            required: row.required,
            default: row.default_value,
            help: row.help,
            validation: row.validation,
            validation_message: row.validation_message,
            read_permission: row.read_permission,
            write_permission: row.write_permission,
            indexed: row.indexed,
            position: row.position,
            hidden: row.hidden,
            created_at: row.created_at,
            updated_at: row.updated_at,
            index_error: row.index_error,
            index_retry_at: row.index_retry_at,
        }
    }

    /// How lists and conditions name it: `custom.<name>`.
    pub fn path(&self) -> String {
        format!("{KEY}.{}", self.name)
    }

    /// What the database holds it as, for conditions over it. `None` for a
    /// computed field, which is not stored.
    pub fn column_type(&self) -> Option<ColumnType> {
        Some(match self.kind {
            Kind::Text | Kind::Choice => ColumnType::Text,
            Kind::Number | Kind::Money => ColumnType::Decimal,
            Kind::Date => ColumnType::Date,
            Kind::YesNo => ColumnType::Bool,
            Kind::Link | Kind::File => ColumnType::Uuid,
            Kind::Computed => return None,
        })
    }

    /// The field as an interface would describe a built-in one.
    pub fn field_type(&self, registry: &Registry) -> FieldType {
        match self.kind {
            Kind::Text => FieldType::Text,
            Kind::Number | Kind::Money => FieldType::Decimal,
            Kind::Date => FieldType::Date,
            Kind::YesNo => FieldType::Bool,
            Kind::Choice => FieldType::Enum {
                values: self
                    .settings
                    .options
                    .iter()
                    .map(|c| c.value.clone())
                    .collect(),
                labels: self
                    .settings
                    .options
                    .iter()
                    .map(|c| (c.value.clone(), choice_label(c)))
                    .collect(),
            },
            Kind::Link => {
                let target = self.settings.target.clone().unwrap_or_default();
                if registry.doc_type(&target).is_ok() {
                    FieldType::document(&target)
                } else {
                    FieldType::link(&target)
                }
            }
            Kind::Computed => FieldType::Json,
            Kind::File => FieldType::Uuid,
        }
    }

    fn decimal(&self) -> Option<DecimalMeta> {
        match self.kind {
            Kind::Number => Some(DecimalMeta {
                role: DecimalRole::Quantity,
                scale: Some(self.scale()),
                currency: None,
                unit: None,
            }),
            Kind::Money => Some(DecimalMeta {
                role: DecimalRole::Money,
                scale: Some(self.scale()),
                // A fixed currency is in `settings.currency`.
                currency: self
                    .settings
                    .currency
                    .is_none()
                    .then_some(ValueSource::Company),
                unit: None,
            }),
            _ => None,
        }
    }

    fn scale(&self) -> u32 {
        self.settings.scale.unwrap_or(match self.kind {
            Kind::Money => 4,
            _ => 6,
        })
    }

    /// The expression over the stored value, as SQL over the row aliased
    /// `alias`: what lists filter and sort by and what an index keeps.
    /// The name is checked to be an identifier when the field is defined.
    pub(crate) fn sql(&self, alias: &str) -> String {
        let value = format!("{alias}.{KEY}->>'{}'", self.name);
        match self.kind {
            Kind::Number | Kind::Money => format!("({value})::numeric"),
            Kind::YesNo => format!("({value})::boolean"),
            Kind::Link | Kind::File => format!("({value})::uuid"),
            // A day is kept as ISO text, which sorts as the days do.
            _ => format!("({value})"),
        }
    }

    /// The same over the bare table, for an index.
    fn index_sql(&self) -> String {
        let value = format!("{KEY}->>'{}'", self.name);
        match self.kind {
            Kind::Number | Kind::Money => format!("(({value})::numeric)"),
            Kind::YesNo => format!("(({value})::boolean)"),
            Kind::Link | Kind::File => format!("(({value})::uuid)"),
            _ => format!("(({value}))"),
        }
    }

    fn index_name(&self) -> String {
        format!("erp_cf_{}", self.id.simple())
    }
}

fn choice_label(choice: &Choice) -> String {
    choice
        .label
        .clone()
        .filter(|l| !l.trim().is_empty())
        .unwrap_or_else(|| crate::registry::humanize(&choice.value))
}

/// Every custom field the server knows, hidden ones too.
#[derive(Debug, Default)]
pub struct Defs {
    fields: Vec<Arc<FieldDef>>,
}

impl Defs {
    fn new(rows: Vec<Row>) -> Defs {
        Defs {
            fields: rows
                .into_iter()
                .map(|row| Arc::new(FieldDef::from_row(row)))
                .collect(),
        }
    }

    /// Every field, hidden ones too.
    pub fn all(&self) -> &[Arc<FieldDef>] {
        &self.fields
    }

    /// The fields of a record or a document's header (`collection`
    /// `None`), or of the lines of a collection, that are not hidden, in
    /// their order.
    pub fn shown(&self, resource: &str, collection: Option<&str>) -> Vec<Arc<FieldDef>> {
        self.fields
            .iter()
            .filter(|f| {
                !f.hidden && f.resource == resource && f.collection.as_deref() == collection
            })
            .cloned()
            .collect()
    }

    /// Whether a resource has any field that is not hidden, on its record,
    /// header or lines.
    pub fn has_shown(&self, resource: &str) -> bool {
        self.fields
            .iter()
            .any(|f| !f.hidden && f.resource == resource)
    }

    /// A field that is not hidden, by name.
    pub fn get(
        &self,
        resource: &str,
        collection: Option<&str>,
        name: &str,
    ) -> Option<&Arc<FieldDef>> {
        self.fields.iter().find(|f| {
            !f.hidden
                && f.resource == resource
                && f.collection.as_deref() == collection
                && f.name == name
        })
    }
}

// --------------------------------------------------------------------- cache

/// The definitions a server holds, and when it last made sure they are
/// current. See the module documentation.
#[derive(Default)]
pub(crate) struct Cache {
    state: RwLock<State>,
}

#[derive(Default)]
struct State {
    defs: Arc<Defs>,
    /// The generation the definitions are of; `None` before the first load.
    generation: Option<i64>,
    /// When the generation was last compared with the database's.
    checked: Option<Instant>,
    /// Counts the changes this server made, so that a load that began
    /// before one does not count as current after it.
    epoch: u64,
}

impl Cache {
    fn fresh(&self) -> Option<Arc<Defs>> {
        let state = self.state.read().unwrap_or_else(PoisonError::into_inner);
        (state.generation.is_some() && state.checked.is_some_and(|at| at.elapsed() < FRESH_FOR))
            .then(|| state.defs.clone())
    }

    fn epoch(&self) -> u64 {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .epoch
    }

    /// The definitions held, if they are of `generation`.
    fn same(&self, generation: i64, epoch: u64) -> Option<Arc<Defs>> {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        if state.generation != Some(generation) {
            return None;
        }
        if state.epoch == epoch {
            state.checked = Some(Instant::now());
        }
        Some(state.defs.clone())
    }

    fn store(&self, generation: i64, epoch: u64, defs: Arc<Defs>) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.defs = defs;
        state.generation = Some(generation);
        state.checked = (state.epoch == epoch).then(Instant::now);
    }

    /// Ask the database again before the next use: this server changed a
    /// definition.
    pub(crate) fn invalidate(&self) {
        let mut state = self.state.write().unwrap_or_else(PoisonError::into_inner);
        state.checked = None;
        state.epoch += 1;
    }

    /// What was last loaded, without asking the database: for what cannot
    /// wait for it, such as describing a resource to an agent.
    pub(crate) fn snapshot(&self) -> Arc<Defs> {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .defs
            .clone()
    }
}

/// The custom fields, current to within a second; read on `conn`, so that
/// a command sees the definitions its own transaction changed.
pub async fn defs(kernel: &Kernel, conn: &mut PgConnection) -> Result<Arc<Defs>> {
    let cache = kernel.custom_fields();
    if let Some(defs) = cache.fresh() {
        return Ok(defs);
    }
    let epoch = cache.epoch();
    let generation: i64 = sqlx::query_scalar("SELECT generation FROM custom_field_state")
        .fetch_one(&mut *conn)
        .await?;
    if let Some(defs) = cache.same(generation, epoch) {
        return Ok(defs);
    }
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM custom_field ORDER BY resource, collection NULLS FIRST, position, name"
    ))
    .fetch_all(&mut *conn)
    .await?;
    let defs = Arc::new(Defs::new(rows));
    cache.store(generation, epoch, defs.clone());
    Ok(defs)
}

/// The custom fields as last loaded, without asking the database.
pub fn snapshot(kernel: &Kernel) -> Arc<Defs> {
    kernel.custom_fields().snapshot()
}

/// Load the definitions now: when the server starts.
pub async fn load(kernel: &Kernel) -> Result<()> {
    let mut conn = kernel.pool().acquire().await?;
    kernel.custom_fields().invalidate();
    defs(kernel, &mut conn).await.map(|_| ())
}

// ------------------------------------------------------------------ columns

/// Give every entity table the kernel may write (a table, not a view) a
/// `custom` column, where it has none: what the kernel does after every
/// migration, so that a module's new entity gets one too. Adding a column
/// with a constant default rewrites no row. Returns the tables changed.
pub async fn add_columns(kernel: &Kernel) -> Result<Vec<String>> {
    let tables: BTreeSet<String> = kernel
        .registry()
        .entities()
        .filter(|e| !e.read_only)
        .map(|e| e.table.clone())
        .collect();
    let tables: Vec<String> = tables.into_iter().collect();
    let missing: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c
         WHERE c.oid IN (SELECT to_regclass(t) FROM unnest($1::text[]) AS t)
           AND c.relkind IN ('r', 'p')
           AND NOT EXISTS (
               SELECT 1 FROM pg_attribute a
               WHERE a.attrelid = c.oid AND a.attname = 'custom' AND NOT a.attisdropped)
         ORDER BY 1",
    )
    .bind(&tables)
    .fetch_all(kernel.pool())
    .await?;
    for table in &missing {
        // The name comes from the registry and is an identifier.
        if !is_ident(table) {
            continue;
        }
        sqlx::query(&format!(
            "ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {KEY} jsonb NOT NULL DEFAULT '{{}}'"
        ))
        .execute(kernel.pool())
        .await?;
    }
    if !missing.is_empty() {
        tracing::info!(
            tables = missing.len(),
            "added a custom field column to entity tables"
        );
    }
    Ok(missing)
}

/// The table a resource's values are in: an entity's own, or `document`.
fn table_of(registry: &Registry, resource: &str) -> Option<String> {
    if crate::record_type::is_type_name(resource) {
        return Some(crate::record_type::TABLE.to_owned());
    }
    if let Ok(entity) = registry.entity(resource) {
        return Some(entity.table.clone());
    }
    registry
        .doc_type(resource)
        .ok()
        .map(|_| "document".to_owned())
}

// ------------------------------------------------------------------ indexes

/// What [`sync_indexes`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct IndexSync {
    /// The indexes built.
    pub created: Vec<String>,
    /// The indexes dropped, for fields no longer indexed or hidden.
    pub dropped: Vec<String>,
}

/// Whether a field rule of a role names custom fields: `custom` for all of
/// them, `custom.<name>` for one.
pub(crate) fn is_rule_field(field: &str) -> bool {
    field == KEY
        || field
            .strip_prefix("custom.")
            .is_some_and(|name| is_ident(name) && name.len() <= 40)
}

/// The longest wait between two builds of an index that keeps failing.
const MOST_BETWEEN_BUILDS: &str = "1 day";

/// What an index of a field is to be.
struct Wanted {
    field: Uuid,
    /// `ON <table> (<expression>) [WHERE ...]`.
    definition: String,
    /// Whether it covers some rows only: those of one document type.
    partial: bool,
}

/// Build an expression index for every indexed custom field that has none,
/// and drop those of fields no longer indexed. Each runs on its own
/// connection, outside any transaction, `CONCURRENTLY`: the table can be
/// written while an index is built.
///
/// The values of every document type share the table `document`, so the
/// index of a document type's field covers that type's rows only (`WHERE
/// doc_type = ...`): writing a document of another type does not pay for
/// it.
///
/// A build that fails leaves an invalid index, which writes still pay for:
/// it is dropped at once. The field records why (`index_error`, without
/// the values that caused it, which its readers may not be allowed to
/// see) and when to try again (`index_retry_at`): 30 seconds after the
/// first failure, twice as long after each next one, at most a day. A
/// change to the definition tries again at once.
pub async fn sync_indexes(kernel: &Kernel) -> Result<IndexSync> {
    let mut conn = kernel.pool().acquire().await?;
    let defs = defs(kernel, &mut conn).await?;
    let registry = kernel.registry();
    let mut wanted: BTreeMap<String, Wanted> = BTreeMap::new();
    for def in defs.all() {
        if !def.indexed || def.hidden || def.kind == Kind::Computed || def.collection.is_some() {
            continue;
        }
        let Some(table) = table_of(registry, &def.resource) else {
            continue;
        };
        let (definition, partial) = if table == crate::record_type::TABLE {
            // The name of a record type is checked when it is defined and
            // by the table: `x_` names, letters, digits, `_` and one dot.
            if !crate::record_type::is_type_name(&def.resource) {
                continue;
            }
            (
                format!(
                    "ON {table} ({}) WHERE type = '{}'",
                    def.index_sql(),
                    def.resource
                ),
                true,
            )
        } else if table == "document" {
            // The type is an identifier: checked when the field is defined
            // and by the table.
            if !is_ident(&def.resource) {
                continue;
            }
            (
                format!(
                    "ON document ({}) WHERE doc_type = '{}'",
                    def.index_sql(),
                    def.resource
                ),
                true,
            )
        } else {
            (format!("ON {table} ({})", def.index_sql()), false)
        };
        wanted.insert(
            def.index_name(),
            Wanted {
                field: def.id,
                definition,
                partial,
            },
        );
    }
    // Fields whose last build failed: when each is due again.
    let failing: BTreeMap<Uuid, bool> = sqlx::query_as::<_, (Uuid, bool)>(
        "SELECT id, coalesce(index_retry_at <= now(), true) FROM custom_field
         WHERE index_failures > 0 OR index_error IS NOT NULL",
    )
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let existing: Vec<(String, bool, bool)> = sqlx::query_as(
        "SELECT c.relname::text, i.indisvalid, i.indpred IS NOT NULL FROM pg_index i
         JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema() AND c.relname LIKE 'erp\\_cf\\_%'",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut done = IndexSync::default();
    let mut kept: BTreeSet<&str> = BTreeSet::new();
    for (name, valid, partial) in &existing {
        // An index as it should be stays. One left invalid by a build that
        // failed, or built before a document type's index covered its rows
        // only, goes.
        let fits = wanted
            .get(name)
            .is_some_and(|w| *valid && *partial == w.partial);
        if fits {
            kept.insert(name.as_str());
            continue;
        }
        sqlx::query(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
            .execute(&mut *conn)
            .await?;
        if !wanted.contains_key(name) {
            done.dropped.push(name.clone());
        }
    }
    let mut changed = false;
    for (name, want) in &wanted {
        if kept.contains(name.as_str()) {
            if failing.contains_key(&want.field) {
                index_built(&mut conn, want.field).await?;
                changed = true;
            }
            continue;
        }
        if failing.get(&want.field) == Some(&false) {
            // Not yet due again.
            continue;
        }
        let built = sqlx::query(&format!(
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS {name} {}",
            want.definition
        ))
        .execute(&mut *conn)
        .await;
        match built {
            Ok(_) => {
                done.created.push(name.clone());
                if failing.contains_key(&want.field) {
                    index_built(&mut conn, want.field).await?;
                    changed = true;
                }
            }
            Err(error) => {
                tracing::warn!(index = %name, %error, "a custom field index could not be built");
                // What the failed build left would be kept up by every write.
                sqlx::query(&format!("DROP INDEX CONCURRENTLY IF EXISTS {name}"))
                    .execute(&mut *conn)
                    .await?;
                sqlx::query(&format!(
                    "UPDATE custom_field SET index_error = $2,
                         index_retry_at = now() + least(
                             interval '30 seconds' * power(2, least(index_failures, 16)),
                             interval '{MOST_BETWEEN_BUILDS}'),
                         index_failures = index_failures + 1
                     WHERE id = $1"
                ))
                .bind(want.field)
                .bind(index_failure(&error))
                .execute(&mut *conn)
                .await?;
                changed = true;
            }
        }
    }
    if changed {
        kernel.custom_fields().invalidate();
    }
    Ok(done)
}

/// Forget the failures of a field whose index now stands.
async fn index_built(conn: &mut PgConnection, field: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE custom_field SET index_error = NULL, index_failures = 0, index_retry_at = NULL
         WHERE id = $1",
    )
    .bind(field)
    .execute(conn)
    .await?;
    Ok(())
}

/// Why a build failed, as a field's definition shows it: the kind of
/// failure, never the database's own words, which can quote a stored
/// value. The log has those.
fn index_failure(error: &sqlx::Error) -> String {
    let code = error
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned());
    match code.as_deref() {
        // A value that is not a number, a day, true or false, or an id.
        Some("22P02" | "22003" | "22007" | "22008" | "22018") => {
            "a stored value does not fit the field's kind".to_owned()
        }
        Some(code @ ("53100" | "53200" | "53300")) => {
            format!("the database ran short of resources (SQLSTATE {code})")
        }
        Some(code) => format!("the database refused to build it (SQLSTATE {code})"),
        None => "the database could not be reached to build it".to_owned(),
    }
}

/// Keeps the indexes of custom fields as their definitions say.
pub(crate) struct IndexJob;

#[async_trait]
impl crate::jobs::Job for IndexJob {
    fn name(&self) -> &'static str {
        "custom_field.indexes"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(30)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        let done = sync_indexes(kernel).await?;
        if !done.created.is_empty() || !done.dropped.is_empty() {
            tracing::info!(created = ?done.created, dropped = ?done.dropped, "custom field indexes");
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ reading

/// Who reads, under which permission, and what their rules let them see
/// of one record.
pub(crate) struct Reading<'a> {
    pub actor: &'a Actor,
    /// The fields the reader's rules allow on this record.
    pub access: &'a FieldAccess,
    pub target: Target,
    /// The record as permission rules see it, for a field's own
    /// `read_permission`.
    pub record: &'a Value,
}

impl Reading<'_> {
    fn allows(&self, def: &FieldDef) -> bool {
        !def.hidden
            && self.access.allows_custom(&def.name)
            && def
                .read_permission
                .as_deref()
                .is_none_or(|permission| self.actor.can_on(permission, self.target, self.record))
    }
}

/// The values a reader sees of one record: every field of `fields` they
/// may read, null where the record has none, and the computed fields
/// worked out over what they may read. `base` is the rest of the record
/// as the reader sees it and rules read it; `document` the header, for a
/// line.
pub(crate) fn present(
    reading: &Reading<'_>,
    fields: &[Arc<FieldDef>],
    stored: Option<&Value>,
    base: &Value,
    document: Option<&Value>,
) -> Map<String, Value> {
    let mut shown = Map::new();
    for def in fields.iter().filter(|d| d.kind != Kind::Computed) {
        if reading.allows(def) {
            let value = stored
                .and_then(|s| s.get(&def.name))
                .cloned()
                .unwrap_or(Value::Null);
            shown.insert(def.name.clone(), value);
        }
    }
    let computed: Vec<&Arc<FieldDef>> = fields
        .iter()
        .filter(|d| d.kind == Kind::Computed && reading.allows(d))
        .collect();
    if !computed.is_empty() {
        let variables = variables(fields, base, &shown, document);
        for def in computed {
            let value = match &def.computed {
                Some(Ok(expression)) => expression.evaluate(&variables).unwrap_or(Value::Null),
                _ => Value::Null,
            };
            shown.insert(def.name.clone(), value);
        }
    }
    shown
}

/// What an expression of a field reads: `record`, the record with its
/// custom fields under `custom` (amounts as numbers), and `document`.
fn variables(
    fields: &[Arc<FieldDef>],
    base: &Value,
    custom: &Map<String, Value>,
    document: Option<&Value>,
) -> Value {
    let mut record = match base {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    record.insert(KEY.into(), rules_view(fields, custom));
    json!({ "record": record, "document": document.cloned().unwrap_or(Value::Null) })
}

/// Custom values as rules see them: numbers and amounts as numbers.
pub(crate) fn rules_view(fields: &[Arc<FieldDef>], custom: &Map<String, Value>) -> Value {
    let mut out = custom.clone();
    for def in fields
        .iter()
        .filter(|d| matches!(d.kind, Kind::Number | Kind::Money))
    {
        if let Some(number) = out
            .get(&def.name)
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<f64>().ok())
        {
            out.insert(def.name.clone(), json!(number));
        }
    }
    Value::Object(out)
}

/// Blank every link among `values` that names a record the reader may not
/// read, and every file on a record they may not read, so that neither
/// shows what its reader cannot see. A link to a resource of a module this
/// installation does not have holds its id: there is nothing to read it
/// by, and the id is all the record ever held.
pub(crate) async fn hide_unreadable_links(
    ctx: &mut Ctx<'_>,
    fields: &[Arc<FieldDef>],
    values: &mut [&mut Map<String, Value>],
) -> Result<()> {
    if ctx.actor.is_full_admin() {
        return Ok(());
    }
    for def in fields.iter().filter(|d| d.kind == Kind::File) {
        let ids: Vec<Uuid> = values
            .iter()
            .filter_map(|v| v.get(&def.name).and_then(Value::as_str))
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            continue;
        }
        let shown = crate::attachment::shown_to(ctx, &ids).await?;
        for value in values.iter_mut() {
            let visible = value
                .get(&def.name)
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_none_or(|id| shown.contains_key(&id));
            if !visible {
                value.insert(def.name.clone(), Value::Null);
            }
        }
    }
    for def in fields.iter().filter(|d| d.kind == Kind::Link) {
        if !known_target(ctx.kernel.registry(), def.settings.target.as_deref()) {
            continue;
        }
        let ids: Vec<Uuid> = values
            .iter()
            .filter_map(|v| v.get(&def.name).and_then(Value::as_str))
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            continue;
        }
        let target = def.settings.target.as_deref().unwrap_or_default();
        let readable = readable(ctx, target, &ids).await?;
        for value in values.iter_mut() {
            let visible = value
                .get(&def.name)
                .and_then(Value::as_str)
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_none_or(|id| readable.contains(&id));
            if !visible {
                value.insert(def.name.clone(), Value::Null);
            }
        }
    }
    Ok(())
}

/// Whether a link's target is something this installation has: an entity
/// or a document type of an installed module, or a record type.
pub(crate) fn known_target(registry: &Registry, target: Option<&str>) -> bool {
    let target = target.unwrap_or_default();
    registry.entity(target).is_ok()
        || registry.doc_type(target).is_ok()
        || crate::record_type::is_type_name(target)
}

/// Of `ids`, the records of `target` (an entity or a document type) the
/// actor may read.
async fn readable(ctx: &mut Ctx<'_>, target: &str, ids: &[Uuid]) -> Result<BTreeSet<Uuid>> {
    let registry = ctx.kernel.registry();
    if registry.entity(target).is_ok() {
        return crate::entity::readable_ids(ctx, target, ids).await;
    }
    if crate::record_type::is_type_name(target) {
        return crate::record_type::reachable(ctx, target, "read", ids).await;
    }
    if registry.doc_type(target).is_ok() {
        // Of the type the field links to, and readable.
        let of_type: Vec<Uuid> =
            sqlx::query_scalar("SELECT id FROM document WHERE id = ANY($1) AND doc_type = $2")
                .bind(ids)
                .bind(target)
                .fetch_all(&mut *ctx.conn)
                .await?;
        return crate::document::readable(ctx, &of_type).await;
    }
    Ok(BTreeSet::new())
}

// ------------------------------------------------------------------ writing

/// Who writes the custom fields of one record, and how.
pub(crate) struct Writing<'a> {
    pub resource: &'a str,
    /// For a line: its collection, and its place counted from 1.
    pub line: Option<(&'a str, usize)>,
    /// The fields the writer's rules allow on this record, for the write.
    pub access: &'a FieldAccess,
    pub target: Target,
    /// The record as permission rules see it, for a field's own
    /// `write_permission`.
    pub record: &'a Value,
    pub creating: bool,
    /// Refuse a new record without its required fields: a person entered
    /// it (`entity.create`, `document.create`). A record another command
    /// makes gets the defaults only.
    pub required: bool,
}

impl Writing<'_> {
    fn error(&self, def_name: &str, message: impl std::fmt::Display) -> Error {
        let path = format!("{KEY}.{def_name}");
        match self.line {
            Some((collection, line)) => Error::line(
                collection,
                line,
                Some(&path),
                format!("field '{path}' {message}"),
            ),
            None => Error::field(&path, message),
        }
    }

    fn collection(&self) -> Option<&str> {
        self.line.map(|(collection, _)| collection)
    }
}

/// Check what a caller sent under `custom` for one record and work out
/// what to store: the values it had (`current`, hidden fields' too) with
/// the sent ones over them, and on a new record the defaults of fields
/// not sent. `None`: nothing to store (an update that sent none).
/// `variables` gives what a validation reads, from the custom values the
/// record will have (as [`rules_view`] gives them, already cut down to
/// those the writer may read): the rest of the record and the document
/// as the writer may read them, so that whether a rule holds never tells
/// a writer a value withheld from them.
pub(crate) async fn prepare(
    ctx: &mut Ctx<'_>,
    defs: &Defs,
    writing: &Writing<'_>,
    current: Option<&Value>,
    sent: Option<Value>,
    variables: impl Fn(&Value) -> Value,
) -> Result<Option<Map<String, Value>>> {
    let collection = writing.collection();
    let sent = match sent {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map,
        Some(_) => {
            let error = Error::validation(format!(
                "'{KEY}' must be an object of custom field names and values"
            ));
            return Err(match writing.line {
                Some((c, l)) => error.with_line(c, l).with_field(KEY),
                None => error.with_field(KEY),
            });
        }
    };
    let fields = defs.shown(writing.resource, collection);
    if sent.is_empty() && !writing.creating {
        return Ok(None);
    }
    if sent.is_empty() && fields.is_empty() && current.is_none() {
        return Ok(None);
    }
    let mut merged: Map<String, Value> = match current {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    let mut written: Vec<Arc<FieldDef>> = vec![];
    for (name, value) in sent {
        let def = defs
            .get(writing.resource, collection, &name)
            .ok_or_else(|| {
                let known: Vec<&str> = fields
                    .iter()
                    .filter(|f| f.kind != Kind::Computed)
                    .map(|f| f.name.as_str())
                    .collect();
                let path = format!("{KEY}.{name}");
                let message = if known.is_empty() {
                    format!("unknown field '{path}': there are no custom fields here")
                } else {
                    format!(
                        "unknown field '{path}'; the custom fields are {}",
                        known.join(", ")
                    )
                };
                let error = Error::validation(message).with_field(&path);
                match writing.line {
                    Some((c, l)) => error.with_line(c, l),
                    None => error,
                }
            })?;
        if def.kind == Kind::Computed {
            return Err(writing.error(&name, "is worked out and cannot be set"));
        }
        let allowed = writing.access.allows_custom(&name)
            && def.write_permission.as_deref().is_none_or(|permission| {
                ctx.actor.can_on(permission, writing.target, writing.record)
            });
        if !allowed {
            let path = format!("{KEY}.{name}");
            return Err(
                Error::forbidden(format!("you may not set field '{path}'")).with_field(path)
            );
        }
        let value = normalize(def, &value).map_err(|why| writing.error(&name, why))?;
        if value.is_null() && def.required {
            return Err(writing.error(&name, "is required"));
        }
        merged.insert(name, value);
        written.push(def.clone());
    }
    if writing.creating {
        for def in fields.iter().filter(|f| f.kind != Kind::Computed) {
            let missing = merged.get(&def.name).is_none_or(Value::is_null);
            if !missing {
                continue;
            }
            if let Some(default) = &def.default {
                merged.insert(def.name.clone(), default.clone());
                written.push(def.clone());
            } else if def.required && writing.required {
                return Err(writing.error(&def.name, "is required"));
            }
        }
    }
    // A link names a record the writer may read, and a missing record is
    // refused in the same words as one they may not read.
    for def in written.iter().filter(|d| d.kind == Kind::Link) {
        let Some(id) = merged
            .get(&def.name)
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        let target = def.settings.target.as_deref().unwrap_or_default();
        if !readable(ctx, target, &[id]).await?.contains(&id) {
            return Err(writing.error(&def.name, format_args!("names no {target} you may read")));
        }
    }
    // A file is an attachment the writer may read, not removed, of a media
    // type the field takes; one that is not is refused in the same words.
    for def in written.iter().filter(|d| d.kind == Kind::File) {
        let Some(id) = merged
            .get(&def.name)
            .and_then(Value::as_str)
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            continue;
        };
        let shown = crate::attachment::shown_to(ctx, &[id]).await?;
        let Some(media_type) = shown.get(&id) else {
            return Err(writing.error(&def.name, "names no attachment you may read"));
        };
        if !accepts(&def.settings.accept, media_type.as_deref()) {
            return Err(writing.error(
                &def.name,
                format_args!(
                    "takes files of the media types {}; this one is {}",
                    def.settings.accept.join(", "),
                    media_type.as_deref().unwrap_or("not given")
                ),
            ));
        }
    }
    // The rules of the fields written, over the record as it will be, as
    // the writer may read it: the custom fields they may read and those
    // they write, never one withheld from them (or a hidden one's value, or
    // a link to a record they may not read), whose value the outcome of a
    // rule would otherwise tell them. `variables` gives the rest of the
    // record likewise.
    let checked: Vec<&Arc<FieldDef>> = written.iter().filter(|d| d.check.is_some()).collect();
    if !checked.is_empty() {
        let reads = ctx.actor.fields(
            &format!("{}:read", writing.resource),
            writing.target,
            writing.record,
        );
        let reading = Reading {
            actor: ctx.actor,
            access: &reads,
            target: writing.target,
            record: writing.record,
        };
        let mut seen: Map<String, Value> = merged
            .iter()
            .filter(|(name, _)| {
                written.iter().any(|d| &d.name == *name)
                    || fields
                        .iter()
                        .any(|d| &d.name == *name && d.kind != Kind::Computed && reading.allows(d))
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        hide_unreadable_links(ctx, &fields, &mut [&mut seen]).await?;
        let variables = variables(&rules_view(&fields, &seen));
        for def in checked {
            let holds = match &def.check {
                Some(Ok(expression)) => expression.is_true(&variables),
                Some(Err(why)) => Err(Error::validation(why.clone())),
                None => Ok(true),
            };
            match holds {
                Ok(true) => {}
                Ok(false) => {
                    let message = def
                        .validation_message
                        .clone()
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or_else(|| {
                            format!(
                                "does not meet its rule `{}`",
                                def.validation.as_deref().unwrap_or_default()
                            )
                        });
                    return Err(writing.error(&def.name, message));
                }
                Err(error) => {
                    return Err(writing.error(
                        &def.name,
                        format_args!("cannot be checked against its rule: {error}"),
                    ));
                }
            }
        }
    }
    Ok(Some(merged))
}

/// A value as a field of `kind` with `settings` stores it, or why it cannot
/// be: what a record type checks when a field changes kind.
pub(crate) fn normalize_kind(
    kind: Kind,
    settings: &Settings,
    value: &Value,
) -> std::result::Result<Value, String> {
    normalize_as(kind, settings, value)
}

/// Whether a file of `media_type` fits a field that takes `accept`: any
/// when it names none; else a media type named whole or by a prefix
/// ending in `/`.
pub(crate) fn accepts(accept: &[String], media_type: Option<&str>) -> bool {
    if accept.is_empty() {
        return true;
    }
    let Some(media_type) = media_type.map(str::to_ascii_lowercase) else {
        return false;
    };
    accept.iter().any(|a| {
        let a = a.trim();
        if a.ends_with('/') {
            media_type.starts_with(a)
        } else {
            media_type == a
        }
    })
}

/// A value as it is stored, or why it cannot be.
fn normalize(def: &FieldDef, value: &Value) -> std::result::Result<Value, String> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    normalize_as(def.kind, &def.settings, value)
}

fn normalize_as(
    kind: Kind,
    settings: &Settings,
    value: &Value,
) -> std::result::Result<Value, String> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    match kind {
        Kind::Text => match value {
            Value::String(text) if text.chars().count() <= MAX_TEXT => Ok(json!(text)),
            Value::String(_) => Err(format!("has at most {MAX_TEXT} characters")),
            _ => Err("must be a text".into()),
        },
        Kind::Number | Kind::Money => {
            let text = match value {
                Value::String(text) => text.trim().to_owned(),
                Value::Number(number) => number.to_string(),
                _ => String::new(),
            };
            let number = Decimal::from_str(&text)
                .or_else(|_| Decimal::from_scientific(&text))
                .map_err(|_| {
                    "must be a number, written as a string such as \"12.50\"".to_owned()
                })?;
            let scale = settings
                .scale
                .unwrap_or(if kind == Kind::Money { 4 } else { 6 });
            if number.normalize().scale() > scale {
                return Err(format!("has at most {scale} decimal places"));
            }
            Ok(json!(number.to_string()))
        }
        Kind::Date => value
            .as_str()
            .and_then(|text| NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").ok())
            .map(|day| json!(day.to_string()))
            .ok_or_else(|| "must be a day, written as 2026-03-15".into()),
        Kind::Choice => match value.as_str() {
            Some(text) if settings.options.iter().any(|c| c.value == text) => Ok(json!(text)),
            _ => Err(format!(
                "must be one of: {}",
                settings
                    .options
                    .iter()
                    .map(|c| c.value.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        },
        Kind::YesNo => match value {
            Value::Bool(b) => Ok(json!(b)),
            _ => Err("must be true or false".into()),
        },
        Kind::Link => value
            .as_str()
            .and_then(|text| Uuid::parse_str(text.trim()).ok())
            .map(|id| json!(id))
            .ok_or_else(|| "must be the id of a record".into()),
        Kind::File => value
            .as_str()
            .and_then(|text| Uuid::parse_str(text.trim()).ok())
            .map(|id| json!(id))
            .ok_or_else(|| "must be the id of an attachment (attachment.add)".into()),
        Kind::Computed => Err("is worked out and cannot be set".into()),
    }
}

/// A value a list is filtered by, as it compares with the stored one; the
/// text of the bind and the SQL type to cast it to.
pub(crate) fn filter_value(def: &FieldDef, value: &str) -> Result<(String, &'static str)> {
    let path = def.path();
    let parsed = match def.kind {
        Kind::YesNo => match value {
            "true" | "false" => json!(value == "true"),
            _ => return Err(Error::field(&path, "is filtered by true or false")),
        },
        Kind::Computed => {
            return Err(Error::validation(format!(
                "cannot filter by '{path}': it is worked out when read"
            ))
            .with_field(path));
        }
        _ => json!(value),
    };
    let normalized = normalize(def, &parsed).map_err(|why| Error::field(&path, why))?;
    let text = match normalized {
        Value::String(text) => text,
        other => other.to_string(),
    };
    let cast = match def.kind {
        Kind::Number | Kind::Money => "numeric",
        Kind::YesNo => "boolean",
        Kind::Link | Kind::File => "uuid",
        _ => "text",
    };
    Ok((text, cast))
}

/// The condition a list adds for `custom.<name>=<value>`, over the row
/// aliased `alias`, with its value in `binds`. A link the reader may not
/// follow shows them null, so filtering by the id of a record they may not
/// read matches nothing, as for an id that names no record: otherwise the
/// list would tell them which records link to it.
pub(crate) async fn filter_sql(
    ctx: &mut Ctx<'_>,
    def: &FieldDef,
    value: &str,
    alias: &str,
    binds: &mut Vec<erpcraft_rules::Bind>,
) -> Result<String> {
    let (text, cast) = filter_value(def, value)?;
    if def.kind == Kind::Link && !ctx.actor.is_full_admin() {
        let target = def.settings.target.as_deref().unwrap_or_default();
        let followed = match Uuid::parse_str(&text) {
            Ok(id) => readable(ctx, target, &[id]).await?.contains(&id),
            Err(_) => false,
        };
        if !followed {
            return Ok("false".to_owned());
        }
    }
    if def.kind == Kind::File && !ctx.actor.is_full_admin() {
        let followed = match Uuid::parse_str(&text) {
            Ok(id) => crate::attachment::shown_to(ctx, &[id])
                .await?
                .contains_key(&id),
            Err(_) => false,
        };
        if !followed {
            return Ok("false".to_owned());
        }
    }
    binds.push(erpcraft_rules::Bind::Text(Some(text)));
    Ok(format!("{} = ${}::{cast}", def.sql(alias), binds.len()))
}

/// The custom field a list names as `custom.<name>`, if the reader may
/// filter or sort by it under `permission` (`item:read`): not a field
/// that may be withheld from them on some record, or its values would
/// leak through the order or the count.
pub(crate) fn queryable<'d>(
    actor: &Actor,
    defs: &'d Defs,
    resource: &str,
    permission: &str,
    name: &str,
) -> Result<&'d Arc<FieldDef>> {
    let path = format!("{KEY}.{name}");
    let def = defs.get(resource, None, name).ok_or_else(|| {
        let known: Vec<String> = defs
            .shown(resource, None)
            .iter()
            .filter(|d| d.kind != Kind::Computed)
            .map(|d| d.path())
            .collect();
        Error::validation(if known.is_empty() {
            format!("unknown field '{path}': {resource} has no custom fields")
        } else {
            format!(
                "unknown field '{path}'; the custom fields of {resource} are {}",
                known.join(", ")
            )
        })
        .with_field(&path)
    })?;
    if def.kind == Kind::Computed {
        return Err(Error::validation(format!(
            "cannot filter or sort by '{path}': it is worked out when read"
        ))
        .with_field(path));
    }
    if !may_query(actor, def, permission) {
        return Err(
            Error::forbidden(format!("you may not filter or sort by field '{path}'"))
                .with_field(path),
        );
    }
    Ok(def)
}

/// Whether the reader may filter and sort by a field: they read it on
/// every record they may read.
pub(crate) fn may_query(actor: &Actor, def: &FieldDef, permission: &str) -> bool {
    if actor.is_full_admin() {
        return true;
    }
    !def.hidden
        && def.kind != Kind::Computed
        && !actor.may_withhold_custom(permission, &def.name)
        && def
            .read_permission
            .as_deref()
            .is_none_or(|p| actor.can_global(p))
}

/// The custom fields a condition of a list may name, as `custom.<name>`,
/// with their types: those the reader may filter by. A link only for a
/// reader who may follow it on every record: a condition compares the
/// stored id, which they would otherwise learn while it shows null.
pub(crate) fn condition_columns(
    registry: &Registry,
    actor: &Actor,
    defs: &Defs,
    resource: &str,
    permission: &str,
) -> BTreeMap<String, ColumnType> {
    defs.shown(resource, None)
        .iter()
        .filter(|d| may_query(actor, d, permission))
        .filter(|d| d.kind != Kind::Link || follows_every_link(registry, actor, d))
        // A file may be on a record the reader cannot read.
        .filter(|d| d.kind != Kind::File || actor.is_full_admin())
        .filter_map(|d| Some((d.path(), d.column_type()?)))
        .collect()
}

/// Whether the reader may read every record a link field can name, with
/// no condition: then no value of it is ever shown to them as null.
fn follows_every_link(registry: &Registry, actor: &Actor, def: &FieldDef) -> bool {
    let target = def.settings.target.as_deref().unwrap_or_default();
    if let Ok(entity) = registry.entity(target) {
        return crate::entity::reads_all(actor, entity, "id");
    }
    let Ok(doc) = registry.doc_type(target) else {
        return false;
    };
    let columns = crate::document::rule_columns_of(&doc.meta);
    let scope = crate::authz::RowScope {
        alias: "t",
        columns: &columns,
        company_column: Some("company_id"),
    };
    matches!(
        actor.row_filter(&format!("{target}:read"), &scope, false, &mut vec![]),
        Ok(None)
    )
}

/// What a list sorts a custom field by: a choice in the order of its
/// values, anything else by its stored value. `binds` takes the choices.
pub(crate) fn sort_sql(
    def: &FieldDef,
    alias: &str,
    binds: &mut Vec<erpcraft_rules::Bind>,
    offset: usize,
) -> String {
    match def.kind {
        Kind::Choice => {
            binds.push(erpcraft_rules::Bind::Texts(
                def.settings
                    .options
                    .iter()
                    .map(|c| c.value.clone())
                    .collect(),
            ));
            format!(
                "array_position(${}::text[], {})",
                offset + binds.len(),
                def.sql(alias)
            )
        }
        _ => def.sql(alias),
    }
}

// ------------------------------------------------------------------ describe

/// A custom field as callers see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CustomField {
    pub id: Uuid,
    /// The entity or document type it belongs to.
    pub resource: String,
    /// For a field of a document's lines: the collection. Null for a field
    /// of a record or of a document's header.
    pub collection: Option<String>,
    pub name: String,
    /// How lists filter and sort by it and conditions read it:
    /// `custom.<name>` (`record.custom.<name>` in a condition).
    pub path: String,
    pub label: String,
    pub kind: Kind,
    pub settings: Settings,
    /// The field as a built-in one is described: what to show and edit.
    #[serde(rename = "type")]
    pub ty: FieldType,
    /// For a number or money: what kind of number, and its decimal places.
    pub decimal: Option<DecimalMeta>,
    /// A record entered by a person must have it.
    pub required: bool,
    /// What a new record starts with when it gives none.
    pub default: Option<Value>,
    pub help: Option<String>,
    /// A condition over `record` (and `document`, for a line) that a value
    /// must meet when it is written.
    pub validation: Option<String>,
    /// What a writer is told when the validation fails.
    pub validation_message: Option<String>,
    /// Beyond reading the record: the permission it takes to read the field.
    pub read_permission: Option<String>,
    /// Beyond changing the record: the permission it takes to change the field.
    pub write_permission: Option<String>,
    /// The kernel keeps an expression index for it.
    pub indexed: bool,
    /// Why the index could not be built, when the last build failed: a
    /// stored value that does not fit the kind, for one. Null once built.
    pub index_error: Option<String>,
    /// When the index is tried again after a failed build: later after
    /// each failure, and at once when the definition changes.
    pub index_retry_at: Option<DateTime<Utc>>,
    /// Its place among the custom fields of the record.
    pub position: i32,
    /// Removed: nobody reads or writes it, and its values stay.
    pub hidden: bool,
    /// What the caller could do with it, in `meta.describe`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<CustomFieldAccess>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// What an actor could do with a custom field, for an interface: whether
/// it is shown and whether it can be edited. The precise check happens
/// per record.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CustomFieldAccess {
    pub read: bool,
    pub write: bool,
    /// Lists can filter and sort by it.
    pub query: bool,
}

impl CustomField {
    pub(crate) fn of(def: &FieldDef, registry: &Registry) -> CustomField {
        CustomField {
            id: def.id,
            resource: def.resource.clone(),
            collection: def.collection.clone(),
            name: def.name.clone(),
            path: def.path(),
            label: def.label.clone(),
            kind: def.kind,
            settings: def.settings.clone(),
            ty: def.field_type(registry),
            decimal: def.decimal(),
            required: def.required,
            default: def.default.clone(),
            help: def.help.clone(),
            validation: def.validation.clone(),
            validation_message: def.validation_message.clone(),
            read_permission: def.read_permission.clone(),
            write_permission: def.write_permission.clone(),
            indexed: def.indexed,
            index_error: def.index_error.clone(),
            index_retry_at: def.index_retry_at,
            position: def.position,
            hidden: def.hidden,
            access: None,
            created_at: def.created_at,
            updated_at: def.updated_at,
        }
    }
}

/// The custom fields an actor could read, as `meta.describe` lists them,
/// for the resources `keep` accepts.
pub fn describe(
    registry: &Registry,
    actor: &Actor,
    defs: &Defs,
    keep: impl Fn(&str) -> bool,
) -> Vec<CustomField> {
    defs.all()
        .iter()
        .filter(|d| !d.hidden && keep(&d.resource))
        .filter_map(|def| {
            let read_permission = format!("{}:read", def.resource);
            let read = actor.can_any(&read_permission)
                && !never(actor, &read_permission, def)
                && def
                    .read_permission
                    .as_deref()
                    .is_none_or(|p| actor.can_any(p));
            if !read {
                return None;
            }
            let write = def.kind != Kind::Computed
                && ["create", "update"].iter().any(|action| {
                    let permission = format!("{}:{action}", def.resource);
                    actor.can_any(&permission) && !never(actor, &permission, def)
                })
                && def
                    .write_permission
                    .as_deref()
                    .is_none_or(|p| actor.can_any(p));
            let mut field = CustomField::of(def, registry);
            // How its index is getting on is for those who manage fields.
            if !actor.can_global(MANAGE) {
                field.index_error = None;
                field.index_retry_at = None;
            }
            field.access = Some(CustomFieldAccess {
                read,
                write,
                query: def.collection.is_none() && may_query(actor, def, &read_permission),
            });
            Some(field)
        })
        .collect()
}

/// Whether the actor's rules withhold a field on every record: no rule
/// that allows the permission names it or all custom fields, or one that
/// denies them does so everywhere.
fn never(actor: &Actor, permission: &str, def: &FieldDef) -> bool {
    use crate::authz::Reach;
    actor.may_withhold_custom(permission, &def.name)
        && actor.custom_field_reach(permission, &def.name) == Reach::Never
}

// ------------------------------------------------------------------ commands

/// The inputs a definition takes, shared by create and update.
struct Proposed<'a> {
    resource: &'a str,
    collection: Option<&'a str>,
    kind: Kind,
    settings: &'a Settings,
    required: bool,
    default: Option<&'a Value>,
    validation: Option<&'a str>,
    read_permission: Option<&'a str>,
    write_permission: Option<&'a str>,
    indexed: bool,
}

/// Check a definition before it is stored, so that a stored definition can
/// always be applied.
async fn check(ctx: &mut Ctx<'_>, p: &Proposed<'_>) -> Result<()> {
    let registry = ctx.kernel.registry();
    let resource = p.resource;
    if let Ok(entity) = registry.entity(resource) {
        if entity.read_only {
            return Err(Error::field(
                "resource",
                format_args!(
                    "'{resource}' is written by its module only and takes no custom fields"
                ),
            ));
        }
        if p.collection.is_some() {
            return Err(Error::field(
                "collection",
                "is for the lines of a document type; an entity has none",
            ));
        }
        let has_column: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_attribute
             WHERE attrelid = to_regclass($1::text) AND attname = 'custom' AND NOT attisdropped)",
        )
        .bind(&entity.table)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if !has_column {
            return Err(Error::field(
                "resource",
                format_args!("'{resource}' is not a table the kernel can add fields to"),
            ));
        }
    } else if let Ok(doc) = registry.doc_type(resource) {
        if let Some(collection) = p.collection {
            let Some(found) = doc.meta.collections.iter().find(|c| c.name == collection) else {
                return Err(Error::field(
                    "collection",
                    format_args!(
                        "'{collection}' is not a collection of {resource}; it has: {}",
                        doc.meta
                            .collections
                            .iter()
                            .map(|c| c.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                ));
            };
            if !found.fields.iter().any(|f| f.name == "id") {
                return Err(Error::field(
                    "collection",
                    format_args!("the lines of '{collection}' have no id to keep values by"),
                ));
            }
            if p.indexed {
                return Err(Error::field(
                    "indexed",
                    "is for a field of a record or a header: lists do not filter lines",
                ));
            }
        }
    } else if crate::record_type::is_type_name(resource) {
        if !crate::record_type::exists(&mut *ctx.conn, resource).await? {
            return Err(Error::field(
                "resource",
                format_args!("there is no record type '{resource}'"),
            ));
        }
        if p.collection.is_some() {
            return Err(Error::field(
                "collection",
                "is for the lines of a document type; a record type has none",
            ));
        }
    } else {
        return Err(Error::field(
            "resource",
            format_args!("'{resource}' is neither an entity nor a document type"),
        ));
    }
    check_settings(ctx, p).await?;
    if p.kind == Kind::Computed {
        if p.required {
            return Err(Error::field(
                "required",
                "a computed field is never entered",
            ));
        }
        if p.default.is_some_and(|v| !v.is_null()) {
            return Err(Error::field("default", "a computed field is never entered"));
        }
        if p.indexed {
            return Err(Error::field("indexed", "a computed field is not stored"));
        }
    }
    if let Some(default) = p.default.filter(|v| !v.is_null()) {
        let normalized = normalize_as(p.kind, p.settings, default)
            .map_err(|why| Error::field("default", why))?;
        if p.kind == Kind::Link {
            let id = normalized.as_str().and_then(|s| Uuid::parse_str(s).ok());
            let target = p.settings.target.as_deref().unwrap_or_default();
            let found = match id {
                Some(id) => readable(ctx, target, &[id]).await?.contains(&id),
                None => false,
            };
            if !found {
                return Err(Error::field(
                    "default",
                    format_args!("names no {target} you may read"),
                ));
            }
        }
    }
    if let Some(validation) = p.validation {
        Expression::parse_stored(validation, &NAMES)
            .map_err(|error| error.with_field("validation"))?;
    }
    for (field, permission) in [
        ("read_permission", p.read_permission),
        ("write_permission", p.write_permission),
    ] {
        if let Some(permission) = permission {
            let well_formed = permission.split_once(':').is_some_and(|(r, a)| {
                !r.is_empty() && !a.is_empty() && !permission.contains(char::is_whitespace)
            });
            if !well_formed {
                return Err(Error::field(field, "must look like 'resource:action'"));
            }
        }
    }
    Ok(())
}

async fn check_settings(ctx: &mut Ctx<'_>, p: &Proposed<'_>) -> Result<()> {
    let s = p.settings;
    let only = |allowed: &[&str]| -> Result<()> {
        let given = [
            ("options", !s.options.is_empty()),
            ("unit", s.unit.is_some()),
            ("scale", s.scale.is_some()),
            ("currency", s.currency.is_some()),
            ("target", s.target.is_some()),
            ("expression", s.expression.is_some()),
            ("accept", !s.accept.is_empty()),
        ];
        match given
            .iter()
            .find(|(name, set)| *set && !allowed.contains(name))
        {
            Some((name, _)) => Err(Error::field(
                "settings",
                format_args!("'{name}' is not a setting of a {} field", p.kind.as_str()),
            )),
            None => Ok(()),
        }
    };
    match p.kind {
        Kind::Text | Kind::Date | Kind::YesNo => only(&[]),
        Kind::Number => {
            only(&["unit", "scale"])?;
            if s.scale.is_some_and(|scale| scale > 10) {
                return Err(Error::field(
                    "settings",
                    "a number has at most 10 decimal places",
                ));
            }
            if s.unit
                .as_deref()
                .is_some_and(|u| u.trim().is_empty() || u.len() > 20)
            {
                return Err(Error::field(
                    "settings",
                    "a unit is a short code such as kg",
                ));
            }
            Ok(())
        }
        Kind::Money => {
            only(&["scale", "currency"])?;
            if s.scale.is_some_and(|scale| scale > 6) {
                return Err(Error::field(
                    "settings",
                    "an amount has at most 6 decimal places",
                ));
            }
            if let Some(code) = &s.currency {
                let known: bool =
                    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM currency WHERE code = $1)")
                        .bind(code)
                        .fetch_one(&mut *ctx.conn)
                        .await?;
                if !known {
                    return Err(Error::field(
                        "settings",
                        format_args!("there is no currency '{code}'"),
                    ));
                }
            }
            Ok(())
        }
        Kind::Choice => {
            only(&["options"])?;
            if s.options.is_empty() || s.options.len() > MAX_CHOICES {
                return Err(Error::field(
                    "settings",
                    format_args!("a choice needs 1 to {MAX_CHOICES} options"),
                ));
            }
            let mut seen = BTreeSet::new();
            for choice in &s.options {
                if choice.value.trim().is_empty() || choice.value.len() > 100 {
                    return Err(Error::field(
                        "settings",
                        "an option's value is 1 to 100 characters",
                    ));
                }
                if !seen.insert(&choice.value) {
                    return Err(Error::field(
                        "settings",
                        format_args!("the option '{}' is given twice", choice.value),
                    ));
                }
            }
            Ok(())
        }
        Kind::Link => {
            only(&["target"])?;
            let registry = ctx.kernel.registry();
            let record_type = match s.target.as_deref() {
                Some(target) if crate::record_type::is_type_name(target) => {
                    crate::record_type::exists(&mut *ctx.conn, target).await?
                }
                _ => false,
            };
            match s.target.as_deref() {
                Some(target)
                    if record_type
                        || registry.entity(target).is_ok()
                        || registry.doc_type(target).is_ok() =>
                {
                    Ok(())
                }
                Some(target) => Err(Error::field(
                    "settings",
                    format_args!(
                        "the target '{target}' is neither an entity, a document type nor a \
                         record type"
                    ),
                )),
                None => Err(Error::field(
                    "settings",
                    "a link names its target: an entity or a document type",
                )),
            }
        }
        Kind::File => {
            only(&["accept"])?;
            let bad = s.accept.iter().find(|m| {
                let m = m.trim();
                m.is_empty()
                    || m.len() > 100
                    || !m.contains('/')
                    || m.starts_with('/')
                    || m.chars()
                        .any(|c| c.is_whitespace() || c.is_ascii_uppercase())
            });
            match bad {
                Some(m) => Err(Error::field(
                    "settings",
                    format_args!(
                        "'{m}' is not a media type such as image/png, or a prefix such as image/"
                    ),
                )),
                None => Ok(()),
            }
        }
        Kind::Computed => {
            only(&["expression"])?;
            match s.expression.as_deref() {
                Some(source) => Expression::parse_stored(source, &NAMES)
                    .map(|_| ())
                    .map_err(|error| error.with_field("settings")),
                None => Err(Error::field(
                    "settings",
                    "a computed field needs its expression",
                )),
            }
        }
    }
}

/// A definition by id, locked, for one that may change definitions.
async fn stored(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Row> {
    sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM custom_field WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?
    .ok_or_else(|| Error::not_found("custom field"))
}

fn output(ctx: &Ctx<'_>, row: Row) -> CustomField {
    CustomField::of(&FieldDef::from_row(row), ctx.kernel.registry())
}

fn clean(text: Option<String>) -> Option<String> {
    text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    /// The entity or document type to add the field to, such as `item` or
    /// `sales_order`.
    resource: String,
    /// For a field of a document's lines: the collection, such as `lines`.
    /// Omit for a field of a record or of a document's header.
    collection: Option<String>,
    /// The name it is stored and read under, lowercase with underscores,
    /// such as `shelf_life_days`. It cannot change.
    name: String,
    /// What a person reads, such as "Shelf life (days)".
    label: String,
    /// What kind of value it holds: text, number (with a unit), money,
    /// date, choice, yes_no, link (to a record) or computed.
    kind: Kind,
    /// What the kind needs: `options` for a choice, `unit` and `scale` for
    /// a number, `currency` and `scale` for money, `target` for a link,
    /// `expression` for a computed field.
    #[serde(default)]
    settings: Settings,
    /// A record a person enters must have it.
    #[serde(default)]
    required: bool,
    /// What a new record starts with when it gives none.
    default: Option<Value>,
    /// One line that tells a person what to enter.
    help: Option<String>,
    /// A condition a value must meet when it is written, over `record`
    /// (with the custom fields under `record.custom`) and, for a line,
    /// `document`: `record.custom.shelf_life_days > 0`.
    validation: Option<String>,
    /// What a writer is told when the validation fails.
    validation_message: Option<String>,
    /// A permission it also takes to read the field, such as `item:read_cost`.
    read_permission: Option<String>,
    /// A permission it also takes to change the field.
    write_permission: Option<String>,
    /// Lists filter or sort by it often: keep an index for it. Built in
    /// the background within a minute.
    #[serde(default)]
    indexed: bool,
    /// Its place among the record's custom fields; 0 when omitted.
    position: Option<i32>,
}

struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = CustomField;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "custom_field.create",
            "Add a field to an entity, to the header of a document type, or to the lines of one \
             of its collections, without a build. Its values are read and written under \
             `custom` (`data.custom` of entity.create, `custom` of document.create and of each \
             line), lists filter and sort by `custom.<name>`, and conditions read \
             `record.custom.<name>`. Takes custom_field:manage for all companies.",
        )
        .permission(MANAGE)
        .label("New custom field")
        .resource("custom_field")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<CustomField> {
        ctx.actor.require_global(MANAGE)?;
        create(ctx, input).await
    }
}

/// Define a field from the input of `custom_field.create`, for a caller
/// whose right to was checked: a record type defines its fields so.
pub(crate) async fn create_field(ctx: &mut Ctx<'_>, input: Value) -> Result<CustomField> {
    create(ctx, crate::input::parse(input, "input")?).await
}

async fn create(ctx: &mut Ctx<'_>, input: CreateInput) -> Result<CustomField> {
    let name = input.name.trim().to_owned();
    if !is_ident(&name) || name.len() > 40 {
        return Err(Error::field(
            "name",
            "must be lowercase letters, digits and underscores, starting with a letter, at \
             most 40 characters",
        ));
    }
    let label = input.label.trim().to_owned();
    if label.is_empty() {
        return Err(Error::field("label", "is required"));
    }
    let collection = clean(input.collection);
    let validation = clean(input.validation);
    let read_permission = clean(input.read_permission);
    let write_permission = clean(input.write_permission);
    let default = input.default.filter(|v| !v.is_null());
    check(
        ctx,
        &Proposed {
            resource: &input.resource,
            collection: collection.as_deref(),
            kind: input.kind,
            settings: &input.settings,
            required: input.required,
            default: default.as_ref(),
            validation: validation.as_deref(),
            read_permission: read_permission.as_deref(),
            write_permission: write_permission.as_deref(),
            indexed: input.indexed,
        },
    )
    .await?;
    let taken: Option<bool> = sqlx::query_scalar(
        "SELECT hidden FROM custom_field
         WHERE resource = $1 AND coalesce(collection, '') = coalesce($2, '') AND name = $3",
    )
    .bind(&input.resource)
    .bind(&collection)
    .bind(&name)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    if let Some(hidden) = taken {
        return Err(Error::duplicate(if hidden {
            format!(
                "the field '{name}' was removed and its values kept; show it again with \
                 custom_field.update and hidden false"
            )
        } else {
            format!("'{}' already has a custom field '{name}'", input.resource)
        })
        .with_field("name"));
    }
    let default = default
        .map(|v| normalize_as(input.kind, &input.settings, &v))
        .transpose()
        .map_err(|why| Error::field("default", why))?;
    let row: Row = sqlx::query_as(&format!(
        "INSERT INTO custom_field (id, resource, collection, name, label, kind, settings,
             required, default_value, help, validation, validation_message, read_permission,
             write_permission, indexed, position, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)
         RETURNING {COLUMNS}"
    ))
    .bind(new_id())
    .bind(&input.resource)
    .bind(&collection)
    .bind(&name)
    .bind(&label)
    .bind(input.kind.as_str())
    .bind(serde_json::to_value(&input.settings).map_err(Error::internal)?)
    .bind(input.required)
    .bind(default)
    .bind(clean(input.help))
    .bind(&validation)
    .bind(clean(input.validation_message))
    .bind(&read_permission)
    .bind(&write_permission)
    .bind(input.indexed)
    .bind(input.position.unwrap_or(0))
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    ctx.kernel.custom_fields().invalidate();
    Ok(output(ctx, row))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    /// The custom field.
    id: Uuid,
    /// What a person reads.
    label: Option<String>,
    /// Replaces the settings as a whole: the options of a choice, a unit,
    /// a scale, a currency, an expression. The target of a link stays.
    settings: Option<Settings>,
    /// A record a person enters must have it.
    required: Option<bool>,
    /// What a new record starts with; null for nothing.
    #[serde(default, deserialize_with = "some")]
    default: Option<Option<Value>>,
    /// One line that tells a person what to enter; empty for none.
    help: Option<String>,
    /// A condition a value must meet when it is written; empty for none.
    validation: Option<String>,
    /// What a writer is told when the validation fails; empty for none.
    validation_message: Option<String>,
    /// A permission it also takes to read the field; empty for none.
    read_permission: Option<String>,
    /// A permission it also takes to change the field; empty for none.
    write_permission: Option<String>,
    /// Keep an index for it, or no longer.
    indexed: Option<bool>,
    /// Its place among the record's custom fields.
    position: Option<i32>,
    /// False shows a hidden field again, with the values it kept.
    hidden: Option<bool>,
}

/// A field that is present, even as null, is `Some`.
fn some<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Option<Value>>, D::Error> {
    Option::<Value>::deserialize(deserializer).map(Some)
}

/// An optional text that clears with an empty string.
fn replace(current: Option<String>, sent: Option<String>) -> Option<String> {
    match sent {
        Some(text) => clean(Some(text)),
        None => current,
    }
}

struct Update;

#[async_trait]
impl Command for Update {
    type Input = UpdateInput;
    type Output = CustomField;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "custom_field.update",
            "Change a custom field: its label, settings, rules, permissions, index or place, \
             or show a hidden one again. Its name, kind and resource stay. Takes \
             custom_field:manage for all companies.",
        )
        .permission(MANAGE)
        .resource("custom_field")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateInput) -> Result<CustomField> {
        ctx.actor.require_global(MANAGE)?;
        update(ctx, input).await
    }
}

/// Change a field with the input of `custom_field.update`, for a caller
/// whose right to was checked.
pub(crate) async fn update_field(ctx: &mut Ctx<'_>, input: Value) -> Result<CustomField> {
    update(ctx, crate::input::parse(input, "input")?).await
}

async fn update(ctx: &mut Ctx<'_>, input: UpdateInput) -> Result<CustomField> {
    let row = stored(ctx, input.id).await?;
    let kind = Kind::parse(&row.kind).unwrap_or(Kind::Text);
    let current: Settings = serde_json::from_value(row.settings.clone()).unwrap_or_default();
    let settings = match input.settings {
        Some(mut settings) => {
            if kind == Kind::Link && settings.target != current.target {
                return Err(Error::field(
                    "settings",
                    "the target of a link cannot change: the values name records of it",
                ));
            }
            settings.target = current.target.clone();
            settings
        }
        None => current,
    };
    let label = match input.label {
        Some(label) if label.trim().is_empty() => {
            return Err(Error::field("label", "is required"));
        }
        Some(label) => label.trim().to_owned(),
        None => row.label.clone(),
    };
    let default = match input.default {
        Some(value) => value.filter(|v| !v.is_null()),
        None => row.default_value.clone(),
    };
    let validation = replace(row.validation.clone(), input.validation);
    let read_permission = replace(row.read_permission.clone(), input.read_permission);
    let write_permission = replace(row.write_permission.clone(), input.write_permission);
    let required = input.required.unwrap_or(row.required);
    let indexed = input.indexed.unwrap_or(row.indexed);
    check(
        ctx,
        &Proposed {
            resource: &row.resource,
            collection: row.collection.as_deref(),
            kind,
            settings: &settings,
            required,
            default: default.as_ref(),
            validation: validation.as_deref(),
            read_permission: read_permission.as_deref(),
            write_permission: write_permission.as_deref(),
            indexed,
        },
    )
    .await?;
    let default = default
        .map(|v| normalize_as(kind, &settings, &v))
        .transpose()
        .map_err(|why| Error::field("default", why))?;
    let row: Row = sqlx::query_as(&format!(
        "UPDATE custom_field SET label = $2, settings = $3, required = $4,
             default_value = $5, help = $6, validation = $7, validation_message = $8,
             read_permission = $9, write_permission = $10, indexed = $11, position = $12,
             hidden = $13, updated_at = now(),
             index_error = NULL, index_failures = 0, index_retry_at = NULL
         WHERE id = $1 RETURNING {COLUMNS}"
    ))
    .bind(row.id)
    .bind(&label)
    .bind(serde_json::to_value(&settings).map_err(Error::internal)?)
    .bind(required)
    .bind(default)
    .bind(replace(row.help.clone(), input.help))
    .bind(&validation)
    .bind(replace(
        row.validation_message.clone(),
        input.validation_message,
    ))
    .bind(&read_permission)
    .bind(&write_permission)
    .bind(indexed)
    .bind(input.position.unwrap_or(row.position))
    .bind(input.hidden.unwrap_or(row.hidden))
    .fetch_one(&mut *ctx.conn)
    .await?;
    ctx.kernel.custom_fields().invalidate();
    Ok(output(ctx, row))
}

/// Change the kind (and settings) of a field whose stored values were
/// converted to it: see `record_type.update`. Its index, built over the
/// old kind, is dropped here and built again by the index job.
pub(crate) async fn change_kind(
    ctx: &mut Ctx<'_>,
    id: Uuid,
    kind: Kind,
    settings: &Settings,
) -> Result<()> {
    sqlx::query(
        "UPDATE custom_field SET kind = $2, settings = $3, updated_at = now(),
             index_error = NULL, index_failures = 0, index_retry_at = NULL
         WHERE id = $1",
    )
    .bind(id)
    .bind(kind.as_str())
    .bind(serde_json::to_value(settings).map_err(Error::internal)?)
    .execute(&mut *ctx.conn)
    .await?;
    // The name is made from the id; no text a user entered.
    sqlx::query(&format!("DROP INDEX IF EXISTS erp_cf_{}", id.simple()))
        .execute(&mut *ctx.conn)
        .await?;
    ctx.kernel.custom_fields().invalidate();
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct HideInput {
    /// The custom field.
    id: Uuid,
}

struct Hide;

#[async_trait]
impl Command for Hide {
    type Input = HideInput;
    type Output = CustomField;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "custom_field.hide",
            "Remove a custom field from every record, list, form and print: nobody reads or \
             writes it any more, but its values stay on the records, and custom_field.update \
             with hidden false shows it again. Its name stays taken. Takes custom_field:manage \
             for all companies.",
        )
        .permission(MANAGE)
        .resource("custom_field")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: HideInput) -> Result<CustomField> {
        ctx.actor.require_global(MANAGE)?;
        let row = stored(ctx, input.id).await?;
        if row.hidden {
            ctx.no_change();
            return Ok(output(ctx, row));
        }
        let row: Row = sqlx::query_as(&format!(
            "UPDATE custom_field SET hidden = true, updated_at = now() WHERE id = $1 RETURNING {COLUMNS}"
        ))
        .bind(row.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.kernel.custom_fields().invalidate();
        Ok(output(ctx, row))
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only the fields of this entity or document type.
    resource: Option<String>,
    /// Include hidden fields; takes custom_field:manage for all companies.
    #[serde(default)]
    include_hidden: bool,
}

#[derive(Serialize, JsonSchema)]
struct ListOutput {
    /// The fields, by resource, then the record's or header's before the
    /// lines', in their order.
    items: Vec<CustomField>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = ListOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "custom_field.list",
            "List the custom fields of the resources you may read, or of one, with what each \
             is and what you could do with it. `meta.describe` lists them too, under \
             `custom_fields`.",
        )
        .resource("custom_field")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<ListOutput> {
        if input.include_hidden {
            ctx.actor.require_global(MANAGE)?;
        }
        let defs = defs(ctx.kernel, &mut *ctx.conn).await?;
        let registry = ctx.kernel.registry();
        let keep = |resource: &str| input.resource.as_deref().is_none_or(|r| r == resource);
        let mut items = describe(registry, ctx.actor, &defs, keep);
        if input.include_hidden {
            items.extend(
                defs.all()
                    .iter()
                    .filter(|d| d.hidden && keep(&d.resource))
                    .map(|d| CustomField::of(d, registry)),
            );
        }
        Ok(ListOutput { items })
    }
}

/// Check a condition a saved view keeps, or a list is sent, for its
/// syntax only: what it may name is checked when the list runs.
pub(crate) fn check_condition(source: &str) -> Result<()> {
    Rule::parse(source).map(|_| ())
}
