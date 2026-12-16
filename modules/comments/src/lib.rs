//! Comments: one conversation on any record, an entity's or a document's,
//! with no work needed from the module that owns the record (#13). See
//! "Tasks and comments" in ARCHITECTURE.md.
//!
//! **Rights follow the record.** Whoever may read the record reads its
//! comments; posting takes that and `comment:post` for the record's
//! company. A record the caller may not read answers as one that does not
//! exist, and so do its comments.
//!
//! Mentions (`@<user id>` in the text, or listed) publish
//! `comments.mentioned`, and followers of the record hear of each new
//! comment through `comments.replied`: events for a notifications module,
//! a wire or a webhook, each for a person who may read the record, and
//! carrying no text. A question waits until it is marked resolved. A
//! comment becomes a task through the `task.create` command, by name, when
//! a module offers it. Removing a comment hides it; the row stays.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables.

use std::collections::BTreeSet;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::events::EventSpec;
use erpcraft_kernel::{
    Actor, Command, CommandSpec, Ctx, DynCommand, Error, JsonSchema, Kernel, Migration, Module,
    Registry, Result, async_trait, command, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// Post comments on the records of a company one may read.
pub const POST: &str = "comment:post";
/// Remove anyone's comments, and resolve anyone's questions.
pub const MANAGE: &str = "comment:manage";

/// The longest comment.
const MAX_BODY: usize = 10_000;
/// The most people one comment mentions.
const MAX_MENTIONS: usize = 50;
/// The most followers one comment tells.
const MAX_FOLLOWERS: i64 = 500;

pub struct CommentsModule;

impl Module for CommentsModule {
    fn name(&self) -> &'static str {
        "comments"
    }

    fn label(&self) -> String {
        "Comments".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    /// So a command on one comment is known to act in its record's company,
    /// and the module off for one company refuses it there only.
    fn owned_resources(&self) -> Vec<erpcraft_kernel::OwnedResource> {
        vec![erpcraft_kernel::OwnedResource::new(
            "comment",
            "comment",
            "company_id",
        )]
    }

    /// A comment becomes a task when a tasks module is installed.
    fn optional_dependencies(&self) -> Vec<&'static str> {
        vec!["tasks"]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "comments",
                sql: include_str!("../migrations/0001_comments.sql"),
            },
            Migration {
                version: 2,
                name: "comment_parent",
                sql: include_str!("../migrations/0002_comment_parent.sql"),
            },
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(Post),
            command(List),
            command(Get),
            command(Remove),
            command(Resolve),
            command(Reopen),
            command(Follow),
            command(Unfollow),
            command(ToTask),
        ]
    }

    fn events(&self) -> Vec<EventSpec> {
        vec![
            EventSpec::new(
                "comments.mentioned",
                "A comment mentions a person, who may read its record. One event per person \
                 mentioned; the text is read with comment.get, as the reader.",
            )
            .payload::<Told>()
            .emitted_by(&["comment.post"]),
            EventSpec::new(
                "comments.replied",
                "A new comment on a record someone follows. One event per follower who may \
                 still read the record, the author and the people it mentions left out; the \
                 text is read with comment.get, as the reader.",
            )
            .payload::<Told>()
            .emitted_by(&["comment.post"]),
        ]
    }
}

/// The payload of `comments.mentioned` and `comments.replied`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Told {
    pub comment_id: Uuid,
    /// The record's company, when it has one.
    pub company_id: Option<Uuid>,
    pub resource: String,
    pub record_id: Uuid,
    /// The person to tell.
    pub user_id: Uuid,
}

// ------------------------------------------------------------------ model

/// A comment as the commands return it.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct CommentView {
    pub id: Uuid,
    /// The entity or document type of the record.
    pub resource: String,
    pub record_id: Uuid,
    pub company_id: Option<Uuid>,
    /// The comment it answers.
    pub parent_id: Option<Uuid>,
    /// The person who wrote it.
    pub author_id: Uuid,
    /// The device they wrote it at, if any.
    pub device_id: Option<Uuid>,
    /// The text; null once removed.
    pub body: Option<String>,
    /// The users it mentions.
    pub mentions: Vec<Uuid>,
    /// A question, waiting for an answer until resolved.
    pub question: bool,
    pub resolved_by: Option<Uuid>,
    pub resolved_at: Option<DateTime<Utc>>,
    /// The task made from it.
    pub task_id: Option<Uuid>,
    pub removed_by: Option<Uuid>,
    pub removed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

impl CommentView {
    /// As a reader sees it: a removed comment keeps its place, not its text.
    fn shown(mut self) -> Self {
        if self.removed_at.is_some() {
            self.body = None;
            self.mentions.clear();
        }
        self
    }
}

const VIEW: &str = "SELECT id, resource, record_id, company_id, parent_id, author_id, device_id,
        body, mentions, question, resolved_by, resolved_at, task_id, removed_by, removed_at,
        created_at FROM comment";

/// The person behind the actor: the person at a device, else the actor.
fn person(actor: &Actor) -> Uuid {
    actor.acting_user_id().unwrap_or(actor.user_id)
}

/// Of these records, `(resource, id)`, those `actor` may read, by the
/// same rules as reading them.
async fn readable(
    kernel: &Kernel,
    actor: &Actor,
    records: &[(String, Uuid)],
) -> Result<BTreeSet<(String, Uuid)>> {
    use erpcraft_kernel::live;
    if records.is_empty() {
        return Ok(BTreeSet::new());
    }
    let now = Utc::now();
    let raws = records
        .iter()
        .map(|(resource, id)| live::Raw {
            id: Uuid::new_v4(),
            created_at: now,
            topic: String::new(),
            subjects: vec![(resource.clone(), *id)],
        })
        .collect();
    let shown = live::visible(kernel, actor, &live::Filter::default(), raws).await?;
    Ok(shown
        .into_iter()
        .flat_map(|event| event.subjects)
        .map(|subject| (subject.resource, subject.record_id))
        .collect())
}

/// Whether `user`, as they would sign in, may read the record.
async fn user_reads(kernel: &Kernel, user: Uuid, resource: &str, record: Uuid) -> Result<bool> {
    let Ok(actor) = load_actor(kernel.pool(), user, None).await else {
        return Ok(false);
    };
    Ok(!readable(kernel, &actor, &[(resource.to_owned(), record)])
        .await?
        .is_empty())
}

/// The record as the caller reads it: its company. One the caller may not
/// read is not found, as one that does not exist.
async fn record(ctx: &mut Ctx<'_>, resource: &str, id: Uuid) -> Result<Option<Uuid>> {
    let registry: &Registry = ctx.kernel.registry();
    let hidden = |error: Error| match error {
        Error::Forbidden(_) | Error::NotFound(_) => Error::not_found(resource),
        other => other,
    };
    if let Ok(meta) = registry.entity(resource) {
        let field = meta.company_field.clone();
        let row = erpcraft_kernel::entity::get(ctx, resource, id)
            .await
            .map_err(hidden)?;
        return Ok(field.and_then(|f| row[f.as_str()].as_str().and_then(|c| c.parse().ok())));
    }
    if registry.doc_type(resource).is_ok() {
        let header = erpcraft_kernel::document::header(ctx, resource, id)
            .await
            .map_err(hidden)?;
        return Ok(Some(header.company_id));
    }
    if erpcraft_kernel::record_type::is_type_name(resource) {
        return erpcraft_kernel::record_type::read_company(ctx, resource, id)
            .await
            .map_err(hidden);
    }
    Err(Error::field(
        "resource",
        "must be an entity, a document type or a record type (meta.describe)",
    ))
}

/// Whether the actor holds `permission` for the record's company (for a
/// record of no company, for any company).
fn holds(actor: &Actor, permission: &str, company: Option<Uuid>) -> bool {
    match company {
        Some(company) => actor.can(permission, company),
        None => actor.can_any(permission),
    }
}

/// The comment, if the caller may read its record; else not found.
async fn visible(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<CommentView> {
    let sql = if lock {
        format!("{VIEW} WHERE id = $1 FOR UPDATE")
    } else {
        format!("{VIEW} WHERE id = $1")
    };
    let comment: CommentView = sqlx::query_as(&sql)
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("comment"))?;
    let pair = [(comment.resource.clone(), comment.record_id)];
    if readable(ctx.kernel, ctx.actor, &pair).await?.is_empty() {
        return Err(Error::not_found("comment"));
    }
    Ok(comment)
}

/// The ids written as `@<uuid>` in a text.
fn mentioned_in(body: &str) -> Vec<Uuid> {
    body.match_indices('@')
        .filter_map(|(at, _)| body.get(at + 1..at + 37))
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect()
}

// ------------------------------------------------------------------- post

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PostInput {
    /// The entity or document type of the record, such as `item` or
    /// `sales_order`.
    resource: String,
    /// The record.
    record_id: Uuid,
    /// The text. A user is mentioned by writing `@` and their id.
    body: String,
    /// The comment this one answers, on the same record.
    parent_id: Option<Uuid>,
    /// More users to mention, by id, besides those written in the text.
    #[serde(default)]
    mentions: Vec<Uuid>,
    /// A question: it waits for an answer until marked resolved.
    #[serde(default)]
    question: bool,
}

pub struct Post;

#[async_trait]
impl Command for Post {
    type Input = PostInput;
    type Output = CommentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "comment.post",
            "Write a comment on any record of an entity or a document, or answer one. Takes \
             the right to read the record and comment:post for its company. Mentioned users \
             (`@<user id>` in the text, or listed) must be able to read the record; each is \
             told through the event comments.mentioned, and the record's followers through \
             comments.replied. The author follows the record from then on.",
        )
        .permission(POST)
        .resource("comment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: PostInput) -> Result<CommentView> {
        let company = record(ctx, &input.resource, input.record_id).await?;
        if !holds(ctx.actor, POST, company) {
            return Err(Error::forbidden(format!("permission '{POST}' is required")));
        }
        let body: String = input
            .body
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .collect::<String>()
            .trim()
            .to_owned();
        if body.is_empty() || body.chars().count() > MAX_BODY {
            return Err(Error::field(
                "body",
                format!("must have between 1 and {MAX_BODY} characters"),
            ));
        }
        if let Some(parent) = input.parent_id {
            let on: Option<(String, Uuid, Option<DateTime<Utc>>)> =
                sqlx::query_as("SELECT resource, record_id, removed_at FROM comment WHERE id = $1")
                    .bind(parent)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            let same = on.is_some_and(|(r, id, removed)| {
                r == input.resource && id == input.record_id && removed.is_none()
            });
            if !same {
                return Err(Error::field(
                    "parent_id",
                    "must be a comment on the same record",
                ));
            }
        }
        let author = person(ctx.actor);
        let mut mentions: Vec<Uuid> = input.mentions;
        mentions.extend(mentioned_in(&body));
        mentions.sort();
        mentions.dedup();
        mentions.retain(|m| *m != author);
        if mentions.len() > MAX_MENTIONS {
            return Err(Error::field(
                "mentions",
                format!("at most {MAX_MENTIONS} people"),
            ));
        }
        for user in &mentions {
            if !user_reads(ctx.kernel, *user, &input.resource, input.record_id).await? {
                return Err(Error::field(
                    "mentions",
                    "must be active users who may read the record",
                ));
            }
        }
        let id = new_id();
        let comment: CommentView = sqlx::query_as(
            "INSERT INTO comment (id, resource, record_id, company_id, parent_id, author_id,
                device_id, body, mentions, question)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             RETURNING id, resource, record_id, company_id, parent_id, author_id, device_id,
                body, mentions, question, resolved_by, resolved_at, task_id, removed_by,
                removed_at, created_at",
        )
        .bind(id)
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(company)
        .bind(input.parent_id)
        .bind(author)
        .bind(ctx.actor.acting.as_ref().map(|_| ctx.actor.user_id))
        .bind(&body)
        .bind(&mentions)
        .bind(input.question && input.parent_id.is_none())
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.touch("comment", id);

        let told = |user_id: Uuid| Told {
            comment_id: id,
            company_id: company,
            resource: input.resource.clone(),
            record_id: input.record_id,
            user_id,
        };
        for user in &mentions {
            let payload = serde_json::to_value(told(*user)).map_err(Error::internal)?;
            ctx.publish("comments.mentioned", payload).await?;
        }
        let followers: Vec<Uuid> = sqlx::query_scalar(
            "SELECT user_id FROM comment_follower
             WHERE resource = $1 AND record_id = $2 AND user_id <> $3 AND user_id <> ALL($4)
             ORDER BY created_at LIMIT $5",
        )
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(author)
        .bind(&mentions)
        .bind(MAX_FOLLOWERS)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for user in followers {
            if !user_reads(ctx.kernel, user, &input.resource, input.record_id).await? {
                continue;
            }
            let payload = serde_json::to_value(told(user)).map_err(Error::internal)?;
            ctx.publish("comments.replied", payload).await?;
        }
        follow(ctx, &input.resource, input.record_id, author).await?;
        Ok(comment)
    }
}

async fn follow(ctx: &mut Ctx<'_>, resource: &str, record: Uuid, user: Uuid) -> Result<()> {
    sqlx::query(
        "INSERT INTO comment_follower (resource, record_id, user_id) VALUES ($1, $2, $3)
         ON CONFLICT DO NOTHING",
    )
    .bind(resource)
    .bind(record)
    .bind(user)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

// ------------------------------------------------------------------- read

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordInput {
    /// The entity or document type of the record.
    resource: String,
    /// The record.
    record_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub struct Thread {
    /// Oldest first; an answer names the comment it answers. A removed
    /// comment keeps its place without its text.
    items: Vec<CommentView>,
    /// Whether the caller follows the record.
    following: bool,
    /// Questions not yet resolved.
    open_questions: usize,
}

pub struct List;

#[async_trait]
impl Command for List {
    type Input = RecordInput;
    type Output = Thread;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "comment.list",
            "The conversation on a record, oldest first. Takes the right to read the record; \
             a record the caller may not read is not found.",
        )
        .label("Comments")
        .resource("comment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<Thread> {
        record(ctx, &input.resource, input.record_id).await?;
        let items: Vec<CommentView> = sqlx::query_as(&format!(
            "{VIEW} WHERE resource = $1 AND record_id = $2 ORDER BY created_at, id LIMIT 2000"
        ))
        .bind(&input.resource)
        .bind(input.record_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let items: Vec<CommentView> = items.into_iter().map(CommentView::shown).collect();
        let following: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM comment_follower
                            WHERE resource = $1 AND record_id = $2 AND user_id = $3)",
        )
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(person(ctx.actor))
        .fetch_one(&mut *ctx.conn)
        .await?;
        let open_questions = items
            .iter()
            .filter(|c| c.question && c.resolved_at.is_none() && c.removed_at.is_none())
            .count();
        Ok(Thread {
            items,
            following,
            open_questions,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdInput {
    /// The comment.
    id: Uuid,
}

pub struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = CommentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "comment.get",
            "One comment, for whoever may read its record; for anyone else it is not found.",
        )
        .resource("comment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<CommentView> {
        Ok(visible(ctx, input.id, false).await?.shown())
    }
}

// ---------------------------------------------------------------- changes

/// Refuse unless the caller wrote the comment or manages comments of its
/// company.
fn author_or_manager(ctx: &Ctx<'_>, comment: &CommentView) -> Result<()> {
    if person(ctx.actor) == comment.author_id || holds(ctx.actor, MANAGE, comment.company_id) {
        return Ok(());
    }
    Err(Error::forbidden(format!(
        "only its author, or who holds '{MANAGE}', may do this"
    )))
}

pub struct Remove;

#[async_trait]
impl Command for Remove {
    type Input = IdInput;
    type Output = CommentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "comment.remove",
            "Take a comment away: it is hidden, keeping its place in the conversation without \
             its text, and kept with who removed it and when. Its author, or who holds \
             comment:manage for the record's company.",
        )
        .resource("comment")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<CommentView> {
        let comment = visible(ctx, input.id, true).await?;
        ctx.touch("comment", comment.id);
        author_or_manager(ctx, &comment)?;
        if comment.removed_at.is_some() {
            ctx.no_change();
            return Ok(comment.shown());
        }
        let removed: CommentView = sqlx::query_as(
            "UPDATE comment SET removed_by = $2, removed_at = now() WHERE id = $1
             RETURNING id, resource, record_id, company_id, parent_id, author_id, device_id,
                body, mentions, question, resolved_by, resolved_at, task_id, removed_by,
                removed_at, created_at",
        )
        .bind(comment.id)
        .bind(person(ctx.actor))
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(removed.shown())
    }
}

/// Mark a question resolved, or open again.
async fn settle(ctx: &mut Ctx<'_>, id: Uuid, resolved: bool) -> Result<CommentView> {
    let comment = visible(ctx, id, true).await?;
    ctx.touch("comment", comment.id);
    author_or_manager(ctx, &comment)?;
    if !comment.question || comment.removed_at.is_some() {
        return Err(Error::state("only a question is resolved"));
    }
    if comment.resolved_at.is_some() == resolved {
        ctx.no_change();
        return Ok(comment);
    }
    let by = resolved.then(|| person(ctx.actor));
    Ok(sqlx::query_as(
        "UPDATE comment SET resolved_by = $2, resolved_at = CASE WHEN $3 THEN now() END
         WHERE id = $1
         RETURNING id, resource, record_id, company_id, parent_id, author_id, device_id,
            body, mentions, question, resolved_by, resolved_at, task_id, removed_by,
            removed_at, created_at",
    )
    .bind(comment.id)
    .bind(by)
    .bind(resolved)
    .fetch_one(&mut *ctx.conn)
    .await?)
}

pub struct Resolve;

#[async_trait]
impl Command for Resolve {
    type Input = IdInput;
    type Output = CommentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "comment.resolve",
            "Mark a question answered. Whoever asked it, or holds comment:manage for the \
             record's company.",
        )
        .resource("comment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<CommentView> {
        settle(ctx, input.id, true).await
    }
}

pub struct Reopen;

#[async_trait]
impl Command for Reopen {
    type Input = IdInput;
    type Output = CommentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "comment.reopen",
            "Open a resolved question again. Whoever asked it, or holds comment:manage for \
             the record's company.",
        )
        .resource("comment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<CommentView> {
        settle(ctx, input.id, false).await
    }
}

#[derive(Serialize, JsonSchema)]
pub struct Following {
    resource: String,
    record_id: Uuid,
    following: bool,
}

pub struct Follow;

#[async_trait]
impl Command for Follow {
    type Input = RecordInput;
    type Output = Following;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "comment.follow",
            "Hear of every new comment on a record (comments.replied), as long as you may read \
             it. Takes the right to read the record.",
        )
        .resource("comment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<Following> {
        record(ctx, &input.resource, input.record_id).await?;
        follow(ctx, &input.resource, input.record_id, person(ctx.actor)).await?;
        Ok(Following {
            resource: input.resource,
            record_id: input.record_id,
            following: true,
        })
    }
}

pub struct Unfollow;

#[async_trait]
impl Command for Unfollow {
    type Input = RecordInput;
    type Output = Following;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "comment.unfollow",
            "Stop hearing of new comments on a record. Takes the right to read the record, \
             as comment.follow does.",
        )
        .resource("comment")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<Following> {
        record(ctx, &input.resource, input.record_id).await?;
        let gone = sqlx::query(
            "DELETE FROM comment_follower WHERE resource = $1 AND record_id = $2 AND user_id = $3",
        )
        .bind(&input.resource)
        .bind(input.record_id)
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        if gone.rows_affected() == 0 {
            ctx.no_change();
        }
        Ok(Following {
            resource: input.resource,
            record_id: input.record_id,
            following: false,
        })
    }
}

// ---------------------------------------------------------------- to task

/// The command a comment becomes a task through, when installed.
const TASK_CREATE: &str = "task.create";

fn tasks_installed(registry: &Registry, _actor: &Actor) -> bool {
    registry.has_command(TASK_CREATE)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToTaskInput {
    /// The comment.
    id: Uuid,
    /// Who the task goes to, as `task.create` takes it: `{"kind": "user",
    /// "user_id"}` or `{"kind": "role", "role_id"}`.
    assign_to: Value,
    /// The task's title; the start of the comment when omitted.
    title: Option<String>,
    /// low, normal, high or urgent.
    priority: Option<String>,
    /// When it is due.
    due_at: Option<DateTime<Utc>>,
    /// The company the task belongs to, for a record of no company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct MadeTask {
    comment: CommentView,
    /// The task, as `task.create` returned it.
    task: Value,
}

pub struct ToTask;

#[async_trait]
impl Command for ToTask {
    type Input = ToTaskInput;
    type Output = MadeTask;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "comment.to_task",
            "Make a task of a comment, about the same record, through the task.create command \
             as the caller (who needs what it takes). Offered only when a module provides \
             task.create. A comment becomes one task at most.",
        )
        .label("Make a task")
        .resource("comment")
        .target(false)
        .listed_when(tasks_installed)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ToTaskInput) -> Result<MadeTask> {
        if !ctx.kernel.registry().has_command(TASK_CREATE) {
            return Err(Error::state(
                "no module that makes tasks is installed: a comment cannot become one",
            ));
        }
        let comment = visible(ctx, input.id, true).await?;
        ctx.touch("comment", comment.id);
        if comment.removed_at.is_some() {
            return Err(Error::state("a removed comment does not become a task"));
        }
        if comment.task_id.is_some() {
            return Err(Error::state("this comment is a task already"));
        }
        let company = comment.company_id.or(input.company_id).ok_or_else(|| {
            Error::field("company_id", "the record has no company: name the task's")
        })?;
        let body = comment.body.clone().unwrap_or_default();
        let title = input.title.unwrap_or_else(|| {
            body.lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(120)
                .collect()
        });
        let mut asked = json!({
            "company_id": company,
            "title": title,
            "instructions": body,
            "resource": comment.resource,
            "record_id": comment.record_id,
            "assign_to": input.assign_to,
        });
        if let Some(priority) = input.priority {
            asked["priority"] = json!(priority);
        }
        if let Some(due) = input.due_at {
            asked["due_at"] = json!(due);
        }
        let made = execute(
            ctx.kernel,
            ctx.actor,
            TASK_CREATE,
            asked,
            Options {
                idempotency_key: Some(format!("comment.to_task:{}", comment.id)),
                origin: ctx.origin().clone(),
                ..Options::default()
            },
        )
        .await?;
        let task_id = made["id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| Error::internal("task.create returned no id"))?;
        let comment: CommentView = sqlx::query_as(
            "UPDATE comment SET task_id = $2 WHERE id = $1
             RETURNING id, resource, record_id, company_id, parent_id, author_id, device_id,
                body, mentions, question, resolved_by, resolved_at, task_id, removed_by,
                removed_at, created_at",
        )
        .bind(comment.id)
        .bind(task_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(MadeTask {
            comment,
            task: made,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_are_read_from_the_text() {
        let a = Uuid::from_u128(7);
        let text = format!("look at this @{a}, and @nobody");
        assert_eq!(mentioned_in(&text), vec![a]);
        assert!(mentioned_in("@").is_empty());
    }
}
