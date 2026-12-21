//! Moves written before they run (`warehouse_move`).
//!
//! The stock commands this module runs commit in transactions of their
//! own, before the command that asked for them does. So a move is first
//! written as pending and committed, on its own connection; then it runs;
//! then the command records it done, in its own transaction. A request
//! that fails between the move and that record leaves the move pending,
//! and the next request on the same task or put away, by anyone, finishes
//! it instead of moving the goods again.
//!
//! What a move takes is fixed in its row (the goods, the date, the
//! locations), and the keys it runs under are made from its id alone. A
//! resume first looks at the ledger: a transfer it already drafted is
//! posted only while it is a draft; a handling unit already where it was
//! to go, or already holding what was to be packed, is not moved again.

use erpcraft_kernel::{Ctx, Decimal, Error, Result, Uuid, new_id};
use serde_json::{Value, json};

use crate::ask::{self, dec, uuid};

/// A move as it is written.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Move {
    pub id: Uuid,
    pub company_id: Uuid,
    pub kind: String,
    pub input: Value,
    pub qty: Option<Decimal>,
    pub document_id: Option<Uuid>,
}

const COLUMNS: &str = "id, company_id, kind, input, qty, document_id";

/// What a move is for.
#[derive(Clone, Copy)]
pub(crate) enum Owner {
    Task(Uuid),
    Putaway(Uuid),
}

/// Write a move pending and commit it. `None` when nothing this run does
/// stays (a preview or a trial run): then nothing is moved either.
pub(crate) async fn begin(
    ctx: &Ctx<'_>,
    company: Uuid,
    owner: Owner,
    kind: &str,
    input: Value,
    qty: Option<Decimal>,
) -> Result<Option<Move>> {
    if ctx.is_trial() {
        return Ok(None);
    }
    let id = new_id();
    let (task, putaway) = match owner {
        Owner::Task(t) => (Some(t), None),
        Owner::Putaway(p) => (None, Some(p)),
    };
    let by = ask::person(ctx);
    // On a connection of its own: committed at once, whatever becomes
    // of the command's transaction.
    sqlx::query(
        "INSERT INTO warehouse_move (id, company_id, task_id, putaway_id, kind, input, qty,
             created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(id)
    .bind(company)
    .bind(task)
    .bind(putaway)
    .bind(kind)
    .bind(&input)
    .bind(qty)
    .bind(by)
    .execute(ctx.kernel.pool())
    .await?;
    Ok(Some(Move {
        id,
        company_id: company,
        kind: kind.to_owned(),
        input,
        qty,
        document_id: None,
    }))
}

/// The pending moves of a task or a put away, oldest first.
pub(crate) async fn pending(ctx: &mut Ctx<'_>, owner: Owner) -> Result<Vec<Move>> {
    let (column, id) = match owner {
        Owner::Task(t) => ("task_id", t),
        Owner::Putaway(p) => ("putaway_id", p),
    };
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM warehouse_move
         WHERE {column} = $1 AND status = 'pending' ORDER BY created_at, id"
    ))
    .bind(id)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

/// Record the move done, in the command's transaction: if the command
/// fails after this, the move stays pending for the next try.
pub(crate) async fn finish(ctx: &mut Ctx<'_>, mv: &Move, moved_by: Option<Uuid>) -> Result<()> {
    sqlx::query(
        "UPDATE warehouse_move SET status = 'done', done_at = now(),
             document_id = COALESCE($2, document_id)
         WHERE id = $1",
    )
    .bind(mv.id)
    .bind(moved_by)
    .execute(&mut *ctx.conn)
    .await?;
    Ok(())
}

/// Forget a move that was refused (nothing moved), committed at once so
/// that it is not tried again; a transfer it drafted is deleted.
async fn drop_refused(ctx: &Ctx<'_>, mv: &Move) -> Result<()> {
    sqlx::query("DELETE FROM warehouse_move WHERE id = $1")
        .bind(mv.id)
        .execute(ctx.kernel.pool())
        .await?;
    if let Some(doc) = mv.document_id {
        // Best effort: a draft nobody posts moves nothing.
        let _ = ask::act(
            ctx,
            "document.delete",
            json!({ "doc_type": "stock_transfer", "id": doc }),
            format!("warehouse:move:{}:delete", mv.id),
        )
        .await;
    }
    Ok(())
}

/// Whether an error says the move was refused and nothing moved, as
/// opposed to a failure after which it may have.
fn refused(e: &Error) -> bool {
    !matches!(e, Error::Internal(_) | Error::Unauthorized) && !e.is_retry()
}

/// Run a pending move, or finish one an earlier request began. The stock
/// document that moved the goods, when the ledger names one.
pub(crate) async fn run(ctx: &Ctx<'_>, mv: &mut Move, resume: bool) -> Result<Option<Uuid>> {
    match go(ctx, mv, resume).await {
        Ok(moved) => Ok(moved),
        Err(e) if refused(&e) => {
            drop_refused(ctx, mv).await?;
            Err(e)
        }
        Err(e) => Err(e),
    }
}

async fn go(ctx: &Ctx<'_>, mv: &mut Move, resume: bool) -> Result<Option<Uuid>> {
    let key = format!("warehouse:move:{}", mv.id);
    let input = mv.input.clone();
    match mv.kind.as_str() {
        "transfer" => {
            if mv.document_id.is_none() {
                let draft = ask::act(
                    ctx,
                    "document.create",
                    json!({ "doc_type": "stock_transfer", "company_id": mv.company_id,
                            "doc_date": input["doc_date"], "body": input["body"] }),
                    format!("{key}:draft"),
                )
                .await?
                .ok_or_else(|| Error::internal("a move ran in a trial"))?;
                let doc = uuid(&draft["id"])
                    .ok_or_else(|| Error::internal("a transfer without an id"))?;
                // Committed at once, so that a resume posts this draft
                // and makes no other.
                sqlx::query("UPDATE warehouse_move SET document_id = $2 WHERE id = $1")
                    .bind(mv.id)
                    .bind(doc)
                    .execute(ctx.kernel.pool())
                    .await?;
                mv.document_id = Some(doc);
            }
            let doc = mv.document_id.expect("set above");
            let status = if resume {
                let got = ask::query(
                    ctx,
                    "document.get",
                    json!({ "doc_type": "stock_transfer", "id": doc }),
                )
                .await?;
                got["status"].as_str().unwrap_or_default().to_owned()
            } else {
                "draft".into()
            };
            if status == "draft" {
                ask::act(
                    ctx,
                    "stock_transfer.post",
                    json!({ "id": doc }),
                    format!("{key}:post"),
                )
                .await?;
            }
            Ok(Some(doc))
        }
        "pack" => {
            let hu =
                uuid(&input["hu_id"]).ok_or_else(|| Error::internal("a pack without a unit"))?;
            if resume && packed(ctx, mv.company_id, hu, &input).await? {
                return Ok(None);
            }
            Ok(ask::act(
                ctx,
                "stock_hu.pack",
                json!({ "hu_id": hu, "lines": input["lines"] }),
                format!("{key}:pack"),
            )
            .await?
            .and_then(|m| uuid(&m["id"]).or_else(|| uuid(&m["document"]["id"]))))
        }
        "hu_move" => {
            let hu =
                uuid(&input["hu_id"]).ok_or_else(|| Error::internal("a move without a unit"))?;
            let to = uuid(&input["to_warehouse_id"]);
            if resume {
                let (_, at, _) = ask::hu(ctx, mv.company_id, &hu.to_string()).await?;
                if Some(at) == to {
                    return Ok(None);
                }
            }
            Ok(ask::act(
                ctx,
                "stock_hu.move",
                json!({ "hu_id": hu, "to_warehouse_id": to }),
                format!("{key}:move"),
            )
            .await?
            .and_then(|m| uuid(&m["document"]["id"])))
        }
        other => Err(Error::internal(format!("unknown move {other}"))),
    }
}

/// What a handling unit holds of an item and lot, by itself.
pub(crate) async fn held(
    ctx: &Ctx<'_>,
    company: Uuid,
    hu: Uuid,
    item: Uuid,
    lot: Option<&str>,
) -> Result<Decimal> {
    let (_, _, found) = ask::hu(ctx, company, &hu.to_string()).await?;
    Ok(found["contents"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| {
            uuid(&c["hu_id"]) == Some(hu)
                && uuid(&c["item_id"]) == Some(item)
                && c["lot"].as_str() == lot
        })
        .map(|c| dec(&c["qty"]))
        .sum())
}

/// Whether a pack was made: the unit holds what it held before and what
/// was to be packed.
async fn packed(ctx: &Ctx<'_>, company: Uuid, hu: Uuid, input: &Value) -> Result<bool> {
    let (Some(item), Some(qty)) = (uuid(&input["item_id"]), input.get("qty").map(dec)) else {
        return Ok(false);
    };
    let before = dec(&input["before"]);
    let now = held(ctx, company, hu, item, input["lot"].as_str()).await?;
    Ok(now >= before + qty)
}
