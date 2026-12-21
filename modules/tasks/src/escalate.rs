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

use crate::people::Told;
use crate::{MANAGE, Task, holders, note, people, user_reads};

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
    /// Tasks whose people to tell could not be learnt (crews and shifts
    /// could not be asked about), or whose crew or shift has nobody in it
    /// now, tried again after a wait.
    deferred: usize,
    /// Tasks whose crew or shift is not there any more: their reminder or
    /// escalation stops, with a note on the task, until it is reassigned.
    stopped: usize,
}

/// The most tasks one run looks at.
const BATCH: i64 = 500;

/// A task with what of it is due.
#[derive(sqlx::FromRow)]
struct Due {
    #[sqlx(flatten)]
    task: Task,
    remind_due: bool,
    escalate_due: bool,
}

/// How long a reminder or escalation whose people could not be learnt
/// waits before it is tried again, so that a run every minute does not ask
/// again every minute.
const RETRY_MINUTES: i32 = 10;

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
             ended), and tell its lead when its escalate_after_minutes have, each once. A crew's \
             task reminds its members, a shift's task who is on the shift; without a lead \
             named, the lead is the assignee's, from workforce.lead_of when installed. \
             Publishes tasks.escalated for each person to tell who may read the task's record. \
             Nothing happens to a claimed task. When who to tell cannot be learnt (crews and \
             shifts cannot be asked about), or the crew or shift has nobody in it now, the \
             step is tried again after 10 minutes, not taken as done. When the crew or shift \
             is not there any more, the step stops with a note on the task until it is \
             reassigned. Run every minute by the schedule \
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
            deferred: 0,
            stopped: 0,
        };
        // Each step is due once its minutes have passed since the task
        // opened (or its snooze ended), and not while it waits to be tried
        // again.
        // A step stopped for a crew or shift that is gone stays stopped
        // while the task still goes to it.
        let remind = "(remind_after_minutes IS NOT NULL AND reminded_at IS NULL
             AND (remind_retry_at IS NULL OR remind_retry_at <= now())
             AND (remind_stopped_for IS NULL OR remind_stopped_for
                  IS DISTINCT FROM COALESCE(assignee_crew_id, assignee_shift_id))
             AND GREATEST(opened_at, COALESCE(snoozed_until, opened_at))
                 + make_interval(mins => remind_after_minutes) <= now())";
        let escalate = "(escalate_after_minutes IS NOT NULL AND escalated_at IS NULL
             AND (escalate_retry_at IS NULL OR escalate_retry_at <= now())
             AND (escalate_stopped_for IS NULL OR escalate_stopped_for
                  IS DISTINCT FROM COALESCE(assignee_crew_id, assignee_shift_id))
             AND GREATEST(opened_at, COALESCE(snoozed_until, opened_at))
                 + make_interval(mins => escalate_after_minutes) <= now())";
        let due: Vec<Due> = sqlx::query_as(&format!(
            "SELECT *, {remind} AS remind_due, {escalate} AS escalate_due FROM task
             WHERE company_id = $1 AND state = 'open'
               AND (snoozed_until IS NULL OR snoozed_until <= now())
               AND ({remind} OR {escalate})
             ORDER BY opened_at LIMIT $2
             FOR UPDATE SKIP LOCKED"
        ))
        .bind(input.company_id)
        .bind(BATCH)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for Due {
            task,
            remind_due,
            escalate_due,
        } in due
        {
            if remind_due {
                let people = match (task.assignee_id, task.assignee_role_id) {
                    (Some(user), _) => Told::People(vec![user]),
                    (None, Some(role)) => {
                        Told::People(holders(ctx.conn, role, task.company_id).await?)
                    }
                    // A crew's members, or who is on the shift now; a crew
                    // or shift with nobody in it now is waited for, as
                    // people may join it or come on shift.
                    _ => match people::people(ctx, &task).await? {
                        Told::People(people) if people.is_empty() => Told::Unknown,
                        told => told,
                    },
                };
                match people {
                    // Not reminded: who to remind was not learnt, which is
                    // not nobody to remind.
                    Told::Unknown => {
                        retry_later(ctx, task.id, "remind").await?;
                        output.deferred += 1;
                    }
                    Told::Gone(what) => {
                        stop(ctx, &task, "remind", what).await?;
                        output.stopped += 1;
                    }
                    Told::People(people) => {
                        output.events += tell(ctx, &task, "remind", people).await?;
                        sqlx::query("UPDATE task SET reminded_at = now() WHERE id = $1")
                            .bind(task.id)
                            .execute(&mut *ctx.conn)
                            .await?;
                        note(ctx, task.id, "reminded", json!({})).await?;
                        ctx.touch("task", task.id);
                        output.reminded += 1;
                    }
                }
            }
            if escalate_due {
                let mut people = Told::People(task.lead_id.into_iter().collect());
                if let (Some(role), Told::People(people)) = (task.lead_role_id, &mut people) {
                    people.extend(holders(ctx.conn, role, task.company_id).await?);
                }
                // No lead named: the assignee's lead, as the module that
                // keeps crews says.
                if task.lead_id.is_none() && task.lead_role_id.is_none() {
                    people = people::leads(ctx, &task).await?;
                }
                match people {
                    Told::Unknown => {
                        retry_later(ctx, task.id, "escalate").await?;
                        output.deferred += 1;
                    }
                    Told::Gone(what) => {
                        stop(ctx, &task, "escalate", what).await?;
                        output.stopped += 1;
                    }
                    Told::People(people) => {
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
            }
        }
        if output.reminded == 0 && output.escalated == 0 && output.stopped == 0 {
            ctx.no_change();
        }
        Ok(output)
    }
}

/// Put off a reminder or escalation (`step`: remind or escalate) of a task
/// whose people could not be learnt: by half the time it is overdue, at
/// least [`RETRY_MINUTES`] and at most a day, so a cause that lasts is
/// asked about less and less often.
async fn retry_later(ctx: &mut Ctx<'_>, task: Uuid, step: &str) -> Result<()> {
    sqlx::query(&format!(
        "UPDATE task SET {step}_retry_at = now() + LEAST(interval '1 day', GREATEST(
             make_interval(mins => $2),
             (now() - GREATEST(opened_at, COALESCE(snoozed_until, opened_at))
                  - make_interval(mins => COALESCE({step}_after_minutes, 0))) / 2))
         WHERE id = $1"
    ))
    .bind(task)
    .bind(RETRY_MINUTES)
    .execute(&mut *ctx.conn)
    .await?;
    tracing::info!(task_id = %task, step, "who to tell of a task is asked again later");
    Ok(())
}

/// Stop a reminder or escalation (`step`) of a task whose crew or shift
/// (`what`) is not there any more, with a note saying so: asking again
/// would find nothing until the task goes to someone else, and then it
/// starts again by itself.
async fn stop(ctx: &mut Ctx<'_>, task: &Task, step: &str, what: &str) -> Result<()> {
    let gone = task.assignee_crew_id.or(task.assignee_shift_id);
    sqlx::query(&format!(
        "UPDATE task SET {step}_stopped_for = $2, {step}_retry_at = NULL WHERE id = $1"
    ))
    .bind(task.id)
    .bind(gone)
    .execute(&mut *ctx.conn)
    .await?;
    note(
        ctx,
        task.id,
        &format!("{step}_stopped"),
        json!({
            "reason": format!(
                "the task's {what} is not there any more; reassign the task to have it {}",
                if step == "remind" { "reminded" } else { "escalated" }
            ),
            "assignee_crew_id": task.assignee_crew_id,
            "assignee_shift_id": task.assignee_shift_id,
        }),
    )
    .await?;
    ctx.touch("task", task.id);
    Ok(())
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
