//! Task templates: checklists of tasks for different people, started on
//! demand (`task_template.start`) or on a calendar (a cron expression,
//! read through the kernel's scheduler, and `task_template.run_due`, run
//! every minute by the default schedule `tasks.repeat`). Steps start in
//! order, each when the one before is done, or all at once.

use chrono::{DateTime, Duration, Utc};
use erpcraft_kernel::scheduler::{next_after, parse_cron, parse_zone};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::require::Requirement;
use crate::task::{NewTask, make};
use crate::{Assignee, MANAGE, Priority, Task, about, clean, json_of};

/// The most steps a template has.
const MAX_STEPS: usize = 50;

/// One task a template starts.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepDef {
    /// What is to be done, in a line.
    pub title: String,
    /// How to do it.
    pub instructions: Option<String>,
    /// Who it goes to; the template's (or the start's) assignee when
    /// omitted.
    pub assign_to: Option<Assignee>,
    /// low, normal (the default), high or urgent.
    #[serde(default)]
    pub priority: Priority,
    /// Due so many minutes after the run starts.
    pub due_in_minutes: Option<i64>,
    /// What completing it takes.
    pub requires: Option<Requirement>,
    /// Only a person completes it.
    #[serde(default)]
    pub requires_person: bool,
    /// It closes itself when this command runs on its record.
    pub close_command: Option<String>,
    /// It closes itself when its record reaches this state.
    pub close_state: Option<String>,
    /// Remind the assignee after so many minutes unclaimed.
    pub remind_after_minutes: Option<i32>,
    /// Tell the lead after so many minutes unclaimed.
    pub escalate_after_minutes: Option<i32>,
    /// The lead to tell: a user.
    pub lead_id: Option<Uuid>,
    /// The lead to tell: whoever holds this role.
    pub lead_role_id: Option<Uuid>,
    /// Items to tick before it can be completed.
    #[serde(default)]
    pub checklist: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Template {
    pub id: Uuid,
    pub company_id: Uuid,
    pub code: String,
    pub name: String,
    /// Steps start one after the other; else all at once.
    pub ordered: bool,
    /// The tasks it starts: see `StepDef`.
    pub steps: Value,
    /// Who a step without its own assignee goes to.
    pub assign_to: Option<Value>,
    /// The record every run is about, when it is always the same.
    pub resource: Option<String>,
    pub record_id: Option<Uuid>,
    /// When it repeats: five cron fields or an alias such as `@daily`.
    pub cron: Option<String>,
    pub time_zone: String,
    /// When it starts next by itself.
    pub next_run_at: Option<DateTime<Utc>>,
    pub active: bool,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Check the steps, and that the template can run.
fn steps_of(steps: &Value) -> Result<Vec<StepDef>> {
    let steps: Vec<StepDef> = serde_json::from_value(steps.clone())
        .map_err(|e| Error::field("steps", format!("cannot be read: {e}")))?;
    if steps.is_empty() || steps.len() > MAX_STEPS {
        return Err(Error::field(
            "steps",
            format!("a template has between 1 and {MAX_STEPS} steps"),
        ));
    }
    Ok(steps)
}

/// The next time after `after` that the cron names, or a field error.
fn next_run(cron: &str, zone: &str, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let parsed = parse_cron(cron).map_err(|why| Error::field("cron", why))?;
    let zone = parse_zone(zone).map_err(|why| Error::field("time_zone", why))?;
    next_after(&parsed, zone, after)
        .ok_or_else(|| Error::field("cron", "the cron expression names no time to come"))
}

/// Check what a template says against the caller and the registry, by
/// starting nothing.
async fn check(ctx: &mut Ctx<'_>, template: &Template) -> Result<()> {
    let steps = steps_of(&template.steps)?;
    let default: Option<Assignee> = match &template.assign_to {
        Some(value) => Some(
            serde_json::from_value(value.clone())
                .map_err(|e| Error::field("assign_to", format!("cannot be read: {e}")))?,
        ),
        None => None,
    };
    if let (Some(resource), Some(record)) = (&template.resource, template.record_id) {
        let company = about(ctx, resource, record).await?;
        if company.is_some_and(|c| c != template.company_id) {
            return Err(Error::field(
                "company_id",
                "must be the company of the record the template is about",
            ));
        }
    }
    for (n, step) in steps.iter().enumerate() {
        if step.assign_to.is_none() && default.is_none() {
            return Err(Error::field(
                "steps",
                format!(
                    "step {} goes to nobody: give it or the template an assignee",
                    n + 1
                ),
            ));
        }
        if let Some(requirement) = &step.requires {
            // Whether a run is about a record is known when it starts;
            // a photo is checked then.
            crate::require::check(requirement, true, "steps")?;
        }
        if let Some(command) = &step.close_command
            && !ctx
                .kernel
                .registry()
                .command(command)
                .is_ok_and(|c| !c.meta.read_only)
        {
            return Err(Error::field(
                "steps",
                format!(
                    "step {}: '{command}' is not a command that changes something",
                    n + 1
                ),
            ));
        }
    }
    if template.cron.is_some() && (template.resource.is_none()) {
        // A repeat with no record of its own: each step must make sense
        // without one, so a photo or a state cannot be asked.
        if steps
            .iter()
            .any(|s| s.close_state.is_some() || matches!(s.requires, Some(Requirement::Photo)))
        {
            return Err(Error::field(
                "cron",
                "a repeating template about no record cannot have a step that takes a photo or \
                 closes on a record's state",
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// A short code, unique in the company.
    code: String,
    /// What it is called.
    name: String,
    /// Steps start one after the other (true), or all at once (false, the
    /// default).
    #[serde(default)]
    ordered: bool,
    /// The tasks it starts, in order.
    steps: Vec<StepDef>,
    /// Who a step without its own assignee goes to.
    assign_to: Option<Assignee>,
    /// The record every run is about, when it is always the same: its
    /// entity or document type.
    resource: Option<String>,
    /// The record every run is about.
    record_id: Option<Uuid>,
    /// Starts by itself at these times: five cron fields or an alias such
    /// as `@weekly`.
    cron: Option<String>,
    /// The IANA time zone the cron is read in; UTC when omitted.
    time_zone: Option<String>,
}

pub struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = Template;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task_template.create",
            "Write down a checklist of tasks for different people, to start in order or all at \
             once: a new hire, a new customer, a machine arriving, a month-end close. With a \
             cron it also starts by itself on a calendar. Takes task:manage for the company.",
        )
        .permission(MANAGE)
        .resource("task_template")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<Template> {
        ctx.require(MANAGE, input.company_id)?;
        if input.resource.is_some() != input.record_id.is_some() {
            return Err(Error::field(
                "record_id",
                "give resource and record_id together",
            ));
        }
        let code = clean(Some(input.code), 100)
            .ok_or_else(|| Error::field("code", "must not be empty"))?;
        let name = clean(Some(input.name), 200)
            .ok_or_else(|| Error::field("name", "must not be empty"))?;
        let zone = input.time_zone.unwrap_or_else(|| "UTC".into());
        let next = match &input.cron {
            Some(cron) => Some(next_run(cron, &zone, Utc::now())?),
            None => None,
        };
        let template = Template {
            id: new_id(),
            company_id: input.company_id,
            code,
            name,
            ordered: input.ordered,
            steps: json_of(&input.steps),
            assign_to: input.assign_to.as_ref().map(json_of),
            resource: input.resource,
            record_id: input.record_id,
            cron: input.cron,
            time_zone: zone,
            next_run_at: next,
            active: true,
            created_by: ctx.actor.user_id,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        check(ctx, &template).await?;
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM task_template WHERE company_id = $1 AND code = $2)",
        )
        .bind(template.company_id)
        .bind(&template.code)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if taken {
            return Err(Error::field("code", "is taken in this company"));
        }
        let saved: Template = sqlx::query_as(
            "INSERT INTO task_template (id, company_id, code, name, ordered, steps, assign_to,
                resource, record_id, cron, time_zone, next_run_at, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) RETURNING *",
        )
        .bind(template.id)
        .bind(template.company_id)
        .bind(&template.code)
        .bind(&template.name)
        .bind(template.ordered)
        .bind(&template.steps)
        .bind(&template.assign_to)
        .bind(&template.resource)
        .bind(template.record_id)
        .bind(&template.cron)
        .bind(&template.time_zone)
        .bind(template.next_run_at)
        .bind(template.created_by)
        .fetch_one(&mut *ctx.conn)
        .await
        .map_err(|error| match &error {
            // Two at once with the same code: the second is told, as above.
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                Error::field("code", "is taken in this company")
            }
            _ => error.into(),
        })?;
        ctx.touch("task_template", saved.id);
        Ok(saved)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateInput {
    /// The template.
    id: Uuid,
    /// What it is called.
    name: Option<String>,
    /// Steps start one after the other, or all at once.
    ordered: Option<bool>,
    /// The tasks it starts, in order: all of them.
    steps: Option<Vec<StepDef>>,
    /// Who a step without its own assignee goes to.
    assign_to: Option<Assignee>,
    /// When it repeats; an empty text stops the repeats.
    cron: Option<String>,
    /// The IANA time zone the cron is read in.
    time_zone: Option<String>,
    /// Whether it can be started (and repeats).
    active: Option<bool>,
}

/// The template, for a caller who manages its company's tasks.
async fn managed(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<Template> {
    let sql = if lock {
        "SELECT * FROM task_template WHERE id = $1 FOR UPDATE"
    } else {
        "SELECT * FROM task_template WHERE id = $1"
    };
    let template: Template = sqlx::query_as(sql)
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("task template"))?;
    if !ctx.actor.can(MANAGE, template.company_id) {
        return Err(Error::not_found("task template"));
    }
    ctx.touch("task_template", id);
    Ok(template)
}

pub struct Update;

#[async_trait]
impl Command for Update {
    type Input = UpdateInput;
    type Output = Template;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task_template.update",
            "Change a task template: what is sent changes, the rest stays. Runs already \
             started keep their tasks. Takes task:manage for its company.",
        )
        .permission(MANAGE)
        .resource("task_template")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateInput) -> Result<Template> {
        let mut template = managed(ctx, input.id, true).await?;
        if let Some(name) = input.name {
            template.name =
                clean(Some(name), 200).ok_or_else(|| Error::field("name", "must not be empty"))?;
        }
        if let Some(ordered) = input.ordered {
            template.ordered = ordered;
        }
        if let Some(steps) = &input.steps {
            template.steps = json_of(steps);
        }
        if let Some(assign_to) = &input.assign_to {
            template.assign_to = Some(json_of(assign_to));
        }
        if let Some(zone) = input.time_zone {
            template.time_zone = zone;
        }
        if let Some(cron) = input.cron {
            template.cron = Some(cron).filter(|c| !c.trim().is_empty());
        }
        if let Some(active) = input.active {
            template.active = active;
        }
        template.next_run_at = match &template.cron {
            Some(cron) => Some(next_run(cron, &template.time_zone, Utc::now())?),
            None => None,
        };
        check(ctx, &template).await?;
        let saved = sqlx::query_as(
            "UPDATE task_template SET name = $2, ordered = $3, steps = $4, assign_to = $5,
                cron = $6, time_zone = $7, next_run_at = $8, active = $9, updated_at = now()
             WHERE id = $1 RETURNING *",
        )
        .bind(template.id)
        .bind(&template.name)
        .bind(template.ordered)
        .bind(&template.steps)
        .bind(&template.assign_to)
        .bind(&template.cron)
        .bind(&template.time_zone)
        .bind(template.next_run_at)
        .bind(template.active)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(saved)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdInput {
    /// The template.
    id: Uuid,
}

pub struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = Template;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "task_template.get",
            "One task template. Takes task:manage for its company.",
        )
        .resource("task_template")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Template> {
        managed(ctx, input.id, false).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListInput {
    /// Only this company's templates.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct TemplatePage {
    items: Vec<Template>,
}

pub struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = TemplatePage;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "task_template.list",
            "The task templates of the companies whose tasks the caller manages, by code.",
        )
        .permission(MANAGE)
        .label("Task templates")
        .resource("task_template")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<TemplatePage> {
        let rows: Vec<Template> = sqlx::query_as(
            "SELECT * FROM task_template WHERE ($1::uuid IS NULL OR company_id = $1)
             ORDER BY code, id LIMIT 1000",
        )
        .bind(input.company_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let items = rows
            .into_iter()
            .filter(|t| ctx.actor.can(MANAGE, t.company_id))
            .collect();
        Ok(TemplatePage { items })
    }
}

/// Start a run of the template: its tasks, as the caller.
async fn start(
    ctx: &mut Ctx<'_>,
    template: &Template,
    about: Option<(String, Uuid)>,
    assign_to: Option<Assignee>,
) -> Result<Vec<Task>> {
    let steps = steps_of(&template.steps)?;
    let default: Option<Assignee> = match assign_to {
        Some(a) => Some(a),
        None => template
            .assign_to
            .clone()
            .and_then(|v| serde_json::from_value(v).ok()),
    };
    let about = about.or_else(|| template.resource.clone().zip(template.record_id));
    let run = new_id();
    let now = Utc::now();
    let mut tasks: Vec<Task> = vec![];
    for (n, step) in steps.into_iter().enumerate() {
        let waiting_on = if template.ordered {
            tasks.last().map(|t| t.id)
        } else {
            None
        };
        let task = make(
            ctx,
            NewTask {
                company_id: template.company_id,
                title: step.title,
                instructions: step.instructions,
                about: about.clone(),
                assign_to: step.assign_to.or_else(|| default.clone()),
                priority: step.priority,
                due_at: step
                    .due_in_minutes
                    .map(|m| now + Duration::minutes(m.clamp(0, 525_600))),
                close_command: step.close_command,
                close_state: step.close_state,
                requires: step.requires,
                requires_person: step.requires_person,
                remind_after_minutes: step.remind_after_minutes,
                escalate_after_minutes: step.escalate_after_minutes,
                lead_id: step.lead_id,
                lead_role_id: step.lead_role_id,
                checklist: step.checklist,
                template_id: Some(template.id),
                run_id: Some(run),
                position: Some(n as i32 + 1),
                waiting_on,
            },
        )
        .await
        .map_err(|error| match error {
            Error::Validation(mut message) => {
                message.text = format!("step {}: {}", n + 1, message.text);
                Error::Validation(message)
            }
            other => other,
        })?;
        tasks.push(task);
    }
    Ok(tasks)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartInput {
    /// The template.
    id: Uuid,
    /// The record this run is about (a new hire's record, a machine):
    /// its entity or document type. The template's own when omitted.
    resource: Option<String>,
    /// The record this run is about.
    record_id: Option<Uuid>,
    /// Who the steps without their own assignee go to, this time.
    assign_to: Option<Assignee>,
}

#[derive(Serialize, JsonSchema)]
pub struct Started {
    /// The run: every task it started carries it as run_id.
    run_id: Option<Uuid>,
    /// The tasks it started, in order.
    tasks: Vec<Task>,
}

pub struct Start;

#[async_trait]
impl Command for Start {
    type Input = StartInput;
    type Output = Started;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task_template.start",
            "Start a checklist: one task per step of the template, for the people each step \
             names, about a record if given. Ordered steps open one after the other, each \
             when the one before is done; the others open at once. Takes task:create for the \
             template's company and the right to read the record; a wire can run it when \
             something happens.",
        )
        .permission(crate::CREATE)
        .label("Start checklist")
        .resource("task_template")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: StartInput) -> Result<Started> {
        let template: Template = sqlx::query_as("SELECT * FROM task_template WHERE id = $1")
            .bind(input.id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .filter(|t: &Template| {
                ctx.actor.can(crate::CREATE, t.company_id) || ctx.actor.can(MANAGE, t.company_id)
            })
            .ok_or_else(|| Error::not_found("task template"))?;
        ctx.touch("task_template", template.id);
        if !template.active {
            return Err(Error::state("this template is not active"));
        }
        let about = match (input.resource, input.record_id) {
            (Some(resource), Some(record)) => Some((resource, record)),
            (None, None) => None,
            _ => {
                return Err(Error::field(
                    "record_id",
                    "give resource and record_id together",
                ));
            }
        };
        let tasks = start(ctx, &template, about, input.assign_to).await?;
        Ok(Started {
            run_id: tasks.first().and_then(|t| t.run_id),
            tasks,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunDueInput {
    /// The company whose repeating templates to start.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub struct RanDue {
    company_id: Uuid,
    /// Each template started, with its run.
    started: Vec<RanTemplate>,
    /// Templates that could not start, with why. They wait for their next
    /// time.
    failed: Vec<FailedTemplate>,
}

#[derive(Serialize, JsonSchema)]
pub struct RanTemplate {
    template_id: Uuid,
    code: String,
    run_id: Option<Uuid>,
    tasks: usize,
}

#[derive(Serialize, JsonSchema)]
pub struct FailedTemplate {
    template_id: Uuid,
    code: String,
    error: String,
}

pub struct RunDue;

#[async_trait]
impl Command for RunDue {
    type Input = RunDueInput;
    type Output = RanDue;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task_template.run_due",
            "Start the company's active templates whose repeat is due, as the caller, and \
             move each to its next time. Times missed while nothing ran start once. Run every \
             minute by the schedule tasks.repeat; takes task:manage for the company, which \
             is enough to start the tasks (task:create is not needed too).",
        )
        .permission(MANAGE)
        .resource("task_template")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RunDueInput) -> Result<RanDue> {
        ctx.require(MANAGE, input.company_id)?;
        let due: Vec<Template> = sqlx::query_as(
            "SELECT * FROM task_template
             WHERE company_id = $1 AND active AND next_run_at <= now()
             ORDER BY next_run_at, id LIMIT 100 FOR UPDATE SKIP LOCKED",
        )
        .bind(input.company_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut out = RanDue {
            company_id: input.company_id,
            started: vec![],
            failed: vec![],
        };
        for template in due {
            let point = ctx.savepoint().await?;
            match start(ctx, &template, None, None).await {
                Ok(tasks) => {
                    ctx.release(point).await?;
                    out.started.push(RanTemplate {
                        template_id: template.id,
                        code: template.code.clone(),
                        run_id: tasks.first().and_then(|t| t.run_id),
                        tasks: tasks.len(),
                    });
                }
                Err(error) => {
                    ctx.roll_back_to(point).await?;
                    out.failed.push(FailedTemplate {
                        template_id: template.id,
                        code: template.code.clone(),
                        error: error.to_string(),
                    });
                }
            }
            let next = template
                .cron
                .as_deref()
                .and_then(|cron| next_run(cron, &template.time_zone, Utc::now()).ok());
            sqlx::query("UPDATE task_template SET next_run_at = $2 WHERE id = $1")
                .bind(template.id)
                .bind(next)
                .execute(&mut *ctx.conn)
                .await?;
            ctx.touch("task_template", template.id);
        }
        if out.started.is_empty() && out.failed.is_empty() {
            ctx.no_change();
        }
        Ok(out)
    }
}
