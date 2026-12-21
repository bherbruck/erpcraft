//! Saved views: a list as someone arranged it, kept on the server so that
//! it follows them from one browser or device to another and can be
//! shared.
//!
//! A view belongs to one list (an entity or a document type) and keeps
//! its columns, filters, condition, sort and grouping, and how it is laid
//! out: a `table`, a `board` by state, or a `calendar` by a date. It is
//! private to its owner, or shared with roles: everyone holding one of
//! them sees it. Sharing takes `view:share` for all companies.
//!
//! A view only says how to ask for a list; the list is still asked for
//! with `entity.list` or `document.list` by whoever opens it, under their
//! own rights. A shared view with a column its reader may not read shows
//! them that column empty, as the list does.
//!
//! `view.set_default` says which view a list opens with: a person's own
//! choice, or one set for a role by someone who may share. A person's own
//! wins; among roles, the role first by name.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::custom_field::{self, Kind};
use crate::registry::FieldType;

/// The permission to share views with roles and to set the view a role's
/// lists open with, for all companies.
pub const SHARE: &str = "view:share";

/// The most views one person keeps for one list.
const MAX_PER_LIST: i64 = 200;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Save),
        command(List),
        command(Delete),
        command(SetDefault),
    ]
}

/// How a view lays its list out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ViewType {
    /// Rows and columns.
    Table,
    /// A column per state, a card per record: by the state field of an
    /// entity, or the status of a document.
    Board,
    /// Records on the days of a date field.
    Calendar,
    /// A card per record with its picture: the file of `image_field`.
    Gallery,
}

impl ViewType {
    fn as_str(self) -> &'static str {
        match self {
            ViewType::Table => "table",
            ViewType::Board => "board",
            ViewType::Calendar => "calendar",
            ViewType::Gallery => "gallery",
        }
    }

    fn parse(text: &str) -> ViewType {
        match text {
            "board" => ViewType::Board,
            "calendar" => ViewType::Calendar,
            "gallery" => ViewType::Gallery,
            _ => ViewType::Table,
        }
    }
}

/// What a view keeps of its list.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct Definition {
    /// The fields shown, in order. A custom field is `custom.<name>`, a
    /// summary field of a document `summary.<name>`.
    #[serde(default)]
    pub columns: Vec<String>,
    /// Field to the exact value it must have, as the list's `filters`
    /// (`summary` and `custom.<name>` of a document list) take them.
    #[serde(default)]
    pub filters: BTreeMap<String, String>,
    /// A condition over `record`, as the list's `where` takes it.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// Sort keys, as the list's `sort` takes them: `-doc_date`.
    #[serde(default)]
    pub sort: Vec<String>,
    /// The field rows are grouped by; for a board, its state field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_by: Option<String>,
    /// For a calendar: the date field records are placed by.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_field: Option<String>,
    /// For a gallery: the file field (`custom.<name>`) whose picture each
    /// card shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_field: Option<String>,
}

/// A saved view as callers see it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SavedView {
    pub id: Uuid,
    /// The entity or document type it lists.
    pub resource: String,
    pub name: String,
    pub view_type: ViewType,
    #[serde(flatten)]
    pub definition: Definition,
    /// The roles whose holders see it too; empty for a private view.
    pub shared_with_roles: Vec<Uuid>,
    pub owner_id: Uuid,
    /// The caller made it and may change it.
    pub mine: bool,
    /// The list opens with it for the caller.
    pub default: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    resource: String,
    name: String,
    owner_id: Uuid,
    view_type: String,
    definition: Value,
    shared_with: Vec<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

const COLUMNS: &str =
    "id, resource, name, owner_id, view_type, definition, shared_with, created_at, updated_at";

impl Row {
    fn view(self, caller: Uuid, default: bool) -> SavedView {
        SavedView {
            id: self.id,
            resource: self.resource,
            name: self.name,
            view_type: ViewType::parse(&self.view_type),
            definition: serde_json::from_value(self.definition).unwrap_or_default(),
            shared_with_roles: self.shared_with,
            mine: self.owner_id == caller,
            owner_id: self.owner_id,
            default,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// What a field of a list is, for checking what a view names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Date,
    State,
    /// A file field: what a gallery shows.
    File,
    Other,
}

/// The fields of a list a view may name: an entity's fields, or a
/// document's header and summary fields; and the custom fields of either.
async fn fields_of(ctx: &mut Ctx<'_>, resource: &str) -> Result<BTreeMap<String, Shape>> {
    let defs = custom_field::defs(ctx.kernel, &mut *ctx.conn).await?;
    let registry = ctx.kernel.registry();
    let shape = |ty: &FieldType| match ty {
        FieldType::Date | FieldType::Timestamp => Shape::Date,
        _ => Shape::Other,
    };
    let mut fields = BTreeMap::new();
    if let Ok(entity) = registry.entity(resource) {
        for field in &entity.fields {
            let is_state = entity.state_field.as_deref() == Some(field.name.as_str());
            fields.insert(
                field.name.clone(),
                if is_state {
                    Shape::State
                } else {
                    shape(&field.ty)
                },
            );
        }
    } else if let Ok(doc) = registry.doc_type(resource) {
        for field in crate::document::header_fields() {
            let is_state = field.name == "status";
            fields.insert(
                field.name.clone(),
                if is_state {
                    Shape::State
                } else {
                    shape(&field.ty)
                },
            );
        }
        for field in &doc.meta.summary {
            fields.insert(format!("summary.{}", field.name), shape(&field.ty));
        }
    } else if crate::record_type::is_type_name(resource)
        && let Some(ty) = crate::record_type::load(&mut *ctx.conn, resource).await?
    {
        for (name, shape) in [
            ("number", Shape::Other),
            ("created_at", Shape::Date),
            ("updated_at", Shape::Date),
        ] {
            fields.insert(name.to_owned(), shape);
        }
        if !ty.states.is_empty() {
            fields.insert("state".to_owned(), Shape::State);
        }
        if ty.scope == crate::record_type::Scope::Company {
            fields.insert("company_id".to_owned(), Shape::Other);
        }
    } else {
        return Err(Error::field(
            "resource",
            format_args!("'{resource}' is neither an entity nor a document type"),
        ));
    }
    for def in defs.shown(resource, None) {
        let shape = match def.kind {
            Kind::Date => Shape::Date,
            Kind::File => Shape::File,
            _ => Shape::Other,
        };
        fields.insert(def.path(), shape);
    }
    Ok(fields)
}

/// Check what a view names against its list, and complete it as it is
/// kept (a board's `group_by` is its state field).
pub(crate) async fn check(
    ctx: &mut Ctx<'_>,
    resource: &str,
    view_type: ViewType,
    definition: &mut Definition,
) -> Result<()> {
    let fields = fields_of(ctx, resource).await?;
    let unknown = |input: &str, name: &str| {
        Error::field(
            input,
            format_args!(
                "names '{name}', which {resource} does not have; it has: {}",
                fields.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
        )
    };
    for column in &definition.columns {
        if !fields.contains_key(column) {
            return Err(unknown("columns", column));
        }
    }
    let mut seen = BTreeSet::new();
    if let Some(repeated) = definition.columns.iter().find(|c| !seen.insert(*c)) {
        return Err(Error::field(
            "columns",
            format_args!("names '{repeated}' twice"),
        ));
    }
    for name in definition.filters.keys() {
        if !fields.contains_key(name) {
            return Err(unknown("filters", name));
        }
    }
    for key in &definition.sort {
        let field = crate::entity::sort_key(key)
            .map_err(|error| error.with_field("sort"))?
            .field;
        if !fields.contains_key(field) {
            return Err(unknown("sort", field));
        }
    }
    if let Some(condition) = definition.condition.as_deref() {
        if condition.trim().is_empty() {
            definition.condition = None;
        } else {
            custom_field::check_condition(condition).map_err(|error| error.with_field("where"))?;
        }
    }
    if let Some(group) = &definition.group_by
        && !fields.contains_key(group)
    {
        return Err(unknown("group_by", group));
    }
    match view_type {
        ViewType::Board => {
            let state = fields
                .iter()
                .find(|(_, shape)| **shape == Shape::State)
                .map(|(name, _)| name.clone());
            let Some(state) = state else {
                return Err(Error::field(
                    "view_type",
                    format_args!("{resource} has no states to lay a board out by"),
                ));
            };
            match &definition.group_by {
                Some(group) if *group != state => {
                    return Err(Error::field(
                        "group_by",
                        format_args!("a board is laid out by the state field '{state}'"),
                    ));
                }
                _ => definition.group_by = Some(state),
            }
        }
        ViewType::Calendar => match &definition.date_field {
            Some(field) if fields.get(field) == Some(&Shape::Date) => {}
            Some(field) => {
                return Err(Error::field(
                    "date_field",
                    format_args!("'{field}' is not a date field of {resource}"),
                ));
            }
            None => {
                return Err(Error::field(
                    "date_field",
                    "a calendar names the date field it places records by",
                ));
            }
        },
        ViewType::Gallery => match &definition.image_field {
            Some(field) if fields.get(field) == Some(&Shape::File) => {}
            Some(field) => {
                return Err(Error::field(
                    "image_field",
                    format_args!("'{field}' is not a file field of {resource}"),
                ));
            }
            None => {
                let files: Vec<&String> = fields
                    .iter()
                    .filter(|(_, shape)| **shape == Shape::File)
                    .map(|(name, _)| name)
                    .collect();
                return Err(Error::field(
                    "image_field",
                    if files.is_empty() {
                        format!(
                            "a gallery shows the picture of a file field, and {resource} has \
                             none; add a custom field of kind file first"
                        )
                    } else {
                        format!(
                            "a gallery names the file field whose picture it shows: one of {}",
                            files
                                .iter()
                                .map(|f| f.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    },
                ));
            }
        },
        ViewType::Table => {}
    }
    if view_type != ViewType::Calendar && definition.date_field.is_some() {
        return Err(Error::field("date_field", "is for a calendar"));
    }
    if view_type != ViewType::Gallery && definition.image_field.is_some() {
        return Err(Error::field("image_field", "is for a gallery"));
    }
    Ok(())
}

/// The roles the caller holds, for any company.
async fn my_roles(ctx: &mut Ctx<'_>) -> Result<Vec<Uuid>> {
    Ok(
        sqlx::query_scalar("SELECT DISTINCT role_id FROM role_assignment WHERE user_id = $1")
            .bind(ctx.actor.user_id)
            .fetch_all(&mut *ctx.conn)
            .await?,
    )
}

/// The caller may read the list a view is of.
fn may_list(ctx: &Ctx<'_>, resource: &str) -> bool {
    ctx.actor.can_any(&format!("{resource}:read"))
}

/// A view the caller sees, by id: their own, or one shared with a role
/// they hold. Any other is not found, in the same words as one that does
/// not exist.
async fn visible(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<Row> {
    let roles = my_roles(ctx).await?;
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM saved_view
         WHERE id = $1 AND (owner_id = $2 OR shared_with && $3::uuid[]){}",
        if lock { " FOR UPDATE" } else { "" }
    ))
    .bind(id)
    .bind(ctx.actor.user_id)
    .bind(&roles)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    match row {
        Some(row) if may_list(ctx, &row.resource) => Ok(row),
        _ => Err(Error::not_found("view")),
    }
}

/// Whether `id` is the view the caller's list of `resource` opens with.
async fn default_of(ctx: &mut Ctx<'_>, resource: &str) -> Result<Option<Uuid>> {
    let roles = my_roles(ctx).await?;
    Ok(sqlx::query_scalar(
        "SELECT d.view_id FROM saved_view_default d
         JOIN saved_view v ON v.id = d.view_id
         LEFT JOIN role r ON r.id = d.role_id
         WHERE d.resource = $1
           AND (d.user_id = $2
                OR (d.role_id = ANY($3::uuid[])
                    AND (v.owner_id = $2 OR v.shared_with && $3::uuid[])))
         ORDER BY d.user_id IS NULL, r.name
         LIMIT 1",
    )
    .bind(resource)
    .bind(ctx.actor.user_id)
    .bind(&roles)
    .fetch_optional(&mut *ctx.conn)
    .await?)
}

// --------------------------------------------------------------------- save

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveInput {
    /// The view to change, one you made. Omit to save a new view.
    id: Option<Uuid>,
    /// The entity or document type the view lists, such as `customer` or
    /// `sales_order`.
    resource: String,
    /// What the view is called, such as "Open orders this month". Unique
    /// among your views of the list.
    name: String,
    /// table (the default), board (by state), calendar (by a date) or
    /// gallery (by the picture of a file field).
    view_type: Option<ViewType>,
    /// The fields shown, in order; a custom field is `custom.<name>`, a
    /// summary field `summary.<name>`.
    #[serde(default)]
    columns: Vec<String>,
    /// Field to the exact value it must have.
    #[serde(default)]
    filters: BTreeMap<String, String>,
    /// A condition over `record`, as the list's `where` takes it.
    #[serde(rename = "where")]
    condition: Option<String>,
    /// Sort keys, as the list's `sort` takes them; `-` before a field for
    /// descending.
    #[serde(default)]
    sort: Vec<String>,
    /// The field rows are grouped by. A board is always grouped by its
    /// state field.
    group_by: Option<String>,
    /// For a calendar: the date field records are placed by.
    date_field: Option<String>,
    /// For a gallery: the file field (`custom.<name>`) whose picture each
    /// card shows.
    image_field: Option<String>,
    /// Roles whose holders see the view too. Sharing takes view:share for
    /// all companies; empty keeps the view private.
    #[serde(default)]
    shared_with_roles: Vec<Uuid>,
}

struct Save;

#[async_trait]
impl Command for Save {
    type Input = SaveInput;
    type Output = SavedView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "view.save",
            "Save a view of a list on the server: its columns, filters, condition, sort and \
             grouping, as a table, a board by state, a calendar by a date or a gallery by the \
             picture of a file field. Private to you \
             unless shared with roles (view:share). With `id`, changes a view you made. The \
             list is still read with entity.list or document.list, under the reader's rights.",
        )
        .label("Save view")
        .resource("saved_view")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SaveInput) -> Result<SavedView> {
        let resource = input.resource.trim().to_owned();
        let registry = ctx.kernel.registry();
        if registry.entity(&resource).is_err()
            && registry.doc_type(&resource).is_err()
            && !(crate::record_type::is_type_name(&resource)
                && crate::record_type::exists(&mut *ctx.conn, &resource).await?)
        {
            return Err(Error::field(
                "resource",
                format_args!("'{resource}' is neither an entity nor a document type"),
            ));
        }
        if !may_list(ctx, &resource) {
            return Err(Error::forbidden(format!(
                "you may not read {resource} records"
            )));
        }
        let name = input.name.trim().to_owned();
        if name.is_empty() || name.chars().count() > 100 {
            return Err(Error::field("name", "is 1 to 100 characters"));
        }
        let view_type = input.view_type.unwrap_or(ViewType::Table);
        let mut definition = Definition {
            columns: input.columns,
            filters: input.filters,
            condition: input.condition,
            sort: input.sort,
            group_by: input.group_by.filter(|g| !g.trim().is_empty()),
            date_field: input.date_field.filter(|d| !d.trim().is_empty()),
            image_field: input.image_field.filter(|d| !d.trim().is_empty()),
        };
        check(ctx, &resource, view_type, &mut definition).await?;
        let shared: Vec<Uuid> = input
            .shared_with_roles
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let existing = match input.id {
            Some(id) => {
                let row = visible(ctx, id, true).await?;
                if row.owner_id != ctx.actor.user_id {
                    return Err(Error::forbidden(
                        "only the person who made a view changes it; save it as your own",
                    ));
                }
                if row.resource != resource {
                    return Err(Error::field("resource", "a view stays with its list"));
                }
                Some(row)
            }
            None => None,
        };
        let sharing_changes = existing.as_ref().map_or(!shared.is_empty(), |row| {
            row.shared_with.iter().collect::<BTreeSet<_>>() != shared.iter().collect()
        });
        if sharing_changes {
            ctx.actor.require_global(SHARE)?;
        }
        if !shared.is_empty() {
            let found: i64 = sqlx::query_scalar("SELECT count(*) FROM role WHERE id = ANY($1)")
                .bind(&shared)
                .fetch_one(&mut *ctx.conn)
                .await?;
            if found != shared.len() as i64 {
                return Err(Error::field(
                    "shared_with_roles",
                    "names a role that does not exist",
                ));
            }
        }
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM saved_view
             WHERE owner_id = $1 AND resource = $2 AND name = $3 AND id IS DISTINCT FROM $4)",
        )
        .bind(ctx.actor.user_id)
        .bind(&resource)
        .bind(&name)
        .bind(input.id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if taken {
            return Err(Error::duplicate(format!(
                "you already have a view of {resource} called '{name}'"
            ))
            .with_field("name"));
        }
        let definition_json = serde_json::to_value(&definition).map_err(Error::internal)?;
        let row: Row = match existing {
            Some(row) => {
                sqlx::query_as(&format!(
                    "UPDATE saved_view SET name = $2, view_type = $3, definition = $4,
                         shared_with = $5, updated_at = now()
                     WHERE id = $1 RETURNING {COLUMNS}"
                ))
                .bind(row.id)
                .bind(&name)
                .bind(view_type.as_str())
                .bind(&definition_json)
                .bind(&shared)
                .fetch_one(&mut *ctx.conn)
                .await?
            }
            None => {
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM saved_view WHERE owner_id = $1 AND resource = $2",
                )
                .bind(ctx.actor.user_id)
                .bind(&resource)
                .fetch_one(&mut *ctx.conn)
                .await?;
                if count >= MAX_PER_LIST {
                    return Err(Error::validation(format!(
                        "you keep {MAX_PER_LIST} views of {resource} already; delete one first"
                    )));
                }
                sqlx::query_as(&format!(
                    "INSERT INTO saved_view (id, resource, name, owner_id, view_type, definition,
                         shared_with)
                     VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {COLUMNS}"
                ))
                .bind(new_id())
                .bind(&resource)
                .bind(&name)
                .bind(ctx.actor.user_id)
                .bind(view_type.as_str())
                .bind(&definition_json)
                .bind(&shared)
                .fetch_one(&mut *ctx.conn)
                .await?
            }
        };
        // Roles the view is no longer shared with no longer open with it.
        sqlx::query(
            "DELETE FROM saved_view_default
             WHERE view_id = $1 AND role_id IS NOT NULL AND NOT (role_id = ANY($2::uuid[]))",
        )
        .bind(row.id)
        .bind(&shared)
        .execute(&mut *ctx.conn)
        .await?;
        let default = default_of(ctx, &resource).await? == Some(row.id);
        Ok(row.view(ctx.actor.user_id, default))
    }
}

// --------------------------------------------------------------------- list

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only the views of this entity or document type.
    resource: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct ListOutput {
    /// Your views and those shared with a role you hold, of lists you may
    /// read: by list, then by name.
    items: Vec<SavedView>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = ListOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "view.list",
            "List your saved views and those shared with a role you hold, of one list or of \
             all you may read. `default` marks the view each list opens with for you.",
        )
        .resource("saved_view")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<ListOutput> {
        if let Some(resource) = &input.resource
            && !may_list(ctx, resource)
        {
            return Err(Error::forbidden(format!(
                "you may not read {resource} records"
            )));
        }
        let roles = my_roles(ctx).await?;
        let rows: Vec<Row> = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM saved_view
             WHERE (owner_id = $1 OR shared_with && $2::uuid[])
               AND ($3::text IS NULL OR resource = $3)
             ORDER BY resource, name, id"
        ))
        .bind(ctx.actor.user_id)
        .bind(&roles)
        .bind(&input.resource)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut defaults: BTreeMap<String, Option<Uuid>> = BTreeMap::new();
        let mut items = vec![];
        for row in rows {
            if !may_list(ctx, &row.resource) {
                continue;
            }
            if !defaults.contains_key(&row.resource) {
                let found = default_of(ctx, &row.resource).await?;
                defaults.insert(row.resource.clone(), found);
            }
            let default = defaults[&row.resource] == Some(row.id);
            items.push(row.view(ctx.actor.user_id, default));
        }
        Ok(ListOutput { items })
    }
}

// ------------------------------------------------------------------- delete

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DeleteInput {
    /// The view: one you made, or with view:share one shared with a role
    /// you hold.
    id: Uuid,
}

struct Delete;

#[async_trait]
impl Command for Delete {
    type Input = DeleteInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "view.delete",
            "Delete a saved view: one you made, or with view:share one shared with you. Lists \
             that opened with it open as they did before.",
        )
        .resource("saved_view")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DeleteInput) -> Result<Value> {
        let row = visible(ctx, input.id, true).await?;
        if row.owner_id != ctx.actor.user_id {
            ctx.actor.require_global(SHARE)?;
        }
        sqlx::query("DELETE FROM saved_view WHERE id = $1")
            .bind(row.id)
            .execute(&mut *ctx.conn)
            .await?;
        Ok(json!({ "deleted": row.id }))
    }
}

// -------------------------------------------------------------- set_default

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetDefaultInput {
    /// The entity or document type whose list it is.
    resource: String,
    /// The view the list opens with; null for none, as the list was.
    view_id: Option<Uuid>,
    /// For everyone holding this role instead of for you; takes view:share
    /// for all companies, and the view must be shared with the role. Your
    /// own choice still wins over a role's.
    role_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct SetDefaultOutput {
    resource: String,
    /// The view the list now opens with for you.
    view_id: Option<Uuid>,
}

struct SetDefault;

#[async_trait]
impl Command for SetDefault {
    type Input = SetDefaultInput;
    type Output = SetDefaultOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "view.set_default",
            "Say which saved view a list opens with: for you, or with view:share for everyone \
             holding a role. A person's own choice wins over a role's. A null view clears it.",
        )
        .label("Set default view")
        .resource("saved_view")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetDefaultInput) -> Result<SetDefaultOutput> {
        let resource = input.resource.trim().to_owned();
        if !may_list(ctx, &resource) {
            return Err(Error::forbidden(format!(
                "you may not read {resource} records"
            )));
        }
        if input.role_id.is_some() {
            ctx.actor.require_global(SHARE)?;
        }
        if let Some(view_id) = input.view_id {
            let row = visible(ctx, view_id, false).await?;
            if row.resource != resource {
                return Err(Error::field(
                    "view_id",
                    format_args!("is a view of {}, not of {resource}", row.resource),
                ));
            }
            if let Some(role) = input.role_id
                && !row.shared_with.contains(&role)
            {
                return Err(Error::field(
                    "role_id",
                    "the view is not shared with this role; share it first",
                ));
            }
            sqlx::query(
                "INSERT INTO saved_view_default (id, resource, user_id, role_id, view_id)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (resource, user_id, role_id) DO UPDATE SET view_id = EXCLUDED.view_id",
            )
            .bind(new_id())
            .bind(&resource)
            .bind(input.role_id.is_none().then_some(ctx.actor.user_id))
            .bind(input.role_id)
            .bind(view_id)
            .execute(&mut *ctx.conn)
            .await?;
        } else {
            sqlx::query(
                "DELETE FROM saved_view_default
                 WHERE resource = $1 AND user_id IS NOT DISTINCT FROM $2
                   AND role_id IS NOT DISTINCT FROM $3",
            )
            .bind(&resource)
            .bind(input.role_id.is_none().then_some(ctx.actor.user_id))
            .bind(input.role_id)
            .execute(&mut *ctx.conn)
            .await?;
        }
        let view_id = default_of(ctx, &resource).await?;
        Ok(SetDefaultOutput { resource, view_id })
    }
}
