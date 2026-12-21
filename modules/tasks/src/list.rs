//! Lists of tasks: `task.list` for a record, a company or oneself, and
//! `task.my_list`, one list of what waits for the caller: their tasks,
//! the approvals they may decide and the queue items they may read.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{LIVE, MANAGE, READ, Task, people, person, readable, sees, standing};

/// The most rows a list reads at once before it checks who may see them.
const SCAN: i64 = 500;
/// The most rows `task.list` reads in all, for one page.
const MAX_SCAN: usize = 10_000;
const MAX_LIMIT: i64 = 500;
/// The most rows `task.my_list` reads: the caller's own live tasks.
const MY_SCAN: i64 = 2000;

/// Which companies' tasks the actor may see, as the database is asked:
/// every task (an administrator), every task of `wide` (task:read or
/// task:manage there), or their own tasks of `standing` (a company they
/// still have some standing in). The rest of [`sees`] (the record, row
/// rules) is checked row by row after.
struct Reach {
    all: bool,
    wide: Vec<Uuid>,
    standing: Vec<Uuid>,
    parties: Vec<Uuid>,
}

async fn reach(ctx: &mut Ctx<'_>, company: Option<Uuid>) -> Result<Reach> {
    let actor = ctx.actor;
    let parties = actor.parties().collect();
    if actor.is_full_admin() {
        return Ok(Reach {
            all: true,
            wide: vec![],
            standing: vec![],
            parties,
        });
    }
    let companies: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM company WHERE $1::uuid IS NULL OR id = $1")
            .bind(company)
            .fetch_all(&mut *ctx.conn)
            .await?;
    let standing: Vec<Uuid> = companies
        .into_iter()
        .filter(|c| standing(actor, *c))
        .collect();
    let wide = standing
        .iter()
        .copied()
        .filter(|c| actor.can(READ, *c) || actor.can(MANAGE, *c))
        .collect();
    Ok(Reach {
        all: false,
        wide,
        standing,
        parties,
    })
}

/// Of `rows`, in their order, those the caller may see; at most `limit`.
async fn visible_tasks(ctx: &mut Ctx<'_>, rows: Vec<Task>, limit: i64) -> Result<Vec<Task>> {
    // The records first, all at once; then whether each is the caller's.
    let records: Vec<(String, Uuid)> = rows
        .iter()
        .filter_map(|t| t.resource.clone().zip(t.record_id))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let readable = readable(ctx.kernel, ctx.actor, &records).await?;
    let mut shown = vec![];
    for task in rows {
        if let (Some(resource), Some(record)) = (&task.resource, task.record_id)
            && !readable.contains(&(resource.clone(), record))
        {
            continue;
        }
        if sees(ctx, &task).await? {
            shown.push(task);
            if shown.len() as i64 >= limit {
                break;
            }
        }
    }
    Ok(shown)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListInput {
    /// Only this company's tasks.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// Only the tasks about this record: its entity or document type.
    resource: Option<String>,
    /// Only the tasks about this record.
    record_id: Option<Uuid>,
    /// Only tasks in this state; open, claimed and blocked when omitted.
    state: Option<String>,
    /// Only the caller's own: assigned to them, their role, a crew they
    /// are in or a shift they are on now, or claimed by them.
    #[serde(default)]
    mine: bool,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub struct TaskPage {
    items: Vec<Task>,
}

pub struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = TaskPage;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "task.list",
            "Tasks, newest first: about a record, of a company, or the caller's own. Only \
             tasks about records the caller may read, and that are theirs (assigned to them or \
             their role, claimed, made or led by them, in a company they still have standing \
             in) unless they hold task:read or task:manage for the company.",
        )
        .label("Tasks")
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<TaskPage> {
        let states: Vec<String> = match input.state {
            Some(state) => {
                if ![
                    "open",
                    "claimed",
                    "done",
                    "blocked",
                    "declined",
                    "cancelled",
                ]
                .contains(&state.as_str())
                {
                    return Err(Error::field(
                        "state",
                        "must be open, claimed, done, blocked, declined or cancelled",
                    ));
                }
                vec![state]
            }
            None => LIVE.iter().map(|s| s.to_string()).collect(),
        };
        if input.resource.is_some() != input.record_id.is_some() {
            return Err(Error::field(
                "record_id",
                "give resource and record_id together",
            ));
        }
        let me = person(ctx.actor);
        let limit = ctx.actor.page_limit(input.limit, 50, MAX_LIMIT);
        let reach = reach(ctx, input.company_id).await?;
        // The crews the caller is in and the shifts they are on now.
        let (crews, shifts) = people::mine(ctx, input.company_id, me).await?;
        // Pages of rows the actor may see by company and by whose they
        // are, read until the page is full: a row whose record they may
        // not read is left out, and the next ones are read instead.
        let mut items: Vec<Task> = vec![];
        let mut after: Option<(DateTime<Utc>, Uuid)> = None;
        let mut scanned = 0;
        loop {
            let rows: Vec<Task> = sqlx::query_as(&format!(
                "SELECT * FROM task WHERE state = ANY($1)
                 AND ($2::uuid IS NULL OR company_id = $2)
                 AND ($3::text IS NULL OR (resource = $3 AND record_id = $4))
                 AND (NOT $5 OR assignee_id = $6 OR claimed_by = $6
                      OR assignee_crew_id = ANY($13) OR assignee_shift_id = ANY($14)
                      OR EXISTS (SELECT 1 FROM role_assignment ra
                                 WHERE ra.user_id = $6 AND ra.role_id = task.assignee_role_id
                                   AND (ra.company_id IS NULL
                                        OR ra.company_id = task.company_id)))
                 AND ($7 OR company_id = ANY($8)
                      OR (company_id = ANY($9)
                          AND (created_by = ANY($10) OR assignee_id = ANY($10)
                               OR claimed_by = ANY($10) OR lead_id = ANY($10)
                               OR done_by = ANY($10)
                               OR assignee_crew_id = ANY($13) OR assignee_shift_id = ANY($14)
                               OR EXISTS (SELECT 1 FROM role_assignment ra
                                          WHERE ra.user_id = $6
                                            AND ra.role_id IN (task.assignee_role_id,
                                                               task.lead_role_id)
                                            AND (ra.company_id IS NULL
                                                 OR ra.company_id = task.company_id)))))
                 AND ($11::timestamptz IS NULL OR (created_at, id) < ($11, $12))
                 ORDER BY created_at DESC, id DESC LIMIT {SCAN}"
            ))
            .bind(&states)
            .bind(input.company_id)
            .bind(&input.resource)
            .bind(input.record_id)
            .bind(input.mine)
            .bind(me)
            .bind(reach.all)
            .bind(&reach.wide)
            .bind(&reach.standing)
            .bind(&reach.parties)
            .bind(after.map(|(at, _)| at))
            .bind(after.map(|(_, id)| id))
            .bind(&crews)
            .bind(&shifts)
            .fetch_all(&mut *ctx.conn)
            .await?;
            let read = rows.len();
            scanned += read;
            after = rows.last().map(|t| (t.created_at, t.id));
            let room = limit - items.len() as i64;
            items.extend(visible_tasks(ctx, rows, room).await?);
            if items.len() as i64 >= limit || (read as i64) < SCAN || scanned >= MAX_SCAN {
                break;
            }
        }
        Ok(TaskPage { items })
    }
}

// ---------------------------------------------------------------- my list

/// One thing waiting for the caller, whatever it is.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Waiting {
    /// `task`, `approval` or `queue_item`.
    kind: String,
    id: Uuid,
    title: String,
    company_id: Option<Uuid>,
    /// low, normal, high or urgent; for an approval, high; for a queue
    /// item, from its severity.
    priority: String,
    due_at: Option<DateTime<Utc>>,
    /// The task's state; pending for an approval; open for a queue item.
    state: String,
    /// The record it is about, when it says.
    resource: Option<String>,
    record_id: Option<Uuid>,
    /// The commands that act on it: claim and complete a task, approve or
    /// reject a request, the suggestions of a queue item.
    commands: Vec<String>,
    since: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema)]
pub struct MyListOutput {
    /// Most pressing first: by priority, then by when it is due, then
    /// oldest first.
    items: Vec<Waiting>,
    /// How many of each kind, shown here.
    counts: Counts,
}

#[derive(Serialize, JsonSchema, Default)]
pub struct Counts {
    tasks: usize,
    approvals: usize,
    queue_items: usize,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MyListInput {
    /// Only what concerns this company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// At most so many of each kind; 50 when omitted, at most 200.
    limit: Option<i64>,
}

pub struct MyList;

#[async_trait]
impl Command for MyList {
    type Input = MyListInput;
    type Output = MyListOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "task.my_list",
            "Everything waiting for the caller, in one list: their tasks (assigned to them or \
             their role, a crew they are in or a shift they are on now, or claimed by them; \
             not snoozed), the approval requests they may \
             decide, and the open items of the queues they may read (failed imports, \
             unmatched messages and the like). Each source is read through its own command \
             as the caller, so each shows only what the caller may see.",
        )
        .label("My work")
        .resource("task")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: MyListInput) -> Result<MyListOutput> {
        let limit = input.limit.unwrap_or(50).clamp(1, 200);
        let me = person(ctx.actor);
        let reach = reach(ctx, input.company_id).await?;
        let (crews, shifts) = people::mine(ctx, input.company_id, me).await?;
        let rows: Vec<Task> = sqlx::query_as(&format!(
            "SELECT * FROM task WHERE state = ANY($1)
             AND ($2::uuid IS NULL OR company_id = $2)
             AND ($4 OR company_id = ANY($5))
             AND (snoozed_until IS NULL OR snoozed_until <= now())
             AND (claimed_by = $3
                  OR (claimed_by IS NULL
                      AND (assignee_id = $3
                           OR assignee_crew_id = ANY($6) OR assignee_shift_id = ANY($7)
                           OR EXISTS (SELECT 1 FROM role_assignment ra
                                      WHERE ra.user_id = $3 AND ra.role_id = task.assignee_role_id
                                        AND (ra.company_id IS NULL
                                             OR ra.company_id = task.company_id)))))
             ORDER BY created_at, id LIMIT {MY_SCAN}"
        ))
        .bind(LIVE)
        .bind(input.company_id)
        .bind(me)
        .bind(reach.all)
        .bind(&reach.standing)
        .bind(&crews)
        .bind(&shifts)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let tasks = visible_tasks(ctx, rows, limit).await?;
        let mut counts = Counts::default();
        let mut items: Vec<Waiting> = tasks
            .into_iter()
            .map(|task| {
                counts.tasks += 1;
                let commands = match task.state.as_str() {
                    "open" => vec!["task.claim", "task.complete", "task.decline"],
                    "claimed" => vec!["task.complete", "task.release", "task.block"],
                    _ => vec!["task.unblock"],
                };
                Waiting {
                    kind: "task".into(),
                    id: task.id,
                    title: task.title,
                    company_id: Some(task.company_id),
                    priority: task.priority,
                    due_at: task.due_at,
                    state: task.state,
                    resource: task.resource,
                    record_id: task.record_id,
                    commands: commands.into_iter().map(Into::into).collect(),
                    since: Some(task.opened_at),
                }
            })
            .collect();

        // Approvals the caller may decide, as approval.list shows them.
        if let Some(page) = through(
            ctx,
            "approval.list",
            json!({ "scope": "to_approve", "limit": limit }),
        )
        .await
        {
            for request in page["items"].as_array().into_iter().flatten() {
                let company = uuid(&request["company_id"]);
                if input.company_id.is_some() && company != input.company_id {
                    continue;
                }
                let Some(id) = uuid(&request["id"]) else {
                    continue;
                };
                counts.approvals += 1;
                let title = request["message"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "Approve {}",
                            request["command"].as_str().unwrap_or_default()
                        )
                    });
                items.push(Waiting {
                    kind: "approval".into(),
                    id,
                    title,
                    company_id: company,
                    priority: "high".into(),
                    due_at: date(&request["expires_at"]),
                    state: "pending".into(),
                    resource: None,
                    record_id: None,
                    commands: vec!["approval.approve".into(), "approval.reject".into()],
                    since: date(&request["requested_at"]),
                });
            }
        }

        // Open queue items the caller may read, as queue.list shows them.
        let mut asked = json!({ "limit": limit });
        if let Some(company) = input.company_id {
            asked["company_id"] = json!(company);
        }
        if let Some(page) = through(ctx, "queue.list", asked).await {
            for item in page["items"].as_array().into_iter().flatten() {
                let Some(id) = uuid(&item["id"]) else {
                    continue;
                };
                // Taken by someone else: theirs to look at.
                if uuid(&item["assigned_to"]).is_some_and(|by| by != me) {
                    continue;
                }
                counts.queue_items += 1;
                let priority = match item["severity"].as_str() {
                    Some("error") => "high",
                    Some("warning") => "normal",
                    _ => "low",
                };
                let mut commands = vec!["queue.assign".to_owned(), "queue.dismiss".to_owned()];
                commands.extend(
                    item["resolve"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s["command"].as_str().map(str::to_owned)),
                );
                items.push(Waiting {
                    kind: "queue_item".into(),
                    id,
                    title: item["title"].as_str().unwrap_or_default().to_owned(),
                    company_id: uuid(&item["company_id"]),
                    priority: priority.into(),
                    due_at: None,
                    state: "open".into(),
                    resource: item["subject_resource"].as_str().map(str::to_owned),
                    record_id: uuid(&item["subject_id"]),
                    commands,
                    since: date(&item["opened_at"]),
                });
            }
        }

        let rank = |p: &str| match p {
            "urgent" => 0,
            "high" => 1,
            "normal" => 2,
            _ => 3,
        };
        items.sort_by(|a, b| {
            rank(&a.priority)
                .cmp(&rank(&b.priority))
                .then_with(|| match (a.due_at, b.due_at) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => std::cmp::Ordering::Equal,
                })
                .then_with(|| a.since.cmp(&b.since))
        });
        Ok(MyListOutput { items, counts })
    }
}

/// What a kernel query command answers the caller; nothing when the
/// caller may not run it (a client policy, a missing permission).
async fn through(ctx: &Ctx<'_>, command: &str, input: Value) -> Option<Value> {
    if !ctx.actor.may_run(command) {
        return None;
    }
    match execute(
        ctx.kernel,
        ctx.actor,
        command,
        input,
        Options {
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
    {
        Ok(output) => Some(output),
        Err(Error::Internal(error)) => {
            tracing::warn!(command, %error, "a source of the task list failed");
            None
        }
        Err(_) => None,
    }
}

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|v| Uuid::parse_str(v).ok())
}

fn date(value: &Value) -> Option<DateTime<Utc>> {
    value.as_str().and_then(|v| v.parse().ok())
}
