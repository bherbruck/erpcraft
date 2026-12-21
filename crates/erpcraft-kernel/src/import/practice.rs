//! Practice cutovers: `import.practice_wipe`.
//!
//! A cutover is rehearsed in a company of its own, created with
//! `practice: true` (a company is marked when it is created and never
//! afterwards, so one in use cannot become one that may be wiped). The
//! files are imported into it, checked (`import.opening_check`), and once
//! the rehearsal is over the company is wiped, and the next rehearsal
//! starts from a new practice company:
//!
//! 1. `entity.create` a company with `practice: true` (or the setup
//!    module's `company.setup`, then nothing else), and its chart and
//!    settings;
//! 2. `import.create` / `import.check` / `import.run` each file with
//!    `company_id` the practice company;
//! 3. `import.opening_check`, and look at what does not tie;
//! 4. `import.practice_wipe`, with the company's code as confirmation.
//!
//! The wipe deletes every row that belongs to the company: every row with
//! a foreign key to it, and, following the foreign keys down, every row
//! that belongs to one of those (document lines, ledger entries, an
//! import's rows), then the company itself. Ledger entries and posted
//! documents are deleted with it, which nothing else ever does, so the
//! wipe runs only on a practice company, and refuses before deleting
//! anything when a row of another company, or a shared record, refers to
//! one it would delete. Records shared by all companies (items,
//! customers, vendors) that imports into the practice company created are
//! deleted afterwards through `entity.delete`, with your rights, unless
//! something left in another company uses them, by a foreign key or by a
//! link field (a custom field or a record type's field naming it): those
//! are kept and listed. The audit log is never touched; the wipe itself
//! is audited.
//!
//! Ledger tables refuse deletes by trigger; the wipe passes them with
//! `session_replication_role = replica`, which the server's own database
//! role is never given. The wipe runs on a connection of its own instead,
//! opened with `ERPCRAFT_MAINTENANCE_DATABASE_URL` (a role of the same
//! database that may set it: a superuser, or on PostgreSQL 15 and later
//! one granted `SET ON PARAMETER session_replication_role`); without one
//! it refuses, and nothing else uses that connection. The rows that go
//! are found by their primary keys and locked as they are found, so a row
//! of another company can neither take the place of one nor start to
//! refer to one before it goes; a table without a primary key is wiped
//! only where its rows are reached through a foreign key (matched on its
//! columns) and nothing refers to it, otherwise the wipe refuses naming
//! it. Foreign keys of several columns are followed as those of one are.
//! Every foreign key into a table it deleted from is checked before it
//! commits: a wipe that would leave a row pointing at nothing is rolled
//! back whole.

use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use std::sync::OnceLock;

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sqlx::Connection;
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx};
use crate::custom_field::Kind;

/// What wiping a practice company takes, for the company.
pub const WIPE: &str = "import:practice_wipe";

/// The environment variable naming the connection a practice wipe runs
/// on: a role of the server's own database that may set
/// `session_replication_role`. The database named in it is not used: the
/// wipe always connects to the database the server is connected to.
pub const MAINTENANCE_URL: &str = "ERPCRAFT_MAINTENANCE_DATABASE_URL";

/// Tables never wiped: the audit trail.
const KEPT: &[&str] = &["audit_log", "audit_subject"];

static MAINTENANCE: OnceLock<String> = OnceLock::new();

/// Give the maintenance connection without the environment, for a program
/// that configures the kernel itself (and tests). The first call counts;
/// it is used in place of [`MAINTENANCE_URL`].
pub fn set_maintenance_url(url: impl Into<String>) {
    let _ = MAINTENANCE.set(url.into());
}

fn maintenance_url(from_env: Option<String>) -> Option<String> {
    MAINTENANCE
        .get()
        .cloned()
        .or(from_env)
        .filter(|url| !url.trim().is_empty())
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WipeInput {
    /// The practice company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The company's code, typed again: that this is the company meant.
    confirm: String,
}

/// A shared record an import into the company created.
#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct SharedRecord {
    resource: String,
    id: Uuid,
    /// Why it was kept, for one that was.
    #[serde(skip_serializing_if = "Option::is_none")]
    kept_because: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(super) struct WipeOutput {
    company_id: Uuid,
    /// Rows deleted, by table, the company's own row included.
    deleted: BTreeMap<String, i64>,
    /// Shared records its imports created that were deleted with it.
    shared_deleted: Vec<SharedRecord>,
    /// Shared records its imports created that something else uses.
    shared_kept: Vec<SharedRecord>,
}

/// A foreign key into a table, of one column or several.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Key {
    child: String,
    columns: Vec<String>,
    parent_columns: Vec<String>,
    /// For `ON DELETE SET NULL (a)` / `SET DEFAULT (a)`: the columns it
    /// sets; empty for all of `columns`.
    set_columns: Vec<String>,
    on_delete: String,
}

/// An identifier, quoted.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `a.x, a.y`: columns of a row, as a select list.
fn list(alias: &str, columns: &[String]) -> String {
    columns
        .iter()
        .map(|c| format!("{alias}.{}", ident(c)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `(a.x, a.y)`: columns of a row as a row value.
fn row(alias: &str, columns: &[String]) -> String {
    format!("({})", list(alias, columns))
}

/// `a.x = b.p AND a.y = b.q`.
fn equal(a: &str, a_columns: &[String], b: &str, b_columns: &[String]) -> String {
    a_columns
        .iter()
        .zip(b_columns)
        .map(|(x, y)| format!("{a}.{} = {b}.{}", ident(x), ident(y)))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// The rows of a key's child (as `c`) that refer to a row kept in `temp`.
fn refers(key: &Key, temp: &str) -> String {
    format!(
        "{} IN (SELECT {} FROM {temp} p)",
        row("c", &key.columns),
        list("p", &key.parent_columns)
    )
}

async fn keys_into(conn: &mut crate::PgConnection, table: &str) -> Result<Vec<Key>> {
    // `confdelsetcols` is read through JSON: it is not there before
    // PostgreSQL 15.
    Ok(sqlx::query_as(
        "SELECT cl.relname::text AS child,
                ARRAY(SELECT a.attname::text FROM unnest(c.conkey) WITH ORDINALITY k(n, i)
                      JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n
                      ORDER BY k.i) AS columns,
                ARRAY(SELECT a.attname::text FROM unnest(c.confkey) WITH ORDINALITY k(n, i)
                      JOIN pg_attribute a ON a.attrelid = c.confrelid AND a.attnum = k.n
                      ORDER BY k.i) AS parent_columns,
                ARRAY(SELECT a.attname::text
                      FROM jsonb_array_elements_text(
                               CASE WHEN jsonb_typeof(to_jsonb(c) -> 'confdelsetcols') = 'array'
                                    THEN to_jsonb(c) -> 'confdelsetcols' ELSE '[]' END) AS k(n)
                      JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.n::int2)
                    AS set_columns,
                c.confdeltype::text AS on_delete
         FROM pg_constraint c
         JOIN pg_class cl ON cl.oid = c.conrelid
         JOIN pg_namespace n ON n.oid = cl.relnamespace
         WHERE c.contype = 'f' AND n.nspname = current_schema()
           AND c.confrelid = to_regclass($1)
         ORDER BY 1, c.conname",
    )
    .bind(table)
    .fetch_all(&mut *conn)
    .await?)
}

/// A table's primary key columns; `None` for a table without one.
async fn primary_key(conn: &mut crate::PgConnection, table: &str) -> Result<Option<Vec<String>>> {
    Ok(sqlx::query_scalar(
        "SELECT ARRAY(SELECT a.attname::text FROM unnest(i.indkey::int2[]) WITH ORDINALITY k(n, o)
                      JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.n
                      ORDER BY k.o)
         FROM pg_index i WHERE i.indrelid = to_regclass($1) AND i.indisprimary",
    )
    .bind(table)
    .fetch_optional(&mut *conn)
    .await?)
}

async fn has_column(conn: &mut crate::PgConnection, table: &str, column: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns
                        WHERE table_schema = current_schema() AND table_name = $1
                          AND column_name = $2)",
    )
    .bind(table)
    .bind(column)
    .fetch_one(&mut *conn)
    .await?)
}

/// A table some of whose rows are to go, kept (whole rows) in a temporary
/// table, and deleted by its primary key.
struct Member {
    table: String,
    temp: String,
    key: Vec<String>,
}

/// Open the connection the wipe runs on: the maintenance role, on the
/// server's own database and schema.
async fn maintenance(ctx: &mut Ctx<'_>) -> Result<crate::PgConnection> {
    let Some(url) = maintenance_url(std::env::var(MAINTENANCE_URL).ok()) else {
        return Err(Error::state(format!(
            "wiping a practice company passes the ledgers' guards \
             (session_replication_role), which the server's own database role is not allowed: \
             set {MAINTENANCE_URL} to a role of the same database that may (a superuser, or one \
             granted SET ON PARAMETER session_replication_role); nothing was wiped"
        )));
    };
    let (database, schema): (String, String) =
        sqlx::query_as("SELECT current_database()::text, current_schema()::text")
            .fetch_one(&mut *ctx.conn)
            .await?;
    let options = sqlx::postgres::PgConnectOptions::from_str(&url)
        .map_err(|_| Error::state(format!("{MAINTENANCE_URL} is not a PostgreSQL URL")))?
        .database(&database);
    let mut conn = crate::PgConnection::connect_with(&options)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "a practice wipe could not open its maintenance connection");
            Error::state(format!(
                "the maintenance connection ({MAINTENANCE_URL}) could not be opened; nothing \
                 was wiped"
            ))
        })?;
    sqlx::query("SELECT set_config('search_path', $1, false)")
        .bind(ident(&schema))
        .execute(&mut conn)
        .await?;
    Ok(conn)
}

pub(super) struct PracticeWipe;

#[async_trait]
impl Command for PracticeWipe {
    type Input = WipeInput;
    type Output = WipeOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "import.practice_wipe",
            "Wipe a practice company after a rehearsed cutover: every record, document, \
             posting and ledger entry of the company is deleted with the company itself, and \
             the shared records (items, customers, vendors) that imports into it created, \
             where nothing else uses them. Refused on a company not created as a practice \
             company, and before anything is deleted when another company's records refer to \
             it. Give the company's code as confirm. Create a new practice company to \
             rehearse again. Needs the installation's maintenance connection.",
        )
        .permission(WIPE)
        .label("Wipe practice company")
        .resource("company")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: WipeInput) -> Result<WipeOutput> {
        let company = input.company_id;
        // Who may not wipe it does not learn whether it exists.
        if !ctx.actor.can(WIPE, company) {
            return Err(Error::not_found("company"));
        }
        // Not locked here: the wipe's own connection locks it, and would
        // wait on this one.
        let found: Option<(String, bool)> =
            sqlx::query_as("SELECT code, practice FROM company WHERE id = $1")
                .bind(company)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((code, practice)) = found else {
            return Err(Error::not_found("company"));
        };
        ctx.touch("company", company);
        if !practice {
            return Err(Error::forbidden(
                "this company is not a practice company: only a company created with \
                 practice true is wiped",
            ));
        }
        if input.confirm.trim() != code {
            return Err(Error::field("confirm", "must be the company's code"));
        }

        // What its imports created that all companies share: deleted
        // last, as the person wiping.
        let made: Vec<(String, Uuid)> = sqlx::query_as(
            "SELECT r.resource, r.record_id FROM import_row r
             JOIN import_job j ON j.id = r.job_id
             WHERE j.company_id = $1 AND r.made AND r.record_id IS NOT NULL
               AND r.resource IS NOT NULL
             ORDER BY j.created_at DESC, r.unit DESC",
        )
        .bind(company)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let registry = ctx.kernel.registry();
        let shared: Vec<(String, Uuid)> = made
            .into_iter()
            .filter(|(resource, _)| {
                registry
                    .entity(resource)
                    .is_ok_and(|meta| meta.company_field.is_none() && !meta.read_only)
            })
            .collect();

        let mut conn = maintenance(ctx).await?;
        let mut tx = conn.begin().await?;
        // The wipe commits on its own connection, before the command's
        // transaction: it is on record in the same transaction as the
        // deletes, so no company is wiped without an audit entry. Written
        // before the ledgers' guards (and every trigger) are passed below.
        let audit_id = erpcraft_core::new_id();
        sqlx::query(
            "INSERT INTO audit_log (id, user_id, command, input, origin, acting_user_id, token_id,
                 token_name, acting_token_id, acting_token_name)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(audit_id)
        .bind(ctx.actor.user_id)
        .bind(ctx.command)
        .bind(serde_json::json!({ "company_id": company, "code": code, "stage": "wiped" }))
        .bind(ctx.origin().to_string())
        .bind(ctx.actor.acting_user_id())
        .bind(crate::command::audit_tokens(ctx.actor).0)
        .bind(crate::command::audit_tokens(ctx.actor).1)
        .bind(crate::command::audit_tokens(ctx.actor).2)
        .bind(crate::command::audit_tokens(ctx.actor).3)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO audit_subject (audit_id, resource, record_id) VALUES ($1, $2, $3)",
        )
        .bind(audit_id)
        .bind("company")
        .bind(company)
        .execute(&mut *tx)
        .await?;
        if let Err(error) = sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await
        {
            tracing::warn!(%error, "a practice wipe could not pass the ledgers' guards");
            return Err(Error::state(format!(
                "the role of the maintenance connection ({MAINTENANCE_URL}) may not set \
                 session_replication_role: grant it (SET ON PARAMETER \
                 session_replication_role), or use a superuser; nothing was wiped"
            )));
        }
        let deleted = wipe(&mut tx, company).await?;
        tx.commit().await?;

        // The shared records its imports created, where nothing else uses
        // them.
        let mut shared_deleted = vec![];
        let mut shared_kept = vec![];
        for (resource, id) in shared {
            if let Some(why) = linked(ctx, &resource, id).await? {
                shared_kept.push(SharedRecord {
                    resource,
                    id,
                    kept_because: Some(why),
                });
                continue;
            }
            sqlx::query("SAVEPOINT erp_wipe_shared")
                .execute(&mut *ctx.conn)
                .await?;
            match crate::entity::delete(ctx, &resource, id, None).await {
                Ok(()) => {
                    sqlx::query("RELEASE SAVEPOINT erp_wipe_shared")
                        .execute(&mut *ctx.conn)
                        .await?;
                    shared_deleted.push(SharedRecord {
                        resource,
                        id,
                        kept_because: None,
                    });
                }
                Err(Error::NotFound(_)) => {
                    sqlx::query("ROLLBACK TO SAVEPOINT erp_wipe_shared")
                        .execute(&mut *ctx.conn)
                        .await?;
                }
                Err(error) => {
                    sqlx::query("ROLLBACK TO SAVEPOINT erp_wipe_shared")
                        .execute(&mut *ctx.conn)
                        .await?;
                    shared_kept.push(SharedRecord {
                        resource,
                        id,
                        kept_because: Some(error.to_string()),
                    });
                }
            }
        }
        Ok(WipeOutput {
            company_id: company,
            deleted,
            shared_deleted,
            shared_kept,
        })
    }
}

/// Delete every row of a company, on the maintenance connection with the
/// ledgers' guards passed: what was deleted, by table.
async fn wipe(conn: &mut crate::PgConnection, company: Uuid) -> Result<BTreeMap<String, i64>> {
    // Locked, and still a practice company.
    let practice: Option<bool> =
        sqlx::query_scalar("SELECT practice FROM company WHERE id = $1 FOR UPDATE")
            .bind(company)
            .fetch_optional(&mut *conn)
            .await?;
    if practice != Some(true) {
        return Err(Error::state(
            "the company is gone, or is not a practice company: nothing was wiped",
        ));
    }

    // The rows that belong to the company, gathered and locked before
    // any goes: locked, nothing new can come to refer to them.
    let mut members: Vec<Member> = vec![];
    let mut by_table: BTreeMap<String, usize> = BTreeMap::new();
    let company_temp = "erp_wipe_0".to_owned();
    sqlx::query(&format!(
        "CREATE TEMP TABLE {company_temp} ON COMMIT DROP AS
         SELECT t.* FROM company t WHERE t.id = '{company}'::uuid"
    ))
    .execute(&mut *conn)
    .await?;
    members.push(Member {
        table: "company".into(),
        temp: company_temp,
        key: vec!["id".into()],
    });
    by_table.insert("company".into(), 0);
    // Keys that empty themselves when what they refer to goes.
    let mut emptied: Vec<(Key, String)> = vec![];
    // Rows of tables without a primary key, deleted by the key that
    // reaches them.
    let mut matched: Vec<(Key, String)> = vec![];
    let mut queue = vec![0usize];
    let mut rounds = 0;
    while let Some(at) = queue.pop() {
        rounds += 1;
        if rounds > 10_000 {
            return Err(Error::internal("the rows of a practice company never end"));
        }
        let (parent, parent_temp) = (members[at].table.clone(), members[at].temp.clone());
        for key in keys_into(conn, &parent).await? {
            if KEPT.contains(&key.child.as_str()) {
                continue;
            }
            let refer = refers(&key, &parent_temp);
            // Rows of another company, or shared records, that refer to
            // what would go: refuse, whatever deleting does to them.
            // A row is the company's by its own company, or by the
            // company of the document or posting it is part of; a row
            // that is part of its parent goes with it. Anything else
            // that refers to what goes is someone else's.
            let outside = if has_column(conn, &key.child, "company_id").await? {
                format!("c.company_id IS DISTINCT FROM '{company}'::uuid")
            } else if has_column(conn, &key.child, "document_id").await? {
                format!(
                    "NOT EXISTS (SELECT 1 FROM document d WHERE d.id = c.document_id
                                 AND d.company_id = '{company}'::uuid)"
                )
            } else if has_column(conn, &key.child, "posting_id").await? {
                format!(
                    "NOT EXISTS (SELECT 1 FROM posting p WHERE p.id = c.posting_id
                                 AND p.company_id = '{company}'::uuid)"
                )
            } else if key.on_delete == "c" {
                "false".to_owned()
            } else {
                "true".to_owned()
            };
            let child = ident(&key.child);
            let foreign: i64 = sqlx::query_scalar(&format!(
                "SELECT count(*) FROM {child} c WHERE {refer} AND {outside}"
            ))
            .fetch_one(&mut *conn)
            .await?;
            if foreign > 0 {
                return Err(Error::state(format!(
                    "{foreign} rows of {} that belong to another company, or to all \
                     companies, refer to this company's records ({}): remove them first; \
                     nothing was wiped",
                    key.child,
                    key.columns.join(", ")
                )));
            }
            // A key that empties itself is emptied, not followed.
            if matches!(key.on_delete.as_str(), "n" | "d") {
                emptied.push((key, parent_temp.clone()));
                continue;
            }
            let Some(primary) = primary_key(conn, &key.child).await? else {
                // Deleted where this key matches; nothing may refer to
                // rows that cannot be told apart.
                if !keys_into(conn, &key.child).await?.is_empty() {
                    return Err(Error::state(format!(
                        "{} has no primary key and other tables refer to it: its rows \
                         cannot be wiped safely; nothing was wiped",
                        key.child
                    )));
                }
                sqlx::query(&format!(
                    "SELECT 1 FROM {child} c WHERE {refer} FOR UPDATE OF c"
                ))
                .execute(&mut *conn)
                .await?;
                matched.push((key, parent_temp.clone()));
                continue;
            };
            let member = match by_table.get(&key.child) {
                Some(&member) => member,
                None => {
                    let temp = format!("erp_wipe_{}", members.len());
                    sqlx::query(&format!(
                        "CREATE TEMP TABLE {temp} ON COMMIT DROP AS
                         SELECT * FROM {child} WITH NO DATA"
                    ))
                    .execute(&mut *conn)
                    .await?;
                    by_table.insert(key.child.clone(), members.len());
                    members.push(Member {
                        table: key.child.clone(),
                        temp,
                        key: primary,
                    });
                    members.len() - 1
                }
            };
            let temp = members[member].temp.clone();
            let added = sqlx::query(&format!(
                "INSERT INTO {temp} SELECT c.* FROM {child} c
                 WHERE {refer}
                   AND NOT EXISTS (SELECT 1 FROM {temp} t WHERE {})
                 FOR UPDATE OF c",
                equal("t", &members[member].key, "c", &members[member].key)
            ))
            .execute(&mut *conn)
            .await?
            .rows_affected();
            if added > 0 {
                queue.push(member);
            }
        }
    }

    // Every row but the company's own goes past the ledgers' guards, by
    // its primary key.
    let mut deleted = BTreeMap::new();
    for member in members.iter().skip(1) {
        let n = sqlx::query(&format!(
            "DELETE FROM {} WHERE {} IN (SELECT {} FROM {} p)",
            ident(&member.table),
            row(&ident(&member.table), &member.key),
            list("p", &member.key),
            member.temp
        ))
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if n > 0 {
            *deleted.entry(member.table.clone()).or_insert(0) += n as i64;
        }
    }
    for (key, parent_temp) in &matched {
        let n = sqlx::query(&format!(
            "DELETE FROM {} c WHERE {}",
            ident(&key.child),
            refers(key, parent_temp)
        ))
        .execute(&mut *conn)
        .await?
        .rows_affected();
        if n > 0 {
            *deleted.entry(key.child.clone()).or_insert(0) += n as i64;
        }
    }
    for (key, parent_temp) in &emptied {
        let value = if key.on_delete == "d" {
            "DEFAULT"
        } else {
            "NULL"
        };
        let columns = if key.set_columns.is_empty() {
            &key.columns
        } else {
            &key.set_columns
        };
        let set: Vec<String> = columns
            .iter()
            .map(|c| format!("{} = {value}", ident(c)))
            .collect();
        sqlx::query(&format!(
            "UPDATE {} c SET {} WHERE {}",
            ident(&key.child),
            set.join(", "),
            refers(key, parent_temp)
        ))
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query("SET LOCAL session_replication_role = origin")
        .execute(&mut *conn)
        .await?;
    // The company's own row with every guard on: its foreign keys prove
    // nothing refers to it any more, and what cleans up after a company
    // does.
    sqlx::query("DELETE FROM company WHERE id = $1")
        .bind(company)
        .execute(&mut *conn)
        .await
        .map_err(|error| match error {
            sqlx::Error::Database(e) if e.code().as_deref() == Some("23503") => {
                Error::state(format!(
                    "something still refers to the company ({}): nothing was wiped",
                    e.message()
                ))
            }
            other => other.into(),
        })?;
    deleted.insert("company".into(), 1);

    // Nothing points at a row that went.
    let mut checked = HashSet::new();
    for member in &members {
        for key in keys_into(conn, &member.table).await? {
            if !checked.insert((key.child.clone(), key.columns.clone(), member.table.clone())) {
                continue;
            }
            let dangling: bool = sqlx::query_scalar(&format!(
                "SELECT EXISTS (SELECT 1 FROM {child} c WHERE {refer}
                   AND NOT EXISTS (SELECT 1 FROM {parent} q WHERE {same}))",
                child = ident(&key.child),
                refer = refers(&key, &member.temp),
                parent = ident(&member.table),
                same = equal("q", &key.parent_columns, "c", &key.columns),
            ))
            .fetch_one(&mut *conn)
            .await?;
            if dangling {
                return Err(Error::state(format!(
                    "wiping would leave rows of {} pointing at nothing ({}): nothing was \
                     wiped",
                    key.child,
                    key.columns.join(", ")
                )));
            }
        }
    }
    Ok(deleted)
}

/// What still links to a shared record through a link field (a custom
/// field of an entity or document, or a record type's field), hidden
/// fields included: a sentence, or `None` when nothing does.
async fn linked(ctx: &mut Ctx<'_>, resource: &str, id: Uuid) -> Result<Option<String>> {
    let defs = crate::custom_field::defs(ctx.kernel, ctx.conn).await?;
    let registry = ctx.kernel.registry();
    let value = id.to_string();
    for def in defs.all() {
        if def.kind != Kind::Link || def.settings.target.as_deref() != Some(resource) {
            continue;
        }
        let sql = if crate::record_type::is_type_name(&def.resource) {
            format!(
                "SELECT EXISTS (SELECT 1 FROM {} t WHERE t.type = $3
                                AND t.custom ->> $2 = $1 AND t.id::text <> $1)",
                crate::record_type::TABLE
            )
        } else if let Ok(meta) = registry.entity(&def.resource) {
            format!(
                "SELECT EXISTS (SELECT 1 FROM {} t
                                WHERE t.custom ->> $2 = $1 AND t.id::text <> $1)",
                ident(&meta.table)
            )
        } else if registry.doc_type(&def.resource).is_ok() {
            match &def.collection {
                None => "SELECT EXISTS (SELECT 1 FROM document t WHERE t.doc_type = $3
                                        AND t.custom ->> $2 = $1)"
                    .to_owned(),
                Some(_) => "SELECT EXISTS (SELECT 1 FROM document t,
                                           jsonb_each(t.line_custom -> $4) l
                                           WHERE t.doc_type = $3 AND l.value ->> $2 = $1)"
                    .to_owned(),
            }
        } else {
            continue;
        };
        let found: bool = sqlx::query_scalar(&sql)
            .bind(&value)
            .bind(&def.name)
            .bind(&def.resource)
            .bind(def.collection.as_deref().unwrap_or_default())
            .fetch_one(&mut *ctx.conn)
            .await?;
        if found {
            return Ok(Some(format!(
                "a {} record links to it ({})",
                def.resource, def.name
            )));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_of_several_columns_match_as_row_values() {
        let key = Key {
            child: "line".into(),
            columns: vec!["doc_type".into(), "document_id".into()],
            parent_columns: vec!["doc_type".into(), "id".into()],
            set_columns: vec![],
            on_delete: "a".into(),
        };
        assert_eq!(
            refers(&key, "erp_wipe_1"),
            "(c.\"doc_type\", c.\"document_id\") IN \
             (SELECT p.\"doc_type\", p.\"id\" FROM erp_wipe_1 p)"
        );
        assert_eq!(
            equal("q", &key.parent_columns, "c", &key.columns),
            "q.\"doc_type\" = c.\"doc_type\" AND q.\"id\" = c.\"document_id\""
        );
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
    }

    #[test]
    fn the_wipe_has_no_connection_without_one_given() {
        if MAINTENANCE.get().is_none() {
            assert_eq!(maintenance_url(None), None);
            assert_eq!(maintenance_url(Some("  ".into())), None);
            assert_eq!(
                maintenance_url(Some("postgres://x/y".into())).as_deref(),
                Some("postgres://x/y")
            );
        }
    }
}
