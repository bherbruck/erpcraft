//! Queues: what a person must look at, such as a row that could not be
//! imported or a message nobody could route.
//!
//! A module declares its queues ([`crate::Module::queues`]) with the
//! permission that reads one and the permission that closes one. The
//! module opens items with [`open`] under its own key (a payload and a row
//! in it, a message's id): opening the same key again reopens the item
//! with fresh findings, so a file sent again does not pile up items. It
//! closes them with [`close`] when the matter is settled. People see the
//! items of the queues they may read (`queue.list`), take one
//! (`queue.assign`), and dismiss one that needs nothing (`queue.dismiss`).
//! An item's `resolve` lists commands that may settle it: suggestions,
//! run as whoever picks one, with that person's rights.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::Actor;
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::entity::Page;
use crate::payload::{owned_name, well_formed_permission};

const MAX_LIMIT: i64 = 500;

pub(crate) fn commands() -> Vec<std::sync::Arc<dyn DynCommand>> {
    vec![
        command(List),
        command(Get),
        command(Assign),
        command(Dismiss),
    ]
}

/// A queue, for [`crate::Module::queues`].
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct QueueMeta {
    /// The module's name, a dot, then lowercase and dotted:
    /// `banking.unmatched`.
    pub name: String,
    pub label: String,
    pub description: String,
    /// What seeing the queue's items takes, for their company (for all
    /// companies for an item of none).
    pub read_permission: String,
    /// What assigning and dismissing its items takes, likewise.
    pub close_permission: String,
    /// The module that declares it; set by the registry.
    pub module: String,
}

impl QueueMeta {
    pub fn new(
        name: &str,
        label: &str,
        description: &str,
        read_permission: &str,
        close_permission: &str,
    ) -> Self {
        QueueMeta {
            name: name.into(),
            label: label.into(),
            description: description.into(),
            read_permission: read_permission.into(),
            close_permission: close_permission.into(),
            module: String::new(),
        }
    }
}

/// Check a queue a module declares.
pub(crate) fn check_queue(module: &str, queue: &QueueMeta) -> std::result::Result<(), String> {
    let name = &queue.name;
    if !owned_name(module, name) {
        return Err(format!(
            "queue '{name}' must be named '{module}.' and lowercase words joined by dots"
        ));
    }
    if queue.label.trim().is_empty() {
        return Err(format!("queue '{name}' has no label"));
    }
    for permission in [&queue.read_permission, &queue.close_permission] {
        if !well_formed_permission(permission) {
            return Err(format!(
                "queue '{name}': '{permission}' is not a permission such as resource:action"
            ));
        }
    }
    Ok(())
}

/// How bad what an item reports is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    fn as_str(self) -> &'static str {
        match self {
            Severity::Info => "info",
            Severity::Warning => "warning",
            Severity::Error => "error",
        }
    }
}

/// One thing found wrong.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Finding {
    pub severity: Severity,
    /// A stable code for the kind of finding, such as `unknown_item`.
    pub code: String,
    /// The line of the file it is about, counted from 1.
    pub line: Option<u32>,
    pub message: String,
}

/// A command that may settle an item, as a suggestion.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Suggestion {
    pub command: String,
    /// Why it would help.
    pub why: String,
    /// Its input, as far as it is known.
    pub input: Option<Value>,
}

/// An item to open, or to reopen under the same key.
#[derive(Debug, Clone)]
pub struct NewItem {
    pub queue: String,
    /// The module's key for what the item is about.
    pub key: String,
    pub company_id: Option<Uuid>,
    pub severity: Severity,
    pub title: String,
    pub findings: Vec<Finding>,
    pub resolve: Vec<Suggestion>,
    /// What the item is about: an entity or document type, and its id.
    pub subject: Option<(String, Uuid)>,
    pub payload_id: Option<Uuid>,
}

/// Open an item as the caller, or reopen the one with the same queue and
/// key with fresh findings (it keeps whom it is assigned to). Returns its
/// id. For the module that declares the queue; it checks no permission.
pub async fn open(ctx: &mut Ctx<'_>, item: NewItem) -> Result<Uuid> {
    if ctx.kernel.registry().queue(&item.queue).is_none() {
        return Err(Error::internal(format!(
            "queue '{}' is not declared by any module",
            item.queue
        )));
    }
    let key = item.key.trim();
    if key.is_empty() || key.chars().count() > 500 {
        return Err(Error::internal(
            "a queue item's key has 1 to 500 characters",
        ));
    }
    let title: String = item.title.chars().filter(|c| !c.is_control()).collect();
    if title.trim().is_empty() {
        return Err(Error::internal("a queue item has a title"));
    }
    let (subject_resource, subject_id) = item.subject.unzip();
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO queue_item (id, queue, key, company_id, severity, title, findings, resolve,
                                 subject_resource, subject_id, payload_id, opened_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         ON CONFLICT (queue, key) DO UPDATE SET
             company_id = EXCLUDED.company_id, state = 'open', severity = EXCLUDED.severity,
             title = EXCLUDED.title, findings = EXCLUDED.findings, resolve = EXCLUDED.resolve,
             subject_resource = EXCLUDED.subject_resource, subject_id = EXCLUDED.subject_id,
             payload_id = EXCLUDED.payload_id, opened_by = EXCLUDED.opened_by,
             opened_at = now(), closed_by = NULL, closed_at = NULL, reason = NULL
         RETURNING id",
    )
    .bind(new_id())
    .bind(&item.queue)
    .bind(key)
    .bind(item.company_id)
    .bind(item.severity.as_str())
    .bind(title.trim())
    .bind(json!(item.findings))
    .bind(json!(item.resolve))
    .bind(subject_resource)
    .bind(subject_id)
    .bind(item.payload_id)
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    ctx.touch("queue_item", id);
    Ok(id)
}

/// How an item was closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closed {
    /// What it reported was put right.
    Resolved,
    /// It needed nothing.
    Dismissed,
}

/// Close the open item with this queue and key, as the caller. Returns
/// whether there was one. For the module that declares the queue; it
/// checks no permission.
pub async fn close(
    ctx: &mut Ctx<'_>,
    queue: &str,
    key: &str,
    how: Closed,
    reason: Option<&str>,
) -> Result<bool> {
    let state = match how {
        Closed::Resolved => "resolved",
        Closed::Dismissed => "dismissed",
    };
    let id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE queue_item SET state = $3, closed_by = $4, closed_at = now(), reason = $5
         WHERE queue = $1 AND key = $2 AND state = 'open'
         RETURNING id",
    )
    .bind(queue)
    .bind(key)
    .bind(state)
    .bind(ctx.actor.user_id)
    .bind(reason)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    if let Some(id) = id {
        ctx.touch("queue_item", id);
    }
    Ok(id.is_some())
}

// --------------------------------------------------------------- commands

/// A queue item as people see it.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct QueueItem {
    pub id: Uuid,
    pub queue: String,
    pub key: String,
    pub company_id: Option<Uuid>,
    /// open, resolved or dismissed.
    pub state: String,
    /// info, warning or error.
    pub severity: String,
    pub title: String,
    /// What was found: [{severity, code, line, message}].
    pub findings: Value,
    /// Commands that may settle it: [{command, why, input}]. They run as
    /// whoever picks one.
    pub resolve: Value,
    pub subject_resource: Option<String>,
    pub subject_id: Option<Uuid>,
    /// The file it is about.
    pub payload_id: Option<Uuid>,
    pub assigned_to: Option<Uuid>,
    pub opened_by: Uuid,
    pub opened_at: DateTime<Utc>,
    pub closed_by: Option<Uuid>,
    pub closed_at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
}

const VIEW: &str = "SELECT id, queue, key, company_id, state, severity, title, findings, resolve,
        subject_resource, subject_id, payload_id, assigned_to, opened_by, opened_at,
        closed_by, closed_at, reason FROM queue_item";

/// Whether the actor may read some declared queue, for some company: the
/// queue commands are of no use otherwise.
fn any_queue(registry: &crate::Registry, actor: &Actor) -> bool {
    registry
        .queues()
        .any(|queue| actor.can_any(&queue.read_permission))
}

/// Whether the actor holds `permission` for an item of `company`: for it,
/// or for all companies for an item of none.
fn holds(actor: &Actor, permission: &str, company: Option<Uuid>) -> bool {
    match company {
        Some(company) => actor.can(permission, company),
        None => actor.can_global(permission),
    }
}

/// The item, if the caller may read its queue; else not found.
async fn readable(ctx: &mut Ctx<'_>, id: Uuid) -> Result<QueueItem> {
    let item: QueueItem = sqlx::query_as(&format!("{VIEW} WHERE id = $1"))
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("queue item"))?;
    let allowed = ctx
        .kernel
        .registry()
        .queue(&item.queue)
        .is_some_and(|q| holds(ctx.actor, &q.read_permission, item.company_id));
    if !allowed {
        return Err(Error::not_found("queue item"));
    }
    ctx.touch("queue_item", id);
    Ok(item)
}

/// The item for a change, if the caller may close items of its queue.
async fn closable(ctx: &mut Ctx<'_>, id: Uuid) -> Result<QueueItem> {
    let item = readable(ctx, id).await?;
    let queue = ctx
        .kernel
        .registry()
        .queue(&item.queue)
        .ok_or_else(|| Error::not_found("queue item"))?;
    if !holds(ctx.actor, &queue.close_permission, item.company_id) {
        return Err(Error::forbidden(format!(
            "missing permission '{}'",
            queue.close_permission
        )));
    }
    Ok(item)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only this queue's items.
    queue: Option<String>,
    /// Only the items for this company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// Only items in this state: open (when omitted), resolved or dismissed.
    state: Option<String>,
    /// Only the items assigned to this user.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    assigned_to: Option<Uuid>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Items to skip, for paging.
    offset: Option<i64>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Page<QueueItem>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "queue.list",
            "The items of the queues the modules declare (meta.describe, queues), oldest \
             first: what a person must look at, with what was found and the commands that may \
             settle it. Only the items of the queues whose read permission you hold for their \
             company (for all companies, for an item of none). Open items unless a state is \
             asked for.",
        )
        .listed_when(any_queue)
        .label("Queue")
        .resource("queue_item")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<QueueItem>> {
        let state = input.state.unwrap_or_else(|| "open".into());
        if !["open", "resolved", "dismissed"].contains(&state.as_str()) {
            return Err(Error::field("state", "must be open, resolved or dismissed"));
        }
        let actor = ctx.actor;
        let registry = ctx.kernel.registry();
        if let Some(queue) = &input.queue
            && registry.queue(queue).is_none()
        {
            return Err(Error::field("queue", "must be a queue a module declares"));
        }
        // Per queue: every item, or the items of some companies.
        let mut whole: Vec<String> = vec![];
        let (mut pair_queues, mut pair_companies): (Vec<String>, Vec<Uuid>) = (vec![], vec![]);
        let companies: Vec<Uuid> = actor.grants.iter().filter_map(|g| g.company_id).collect();
        for queue in registry.queues() {
            if input.queue.as_ref().is_some_and(|q| q != &queue.name) {
                continue;
            }
            if actor.can_global(&queue.read_permission) {
                whole.push(queue.name.clone());
                continue;
            }
            for company in &companies {
                if actor.can(&queue.read_permission, *company) {
                    pair_queues.push(queue.name.clone());
                    pair_companies.push(*company);
                }
            }
        }
        const WHERE: &str = "state = $1
             AND ($2::uuid IS NULL OR company_id = $2)
             AND ($3::uuid IS NULL OR assigned_to = $3)
             AND (queue = ANY($4)
                  OR (queue, company_id) IN (SELECT * FROM unnest($5::text[], $6::uuid[])))";
        let total: i64 =
            sqlx::query_scalar(&format!("SELECT count(*) FROM queue_item WHERE {WHERE}"))
                .bind(&state)
                .bind(input.company_id)
                .bind(input.assigned_to)
                .bind(&whole)
                .bind(&pair_queues)
                .bind(&pair_companies)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let items = sqlx::query_as(&format!(
            "{VIEW} WHERE {WHERE} ORDER BY opened_at, id LIMIT $7 OFFSET $8"
        ))
        .bind(&state)
        .bind(input.company_id)
        .bind(input.assigned_to)
        .bind(&whole)
        .bind(&pair_queues)
        .bind(&pair_companies)
        .bind(actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Page { items, total })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdInput {
    /// The queue item.
    id: Uuid,
}

struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = QueueItem;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "queue.get",
            "One queue item, with what was found and the commands that may settle it. Takes \
             its queue's read permission for its company.",
        )
        .listed_when(any_queue)
        .label("Queue item")
        .resource("queue_item")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<QueueItem> {
        readable(ctx, input.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AssignInput {
    /// The queue item.
    id: Uuid,
    /// Who looks at it; nobody when omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    assigned_to: Option<Uuid>,
}

struct Assign;

#[async_trait]
impl Command for Assign {
    type Input = AssignInput;
    type Output = QueueItem;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "queue.assign",
            "Say who looks at a queue item, or nobody. Takes its queue's close permission for \
             its company.",
        )
        .listed_when(any_queue)
        .label("Assign")
        .resource("queue_item")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AssignInput) -> Result<QueueItem> {
        closable(ctx, input.id).await?;
        if let Some(user) = input.assigned_to {
            let active: Option<bool> =
                sqlx::query_scalar("SELECT active FROM app_user WHERE id = $1")
                    .bind(user)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            if active != Some(true) {
                return Err(Error::field("assigned_to", "must be an active user"));
            }
        }
        sqlx::query("UPDATE queue_item SET assigned_to = $2 WHERE id = $1")
            .bind(input.id)
            .bind(input.assigned_to)
            .execute(&mut *ctx.conn)
            .await?;
        readable(ctx, input.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DismissInput {
    /// The queue item.
    id: Uuid,
    /// Why it needs nothing.
    reason: String,
}

struct Dismiss;

#[async_trait]
impl Command for Dismiss {
    type Input = DismissInput;
    type Output = QueueItem;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "queue.dismiss",
            "Close an open queue item that needs nothing, saying why. Opened again by its \
             module if the matter comes back. Takes its queue's close permission for its \
             company.",
        )
        .listed_when(any_queue)
        .label("Dismiss")
        .resource("queue_item")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DismissInput) -> Result<QueueItem> {
        let item = closable(ctx, input.id).await?;
        let reason = input.reason.trim();
        if reason.is_empty() {
            return Err(Error::field("reason", "must say why"));
        }
        if item.state != "open" {
            return Err(Error::state(format!(
                "the item is {}, not open",
                item.state
            )));
        }
        close(ctx, &item.queue, &item.key, Closed::Dismissed, Some(reason)).await?;
        readable(ctx, input.id).await
    }
}
