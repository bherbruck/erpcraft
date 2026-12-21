//! Wires: "when this event happens, run that command", stored in the
//! database and edited by a person or an agent without a rebuild.
//!
//! A wire is a row of `wire`. It names an outbox topic (a command's name,
//! or an event a module publishes; see [`crate::events`]), an optional
//! condition over the event, a mapping from the event to the input of the
//! command it runs, and the user it runs as (usually a service principal).
//! It is how two modules of the silo zone work together without either
//! naming the other.
//!
//! How a wire runs:
//!
//! - **After commit, from the outbox.** The kernel's subscriber `wires`
//!   is handed every event. For each active wire on its topic (and of its
//!   company, for a wire that names one) whose condition holds, it runs
//!   the command through [`command::execute_with`] as the wire's user,
//!   capped by the scopes of the credential that set the wire up, with the
//!   origin `wire:<id>`.
//! - **Only on what its user may see.** A wire runs for an event only if
//!   its user may read at least one record the event touched (by the
//!   rules of a live update, [`crate::live::visible`]), or, for an event
//!   that touched no such record, could have run the command that wrote
//!   it. Otherwise the event leaves no trace: `wire:manage` is not a way
//!   to read every event.
//! - **Once per event.** A run is a row of `wire_run`, unique per wire and
//!   event, claimed by the worker that runs it for a while ([`CLAIM`]): a
//!   second server, or a second subscriber, finds the claim and passes. No
//!   transaction stays open while the command runs. A claim that runs out
//!   is taken over, and the command runs with the idempotency key
//!   `wire:<id>:<event>`, so a crash between the command's commit and the
//!   run's replays the stored result instead of running it twice.
//! - **Retries.** A run that fails for a passing reason (an internal error,
//!   a concurrent change) is `retrying`: the outbox hands the event over
//!   again with its growing delay, up to [`MAX_ATTEMPTS`]. A run that fails
//!   for a reason that will not pass by itself (a refusal, a missing
//!   right, a mapping that does not fit) is `failed` at once and opens an
//!   item in the queue `kernel.wires`; `wire.retry` runs it again once the
//!   cause is put right, and closes the item when it succeeds.
//! - **No loops.** A command a wire ran publishes its event with a `cause`
//!   that lists every wire in the chain and the change that started it. A
//!   subscriber's commands carry the cause of the event it handles on
//!   ([`crate::command::with_cause`]), and so does a command approved
//!   later. A wire already in the chain is not run again for it, no chain
//!   grows beyond [`MAX_CHAIN`], one event sets off at most [`MAX_FANOUT`]
//!   wires, and one change at most [`MAX_RUNS_PER_ROOT`] runs in all:
//!   such a run is recorded as `refused`. A wire does not run the wire or
//!   schedule commands.
//! - **Not through a device's person.** A device acting for a person sets
//!   up, changes, tests and retries no wire: a run acts as one user alone.
//! - **Who reads the runs.** `wire.runs` shows a run's event, input and
//!   error to a manager of wires, and to a reader who may see the event;
//!   others get its metadata (`withheld`).
//! - **Modules turned off.** A wire whose command belongs to a silo-zone
//!   module turned off for the event's company is `skipped` for it.
//!
//! The condition and the mapping's expressions are CEL over `event`, as
//! policy rules are (see [`crate::expression::Expression`]): the event's
//! payload with its `id`, `topic` and `company_id`, so `event.input.x`,
//! `event.output.id`, `event.payload.x` for a module's event.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use erpcraft_rules::Expression;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::command::{self, Command, CommandSpec, Ctx, DynCommand, Options, Origin, command};
use crate::entity::{Page, like_pattern};
use crate::outbox::{Event, Subscriber};
use crate::queue::{self, Closed, Finding, NewItem, QueueMeta, Severity, Suggestion};
use crate::scheduler::{may_run_as, no_acting, stored_scopes};
use crate::{Actor, Kernel, PgConnection, authz, events, live, zone};

/// The permission to create, change, delete, test and retry wires, for
/// all companies.
pub const MANAGE: &str = "wire:manage";
/// The permission to see wires and their runs, for all companies.
pub const READ: &str = "wire:read";
/// The longest chain of wires one event may start: a command run by the
/// eighth wire in a row sets off no further wire.
pub const MAX_CHAIN: usize = 8;
/// The most wire runs one change sets off in all, through every chain of
/// wires and subscribers it starts: a run beyond is `refused`.
pub const MAX_RUNS_PER_ROOT: usize = 50;
/// The most wires one event sets off; those beyond, by code, are
/// `refused` for it.
pub const MAX_FANOUT: usize = 20;
/// How long a worker's claim on a run holds before another may take the
/// run over.
const CLAIM: std::time::Duration = std::time::Duration::from_secs(300);
/// How often a run that fails for a passing reason is tried before it
/// counts as failed.
pub const MAX_ATTEMPTS: i32 = 5;
/// The queue failed runs open items in.
pub const QUEUE: &str = "kernel.wires";
/// The name of the subscriber that runs wires.
pub const SUBSCRIBER: &str = "wires";
/// The names an expression of a wire may refer to.
const NAMES: [&str; 1] = ["event"];
const MAX_LIMIT: i64 = 500;
const MAX_MAPPING: usize = 100;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Create),
        command(Update),
        command(Delete),
        command(List),
        command(Get),
        command(Runs),
        command(Retry),
        command(Test),
    ]
}

pub(crate) fn queues() -> Vec<QueueMeta> {
    vec![QueueMeta::new(
        QUEUE,
        "Failed wires",
        "Wire runs that failed for a reason that does not pass by itself: put the cause right \
         (the user's rights, the wire's mapping, the record it needs), then retry the run.",
        READ,
        MANAGE,
    )]
}

pub(crate) fn subscribers() -> Vec<Arc<dyn Subscriber>> {
    vec![Arc::new(Wires)]
}

// ---------------------------------------------------------------- mapping

/// Where one field of the command's input comes from: exactly one of
/// `from` and `expr`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Source {
    /// A field of the event, by its path, copied as it is (an object, a
    /// list, an exact decimal): `output.id`, `input.data.code`,
    /// `payload.lines.0.qty`. A leading `event.` may be written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// An expression over `event`, as a policy rule's condition is
    /// written: `event.input.code + '-copy'`. Numbers are worked out as
    /// floating point, so copy an amount with `from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expr: Option<String>,
}

/// A wire's mapping: a field of the command's input, by its path
/// (`data.code`), to where its value comes from.
pub type Mapping = BTreeMap<String, Source>;

fn well_formed_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .split('.')
            .all(|segment| !segment.is_empty() && !segment.contains(char::is_whitespace))
}

/// Check a mapping as it is saved, with its expressions parsed as sent.
pub fn check_mapping(mapping: &Mapping) -> Result<()> {
    if mapping.len() > MAX_MAPPING {
        return Err(Error::field(
            "mapping",
            format!("has {} fields; at most {MAX_MAPPING}", mapping.len()),
        ));
    }
    for (target, source) in mapping {
        if !well_formed_path(target) {
            return Err(Error::field(
                "mapping",
                format!("'{target}' is not a field path such as data.code"),
            ));
        }
        match (&source.from, &source.expr) {
            (Some(path), None) => {
                if !well_formed_path(path) {
                    return Err(Error::field(
                        "mapping",
                        format!("{target}: '{path}' is not a field path such as output.id"),
                    ));
                }
            }
            (None, Some(expr)) => {
                Expression::parse(expr, &NAMES)
                    .map_err(|e| Error::field("mapping", format!("{target}: {e}")))?;
            }
            _ => {
                return Err(Error::field(
                    "mapping",
                    format!("{target}: give exactly one of `from` and `expr`"),
                ));
            }
        }
    }
    Ok(())
}

/// The value at a path of the event (`output.id`, `lines.0.qty`).
fn lookup<'a>(view: &'a Value, path: &str) -> Option<&'a Value> {
    let path = path.strip_prefix("event.").unwrap_or(path);
    let mut value = view;
    for segment in path.split('.') {
        value = match value {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(value)
}

/// Put `value` at a path of `target`, making the objects on the way.
fn place(target: &mut Map<String, Value>, path: &str, value: Value) -> Result<()> {
    let mut segments: Vec<&str> = path.split('.').collect();
    let last = segments.pop().unwrap_or_default();
    let mut object = target;
    for segment in segments {
        let next = object
            .entry(segment.to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        object = next.as_object_mut().ok_or_else(|| {
            Error::validation(format!(
                "mapping of '{path}': '{segment}' of the input is not an object"
            ))
        })?;
    }
    object.insert(last.to_owned(), value);
    Ok(())
}

/// A whole number an expression worked out as floating point, as an
/// integer again, so that a command taking an integer takes it.
fn whole(value: Value) -> Value {
    match &value {
        Value::Number(n) if n.is_f64() => match n.as_f64() {
            Some(f) if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 => {
                Value::from(f as i64)
            }
            _ => value,
        },
        Value::Array(items) => Value::Array(items.iter().cloned().map(whole).collect()),
        _ => value,
    }
}

/// The command's input: the wire's fixed input with the mapping applied to
/// the event.
pub fn apply_mapping(base: &Map<String, Value>, mapping: &Mapping, view: &Value) -> Result<Value> {
    let mut input = base.clone();
    let variables = json!({ "event": view });
    for (target, source) in mapping {
        let value = match (&source.from, &source.expr) {
            (Some(path), _) => lookup(view, path).cloned().ok_or_else(|| {
                Error::validation(format!("mapping of '{target}': the event has no '{path}'"))
            })?,
            (None, Some(expr)) => whole(
                Expression::parse_stored(expr, &NAMES)?
                    .evaluate(&variables)
                    .map_err(|e| Error::validation(format!("mapping of '{target}': {e}")))?,
            ),
            (None, None) => {
                return Err(Error::validation(format!(
                    "mapping of '{target}' names no source"
                )));
            }
        };
        place(&mut input, target, value)?;
    }
    Ok(Value::Object(input))
}

/// Whether a wire's condition holds for the event.
pub fn condition_holds(condition: &str, view: &Value) -> Result<bool> {
    Expression::parse_stored(condition, &NAMES)?.is_true(&json!({ "event": view }))
}

/// An event as a wire sees it: its payload, with its `id`, `topic` and
/// `company_id`.
pub fn event_view(id: Uuid, topic: &str, payload: &Value) -> Value {
    let mut view = payload.as_object().cloned().unwrap_or_default();
    view.insert("id".into(), json!(id));
    view.insert("topic".into(), json!(topic));
    view.insert("company_id".into(), json!(events::company_of(payload)));
    Value::Object(view)
}

/// The idempotency key a wire's command runs with for one event.
pub fn idempotency_key(wire: Uuid, event: Uuid) -> String {
    format!("wire:{wire}:{event}")
}

// ----------------------------------------------------------------- runner

/// What a run came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Approval,
    Retrying,
    Failed,
    Refused,
    Skipped,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Approval => "approval",
            Status::Retrying => "retrying",
            Status::Failed => "failed",
            Status::Refused => "refused",
            Status::Skipped => "skipped",
        }
    }
}

struct Attempt {
    status: Status,
    input: Option<Value>,
    error: Option<String>,
    note: Option<Value>,
}

impl Attempt {
    fn with(status: Status, error: impl Into<String>) -> Attempt {
        Attempt {
            status,
            input: None,
            error: Some(error.into()),
            note: None,
        }
    }
}

/// A wire as the runner reads it.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Stored {
    id: Uuid,
    code: String,
    company_id: Option<Uuid>,
    topic: String,
    condition: Option<String>,
    command: String,
    input: Value,
    mapping: Value,
    run_as: Uuid,
    scopes: Option<Value>,
    active: bool,
}

const STORED: &str = "SELECT id, code, company_id, topic, condition, command, input, mapping,
        run_as, scopes, active FROM wire";

impl Stored {
    fn mapping(&self) -> Result<Mapping> {
        serde_json::from_value(self.mapping.clone()).map_err(Error::internal)
    }

    /// The scopes that cap its runs; failing closed.
    fn scopes(&self) -> Result<Option<Vec<String>>> {
        stored_scopes(&self.scopes)
    }
}

/// The kernel's subscriber that runs wires.
struct Wires;

#[async_trait]
impl Subscriber for Wires {
    fn name(&self) -> &'static str {
        SUBSCRIBER
    }

    fn wants(&self, _topic: &str) -> bool {
        true
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        handle_event(kernel, event).await
    }
}

/// An event as the runner reads it once for all its wires.
struct Happening {
    id: Uuid,
    view: Value,
    company: Option<Uuid>,
    chain: Vec<Uuid>,
    root: Uuid,
    /// The records the event's command touched.
    subjects: Vec<(String, Uuid)>,
    /// The command whose run wrote the event.
    command: Option<String>,
    /// The changes some readers may not read: see `crate::changes`.
    restricted: Option<Value>,
}

/// Run every active wire on the event's topic whose condition holds, once
/// each. An error means a run failed for a passing reason and the event is
/// to be handed over again; the runs that are done are not repeated.
/// Safe to call for the same event from several places at once.
pub async fn handle_event(kernel: &Kernel, event: &Event) -> Result<()> {
    // A run waiting to be tried again whose wire was deactivated, or now
    // listens to something else, is not tried again.
    sqlx::query(
        "UPDATE wire_run r SET status = 'skipped', event = NULL, claim = NULL,
             claimed_until = NULL, finished_at = now(),
             error = 'the wire was deactivated or changed before it was tried again'
         WHERE r.event_id = $1 AND r.status = 'retrying'
           AND NOT EXISTS (SELECT 1 FROM wire w WHERE w.id = r.wire_id AND w.active
                           AND w.topic = r.topic)",
    )
    .bind(event.id)
    .execute(kernel.pool())
    .await?;
    let company = events::company_of(&event.payload);
    let wires: Vec<Stored> = sqlx::query_as(&format!(
        "{STORED} WHERE active AND topic = $1 AND (company_id IS NULL OR company_id = $2)
         ORDER BY code"
    ))
    .bind(&event.topic)
    .bind(company)
    .fetch_all(kernel.pool())
    .await?;
    if wires.is_empty() {
        return Ok(());
    }
    let subjects: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT s.resource, s.record_id FROM outbox_event e
         JOIN audit_subject s ON s.audit_id = e.audit_id WHERE e.id = $1",
    )
    .bind(event.id)
    .fetch_all(kernel.pool())
    .await?;
    let command = match event.payload["command"].as_str() {
        Some(command) => Some(command.to_owned()),
        None => {
            sqlx::query_scalar(
                "SELECT a.command FROM outbox_event e JOIN audit_log a ON a.id = e.audit_id
             WHERE e.id = $1",
            )
            .bind(event.id)
            .fetch_optional(kernel.pool())
            .await?
        }
    };
    let restricted = restricted_changes(kernel, event.id).await?;
    let happening = Happening {
        id: event.id,
        view: event_view(event.id, &event.topic, &event.payload),
        company,
        chain: events::chain_of(&event.payload),
        root: events::root_of(event.id, &event.payload),
        subjects,
        command,
        restricted,
    };
    let mut again = None;
    for (n, wire) in wires.iter().enumerate() {
        if let Err(error) = run_once(kernel, wire, &happening, n >= MAX_FANOUT).await {
            tracing::warn!(wire = %wire.code, event = %event.id, %error, "a wire will be tried again");
            again = Some(error);
        }
    }
    again.map_or(Ok(()), Err)
}

/// Whether `actor` may see an event: it may read at least one record the
/// event touched (by the same rules as a live update, see
/// [`crate::live::visible`]); or, for an event that touched no record that
/// can be checked so, it could have run the command that wrote it, in the
/// event's company.
async fn may_see(
    kernel: &Kernel,
    actor: &Actor,
    subjects: &[(String, Uuid)],
    command: Option<&str>,
    company: Option<Uuid>,
) -> Result<bool> {
    let checkable = checkable(kernel, subjects);
    if !checkable.is_empty() {
        let raw = live::Raw {
            id: Uuid::nil(),
            created_at: Utc::now(),
            topic: String::new(),
            subjects: checkable,
        };
        return Ok(
            !live::visible(kernel, actor, &live::Filter::default(), vec![raw])
                .await?
                .is_empty(),
        );
    }
    Ok(could_run(kernel, actor, command, company))
}

/// Of `subjects`, those of an entity or a document type.
fn checkable(kernel: &Kernel, subjects: &[(String, Uuid)]) -> Vec<(String, Uuid)> {
    let registry = kernel.registry();
    subjects
        .iter()
        .filter(|(resource, _)| {
            registry.entity(resource).is_ok()
                || registry.doc_type(resource).is_ok()
                || crate::record_type::is_type_name(resource)
        })
        .cloned()
        .collect()
}

/// Whether `actor` could have run `command` in `company` (for all
/// companies without one). No command known: no.
fn could_run(kernel: &Kernel, actor: &Actor, command: Option<&str>, company: Option<Uuid>) -> bool {
    let Some(name) = command else {
        return false;
    };
    let Ok(entry) = kernel.registry().command(name) else {
        return false;
    };
    actor.may_run(name)
        && match (&entry.meta.permission, company) {
            (None, _) => true,
            (Some(permission), Some(company)) => actor.can(permission, company),
            (Some(permission), None) => actor.can_global(permission),
        }
}

/// The changes of an event kept beside it, of fields only some may read.
async fn restricted_changes(kernel: &Kernel, event: Uuid) -> Result<Option<Value>> {
    Ok(
        sqlx::query_scalar("SELECT restricted_changes FROM outbox_event WHERE id = $1")
            .bind(event)
            .fetch_optional(kernel.pool())
            .await?
            .flatten(),
    )
}

/// Run one wire for one event, unless it ran already.
async fn run_once(
    kernel: &Kernel,
    wire: &Stored,
    happening: &Happening,
    over_fanout: bool,
) -> Result<()> {
    // The changes of fields only some may read join the event as the
    // wire's user may read them (see `crate::changes`); what a run keeps
    // of the event, for `wire.runs`, is the event without them.
    let extended;
    let view = match &happening.restricted {
        None => &happening.view,
        Some(restricted) => {
            let mut own = happening.view.clone();
            if let Ok(scopes) = wire.scopes()
                && let Ok(actor) = authz::load_actor(kernel.pool(), wire.run_as, scopes).await
            {
                crate::changes::for_reader(kernel, &actor, Some(restricted), &mut own).await?;
            }
            extended = own;
            &extended
        }
    };
    // A condition that does not hold leaves no trace: most events are not
    // a wire's business.
    let condition = match &wire.condition {
        Some(condition) => condition_holds(condition, view),
        None => Ok(true),
    };
    if matches!(condition, Ok(false)) {
        return Ok(());
    }

    let actor = match wire.scopes() {
        Ok(scopes) => match authz::load_actor(kernel.pool(), wire.run_as, scopes).await {
            Ok(actor) => Ok(actor),
            Err(Error::Unauthorized) => Err(
                "the user it runs as is inactive, or is a service principal whose owner is \
                 inactive"
                    .to_owned(),
            ),
            Err(error) => return Err(error),
        },
        Err(error) => Err(error.to_string()),
    };
    // A wire runs only on what its user may see: wire:manage is not a
    // window on every event. An event it may not see leaves no trace.
    if let Ok(actor) = &actor
        && !may_see(
            kernel,
            actor,
            &happening.subjects,
            happening.command.as_deref(),
            happening.company,
        )
        .await?
    {
        tracing::debug!(wire = %wire.code, event = %happening.id,
            "a wire's user may not see the event; passed by");
        return Ok(());
    }

    // Claimed, not locked: no transaction stays open while the command
    // runs. A second worker finds the claim and passes; a claim that ran
    // out (a server that stopped) is taken over, and the command's
    // idempotency key keeps it from running twice.
    let claim = new_id();
    let claimed: Option<(Uuid, i32)> = sqlx::query_as(
        "INSERT INTO wire_run (id, wire_id, event_id, topic, company_id, status, chain,
                               root_event_id, subjects, source_command, claim, claimed_until)
         VALUES ($1, $2, $3, $4, $5, 'running', $6, $7, $8, $9, $10,
                 now() + make_interval(secs => $11))
         ON CONFLICT (wire_id, event_id) DO UPDATE
             SET status = 'running', claim = EXCLUDED.claim,
                 claimed_until = EXCLUDED.claimed_until
             WHERE wire_run.status = 'retrying'
                OR (wire_run.status = 'running'
                    AND (wire_run.claimed_until IS NULL OR wire_run.claimed_until < now()))
         RETURNING id, attempts",
    )
    .bind(new_id())
    .bind(wire.id)
    .bind(happening.id)
    .bind(&wire.topic)
    .bind(happening.company)
    .bind(json!(happening.chain))
    .bind(happening.root)
    .bind(json!(happening.subjects))
    .bind(&happening.command)
    .bind(claim)
    .bind(CLAIM.as_secs_f64())
    .fetch_optional(kernel.pool())
    .await?;
    let Some((run_id, attempts)) = claimed else {
        return Ok(());
    };

    let chain = &happening.chain;
    let (opener, attempt) = match &actor {
        Err(why) => (None, Attempt::with(Status::Skipped, why.clone())),
        Ok(actor) => {
            let attempt = if let Err(error) = condition {
                Attempt::with(Status::Failed, format!("the condition: {error}"))
            } else if chain.contains(&wire.id) {
                Attempt::with(
                    Status::Refused,
                    "the wire is already in the chain of events that led here: it would set \
                     itself off again",
                )
            } else if chain.len() >= MAX_CHAIN {
                Attempt::with(
                    Status::Refused,
                    format!(
                        "{} wires in a row led here; a chain of events sets off at most \
                         {MAX_CHAIN}",
                        chain.len()
                    ),
                )
            } else if over_fanout {
                Attempt::with(
                    Status::Refused,
                    format!("one event sets off at most {MAX_FANOUT} wires"),
                )
            } else if runs_of_root(kernel, happening.root, run_id).await? >= MAX_RUNS_PER_ROOT {
                Attempt::with(
                    Status::Refused,
                    format!(
                        "the change that started this chain set off {MAX_RUNS_PER_ROOT} wire \
                         runs already, the most one change sets off"
                    ),
                )
            } else {
                attempt(kernel, actor, wire, happening, view).await
            };
            (Some(actor), attempt)
        }
    };
    let mut tx = kernel.pool().begin().await?;
    let again = record(
        kernel,
        &mut tx,
        opener,
        wire,
        run_id,
        Some(claim),
        attempts,
        attempt,
        &happening.view,
        happening.company,
    )
    .await?;
    tx.commit().await?;
    again.map_or(Ok(()), Err)
}

/// How many other runs the change `root` set off, refused and skipped
/// ones aside.
async fn runs_of_root(kernel: &Kernel, root: Uuid, run_id: Uuid) -> Result<usize> {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM wire_run
         WHERE root_event_id = $1 AND id <> $2 AND status NOT IN ('refused', 'skipped')",
    )
    .bind(root)
    .bind(run_id)
    .fetch_one(kernel.pool())
    .await?;
    Ok(count.max(0) as usize)
}

/// Map the event and run the wire's command as `actor`.
async fn attempt(
    kernel: &Kernel,
    actor: &Actor,
    wire: &Stored,
    happening: &Happening,
    view: &Value,
) -> Attempt {
    let company = happening.company;
    let base = wire.input.as_object().cloned().unwrap_or_default();
    let input = match wire
        .mapping()
        .and_then(|mapping| apply_mapping(&base, &mapping, view))
    {
        Ok(input) => input,
        Err(error) => return Attempt::with(Status::Failed, error.to_string()),
    };
    let registry = kernel.registry();
    let Ok(entry) = registry.command(&wire.command) else {
        return Attempt {
            input: Some(input),
            ..Attempt::with(
                Status::Failed,
                format!("the command '{}' is not installed", wire.command),
            )
        };
    };
    // A silo module turned off for the company passes its events by.
    let module = zone::owner(registry, &entry.meta, &input).to_owned();
    if let Some(company) = company.or_else(|| zone::company_in(&input)) {
        let off = match kernel.pool().acquire().await {
            Ok(mut conn) => zone::is_off(registry, &mut conn, &module, company).await,
            Err(error) => Err(error.into()),
        };
        match off {
            Ok(false) => {}
            Ok(true) => {
                return Attempt {
                    input: Some(input),
                    ..Attempt::with(
                        Status::Skipped,
                        format!("the module '{module}' is turned off for this company"),
                    )
                };
            }
            Err(error) => {
                return Attempt {
                    input: Some(input),
                    ..Attempt::with(Status::Retrying, error.to_string())
                };
            }
        }
    }

    let mut chain = happening.chain.clone();
    chain.push(wire.id);
    let options = Options {
        idempotency_key: Some(idempotency_key(wire.id, happening.id)),
        origin: Origin::Wire {
            id: wire.id,
            event: happening.id,
            chain,
            root: happening.root,
        },
        ..Options::default()
    };
    // Its own task, so that a panic costs this run only.
    let outcome = tokio::spawn({
        let (kernel, actor) = (kernel.clone(), actor.clone());
        let (name, input) = (wire.command.clone(), input.clone());
        async move { command::execute_with(&kernel, &actor, &name, input, options).await }
    })
    .await;
    let mut done = Attempt {
        status: Status::Ok,
        input: Some(input),
        error: None,
        note: None,
    };
    match outcome {
        Ok(Ok(outcome)) if outcome.pending_approval => {
            done.status = Status::Approval;
            done.note = Some(json!({
                "approval_request_id": outcome.output["approval_request"]["id"],
            }));
        }
        Ok(Ok(outcome)) => {
            let mut note = Map::new();
            if let Some(id) = outcome.output.get("id") {
                note.insert("output_id".into(), id.clone());
            }
            if outcome.replayed {
                note.insert("replayed".into(), json!(true));
            }
            if outcome.existing {
                note.insert("existing".into(), json!(true));
            }
            done.note = (!note.is_empty()).then_some(Value::Object(note));
        }
        Ok(Err(error)) => {
            done.status = if passing(&error) {
                Status::Retrying
            } else {
                Status::Failed
            };
            done.error = Some(error.to_string());
        }
        Err(panic) => {
            done.status = Status::Failed;
            done.error = Some(format!("the command panicked: {panic}"));
        }
    }
    done
}

/// Whether an error may pass by itself, so that trying again may work.
fn passing(error: &Error) -> bool {
    matches!(error, Error::Internal(_)) || error.is_retry()
}

/// Write what a run came to, if `claim` (when given) still holds it. A run
/// that keeps failing for a passing reason counts as failed after
/// [`MAX_ATTEMPTS`]; a failed run opens an item in [`QUEUE`] as `opener`,
/// and one that succeeds closes it. Returns the error to hand the event
/// over again with, for a run to try again.
#[allow(clippy::too_many_arguments)]
async fn record(
    kernel: &Kernel,
    conn: &mut PgConnection,
    opener: Option<&Actor>,
    wire: &Stored,
    run_id: Uuid,
    claim: Option<Uuid>,
    attempts: i32,
    attempt: Attempt,
    view: &Value,
    company: Option<Uuid>,
) -> Result<Option<Error>> {
    let attempts = attempts + 1;
    let mut status = attempt.status;
    let mut error = attempt.error;
    if status == Status::Retrying && attempts >= MAX_ATTEMPTS {
        status = Status::Failed;
        error = error.map(|e| format!("{e} (given up after {attempts} attempts)"));
    }
    // The event is kept while the run may be tried again.
    let keep = matches!(status, Status::Retrying | Status::Failed);
    let written = sqlx::query(
        "UPDATE wire_run SET status = $2, attempts = $3, input = COALESCE($4, input),
             event = CASE WHEN $5 THEN $6::jsonb END, error = $7, note = $8,
             claim = NULL, claimed_until = NULL, finished_at = now()
         WHERE id = $1 AND ($9::uuid IS NULL OR claim = $9)",
    )
    .bind(run_id)
    .bind(status.as_str())
    .bind(attempts)
    .bind(&attempt.input)
    .bind(keep)
    .bind(view)
    .bind(&error)
    .bind(&attempt.note)
    .bind(claim)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if written == 0 {
        // Another worker took the run over after this one's claim ran out:
        // it writes what the run came to.
        return Ok(None);
    }
    let key = format!("wire_run:{run_id}");
    if let Some(opener) = opener {
        let mut ctx = Ctx::internal(&mut *conn, opener, kernel, "wire.run");
        match status {
            Status::Failed => {
                let message = error.clone().unwrap_or_else(|| "it failed".into());
                let item = queue::open(
                    &mut ctx,
                    NewItem {
                        queue: QUEUE.into(),
                        key: key.clone(),
                        company_id: company,
                        severity: Severity::Error,
                        title: format!("The wire {} failed on {}", wire.code, wire.topic),
                        findings: vec![Finding {
                            severity: Severity::Error,
                            code: "wire_failed".into(),
                            line: None,
                            message,
                        }],
                        resolve: vec![Suggestion {
                            command: "wire.retry".into(),
                            why: "Run it again once the cause is put right.".into(),
                            input: Some(json!({ "run_id": run_id })),
                        }],
                        subject: Some(("wire".into(), wire.id)),
                        payload_id: None,
                    },
                )
                .await?;
                sqlx::query("UPDATE wire_run SET queue_item_id = $2 WHERE id = $1")
                    .bind(run_id)
                    .bind(item)
                    .execute(&mut *ctx.conn)
                    .await?;
            }
            Status::Ok | Status::Approval => {
                queue::close(&mut ctx, QUEUE, &key, Closed::Resolved, Some("retried")).await?;
            }
            _ => {}
        }
    }
    Ok((status == Status::Retrying)
        .then(|| Error::internal(format!("wire {}: {}", wire.code, error.unwrap_or_default()))))
}

// --------------------------------------------------------------- commands

/// A wire as its managers see it.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Wire {
    pub id: Uuid,
    pub code: String,
    pub description: Option<String>,
    /// Only events of this company set it off; none: any company's.
    pub company_id: Option<Uuid>,
    /// The event it listens to.
    pub topic: String,
    /// What must hold of the event, over `event`.
    pub condition: Option<String>,
    /// The command it runs.
    pub command: String,
    /// The fixed part of the command's input.
    pub input: Value,
    /// Field of the input to `{from}` or `{expr}`.
    pub mapping: Value,
    /// The user it runs as.
    pub run_as: Uuid,
    pub run_as_name: Option<String>,
    pub active: bool,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const VIEW: &str = "SELECT w.id, w.code, w.description, w.company_id, w.topic, w.condition,
        w.command, w.input, w.mapping, w.run_as, u.name AS run_as_name, w.active, w.created_by,
        w.created_at, w.updated_at
     FROM wire w LEFT JOIN app_user u ON u.id = w.run_as";

async fn view(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Wire> {
    sqlx::query_as(&format!("{VIEW} WHERE w.id = $1"))
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("wire"))
}

async fn stored(conn: &mut PgConnection, id: Uuid) -> Result<Stored> {
    sqlx::query_as(&format!("{STORED} WHERE id = $1"))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| Error::not_found("wire"))
}

/// The scopes of the caller's credential, as a wire keeps them.
fn scopes_of(ctx: &Ctx<'_>) -> Option<Value> {
    ctx.actor.scopes.as_ref().map(|scopes| json!(scopes))
}

/// A scoped credential acts only on a wire set up with the same scopes: it
/// must not set off a run with more rights than it has.
async fn same_scopes(ctx: &mut Ctx<'_>, kept: &Option<Value>) -> Result<()> {
    if ctx.actor.scopes.is_some() && *kept != scopes_of(ctx) {
        return Err(Error::forbidden(
            "a scoped token acts only on a wire set up with the same scopes",
        ));
    }
    Ok(())
}

fn valid_code(code: &str) -> bool {
    let mut chars = code.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && (2..=81).contains(&code.len())
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
}

/// What a wire will be, checked before it is written.
struct Draft {
    code: String,
    description: Option<String>,
    company_id: Option<Uuid>,
    topic: String,
    condition: Option<String>,
    command: String,
    input: Map<String, Value>,
    mapping: Mapping,
    run_as: Uuid,
    active: bool,
}

impl Draft {
    async fn check(&mut self, ctx: &mut Ctx<'_>) -> Result<()> {
        self.code = self.code.trim().to_owned();
        if !valid_code(&self.code) {
            return Err(Error::field(
                "code",
                "must have 2 to 81 lower case letters, digits, '_', '.' or '-', starting with \
                 a letter",
            ));
        }
        self.topic = self.topic.trim().to_owned();
        let registry = ctx.kernel.registry();
        if !registry.is_event(&self.topic)
            && !crate::record_type::is_event(&mut *ctx.conn, &self.topic).await?
        {
            return Err(Error::field(
                "topic",
                "must be an event: a command that changes something, or an event a module \
                 publishes (see `events` in meta.describe)",
            ));
        }
        let entry = registry
            .command(&self.command)
            .map_err(|_| Error::field("command", "must be a command"))?;
        let meta = &entry.meta;
        if meta.read_only {
            return Err(Error::field(
                "command",
                "is a query and changes nothing; a wire runs a command that does",
            ));
        }
        if meta.sensitive {
            return Err(Error::field(
                "command",
                "handles secrets, and its input would be kept on the wire",
            ));
        }
        if meta.redact_output {
            return Err(Error::field(
                "command",
                "returns what must not travel further and takes no idempotency key, so a run \
                 could happen twice",
            ));
        }
        if meta.name.starts_with("wire.") || meta.name.starts_with("schedule.") {
            return Err(Error::field(
                "command",
                "a wire does not run the wire or schedule commands: a chain of wires would \
                 start again through them",
            ));
        }
        self.condition = self
            .condition
            .take()
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());
        if let Some(condition) = &self.condition {
            Expression::parse(condition, &NAMES)
                .map_err(|e| Error::field("condition", e.to_string()))?;
        }
        check_mapping(&self.mapping)?;
        let size = Value::Object(self.input.clone()).to_string().len();
        if size > meta.max_input_bytes {
            return Err(Error::field("input", "is larger than the command takes"));
        }
        may_run_as(ctx, self.run_as).await?;
        Ok(())
    }
}

fn duplicate(error: sqlx::Error, code: &str) -> Error {
    match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            Error::duplicate(format!("a wire with the code {code} exists")).with_field("code")
        }
        _ => error.into(),
    }
}

// ----------------------------------------------------------------- create

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    /// Lower case letters, digits and `_ . -`, starting with a letter.
    code: String,
    /// What the wire is for, as shown to people.
    description: Option<String>,
    /// The event it listens to: a command's name such as `entity.create`,
    /// or an event a module publishes (`events` in meta.describe).
    topic: String,
    /// An expression over `event` that must be true for the wire to run:
    /// `event.input.entity == 'warehouse'`. Always runs when omitted.
    condition: Option<String>,
    /// The command it runs. A query, or a command that handles secrets,
    /// cannot be wired.
    command: String,
    /// The fixed part of the command's input; the mapping adds to it.
    input: Option<Map<String, Value>>,
    /// Field of the command's input (a path such as `data.code`) to where
    /// its value comes from: `{"from": "output.id"}` copies a field of the
    /// event, `{"expr": "event.input.code + '-x'"}` works one out.
    #[serde(default)]
    mapping: Mapping,
    /// Only events of this company set it off; any company's when omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The user the command runs as: you, a service principal you own, or
    /// anyone for an administrator.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Uuid,
    /// Runs only while active; active when omitted.
    active: Option<bool>,
}

struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = Wire;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "wire.create",
            "Wire an event to a command: when the event happens (after its change committed), \
             run the command with an input mapped from the event, as a user, through the same \
             checks as any command, with the origin wire:<id>. A condition can narrow which \
             events set it off. Each event runs a wire once; a wire never sets itself off again \
             through the events it causes. Takes wire:manage for all companies.",
        )
        .permission(MANAGE)
        .label("New wire")
        .resource("wire")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<Wire> {
        ctx.actor.require_global(MANAGE)?;
        no_acting(ctx)?;
        let mut draft = Draft {
            code: input.code,
            description: input.description,
            company_id: input.company_id,
            topic: input.topic,
            condition: input.condition,
            command: input.command,
            input: input.input.unwrap_or_default(),
            mapping: input.mapping,
            run_as: input.run_as,
            active: input.active.unwrap_or(true),
        };
        draft.check(ctx).await?;
        let id = new_id();
        sqlx::query(
            "INSERT INTO wire (id, code, description, company_id, topic, condition, command,
                               input, mapping, run_as, scopes, active, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(id)
        .bind(&draft.code)
        .bind(&draft.description)
        .bind(draft.company_id)
        .bind(&draft.topic)
        .bind(&draft.condition)
        .bind(&draft.command)
        .bind(Value::Object(draft.input.clone()))
        .bind(json!(draft.mapping))
        .bind(draft.run_as)
        .bind(scopes_of(ctx))
        .bind(draft.active)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await
        .map_err(|error| duplicate(error, &draft.code))?;
        ctx.touch("wire", id);
        view(ctx, id).await
    }
}

// ----------------------------------------------------------------- update

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    /// The wire.
    id: Uuid,
    /// A new code.
    code: Option<String>,
    /// What the wire is for, as shown to people.
    description: Option<String>,
    /// Another event to listen to.
    topic: Option<String>,
    /// A new condition over `event`; an empty text removes it.
    condition: Option<String>,
    /// Another command to run.
    command: Option<String>,
    /// Replaces the fixed part of the input as a whole.
    input: Option<Map<String, Value>>,
    /// Replaces the mapping as a whole.
    mapping: Option<Mapping>,
    /// Only events of this company set it off.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// Another user to run as: you, a service principal you own, or anyone
    /// for an administrator.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
    /// Runs only while active.
    active: Option<bool>,
}

struct Update;

#[async_trait]
impl Command for Update {
    type Input = UpdateInput;
    type Output = Wire;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "wire.update",
            "Change a wire: what it listens to, its condition, what it runs, how it maps the \
             event, as whom, or whether it is active. A change that makes it run (anything but \
             its description or deactivating it) takes the right to run as its user. Takes \
             wire:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Edit wire")
        .resource("wire")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateInput) -> Result<Wire> {
        ctx.actor.require_global(MANAGE)?;
        no_acting(ctx)?;
        ctx.touch("wire", input.id);
        let old: Stored = sqlx::query_as(&format!("{STORED} WHERE id = $1 FOR UPDATE"))
            .bind(input.id)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .ok_or_else(|| Error::not_found("wire"))?;
        let description: Option<String> =
            sqlx::query_scalar("SELECT description FROM wire WHERE id = $1")
                .bind(input.id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        // Changing what runs, on what or as whom acts with the user's
        // rights; a description or switching it off does not.
        let acts = input.topic.is_some()
            || input.condition.is_some()
            || input.command.is_some()
            || input.input.is_some()
            || input.mapping.is_some()
            || input.company_id.is_some()
            || input.run_as.is_some()
            || input.active == Some(true);
        let mut draft = Draft {
            code: input.code.unwrap_or_else(|| old.code.clone()),
            description: input.description.or(description),
            company_id: input.company_id.or(old.company_id),
            topic: input.topic.unwrap_or_else(|| old.topic.clone()),
            condition: match input.condition {
                Some(condition) => Some(condition),
                None => old.condition.clone(),
            },
            command: input.command.unwrap_or_else(|| old.command.clone()),
            input: match input.input {
                Some(map) => map,
                None => old.input.as_object().cloned().unwrap_or_default(),
            },
            mapping: match input.mapping {
                Some(mapping) => mapping,
                None => old.mapping()?,
            },
            run_as: input.run_as.unwrap_or(old.run_as),
            active: input.active.unwrap_or(old.active),
        };
        if acts {
            draft.check(ctx).await?;
        } else {
            draft.code = draft.code.trim().to_owned();
            if !valid_code(&draft.code) {
                return Err(Error::field(
                    "code",
                    "must have 2 to 81 lower case letters, digits, '_', '.' or '-', starting \
                     with a letter",
                ));
            }
        }
        sqlx::query(
            "UPDATE wire
             SET code = $2, description = $3, company_id = $4, topic = $5, condition = $6,
                 command = $7, input = $8, mapping = $9, run_as = $10, active = $11,
                 scopes = CASE WHEN $12 THEN $13 ELSE scopes END, updated_at = now()
             WHERE id = $1",
        )
        .bind(input.id)
        .bind(&draft.code)
        .bind(&draft.description)
        .bind(draft.company_id)
        .bind(&draft.topic)
        .bind(&draft.condition)
        .bind(&draft.command)
        .bind(Value::Object(draft.input.clone()))
        .bind(json!(draft.mapping))
        .bind(draft.run_as)
        .bind(draft.active)
        // Whoever changes what it runs, on what or as whom sets its scopes.
        .bind(acts)
        .bind(scopes_of(ctx))
        .execute(&mut *ctx.conn)
        .await
        .map_err(|error| duplicate(error, &draft.code))?;
        if !draft.active {
            // What waited to be tried again is not, once switched off.
            sqlx::query(
                "UPDATE wire_run SET status = 'skipped', event = NULL, finished_at = now(),
                     error = 'the wire was deactivated before it was tried again'
                 WHERE wire_id = $1 AND status = 'retrying'",
            )
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        }
        view(ctx, input.id).await
    }
}

// ----------------------------------------------------------------- delete

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdInput {
    /// The wire.
    id: Uuid,
}

struct Delete;

#[async_trait]
impl Command for Delete {
    type Input = IdInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "wire.delete",
            "Delete a wire and the log of its runs; the items its failed runs opened are \
             dismissed. What its runs did stays in the audit log. Takes wire:manage for all \
             companies.",
        )
        .permission(MANAGE)
        .label("Delete wire")
        .resource("wire")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Value> {
        ctx.actor.require_global(MANAGE)?;
        ctx.touch("wire", input.id);
        let open: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM wire_run WHERE wire_id = $1 AND queue_item_id IS NOT NULL",
        )
        .bind(input.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for run in open {
            queue::close(
                ctx,
                QUEUE,
                &format!("wire_run:{run}"),
                Closed::Dismissed,
                Some("the wire was deleted"),
            )
            .await?;
        }
        let deleted = sqlx::query("DELETE FROM wire WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?
            .rows_affected();
        if deleted == 0 {
            return Err(Error::not_found("wire"));
        }
        Ok(json!({ "id": input.id, "deleted": true }))
    }
}

// ---------------------------------------------------------------- reading

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Text to look for in the code, the description, the topic and the
    /// command.
    q: Option<String>,
    /// Only the wires listening to this event.
    topic: Option<String>,
    /// Only active wires (true) or only inactive ones (false).
    active: Option<bool>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Wires to skip, for paging.
    offset: Option<i64>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Page<Wire>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "wire.list",
            "The wires, by code: what each listens to, what it runs and as whom. Takes \
             wire:read for all companies.",
        )
        .permission(READ)
        .label("Wires")
        .resource("wire")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<Wire>> {
        ctx.actor.require_global(READ)?;
        let q = input
            .q
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(like_pattern);
        const WHERE: &str = "($1::text IS NULL OR w.code ILIKE $1 OR w.command ILIKE $1
                  OR w.topic ILIKE $1 OR w.description ILIKE $1)
             AND ($2::text IS NULL OR w.topic = $2)
             AND ($3::bool IS NULL OR w.active = $3)";
        let total: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM wire w WHERE {WHERE}"))
            .bind(&q)
            .bind(&input.topic)
            .bind(input.active)
            .fetch_one(&mut *ctx.conn)
            .await?;
        let items = sqlx::query_as(&format!(
            "{VIEW} WHERE {WHERE} ORDER BY w.code LIMIT $4 OFFSET $5"
        ))
        .bind(&q)
        .bind(&input.topic)
        .bind(input.active)
        .bind(ctx.actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Page { items, total })
    }
}

struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = Wire;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "wire.get",
            "One wire, with its condition, input and mapping. Takes wire:read for all \
             companies.",
        )
        .permission(READ)
        .label("Wire")
        .resource("wire")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Wire> {
        ctx.actor.require_global(READ)?;
        view(ctx, input.id).await
    }
}

/// One run of a wire: one event it was set off by.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct WireRun {
    pub id: Uuid,
    pub wire_id: Uuid,
    pub code: String,
    /// The event that set it off.
    pub event_id: Uuid,
    pub topic: String,
    pub company_id: Option<Uuid>,
    /// ok, approval (the command waits for approval), retrying (failed for
    /// a passing reason; tried again by itself), failed (needs a person and
    /// wire.retry), refused (it would have set itself off again) or skipped
    /// (its module is turned off, or its user may not act).
    pub status: String,
    pub attempts: i32,
    /// The command's input as the mapping made it.
    pub input: Option<Value>,
    /// The event, kept while the run may be tried again.
    pub event: Option<Value>,
    /// The wires that led to the event, oldest first.
    pub chain: Value,
    pub error: Option<String>,
    /// Such as the approval request the command waits in, or the id of
    /// what it created.
    pub note: Option<Value>,
    /// The item a failed run opened in the queue kernel.wires.
    pub queue_item_id: Option<Uuid>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// The event, the input, the error and the note are left out: the
    /// reader may read none of the records the event touched, and does not
    /// manage wires.
    #[sqlx(default)]
    pub withheld: bool,
}

/// Leave out of `runs` what tells of an event the reader may not see: a
/// run's event, input, error and note are shown to a manager of wires, and
/// to a reader who may see the event (see [`may_see`]); to anyone else, the
/// run's metadata only.
async fn withhold(ctx: &mut Ctx<'_>, runs: &mut [WireRun]) -> Result<()> {
    if runs.is_empty() || ctx.actor.can_global(MANAGE) {
        return Ok(());
    }
    let ids: Vec<Uuid> = runs.iter().map(|run| run.id).collect();
    let rows: Vec<(Uuid, Value, Option<String>, Option<Uuid>)> = sqlx::query_as(
        "SELECT id, subjects, source_command, company_id FROM wire_run WHERE id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let kernel = ctx.kernel;
    let mut seen = std::collections::BTreeSet::new();
    let mut raws = Vec::new();
    for (id, subjects, command, company) in rows {
        let subjects: Vec<(String, Uuid)> = serde_json::from_value(subjects).unwrap_or_default();
        let checkable = checkable(kernel, &subjects);
        if checkable.is_empty() {
            if could_run(kernel, ctx.actor, command.as_deref(), company) {
                seen.insert(id);
            }
        } else {
            raws.push(live::Raw {
                id,
                created_at: Utc::now(),
                topic: String::new(),
                subjects: checkable,
            });
        }
    }
    // One check per resource for all the runs.
    for event in live::visible(kernel, ctx.actor, &live::Filter::default(), raws).await? {
        seen.insert(event.id);
    }
    for run in runs.iter_mut().filter(|run| !seen.contains(&run.id)) {
        run.input = None;
        run.event = None;
        run.error = None;
        run.note = None;
        run.withheld = true;
    }
    Ok(())
}

const RUN_VIEW: &str = "SELECT r.id, r.wire_id, w.code, r.event_id, r.topic, r.company_id,
        r.status, r.attempts, r.input, r.event, r.chain, r.error, r.note, r.queue_item_id,
        r.started_at, r.finished_at
     FROM wire_run r JOIN wire w ON w.id = r.wire_id";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunsInput {
    /// Only the runs of this wire.
    wire_id: Option<Uuid>,
    /// Only the runs for this event: what ran because of it.
    event_id: Option<Uuid>,
    /// Only runs with this status: ok, approval, retrying, failed, refused
    /// or skipped.
    status: Option<String>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Runs to skip, for paging.
    offset: Option<i64>,
}

struct Runs;

#[async_trait]
impl Command for Runs {
    type Input = RunsInput;
    type Output = Page<WireRun>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "wire.runs",
            "The runs of wires, latest first: which event set each off, the input it mapped, \
             and how it went. `status: failed` lists the runs waiting for a person to retry \
             them. Takes wire:read for all companies; a run's event, input and error are shown \
             only to a manager of wires and to a reader who may read a record the event \
             touched (`withheld` otherwise).",
        )
        .permission(READ)
        .label("Wire runs")
        .resource("wire")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RunsInput) -> Result<Page<WireRun>> {
        ctx.actor.require_global(READ)?;
        const WHERE: &str = "($1::uuid IS NULL OR r.wire_id = $1)
             AND ($2::uuid IS NULL OR r.event_id = $2)
             AND ($3::text IS NULL OR r.status = $3)
             AND r.status <> 'running'";
        let total: i64 =
            sqlx::query_scalar(&format!("SELECT count(*) FROM wire_run r WHERE {WHERE}"))
                .bind(input.wire_id)
                .bind(input.event_id)
                .bind(&input.status)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let mut items: Vec<WireRun> = sqlx::query_as(&format!(
            "{RUN_VIEW} WHERE {WHERE} ORDER BY r.started_at DESC, r.id LIMIT $4 OFFSET $5"
        ))
        .bind(input.wire_id)
        .bind(input.event_id)
        .bind(&input.status)
        .bind(ctx.actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        withhold(ctx, &mut items).await?;
        Ok(Page { items, total })
    }
}

// ------------------------------------------------------------------ retry

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RetryInput {
    /// The run to try again: a failed one, or one waiting to be tried again.
    run_id: Uuid,
}

struct Retry;

#[async_trait]
impl Command for Retry {
    type Input = RetryInput;
    type Output = WireRun;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "wire.retry",
            "Run a failed wire run again now, with the event it kept and the wire as it is now \
             (so a corrected mapping applies), as the wire's user. On success its item in the \
             queue kernel.wires is closed. Takes wire:manage for all companies and the right to \
             run as the wire's user.",
        )
        .permission(MANAGE)
        .label("Retry")
        .resource("wire")
        .target(false)
        // A preview would run the wire's command for real: it runs in a
        // transaction of its own.
        .no_preview()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RetryInput) -> Result<WireRun> {
        ctx.actor.require_global(MANAGE)?;
        no_acting(ctx)?;
        type Row = (
            Uuid,
            Uuid,
            String,
            i32,
            Option<Value>,
            Value,
            Option<Uuid>,
            Option<Uuid>,
            Value,
            Option<String>,
        );
        let run: Option<Row> = sqlx::query_as(
            "SELECT wire_id, event_id, status, attempts, event, chain, company_id, root_event_id,
                    subjects, source_command
             FROM wire_run WHERE id = $1 FOR UPDATE",
        )
        .bind(input.run_id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some((
            wire_id,
            event_id,
            status,
            attempts,
            event,
            chain,
            company,
            root,
            subjects,
            source_command,
        )) = run
        else {
            return Err(Error::not_found("wire run"));
        };
        ctx.touch("wire", wire_id);
        if status != "failed" && status != "retrying" {
            return Err(Error::state(format!(
                "only a failed run, or one waiting to be tried again, is retried; this one is \
                 {status}"
            )));
        }
        let wire = stored(&mut *ctx.conn, wire_id).await?;
        may_run_as(ctx, wire.run_as).await?;
        same_scopes(ctx, &wire.scopes).await?;
        let view = event.ok_or_else(|| Error::state("the run kept no event to run again with"))?;
        let actor = authz::load_actor(ctx.kernel.pool(), wire.run_as, wire.scopes()?)
            .await
            .map_err(|error| match error {
                Error::Unauthorized => Error::state(
                    "the user the wire runs as is inactive, or is a service principal whose \
                     owner is inactive",
                ),
                other => other,
            })?;
        let chain: Vec<Uuid> = serde_json::from_value(chain).unwrap_or_default();
        let subjects: Vec<(String, Uuid)> = serde_json::from_value(subjects).unwrap_or_default();
        let kernel = ctx.kernel;
        let happening = Happening {
            id: event_id,
            view: view.clone(),
            company,
            chain,
            root: root.unwrap_or(event_id),
            subjects,
            command: source_command,
            restricted: None,
        };
        // The changes only some may read, while the event is still kept,
        // as the wire's user may read them.
        let mut extended = view.clone();
        let restricted = restricted_changes(kernel, event_id).await?;
        crate::changes::for_reader(kernel, &actor, restricted.as_ref(), &mut extended).await?;
        // The wire's user may have changed since: it runs only on what its
        // user now may see.
        let attempt = if may_see(
            kernel,
            &actor,
            &happening.subjects,
            happening.command.as_deref(),
            company,
        )
        .await?
        {
            attempt(kernel, &actor, &wire, &happening, &extended).await
        } else {
            Attempt::with(
                Status::Skipped,
                "the user the wire runs as may not see the event",
            )
        };
        // Retried by a person: a passing failure is not handed back to the
        // outbox, it is shown.
        let attempt = Attempt {
            status: match attempt.status {
                Status::Retrying => Status::Failed,
                other => other,
            },
            ..attempt
        };
        record(
            kernel,
            &mut *ctx.conn,
            Some(ctx.actor),
            &wire,
            input.run_id,
            None,
            attempts,
            attempt,
            &view,
            company,
        )
        .await?;
        let mut run: WireRun = sqlx::query_as(&format!("{RUN_VIEW} WHERE r.id = $1"))
            .bind(input.run_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
        withhold(ctx, std::slice::from_mut(&mut run)).await?;
        Ok(run)
    }
}

// ------------------------------------------------------------------- test

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TestInput {
    /// A saved wire to try; the fields below change it for this test only.
    /// Without it, they are the whole wire.
    id: Option<Uuid>,
    /// The event's topic; the wire's when omitted.
    topic: Option<String>,
    /// A condition over `event` in place of the wire's.
    condition: Option<String>,
    /// A command in place of the wire's.
    command: Option<String>,
    /// A fixed input in place of the wire's.
    input: Option<Map<String, Value>>,
    /// A mapping in place of the wire's.
    mapping: Option<Mapping>,
    /// A user to run as in place of the wire's; needed for a preview of a
    /// wire not saved.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
    /// A sample event's payload, as the outbox carries it: for a command
    /// event `{"command", "user_id", "input", "output"}`, for a module's
    /// `{"event", "user_id", "payload"}`.
    event: Map<String, Value>,
    /// Also try the command with the mapped input, as the wire's user,
    /// saving nothing. True when omitted. (Not `preview`: a query takes no
    /// preview flag of its own.)
    try_command: Option<bool>,
}

/// What a wire would do with a sample event.
#[derive(Debug, Serialize, JsonSchema)]
pub struct TestResult {
    /// Whether the condition holds (true without one).
    pub matches: bool,
    /// Why the condition could not be decided.
    pub condition_error: Option<String>,
    /// The command's input as the mapping makes it.
    pub input: Option<Value>,
    /// Why the mapping could not be applied.
    pub mapping_error: Option<String>,
    /// What the command would return, from a preview that saved nothing.
    pub preview: Option<Value>,
    /// Why there is no preview: the preview failed, the command cannot be
    /// previewed, or no user to run as was given.
    pub preview_error: Option<String>,
}

struct Test;

#[async_trait]
impl Command for Test {
    type Input = TestInput;
    type Output = TestResult;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "wire.test",
            "Try a wire, saved or not, on a sample event, changing nothing: whether its \
             condition holds, the input its mapping makes, and a preview of what the command \
             would return as the wire's user. Takes wire:manage for all companies and the right \
             to run as the wire's user.",
        )
        .permission(MANAGE)
        .label("Test wire")
        .resource("wire")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TestInput) -> Result<TestResult> {
        ctx.actor.require_global(MANAGE)?;
        // Even its preview acts as the wire's user alone.
        no_acting(ctx)?;
        let saved = match input.id {
            Some(id) => Some(stored(&mut *ctx.conn, id).await?),
            None => None,
        };
        let topic = input
            .topic
            .or_else(|| saved.as_ref().map(|w| w.topic.clone()))
            .unwrap_or_default();
        let condition = match input.condition {
            Some(condition) => Some(condition).filter(|c| !c.trim().is_empty()),
            None => saved.as_ref().and_then(|w| w.condition.clone()),
        };
        let command_name = input
            .command
            .or_else(|| saved.as_ref().map(|w| w.command.clone()))
            .ok_or_else(|| Error::field("command", "is required for a wire not saved"))?;
        let base = match input.input {
            Some(map) => map,
            None => saved
                .as_ref()
                .and_then(|w| w.input.as_object().cloned())
                .unwrap_or_default(),
        };
        let mapping = match input.mapping {
            Some(mapping) => mapping,
            None => match &saved {
                Some(wire) => wire.mapping()?,
                None => Mapping::new(),
            },
        };
        check_mapping(&mapping)?;
        let run_as = input.run_as.or_else(|| saved.as_ref().map(|w| w.run_as));
        let view = event_view(Uuid::nil(), &topic, &Value::Object(input.event));

        let mut result = TestResult {
            matches: true,
            condition_error: None,
            input: None,
            mapping_error: None,
            preview: None,
            preview_error: None,
        };
        if let Some(condition) = &condition {
            match Expression::parse(condition, &NAMES)
                .and_then(|e| e.is_true(&json!({ "event": view })))
            {
                Ok(holds) => result.matches = holds,
                Err(error) => {
                    result.matches = false;
                    result.condition_error = Some(error.to_string());
                }
            }
        }
        let mapped = match apply_mapping(&base, &mapping, &view) {
            Ok(mapped) => mapped,
            Err(error) => {
                result.mapping_error = Some(error.to_string());
                return Ok(result);
            }
        };
        result.input = Some(mapped.clone());
        if !input.try_command.unwrap_or(true) {
            return Ok(result);
        }
        let Some(run_as) = run_as else {
            result.preview_error = Some("no user to run as was given".into());
            return Ok(result);
        };
        let entry = ctx
            .kernel
            .registry()
            .command(&command_name)
            .map_err(|_| Error::field("command", "must be a command"))?;
        if !entry.meta.previewable || entry.meta.read_only {
            result.preview_error = Some(format!("{command_name} cannot be previewed"));
            return Ok(result);
        }
        may_run_as(ctx, run_as).await?;
        if let Some(wire) = &saved {
            same_scopes(ctx, &wire.scopes).await?;
        }
        // Capped by the caller's scopes, as a wire saved now would be.
        let actor = authz::load_actor(ctx.kernel.pool(), run_as, ctx.actor.scopes.clone())
            .await
            .map_err(|error| match error {
                Error::Unauthorized => Error::field("run_as", "is a user who may not act now"),
                other => other,
            })?;
        let options = Options {
            preview: true,
            origin: Origin::Wire {
                id: saved.as_ref().map_or(Uuid::nil(), |w| w.id),
                event: Uuid::nil(),
                chain: vec![],
                root: Uuid::nil(),
            },
            ..Options::default()
        };
        match command::execute_with(ctx.kernel, &actor, &command_name, mapped, options).await {
            Ok(outcome) => result.preview = Some(outcome.output),
            Err(error) => result.preview_error = Some(error.to_string()),
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source_from(path: &str) -> Source {
        Source {
            from: Some(path.into()),
            expr: None,
        }
    }

    fn source_expr(expr: &str) -> Source {
        Source {
            from: None,
            expr: Some(expr.into()),
        }
    }

    #[test]
    fn a_mapping_copies_fields_and_works_out_expressions() {
        let view = json!({
            "topic": "entity.create",
            "input": { "entity": "warehouse", "data": { "code": "W1", "qty": 3 } },
            "output": { "id": "abc", "lines": [{ "amount": "12.50" }] },
        });
        let mapping: Mapping = [
            ("record_id".to_owned(), source_from("output.id")),
            (
                "data.amount".to_owned(),
                source_from("event.output.lines.0.amount"),
            ),
            (
                "data.label".to_owned(),
                source_expr("event.input.data.code + '-copy'"),
            ),
            (
                "data.double".to_owned(),
                source_expr("event.input.data.qty * 2"),
            ),
        ]
        .into_iter()
        .collect();
        check_mapping(&mapping).unwrap();
        let base = json!({ "entity": "note", "data": { "fixed": true } });
        let input = apply_mapping(base.as_object().unwrap(), &mapping, &view).unwrap();
        assert_eq!(
            input,
            json!({ "entity": "note", "record_id": "abc",
                    "data": { "fixed": true, "amount": "12.50", "label": "W1-copy",
                              "double": 6 } })
        );
    }

    #[test]
    fn a_mapping_from_a_missing_field_fails() {
        let mapping: Mapping = [("x".to_owned(), source_from("output.nothing"))]
            .into_iter()
            .collect();
        let error = apply_mapping(&Map::new(), &mapping, &json!({ "output": {} })).unwrap_err();
        assert!(error.to_string().contains("output.nothing"), "{error}");
    }

    #[test]
    fn a_mapping_names_one_source_each() {
        let both = Source {
            from: Some("a".into()),
            expr: Some("1".into()),
        };
        let mapping: Mapping = [("x".to_owned(), both)].into_iter().collect();
        assert!(check_mapping(&mapping).is_err());
        let bad: Mapping = [("x y".to_owned(), source_from("a"))].into_iter().collect();
        assert!(check_mapping(&bad).is_err());
        let unknown: Mapping = [("x".to_owned(), source_expr("other.a"))]
            .into_iter()
            .collect();
        assert!(check_mapping(&unknown).is_err());
    }

    #[test]
    fn a_condition_is_asked_of_the_event() {
        let view = json!({ "input": { "entity": "warehouse" } });
        assert!(condition_holds("event.input.entity == 'warehouse'", &view).unwrap());
        assert!(!condition_holds("event.input.entity == 'item'", &view).unwrap());
        assert!(condition_holds("event.input.missing == 1", &view).is_err());
    }

    #[test]
    fn codes_are_checked() {
        assert!(valid_code("make.note"));
        assert!(!valid_code("Make"));
        assert!(!valid_code("x"));
    }
}
