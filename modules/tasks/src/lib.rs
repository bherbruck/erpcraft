//! Tasks: work a person needs to do (#13). See "Tasks and comments" in
//! ARCHITECTURE.md.
//!
//! A task is about a record (any entity or document, or none), goes to a
//! person or to whoever holds a role in a company, and is claimed by one
//! person so that two people do not do the same job. It ends when it is
//! completed, or when the work it asks for happens, whoever did it: a task
//! names a command and/or a state of its record, and the module's outbox
//! subscriber closes it when an event says so. Completing it can take a
//! photo, a reading or a filled-in form. Templates start a checklist of
//! tasks, in order or all at once, on demand or on a calendar; tasks that
//! nobody claims remind their assignee, then tell a lead, through events
//! that a notifications module can pick up.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables. It reaches records through the kernel (`entity::get`,
//! `document::header`, `live::visible`), approvals and queues through
//! their kernel commands, and the rest of the system through events.

use std::collections::BTreeSet;
use std::sync::Arc;

use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::events::EventSpec;
use erpcraft_kernel::scheduler::ScheduleSpec;
use erpcraft_kernel::{
    Actor, Ctx, DynCommand, Error, JsonSchema, Kernel, Migration, Module, Result, Subscriber, Utc,
    command, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

mod close;
mod escalate;
mod list;
mod people;
mod require;
mod task;
mod template;

/// Create tasks in a company.
pub const CREATE: &str = "task:create";
/// See every task of a company (whose record one may read).
pub const READ: &str = "task:read";
/// Reassign and cancel any task of a company, manage its templates, and
/// run its escalations and repeats.
pub const MANAGE: &str = "task:manage";

pub struct TasksModule;

impl Module for TasksModule {
    fn name(&self) -> &'static str {
        "tasks"
    }

    fn label(&self) -> String {
        "Tasks".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    /// So a command on one task or template is known to act in its company,
    /// and the module off for one company refuses it there only.
    fn owned_resources(&self) -> Vec<erpcraft_kernel::OwnedResource> {
        use erpcraft_kernel::OwnedResource;
        vec![
            OwnedResource::new("task", "task", "company_id"),
            OwnedResource::new("task_template", "task_template", "company_id"),
        ]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "tasks",
                sql: include_str!("../migrations/0001_tasks.sql"),
            },
            Migration {
                version: 2,
                name: "task_fixes",
                sql: include_str!("../migrations/0002_task_fixes.sql"),
            },
            Migration {
                version: 3,
                name: "task_crews_signatures",
                sql: include_str!("../migrations/0003_task_crews_signatures.sql"),
            },
            Migration {
                version: 4,
                name: "task_retry_signature_once",
                sql: include_str!("../migrations/0004_task_retry_signature_once.sql"),
            },
            Migration {
                version: 5,
                name: "task_stop_unknown_assignee",
                sql: include_str!("../migrations/0005_task_stop_unknown_assignee.sql"),
            },
        ]
    }

    /// Crews and shifts come from a module that keeps them, asked by
    /// command name when installed (see `people`).
    fn optional_dependencies(&self) -> Vec<&'static str> {
        vec!["workforce"]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(task::Create),
            command(task::Get),
            command(task::Claim),
            command(task::Release),
            command(task::Complete),
            command(task::Decline),
            command(task::Block),
            command(task::Unblock),
            command(task::Reassign),
            command(task::Snooze),
            command(task::Cancel),
            command(task::CheckStep),
            command(close::Satisfy),
            command(escalate::EscalateDue),
            command(list::List),
            command(list::MyList),
            command(template::Create),
            command(template::Update),
            command(template::Get),
            command(template::List),
            command(template::Start),
            command(template::RunDue),
        ]
    }

    fn subscribers(&self) -> Vec<Arc<dyn Subscriber>> {
        vec![Arc::new(close::Closer)]
    }

    /// Escalations and repeats, every minute for each company; installed
    /// by a person with the user they run as (who holds task:manage).
    fn schedules(&self) -> Vec<ScheduleSpec> {
        vec![
            ScheduleSpec::new(
                "tasks.escalate",
                "task.escalate_due",
                "* * * * *",
                "Remind the assignees of tasks nobody has claimed, then tell their leads, as \
                 each task says, every minute.",
            )
            .per_company(),
            ScheduleSpec::new(
                "tasks.repeat",
                "task_template.run_due",
                "* * * * *",
                "Start the task templates whose repeat is due, every minute.",
            )
            .per_company(),
        ]
    }

    fn events(&self) -> Vec<EventSpec> {
        vec![
            EventSpec::new(
                "tasks.escalated",
                "A task nobody has claimed waited long enough to remind its assignee (level \
                 `remind`) or to tell its lead (level `lead`). One event per person to tell, \
                 each of whom may read the task's record. Escalation stops once the task is \
                 claimed.",
            )
            .payload::<escalate::Escalated>()
            .emitted_by(&["task.escalate_due"]),
        ]
    }
}

// ------------------------------------------------------------------ model

/// Who a task goes to. Crews and shifts are kept by another module, asked
/// through its query commands by name (see `people`), so that this
/// module never reads its tables; without that module, a task for one is
/// refused.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Assignee {
    /// One person.
    User {
        /// The user.
        user_id: Uuid,
    },
    /// Whoever holds the role in the task's company (or for all
    /// companies). A role held only in another company never reaches the
    /// task.
    Role {
        /// The role.
        role_id: Uuid,
        /// The task's company, when given: no other is accepted.
        company_id: Option<Uuid>,
    },
    /// Whoever is a member of the crew (of the task's company) when they
    /// act on it. Needs a module that keeps crews (`workforce.members`).
    Crew {
        /// The crew.
        crew_id: Uuid,
    },
    /// Whoever is on the shift (of the task's company) when they act on
    /// it: assigned to it themselves or through their crew, the shift
    /// running at that moment. Needs a module that keeps shifts
    /// (`workforce.on_shift`).
    Shift {
        /// The shift.
        shift_id: Uuid,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
    Urgent,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
            Priority::Urgent => "urgent",
        }
    }
}

/// The states a task is in while work on it can still happen.
pub(crate) const LIVE: &[&str] = &["open", "claimed", "blocked"];

/// A task as the commands return it.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Task {
    pub id: Uuid,
    pub company_id: Uuid,
    pub title: String,
    pub instructions: Option<String>,
    /// The entity or document type of the record it is about.
    pub resource: Option<String>,
    /// The record it is about.
    pub record_id: Option<Uuid>,
    pub assignee_id: Option<Uuid>,
    /// Whoever holds this role in the task's company.
    pub assignee_role_id: Option<Uuid>,
    /// Whoever is a member of this crew.
    pub assignee_crew_id: Option<Uuid>,
    /// Whoever is on this shift when they act.
    pub assignee_shift_id: Option<Uuid>,
    pub claimed_by: Option<Uuid>,
    pub claimed_at: Option<chrono::DateTime<Utc>>,
    /// open, claimed, done, blocked, declined or cancelled.
    pub state: String,
    /// low, normal, high or urgent.
    pub priority: String,
    pub due_at: Option<chrono::DateTime<Utc>>,
    pub snoozed_until: Option<chrono::DateTime<Utc>>,
    /// The command whose run closes the task.
    pub close_command: Option<String>,
    /// The state of the record that closes the task.
    pub close_state: Option<String>,
    /// What completing it takes.
    pub requires: Option<Value>,
    /// What it was completed with.
    pub result: Option<Value>,
    pub requires_person: bool,
    pub remind_after_minutes: Option<i32>,
    pub escalate_after_minutes: Option<i32>,
    pub lead_id: Option<Uuid>,
    pub lead_role_id: Option<Uuid>,
    pub reminded_at: Option<chrono::DateTime<Utc>>,
    pub escalated_at: Option<chrono::DateTime<Utc>>,
    pub opened_at: chrono::DateTime<Utc>,
    pub template_id: Option<Uuid>,
    /// The checklist run it belongs to.
    pub run_id: Option<Uuid>,
    pub position: Option<i32>,
    /// Blocked until this task of its checklist is done.
    pub waiting_on: Option<Uuid>,
    /// Why it is blocked or declined.
    pub reason: Option<String>,
    pub done_by: Option<Uuid>,
    pub done_at: Option<chrono::DateTime<Utc>>,
    /// The event that closed it, when the work happened elsewhere.
    pub satisfied_by_event: Option<Uuid>,
    pub created_by: Uuid,
    pub created_at: chrono::DateTime<Utc>,
    pub updated_at: chrono::DateTime<Utc>,
    /// The items of its checklist.
    #[sqlx(skip)]
    pub steps: Vec<Step>,
}

/// One item of a task's checklist.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Step {
    pub id: Uuid,
    pub position: i32,
    pub title: String,
    pub done_by: Option<Uuid>,
    pub done_at: Option<chrono::DateTime<Utc>>,
}

pub(crate) async fn load(
    conn: &mut erpcraft_kernel::PgConnection,
    id: Uuid,
    lock: bool,
) -> Result<Option<Task>> {
    let sql = if lock {
        "SELECT * FROM task WHERE id = $1 FOR UPDATE"
    } else {
        "SELECT * FROM task WHERE id = $1"
    };
    let Some(mut task): Option<Task> = sqlx::query_as(sql)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
    else {
        return Ok(None);
    };
    task.steps = sqlx::query_as(
        "SELECT id, position, title, done_by, done_at FROM task_step
         WHERE task_id = $1 ORDER BY position",
    )
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    Ok(Some(task))
}

/// Note what happened to a task, as the caller.
pub(crate) async fn note(ctx: &mut Ctx<'_>, task: Uuid, kind: &str, detail: Value) -> Result<()> {
    sqlx::query(
        "INSERT INTO task_event (id, task_id, user_id, acting_user_id, kind, detail)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(erpcraft_kernel::new_id())
    .bind(task)
    .bind(ctx.actor.user_id)
    .bind(ctx.actor.acting_user_id())
    .bind(kind)
    .bind(detail)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

// ----------------------------------------------------------------- people

/// The person behind the actor: the person at a device, else the actor.
pub(crate) fn person(actor: &Actor) -> Uuid {
    actor.acting_user_id().unwrap_or(actor.user_id)
}

/// Whether `user` holds `role` in `company` (or for all companies).
pub(crate) async fn holds(
    conn: &mut erpcraft_kernel::PgConnection,
    user: Uuid,
    role: Uuid,
    company: Uuid,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM role_assignment
                        WHERE user_id = $1 AND role_id = $2
                          AND (company_id IS NULL OR company_id = $3))",
    )
    .bind(user)
    .bind(role)
    .bind(company)
    .fetch_one(&mut *conn)
    .await?)
}

/// The most people a role hands a task's news to.
const MAX_HOLDERS: i64 = 200;

/// The active users who hold `role` in `company`.
pub(crate) async fn holders(
    conn: &mut erpcraft_kernel::PgConnection,
    role: Uuid,
    company: Uuid,
) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT ra.user_id FROM role_assignment ra
         JOIN app_user u ON u.id = ra.user_id
         WHERE ra.role_id = $1 AND (ra.company_id IS NULL OR ra.company_id = $2) AND u.active
         ORDER BY ra.user_id LIMIT $3",
    )
    .bind(role)
    .bind(company)
    .bind(MAX_HOLDERS)
    .fetch_all(&mut *conn)
    .await?)
}

/// Whether the role exists.
pub(crate) async fn role_exists(
    conn: &mut erpcraft_kernel::PgConnection,
    role: Uuid,
) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM role WHERE id = $1)")
            .bind(role)
            .fetch_one(&mut *conn)
            .await?,
    )
}

/// Whether the actor has some standing in `company`: an administrator,
/// or a grant for it or for all companies. A device acting for a person
/// needs both to have it.
pub(crate) fn standing(actor: &Actor, company: Uuid) -> bool {
    let one = |a: &Actor| {
        a.is_admin
            || a.grants
                .iter()
                .any(|g| g.company_id.is_none_or(|c| c == company))
    };
    one(actor) && actor.acting.as_deref().is_none_or(one)
}

/// Whether the person behind the actor is the task's to work on: they
/// have standing in its company, and are its assignee, a holder of its
/// role there, or whoever claimed it.
pub(crate) async fn eligible(ctx: &mut Ctx<'_>, task: &Task) -> Result<bool> {
    if !standing(ctx.actor, task.company_id) {
        return Ok(false);
    }
    let me = person(ctx.actor);
    if task.claimed_by == Some(me) || task.assignee_id == Some(me) {
        return Ok(true);
    }
    if let Some(crew) = task.assignee_crew_id {
        return people::in_crew(ctx, task.company_id, crew, me).await;
    }
    if let Some(shift) = task.assignee_shift_id {
        return people::on_shift(ctx, task.company_id, shift, me).await;
    }
    match task.assignee_role_id {
        Some(role) => holds(ctx.conn, me, role, task.company_id).await,
        None => Ok(false),
    }
}

/// Whether the actor may see the task: they may read its record, and it
/// is theirs (they work on it, made it, or lead it) and they still have
/// standing in its company, or they read or manage the company's tasks.
/// Anything else answers as a task that does not exist.
pub(crate) async fn sees(ctx: &mut Ctx<'_>, task: &Task) -> Result<bool> {
    if let (Some(resource), Some(record)) = (&task.resource, task.record_id) {
        let pairs = [(resource.clone(), record)];
        if readable(ctx.kernel, ctx.actor, &pairs).await?.is_empty() {
            return Ok(false);
        }
    }
    let actor = ctx.actor;
    if actor.is_full_admin()
        || actor.can(READ, task.company_id)
        || actor.can(MANAGE, task.company_id)
    {
        return Ok(true);
    }
    if !standing(actor, task.company_id) {
        return Ok(false);
    }
    let me = person(actor);
    let mine = [task.created_by, task.assignee_id.unwrap_or_default()]
        .iter()
        .chain(task.claimed_by.iter())
        .chain(task.lead_id.iter())
        .chain(task.done_by.iter())
        .any(|id| actor.parties().any(|p| p == *id) || *id == me);
    if mine {
        return Ok(true);
    }
    // A crew or shift task whose crews and shifts cannot be asked about
    // is nobody's to work on; `visible` says why to whoever acts on it.
    match eligible(ctx, task).await {
        Ok(true) => return Ok(true),
        Ok(false) | Err(Error::Conflict(..)) => {}
        Err(e) => return Err(e),
    }
    match task.lead_role_id {
        Some(role) => holds(ctx.conn, me, role, task.company_id).await,
        None => Ok(false),
    }
}

/// The task, if the actor may see it; else not found.
pub(crate) async fn visible(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<Task> {
    let task = load(ctx.conn, id, lock)
        .await?
        .ok_or_else(|| Error::not_found("task"))?;
    if !sees(ctx, &task).await? {
        // A crew or shift task, while the module that keeps them is gone
        // or off for its company: whoever could otherwise see it (standing
        // in its company, and its record readable) hears why.
        if (task.assignee_crew_id.is_some() || task.assignee_shift_id.is_some())
            && standing(ctx.actor, task.company_id)
        {
            let record_read = match (&task.resource, task.record_id) {
                (Some(resource), Some(record)) => {
                    !readable(ctx.kernel, ctx.actor, &[(resource.clone(), record)])
                        .await?
                        .is_empty()
                }
                _ => true,
            };
            if record_read {
                people::require(ctx, task.company_id, None).await?;
            }
        }
        return Err(Error::not_found("task"));
    }
    Ok(task)
}

// ---------------------------------------------------------------- records

/// Of these records, `(resource, id)`, those `actor` may read, by the
/// same rules as reading them (company, row rules, a device's and its
/// person's both). A resource that is neither an entity nor a document
/// type has no record anyone reads.
pub(crate) async fn readable(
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

/// Whether `user`, as they would sign in, may read the record. A user who
/// cannot act (inactive) reads nothing.
pub(crate) async fn user_reads(
    kernel: &Kernel,
    user: Uuid,
    record: Option<(&str, Uuid)>,
    company: Uuid,
) -> Result<bool> {
    let Ok(actor) = load_actor(kernel.pool(), user, None).await else {
        return Ok(false);
    };
    match record {
        Some((resource, id)) => Ok(!readable(kernel, &actor, &[(resource.to_owned(), id)])
            .await?
            .is_empty()),
        // A task about no record: they must have some standing in its
        // company.
        None => Ok(actor.is_full_admin()
            || actor
                .grants
                .iter()
                .any(|g| g.company_id.is_none_or(|c| c == company))),
    }
}

/// The record a task or template is about, as the caller reads it, with
/// its company. One the caller may not read is not found, as one that
/// does not exist.
pub(crate) async fn about(ctx: &mut Ctx<'_>, resource: &str, id: Uuid) -> Result<Option<Uuid>> {
    let registry = ctx.kernel.registry();
    let hidden = |error: Error| match error {
        Error::Forbidden(_) | Error::NotFound(_) => Error::not_found(resource),
        other => other,
    };
    if let Ok(meta) = registry.entity(resource) {
        let field = meta.company_field.clone();
        let record = erpcraft_kernel::entity::get(ctx, resource, id)
            .await
            .map_err(hidden)?;
        return Ok(field.and_then(|f| record[f.as_str()].as_str().and_then(|c| c.parse().ok())));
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

/// Text of at most `max` characters without control characters but line
/// breaks; nothing for empty text.
pub(crate) fn clean(text: Option<String>, max: usize) -> Option<String> {
    text.map(|t| {
        t.chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(max)
            .collect::<String>()
            .trim()
            .to_owned()
    })
    .filter(|t| !t.is_empty())
}

pub(crate) fn json_of<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(json!(null))
}
