//! Escalation: a task nobody claims reminds its assignee, then tells its
//! lead. It is a command (`task.escalate_due`), run every minute by the
//! module's default schedule `tasks.escalate` once a person installs it,
//! so that what it publishes is audited as the schedule's user's. It tells
//! nobody itself: it publishes `tasks.escalated`, one event per person,
//! for a notifications module (or a wire, or a webhook) to act on.

use erpcraft_kernel::{Command, CommandSpec, Ctx, JsonSchema, Result, async_trait, schemars};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::{MANAGE, Task, holders, note, user_reads};

/// The payload of `tasks.escalated`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Escalated {
    /// The task.
    pub task_id: Uuid,
    pub company_id: Uuid,
    /// The task's title.
    pub title: String,
    /// `remind`: the assignee is reminded; `lead`: the lead is told.
    pub level: String,
    /// The person to tell, who may read the task's record.
    pub notify_user_id: Uuid,
    /// low, normal, high or urgent: the task's.
    pub priority: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EscalateInput {
    /// The company whose tasks to look at.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub struct EscalateOutput {
    company_id: Uuid,
    /// Tasks whose assignees were reminded.
    reminded: usize,
    /// Tasks whose leads were told.
    escalated: usize,
    /// Events published, one per person told.
    events: usize,
}

/// The most tasks one run looks at.
const BATCH: i64 = 500;

pub struct EscalateDue;

#[async_trait]
impl Command for EscalateDue {
    type Input = EscalateInput;
    type Output = EscalateOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.escalate_due",
            "For a company's open tasks that nobody has claimed: remind the assignee when the \
             task's remind_after_minutes have passed since it opened (or since its snooze \
             ended), and tell its lead when its escalate_after_minutes have, each once. \
             Publishes tasks.escalated for each person to tell who may read the task's record. \
             Nothing happens to a claimed task. Run every minute by the schedule \
             tasks.escalate; takes task:manage for the company.",
        )
        .permission(MANAGE)
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: EscalateInput) -> Result<EscalateOutput> {
        ctx.require(MANAGE, input.company_id)?;
        let mut output = EscalateOutput {
            company_id: input.company_id,
            reminded: 0,
            escalated: 0,
            events: 0,
        };
        let due: Vec<Task> = sqlx::query_as(
            "SELECT * FROM task
             WHERE company_id = $1 AND state = 'open'
               AND (snoozed_until IS NULL OR snoozed_until <= now())
               AND ((remind_after_minutes IS NOT NULL AND reminded_at IS NULL
                     AND GREATEST(opened_at, COALESCE(snoozed_until, opened_at))
                         + make_interval(mins => remind_after_minutes) <= now())
                 OR (escalate_after_minutes IS NOT NULL AND escalated_at IS NULL
                     AND GREATEST(opened_at, COALESCE(snoozed_until, opened_at))
                         + make_interval(mins => escalate_after_minutes) <= now()))
             ORDER BY opened_at LIMIT $2
             FOR UPDATE SKIP LOCKED",
        )
        .bind(input.company_id)
        .bind(BATCH)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let now = chrono::Utc::now();
        for task in due {
            let base = match task.snoozed_until {
                Some(until) if until > task.opened_at => until,
                _ => task.opened_at,
            };
            let past = |minutes: Option<i32>| {
                minutes.is_some_and(|m| base + chrono::Duration::minutes(i64::from(m)) <= now)
            };
            if task.reminded_at.is_none() && past(task.remind_after_minutes) {
                let people = match (task.assignee_id, task.assignee_role_id) {
                    (Some(user), _) => vec![user],
                    (None, Some(role)) => holders(ctx.conn, role, task.company_id).await?,
                    _ => vec![],
                };
                output.events += tell(ctx, &task, "remind", people).await?;
                sqlx::query("UPDATE task SET reminded_at = now() WHERE id = $1")
                    .bind(task.id)
                    .execute(&mut *ctx.conn)
                    .await?;
                note(ctx, task.id, "reminded", json!({})).await?;
                ctx.touch("task", task.id);
                output.reminded += 1;
            }
            if task.escalated_at.is_none() && past(task.escalate_after_minutes) {
                let mut people: Vec<Uuid> = task.lead_id.into_iter().collect();
                if let Some(role) = task.lead_role_id {
                    people.extend(holders(ctx.conn, role, task.company_id).await?);
                }
                output.events += tell(ctx, &task, "lead", people).await?;
                sqlx::query("UPDATE task SET escalated_at = now() WHERE id = $1")
                    .bind(task.id)
                    .execute(&mut *ctx.conn)
                    .await?;
                note(ctx, task.id, "escalated", json!({})).await?;
                ctx.touch("task", task.id);
                output.escalated += 1;
            }
        }
        if output.reminded == 0 && output.escalated == 0 {
            ctx.no_change();
        }
        Ok(output)
    }
}

/// Publish `tasks.escalated` for each of `people` who may read the task's
/// record; the number published.
async fn tell(ctx: &mut Ctx<'_>, task: &Task, level: &str, mut people: Vec<Uuid>) -> Result<usize> {
    people.sort();
    people.dedup();
    let record = task.resource.as_deref().zip(task.record_id);
    let mut told = 0;
    for user in people {
        if !user_reads(ctx.kernel, user, record, task.company_id).await? {
            continue;
        }
        let payload = Escalated {
            task_id: task.id,
            company_id: task.company_id,
            title: task.title.clone(),
            level: level.to_owned(),
            notify_user_id: user,
            priority: task.priority.clone(),
        };
        ctx.publish("tasks.escalated", crate::json_of(&payload))
            .await?;
        told += 1;
    }
    Ok(told)
}
