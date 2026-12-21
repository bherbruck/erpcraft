//! Carrying an amendment of one document of a mirrored pair to the other.
//!
//! A sales order mirrored as a purchase order (or a purchase order mirrored
//! as a sales order) is one order seen from two companies. When either is
//! amended (`sales_order.amend`, `purchase_order.amend`, or a partner's
//! change applied to an approved sales order through EDI), the change is
//! carried over to the other as a user of the other company, so its rights
//! and policies apply: a draft counterpart is updated, an approved one is
//! amended with the source `intercompany`. Quantities, prices and discounts
//! of lines follow, lines added are added and lines removed are removed,
//! and the sales order's requested date becomes the purchase order's
//! expected date and back.
//!
//! An amendment that comes from carrying is not carried back: its source is
//! `intercompany`, and the subscriber leaves it alone. Where the other side
//! is already as the amended one says, nothing is changed and nothing is
//! published either. Either guard stops an echo.
//!
//! What was carried, or why not, is kept with the pair
//! (`intercompany_document.carried_status`, `carried_message`).

use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{Options, Origin, execute};
use erpcraft_kernel::document::{self, Document};
use erpcraft_kernel::outbox::{Event, Subscriber};
use erpcraft_kernel::{Error, Kernel, PgConnection, Result, async_trait};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{PURCHASE_ORDER, Rule, SALES_ORDER, load_doc, rule_by_id};

/// The source an amendment carried over is made with.
pub(crate) const SOURCE: &str = "intercompany";

/// The line fields carried over.
const FIELDS: [&str; 4] = ["qty", "unit_price", "discount_percent", "discount_amount"];

pub(crate) struct Carrying;

#[async_trait]
impl Subscriber for Carrying {
    fn name(&self) -> &'static str {
        "intercompany_amendments"
    }

    fn wants(&self, topic: &str) -> bool {
        matches!(
            topic,
            "sales_order.amend" | "purchase_order.amend" | "edi.apply_change"
        )
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        let payload = &event.payload;
        let amended = if event.topic == "edi.apply_change" {
            // A partner's change applied to an approved order.
            if payload["output"]["doc_type"] != SALES_ORDER
                || payload["output"]["status"] == "draft"
            {
                return Ok(());
            }
            document::body::uuid(&payload["output"]["id"])
        } else {
            // Carried here already: not carried back. Only the system
            // sets an amendment's source (sales_order.amend and
            // purchase_order.amend refuse it from a caller), so a person
            // cannot stop a change from being carried over by claiming it.
            if payload["input"]["source"] == SOURCE {
                return Ok(());
            }
            document::body::uuid(&payload["input"]["id"])
        };
        let Some(amended) = amended else {
            return Ok(());
        };
        let mut conn = kernel.pool().acquire().await?;
        #[derive(sqlx::FromRow)]
        struct Pair {
            id: Uuid,
            source_id: Uuid,
            mirror_id: Option<Uuid>,
            rule_id: Uuid,
        }
        let Some(pair): Option<Pair> = sqlx::query_as(
            "SELECT id, source_id, mirror_id, rule_id FROM intercompany_document
             WHERE (source_id = $1 OR mirror_id = $1) AND status = 'drafted'
               AND mirror_id IS NOT NULL
             ORDER BY updated_at DESC LIMIT 1",
        )
        .bind(amended)
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(());
        };
        let Some(mirror_id) = pair.mirror_id else {
            return Ok(());
        };
        let rule = rule_by_id(&mut conn, pair.rule_id).await?;
        if !rule.active || !rule.carry_amendments {
            return Ok(());
        }
        let from_source = pair.source_id == amended;
        let other = if from_source {
            mirror_id
        } else {
            pair.source_id
        };
        let (Some(from), Some(to)) = (
            load_doc(&mut conn, amended).await?,
            load_doc(&mut conn, other).await?,
        ) else {
            return Ok(());
        };
        let outcome = carry(kernel, &mut conn, &rule, &from, &to, from_source, event.id).await;
        let (status, message) = match outcome {
            Ok(()) => ("carried", None),
            // A failure of the server is tried again; a refusal is kept,
            // for a person to carry it by hand.
            Err(Error::Internal(error)) => return Err(Error::Internal(error)),
            Err(error) => {
                tracing::info!(%amended, %error, "intercompany amendment not carried");
                ("refused", Some(error.to_string()))
            }
        };
        sqlx::query(
            "UPDATE intercompany_document SET carried_status = $2, carried_message = $3,
                 carried_at = now()
             WHERE id = $1",
        )
        .bind(pair.id)
        .bind(status)
        .bind(message)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }
}

/// The body of a document as its handler loads it.
async fn body_of(kernel: &Kernel, conn: &mut PgConnection, doc: &Document) -> Result<Value> {
    let handler = kernel.registry().doc_type(&doc.doc_type)?.handler.clone();
    handler.load_body(conn, doc).await
}

fn lines_of(body: &Value) -> Vec<Value> {
    body["lines"].as_array().cloned().unwrap_or_default()
}

fn same(a: &Value, b: &Value) -> bool {
    match (document::body::decimal(a), document::body::decimal(b)) {
        (Some(x), Some(y)) => x == y,
        _ => a == b,
    }
}

/// Carry `from`'s amendment over to `to`, as the user of `to`'s company.
async fn carry(
    kernel: &Kernel,
    conn: &mut PgConnection,
    rule: &Rule,
    from: &Document,
    to: &Document,
    from_source: bool,
    event_id: Uuid,
) -> Result<()> {
    let to_purchase = to.doc_type == PURCHASE_ORDER;
    let run_as = if to.company_id == rule.buyer_company_id {
        Some(rule.run_as_user_id)
    } else {
        rule.seller_run_as_user_id
    };
    let run_as = run_as.ok_or_else(|| {
        Error::validation(
            "the intercompany rule names no user of the selling company to carry amendments as",
        )
    })?;
    if !["draft", "open"].contains(&to.status.as_str()) {
        return Err(Error::state(format!(
            "the other company's {} is {}: the amendment is not carried over",
            to.doc_type.replace('_', " "),
            to.status
        )));
    }
    let from_body = body_of(kernel, conn, from).await?;
    let to_body = body_of(kernel, conn, to).await?;
    let from_lines = lines_of(&from_body);
    let to_lines = lines_of(&to_body);

    // Which line of `to` stands for which line of `from`.
    let pairs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT source_line_id, mirror_line_id FROM intercompany_line
         WHERE source_id = $1 AND mirror_id = $2",
    )
    .bind(if from_source { from.id } else { to.id })
    .bind(if from_source { to.id } else { from.id })
    .fetch_all(&mut *conn)
    .await?;
    let counterpart = |id: Uuid| {
        pairs
            .iter()
            .find(|(s, m)| if from_source { *s == id } else { *m == id })
            .map(|(s, m)| if from_source { *m } else { *s })
    };
    let to_line = |id: Uuid| {
        to_lines
            .iter()
            .find(|l| document::body::uuid(&l["id"]) == Some(id))
    };

    let mut changes: Vec<Value> = vec![];
    let mut kept: Vec<Uuid> = vec![];
    // Lines of `from` without a counterpart, to map once they are added.
    let mut new_from: Vec<Uuid> = vec![];
    for line in &from_lines {
        let Some(id) = document::body::uuid(&line["id"]) else {
            continue;
        };
        match counterpart(id).filter(|c| to_line(*c).is_some()) {
            Some(other) => {
                kept.push(other);
                let current = to_line(other).expect("the counterpart line exists");
                let mut patch = Map::new();
                for field in FIELDS {
                    if !same(&line[field], &current[field]) {
                        patch.insert(field.into(), line[field].clone());
                    }
                }
                if !patch.is_empty() {
                    patch.insert("id".into(), json!(other));
                    changes.push(Value::Object(patch));
                }
            }
            None => {
                let mut add = Map::new();
                for field in FIELDS.iter().chain(&["uom", "description"]) {
                    if !line[*field].is_null() {
                        add.insert((*field).into(), line[*field].clone());
                    }
                }
                if !line["item_id"].is_null() {
                    let warehouse = if to_purchase {
                        rule.warehouse_id
                    } else {
                        rule.seller_warehouse_id
                    };
                    add.insert("item_id".into(), line["item_id"].clone());
                    add.insert("warehouse_id".into(), json!(warehouse));
                } else if !line["charge_id"].is_null() {
                    add.insert("charge_id".into(), line["charge_id"].clone());
                } else if to_purchase && rule.account_id.is_some() {
                    add.insert("account_id".into(), json!(rule.account_id));
                } else {
                    return Err(Error::validation(
                        "a line added is on an account, which the other company has no line for",
                    ));
                }
                new_from.push(id);
                changes.push(Value::Object(add));
            }
        }
    }
    // Lines of `to` whose line in `from` is gone.
    let mut removed = vec![];
    for line in &to_lines {
        let Some(id) = document::body::uuid(&line["id"]) else {
            continue;
        };
        let mapped = pairs
            .iter()
            .any(|(s, m)| if from_source { *m == id } else { *s == id });
        if mapped && !kept.contains(&id) {
            removed.push(id);
            changes.push(json!({ "id": id, "remove": true }));
        }
    }
    // The date the goods are wanted.
    let (from_date, to_date) = if to_purchase {
        (&from_body["requested_date"], &to_body["expected_date"])
    } else {
        (&from_body["expected_date"], &to_body["requested_date"])
    };
    let date_changed = !same(from_date, to_date);
    if changes.is_empty() && !date_changed {
        return Ok(());
    }

    let actor = load_actor(kernel.pool(), run_as, None).await?;
    let options = Options {
        idempotency_key: Some(format!("intercompany-carry:{event_id}")),
        origin: Origin::Subscriber,
        ..Options::default()
    };
    let added: Vec<Uuid> = if to.status == "draft" {
        // A draft takes the whole body anew, with its own update.
        let mut body = to_body.clone();
        let mut lines: Vec<Value> = to_lines
            .iter()
            .filter(|l| document::body::uuid(&l["id"]).is_none_or(|id| !removed.contains(&id)))
            .cloned()
            .collect();
        let before = lines.len();
        for change in &changes {
            match document::body::uuid(&change["id"]) {
                Some(id) if change["remove"] != true => {
                    if let Some(line) = lines
                        .iter_mut()
                        .find(|l| document::body::uuid(&l["id"]) == Some(id))
                    {
                        for (field, value) in change.as_object().into_iter().flatten() {
                            if field != "id" {
                                line[field] = value.clone();
                            }
                        }
                    }
                }
                Some(_) => {}
                None => lines.push(change.clone()),
            }
        }
        body["lines"] = json!(lines);
        let field = if to_purchase {
            "expected_date"
        } else {
            "requested_date"
        };
        body[field] = from_date.clone();
        let out = execute(
            kernel,
            &actor,
            "document.update",
            json!({ "doc_type": to.doc_type, "id": to.id, "version": to.version, "body": body }),
            options,
        )
        .await?;
        lines_of(&out["body"])
            .iter()
            .skip(before)
            .filter_map(|l| document::body::uuid(&l["id"]))
            .collect()
    } else {
        let mut input = json!({
            "id": to.id,
            "version": to.version,
            "lines": changes,
            "source": SOURCE,
            "reason": format!(
                "Carried over from {} {}",
                from.doc_type.replace('_', " "),
                from.number.clone().unwrap_or_default()
            ),
        });
        if date_changed {
            let (field, clear) = if to_purchase {
                ("expected_date", "clear_expected_date")
            } else {
                ("requested_date", "clear_requested_date")
            };
            if from_date.is_null() {
                input[clear] = json!(true);
            } else {
                input[field] = from_date.clone();
            }
        }
        let command = format!("{}.amend", to.doc_type);
        let out = execute(kernel, &actor, &command, input, options).await?;
        out["added_line_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(document::body::uuid)
            .collect()
    };

    // The lines added are a pair from now on; the lines removed are not.
    if new_from.len() == added.len() && !added.is_empty() {
        let (source_lines, mirror_lines) = if from_source {
            (new_from, added)
        } else {
            (added, new_from)
        };
        let (source_id, mirror_id) = if from_source {
            (from.id, to.id)
        } else {
            (to.id, from.id)
        };
        sqlx::query(
            "INSERT INTO intercompany_line (source_line_id, mirror_line_id, source_id, mirror_id)
             SELECT s, m, $3, $4 FROM unnest($1::uuid[], $2::uuid[]) AS u(s, m)
             ON CONFLICT (source_line_id) DO UPDATE SET mirror_line_id = EXCLUDED.mirror_line_id,
                 mirror_id = EXCLUDED.mirror_id",
        )
        .bind(&source_lines)
        .bind(&mirror_lines)
        .bind(source_id)
        .bind(mirror_id)
        .execute(&mut *conn)
        .await?;
    }
    if !removed.is_empty() {
        sqlx::query(
            "DELETE FROM intercompany_line WHERE source_line_id = ANY($1)
                 OR mirror_line_id = ANY($1)",
        )
        .bind(&removed)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}
