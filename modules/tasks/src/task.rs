//! The commands on one task: create, claim, release, complete, decline,
//! block, unblock, reassign, snooze, cancel, tick a checklist item, read.

use chrono::{DateTime, Duration, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::require::{self, Evidence, Requirement};
use crate::{
    Assignee, CREATE, LIVE, MANAGE, Priority, Task, about, clean, eligible, json_of, load, note,
    people, person, role_exists, user_reads, visible,
};

/// The most items a task's checklist has.
const MAX_STEPS: usize = 100;
/// The furthest a task is snoozed.
const MAX_SNOOZE_DAYS: i64 = 90;

// ----------------------------------------------------------------- create

/// A task to make, from `task.create` or a template's step.
#[derive(Debug, Clone, Default)]
pub(crate) struct NewTask {
    pub company_id: Uuid,
    pub title: String,
    pub instructions: Option<String>,
    pub about: Option<(String, Uuid)>,
    pub assign_to: Option<Assignee>,
    pub priority: Priority,
    pub due_at: Option<DateTime<Utc>>,
    pub close_command: Option<String>,
    pub close_state: Option<String>,
    pub requires: Option<Requirement>,
    pub requires_person: bool,
    pub remind_after_minutes: Option<i32>,
    pub escalate_after_minutes: Option<i32>,
    pub lead_id: Option<Uuid>,
    pub lead_role_id: Option<Uuid>,
    pub checklist: Vec<String>,
    pub template_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub position: Option<i32>,
    pub waiting_on: Option<Uuid>,
}

/// Check a new task and make it, as the caller, who holds task:create
/// or task:manage for its company and may read its record. task:manage
/// is enough: it runs a company's repeating templates
/// (`task_template.run_due`), which start tasks.
pub(crate) async fn make(ctx: &mut Ctx<'_>, new: NewTask) -> Result<Task> {
    if !ctx.actor.can(MANAGE, new.company_id) {
        ctx.require(CREATE, new.company_id)?;
    }
    check_close(ctx, &new)?;
    let title =
        clean(Some(new.title), 500).ok_or_else(|| Error::field("title", "must not be empty"))?;
    let instructions = clean(new.instructions, 10_000);
    if let Some((resource, record)) = &new.about {
        let company = about(ctx, resource, *record).await?;
        if company.is_some_and(|c| c != new.company_id) {
            return Err(Error::field(
                "company_id",
                "must be the company of the record the task is about",
            ));
        }
    }
    let record = new.about.as_ref().map(|(r, id)| (r.as_str(), *id));
    let kernel = ctx.kernel;
    let Some(assign_to) = &new.assign_to else {
        return Err(Error::field(
            "assign_to",
            "a task goes to a person, a role, a crew or a shift",
        ));
    };
    let (assignee_id, role_id, crew_id, shift_id) =
        assignee_columns(ctx, assign_to, record, new.company_id).await?;
    if let Some(lead) = new.lead_id
        && !user_reads(kernel, lead, record, new.company_id).await?
    {
        return Err(Error::field(
            "lead_id",
            "must be an active user who may read the record the task is about",
        ));
    }
    if let Some(role) = new.lead_role_id
        && !role_exists(ctx.conn, role).await?
    {
        return Err(Error::field("lead_role_id", "must be a role"));
    }
    // Without a lead named, the assignee's lead is asked for when it
    // escalates (`workforce.lead_of`), for any assignee but a role.
    let lead_asked = people::leads_known(ctx) && role_id.is_none();
    if new.escalate_after_minutes.is_some()
        && new.lead_id.is_none()
        && new.lead_role_id.is_none()
        && !lead_asked
    {
        return Err(Error::field(
            "escalate_after_minutes",
            "an escalation tells a lead: give lead_id or lead_role_id",
        ));
    }
    for (field, minutes) in [
        ("remind_after_minutes", new.remind_after_minutes),
        ("escalate_after_minutes", new.escalate_after_minutes),
    ] {
        if minutes.is_some_and(|m| !(1..=525_600).contains(&m)) {
            return Err(Error::field(field, "must be between 1 minute and a year"));
        }
    }
    if let Some(requirement) = &new.requires {
        require::check(requirement, new.about.is_some(), "requires")?;
    }
    if new.checklist.len() > MAX_STEPS {
        return Err(Error::field(
            "checklist",
            format!("at most {MAX_STEPS} items"),
        ));
    }
    let checklist: Vec<String> = new
        .checklist
        .into_iter()
        .map(|item| clean(Some(item), 500))
        .collect::<Option<_>>()
        .ok_or_else(|| Error::field("checklist", "an item must not be empty"))?;

    let id = new_id();
    let state = if new.waiting_on.is_some() {
        "blocked"
    } else {
        "open"
    };
    sqlx::query(
        "INSERT INTO task (id, company_id, title, instructions, resource, record_id,
            assignee_id, assignee_role_id, state, priority, due_at, close_command,
            close_state, requires, requires_person, remind_after_minutes,
            escalate_after_minutes, lead_id, lead_role_id, template_id, run_id, position,
            waiting_on, created_by, assignee_crew_id, assignee_shift_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17,
                 $18, $19, $20, $21, $22, $23, $24, $25, $26)",
    )
    .bind(id)
    .bind(new.company_id)
    .bind(&title)
    .bind(&instructions)
    .bind(new.about.as_ref().map(|(r, _)| r.clone()))
    .bind(new.about.as_ref().map(|(_, id)| *id))
    .bind(assignee_id)
    .bind(role_id)
    .bind(state)
    .bind(new.priority.as_str())
    .bind(new.due_at)
    .bind(&new.close_command)
    .bind(&new.close_state)
    .bind(new.requires.as_ref().map(json_of))
    .bind(new.requires_person)
    .bind(new.remind_after_minutes)
    .bind(new.escalate_after_minutes)
    .bind(new.lead_id)
    .bind(new.lead_role_id)
    .bind(new.template_id)
    .bind(new.run_id)
    .bind(new.position)
    .bind(new.waiting_on)
    .bind(ctx.actor.user_id)
    .bind(crew_id)
    .bind(shift_id)
    .execute(&mut *ctx.conn)
    .await?;
    for (position, title) in checklist.iter().enumerate() {
        sqlx::query("INSERT INTO task_step (id, task_id, position, title) VALUES ($1, $2, $3, $4)")
            .bind(new_id())
            .bind(id)
            .bind(position as i32 + 1)
            .bind(title)
            .execute(&mut *ctx.conn)
            .await?;
    }
    note(ctx, id, "created", json!({ "state": state })).await?;
    ctx.touch("task", id);
    reloaded(ctx, id).await
}

/// Who a task goes to, as its columns keep it: a user, a role, a crew or
/// a shift.
type Assigned = (Option<Uuid>, Option<Uuid>, Option<Uuid>, Option<Uuid>);

/// Check who a task of `company` about `record` goes to. A user must be
/// able to read the record; a role is held in the task's company; a crew
/// or a shift is one of the task's company, asked of the module that
/// keeps them, which must be installed and on for the company.
async fn assignee_columns(
    ctx: &mut Ctx<'_>,
    assign_to: &Assignee,
    record: Option<(&str, Uuid)>,
    company: Uuid,
) -> Result<Assigned> {
    match *assign_to {
        Assignee::User { user_id } => {
            if !user_reads(ctx.kernel, user_id, record, company).await? {
                return Err(Error::field(
                    "assign_to",
                    "must be an active user who may read the record the task is about",
                ));
            }
            Ok((Some(user_id), None, None, None))
        }
        Assignee::Role {
            role_id,
            company_id,
        } => {
            role_in(ctx, role_id, company_id, company).await?;
            Ok((None, Some(role_id), None, None))
        }
        Assignee::Crew { crew_id } => {
            people::check_crew(ctx, company, crew_id).await?;
            Ok((None, None, Some(crew_id), None))
        }
        Assignee::Shift { shift_id } => {
            people::check_shift(ctx, company, shift_id).await?;
            Ok((None, None, None, Some(shift_id)))
        }
    }
}

/// A role a task goes to: one that exists, held in the task's company.
/// A role named for another company is refused: its holders there have no
/// standing in the task's company.
async fn role_in(
    ctx: &mut Ctx<'_>,
    role: Uuid,
    company: Option<Uuid>,
    task_company: Uuid,
) -> Result<()> {
    if company.is_some_and(|c| c != task_company) {
        return Err(Error::field(
            "assign_to",
            "a role's task goes to whoever holds it in the task's company: company_id must be \
             the task's, or left out",
        ));
    }
    if !role_exists(ctx.conn, role).await? {
        return Err(Error::field("assign_to", "must be a role"));
    }
    Ok(())
}

/// The command and the state that close a task must be ones that exist.
fn check_close(ctx: &Ctx<'_>, new: &NewTask) -> Result<()> {
    let registry = ctx.kernel.registry();
    if let Some(command) = &new.close_command {
        let found = registry.command(command).ok();
        if found.is_none_or(|c| c.meta.read_only) {
            return Err(Error::field(
                "close_command",
                "must be a command that changes something",
            ));
        }
        if command.starts_with("task.") || command.starts_with("task_template.") {
            return Err(Error::field(
                "close_command",
                "a task does not close on a task command",
            ));
        }
    }
    if let Some(state) = &new.close_state {
        let Some((resource, _)) = &new.about else {
            return Err(Error::field(
                "close_state",
                "a task closes on a state of the record it is about: it needs one",
            ));
        };
        let known = if let Ok(doc_type) = registry.doc_type(resource) {
            doc_type.meta.state(state).is_some()
        } else if let Ok(entity) = registry.entity(resource) {
            entity.state_field.as_ref().is_some_and(|field| {
                entity.fields.iter().any(|f| {
                    &f.name == field
                        && matches!(&f.ty, erpcraft_kernel::FieldType::Enum { values, .. }
                            if values.contains(state))
                })
            })
        } else {
            false
        };
        if !known {
            return Err(Error::field(
                "close_state",
                "must be a state the record's type has",
            ));
        }
    }
    Ok(())
}

async fn reloaded(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Task> {
    load(ctx.conn, id, false)
        .await?
        .ok_or_else(|| Error::internal("a task just written is gone"))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateInput {
    /// The company the task belongs to: the record's company when it is
    /// about a record of one.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// What is to be done, in a line.
    title: String,
    /// How to do it.
    instructions: Option<String>,
    /// The entity or document type of the record the task is about. Only
    /// those who may read the record see the task.
    resource: Option<String>,
    /// The record the task is about.
    record_id: Option<Uuid>,
    /// Who the task goes to: `{"kind": "user", "user_id"}`,
    /// `{"kind": "role", "role_id", "company_id"}` for whoever holds the
    /// role, `{"kind": "crew", "crew_id"}` for a crew's members or
    /// `{"kind": "shift", "shift_id"}` for whoever is on the shift when
    /// they act (crews and shifts need a module that keeps them). A user
    /// must be able to read the record.
    assign_to: Assignee,
    /// low, normal (the default), high or urgent.
    #[serde(default)]
    priority: Priority,
    /// When it is due.
    due_at: Option<DateTime<Utc>>,
    /// The task closes itself when this command runs on its record (or in
    /// its company, for a task about no record), whoever runs it.
    close_command: Option<String>,
    /// The task closes itself when its record reaches this state.
    close_state: Option<String>,
    /// What completing it takes: `{"kind": "photo"}`, `{"kind":
    /// "reading", "unit", "min", "max"}`, `{"kind": "form", "schema"}` or
    /// `{"kind": "signature", "meaning"}`.
    requires: Option<Requirement>,
    /// Only a person completes it: a program (a service principal on its
    /// own) cannot. For an agent asking a person.
    #[serde(default)]
    requires_person: bool,
    /// Remind the assignee when nobody has claimed it after so many
    /// minutes.
    remind_after_minutes: Option<i32>,
    /// Tell the lead when nobody has claimed it after so many minutes.
    escalate_after_minutes: Option<i32>,
    /// The lead to tell: a user. Without lead_id and lead_role_id, the
    /// assignee's lead is asked of the module that keeps crews
    /// (`workforce.lead_of`) when it escalates.
    lead_id: Option<Uuid>,
    /// The lead to tell: whoever holds this role in the task's company.
    lead_role_id: Option<Uuid>,
    /// Items to tick before it can be completed, in order.
    #[serde(default)]
    checklist: Vec<String>,
}

pub struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.create",
            "Give someone a task: to a person, to whoever holds a role in a company, to a \
             crew or to whoever is on a shift, about a record or about nothing. One person \
             claims it. It can close itself when a command runs on its record or the record \
             reaches a state, require a photo, a reading, a form or a signature to complete, remind its assignee and tell a lead while nobody \
             claims it, and require a person to complete it. Takes task:create for the \
             company and the right to read the record.",
        )
        .permission(CREATE)
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<Task> {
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
        make(
            ctx,
            NewTask {
                company_id: input.company_id,
                title: input.title,
                instructions: input.instructions,
                about,
                assign_to: Some(input.assign_to),
                priority: input.priority,
                due_at: input.due_at,
                close_command: input.close_command,
                close_state: input.close_state,
                requires: input.requires,
                requires_person: input.requires_person,
                remind_after_minutes: input.remind_after_minutes,
                escalate_after_minutes: input.escalate_after_minutes,
                lead_id: input.lead_id,
                lead_role_id: input.lead_role_id,
                checklist: input.checklist,
                ..NewTask::default()
            },
        )
        .await
    }
}

// ------------------------------------------------------------------- read

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdInput {
    /// The task.
    id: Uuid,
}

/// A task with what happened to it.
#[derive(Serialize, JsonSchema)]
pub struct TaskDetail {
    #[serde(flatten)]
    task: Task,
    /// What happened to it, oldest first.
    events: Vec<TaskEvent>,
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct TaskEvent {
    at: DateTime<Utc>,
    user_id: Option<Uuid>,
    /// The person at the device, when a device acted.
    acting_user_id: Option<Uuid>,
    /// created, claimed, released, completed, satisfied, declined,
    /// blocked, unblocked, reassigned, snoozed, cancelled, step, reminded,
    /// escalated or opened.
    kind: String,
    detail: Value,
}

pub struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = TaskDetail;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "task.get",
            "One task with its checklist and what happened to it. A task about a record the \
             caller may not read, or that is not theirs and whose company's tasks they may \
             not read, is not found.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<TaskDetail> {
        let task = visible(ctx, input.id, false).await?;
        let events = sqlx::query_as(
            "SELECT at, user_id, acting_user_id, kind, detail FROM task_event
             WHERE task_id = $1 ORDER BY at, id",
        )
        .bind(task.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(TaskDetail { task, events })
    }
}

// ------------------------------------------------------------ transitions

/// The task to act on: seen by the caller, locked, in one of `from`.
async fn acting_on(ctx: &mut Ctx<'_>, id: Uuid, from: &[&str], action: &str) -> Result<Task> {
    let task = visible(ctx, id, true).await?;
    ctx.touch("task", id);
    if !from.contains(&task.state.as_str()) {
        return Err(Error::state(format!(
            "a task that is {} cannot be {action}",
            task.state
        )));
    }
    Ok(task)
}

/// Refuse unless the caller is the task's to work on.
async fn worker(ctx: &mut Ctx<'_>, task: &Task) -> Result<()> {
    if eligible(ctx, task).await? {
        return Ok(());
    }
    Err(Error::forbidden("this task is not yours to work on"))
}

/// Refuse unless the caller made the task or manages the company's tasks.
fn owner(ctx: &Ctx<'_>, task: &Task) -> Result<()> {
    if ctx.actor.parties().any(|p| p == task.created_by) || ctx.actor.can(MANAGE, task.company_id) {
        return Ok(());
    }
    Err(Error::forbidden(format!(
        "only who made the task, or who holds '{MANAGE}', may do this"
    )))
}

/// A claimed task is the claimer's: another person is refused.
fn claimer(ctx: &Ctx<'_>, task: &Task) -> Result<()> {
    match task.claimed_by {
        Some(by) if by != person(ctx.actor) => {
            Err(Error::state("someone else has claimed this task"))
        }
        _ => Ok(()),
    }
}

/// Mark the task done: by the caller, or by the event that satisfied it.
/// The next task of an ordered checklist opens.
pub(crate) async fn finish(
    ctx: &mut Ctx<'_>,
    task: &Task,
    done_by: Uuid,
    result: Option<Value>,
    event: Option<Uuid>,
) -> Result<()> {
    sqlx::query(
        "UPDATE task SET state = 'done', done_by = $2, done_at = now(), result = $3,
            satisfied_by_event = $4, snoozed_until = NULL, updated_at = now()
         WHERE id = $1",
    )
    .bind(task.id)
    .bind(done_by)
    .bind(&result)
    .bind(event)
    .execute(&mut *ctx.conn)
    .await?;
    release_next(ctx, task.id).await
}

/// The step of an ordered checklist after `task` stops waiting for it,
/// once `task` is done or cancelled: a waiting (blocked) step opens, and
/// one declined while it waited waits no more, so that a reassignment
/// opens it. A declined step holds the ones after it: the work it asks
/// for is still to be done, by whoever it is reassigned to, unless it is
/// cancelled.
async fn release_next(ctx: &mut Ctx<'_>, task: Uuid) -> Result<()> {
    let next: Vec<(Uuid, bool)> = sqlx::query_as(
        "UPDATE task SET waiting_on = NULL, updated_at = now(),
            opened_at = CASE WHEN state = 'blocked' THEN now() ELSE opened_at END,
            state = CASE WHEN state = 'blocked' THEN 'open' ELSE state END
         WHERE waiting_on = $1
         RETURNING id, state = 'open'",
    )
    .bind(task)
    .fetch_all(&mut *ctx.conn)
    .await?;
    for (id, opened) in next {
        if opened {
            note(ctx, id, "opened", json!({ "after": task })).await?;
        }
        ctx.touch("task", id);
    }
    Ok(())
}

pub struct Claim;

#[async_trait]
impl Command for Claim {
    type Input = IdInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.claim",
            "Take an open task as yours, so nobody else does the same job: its assignee, or \
             one of the holders of its role. Escalation stops once it is claimed.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, &["open", "claimed"], "claimed").await?;
        worker(ctx, &task).await?;
        let me = person(ctx.actor);
        if task.claimed_by == Some(me) {
            ctx.no_change();
            return Ok(task);
        }
        claimer(ctx, &task)?;
        sqlx::query(
            "UPDATE task SET state = 'claimed', claimed_by = $2, claimed_at = now(),
                updated_at = now() WHERE id = $1",
        )
        .bind(task.id)
        .bind(me)
        .execute(&mut *ctx.conn)
        .await?;
        note(ctx, task.id, "claimed", json!({})).await?;
        reloaded(ctx, task.id).await
    }
}

pub struct Release;

#[async_trait]
impl Command for Release {
    type Input = IdInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.release",
            "Give back a task you claimed, open for its assignees again. Its escalation \
             starts over.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, &["claimed"], "released").await?;
        if task.claimed_by != Some(person(ctx.actor)) {
            owner(ctx, &task)?;
        }
        reopen(ctx, &task).await?;
        note(ctx, task.id, "released", json!({})).await?;
        reloaded(ctx, task.id).await
    }
}

/// Open the task again for its assignees, unclaimed, its escalation
/// starting over.
async fn reopen(ctx: &mut Ctx<'_>, task: &Task) -> Result<()> {
    sqlx::query(
        "UPDATE task SET state = 'open', claimed_by = NULL, claimed_at = NULL, reason = NULL,
            waiting_on = NULL, opened_at = now(), reminded_at = NULL, escalated_at = NULL,
            updated_at = now()
         WHERE id = $1",
    )
    .bind(task.id)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompleteInput {
    /// The task.
    id: Uuid,
    /// For a task that takes a photo: the attachment on its record.
    attachment_id: Option<Uuid>,
    /// For a task that takes a reading: the number, as a string.
    reading: Option<erpcraft_kernel::Decimal>,
    /// For a task that takes a form: the filled-in form.
    form: Option<Value>,
    /// For a task that takes a signature: the name the person typed and
    /// the image they drew, attached to the task's record.
    signature: Option<require::SignatureInput>,
    /// A word on how it went.
    note: Option<String>,
}

pub struct Complete;

#[async_trait]
impl Command for Complete {
    type Input = CompleteInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.complete",
            "Mark a task done, with what it requires: a photo (an attachment on its record), \
             a reading, a form or a signature (a typed name and a drawn image attached to its \
             record, by the person themselves: never a program, and a device only with the \
             person at it; kept unchanged). Its assignee or the holder of its role completes an open \
             task (claiming it), its claimer a claimed one; every item of its checklist must \
             be ticked. A task that requires a person is not completed by a program alone. \
             The next task of an ordered checklist opens.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CompleteInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, &["open", "claimed"], "completed").await?;
        worker(ctx, &task).await?;
        claimer(ctx, &task)?;
        if task.requires_person && ctx.actor.principal.is_service() && ctx.actor.acting.is_none() {
            return Err(Error::forbidden(
                "this task requires a person: a program cannot complete it",
            ));
        }
        if task.steps.iter().any(|s| s.done_at.is_none()) {
            return Err(Error::state(
                "every item of the task's checklist must be ticked first",
            ));
        }
        let evidence = Evidence {
            attachment_id: input.attachment_id,
            reading: input.reading,
            form: input.form,
            signature: input.signature,
        };
        let mut result = require::met(ctx, &task, &evidence).await?;
        if let Some(text) = clean(input.note, 2000) {
            let mut with = result.unwrap_or_else(|| json!({}));
            with["note"] = json!(text);
            result = Some(with);
        }
        let me = person(ctx.actor);
        if task.claimed_by.is_none() {
            sqlx::query("UPDATE task SET claimed_by = $2, claimed_at = now() WHERE id = $1")
                .bind(task.id)
                .bind(me)
                .execute(&mut *ctx.conn)
                .await?;
        }
        finish(ctx, &task, me, result.clone(), None).await?;
        let signature = require::keep_signature(ctx, &task, result.as_ref()).await?;
        note(
            ctx,
            task.id,
            "completed",
            match signature {
                Some(id) => json!({ "signature_id": id }),
                None => json!({}),
            },
        )
        .await?;
        reloaded(ctx, task.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReasonInput {
    /// The task.
    id: Uuid,
    /// Why.
    reason: Option<String>,
}

pub struct Decline;

#[async_trait]
impl Command for Decline {
    type Input = ReasonInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.decline",
            "Turn a task down, with why: its assignee, the holder of its role or its claimer. \
             It stays declined until whoever made it reassigns or cancels it. In an ordered \
             checklist the steps after it keep waiting: reassigned, it is done first; \
             cancelled, the next step opens.",
        )
        .resource("task")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReasonInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, &["open", "claimed", "blocked"], "declined").await?;
        worker(ctx, &task).await?;
        claimer(ctx, &task)?;
        let reason = clean(input.reason, 2000);
        sqlx::query(
            "UPDATE task SET state = 'declined', reason = $2, updated_at = now() WHERE id = $1",
        )
        .bind(task.id)
        .bind(&reason)
        .execute(&mut *ctx.conn)
        .await?;
        note(ctx, task.id, "declined", json!({ "reason": reason })).await?;
        reloaded(ctx, task.id).await
    }
}

pub struct Block;

#[async_trait]
impl Command for Block {
    type Input = ReasonInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.block",
            "Say a task cannot go on for now, and why: waiting for a part, for someone else. \
             Its assignee, the holder of its role or its claimer. task.unblock takes it up \
             again.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReasonInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, &["open", "claimed"], "blocked").await?;
        worker(ctx, &task).await?;
        claimer(ctx, &task)?;
        let reason = clean(input.reason, 2000)
            .ok_or_else(|| Error::field("reason", "say why the task is blocked"))?;
        sqlx::query(
            "UPDATE task SET state = 'blocked', reason = $2, updated_at = now() WHERE id = $1",
        )
        .bind(task.id)
        .bind(&reason)
        .execute(&mut *ctx.conn)
        .await?;
        note(ctx, task.id, "blocked", json!({ "reason": reason })).await?;
        reloaded(ctx, task.id).await
    }
}

pub struct Unblock;

#[async_trait]
impl Command for Unblock {
    type Input = IdInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.unblock",
            "Take a blocked task up again: claimed again by its claimer, else open. A task \
             waiting for the one before it in a checklist opens by itself when that one is \
             done; whoever made it, or holds task:manage, may open it sooner.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, &["blocked"], "unblocked").await?;
        if task.waiting_on.is_some() {
            owner(ctx, &task)?;
        } else if owner(ctx, &task).is_err() {
            worker(ctx, &task).await?;
        }
        let state = if task.claimed_by.is_some() {
            "claimed"
        } else {
            "open"
        };
        sqlx::query(
            "UPDATE task SET state = $2, reason = NULL, waiting_on = NULL, updated_at = now(),
                opened_at = CASE WHEN $2 = 'open' THEN now() ELSE opened_at END
             WHERE id = $1",
        )
        .bind(task.id)
        .bind(state)
        .execute(&mut *ctx.conn)
        .await?;
        note(ctx, task.id, "unblocked", json!({})).await?;
        reloaded(ctx, task.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReassignInput {
    /// The task.
    id: Uuid,
    /// Who it goes to now: a user who may read its record, a role, a crew
    /// or a shift.
    assign_to: Assignee,
}

pub struct Reassign;

#[async_trait]
impl Command for Reassign {
    type Input = ReassignInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.reassign",
            "Give a task to someone else, or to a role, a crew or a shift of its company: open and unclaimed, \
             its escalation starting over, or waiting again while the step before it in an \
             ordered checklist is still to be done. Whoever made it, or holds task:manage \
             for its company. A user must be able to read the record it is about.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReassignInput) -> Result<Task> {
        let task = acting_on(
            ctx,
            input.id,
            &["open", "claimed", "blocked", "declined"],
            "reassigned",
        )
        .await?;
        owner(ctx, &task)?;
        let record = task.resource.as_deref().zip(task.record_id);
        let (user, role, crew, shift) =
            assignee_columns(ctx, &input.assign_to, record, task.company_id).await?;
        sqlx::query(
            "UPDATE task SET assignee_id = $2, assignee_role_id = $3, assignee_crew_id = $4,
                assignee_shift_id = $5
             WHERE id = $1",
        )
        .bind(task.id)
        .bind(user)
        .bind(role)
        .bind(crew)
        .bind(shift)
        .execute(&mut *ctx.conn)
        .await?;
        // A step of an ordered checklist whose step before is still to be
        // done goes back to waiting for it; else it opens.
        let before_live: bool = match task.waiting_on {
            Some(before) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM task WHERE id = $1 AND state = ANY($2))",
                )
                .bind(before)
                .bind(LIVE)
                .fetch_one(&mut *ctx.conn)
                .await?
            }
            None => false,
        };
        if before_live {
            sqlx::query(
                "UPDATE task SET state = 'blocked', claimed_by = NULL, claimed_at = NULL,
                    reason = NULL, reminded_at = NULL, escalated_at = NULL, updated_at = now()
                 WHERE id = $1",
            )
            .bind(task.id)
            .execute(&mut *ctx.conn)
            .await?;
        } else {
            reopen(ctx, &task).await?;
        }
        note(
            ctx,
            task.id,
            "reassigned",
            json!({ "assignee_id": user, "assignee_role_id": role, "assignee_crew_id": crew,
                     "assignee_shift_id": shift }),
        )
        .await?;
        reloaded(ctx, task.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SnoozeInput {
    /// The task.
    id: Uuid,
    /// Out of the list, and its reminders held back, until then; at most
    /// 90 days ahead. Null wakes it now.
    until: Option<DateTime<Utc>>,
}

pub struct Snooze;

#[async_trait]
impl Command for Snooze {
    type Input = SnoozeInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.snooze",
            "Put a task out of your list until a time: it comes back then, and its reminders \
             wait until then too. Its assignee, the holder of its role or its claimer.",
        )
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SnoozeInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, LIVE, "snoozed").await?;
        worker(ctx, &task).await?;
        claimer(ctx, &task)?;
        if let Some(until) = input.until {
            let now = Utc::now();
            if until <= now || until > now + Duration::days(MAX_SNOOZE_DAYS) {
                return Err(Error::field(
                    "until",
                    format!("must be in the next {MAX_SNOOZE_DAYS} days"),
                ));
            }
        }
        sqlx::query("UPDATE task SET snoozed_until = $2, updated_at = now() WHERE id = $1")
            .bind(task.id)
            .bind(input.until)
            .execute(&mut *ctx.conn)
            .await?;
        note(ctx, task.id, "snoozed", json!({ "until": input.until })).await?;
        reloaded(ctx, task.id).await
    }
}

pub struct Cancel;

#[async_trait]
impl Command for Cancel {
    type Input = ReasonInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.cancel",
            "Call a task off: it is no longer needed. Whoever made it, or holds task:manage \
             for its company. In an ordered checklist, the step after it opens.",
        )
        .resource("task")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReasonInput) -> Result<Task> {
        let task = acting_on(
            ctx,
            input.id,
            &["open", "claimed", "blocked", "declined"],
            "cancelled",
        )
        .await?;
        owner(ctx, &task)?;
        let reason = clean(input.reason, 2000);
        sqlx::query(
            "UPDATE task SET state = 'cancelled', reason = $2, updated_at = now() WHERE id = $1",
        )
        .bind(task.id)
        .bind(&reason)
        .execute(&mut *ctx.conn)
        .await?;
        note(ctx, task.id, "cancelled", json!({ "reason": reason })).await?;
        // A step called off no longer holds up the steps after it.
        release_next(ctx, task.id).await?;
        reloaded(ctx, task.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CheckStepInput {
    /// The task.
    id: Uuid,
    /// The item of its checklist, by its position from 1.
    position: i32,
    /// Ticked (true, the default) or not.
    #[serde(default = "yes")]
    done: bool,
}

fn yes() -> bool {
    true
}

pub struct CheckStep;

#[async_trait]
impl Command for CheckStep {
    type Input = CheckStepInput;
    type Output = Task;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "task.check_step",
            "Tick an item of a task's checklist, or untick it. Its assignee, the holder of its \
             role or its claimer, while the task is open or claimed.",
        )
        .label("Tick")
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CheckStepInput) -> Result<Task> {
        let task = acting_on(ctx, input.id, &["open", "claimed"], "ticked").await?;
        worker(ctx, &task).await?;
        claimer(ctx, &task)?;
        let done = sqlx::query(
            "UPDATE task_step SET done_by = CASE WHEN $3 THEN $4 END,
                done_at = CASE WHEN $3 THEN now() END
             WHERE task_id = $1 AND position = $2",
        )
        .bind(task.id)
        .bind(input.position)
        .bind(input.done)
        .bind(person(ctx.actor))
        .execute(&mut *ctx.conn)
        .await?;
        if done.rows_affected() == 0 {
            return Err(Error::field(
                "position",
                "the task's checklist has no such item",
            ));
        }
        note(
            ctx,
            task.id,
            "step",
            json!({ "position": input.position, "done": input.done }),
        )
        .await?;
        reloaded(ctx, task.id).await
    }
}
