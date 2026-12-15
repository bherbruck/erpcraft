//! Schedules: a command run at the times a cron expression names, in a
//! time zone, as a named user.
//!
//! A schedule is a row of `scheduled_command`. The server's background
//! task calls [`run_due`] on each pass: it takes the schedules that are
//! due, one at a time, each locked with `FOR NO KEY UPDATE SKIP LOCKED` so
//! that two servers never run the same one, and runs the command through
//! [`command::execute_with`] as the schedule's `run_as` user, with the
//! origin `schedule:<id>` and the idempotency key
//! `schedule:<id>:<due time>`. A crash between the command's commit and
//! the schedule's leaves the schedule due; the next pass replays the
//! command's stored result instead of running it twice.
//!
//! Due times missed while no server ran (downtime, or `ERPCRAFT_SCHEDULER`
//! off everywhere) are never run one by one: the next run is one run, and
//! records how many further due times it stands for (`missed`).
//!
//! What a schedule may do is what its user may do: the user is loaded as
//! for a request ([`authz::load_actor`]), so roles, the client policy and
//! the `service.command` policy point apply. A user who is inactive, or a
//! service principal whose owner is inactive, is not run as: the run is
//! `skipped`. Only someone who could act as that user names them (see
//! [`may_run_as`]), and a command that handles secrets is never scheduled,
//! because its input would be kept on the schedule.
//!
//! This is not [`crate::jobs`]: a job is the module's own code run at an
//! interval as no one; a schedule is a command run on a calendar as
//! someone. A module offers default schedules with
//! [`crate::Module::schedules`]; they are installed inactive and without a
//! user, so nothing runs until a person picks who it runs as.

use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use chrono_tz::Tz;
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::command::{
    self, Command, CommandMeta, CommandSpec, Ctx, DynCommand, Options, Origin, command,
};
use crate::entity::{Page, like_pattern};
use crate::registry::Registry;
use crate::{Kernel, authz};

/// The permission every schedule command takes, for all companies.
pub const MANAGE: &str = "schedule:manage";
/// The environment variable that turns the scheduler off on one server
/// (`off`), so that an operator can pin schedules to the others.
pub const ENV_SWITCH: &str = "ERPCRAFT_SCHEDULER";
/// How many further due times a run counts as missed at most.
const MISSED_CAP: i32 = 10_000;
const MAX_LIMIT: i64 = 500;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Create),
        command(Update),
        command(Delete),
        command(List),
        command(Runs),
        command(RunNow),
        command(Defaults),
        command(InstallDefault),
    ]
}

/// Whether this server runs schedules: unless `ERPCRAFT_SCHEDULER` is
/// `off` (or `false`, `0`, `no`).
pub fn enabled() -> bool {
    !matches!(
        std::env::var(ENV_SWITCH)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "off" | "false" | "0" | "no"
    )
}

// ------------------------------------------------------------ module hook

/// A schedule a module offers, for [`crate::Module::schedules`]. It is a
/// default only: it does nothing until someone installs it with a user to
/// run as (`schedule.install_default`) and makes it active.
#[derive(Debug, Clone)]
pub struct ScheduleSpec {
    /// Lowercase, dotted: `invoicing.daily`. The code of the installed
    /// schedule (with the company's code after it for one per company).
    pub code: &'static str,
    /// The command it runs.
    pub command: &'static str,
    /// The command's input, without `company_id` for one per company.
    pub input: Value,
    /// Five fields: minute, hour, day of month, month, day of week; or an
    /// alias such as `@daily`.
    pub cron: &'static str,
    /// An IANA time zone such as `Europe/Berlin`. `UTC` by default.
    pub time_zone: &'static str,
    /// Installed once per company, with `company_id` added to the input;
    /// else once for the installation, at startup.
    pub per_company: bool,
    pub description: &'static str,
}

impl ScheduleSpec {
    pub fn new(
        code: &'static str,
        command: &'static str,
        cron: &'static str,
        description: &'static str,
    ) -> Self {
        ScheduleSpec {
            code,
            command,
            input: json!({}),
            cron,
            time_zone: "UTC",
            per_company: false,
            description,
        }
    }

    pub fn input(mut self, input: Value) -> Self {
        self.input = input;
        self
    }

    pub fn time_zone(mut self, time_zone: &'static str) -> Self {
        self.time_zone = time_zone;
        self
    }

    pub fn per_company(mut self) -> Self {
        self.per_company = true;
        self
    }
}

/// Check the modules' default schedules once every command is known.
pub(crate) fn check_specs(registry: &Registry) -> Result<()> {
    let bad = |msg: String| Error::Internal(format!("invalid module registration: {msg}"));
    let mut seen = std::collections::BTreeSet::new();
    for (module, spec) in registry.schedules() {
        let code = spec.code;
        if !valid_code(code) {
            return Err(bad(format!(
                "module '{module}': schedule code '{code}' is not lowercase letters, digits, \
                 '_', '.' or '-'"
            )));
        }
        if !seen.insert(code) {
            return Err(bad(format!("schedule '{code}' is declared twice")));
        }
        let entry = registry.command(spec.command).map_err(|_| {
            bad(format!(
                "schedule '{code}' runs the command '{}', which no module declares",
                spec.command
            ))
        })?;
        schedulable(&entry.meta).map_err(|why| bad(format!("schedule '{code}': {why}")))?;
        let cron = parse_cron(spec.cron).map_err(|why| bad(format!("schedule '{code}': {why}")))?;
        let zone =
            parse_zone(spec.time_zone).map_err(|why| bad(format!("schedule '{code}': {why}")))?;
        if next_after(&cron, zone, Utc::now()).is_none() {
            return Err(bad(format!(
                "schedule '{code}': the cron expression names no time to come"
            )));
        }
        let Some(input) = spec.input.as_object() else {
            return Err(bad(format!(
                "schedule '{code}': its input is not an object"
            )));
        };
        if spec.per_company && input.contains_key("company_id") {
            return Err(bad(format!(
                "schedule '{code}' is per company, so its input must not name a company_id"
            )));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ time

/// A cron expression of five fields (minute granularity), or an alias such
/// as `@daily`.
pub fn parse_cron(cron: &str) -> std::result::Result<Cron, String> {
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
        .parse(cron.trim())
        .map_err(|error| format!("the cron expression '{cron}' cannot be read: {error}"))
}

/// An IANA time zone such as `Europe/Berlin`, or `UTC`.
pub fn parse_zone(zone: &str) -> std::result::Result<Tz, String> {
    Tz::from_str(zone.trim()).map_err(|_| format!("'{zone}' is not a known time zone"))
}

/// The first time after `after` the expression names, read in `zone`.
/// Clocks that change are croner's: a local time that does not exist (the
/// hour skipped in spring) fires once at the first valid time after it,
/// and one that exists twice (the hour repeated in autumn) fires once.
pub fn next_after(cron: &Cron, zone: Tz, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    cron.find_next_occurrence(&after.with_timezone(&zone), false)
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// How many due times after `due` have also passed by `now`, at most
/// [`MISSED_CAP`].
fn missed_between(cron: &Cron, zone: Tz, due: DateTime<Utc>, now: DateTime<Utc>) -> i32 {
    let mut missed = 0;
    let mut at = due;
    while missed < MISSED_CAP {
        match next_after(cron, zone, at) {
            Some(next) if next <= now => {
                missed += 1;
                at = next;
            }
            _ => break,
        }
    }
    missed
}

fn valid_code(code: &str) -> bool {
    (2..=81).contains(&code.len())
        && code.starts_with(|c: char| c.is_ascii_lowercase())
        && code
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
}

/// Why a command cannot be scheduled, if it cannot.
fn schedulable(meta: &CommandMeta) -> std::result::Result<(), String> {
    if meta.sensitive {
        return Err(format!(
            "{} handles secrets and is not scheduled: its input would be kept on the schedule",
            meta.name
        ));
    }
    // Such a command takes no idempotency key, so a run cut short by a
    // crash could run again: it would hand out its output twice.
    if meta.redact_output {
        return Err(format!(
            "{} returns what must not travel further and takes no idempotency key, so a \
             scheduled run could happen twice; it is not scheduled",
            meta.name
        ));
    }
    if meta.name.starts_with("schedule.") {
        return Err("a schedule does not run the schedule commands".into());
    }
    Ok(())
}

// ----------------------------------------------------------------- runner

#[derive(sqlx::FromRow)]
struct Due {
    id: Uuid,
    command: String,
    input: Value,
    cron: String,
    time_zone: String,
    run_as: Option<Uuid>,
    /// The scopes of the credential that set the schedule up.
    scopes: Option<Value>,
    next_run_at: DateTime<Utc>,
    now: DateTime<Utc>,
}

/// Run up to `limit` schedules that are due and that no other server is
/// running; returns how many ran (skipped and failed runs included). A
/// command that fails or panics is recorded on its run and does not stop
/// the others.
pub async fn run_due(kernel: &Kernel, limit: usize) -> Result<usize> {
    let mut ran = 0;
    while ran < limit {
        let mut tx = kernel.pool().begin().await?;
        let due: Option<Due> = sqlx::query_as(
            "SELECT id, command, input, cron, time_zone, run_as, scopes, next_run_at, now() AS now
             FROM scheduled_command
             WHERE active AND next_run_at <= now()
             ORDER BY next_run_at
             LIMIT 1
             FOR NO KEY UPDATE SKIP LOCKED",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let Some(due) = due else {
            tx.rollback().await?;
            break;
        };
        let run = run_one(kernel, &due).await;
        if let Some(error) = &run.error {
            tracing::warn!(
                schedule = %due.id,
                outcome = run.outcome,
                %error,
                "a scheduled run did not succeed"
            );
        }
        sqlx::query(
            "INSERT INTO schedule_run (id, schedule_id, scheduled_for, started_at, finished_at,
                                       outcome, missed, error, audit_note)
             VALUES ($1, $2, $3, $4, now(), $5, $6, $7, $8)
             ON CONFLICT (schedule_id, scheduled_for) DO NOTHING",
        )
        .bind(new_id())
        .bind(due.id)
        .bind(due.next_run_at)
        .bind(run.started)
        .bind(run.outcome)
        .bind(run.missed)
        .bind(&run.error)
        .bind(&run.note)
        .execute(&mut *tx)
        .await?;
        // A schedule that names no time to come stops.
        let last_error = run.error.clone().or_else(|| {
            run.next
                .is_none()
                .then(|| "the cron expression names no time to come".to_owned())
        });
        sqlx::query(
            "UPDATE scheduled_command
             SET next_run_at = $2, active = active AND $2 IS NOT NULL,
                 last_run_at = $3, last_outcome = $4, last_error = $5
             WHERE id = $1",
        )
        .bind(due.id)
        .bind(run.next)
        .bind(run.started)
        .bind(run.outcome)
        .bind(&last_error)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        ran += 1;
    }
    Ok(ran)
}

struct Ran {
    started: DateTime<Utc>,
    outcome: &'static str,
    missed: i32,
    error: Option<String>,
    note: Option<Value>,
    next: Option<DateTime<Utc>>,
}

async fn run_one(kernel: &Kernel, due: &Due) -> Ran {
    let started = Utc::now();
    let mut ran = Ran {
        started,
        outcome: "error",
        missed: 0,
        error: None,
        note: None,
        next: None,
    };
    let (cron, zone) = match (parse_cron(&due.cron), parse_zone(&due.time_zone)) {
        (Ok(cron), Ok(zone)) => (cron, zone),
        (Err(why), _) | (_, Err(why)) => {
            ran.error = Some(why);
            return ran;
        }
    };
    ran.missed = missed_between(&cron, zone, due.next_run_at, due.now);
    ran.next = next_after(&cron, zone, due.now);

    let Some(run_as) = due.run_as else {
        ran.outcome = "skipped";
        ran.error = Some("the schedule names no user to run as".into());
        return ran;
    };
    // Capped by the scopes of the credential that set the schedule up, as
    // an approved request is by its requester's: a token scoped to
    // schedules does not schedule what it could not run itself.
    let scopes = match stored_scopes(&due.scopes) {
        Ok(scopes) => scopes,
        Err(error) => {
            ran.outcome = "skipped";
            ran.error = Some(error.to_string());
            return ran;
        }
    };
    let actor = match authz::load_actor(kernel.pool(), run_as, scopes).await {
        Ok(actor) => actor,
        Err(Error::Unauthorized) => {
            ran.outcome = "skipped";
            ran.error = Some(
                "the user it runs as is inactive, or is a service principal whose owner is \
                 inactive"
                    .into(),
            );
            return ran;
        }
        Err(error) => {
            ran.error = Some(error.to_string());
            return ran;
        }
    };
    let options = Options {
        idempotency_key: Some(idempotency_key(due.id, due.next_run_at)),
        origin: Origin::Schedule { id: due.id },
        ..Options::default()
    };
    // Its own task, so that a panic costs this run only.
    let outcome = tokio::spawn({
        let (kernel, name, input) = (kernel.clone(), due.command.clone(), due.input.clone());
        async move { command::execute_with(&kernel, &actor, &name, input, options).await }
    })
    .await;
    match outcome {
        Ok(Ok(outcome)) if outcome.pending_approval => {
            ran.outcome = "approval";
            ran.note = Some(json!({
                "approval_request_id": outcome.output["approval_request"]["id"],
            }));
        }
        Ok(Ok(outcome)) => {
            ran.outcome = "ok";
            // Replayed: the command had run under this run's key, and its
            // schedule had not recorded it.
            if outcome.replayed {
                ran.note = Some(json!({ "replayed": true }));
            } else if outcome.existing {
                ran.note = Some(json!({ "existing": true }));
            }
        }
        Ok(Err(error)) => ran.error = Some(error.to_string()),
        Err(panic) => ran.error = Some(format!("the command panicked: {panic}")),
    }
    ran
}

/// The idempotency key of the run of schedule `id` due at `due`.
pub fn idempotency_key(id: Uuid, due: DateTime<Utc>) -> String {
    format!(
        "schedule:{id}:{}",
        due.to_rfc3339_opts(SecondsFormat::Micros, true)
    )
}

/// Install every default schedule for the whole installation
/// (`per_company` false) that is not installed yet: inactive, without a
/// user to run as. One already there, edited or not, is left alone.
/// Returns how many were installed.
pub async fn install_module_defaults(kernel: &Kernel) -> Result<u64> {
    let mut installed = 0;
    for (module, spec) in kernel.registry().schedules() {
        if spec.per_company {
            continue;
        }
        installed += sqlx::query(
            "INSERT INTO scheduled_command (id, code, description, module, command, input, cron,
                                            time_zone)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (code) DO NOTHING",
        )
        .bind(new_id())
        .bind(spec.code)
        .bind(spec.description)
        .bind(module)
        .bind(spec.command)
        .bind(&spec.input)
        .bind(spec.cron)
        .bind(spec.time_zone)
        .execute(kernel.pool())
        .await?
        .rows_affected();
    }
    Ok(installed)
}

// --------------------------------------------------------------- commands

/// A schedule as its managers see it.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Schedule {
    pub id: Uuid,
    pub code: String,
    pub description: Option<String>,
    /// The module whose default schedule it was installed from.
    pub module: Option<String>,
    pub company_id: Option<Uuid>,
    /// The command it runs, and its input.
    pub command: String,
    pub input: Value,
    pub cron: String,
    pub time_zone: String,
    /// The user it runs as.
    pub run_as: Option<Uuid>,
    pub run_as_name: Option<String>,
    pub active: bool,
    /// The due time of the next run.
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    /// ok, error, approval or skipped.
    pub last_outcome: Option<String>,
    pub last_error: Option<String>,
    pub created_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const VIEW: &str = "SELECT s.id, s.code, s.description, s.module, s.company_id, s.command,
        s.input, s.cron, s.time_zone, s.run_as, u.name AS run_as_name, s.active,
        s.next_run_at, s.last_run_at, s.last_outcome, s.last_error, s.created_by,
        s.created_at, s.updated_at
     FROM scheduled_command s LEFT JOIN app_user u ON u.id = s.run_as";

async fn view(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Schedule> {
    sqlx::query_as(&format!("{VIEW} WHERE s.id = $1"))
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("schedule"))
}

/// Whether the caller may have something run as `run_as`: themselves, a
/// service principal they own, or anyone for an administrator. Anything
/// else would let one person act with another's rights.
pub async fn may_run_as(ctx: &mut Ctx<'_>, run_as: Uuid) -> Result<()> {
    no_acting(ctx)?;
    let user: Option<(Option<Uuid>, bool)> =
        sqlx::query_as("SELECT owner_id, active FROM app_user WHERE id = $1")
            .bind(run_as)
            .fetch_optional(&mut *ctx.conn)
            .await?;
    let Some((owner, _)) = user else {
        return Err(Error::field("run_as", "must be a user"));
    };
    if ctx.actor.is_full_admin() || run_as == ctx.actor.user_id || owner == Some(ctx.actor.user_id)
    {
        return Ok(());
    }
    Err(Error::forbidden(
        "a schedule runs as you or as a service principal you own; only an administrator \
         names someone else",
    )
    .with_field("run_as"))
}

/// Refuse to set up, change or set off a schedule or a wire for a device
/// that acts for a person. Such a run would act as one user alone, later
/// and with no one at the device: it would escape the intersection of the
/// device's rights and the person's that bounds everything else the
/// device does.
pub fn no_acting(ctx: &Ctx<'_>) -> Result<()> {
    if ctx.actor.acting.is_some() {
        return Err(Error::forbidden(
            "a device acting for a person does not set up, change or run schedules or wires: \
             sign in as the person, or as the device alone",
        ));
    }
    Ok(())
}

/// The scopes a schedule or a wire keeps, as they cap its runs. A stored
/// value that is not a list of scopes fails closed: it is an error, never
/// a run without a cap.
pub fn stored_scopes(scopes: &Option<Value>) -> Result<Option<Vec<String>>> {
    match scopes {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|_| {
                Error::state("the scopes it keeps cannot be read; set it up again to run it")
            }),
    }
}

/// What a schedule will be, checked before it is written.
struct Draft {
    code: String,
    description: Option<String>,
    company_id: Option<Uuid>,
    command: String,
    input: Map<String, Value>,
    cron: String,
    time_zone: String,
    run_as: Option<Uuid>,
    active: bool,
}

impl Draft {
    /// Check the draft; returns the due time of its first run when active.
    async fn check(&mut self, ctx: &mut Ctx<'_>) -> Result<Option<DateTime<Utc>>> {
        self.code = self.code.trim().to_owned();
        if !valid_code(&self.code) {
            return Err(Error::field(
                "code",
                "must have 2 to 81 lower case letters, digits, '_', '.' or '-', starting with \
                 a letter",
            ));
        }
        let entry = ctx
            .kernel
            .registry()
            .command(&self.command)
            .map_err(|_| Error::field("command", "must be a command"))?;
        schedulable(&entry.meta).map_err(|why| Error::field("command", why))?;
        // The company the schedule is for is the company the input names.
        match (self.company_id, self.input.get("company_id")) {
            (Some(company), Some(named)) if named != &json!(company) => {
                return Err(Error::field(
                    "company_id",
                    "differs from the company_id of the input",
                ));
            }
            (Some(company), None) => {
                self.input.insert("company_id".into(), json!(company));
            }
            (None, Some(named)) => {
                self.company_id = named.as_str().and_then(|id| Uuid::parse_str(id).ok());
            }
            _ => {}
        }
        let size = Value::Object(self.input.clone()).to_string().len();
        if size > entry.meta.max_input_bytes {
            return Err(Error::field("input", "is larger than the command takes"));
        }
        let cron = parse_cron(&self.cron).map_err(|why| Error::field("cron", why))?;
        let zone = parse_zone(&self.time_zone).map_err(|why| Error::field("time_zone", why))?;
        let next = next_after(&cron, zone, Utc::now())
            .ok_or_else(|| Error::field("cron", "names no time to come"))?;
        if let Some(run_as) = self.run_as {
            may_run_as(ctx, run_as).await?;
        }
        if self.active && self.run_as.is_none() {
            return Err(Error::field(
                "run_as",
                "must name the user an active schedule runs as",
            ));
        }
        Ok(self.active.then_some(next))
    }
}

/// The scopes of the caller's credential, as a schedule keeps them.
fn scopes_of(ctx: &Ctx<'_>) -> Option<Value> {
    ctx.actor.scopes.as_ref().map(|scopes| json!(scopes))
}

fn duplicate(error: sqlx::Error, code: &str) -> Error {
    match &error {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            Error::duplicate(format!("a schedule with the code {code} exists")).with_field("code")
        }
        _ => error.into(),
    }
}

async fn insert(ctx: &mut Ctx<'_>, mut draft: Draft, module: Option<&str>) -> Result<Schedule> {
    let id = new_id();
    let next = draft.check(ctx).await?;
    sqlx::query(
        "INSERT INTO scheduled_command (id, code, description, module, company_id, command,
             input, cron, time_zone, run_as, active, next_run_at, created_by, scopes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(id)
    .bind(&draft.code)
    .bind(&draft.description)
    .bind(module)
    .bind(draft.company_id)
    .bind(&draft.command)
    .bind(Value::Object(draft.input.clone()))
    .bind(draft.cron.trim())
    .bind(draft.time_zone.trim())
    .bind(draft.run_as)
    .bind(draft.active)
    .bind(next)
    .bind(ctx.actor.user_id)
    .bind(scopes_of(ctx))
    .execute(&mut *ctx.conn)
    .await
    .map_err(|error| duplicate(error, &draft.code))?;
    ctx.touch("scheduled_command", id);
    view(ctx, id).await
}

// ----------------------------------------------------------------- create

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    /// Lower case letters, digits and `_ . -`, starting with a letter.
    code: String,
    /// What the schedule is for, as shown to people.
    description: Option<String>,
    /// The command to run, such as `recurring_invoice.run`. A command that
    /// handles secrets cannot be scheduled.
    command: String,
    /// The command's input.
    input: Option<Map<String, Value>>,
    /// Five fields (minute, hour, day of month, month, day of week), such
    /// as `0 6 * * 1-5`, or `@daily`, `@hourly`.
    cron: String,
    /// An IANA time zone such as `Europe/Berlin`; UTC when omitted.
    time_zone: Option<String>,
    /// The company the schedule is for; added to the input as its
    /// `company_id`.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The user it runs as: you, a service principal you own, or anyone
    /// for an administrator.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
    /// Runs only while active; an active schedule needs `run_as`.
    active: Option<bool>,
}

struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = Schedule;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "schedule.create",
            "Schedule a command: run it at the times a cron expression names, in a time zone, \
             as a user, through the same checks as any command (that user's rights and client \
             policy, the policies, the audit log with the origin schedule:<id>). Due times \
             missed while no server ran are not run one by one: the next run counts them. A \
             schedule runs as you, a service principal you own, or anyone for an \
             administrator. A command that handles secrets is not scheduled. Takes \
             schedule:manage for all companies.",
        )
        .permission(MANAGE)
        .label("New schedule")
        .resource("schedule")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<Schedule> {
        ctx.actor.require_global(MANAGE)?;
        no_acting(ctx)?;
        let draft = Draft {
            code: input.code,
            description: input.description,
            company_id: input.company_id,
            command: input.command,
            input: input.input.unwrap_or_default(),
            cron: input.cron,
            time_zone: input.time_zone.unwrap_or_else(|| "UTC".into()),
            run_as: input.run_as,
            active: input.active.unwrap_or(false),
        };
        insert(ctx, draft, None).await
    }
}

// ----------------------------------------------------------------- update

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateInput {
    /// The schedule.
    id: Uuid,
    /// A new code.
    code: Option<String>,
    /// What the schedule is for, as shown to people.
    description: Option<String>,
    /// The command to run instead. A command that handles secrets cannot be scheduled.
    command: Option<String>,
    /// Replaces the input as a whole.
    input: Option<Map<String, Value>>,
    /// New times: five fields (minute, hour, day of month, month, day of
    /// week), or `@daily`, `@hourly`.
    cron: Option<String>,
    /// A new IANA time zone, such as `Europe/Berlin`.
    time_zone: Option<String>,
    /// The company the schedule is for; added to the input as its `company_id`.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The user it runs as: you, a service principal you own, or anyone for an administrator.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
    /// Runs only while active; an active schedule needs `run_as`.
    active: Option<bool>,
}

#[derive(sqlx::FromRow)]
struct Stored {
    code: String,
    description: Option<String>,
    company_id: Option<Uuid>,
    command: String,
    input: Value,
    cron: String,
    time_zone: String,
    run_as: Option<Uuid>,
    active: bool,
    next_run_at: Option<DateTime<Utc>>,
}

async fn stored(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Stored> {
    sqlx::query_as(
        "SELECT code, description, company_id, command, input, cron, time_zone, run_as, active,
                next_run_at
         FROM scheduled_command WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *ctx.conn)
    .await?
    .ok_or_else(|| Error::not_found("schedule"))
}

struct Update;

#[async_trait]
impl Command for Update {
    type Input = UpdateInput;
    type Output = Schedule;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "schedule.update",
            "Change a schedule: what it runs, when, as whom, or whether it is active. A change \
             that makes it run (anything but its description or deactivating it) takes the \
             right to run as its user: yours, a service principal you own, or an \
             administrator's. Takes schedule:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Edit schedule")
        .resource("schedule")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: UpdateInput) -> Result<Schedule> {
        ctx.actor.require_global(MANAGE)?;
        no_acting(ctx)?;
        ctx.touch("scheduled_command", input.id);
        let old = stored(ctx, input.id).await?;
        // Changing what runs, when or as whom acts with the user's rights;
        // a description or switching it off does not.
        let acts = input.command.is_some()
            || input.input.is_some()
            || input.cron.is_some()
            || input.time_zone.is_some()
            || input.company_id.is_some()
            || input.run_as.is_some()
            || input.active == Some(true);
        let company_id = input.company_id.or(old.company_id);
        let mut new_input = match input.input {
            Some(map) => map,
            None => old.input.as_object().cloned().unwrap_or_default(),
        };
        if input.company_id.is_some_and(|c| Some(c) != old.company_id) {
            new_input.remove("company_id");
        }
        let mut draft = Draft {
            code: input.code.unwrap_or(old.code),
            description: input.description.or(old.description),
            company_id,
            command: input.command.unwrap_or(old.command),
            input: new_input,
            cron: input.cron.unwrap_or_else(|| old.cron.clone()),
            time_zone: input.time_zone.unwrap_or_else(|| old.time_zone.clone()),
            run_as: input.run_as.or(old.run_as),
            active: input.active.unwrap_or(old.active),
        };
        let times_kept =
            draft.cron.trim() == old.cron.trim() && draft.time_zone.trim() == old.time_zone.trim();
        let checked = if acts {
            draft.check(ctx).await?
        } else {
            draft.code = draft.code.trim().to_owned();
            if !valid_code(&draft.code) {
                return Err(Error::field(
                    "code",
                    "must have 2 to 81 lower case letters, digits, '_', '.' or '-', starting \
                     with a letter",
                ));
            }
            None
        };
        // A schedule that stays active on the same times keeps its next due
        // time, so that an edit neither skips nor repeats a run.
        let next = match old.next_run_at {
            _ if !draft.active => None,
            Some(at) if old.active && times_kept => Some(at),
            _ => checked,
        };
        sqlx::query(
            "UPDATE scheduled_command
             SET code = $2, description = $3, company_id = $4, command = $5, input = $6,
                 cron = $7, time_zone = $8, run_as = $9, active = $10, next_run_at = $11,
                 scopes = CASE WHEN $12 THEN $13 ELSE scopes END, updated_at = now()
             WHERE id = $1",
        )
        .bind(input.id)
        .bind(draft.code.trim())
        .bind(&draft.description)
        .bind(draft.company_id)
        .bind(&draft.command)
        .bind(Value::Object(draft.input.clone()))
        .bind(draft.cron.trim())
        .bind(draft.time_zone.trim())
        .bind(draft.run_as)
        .bind(draft.active)
        .bind(next)
        // Whoever changes what it runs, when or as whom sets its scopes.
        .bind(acts)
        .bind(scopes_of(ctx))
        .execute(&mut *ctx.conn)
        .await
        .map_err(|error| duplicate(error, &draft.code))?;
        view(ctx, input.id).await
    }
}

// ----------------------------------------------------------------- delete

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdInput {
    /// The schedule.
    id: Uuid,
}

struct Delete;

#[async_trait]
impl Command for Delete {
    type Input = IdInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "schedule.delete",
            "Delete a schedule and the record of its runs. What its runs did stays in the \
             audit log. Takes schedule:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Delete schedule")
        .resource("schedule")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Value> {
        ctx.actor.require_global(MANAGE)?;
        ctx.touch("scheduled_command", input.id);
        let deleted = sqlx::query("DELETE FROM scheduled_command WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?
            .rows_affected();
        if deleted == 0 {
            return Err(Error::not_found("schedule"));
        }
        Ok(json!({ "id": input.id, "deleted": true }))
    }
}

// ---------------------------------------------------------------- run_now

struct RunNow;

#[async_trait]
impl Command for RunNow {
    type Input = IdInput;
    type Output = Schedule;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "schedule.run_now",
            "Make an active schedule due now: a server runs it on its next pass, and it then \
             goes on at its usual times. Takes schedule:manage for all companies and the right \
             to run as its user.",
        )
        .permission(MANAGE)
        .label("Run now")
        .resource("schedule")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Schedule> {
        ctx.actor.require_global(MANAGE)?;
        no_acting(ctx)?;
        ctx.touch("scheduled_command", input.id);
        let old = stored(ctx, input.id).await?;
        if !old.active {
            return Err(Error::state(
                "the schedule is inactive; make it active with a user to run as first",
            ));
        }
        if let Some(run_as) = old.run_as {
            may_run_as(ctx, run_as).await?;
        }
        // A scoped credential makes due only what is capped as it is: it
        // must not set off a run with more rights than it has.
        if ctx.actor.scopes.is_some() {
            let kept: Option<Value> =
                sqlx::query_scalar("SELECT scopes FROM scheduled_command WHERE id = $1")
                    .bind(input.id)
                    .fetch_one(&mut *ctx.conn)
                    .await?;
            if kept != scopes_of(ctx) {
                return Err(Error::forbidden(
                    "a scoped token may run now only a schedule set up with the same scopes",
                ));
            }
        }
        sqlx::query("UPDATE scheduled_command SET next_run_at = now() WHERE id = $1")
            .bind(input.id)
            .execute(&mut *ctx.conn)
            .await?;
        view(ctx, input.id).await
    }
}

// ---------------------------------------------------------------- reading

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Text to look for in the code, the description and the command.
    q: Option<String>,
    /// Only active schedules (true) or only inactive ones (false).
    active: Option<bool>,
    /// Only the schedules installed from this module's defaults.
    module: Option<String>,
    /// Only the schedules for this company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Schedules to skip, for paging.
    offset: Option<i64>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Page<Schedule>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "schedule.list",
            "The schedules, by code, with when each runs next and how its last run went. \
             Takes schedule:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Schedules")
        .resource("schedule")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<Schedule>> {
        ctx.actor.require_global(MANAGE)?;
        let q = input
            .q
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(like_pattern);
        const WHERE: &str = "($1::text IS NULL OR s.code ILIKE $1 OR s.command ILIKE $1
                  OR s.description ILIKE $1)
             AND ($2::bool IS NULL OR s.active = $2)
             AND ($3::text IS NULL OR s.module = $3)
             AND ($4::uuid IS NULL OR s.company_id = $4)";
        let total: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM scheduled_command s WHERE {WHERE}"
        ))
        .bind(&q)
        .bind(input.active)
        .bind(&input.module)
        .bind(input.company_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let items = sqlx::query_as(&format!(
            "{VIEW} WHERE {WHERE} ORDER BY s.code LIMIT $5 OFFSET $6"
        ))
        .bind(&q)
        .bind(input.active)
        .bind(&input.module)
        .bind(input.company_id)
        .bind(ctx.actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Page { items, total })
    }
}

/// One run of a schedule.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct ScheduleRun {
    pub id: Uuid,
    pub schedule_id: Uuid,
    pub code: String,
    /// The due time the run was for.
    pub scheduled_for: DateTime<Utc>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// ok, error, approval (the command waits for approval) or skipped
    /// (its user is inactive).
    pub outcome: String,
    /// Further due times that had passed and were folded into this run.
    pub missed: i32,
    pub error: Option<String>,
    /// Such as the approval request the command waits in.
    pub audit_note: Option<Value>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunsInput {
    /// Only the runs of this schedule.
    schedule_id: Option<Uuid>,
    /// Only runs with this outcome: ok, error, approval or skipped.
    outcome: Option<String>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Runs to skip, for paging.
    offset: Option<i64>,
}

struct Runs;

#[async_trait]
impl Command for Runs {
    type Input = RunsInput;
    type Output = Page<ScheduleRun>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "schedule.runs",
            "The runs of schedules, latest first: when, how each went, and how many missed due \
             times each stands for. Takes schedule:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Schedule runs")
        .resource("schedule")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RunsInput) -> Result<Page<ScheduleRun>> {
        ctx.actor.require_global(MANAGE)?;
        const WHERE: &str = "($1::uuid IS NULL OR r.schedule_id = $1)
             AND ($2::text IS NULL OR r.outcome = $2)";
        let total: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM schedule_run r WHERE {WHERE}"
        ))
        .bind(input.schedule_id)
        .bind(&input.outcome)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let items = sqlx::query_as(&format!(
            "SELECT r.id, r.schedule_id, s.code, r.scheduled_for, r.started_at, r.finished_at,
                    r.outcome, r.missed, r.error, r.audit_note
             FROM schedule_run r JOIN scheduled_command s ON s.id = r.schedule_id
             WHERE {WHERE}
             ORDER BY r.started_at DESC, r.id LIMIT $3 OFFSET $4"
        ))
        .bind(input.schedule_id)
        .bind(&input.outcome)
        .bind(ctx.actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Page { items, total })
    }
}

/// A default schedule a module offers.
#[derive(Debug, Serialize, JsonSchema)]
pub struct DefaultSchedule {
    pub module: String,
    pub code: String,
    pub command: String,
    pub input: Value,
    pub cron: String,
    pub time_zone: String,
    /// Installed once per company.
    pub per_company: bool,
    pub description: String,
    /// The codes of the schedules installed from it.
    pub installed: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DefaultsInput {
    /// Only this module's.
    module: Option<String>,
}

struct Defaults;

#[async_trait]
impl Command for Defaults {
    type Input = DefaultsInput;
    type Output = Vec<DefaultSchedule>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "schedule.defaults",
            "The schedules the modules offer, and which are installed. Install one with \
             schedule.install_default. Takes schedule:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Default schedules")
        .resource("schedule")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DefaultsInput) -> Result<Vec<DefaultSchedule>> {
        ctx.actor.require_global(MANAGE)?;
        let installed: Vec<(String, String)> = sqlx::query_as(
            "SELECT module, code FROM scheduled_command WHERE module IS NOT NULL ORDER BY code",
        )
        .fetch_all(&mut *ctx.conn)
        .await?;
        let registry = ctx.kernel.registry();
        Ok(registry
            .schedules()
            .iter()
            .filter(|(module, _)| input.module.as_deref().is_none_or(|m| m == *module))
            .map(|(module, spec)| DefaultSchedule {
                module: (*module).into(),
                code: spec.code.into(),
                command: spec.command.into(),
                input: spec.input.clone(),
                cron: spec.cron.into(),
                time_zone: spec.time_zone.into(),
                per_company: spec.per_company,
                description: spec.description.into(),
                installed: installed
                    .iter()
                    .filter(|(m, code)| {
                        m == module
                            && (code == spec.code
                                || code
                                    .strip_prefix(spec.code)
                                    .is_some_and(|rest| rest.starts_with('.')))
                    })
                    .map(|(_, code)| code.clone())
                    .collect(),
            })
            .collect())
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InstallInput {
    /// The default's code, as schedule.defaults lists it.
    default: String,
    /// The company, for a default that is per company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The user it runs as: you, a service principal you own, or anyone
    /// for an administrator. Needed to make it active.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
    /// Make it active now; inactive when omitted.
    active: Option<bool>,
    /// The installed schedule's code: the default's, followed for one per
    /// company by the company's code, when omitted.
    code: Option<String>,
}

struct InstallDefault;

#[async_trait]
impl Command for InstallDefault {
    type Input = InstallInput;
    type Output = Schedule;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "schedule.install_default",
            "Install a schedule a module offers (schedule.defaults): for one company if it is \
             per company, inactive unless asked. It then is a schedule like any other. Takes \
             schedule:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Install default schedule")
        .resource("schedule")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: InstallInput) -> Result<Schedule> {
        ctx.actor.require_global(MANAGE)?;
        no_acting(ctx)?;
        let (module, spec) = ctx
            .kernel
            .registry()
            .schedules()
            .iter()
            .find(|(_, spec)| spec.code == input.default)
            .cloned()
            .ok_or_else(|| Error::field("default", "must be a default schedule"))?;
        let mut command_input = spec.input.as_object().cloned().unwrap_or_default();
        let code = match (spec.per_company, input.company_id) {
            (true, None) => {
                return Err(Error::field(
                    "company_id",
                    "must name the company: this schedule is per company",
                ));
            }
            (false, Some(_)) => {
                return Err(Error::field(
                    "company_id",
                    "must be left out: this schedule is for the installation",
                ));
            }
            (true, Some(company)) => {
                command_input.insert("company_id".into(), json!(company));
                let company_code: Option<String> =
                    sqlx::query_scalar("SELECT code FROM company WHERE id = $1")
                        .bind(company)
                        .fetch_optional(&mut *ctx.conn)
                        .await?;
                let company_code =
                    company_code.ok_or_else(|| Error::field("company_id", "must be a company"))?;
                let suffix: String = company_code
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || "_.-".contains(c) {
                            c
                        } else {
                            '-'
                        }
                    })
                    .collect();
                format!("{}.{suffix}", spec.code)
            }
            (false, None) => spec.code.into(),
        };
        let draft = Draft {
            code: input.code.unwrap_or(code),
            description: Some(spec.description.into()),
            company_id: input.company_id,
            command: spec.command.into(),
            input: command_input,
            cron: spec.cron.into(),
            time_zone: spec.time_zone.into(),
            run_as: input.run_as,
            active: input.active.unwrap_or(false),
        };
        insert(ctx, draft, Some(module)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap()
    }

    #[test]
    fn a_time_skipped_in_spring_fires_once_after_the_gap() {
        // New York skips 02:00-03:00 on 8 March 2026.
        let cron = parse_cron("30 2 * * *").unwrap();
        let zone = parse_zone("America/New_York").unwrap();
        // 7 March, 02:30 EST is 07:30 UTC.
        let first = next_after(&cron, zone, utc(2026, 3, 7, 0, 0)).unwrap();
        assert_eq!(first, utc(2026, 3, 7, 7, 30));
        // 8 March has no 02:30: it fires once, at 03:00 EDT (07:00 UTC).
        let gap = next_after(&cron, zone, first).unwrap();
        assert_eq!(gap, utc(2026, 3, 8, 7, 0));
        // Then 02:30 EDT on 9 March (06:30 UTC).
        let after = next_after(&cron, zone, gap).unwrap();
        assert_eq!(after, utc(2026, 3, 9, 6, 30));
    }

    #[test]
    fn a_time_repeated_in_autumn_fires_once() {
        // New York repeats 01:00-02:00 on 1 November 2026.
        let cron = parse_cron("30 1 * * *").unwrap();
        let zone = parse_zone("America/New_York").unwrap();
        // 01:30 EDT on 1 November is 05:30 UTC.
        let first = next_after(&cron, zone, utc(2026, 11, 1, 0, 0)).unwrap();
        assert_eq!(first, utc(2026, 11, 1, 5, 30));
        // Not again at 01:30 EST (06:30 UTC) the same night: next on 2
        // November, 01:30 EST.
        let next = next_after(&cron, zone, first).unwrap();
        assert_eq!(next, utc(2026, 11, 2, 6, 30));
    }

    #[test]
    fn missed_due_times_are_counted_not_run() {
        let cron = parse_cron("0 * * * *").unwrap();
        let zone = parse_zone("UTC").unwrap();
        let due = utc(2026, 1, 1, 10, 0);
        assert_eq!(missed_between(&cron, zone, due, utc(2026, 1, 1, 10, 30)), 0);
        assert_eq!(missed_between(&cron, zone, due, utc(2026, 1, 1, 12, 0)), 2);
        assert_eq!(missed_between(&cron, zone, due, utc(2026, 1, 1, 12, 59)), 2);
    }

    #[test]
    fn cron_and_zones_are_checked() {
        assert!(parse_cron("@daily").is_ok());
        assert!(parse_cron("0 6 * * 1-5").is_ok());
        assert!(parse_cron("0 0 6 * * *").is_err(), "seconds are not taken");
        assert!(parse_cron("every day").is_err());
        assert!(parse_zone("Europe/Berlin").is_ok());
        assert!(parse_zone("Mars/Olympus").is_err());
    }

    #[test]
    fn stored_scopes_that_cannot_be_read_fail_closed() {
        assert_eq!(stored_scopes(&None).unwrap(), None);
        assert_eq!(stored_scopes(&Some(Value::Null)).unwrap(), None);
        assert_eq!(
            stored_scopes(&Some(json!(["a:read"]))).unwrap(),
            Some(vec!["a:read".to_owned()])
        );
        assert!(stored_scopes(&Some(json!("everything"))).is_err());
        assert!(stored_scopes(&Some(json!([1]))).is_err());
    }

    #[test]
    fn the_idempotency_key_names_the_schedule_and_the_due_time() {
        let id = Uuid::nil();
        assert_eq!(
            idempotency_key(id, utc(2026, 1, 1, 10, 0)),
            "schedule:00000000-0000-0000-0000-000000000000:2026-01-01T10:00:00.000000Z"
        );
    }
}
