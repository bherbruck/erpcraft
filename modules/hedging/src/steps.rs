//! Calls to other modules' commands made once. A called command commits
//! in a transaction of its own, before the command that calls it; when
//! that one then fails and rolls back, what the call made stays. So each
//! call is recorded as a step, under a scope the retry works out again (a
//! company, how many marks it has and a currency), in a row committed
//! before the call: the retry finds what the earlier attempt made and reuses it,
//! brings a draft up to date, or reverses a journal entry posted with
//! something else, whoever runs it and whatever it was asked with. The
//! call's idempotency key is made from a nonce kept on the row, so a retry
//! is never refused for a key used with another input.

use chrono::NaiveDate;
use erpcraft_kernel::{Ctx, Error, Result, new_id};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::call;

/// The table steps are kept in, and the prefix of their keys.
const TABLE: &str = "hedge_step";

/// A step's call and what it returned.
pub(crate) struct Done {
    /// The input the call was made with: an earlier attempt's, when it
    /// made the call.
    pub input: Value,
    pub output: Value,
}

type Row = (Uuid, String, Value, Option<Value>);

async fn find(ctx: &Ctx<'_>, scope: &str) -> Result<Option<Row>> {
    Ok(sqlx::query_as(&format!(
        "SELECT nonce, command, input, output FROM {TABLE} WHERE scope = $1"
    ))
    .bind(scope)
    .fetch_optional(ctx.kernel.pool())
    .await?)
}

async fn forget(ctx: &Ctx<'_>, scope: &str) -> Result<()> {
    sqlx::query(&format!("DELETE FROM {TABLE} WHERE scope = $1"))
        .bind(scope)
        .execute(ctx.kernel.pool())
        .await?;
    Ok(())
}

/// Make the call of a recorded step and record what it returned. A call
/// refused made nothing (its transaction rolled back): the step is
/// dropped, so that a retry asks afresh.
async fn run(ctx: &Ctx<'_>, scope: &str, nonce: Uuid, name: &str, input: Value) -> Result<Value> {
    match call(ctx, name, input, Some(format!("{TABLE}:{nonce}"))).await {
        Ok(output) => {
            sqlx::query(&format!(
                "UPDATE {TABLE} SET output = $3 WHERE scope = $1 AND nonce = $2"
            ))
            .bind(scope)
            .bind(nonce)
            .bind(&output)
            .execute(ctx.kernel.pool())
            .await?;
            Ok(output)
        }
        Err(error) => {
            // A conflict may be another run of the same key still going.
            if !matches!(error, Error::Conflict(_)) {
                sqlx::query(&format!(
                    "DELETE FROM {TABLE} WHERE scope = $1 AND nonce = $2 AND output IS NULL"
                ))
                .bind(scope)
                .bind(nonce)
                .execute(ctx.kernel.pool())
                .await?;
            }
            Err(error)
        }
    }
}

/// Run `name` with `input` once for `scope`: what an earlier attempt's
/// call returned is returned again, with the input it was made with.
pub(crate) async fn once(ctx: &Ctx<'_>, scope: &str, name: &str, input: Value) -> Result<Done> {
    for _ in 0..3 {
        match find(ctx, scope).await? {
            Some((_, _, input, Some(output))) => return Ok(Done { input, output }),
            Some((nonce, command, stored, None)) => {
                // An earlier call whose outcome was not recorded: made
                // again with its own input and key, which answers what it
                // made, if it made anything.
                let output = run(ctx, scope, nonce, &command, stored.clone()).await?;
                return Ok(Done {
                    input: stored,
                    output,
                });
            }
            None => {
                let nonce = new_id();
                let inserted = sqlx::query(&format!(
                    "INSERT INTO {TABLE} (scope, nonce, command, input) VALUES ($1, $2, $3, $4)
                     ON CONFLICT (scope) DO NOTHING"
                ))
                .bind(scope)
                .bind(nonce)
                .bind(name)
                .bind(&input)
                .execute(ctx.kernel.pool())
                .await?
                .rows_affected();
                if inserted == 1 {
                    let output = run(ctx, scope, nonce, name, input.clone()).await?;
                    return Ok(Done { input, output });
                }
            }
        }
    }
    Err(Error::conflict(
        "another run is making the same call: try again",
    ))
}

/// The scopes of the steps made under `prefix`, one segment past it (not
/// the posting, reversal or remaking steps that follow each).
pub(crate) async fn scopes(ctx: &Ctx<'_>, prefix: &str) -> Result<Vec<String>> {
    let all: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT scope FROM {TABLE} WHERE starts_with(scope, $1) ORDER BY scope"
    ))
    .bind(prefix)
    .fetch_all(ctx.kernel.pool())
    .await?;
    Ok(all
        .into_iter()
        .filter(|s| !s[prefix.len()..].contains(':'))
        .collect())
}

fn id_in(value: &Value) -> Result<Uuid> {
    value["id"]
        .as_str()
        .and_then(|v| Uuid::parse_str(v).ok())
        .ok_or_else(|| Error::internal("document.create returned no id"))
}

/// A document as it stands: its status and version, or `None` when it
/// was deleted.
async fn standing(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Option<(String, i32, Option<String>)>> {
    Ok(
        sqlx::query_as("SELECT status, version, number FROM document WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *ctx.conn)
            .await?,
    )
}

/// What [`draft`] found.
pub(crate) enum Drafted {
    /// A draft holding `input`.
    Draft(Uuid),
    /// An earlier attempt's document, no longer a draft: its status, and
    /// whether it was made with `input`.
    Fixed {
        id: Uuid,
        status: String,
        same: bool,
    },
}

/// Draft a document (`input` is document.create's) once for `scope`. An
/// earlier attempt's draft is brought up to `input` and reused; one
/// deleted since is drafted anew; one no longer a draft is returned as
/// [`Drafted::Fixed`] for the caller to decide.
pub(crate) async fn draft(ctx: &mut Ctx<'_>, scope: &str, input: &Value) -> Result<Drafted> {
    for _ in 0..3 {
        let made = once(ctx, scope, "document.create", input.clone()).await?;
        let id = id_in(&made.output)?;
        let Some((status, version, _)) = standing(ctx, id).await? else {
            forget(ctx, scope).await?;
            continue;
        };
        let same = made.input == *input;
        if status != "draft" {
            return Ok(Drafted::Fixed { id, status, same });
        }
        if !same {
            call(
                ctx,
                "document.update",
                json!({ "doc_type": input["doc_type"], "id": id, "version": version,
                        "doc_date": input["doc_date"], "memo": input["memo"],
                        "body": input["body"] }),
                None,
            )
            .await?;
            sqlx::query(&format!("UPDATE {TABLE} SET input = $2 WHERE scope = $1"))
                .bind(scope)
                .bind(input)
                .execute(ctx.kernel.pool())
                .await?;
        }
        return Ok(Drafted::Draft(id));
    }
    Err(Error::conflict(
        "the document drafted for this keeps disappearing: try again",
    ))
}

/// The scope of what is made after an earlier attempt's `id` was undone.
fn after(scope: &str, id: Uuid) -> String {
    format!("{scope}:after:{id}")
}

/// Make and post a journal entry (`input` is document.create's) once for
/// `scope`, and return it. An earlier attempt's entry made with the same
/// is reused; a draft is brought up to date and posted; one posted with
/// something else is reversed on `input`'s date and made anew.
pub(crate) async fn journal(ctx: &mut Ctx<'_>, scope: &str, input: &Value) -> Result<Uuid> {
    let mut scope = scope.to_owned();
    for _ in 0..8 {
        match draft(ctx, &scope, input).await? {
            Drafted::Draft(id) => {
                once(
                    ctx,
                    &format!("{scope}:post"),
                    "journal_entry.post",
                    json!({ "id": id }),
                )
                .await?;
                return Ok(id);
            }
            Drafted::Fixed {
                id, status, same, ..
            } => {
                if status == "posted" {
                    if same {
                        return Ok(id);
                    }
                    once(
                        ctx,
                        &format!("{scope}:undo"),
                        "journal_entry.reverse",
                        json!({ "id": id, "posting_date": input["doc_date"] }),
                    )
                    .await?;
                }
                scope = after(&scope, id);
            }
        }
    }
    Err(Error::internal("too many earlier attempts to put right"))
}

/// Undo what earlier attempts made for `scope` when nothing is wanted of
/// it any more: a posted entry is reversed on `on`, a draft deleted.
pub(crate) async fn withdraw_journal(ctx: &mut Ctx<'_>, scope: &str, on: NaiveDate) -> Result<()> {
    let mut scope = scope.to_owned();
    for _ in 0..8 {
        let Some((_, _, input, output)) = find(ctx, &scope).await? else {
            return Ok(());
        };
        let Some(output) = output else {
            // Its outcome unknown: made again (or answered) to know it.
            once(ctx, &scope, "document.create", input).await?;
            continue;
        };
        let id = id_in(&output)?;
        match standing(ctx, id).await? {
            Some((status, _, _)) if status == "posted" => {
                once(
                    ctx,
                    &format!("{scope}:undo"),
                    "journal_entry.reverse",
                    json!({ "id": id, "posting_date": on }),
                )
                .await?;
            }
            Some((status, _, _)) if status == "draft" => {
                call(
                    ctx,
                    "document.delete",
                    json!({ "doc_type": input["doc_type"], "id": id }),
                    None,
                )
                .await?;
            }
            _ => {}
        }
        scope = after(&scope, id);
    }
    Err(Error::internal("too many earlier attempts to put right"))
}
