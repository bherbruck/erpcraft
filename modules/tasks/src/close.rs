//! Tasks that close themselves: a task names a command and/or a state of
//! its record, and closes when an outbox event says that the work
//! happened, whoever did it.
//!
//! The subscriber reads the events after commit, finds the live tasks an
//! event may satisfy, and runs `task.satisfy` for each as whoever made the
//! task, with origin `subscriber`. The command reads the event again from
//! the outbox and checks it against the task itself, so a caller cannot
//! close a task with an event that does not satisfy it.

use chrono::{DateTime, Utc};
use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{Options, Origin, execute};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, Event, JsonSchema, Kernel, Registry, Result, Subscriber,
    async_trait, schemars,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::task::finish;
use crate::{LIVE, MANAGE, Task, load, note};

/// The records an event's command acted on, as its payload names them:
/// the input's `id` or `record_id`, the output's `id`, `record_id` or
/// document header's `id`.
fn records(payload: &Value) -> Vec<Uuid> {
    [
        &payload["input"]["id"],
        &payload["input"]["record_id"],
        &payload["output"]["id"],
        &payload["output"]["record_id"],
        &payload["output"]["header"]["id"],
    ]
    .into_iter()
    .filter_map(|v| v.as_str().and_then(|id| Uuid::parse_str(id).ok()))
    .collect()
}

/// The state the event leaves the record in, as its output says: a
/// document's status, an entity's state field.
fn state_after(registry: &Registry, resource: &str, payload: &Value) -> Option<String> {
    let output = &payload["output"];
    let value = if registry.doc_type(resource).is_ok() {
        output["header"]["status"]
            .as_str()
            .or_else(|| output["status"].as_str())
    } else {
        registry
            .entity(resource)
            .ok()
            .and_then(|e| e.state_field.as_deref())
            .and_then(|field| output[field].as_str())
    };
    value.map(str::to_owned)
}

/// The entity or document type an event's command acted on: the one a
/// generic command names (`entity`, `doc_type`), else the command's own.
fn resource_of(registry: &Registry, topic: &str, payload: &Value) -> Option<String> {
    [&payload["input"]["entity"], &payload["input"]["doc_type"]]
        .into_iter()
        .find_map(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            registry
                .command(topic)
                .ok()
                .map(|command| command.meta.resource.clone())
        })
}

/// Whether the event `topic` with `payload`, written at `at`, satisfies
/// the task. Only an event written since the task was made counts, of the
/// task's company, and for a task about a record, one whose command acted
/// on a record of the same type with the same id: work done before, in
/// another company or on another kind of record closes nothing.
pub(crate) fn satisfies(
    registry: &Registry,
    task: &Task,
    topic: &str,
    payload: &Value,
    at: DateTime<Utc>,
) -> bool {
    if task.close_command.is_none() && task.close_state.is_none() {
        return false;
    }
    if at < task.created_at {
        return false;
    }
    if task.close_command.as_deref().is_some_and(|c| c != topic) {
        return false;
    }
    let company = erpcraft_kernel::events::company_of(payload);
    match (&task.resource, task.record_id) {
        (Some(resource), Some(record)) => {
            if company.is_some_and(|c| c != task.company_id) {
                return false;
            }
            if resource_of(registry, topic, payload).as_deref() != Some(resource.as_str()) {
                return false;
            }
            if !records(payload).contains(&record) {
                return false;
            }
            match &task.close_state {
                Some(state) => {
                    state_after(registry, resource, payload).as_deref() == Some(state.as_str())
                }
                None => true,
            }
        }
        // A task about no record closes on its command in its company.
        _ => company == Some(task.company_id),
    }
}

/// Topics a task never closes on: the module's own.
fn own(topic: &str) -> bool {
    topic.starts_with("task.") || topic.starts_with("task_template.") || topic.starts_with("tasks.")
}

pub struct Closer;

#[async_trait]
impl Subscriber for Closer {
    fn name(&self) -> &'static str {
        "tasks"
    }

    /// Which tasks close on what is in the database, so every event is
    /// looked at, but the module's own.
    fn wants(&self, topic: &str) -> bool {
        !own(topic)
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        let ids = records(&event.payload);
        let company = erpcraft_kernel::events::company_of(&event.payload);
        let candidates: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT id, created_by FROM task
             WHERE state = ANY($1)
               AND (close_command IS NOT NULL OR close_state IS NOT NULL)
               AND (close_command IS NULL OR close_command = $2)
               AND (record_id = ANY($3) OR (record_id IS NULL AND company_id = $4))
               AND created_at <= $5
             ORDER BY id LIMIT 500",
        )
        .bind(LIVE)
        .bind(&event.topic)
        .bind(&ids)
        .bind(company)
        .bind(event.created_at)
        .fetch_all(kernel.pool())
        .await?;
        for (id, created_by) in candidates {
            let mut conn = kernel.pool().acquire().await?;
            let Some(task) = load(&mut conn, id, false).await? else {
                continue;
            };
            drop(conn);
            if !satisfies(
                kernel.registry(),
                &task,
                &event.topic,
                &event.payload,
                event.created_at,
            ) {
                continue;
            }
            // Run as whoever made the task: a user who cannot act any more
            // leaves it open for a person to close.
            let Ok(actor) = load_actor(kernel.pool(), created_by, None).await else {
                tracing::warn!(task = %id, "a task's maker cannot act: it is left open");
                continue;
            };
            let ran = execute(
                kernel,
                &actor,
                "task.satisfy",
                json!({ "id": id, "event_id": event.id }),
                Options {
                    idempotency_key: Some(format!("task.satisfy:{id}:{}", event.id)),
                    origin: Origin::Subscriber,
                    ..Options::default()
                },
            )
            .await;
            match ran {
                Ok(_) => {}
                // Tried again with the event.
                Err(error @ Error::Internal(_)) => return Err(error),
                Err(error) if error.is_retry() => return Err(error),
                Err(error) => {
                    tracing::warn!(task = %id, %error, "a task was not closed by an event")
                }
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SatisfyInput {
    /// The task.
    id: Uuid,
    /// The outbox event that did the work the task asks for.
    event_id: Uuid,
}

pub struct Satisfy;

#[async_trait]
impl Command for Satisfy {
    type Input = SatisfyInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.satisfy",
            "Close a task because the work it asks for happened: the event (from the outbox) \
             ran its command on its record, or left the record in its state. Run by the \
             module's subscriber as whoever made the task; whoever made it, or holds \
             task:manage, may run it too. The event is read and checked again here. A task \
             that requires a person is not closed by what a program did.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SatisfyInput) -> Result<Task> {
        let task = load(ctx.conn, input.id, true)
            .await?
            .ok_or_else(|| Error::not_found("task"))?;
        let mine = ctx.actor.parties().any(|p| p == task.created_by);
        if !mine && !ctx.actor.can(MANAGE, task.company_id) {
            return Err(Error::not_found("task"));
        }
        ctx.touch("task", task.id);
        if !LIVE.contains(&task.state.as_str()) {
            ctx.no_change();
            return Ok(task);
        }
        let event: Option<(String, Value, DateTime<Utc>)> =
            sqlx::query_as("SELECT topic, payload, created_at FROM outbox_event WHERE id = $1")
                .bind(input.event_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((topic, payload, at)) = event else {
            return Err(Error::field("event_id", "must be an event of the outbox"));
        };
        if !satisfies(ctx.kernel.registry(), &task, &topic, &payload, at) {
            return Err(Error::field(
                "event_id",
                "the event does not satisfy this task",
            ));
        }
        let Some(by) = payload["user_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
        else {
            return Err(Error::field("event_id", "the event names no user"));
        };
        if task.requires_person {
            let program = match load_actor(ctx.kernel.pool(), by, None).await {
                Ok(actor) => actor.principal.is_service(),
                Err(_) => true,
            };
            if program {
                ctx.no_change();
                return Ok(task);
            }
        }
        finish(ctx, &task, by, None, Some(input.event_id)).await?;
        note(
            ctx,
            task.id,
            "satisfied",
            json!({ "event_id": input.event_id, "topic": topic, "by": by }),
        )
        .await?;
        load(ctx.conn, task.id, false)
            .await?
            .ok_or_else(|| Error::internal("a task just written is gone"))
    }
}
