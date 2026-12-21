//! Imports: a file of rows from another system, or one that arrives
//! regularly, turned into commands.
//!
//! `import.create` takes a file (CSV, XLSX or JSON lines, kept as a
//! payload of the import's own channel, or one a module's channel holds) and a [`Mapping`]: which
//! command each row or group of rows runs, and where each column goes in
//! its input. `import.check` runs every unit as a preview, which changes
//! nothing, and records what each would do: new, existing, update, or
//! failed and why. `import.run` runs them for real, in the background, one
//! command per unit, through the executor as the person who started the
//! run: their rights, their client policy, the audit log with the origin
//! `import:<id>`. A unit that fails opens an item in the queue
//! `kernel.import`; `import.run` with `failed_only` runs those again, and
//! `import.error_file` hands back the failed rows with their errors as CSV
//! to put right.
//!
//! A mapping with a `key` makes each create `$external_key`: a file run a
//! second time finds what the first run created and skips it, or updates
//! it (`on_existing: update`). The run's units carry idempotency keys of
//! their own, so a run cut short by a restart resumes where it stopped and
//! replays what had committed instead of doing it twice.
//!
//! The work is done by [`work`]: the background job `import.work` starts
//! it for every import that is checking or running and that no server
//! holds. A server holds an import while its lease lasts; a server that
//! stops lets it lapse, and another takes the import up from the unit it
//! had reached.

mod duplicates;
mod guess;
pub mod mapping;
mod opening;
mod practice;
mod read;
mod undo;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub use mapping::{Mapping, RowError};
pub use practice::{MAINTENANCE_URL, set_maintenance_url};
use read::{Format, Sheet};

use crate::command::{Command, CommandSpec, Ctx, DynCommand, Options, Origin, View, command};
use crate::queue::{self, NewItem, QueueMeta, Severity, Suggestion};
use crate::{Actor, Kernel};
use sha2::{Digest, Sha256};

/// The channel of the payloads an import keeps the files it was given
/// in: the kernel's own, as attachments', not one a module declares, so
/// `payload.*` reads none of them.
pub const CHANNEL: &str = "import";
/// The queue failed rows go to.
pub const QUEUE: &str = "kernel.import";
/// The largest import file.
pub const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;
/// The most rows one import file holds.
pub const MAX_ROWS: usize = 100_000;
/// What starting, checking, running and stopping an import takes, for its
/// company (for any company when it is for none).
pub const RUN: &str = "import:run";
/// What seeing other people's imports takes.
pub const READ: &str = "import:read";
/// How long a server holds an import without a sign of progress.
const LEASE_SECONDS: f64 = 120.0;
/// How many imports one server works on at once.
const MAX_WORKERS: usize = 2;
/// The most errors `import.get` lists.
const MAX_ERRORS: i64 = 500;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![
        command(Create),
        command(Check),
        command(RunImport),
        command(Stop),
        command(Get),
        command(List),
        command(ErrorFile),
        command(undo::UndoCheck),
        command(undo::Undo),
        command(guess::GuessMapping),
        command(opening::OpeningCheck),
        command(practice::PracticeWipe),
    ]
}

pub(crate) fn queues() -> Vec<QueueMeta> {
    vec![QueueMeta::new(
        QUEUE,
        "Import rows that failed",
        "Rows of an import whose command failed: put the cause right (the data, a missing \
         record, a right) and run the import again with failed_only, or download the error \
         file, correct it and import that.",
        READ,
        RUN,
    )]
}

pub(crate) fn jobs() -> Vec<Arc<dyn crate::jobs::Job>> {
    vec![Arc::new(WorkJob)]
}

// ------------------------------------------------------------------ jobs

#[derive(Debug, Clone, sqlx::FromRow)]
struct JobRow {
    id: Uuid,
    company_id: Option<Uuid>,
    payload_id: Uuid,
    format: String,
    sheet: Option<String>,
    delimiter: Option<String>,
    mapping: Value,
    mapping_id: Option<Uuid>,
    state: String,
    phase: Option<String>,
    failed_only: bool,
    row_count: i32,
    unit_count: i32,
    next_unit: i32,
    run_no: i32,
    error: Option<String>,
    run_as: Uuid,
    scopes: Option<Value>,
    acting_user_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    filename: Option<String>,
    /// The file's channel, company and sender: who may read it.
    channel: String,
    file_company: Option<Uuid>,
    received_by: Uuid,
}

const SELECT: &str = "SELECT j.id, j.company_id, j.payload_id, j.format, j.sheet, j.delimiter,
        j.mapping, j.mapping_id, j.state, j.phase, j.failed_only, j.row_count, j.unit_count,
        j.next_unit, j.run_no, j.error, j.run_as, j.scopes, j.acting_user_id, j.created_at,
        j.started_at, j.finished_at, p.filename, p.channel, p.company_id AS file_company,
        p.received_by
    FROM import_job j JOIN payload p ON p.id = j.payload_id";

/// How many units of the last check, or of the last run, came to what.
pub type Counts = BTreeMap<String, i64>;

/// The errors of one unit.
#[derive(Debug, Serialize, JsonSchema)]
pub struct UnitErrors {
    /// The unit, from 0, in the order of the file.
    pub unit: i32,
    /// The lines of the file it was made of.
    pub lines: Vec<i32>,
    pub errors: Vec<RowError>,
}

/// An import as its commands return it.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ImportView {
    pub id: Uuid,
    pub company_id: Option<Uuid>,
    /// The file, a payload.
    pub payload_id: Uuid,
    pub filename: Option<String>,
    pub format: String,
    pub sheet: Option<String>,
    /// `ready`, `checking`, `checked`, `running`, `paused`, `done`,
    /// `cancelled`, `failed` (the file could not be used; see `error`) or
    /// `stopped` (the person it runs as can no longer run it; see
    /// `error`).
    pub state: String,
    /// What the import is doing or last did: `check` or `run`.
    pub phase: Option<String>,
    /// The run takes only the units that failed in the run before.
    pub failed_only: bool,
    /// Rows of the file, without the header.
    pub rows: i32,
    /// Commands the rows make: one per row, or per group.
    pub units: i32,
    /// How many units the current phase has done.
    pub done: i32,
    /// What the units of the last check would do: `new`, `existing`,
    /// `update`, `approval`, `failed`.
    pub checked: Counts,
    /// What the units of the last run did: `created`, `existing`,
    /// `updated`, `approval`, `failed`.
    pub outcome: Counts,
    pub error: Option<String>,
    /// Whose rights the import runs with: who last checked or ran it.
    pub run_as: Uuid,
    pub mapping: Value,
    pub mapping_id: Option<Uuid>,
    /// A digest of what the import would do: its file and its mapping.
    /// Someone other than the person it last ran as gives it to
    /// `import.check` and `import.run`, to say they have seen the mapping
    /// they are about to run with their own rights.
    pub mapping_digest: String,
    /// The commands each unit's record goes through after the unit's own
    /// command, in order (the mapping's `then`). A check does not preview
    /// them: they act on what it rolls back.
    pub then: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// The errors of the last run, else of the last check, first units
    /// first.
    pub errors: Vec<UnitErrors>,
    /// What undoing the units came to: `undone`, `failed`. Empty until
    /// the import is undone (import.undo).
    pub undone: Counts,
    /// Units the last check found may duplicate a record that exists or
    /// another unit of the file, first units first: suggestions for a
    /// person to look at, never merged. See import.check.
    pub duplicates: Vec<duplicates::DuplicateRow>,
    /// The file's columns: when the import is created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub columns: Option<Vec<String>>,
    /// The input the first unit makes, or why it cannot: when the import
    /// is created, to see that the mapping says what was meant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample: Option<Value>,
}

fn may_see(actor: &Actor, job: &JobRow) -> bool {
    job.run_as == actor.user_id
        || match job.company_id {
            Some(company) => actor.can(READ, company) || actor.can(RUN, company),
            None => actor.can_global(READ) || actor.can_global(RUN),
        }
}

/// May the caller read a stored file: one an import kept (its own channel),
/// or one on a module's channel, with that channel's permission for its
/// company (for one of no company, as its sender or for all companies).
fn may_read_file(
    registry: &crate::Registry,
    actor: &Actor,
    channel: &str,
    company: Option<Uuid>,
    received_by: Uuid,
) -> bool {
    match (registry.payload_channel(channel), company) {
        (None, _) if channel != CHANNEL => false,
        (None, Some(company)) => actor.can(RUN, company),
        (Some(declared), Some(company)) => actor.can(&declared.permission, company),
        (Some(declared), None) => {
            received_by == actor.user_id || actor.can_global(&declared.permission)
        }
        (None, None) => received_by == actor.user_id,
    }
}

/// May the caller see an import, file included: the import, and for a
/// file a module's channel holds, that channel's permission too, as
/// `import.create` asked of whoever made it.
fn may_see_all(registry: &crate::Registry, actor: &Actor, job: &JobRow) -> bool {
    may_see(actor, job)
        && (job.channel == CHANNEL
            || may_read_file(
                registry,
                actor,
                &job.channel,
                job.file_company,
                job.received_by,
            ))
}

/// The digest of an import's file and mapping: see
/// [`ImportView::mapping_digest`].
fn digest_of(job: &JobRow) -> String {
    let text = format!(
        "{}\n{}\n{}\n{}\n{}",
        job.payload_id,
        job.format,
        job.sheet.as_deref().unwrap_or_default(),
        job.delimiter.as_deref().unwrap_or_default(),
        job.mapping
    );
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn then_of(mapping: &Value) -> Vec<String> {
    mapping["then"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn may_control(actor: &Actor, job: &JobRow) -> bool {
    match job.company_id {
        Some(company) => actor.can(RUN, company),
        None => (job.run_as == actor.user_id && actor.can_any(RUN)) || actor.can_global(RUN),
    }
}

/// An import the caller may see, locked when `lock`; otherwise not found.
async fn load(ctx: &mut Ctx<'_>, id: Uuid, lock: bool) -> Result<JobRow> {
    let sql = if lock {
        format!("{SELECT} WHERE j.id = $1 FOR NO KEY UPDATE OF j")
    } else {
        format!("{SELECT} WHERE j.id = $1")
    };
    let job: Option<JobRow> = sqlx::query_as(&sql)
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    match job {
        Some(job) if may_see_all(ctx.kernel.registry(), ctx.actor, &job) => {
            ctx.touch("import_job", id);
            Ok(job)
        }
        _ => Err(Error::not_found("import")),
    }
}

async fn controlled(ctx: &mut Ctx<'_>, id: Uuid) -> Result<JobRow> {
    let job = load(ctx, id, true).await?;
    if !may_control(ctx.actor, &job) {
        return Err(Error::forbidden(format!(
            "checking, running or stopping this import takes {RUN} for its company"
        )));
    }
    Ok(job)
}

/// An import the caller is about to check or run, which then runs as
/// them: someone other than the person it last ran as (who made it, at
/// first) confirms the mapping they run with the digest `import.get`
/// shows, so that nobody runs a mapping set up by another unseen.
async fn startable(ctx: &mut Ctx<'_>, id: Uuid, digest: Option<&str>) -> Result<JobRow> {
    let job = controlled(ctx, id).await?;
    if job.run_as != ctx.actor.user_id {
        let expected = digest_of(&job);
        match digest {
            Some(given) if given.trim().eq_ignore_ascii_case(&expected) => {}
            Some(_) => {
                return Err(Error::field(
                    "mapping_digest",
                    "is not the import's: its file or mapping is not the one you saw; \
                     look at it again with import.get",
                ));
            }
            None => {
                return Err(Error::field(
                    "mapping_digest",
                    "is needed: the import was set up by someone else, and runs with your \
                     rights; give the mapping_digest import.get shows once you have looked \
                     at its mapping and its then commands",
                ));
            }
        }
    }
    Ok(job)
}

async fn view(ctx: &mut Ctx<'_>, job: JobRow, errors: i64) -> Result<ImportView> {
    let duplicates = duplicates::listed(ctx, &job, errors.clamp(0, MAX_ERRORS)).await?;
    let conn = &mut *ctx.conn;
    let digest = digest_of(&job);
    let then = then_of(&job.mapping);
    let counts = |column: &'static str| {
        format!(
            "SELECT {column}, count(*) FROM import_row
             WHERE job_id = $1 AND {column} IS NOT NULL GROUP BY {column}"
        )
    };
    let checked: Vec<(String, i64)> = sqlx::query_as(&counts("checked"))
        .bind(job.id)
        .fetch_all(&mut *conn)
        .await?;
    let outcome: Vec<(String, i64)> = sqlx::query_as(&counts("outcome"))
        .bind(job.id)
        .fetch_all(&mut *conn)
        .await?;
    // The run's errors once it has run, else the check's.
    let (column, list) = if outcome.is_empty() {
        ("checked", "check_errors")
    } else {
        ("outcome", "errors")
    };
    let rows: Vec<(i32, Vec<i32>, Option<Value>)> = sqlx::query_as(&format!(
        "SELECT unit, lines, {list} FROM import_row
         WHERE job_id = $1 AND {column} = 'failed' ORDER BY unit LIMIT $2"
    ))
    .bind(job.id)
    .bind(errors.clamp(0, MAX_ERRORS))
    .fetch_all(&mut *conn)
    .await?;
    let errors = rows
        .into_iter()
        .map(|(unit, lines, errors)| UnitErrors {
            unit,
            lines,
            errors: errors
                .and_then(|e| serde_json::from_value(e).ok())
                .unwrap_or_default(),
        })
        .collect();
    let undone: Vec<(String, i64)> = sqlx::query_as(&counts("undo"))
        .bind(job.id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(ImportView {
        id: job.id,
        company_id: job.company_id,
        payload_id: job.payload_id,
        filename: job.filename,
        format: job.format,
        sheet: job.sheet,
        state: job.state,
        phase: job.phase,
        failed_only: job.failed_only,
        rows: job.row_count,
        units: job.unit_count,
        done: job.next_unit,
        checked: checked.into_iter().collect(),
        outcome: outcome.into_iter().collect(),
        error: job.error,
        run_as: job.run_as,
        mapping_digest: digest,
        then,
        mapping: job.mapping,
        mapping_id: job.mapping_id,
        created_at: job.created_at,
        started_at: job.started_at,
        finished_at: job.finished_at,
        errors,
        undone: undone.into_iter().collect(),
        duplicates,
        columns: None,
        sample: None,
    })
}

async fn reload(ctx: &mut Ctx<'_>, id: Uuid) -> Result<ImportView> {
    let job = load(ctx, id, false).await?;
    view(ctx, job, 50).await
}

fn parse_format(job: &JobRow) -> Result<Format> {
    Format::parse(&job.format).ok_or_else(|| Error::internal("an import of an unknown format"))
}

fn delimiter_byte(text: Option<&str>) -> Result<Option<u8>> {
    match text {
        None => Ok(None),
        Some(text) => match text.as_bytes() {
            [byte] if byte.is_ascii() && !byte.is_ascii_alphanumeric() => Ok(Some(*byte)),
            _ => Err(Error::field(
                "delimiter",
                "is one character that is not a letter or a digit, such as ; or a tab",
            )),
        },
    }
}

/// The rows of an import's file.
async fn sheet_of(conn: &mut crate::PgConnection, job: &JobRow) -> Result<Sheet> {
    let bytes = crate::payload::content(conn, job.payload_id).await?;
    read_file(
        bytes,
        parse_format(job)?,
        job.sheet.clone(),
        delimiter_byte(job.delimiter.as_deref())?,
    )
    .await
}

/// Read a file's rows off the async workers: parsing a large file is
/// work for a blocking thread.
async fn read_file(
    bytes: Vec<u8>,
    format: Format,
    sheet: Option<String>,
    delimiter: Option<u8>,
) -> Result<Sheet> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(too_big(bytes.len()));
    }
    tokio::task::spawn_blocking(move || {
        read::read(&bytes, format, sheet.as_deref(), delimiter, MAX_ROWS)
    })
    .await
    .map_err(Error::internal)?
}

fn too_big(size: usize) -> Error {
    Error::validation(format!(
        "the file is {size} bytes; an import takes at most {MAX_FILE_BYTES}"
    ))
}

fn mapping_of(job: &JobRow) -> Result<Mapping> {
    serde_json::from_value(job.mapping.clone())
        .map_err(|_| Error::state("the import's mapping cannot be read"))
}

/// Check a mapping when an `import_mapping` record is written.
pub(crate) fn validate_mapping(
    registry: &crate::Registry,
    data: &serde_json::Map<String, Value>,
) -> Result<()> {
    let Some(value) = data.get("mapping") else {
        return Ok(());
    };
    let mapping: Mapping = serde_path_to_error::deserialize(value.clone()).map_err(|error| {
        Error::field(
            "mapping",
            format!("cannot be read at {}: {}", error.path(), error.inner()),
        )
    })?;
    mapping.check(registry, None)
}

// --------------------------------------------------------------- create

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveAs {
    /// A short code for the mapping: lowercase letters, digits, `_`, `.`
    /// and `-`.
    code: String,
    /// What the mapping is for.
    name: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    /// A file already stored: one an earlier import kept, or one on a
    /// module's payload channel whose files you may read. Give this,
    /// `content` or `content_base64`.
    payload_id: Option<Uuid>,
    /// The file as text: CSV or JSON lines.
    content: Option<String>,
    /// The file, base64-encoded: for XLSX, or text that is not UTF-8.
    content_base64: Option<String>,
    /// The file's name; its extension gives the format when `format` is
    /// not given.
    filename: Option<String>,
    /// `csv`, `xlsx` or `jsonl`. From the file's name when omitted.
    format: Option<String>,
    /// For XLSX: the sheet to read; the first when omitted.
    sheet: Option<String>,
    /// For CSV: the character between cells; the one the header line uses
    /// most of comma, semicolon, tab and bar when omitted.
    delimiter: Option<String>,
    /// The company the import is for: who may see and run it follows from
    /// it. The rows name their own companies in their inputs.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// How the rows become commands. Give this or `mapping_code`.
    mapping: Option<Value>,
    /// The code of a saved mapping (an `import_mapping` record).
    mapping_code: Option<String>,
    /// Save `mapping` as an `import_mapping` record for the next file of
    /// the same shape.
    save_as: Option<SaveAs>,
}

struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = ImportView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "import.create",
            "Create an import from a file (CSV, XLSX or JSON lines) and a mapping: the command \
             each row, or each group of rows, runs (any create, update or upsert, documents \
             with lines included), and where each column goes in its input, with constants, \
             trimming, dates, decimal commas, value maps and $external references for links. \
             Nothing runs yet: the import is ready to check (import.check) and run \
             (import.run). Returns the file's columns and the input the first rows make.",
        )
        .permission(RUN)
        .label("New import")
        .resource("import")
        .target(false)
        .redact(&["content", "content_base64"])
        .max_input_bytes(MAX_FILE_BYTES / 3 * 4 + 64 * 1024)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<ImportView> {
        use base64::Engine as _;
        match input.company_id {
            Some(company) => ctx.actor.require(RUN, company)?,
            None => ctx.actor.require_any(RUN)?,
        }
        let delimiter = delimiter_byte(input.delimiter.as_deref())?;

        // The file: stored now, or stored before by the caller.
        let bytes = match (input.content, input.content_base64) {
            (Some(text), None) => Some(text.into_bytes()),
            (None, Some(encoded)) => Some(
                base64::engine::general_purpose::STANDARD
                    .decode(encoded.trim())
                    .map_err(|_| Error::field("content_base64", "is not valid base64"))?,
            ),
            (None, None) => None,
            (Some(_), Some(_)) => {
                return Err(Error::validation(
                    "give content or content_base64, not both",
                ));
            }
        };
        let (payload_id, bytes) = match (bytes, input.payload_id) {
            (Some(bytes), None) => {
                if bytes.len() > MAX_FILE_BYTES {
                    return Err(too_big(bytes.len()));
                }
                let id = keep_file(ctx, input.company_id, &bytes, input.filename.clone()).await?;
                (id, bytes)
            }
            (None, Some(id)) => {
                let info = crate::payload::info(ctx.conn, id).await?;
                // A file kept by an import before, or one stored on a
                // module's channel whose files the caller may read: a
                // partner's file that arrives on a schedule.
                let readable = may_read_file(
                    ctx.kernel.registry(),
                    ctx.actor,
                    &info.channel,
                    info.company_id,
                    info.received_by,
                );
                if !readable {
                    return Err(Error::field("payload_id", "names no file you may import"));
                }
                if info.size < 0 || info.size as usize > MAX_FILE_BYTES {
                    return Err(Error::field(
                        "payload_id",
                        format!(
                            "is a file of {} bytes; an import takes at most {MAX_FILE_BYTES}",
                            info.size
                        ),
                    ));
                }
                if info.company_id.is_some() && info.company_id != input.company_id {
                    return Err(Error::field(
                        "payload_id",
                        "is a file for another company than the import's",
                    ));
                }
                ctx.touch("payload", id);
                (id, crate::payload::content(ctx.conn, id).await?)
            }
            (None, None) => {
                return Err(Error::validation(
                    "give the file: payload_id, content or content_base64",
                ));
            }
            (Some(_), Some(_)) => {
                return Err(Error::validation(
                    "give payload_id or the content, not both",
                ));
            }
        };
        let filename: Option<String> =
            sqlx::query_scalar("SELECT filename FROM payload WHERE id = $1")
                .bind(payload_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let format = match (&input.format, &filename) {
            (Some(format), _) => Format::parse(format)
                .ok_or_else(|| Error::field("format", "must be csv, xlsx or jsonl"))?,
            (None, Some(name)) => Format::of_filename(name).ok_or_else(|| {
                Error::field("format", "is needed: the file's name does not say it")
            })?,
            (None, None) => {
                return Err(Error::field(
                    "format",
                    "is needed when the file has no name",
                ));
            }
        };
        let sheet = read_file(bytes, format, input.sheet.clone(), delimiter).await?;

        // The mapping: given, or saved before.
        let (mapping, mut mapping_id) = match (input.mapping, input.mapping_code) {
            (Some(mapping), None) => (mapping, None),
            (None, Some(code)) => {
                let id: Option<Uuid> =
                    sqlx::query_scalar("SELECT id FROM import_mapping WHERE code = $1")
                        .bind(code.trim())
                        .fetch_optional(&mut *ctx.conn)
                        .await?;
                let record = match id {
                    Some(id) => crate::entity::get(ctx, "import_mapping", id).await.ok(),
                    None => None,
                };
                let Some(record) = record else {
                    return Err(Error::field(
                        "mapping_code",
                        format!("names no saved mapping: {code}"),
                    ));
                };
                (record["mapping"].clone(), id)
            }
            _ => {
                return Err(Error::validation(
                    "give mapping or mapping_code, one of the two",
                ));
            }
        };
        let parsed: Mapping = serde_path_to_error::deserialize(mapping.clone()).map_err(|e| {
            Error::field(
                "mapping",
                format!("cannot be read at {}: {}", e.path(), e.inner()),
            )
        })?;
        parsed.check(ctx.kernel.registry(), Some(&sheet.columns))?;
        if let Some(save) = input.save_as {
            let saved = crate::entity::create(
                ctx,
                "import_mapping",
                json!({ "code": save.code, "name": save.name, "mapping": mapping }),
            )
            .await
            .map_err(|e| match e {
                Error::Validation(_) => e.with_field("save_as"),
                other => other,
            })?;
            mapping_id = saved["id"].as_str().and_then(|s| Uuid::parse_str(s).ok());
        }

        let units = parsed.units(&sheet);
        let sample = units.first().map(|unit| match parsed.build(&sheet, unit) {
            Ok((input, _)) => json!({ "command": parsed.command, "input": input }),
            Err(errors) => json!({ "command": parsed.command, "errors": errors }),
        });
        let id = new_id();
        sqlx::query(
            "INSERT INTO import_job (id, company_id, payload_id, format, sheet, delimiter,
                                     mapping, mapping_id, row_count, unit_count, run_as,
                                     scopes, acting_user_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(id)
        .bind(input.company_id)
        .bind(payload_id)
        .bind(format.as_str())
        .bind(&input.sheet)
        .bind(delimiter.map(|b| (b as char).to_string()))
        .bind(&mapping)
        .bind(mapping_id)
        .bind(sheet.rows.len() as i32)
        .bind(units.len() as i32)
        .bind(ctx.actor.user_id)
        .bind(ctx.actor.scopes.as_ref().map(|s| json!(s)))
        .bind(ctx.actor.acting_user_id())
        .execute(&mut *ctx.conn)
        .await?;
        let mut view = reload(ctx, id).await?;
        view.columns = Some(sheet.columns);
        view.sample = sample;
        Ok(view)
    }
}

// --------------------------------------------------- check, run, stop

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CheckInput {
    /// The import.
    id: Uuid,
    /// The import's `mapping_digest`, as `import.get` shows it: needed when
    /// someone else set the import up or last ran it.
    mapping_digest: Option<String>,
}

/// Make the caller the one the import runs as, and take it from any
/// server that holds it: a server still working on it stops at its next
/// unit.
async fn start(ctx: &mut Ctx<'_>, id: Uuid, set: &str) -> Result<()> {
    sqlx::query(&format!(
        "UPDATE import_job SET run_as = $2, scopes = $3, acting_user_id = $4,
             lease_token = NULL, lease_until = NULL, error = NULL, finished_at = NULL,
             started_at = now(), {set}
         WHERE id = $1"
    ))
    .bind(id)
    .bind(ctx.actor.user_id)
    .bind(ctx.actor.scopes.as_ref().map(|s| json!(s)))
    .bind(ctx.actor.acting_user_id())
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

fn busy(job: &JobRow, what: &str) -> Result<()> {
    match job.state.as_str() {
        "checking" | "running" => Err(Error::state(format!(
            "the import is {}; stop it (import.stop) before you {what} it",
            job.state
        ))),
        "cancelled" => Err(Error::state(format!(
            "the import was cancelled: nothing more is done with it; create a new one to {what} the file"
        ))),
        "undoing" => Err(Error::state(format!(
            "the import is being undone; wait until it is before you {what} it"
        ))),
        "undone" => Err(Error::state(format!(
            "the import was undone: create a new one to {what} the file again"
        ))),
        _ if job.phase.as_deref() == Some("undo") => Err(Error::state(format!(
            "the import is part undone: finish undoing it (import.undo) before you {what} it"
        ))),
        _ => Ok(()),
    }
}

struct Check;

#[async_trait]
impl Command for Check {
    type Input = CheckInput;
    type Output = ImportView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "import.check",
            "Check every row of an import without changing anything: each unit's command is \
             run as a preview, with your rights, and rolled back. Runs in the background; \
             import.get shows how far it got, what each unit would do (new, existing, update) \
             and every error with its line, column and field. The mapping's then commands are \
             listed (then) but not previewed. A paused check resumes. An import someone else \
             set up takes its mapping_digest from import.get.",
        )
        .permission(RUN)
        .label("Check")
        .resource("import")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CheckInput) -> Result<ImportView> {
        let job = startable(ctx, input.id, input.mapping_digest.as_deref()).await?;
        busy(&job, "check")?;
        let resume = job.state == "paused" && job.phase.as_deref() == Some("check");
        if !resume {
            sqlx::query(
                "UPDATE import_row SET checked = NULL, check_errors = NULL WHERE job_id = $1",
            )
            .bind(job.id)
            .execute(&mut *ctx.conn)
            .await?;
        }
        start(
            ctx,
            job.id,
            if resume {
                "state = 'checking'"
            } else {
                "state = 'checking', phase = 'check', next_unit = 0, failed_only = false"
            },
        )
        .await?;
        reload(ctx, job.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RunInput {
    /// The import.
    id: Uuid,
    /// Run only the units that failed in the last run: once their cause is
    /// put right.
    #[serde(default)]
    failed_only: bool,
    /// The import's `mapping_digest`, as `import.get` shows it: needed when
    /// someone else set the import up or last ran it.
    mapping_digest: Option<String>,
}

struct RunImport;

#[async_trait]
impl Command for RunImport {
    type Input = RunInput;
    type Output = ImportView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "import.run",
            "Run an import: each unit's command runs through the executor, in the background, \
             with your rights, and is audited with the origin import:<id>. With a key in the \
             mapping, running a file again creates nothing twice: a record already imported \
             is skipped or updated, as the mapping says. A unit that fails opens an item in \
             the queue kernel.import; failed_only runs those again (a unit whose record was \
             made runs only its then commands still to run). A paused run resumes where it \
             stopped. An import someone else set up takes its mapping_digest from import.get.",
        )
        .permission(RUN)
        .label("Run")
        .resource("import")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RunInput) -> Result<ImportView> {
        let job = startable(ctx, input.id, input.mapping_digest.as_deref()).await?;
        busy(&job, "run")?;
        let resume =
            job.state == "paused" && job.phase.as_deref() == Some("run") && !input.failed_only;
        if input.failed_only && job.run_no == 0 {
            return Err(Error::field(
                "failed_only",
                "applies once the import has run: it has not",
            ));
        }
        if !resume && !input.failed_only {
            sqlx::query("UPDATE import_row SET outcome = NULL, errors = NULL WHERE job_id = $1")
                .bind(job.id)
                .execute(&mut *ctx.conn)
                .await?;
        }
        let set = if resume {
            "state = 'running'".to_owned()
        } else {
            format!(
                "state = 'running', phase = 'run', next_unit = 0, run_no = run_no + 1,
                 failed_only = {}",
                input.failed_only
            )
        };
        start(ctx, job.id, &set).await?;
        reload(ctx, job.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StopInput {
    /// The import.
    id: Uuid,
    /// Cancel it for good; otherwise it pauses, and import.check or
    /// import.run resumes it. Rows already run stay as they are either
    /// way.
    #[serde(default)]
    cancel: bool,
}

struct Stop;

#[async_trait]
impl Command for Stop {
    type Input = StopInput;
    type Output = ImportView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "import.stop",
            "Pause an import that is checking or running, or cancel an import. It stops after \
             the unit it is on; what already ran stays.",
        )
        .permission(RUN)
        .label("Stop")
        .resource("import")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: StopInput) -> Result<ImportView> {
        let job = controlled(ctx, input.id).await?;
        let state = match (job.state.as_str(), input.cancel) {
            ("checking" | "running" | "undoing", false) => "paused",
            // Undoing is finished, not cancelled: what it took back stays
            // taken back, and import.undo goes on with the rest.
            (_, true) if job.phase.as_deref() == Some("undo") && job.state != "undone" => {
                return Err(Error::state(
                    "the import is being undone: pause it, or let import.undo finish",
                ));
            }
            ("cancelled", _) => {
                ctx.no_change();
                return reload(ctx, job.id).await;
            }
            (_, true) => "cancelled",
            (other, false) => {
                return Err(Error::state(format!(
                    "the import is {other}: only one that is checking, running or being undone pauses"
                )));
            }
        };
        sqlx::query(
            "UPDATE import_job SET state = $2,
                 finished_at = CASE WHEN $2 = 'cancelled' THEN now() ELSE finished_at END
             WHERE id = $1",
        )
        .bind(job.id)
        .bind(state)
        .execute(&mut *ctx.conn)
        .await?;
        reload(ctx, job.id).await
    }
}

// ---------------------------------------------------------------- reads

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetInput {
    /// The import.
    id: Uuid,
    /// How many failed units to list, 50 when omitted, 500 at most.
    errors: Option<i64>,
}

struct Get;

#[async_trait]
impl Command for Get {
    type Input = GetInput;
    type Output = ImportView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "import.get",
            "An import: its state, how far it got, what its units would do or did, and the \
             errors of the failed units with their lines, columns and fields.",
        )
        .resource("import")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetInput) -> Result<ImportView> {
        let job = load(ctx, input.id, false).await?;
        view(ctx, job, input.errors.unwrap_or(50)).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only imports in this state.
    state: Option<String>,
    /// At most this many, newest first: 50 when omitted, 200 at most.
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
struct ListOutput {
    items: Vec<ImportView>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = ListOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "import.list",
            "Imports, newest first: your own, and those of the companies whose imports you \
             may see.",
        )
        .resource("import")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<ListOutput> {
        let limit = input.limit.unwrap_or(50).clamp(1, 200);
        let actor = ctx.actor;
        // Who may see which import, in the query: their own, those of the
        // companies they may read or run imports for, and with the right
        // for all companies, every one.
        let everything = actor.can_global(READ) || actor.can_global(RUN);
        let companies: Vec<Uuid> = actor
            .grants
            .iter()
            .filter_map(|g| g.company_id)
            .filter(|c| actor.can(READ, *c) || actor.can(RUN, *c))
            .collect();
        let mut items = vec![];
        let mut after: Option<(DateTime<Utc>, Uuid)> = None;
        // A file on a module's channel the caller may not read hides its
        // import too; that is decided per import, so read in pages.
        'pages: loop {
            let jobs: Vec<JobRow> = sqlx::query_as(&format!(
                "{SELECT} WHERE ($1::text IS NULL OR j.state = $1)
                   AND ($2 OR j.run_as = $3 OR j.company_id = ANY($4))
                   AND ($5::timestamptz IS NULL OR (j.created_at, j.id) < ($5, $6))
                 ORDER BY j.created_at DESC, j.id DESC LIMIT $7"
            ))
            .bind(&input.state)
            .bind(everything)
            .bind(actor.user_id)
            .bind(&companies)
            .bind(after.map(|a| a.0))
            .bind(after.map(|a| a.1))
            .bind(limit)
            .fetch_all(&mut *ctx.conn)
            .await?;
            let last_page = (jobs.len() as i64) < limit;
            after = jobs.last().map(|job| (job.created_at, job.id));
            for job in jobs {
                if !may_see_all(ctx.kernel.registry(), actor, &job) {
                    continue;
                }
                items.push(view(ctx, job, 0).await?);
                if items.len() as i64 >= limit {
                    break 'pages;
                }
            }
            if last_page {
                break;
            }
        }
        Ok(ListOutput { items })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ErrorFileInput {
    /// The import.
    id: Uuid,
    /// The rows that failed in the last `run` (the default once it has
    /// run) or in the last `check`.
    phase: Option<String>,
}

/// An error file.
#[derive(Serialize, JsonSchema)]
struct ErrorFileOutput {
    filename: String,
    media_type: String,
    /// Rows in the file, without the header.
    rows: usize,
    /// The file: the import's columns and an `error` column, one line per
    /// failed row, as CSV.
    content: String,
}

struct ErrorFile;

#[async_trait]
impl Command for ErrorFile {
    type Input = ErrorFileInput;
    type Output = ErrorFileOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "import.error_file",
            "The rows of an import that failed, as CSV: the file's columns as they came and an \
             error column saying what went wrong. Correct them and import the file again.",
        )
        .label("Error file")
        .resource("import")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ErrorFileInput) -> Result<ErrorFileOutput> {
        let job = load(ctx, input.id, false).await?;
        let (column, list) = match input.phase.as_deref() {
            Some("check") => ("checked", "check_errors"),
            Some("run") => ("outcome", "errors"),
            None if job.run_no > 0 => ("outcome", "errors"),
            None => ("checked", "check_errors"),
            Some(_) => return Err(Error::field("phase", "must be check or run")),
        };
        let failed: Vec<(Vec<i32>, Option<Value>)> = sqlx::query_as(&format!(
            "SELECT lines, {list} FROM import_row
             WHERE job_id = $1 AND {column} = 'failed' ORDER BY unit"
        ))
        .bind(job.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let sheet = sheet_of(ctx.conn, &job).await?;
        let by_line: BTreeMap<u32, &read::Row> =
            sheet.rows.iter().map(|row| (row.line, row)).collect();
        // Each cell as a spreadsheet shows it and never runs it: one that
        // starts like a formula is written after an apostrophe.
        let line_of = |cells: &mut dyn Iterator<Item = String>| -> String {
            let mut line = cells
                .map(|cell| crate::tabular::csv_field(&cell))
                .collect::<Vec<_>>()
                .join(",");
            line.push_str("\r\n");
            line
        };
        let mut content = line_of(&mut sheet.columns.iter().cloned().chain(["error".to_owned()]));
        let mut rows = 0;
        for (lines, errors) in failed {
            let errors: Vec<RowError> = errors
                .and_then(|e| serde_json::from_value(e).ok())
                .unwrap_or_default();
            for line in lines {
                let Some(row) = by_line.get(&(line as u32)) else {
                    continue;
                };
                let own: Vec<String> = errors
                    .iter()
                    .filter(|e| e.line.is_none() || e.line == Some(line as u32))
                    .map(describe)
                    .collect();
                let text = if own.is_empty() {
                    "another row of the same group failed".to_owned()
                } else {
                    own.join("; ")
                };
                content.push_str(&line_of(
                    &mut row.cells.iter().map(read::cell_text).chain([text]),
                ));
                rows += 1;
            }
        }
        let stem = job
            .filename
            .as_deref()
            .and_then(|name| name.rsplit_once('.').map(|(stem, _)| stem.to_owned()))
            .unwrap_or_else(|| "import".into());
        Ok(ErrorFileOutput {
            filename: format!("{stem}-errors.csv"),
            media_type: "text/csv".into(),
            rows,
            content,
        })
    }
}

/// An error as one cell of an error file says it.
fn describe(error: &RowError) -> String {
    match (&error.column, &error.field) {
        (Some(column), _) => format!("{column}: {}", error.message),
        (None, Some(field)) => format!("{field}: {}", error.message),
        (None, None) => error.message.clone(),
    }
}

// ---------------------------------------------------------------- work

/// The background job that starts work on the imports that wait for it.
struct WorkJob;

static WORKERS: AtomicUsize = AtomicUsize::new(0);

#[async_trait]
impl crate::jobs::Job for WorkJob {
    fn name(&self) -> &'static str {
        "import.work"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(5)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        // Work goes on in tasks of its own, so that a long import does not
        // hold up the other jobs; at most MAX_WORKERS at once per server.
        while WORKERS.load(Ordering::SeqCst) < MAX_WORKERS {
            let waiting: Option<Uuid> = sqlx::query_scalar(
                "SELECT id FROM import_job
                 WHERE state IN ('checking', 'running', 'undoing')
                   AND (lease_until IS NULL OR lease_until < now())
                 LIMIT 1",
            )
            .fetch_optional(kernel.pool())
            .await?;
            if waiting.is_none() {
                break;
            }
            WORKERS.fetch_add(1, Ordering::SeqCst);
            let kernel = kernel.clone();
            tokio::spawn(async move {
                if let Err(error) = work_one(&kernel, None).await {
                    tracing::error!(%error, "an import could not be worked on");
                }
                WORKERS.fetch_sub(1, Ordering::SeqCst);
            });
            // Give the task the time to take its import before looking for
            // the next.
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Ok(())
    }
}

/// Work on the imports that are checking or running and that no server
/// holds, one after the other, until none is left or `max_units` units
/// were done. Returns how many units were done. The background job does
/// this on its own; a caller that wants it now, such as a test, calls it.
pub async fn work(kernel: &Kernel, max_units: Option<usize>) -> Result<usize> {
    let mut done = 0;
    loop {
        let budget = max_units.map(|max| max.saturating_sub(done));
        if budget == Some(0) {
            return Ok(done);
        }
        match work_one(kernel, budget).await? {
            None => return Ok(done),
            Some(units) => done += units,
        }
    }
}

/// Take one import that waits and work on it. `None`: none waits.
async fn work_one(kernel: &Kernel, budget: Option<usize>) -> Result<Option<usize>> {
    let token = new_id();
    let id: Option<Uuid> = sqlx::query_scalar(
        "UPDATE import_job SET lease_token = $1,
             lease_until = now() + make_interval(secs => $2)
         WHERE id = (SELECT id FROM import_job
                     WHERE state IN ('checking', 'running', 'undoing')
                       AND (lease_until IS NULL OR lease_until < now())
                     ORDER BY created_at LIMIT 1
                     FOR NO KEY UPDATE SKIP LOCKED)
         RETURNING id",
    )
    .bind(token)
    .bind(LEASE_SECONDS)
    .fetch_optional(kernel.pool())
    .await?;
    let Some(id) = id else {
        return Ok(None);
    };
    let job: JobRow = sqlx::query_as(&format!("{SELECT} WHERE j.id = $1"))
        .bind(id)
        .fetch_one(kernel.pool())
        .await?;
    match process(kernel, &job, token, budget).await {
        Ok(units) => Ok(Some(units)),
        Err(error) => {
            // Whatever stopped the work stops the import: a file that
            // cannot be read, a person who can no longer sign in.
            let message = match &error {
                Error::Internal(_) => "the import stopped on an internal error".to_owned(),
                Error::Unauthorized => "the person it runs as can no longer sign in, or the \
                                        device they used is inactive; run it again yourself"
                    .to_owned(),
                other => other.to_string(),
            };
            tracing::warn!(import = %job.id, %error, "an import failed");
            sqlx::query(
                "UPDATE import_job SET state = 'failed', error = $3, finished_at = now(),
                     lease_token = NULL, lease_until = NULL
                 WHERE id = $1 AND lease_token = $2",
            )
            .bind(job.id)
            .bind(token)
            .bind(message)
            .execute(kernel.pool())
            .await?;
            Ok(Some(0))
        }
    }
}

/// The person an import runs as, with the rights they hold now.
async fn actor_of(kernel: &Kernel, job: &JobRow) -> Result<Actor> {
    let scopes = crate::scheduler::stored_scopes(&job.scopes)?;
    let mut actor = crate::authz::load_actor(kernel.pool(), job.run_as, scopes).await?;
    if let Some(person) = job.acting_user_id {
        actor.acting = Some(Box::new(
            crate::authz::load_actor(kernel.pool(), person, None).await?,
        ));
    }
    Ok(actor)
}

/// The person an import runs as, loaded again: `Err` with the reason when
/// they can no longer run it (no longer able to sign in, deactivated, or
/// without import:run for its company any more).
async fn runner(kernel: &Kernel, job: &JobRow) -> Result<std::result::Result<Actor, String>> {
    let actor = match actor_of(kernel, job).await {
        Ok(actor) => actor,
        Err(Error::Unauthorized) => {
            return Ok(Err(
                "the person it runs as can no longer sign in, has been \
                           deactivated, or the device they used is inactive; check or run it \
                           again yourself"
                    .to_owned(),
            ));
        }
        Err(error) => return Err(error),
    };
    let may = match job.company_id {
        Some(company) => actor.can(RUN, company),
        None => actor.can_any(RUN),
    };
    if !may {
        return Ok(Err(format!(
            "the person it runs as no longer holds {RUN} for its company; check or run it \
             again yourself"
        )));
    }
    Ok(Ok(actor))
}

/// Stop an import that can no longer go on as the person it runs as.
async fn stop_for(kernel: &Kernel, job: &JobRow, token: Uuid, reason: &str) -> Result<()> {
    tracing::warn!(import = %job.id, reason, "an import stopped");
    sqlx::query(
        "UPDATE import_job SET state = 'stopped', error = $3, finished_at = now(),
             lease_token = NULL, lease_until = NULL
         WHERE id = $1 AND lease_token = $2",
    )
    .bind(job.id)
    .bind(token)
    .bind(reason)
    .execute(kernel.pool())
    .await?;
    Ok(())
}

/// What an earlier run left of a unit: the record its command made, and,
/// when a `then` command failed, where its `then` commands go on.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Prior {
    unit: i32,
    record_id: Uuid,
    then_from: Option<i32>,
    then_status: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Check,
    Run,
}

async fn process(
    kernel: &Kernel,
    job: &JobRow,
    token: Uuid,
    budget: Option<usize>,
) -> Result<usize> {
    if job.phase.as_deref() == Some("undo") {
        return undo::process(kernel, job, token, budget).await;
    }
    let phase = match job.phase.as_deref() {
        Some("check") => Phase::Check,
        _ => Phase::Run,
    };
    let state = if phase == Phase::Check {
        "checking"
    } else {
        "running"
    };
    let mapping = mapping_of(job)?;
    let sheet = {
        let mut conn = kernel.pool().acquire().await?;
        sheet_of(&mut conn, job).await?
    };
    let units = mapping.units(&sheet);
    let resource = mapping.created_resource(kernel.registry());
    let mut actor = match runner(kernel, job).await? {
        Ok(actor) => actor,
        Err(reason) => {
            stop_for(kernel, job, token, &reason).await?;
            return Ok(0);
        }
    };
    let prior: BTreeMap<i32, Prior> = if phase == Phase::Run {
        let rows: Vec<Prior> = sqlx::query_as(
            "SELECT unit, record_id, then_from, then_status FROM import_row
             WHERE job_id = $1 AND record_id IS NOT NULL",
        )
        .bind(job.id)
        .fetch_all(kernel.pool())
        .await?;
        rows.into_iter().map(|p| (p.unit, p)).collect()
    } else {
        BTreeMap::new()
    };
    let failed: Option<BTreeSet<i32>> = if job.failed_only && phase == Phase::Run {
        let units: Vec<i32> = sqlx::query_scalar(
            "SELECT unit FROM import_row WHERE job_id = $1 AND outcome = 'failed'",
        )
        .bind(job.id)
        .fetch_all(kernel.pool())
        .await?;
        Some(units.into_iter().collect())
    } else {
        None
    };
    let mut done = 0;
    for (index, unit) in units.iter().enumerate().skip(job.next_unit as usize) {
        if budget.is_some_and(|budget| done >= budget) {
            // Let go, for whoever works on it next.
            sqlx::query(
                "UPDATE import_job SET lease_token = NULL, lease_until = NULL
                 WHERE id = $1 AND lease_token = $2",
            )
            .bind(job.id)
            .bind(token)
            .execute(kernel.pool())
            .await?;
            return Ok(done);
        }
        if failed
            .as_ref()
            .is_none_or(|failed| failed.contains(&(index as i32)))
        {
            // The person's rights as they are now, not as they were when
            // the work began: one who lost them stops the import.
            if done > 0 {
                actor = match runner(kernel, job).await? {
                    Ok(actor) => actor,
                    Err(reason) => {
                        stop_for(kernel, job, token, &reason).await?;
                        return Ok(done);
                    }
                };
            }
            let lines: Vec<i32> = unit
                .rows
                .iter()
                .map(|&r| sheet.rows[r].line as i32)
                .collect();
            let result = run_unit(
                kernel,
                &actor,
                job,
                &mapping,
                &sheet,
                unit,
                index,
                phase,
                prior.get(&(index as i32)),
            )
            .await;
            record(
                kernel,
                &actor,
                job,
                token,
                index,
                &lines,
                phase,
                &result,
                resource.as_deref(),
            )
            .await?;
            done += 1;
        }
        // Progress, and a sign of life; nothing if the import was stopped
        // or taken over meanwhile.
        let held = sqlx::query(
            "UPDATE import_job SET next_unit = $3,
                 lease_until = now() + make_interval(secs => $5)
             WHERE id = $1 AND lease_token = $2 AND state = $4",
        )
        .bind(job.id)
        .bind(token)
        .bind(index as i32 + 1)
        .bind(state)
        .bind(LEASE_SECONDS)
        .execute(kernel.pool())
        .await?
        .rows_affected();
        if held == 0 {
            sqlx::query(
                "UPDATE import_job SET lease_token = NULL, lease_until = NULL
                 WHERE id = $1 AND lease_token = $2",
            )
            .bind(job.id)
            .bind(token)
            .execute(kernel.pool())
            .await?;
            return Ok(done);
        }
    }
    // A check ends with the rows that may duplicate a record or each
    // other: suggestions, kept with the rows.
    if phase == Phase::Check {
        duplicates::find(kernel, &actor, job, &mapping, &sheet, &units).await?;
    }
    sqlx::query(
        "UPDATE import_job SET state = $3, finished_at = now(), next_unit = unit_count,
             lease_token = NULL, lease_until = NULL
         WHERE id = $1 AND lease_token = $2 AND state = $4",
    )
    .bind(job.id)
    .bind(token)
    .bind(if phase == Phase::Check {
        "checked"
    } else {
        "done"
    })
    .bind(state)
    .execute(kernel.pool())
    .await?;
    Ok(done)
}

/// What became of one unit.
struct UnitResult {
    /// For a check: `new`, `existing`, `update`, `approval`, `failed`; for
    /// a run: `created`, `existing`, `updated`, `approval`, `failed`.
    status: &'static str,
    record_id: Option<Uuid>,
    errors: Vec<RowError>,
    /// When a `then` command failed after the unit's command committed:
    /// that command's place, and what the unit's command did.
    then_from: Option<(usize, &'static str)>,
    /// For a record the run changed: what it was before, the input of the
    /// change, and the version the change left it at. Kept to undo it.
    change: Option<Change>,
}

/// See [`UnitResult::change`].
struct Change {
    before: Value,
    sent: Value,
    after_version: Option<String>,
}

impl UnitResult {
    fn failed(errors: Vec<RowError>) -> Self {
        UnitResult {
            status: "failed",
            record_id: None,
            errors,
            then_from: None,
            change: None,
        }
    }

    fn ok(status: &'static str, record_id: Option<Uuid>) -> Self {
        UnitResult {
            status,
            record_id,
            errors: vec![],
            then_from: None,
            change: None,
        }
    }
}

/// A run's status as stored, as the static text a result holds.
fn run_status(text: &str) -> &'static str {
    match text {
        "updated" => "updated",
        "existing" => "existing",
        _ => "created",
    }
}

/// An error of a command, as the rows it came from: the line of the file
/// its document line came from, and the column of its field.
fn row_errors(error: &Error, mapping: &Mapping, sheet: &Sheet, rows: &[usize]) -> Vec<RowError> {
    let json = error.to_json();
    let field = json["field"].as_str().map(str::to_owned);
    // A document line counted from 1, or an index in the field's path
    // (`body.lines.2.item_id`, counted from 0).
    let element = json["line"].as_u64().map(|n| n as usize - 1).or_else(|| {
        field
            .as_deref()
            .and_then(|f| f.split('.').find_map(|s| s.parse::<usize>().ok()))
    });
    let line = match element {
        Some(i) if i < rows.len() => Some(sheet.rows[rows[i]].line),
        _ if rows.len() == 1 => Some(sheet.rows[rows[0]].line),
        _ => None,
    };
    let column = field.as_deref().and_then(|f| mapping.column_of(f));
    let field = match (field, json["collection"].as_str()) {
        (Some(f), Some(collection)) if json["line"].is_u64() => Some(format!("{collection}.{f}")),
        (field, _) => field,
    };
    vec![RowError {
        line,
        column,
        field,
        code: json["code"].as_str().unwrap_or("validation").to_owned(),
        message: json["message"].as_str().unwrap_or_default().to_owned(),
    }]
}

fn id_of(output: &Value) -> Option<Uuid> {
    output["id"].as_str().and_then(|s| Uuid::parse_str(s).ok())
}

fn company_in(input: &Value) -> Option<Uuid> {
    [&input["company_id"], &input["data"]["company_id"]]
        .into_iter()
        .find_map(|v| v.as_str().and_then(|s| Uuid::parse_str(s).ok()))
}

#[allow(clippy::too_many_arguments)]
async fn run_unit(
    kernel: &Kernel,
    actor: &Actor,
    job: &JobRow,
    mapping: &Mapping,
    sheet: &Sheet,
    unit: &mapping::Unit,
    index: usize,
    phase: Phase,
    prior: Option<&Prior>,
) -> UnitResult {
    let preview = phase == Phase::Check;
    // The commands after the unit's own carry the run's number in their
    // keys: a later run may need them again (after an update). The
    // unit's create does not: whichever run makes the record, a later one
    // replays it instead of making it twice.
    let options = |suffix: &str| Options {
        idempotency_key: (!preview).then(|| {
            if suffix.is_empty() {
                format!("import:{}:{index}", job.id)
            } else {
                format!("import:{}:{}:{index}{suffix}", job.id, job.run_no)
            }
        }),
        preview,
        view: View::Header,
        origin: Origin::Import { id: job.id },
    };
    // A unit whose record was made, and one of whose `then` commands
    // failed: only the `then` commands from that one on run again.
    if !preview
        && let Some(Prior {
            record_id,
            then_from: Some(from),
            then_status,
            ..
        }) = prior
    {
        let status = run_status(then_status.as_deref().unwrap_or_default());
        return then(
            kernel,
            actor,
            mapping,
            sheet,
            unit,
            *record_id,
            None,
            *from as usize,
            status,
            &options,
        )
        .await;
    }
    let (input, key) = match mapping.build(sheet, unit) {
        Ok(built) => built,
        Err(errors) => return UnitResult::failed(errors),
    };
    let errors = |error: &Error| UnitResult::failed(row_errors(error, mapping, sheet, &unit.rows));
    let registry = kernel.registry();

    // A record the key names already, to update.
    if mapping.on_existing == mapping::OnExisting::Update
        && let (Some(key), Some(spec)) = (&key, &mapping.key)
    {
        let resource = mapping.created_resource(registry).unwrap_or_default();
        let found = crate::command::execute(
            kernel,
            actor,
            "external_key.lookup",
            json!({ "system": spec.system, "resource": resource, "external_ids": [key],
                    "company_id": company_in(&input) }),
            Options {
                origin: Origin::Import { id: job.id },
                ..Options::default()
            },
        )
        .await;
        let existing = match found {
            Ok(found) => found["items"][0]["record_id"].as_str().map(str::to_owned),
            Err(error) => return errors(&error),
        };
        if let Some(record) = &existing {
            let update = mapping.update_command.clone().unwrap_or_default();
            // The record as it is, before the change: what undoing the run
            // puts back.
            let before = match current(kernel, actor, job, record, &resource).await {
                Ok(before) => before,
                Err(error) => return errors(&error),
            };
            let input = match update_input(kernel, &update, &input, record, &before) {
                Ok(input) => input,
                Err(error) => return errors(&error),
            };
            let outcome = crate::command::execute_with(
                kernel,
                actor,
                &update,
                input.clone(),
                options(":update"),
            )
            .await;
            return match outcome {
                Err(error) => errors(&error),
                Ok(outcome) if outcome.pending_approval => {
                    UnitResult::ok("approval", Uuid::parse_str(record).ok())
                }
                Ok(_) if preview => UnitResult::ok("update", Uuid::parse_str(record).ok()),
                Ok(outcome) => match id_of(&outcome.output).or(Uuid::parse_str(record).ok()) {
                    Some(id) => {
                        let state = outcome.output["status"].as_str().map(str::to_owned);
                        let change = Change {
                            after_version: version_of(&outcome.output),
                            before,
                            sent: input,
                        };
                        let mut result = then(
                            kernel, actor, mapping, sheet, unit, id, state, 0, "updated", &options,
                        )
                        .await;
                        result.change = Some(change);
                        result
                    }
                    None => UnitResult::ok("updated", None),
                },
            };
        }
    }

    let outcome =
        crate::command::execute_with(kernel, actor, &mapping.command, input, options("")).await;
    match outcome {
        Err(error) => errors(&error),
        Ok(outcome) if outcome.pending_approval => UnitResult::ok("approval", None),
        Ok(outcome) => {
            let record_id = id_of(&outcome.output);
            let status = match (outcome.existing, preview) {
                (true, _) => "existing",
                (false, true) => "new",
                (false, false) => "created",
            };
            if preview {
                return UnitResult::ok(status, record_id);
            }
            // Replayed: an earlier run made the record. When that run
            // got to the end of the unit, its `then` commands ran too;
            // otherwise (it stopped in between) they run now, those that
            // ran replaying.
            if outcome.replayed && prior.is_some() {
                return UnitResult::ok("existing", record_id);
            }
            match record_id {
                Some(id) => {
                    let state = outcome.output["status"].as_str().map(str::to_owned);
                    then(
                        kernel, actor, mapping, sheet, unit, id, state, 0, status, &options,
                    )
                    .await
                }
                None => UnitResult::ok(status, None),
            }
        }
    }
}

/// After a unit's command: the mapping's `then` commands on what it made,
/// from the `from`th on, each that the record's state allows (`state`, as
/// far as it is known). A check runs none of them: what they act on was
/// rolled back.
#[allow(clippy::too_many_arguments)]
async fn then(
    kernel: &Kernel,
    actor: &Actor,
    mapping: &Mapping,
    sheet: &Sheet,
    unit: &mapping::Unit,
    id: Uuid,
    mut state: Option<String>,
    from: usize,
    status: &'static str,
    options: &(dyn Fn(&str) -> Options + Sync),
) -> UnitResult {
    for (n, name) in mapping.then.iter().enumerate().skip(from) {
        let Ok(entry) = kernel.registry().command(name) else {
            continue;
        };
        let allowed = &entry.meta.from_states;
        if let Some(state) = &state
            && !allowed.is_empty()
            && !allowed.contains(state)
        {
            continue;
        }
        match crate::command::execute_with(
            kernel,
            actor,
            name,
            json!({ "id": id }),
            options(&format!(":then:{n}")),
        )
        .await
        {
            Ok(outcome) if outcome.pending_approval => {
                return UnitResult::ok("approval", Some(id));
            }
            Ok(outcome) => state = outcome.output["status"].as_str().map(str::to_owned),
            Err(error) => {
                let mut errors = row_errors(&error, mapping, sheet, &unit.rows);
                for e in &mut errors {
                    e.message = format!("{name}: {}", e.message);
                }
                return UnitResult {
                    status: "failed",
                    record_id: Some(id),
                    errors,
                    then_from: Some((n, status)),
                    change: None,
                };
            }
        }
    }
    UnitResult::ok(status, Some(id))
}

/// A record as it is now, read as the person the import runs as.
async fn current(
    kernel: &Kernel,
    actor: &Actor,
    job: &JobRow,
    record: &str,
    resource: &str,
) -> Result<Value> {
    let document = kernel.registry().doc_type(resource).is_ok();
    let (command, input) = if document {
        (
            "document.get",
            json!({ "doc_type": resource, "id": record }),
        )
    } else {
        ("entity.get", json!({ "entity": resource, "id": record }))
    };
    crate::command::execute(
        kernel,
        actor,
        command,
        input,
        Options {
            origin: Origin::Import { id: job.id },
            ..Options::default()
        },
    )
    .await
}

/// The version a record is at, as its reads and writes give it: a
/// document's `version`, an entity record's `_version`.
fn version_of(record: &Value) -> Option<String> {
    let version = if record["version"].is_null() {
        &record[crate::entity::VERSION_KEY]
    } else {
        &record["version"]
    };
    match version {
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The input of the update command for a record a key names: the fields
/// of the mapped input that it takes, the record's id, and its version
/// (as `current` read it) whenever it takes one, so that a change made
/// since it was read is refused rather than overwritten.
fn update_input(
    kernel: &Kernel,
    update: &str,
    input: &Value,
    record: &str,
    current: &Value,
) -> Result<Value> {
    let entry = kernel.registry().command(update)?;
    let schema = &entry.meta.input_schema;
    let properties = schema["properties"].as_object();
    let mut out = serde_json::Map::new();
    if let Some(object) = input.as_object() {
        for (key, value) in object {
            if properties.is_some_and(|p| p.contains_key(key)) {
                out.insert(key.clone(), value.clone());
            }
        }
    }
    out.insert("id".into(), json!(record));
    if properties.is_some_and(|p| p.contains_key("version")) {
        let version = if current["version"].is_null() {
            current[crate::entity::VERSION_KEY].clone()
        } else {
            current["version"].clone()
        };
        if version.is_null() {
            out.remove("version");
        } else {
            out.insert("version".into(), version);
        }
    }
    Ok(Value::Object(out))
}

/// Keep what became of a unit, and open or close its queue item.
#[allow(clippy::too_many_arguments)]
async fn record(
    kernel: &Kernel,
    actor: &Actor,
    job: &JobRow,
    token: Uuid,
    unit: usize,
    lines: &[i32],
    phase: Phase,
    result: &UnitResult,
    resource: Option<&str>,
) -> Result<()> {
    let errors = (!result.errors.is_empty()).then(|| json!(result.errors));
    let mut tx = kernel.pool().begin().await?;
    match phase {
        Phase::Check => {
            sqlx::query(
                "INSERT INTO import_row (job_id, unit, lines, checked, check_errors)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (job_id, unit) DO UPDATE SET
                     lines = EXCLUDED.lines, checked = EXCLUDED.checked,
                     check_errors = EXCLUDED.check_errors",
            )
            .bind(job.id)
            .bind(unit as i32)
            .bind(lines)
            .bind(result.status)
            .bind(&errors)
            .execute(&mut *tx)
            .await?;
        }
        Phase::Run => {
            // Whether this worker still holds the import: one stopped (and
            // perhaps undone since) while the unit ran keeps what the unit
            // did all the same. Locked, so that an undo reading the units
            // sees this one, or finds it after.
            let (state, lease): (String, Option<Uuid>) =
                sqlx::query_as("SELECT state, lease_token FROM import_job WHERE id = $1 FOR SHARE")
                    .bind(job.id)
                    .fetch_one(&mut *tx)
                    .await?;
            // Made: the unit's command created the record, in this run or
            // one before. Changed: the first change's before-image stays,
            // the last change's version replaces the one before.
            let made = result.status == "created"
                || result
                    .then_from
                    .is_some_and(|(_, status)| status == "created");
            let change = result.change.as_ref();
            sqlx::query(
                "INSERT INTO import_row (job_id, unit, lines, outcome, errors, record_id,
                                         then_from, then_status, made, resource, before,
                                         changed, after_version)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
                 ON CONFLICT (job_id, unit) DO UPDATE SET
                     lines = EXCLUDED.lines, outcome = EXCLUDED.outcome,
                     errors = EXCLUDED.errors,
                     record_id = COALESCE(EXCLUDED.record_id, import_row.record_id),
                     then_from = EXCLUDED.then_from, then_status = EXCLUDED.then_status,
                     made = import_row.made OR EXCLUDED.made,
                     resource = COALESCE(EXCLUDED.resource, import_row.resource),
                     before = COALESCE(import_row.before, EXCLUDED.before),
                     changed = COALESCE(EXCLUDED.changed, import_row.changed),
                     after_version = COALESCE(EXCLUDED.after_version, import_row.after_version)",
            )
            .bind(job.id)
            .bind(unit as i32)
            .bind(lines)
            .bind(result.status)
            .bind(&errors)
            .bind(result.record_id)
            .bind(result.then_from.map(|(n, _)| n as i32))
            .bind(result.then_from.map(|(_, status)| status))
            .bind(made)
            .bind(resource)
            .bind(change.map(|c| &c.before))
            .bind(change.map(|c| &c.sent))
            .bind(change.and_then(|c| c.after_version.as_deref()))
            .execute(&mut *tx)
            .await?;
            // Undone already without it: the import is not undone after
            // all, and import.undo takes this unit back when run again.
            if lease != Some(token) && state == "undone" && (made || change.is_some()) {
                sqlx::query(
                    "UPDATE import_job SET state = 'done',
                         error = 'a unit finished after the import was undone: run import.undo again'
                     WHERE id = $1 AND state = 'undone'",
                )
                .bind(job.id)
                .execute(&mut *tx)
                .await?;
            }
            let key = format!("import:{}:{unit}", job.id);
            let mut ctx = Ctx::internal(&mut tx, actor, kernel, "import.run");
            if result.status == "failed" {
                let span = match (lines.first(), lines.last()) {
                    (Some(a), Some(b)) if a != b => format!("lines {a} to {b}"),
                    (Some(a), _) => format!("line {a}"),
                    _ => "a unit".into(),
                };
                queue::open(
                    &mut ctx,
                    NewItem {
                        queue: QUEUE.into(),
                        key,
                        company_id: job.company_id,
                        severity: Severity::Error,
                        title: format!(
                            "Import of {}: {span} failed",
                            job.filename.as_deref().unwrap_or("a file")
                        ),
                        findings: result
                            .errors
                            .iter()
                            .map(|e| queue::Finding {
                                severity: Severity::Error,
                                code: e.code.clone(),
                                line: e.line,
                                message: describe(e),
                            })
                            .collect(),
                        resolve: vec![Suggestion {
                            command: "import.run".into(),
                            why: "Run the failed rows again once their cause is put right".into(),
                            input: Some(json!({ "id": job.id, "failed_only": true })),
                        }],
                        subject: Some(("import_job".into(), job.id)),
                        payload_id: Some(job.payload_id),
                    },
                )
                .await?;
            } else {
                queue::close(
                    &mut ctx,
                    QUEUE,
                    &key,
                    queue::Closed::Resolved,
                    Some("the row was imported"),
                )
                .await?;
            }
        }
    }
    tx.commit().await?;
    Ok(())
}

/// Keep a file given to `import.create` as a payload on the import's own
/// channel: once per company, or per sender for an import of none, as a
/// payload is.
async fn keep_file(
    ctx: &mut Ctx<'_>,
    company: Option<Uuid>,
    bytes: &[u8],
    filename: Option<String>,
) -> Result<Uuid> {
    let sha256 = format!("{:x}", Sha256::digest(bytes));
    let conflict = if company.is_some() {
        "ON CONFLICT (channel, company_id, sha256) WHERE company_id IS NOT NULL DO NOTHING"
    } else {
        "ON CONFLICT (channel, received_by, sha256) WHERE company_id IS NULL DO NOTHING"
    };
    let filename = filename
        .map(|name| {
            name.chars()
                .filter(|c| !c.is_control())
                .take(255)
                .collect::<String>()
                .trim()
                .to_owned()
        })
        .filter(|name| !name.is_empty());
    sqlx::query(&format!(
        "INSERT INTO payload (id, channel, company_id, sha256, size, content, media_type,
                              filename, source, received_by)
         VALUES ($1, $2, $3, $4, $5, $6, NULL, $7, 'import', $8) {conflict}"
    ))
    .bind(new_id())
    .bind(CHANNEL)
    .bind(company)
    .bind(&sha256)
    .bind(bytes.len() as i32)
    .bind(bytes)
    .bind(&filename)
    .bind(ctx.actor.user_id)
    .execute(&mut *ctx.conn)
    .await?;
    let id: Uuid = sqlx::query_scalar(
        "SELECT id FROM payload
         WHERE channel = $1 AND sha256 = $2
           AND CASE WHEN $3::uuid IS NULL THEN company_id IS NULL AND received_by = $4
                    ELSE company_id = $3 END",
    )
    .bind(CHANNEL)
    .bind(&sha256)
    .bind(company)
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    ctx.touch("payload", id);
    Ok(id)
}
