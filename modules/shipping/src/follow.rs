//! What shipping does after a change commits, as the person whose change
//! set it off, through other modules' commands by name (never their
//! tables), each only when the registry has it:
//!
//! - a booked shipment's label (and pickup) is asked of the carrier's
//!   connection; a tendered load is sent to the carrier's;
//! - a carrier's answer (`connectors.call_succeeded` / `call_failed`,
//!   matched by its key) is kept: the label attached to the shipment
//!   (`attachment.add`), recorded (`shipment.record_label`) and sent to the
//!   label printer (`print_job.submit`); a tender answered; tracking
//!   recorded; rates kept;
//! - a shipment shipped posts the drafts it ships, when the company's
//!   settings say so (`<doc_type>.post`);
//! - a new expected date moves the documents it brings
//!   (`<doc_type>.amend` with the date, such as `purchase_order.amend`);
//! - an inbound delivery opens a task to count it (`task.create`), and
//!   never posts a receipt;
//! - damaged or wrong goods draft a return (`<doc_type>.return`), cut down
//!   to those goods (`document.update`);
//! - a posted document that follows one an inbound shipment brings (a
//!   receipt of its purchase order) marks the shipment received.
//!
//! A refusal (a missing right, a module turned off) is not tried again;
//! only an error of the server is.

use std::collections::BTreeMap;

use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::{Actor, Decimal, Event, Kernel, Result, Subscriber, Uuid, async_trait};
use serde_json::{Value, json};

use crate::carrier;
use crate::common::{self, LINK_KIND, account, dec, linked, run_as, settings, transient};
use crate::events;
use crate::shipment::{self, SHIPMENT};

pub struct Follow;

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str()?.parse().ok()
}

/// Keep going after a refusal; give up the event only for an error that
/// may pass.
fn settle(result: Result<()>) -> Result<()> {
    match result {
        Err(error) if transient(&error) || error.is_retry() => Err(error),
        _ => Ok(()),
    }
}

async fn actor(kernel: &Kernel, user: Option<Uuid>) -> Option<Actor> {
    load_actor(kernel.pool(), user?, None).await.ok()
}

#[async_trait]
impl Subscriber for Follow {
    fn name(&self) -> &'static str {
        "shipping"
    }

    fn wants(&self, topic: &str) -> bool {
        matches!(
            topic,
            "shipment.book"
                | "load.tender"
                | "connectors.call_succeeded"
                | "connectors.call_failed"
                | events::SHIPPED
                | events::ETA_CHANGED
                | events::DELIVERED
                | events::EXCEPTION_REPORTED
        ) || (topic.ends_with(".post") && !topic.starts_with("shipment."))
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        let payload = &event.payload;
        let user = uuid(&payload["user_id"]);
        let Some(actor) = actor(kernel, user).await else {
            return Ok(());
        };
        let body = &payload["payload"];
        settle(match event.topic.as_str() {
            "shipment.book" => match uuid(&payload["input"]["id"]) {
                Some(id) => ask_label(kernel, &actor, id, event.id).await,
                None => Ok(()),
            },
            "load.tender" => match uuid(&payload["input"]["id"]) {
                Some(id) => send_tender(kernel, &actor, id, event.id).await,
                None => Ok(()),
            },
            "connectors.call_succeeded" | "connectors.call_failed" => {
                answered(kernel, &actor, body, event.id).await
            }
            events::SHIPPED => post_shipped(kernel, &actor, body, event.id).await,
            events::ETA_CHANGED => move_dates(kernel, &actor, body, event.id).await,
            events::DELIVERED => receiving_task(kernel, &actor, body, event.id).await,
            events::EXCEPTION_REPORTED => draft_returns(kernel, &actor, body, event.id).await,
            _ => received_by_posting(kernel, &actor, payload, event.id).await,
        })
    }
}

// ------------------------------------------------------------ the carrier

async fn ask_label(kernel: &Kernel, actor: &Actor, id: Uuid, event: Uuid) -> Result<()> {
    let mut conn = kernel.pool().acquire().await?;
    let h = shipment::header(&mut conn, id).await?;
    let status: String = sqlx::query_scalar("SELECT status FROM document WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    if status != shipment::BOOKED {
        return Ok(());
    }
    let Some(account) = (match h.carrier_account_id {
        Some(a) => account(&mut conn, a).await?,
        None => None,
    }) else {
        return Ok(());
    };
    let request = carrier::shipment_request(&mut conn, id, &account).await?;
    drop(conn);
    let mut calls = vec![];
    if h.label_pending
        && let Some((connection, action)) = account.action("label")
    {
        calls.push(("label", connection, action));
    }
    if h.pickup_confirmation.as_deref() == Some("requested")
        && let Some((connection, action)) = account.action("pickup")
    {
        calls.push(("pickup", connection, action));
    }
    for (what, connection, action) in calls {
        // A retry of this event finds the call it made through the
        // command's idempotency key; the key kept then stays expected.
        let key = carrier::expect(
            kernel.pool(),
            carrier::Expect {
                what,
                record: id,
                company: account.company_id,
                connection,
                account: Some(account.id),
                booked_at: h.booked_at,
            },
        )
        .await?;
        let ran = run_as(
            kernel,
            actor,
            "connection.call",
            json!({ "id": connection, "action": action, "input": request, "key": key }),
            Some(format!("shipping:{what}:{event}")),
        )
        .await;
        if let Ok(call) = &ran
            && let Some(made) = call["key"].as_str()
        {
            carrier::called(kernel.pool(), made, call).await?;
        }
        match ran {
            Ok(call) if call["status"] == "succeeded" && what == "label" => {
                let call_id = uuid(&call["id"]);
                apply_label(kernel, actor, id, call_id, &call["result"]).await?
            }
            Ok(_) => {}
            Err(error) if !transient(&error) && what == "label" => {
                label_failed(kernel, actor, id, &error.to_string()).await?
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

async fn label_failed(kernel: &Kernel, actor: &Actor, id: Uuid, why: &str) -> Result<()> {
    run_as(
        kernel,
        actor,
        "shipment.record_label",
        json!({ "id": id, "error": why }),
        None,
    )
    .await
    .map(drop)
}

/// The labels of a carrier's answer: (package_no, tracking number, the
/// label as attachment input).
fn labels(answer: &Value) -> Vec<(Option<i64>, Option<String>, Option<Value>)> {
    let label = |v: &Value| -> Option<Value> {
        let format = v["label_format"].as_str();
        if let Some(text) = v["label"].as_str() {
            let format = format.unwrap_or("zpl");
            Some(json!({ "content": text, "format": format }))
        } else {
            v["label_base64"]
                .as_str()
                .map(|b| json!({ "content_base64": b, "format": format.unwrap_or("pdf") }))
        }
    };
    let mut out: Vec<_> = answer["packages"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| {
            (
                p["package_no"].as_i64(),
                p["tracking_number"].as_str().map(str::to_owned),
                label(p),
            )
        })
        .collect();
    if out.iter().all(|(_, _, l)| l.is_none())
        && let Some(l) = label(answer)
    {
        out.push((None, None, Some(l)));
    }
    out
}

fn media_type(format: &str) -> &'static str {
    match format {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "zpl" => "text/plain",
        _ => "application/octet-stream",
    }
}

/// Keep a carrier's answer to a booking.
/// The idempotency keys of what it does are of the call, so that the
/// answer kept inline and its event, or the event twice, attach and print
/// a label once.
async fn apply_label(
    kernel: &Kernel,
    actor: &Actor,
    id: Uuid,
    call: Option<Uuid>,
    answer: &Value,
) -> Result<()> {
    let once = |what: &str, n: usize| call.map(|c| format!("shipping:label:{c}:{what}{n}"));
    let mut conn = kernel.pool().acquire().await?;
    let packages = shipment::packages(&mut conn, id).await?;
    let company: Uuid = sqlx::query_scalar("SELECT company_id FROM document WHERE id = $1")
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
    let printer = settings(&mut conn, company).await?.label_printer_id;
    drop(conn);
    let mut rows: BTreeMap<i32, Value> = BTreeMap::new();
    let mut printed = vec![];
    let found = labels(answer);
    let shared = found.len() == 1 && found[0].0.is_none();
    for (n, (package_no, tracking, label)) in found.into_iter().enumerate() {
        let attachment = match &label {
            Some(l) => {
                let format = l["format"].as_str().unwrap_or("pdf").to_owned();
                let mut input = json!({
                    "resource": SHIPMENT,
                    "record_id": id,
                    "name": format!("label-{}.{format}", package_no.unwrap_or(n as i64 + 1)),
                    "kind": "label",
                    "media_type": media_type(&format),
                });
                for field in ["content", "content_base64"] {
                    if !l[field].is_null() {
                        input[field] = l[field].clone();
                    }
                }
                let added =
                    run_as(kernel, actor, "attachment.add", input, once("attach", n)).await?;
                let data = match l["content_base64"].as_str() {
                    Some(b64) => Some(b64.to_owned()),
                    None => l["content"].as_str().map(|t| base64(t.as_bytes())),
                };
                if let Some(data) = data
                    && matches!(format.as_str(), "zpl" | "pdf")
                {
                    printed.push((data, format));
                }
                uuid(&added["id"])
            }
            None => None,
        };
        // A label for the whole shipment goes on every package.
        let targets: Vec<i32> = if shared {
            packages.iter().map(|p| p.package_no).collect()
        } else {
            match package_no {
                Some(no) => vec![no as i32],
                None => packages.get(n).map(|p| p.package_no).into_iter().collect(),
            }
        };
        for no in targets {
            let row = rows
                .entry(no)
                .or_insert_with(|| json!({ "package_no": no }));
            if let Some(t) = &tracking {
                row["tracking_number"] = json!(t);
            }
            if let Some(a) = attachment {
                row["label_attachment_id"] = json!(a);
            }
        }
    }
    let mut input = json!({
        "id": id,
        "packages": rows.into_values().collect::<Vec<_>>(),
    });
    if let Some(t) = answer["tracking_number"].as_str() {
        input["tracking_number"] = json!(t);
    }
    if let Some(amount) = dec(&answer["amount"]) {
        input["freight_amount"] = json!(amount.normalize().to_string());
        if let Some(c) = answer["currency"].as_str() {
            input["freight_currency"] = json!(c);
        }
    }
    run_as(
        kernel,
        actor,
        "shipment.record_label",
        input,
        once("record", 0),
    )
    .await?;
    if let Some(printer) = printer
        && kernel.registry().has_command("print_job.submit")
    {
        for (n, (data, format)) in printed.into_iter().enumerate() {
            let printed = run_as(
                kernel,
                actor,
                "print_job.submit",
                json!({
                    "printer_id": printer,
                    "content_type": format,
                    "data_base64": data,
                    "copies": 1,
                    "resource": SHIPMENT,
                    "record_id": id,
                }),
                once("print", n),
            )
            .await;
            settle(printed.map(drop))?;
        }
    }
    Ok(())
}

async fn send_tender(kernel: &Kernel, actor: &Actor, load: Uuid, event: Uuid) -> Result<()> {
    let mut conn = kernel.pool().acquire().await?;
    type Row = (
        Uuid,
        Uuid,
        Option<Decimal>,
        Option<String>,
        Option<chrono::DateTime<chrono::Utc>>,
    );
    let tender: Option<Row> = sqlx::query_as(
        "SELECT id, carrier_account_id, rate, currency, respond_by FROM shipping_tender
             WHERE load_id = $1 AND status = 'sent' AND channel = 'connection'",
    )
    .bind(load)
    .fetch_optional(&mut *conn)
    .await?;
    let Some((tender, account_id, rate, currency, respond_by)) = tender else {
        return Ok(());
    };
    let Some(account) = account(&mut conn, account_id).await? else {
        return Ok(());
    };
    let Some((connection, action)) = account.action("tender") else {
        return Ok(());
    };
    let request = tender_request(&mut conn, load, &account, rate, currency, respond_by).await?;
    drop(conn);
    let key = carrier::expect(
        kernel.pool(),
        carrier::Expect {
            what: "tender",
            record: tender,
            company: account.company_id,
            connection,
            account: Some(account.id),
            booked_at: None,
        },
    )
    .await?;
    let ran = run_as(
        kernel,
        actor,
        "connection.call",
        json!({ "id": connection, "action": action, "input": request, "key": key }),
        Some(format!("shipping:tender:{event}")),
    )
    .await;
    if let Ok(call) = &ran
        && let Some(made) = call["key"].as_str()
    {
        carrier::called(kernel.pool(), made, call).await?;
    }
    match ran {
        Ok(call) if call["status"] == "succeeded" => {
            tender_answer(kernel, actor, tender, &call["result"]).await
        }
        Ok(_) => Ok(()),
        Err(error) if !transient(&error) => note_tender(kernel, tender, &error.to_string()).await,
        Err(error) => Err(error),
    }
}

async fn note_tender(kernel: &Kernel, tender: Uuid, why: &str) -> Result<()> {
    sqlx::query("UPDATE shipping_tender SET reason = $2 WHERE id = $1 AND status = 'sent'")
        .bind(tender)
        .bind(format!("not sent: {why}"))
        .execute(kernel.pool())
        .await?;
    Ok(())
}

/// The request a carrier is sent with a tender: the load, its vehicle,
/// its stops and what each takes.
async fn tender_request(
    conn: &mut erpcraft_kernel::PgConnection,
    load: Uuid,
    account: &common::Account,
    rate: Option<Decimal>,
    currency: Option<String>,
    respond_by: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<Value> {
    let number: Option<String> = sqlx::query_scalar("SELECT number FROM document WHERE id = $1")
        .bind(load)
        .fetch_one(&mut *conn)
        .await?;
    let h = crate::load::header(conn, load).await?;
    let vehicle: Option<String> = match h.vehicle_type_id {
        Some(v) => {
            sqlx::query_scalar("SELECT code FROM shipping_vehicle_type WHERE id = $1")
                .bind(v)
                .fetch_optional(&mut *conn)
                .await?
        }
        None => None,
    };
    let stops = crate::load::stops(conn, load).await?;
    let fill = crate::load::fill(conn, load).await?;
    Ok(json!({
        "load": {
            "id": load,
            "number": number,
            "planned_date": h.planned_date,
            "vehicle_type": vehicle,
            "temperature_min": h.temperature_min,
            "temperature_max": h.temperature_max,
        },
        "account_number": account.account_number,
        "carrier_code": account.carrier_code,
        "rate": rate,
        "currency": currency,
        "respond_by": respond_by,
        "stops": stops,
        "totals": fill.used,
        "by_stop": fill.by_stop,
    }))
}

async fn tender_answer(kernel: &Kernel, actor: &Actor, tender: Uuid, answer: &Value) -> Result<()> {
    let accepted = match answer["status"].as_str() {
        Some("accepted") => true,
        Some("rejected") => false,
        _ => return Ok(()),
    };
    let load: Option<Uuid> =
        sqlx::query_scalar("SELECT load_id FROM shipping_tender WHERE id = $1 AND status = 'sent'")
            .bind(tender)
            .fetch_optional(kernel.pool())
            .await?;
    let Some(load) = load else {
        return Ok(());
    };
    let mut input = json!({ "id": load, "tender_id": tender, "accepted": accepted });
    for field in ["reason", "currency"] {
        if let Some(v) = answer[field].as_str() {
            input[field] = json!(v);
        }
    }
    if let Some(r) = answer["reference"].as_str() {
        input["carrier_reference"] = json!(r);
    }
    if let Some(rate) = dec(&answer["rate"]) {
        input["rate"] = json!(rate.normalize().to_string());
    }
    run_as(kernel, actor, "load.respond", input, None)
        .await
        .map(drop)
}

/// Whether a call was answered inside the command that made it, which
/// kept its answer then.
async fn was_inline(kernel: &Kernel, actor: &Actor, call: Uuid) -> bool {
    run_as(
        kernel,
        actor,
        "connector_call.get",
        json!({ "id": call }),
        None,
    )
    .await
    .is_ok_and(|c| c["inline"] == true)
}

async fn inline(kernel: &Kernel, actor: &Actor, call: Option<Uuid>) -> bool {
    match call {
        Some(call) => was_inline(kernel, actor, call).await,
        None => false,
    }
}

async fn answered(kernel: &Kernel, actor: &Actor, body: &Value, event: Uuid) -> Result<()> {
    // Only an answer to a call shipping made, on its connection and in its
    // company: a key that merely starts with `shipping:` writes nothing.
    let Some(expected) = carrier::expected(kernel.pool(), body).await? else {
        return Ok(());
    };
    let id = expected.record_id;
    let call = uuid(&body["call_id"]);
    let succeeded = body["status"] == "succeeded";
    let result = &body["result"];
    let error = body["error"]
        .as_str()
        .unwrap_or("the carrier's call failed");
    // A label or a pickup is for the booking it was asked for: an answer
    // to an earlier booking (unbooked since) is not kept.
    if matches!(expected.what.as_str(), "label" | "pickup") {
        let booked: Option<Option<chrono::DateTime<chrono::Utc>>> =
            sqlx::query_scalar("SELECT booked_at FROM shipping_shipment WHERE document_id = $1")
                .bind(id)
                .fetch_optional(kernel.pool())
                .await?;
        let same = |a: Option<chrono::DateTime<chrono::Utc>>| a.map(|t| t.timestamp_micros());
        if booked.is_none_or(|b| b.is_none() || same(b) != same(expected.booked_at)) {
            return Ok(());
        }
    }
    match (expected.what.as_str(), succeeded) {
        ("label", true) => {
            if inline(kernel, actor, call).await {
                return Ok(());
            }
            apply_label(kernel, actor, id, call, result).await
        }
        ("label", false) => {
            if inline(kernel, actor, call).await {
                return Ok(());
            }
            label_failed(kernel, actor, id, error).await
        }
        ("pickup", true) => run_as(
            kernel,
            actor,
            "shipment.record_pickup",
            json!({
                "id": id,
                "confirmation": result["confirmation"].as_str().unwrap_or("confirmed"),
            }),
            Some(format!("shipping:pickup:{event}")),
        )
        .await
        .map(drop),
        ("pickup", false) => run_as(
            kernel,
            actor,
            "shipment.record_pickup",
            json!({ "id": id, "error": error }),
            Some(format!("shipping:pickup:{event}")),
        )
        .await
        .map(drop),
        ("tender", true) => tender_answer(kernel, actor, id, result).await,
        ("tender", false) => note_tender(kernel, id, error).await,
        ("rate", true) => {
            if inline(kernel, actor, call).await {
                return Ok(());
            }
            let Some(account) = expected.carrier_account_id else {
                return Ok(());
            };
            run_as(
                kernel,
                actor,
                "shipment.keep_rates",
                json!({
                    "id": id,
                    "carrier_account_id": account,
                    "rates": crate::flow::rates_of(result),
                }),
                Some(format!("shipping:rate:{event}")),
            )
            .await
            .map(drop)
        }
        ("track", true) => {
            if inline(kernel, actor, call).await {
                return Ok(());
            }
            let mut input = json!({
                "id": id,
                "events": crate::flow::events_of(result),
                "source": "carrier",
            });
            if let Some(d) = result["expected_date"].as_str().and_then(|d| d.get(..10)) {
                input["expected_date"] = json!(d);
            }
            run_as(
                kernel,
                actor,
                "shipment.track",
                input,
                Some(format!("shipping:track:{event}")),
            )
            .await
            .map(drop)
        }
        _ => Ok(()),
    }
}

// ------------------------------------------------------- other modules

/// Post the drafts a shipment ships, when the company says so.
async fn post_shipped(kernel: &Kernel, actor: &Actor, body: &Value, event: Uuid) -> Result<()> {
    let (Some(company), Some(shipment)) = (uuid(&body["company_id"]), uuid(&body["shipment_id"]))
    else {
        return Ok(());
    };
    let mut conn = kernel.pool().acquire().await?;
    if !settings(&mut conn, company).await?.post_on_ship {
        return Ok(());
    }
    let documents = linked(&mut conn, shipment).await?;
    drop(conn);
    for d in documents {
        let command = format!("{}.post", d.doc_type);
        let editable = kernel
            .registry()
            .doc_type(&d.doc_type)
            .ok()
            .and_then(|t| t.meta.state(&d.status).map(|s| !s.locked))
            .unwrap_or(false);
        if !editable || !kernel.registry().has_command(&command) {
            continue;
        }
        let posted = run_as(
            kernel,
            actor,
            &command,
            json!({ "id": d.id }),
            Some(format!("shipping:post:{event}:{}", d.id)),
        )
        .await;
        settle(posted.map(drop))?;
    }
    Ok(())
}

/// Move the expected date of what an inbound shipment brings.
async fn move_dates(kernel: &Kernel, actor: &Actor, body: &Value, event: Uuid) -> Result<()> {
    if body["direction"] != "inbound" {
        return Ok(());
    }
    let Some(date) = body["expected_date"].as_str() else {
        return Ok(());
    };
    for d in body["documents"].as_array().into_iter().flatten() {
        let (Some(doc_type), Some(id)) = (d["doc_type"].as_str(), uuid(&d["id"])) else {
            continue;
        };
        let command = format!("{doc_type}.amend");
        if !kernel.registry().has_command(&command) {
            continue;
        }
        let moved = run_as(
            kernel,
            actor,
            &command,
            json!({
                "id": id,
                "expected_date": date,
                "source": "carrier",
                "reason": format!(
                    "shipment {} is now expected then",
                    body["number"].as_str().unwrap_or("in transit")
                ),
            }),
            Some(format!("shipping:eta:{event}:{id}")),
        )
        .await;
        settle(moved.map(drop))?;
    }
    Ok(())
}

/// Ask a person to count an inbound delivery. Delivered is not received.
async fn receiving_task(kernel: &Kernel, actor: &Actor, body: &Value, event: Uuid) -> Result<()> {
    if body["direction"] != "inbound" || !kernel.registry().has_command("task.create") {
        return Ok(());
    }
    let (Some(company), Some(shipment)) = (uuid(&body["company_id"]), uuid(&body["shipment_id"]))
    else {
        return Ok(());
    };
    if !common::usable(kernel, "task.create", company).await {
        return Ok(());
    }
    let mut conn = kernel.pool().acquire().await?;
    let role = settings(&mut conn, company).await?.receiving_role_id;
    let maker: Uuid = sqlx::query_scalar("SELECT created_by FROM document WHERE id = $1")
        .bind(shipment)
        .fetch_one(&mut *conn)
        .await?;
    drop(conn);
    let assign = match role {
        Some(role) => json!({ "kind": "role", "role_id": role, "company_id": company }),
        None => json!({ "kind": "user", "user_id": maker }),
    };
    let documents: Vec<String> = body["documents"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| {
            format!(
                "{} {}",
                d["doc_type"]
                    .as_str()
                    .unwrap_or("document")
                    .replace('_', " "),
                d["number"].as_str().unwrap_or("")
            )
        })
        .collect();
    let number = body["number"].as_str().unwrap_or("");
    let created = run_as(
        kernel,
        actor,
        "task.create",
        json!({
            "company_id": company,
            "title": format!("Count and receive shipment {number}"),
            "instructions": format!(
                "The carrier says shipment {number} was delivered. Count what arrived and \
                 post the receipt{}; report damage or a shortage with photos \
                 (shipment.report_exception). Nothing is received until you do.",
                if documents.is_empty() {
                    String::new()
                } else {
                    format!(" of {}", documents.join(", "))
                }
            ),
            "resource": SHIPMENT,
            "record_id": shipment,
            "assign_to": assign,
            "close_state": shipment::RECEIVED,
        }),
        Some(format!("shipping:receive:{event}")),
    )
    .await;
    settle(created.map(drop))
}

/// Draft returns of damaged or wrong goods, cut down to those goods.
async fn draft_returns(kernel: &Kernel, actor: &Actor, body: &Value, event: Uuid) -> Result<()> {
    let ids: Vec<Uuid> = body["exception_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(uuid)
        .collect();
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        item_id: Option<Uuid>,
        qty: Decimal,
        source_document_id: Option<Uuid>,
        doc_type: Option<String>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT e.id, e.item_id, e.qty, e.source_document_id, d.doc_type
         FROM shipping_exception e LEFT JOIN document d ON d.id = e.source_document_id
         WHERE e.id = ANY($1) AND e.kind IN ('damaged', 'wrong')
           AND e.return_document_id IS NULL AND e.item_id IS NOT NULL",
    )
    .bind(&ids)
    .fetch_all(kernel.pool())
    .await?;
    let mut by_source: BTreeMap<(Uuid, String), Vec<Row>> = BTreeMap::new();
    for row in rows {
        if let (Some(source), Some(doc_type)) = (row.source_document_id, row.doc_type.clone()) {
            by_source.entry((source, doc_type)).or_default().push(row);
        }
    }
    for ((source, doc_type), rows) in by_source {
        let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
        let mut wanted: BTreeMap<Uuid, Decimal> = BTreeMap::new();
        for r in &rows {
            if let Some(item) = r.item_id {
                *wanted.entry(item).or_insert(Decimal::ZERO) += r.qty;
            }
        }
        let drafted = draft_return(kernel, actor, source, &doc_type, &wanted, event).await;
        let (document, error) = match drafted {
            Ok(document) => (document, None),
            Err(error) if transient(&error) => return Err(error),
            Err(error) => (None, Some(error.to_string())),
        };
        sqlx::query(
            "UPDATE shipping_exception SET return_document_id = $2, return_error = $3
             WHERE id = ANY($1)",
        )
        .bind(&ids)
        .bind(document)
        .bind(error)
        .execute(kernel.pool())
        .await?;
    }
    Ok(())
}

/// Draft the return of `source` and keep only the goods wanted, as much of
/// each as was found. Its id, or none when the document has no return.
async fn draft_return(
    kernel: &Kernel,
    actor: &Actor,
    source: Uuid,
    doc_type: &str,
    wanted: &BTreeMap<Uuid, Decimal>,
    event: Uuid,
) -> Result<Option<Uuid>> {
    let command = format!("{doc_type}.return");
    if !kernel.registry().has_command(&command) {
        return Ok(None);
    }
    // The item of each line of the source document.
    let source_view = run_as(
        kernel,
        actor,
        "document.get",
        json!({ "doc_type": doc_type, "id": source }),
        None,
    )
    .await?;
    let mut item_of: BTreeMap<String, Uuid> = BTreeMap::new();
    if let Value::Object(fields) = &source_view["body"] {
        for rows in fields.values().filter_map(Value::as_array) {
            for row in rows {
                if let (Some(id), Some(item)) = (row["id"].as_str(), uuid(&row["item_id"])) {
                    item_of.insert(id.to_owned(), item);
                }
            }
        }
    }
    let draft = run_as(
        kernel,
        actor,
        &command,
        json!({ "id": source }),
        Some(format!("shipping:return:{event}:{source}")),
    )
    .await?;
    let (Some(id), Some(return_type)) = (uuid(&draft["id"]), draft["doc_type"].as_str()) else {
        return Ok(None);
    };
    let mut body = draft["body"].clone();
    let mut left = wanted.clone();
    if let Value::Object(fields) = &mut body {
        for rows in fields.values_mut().filter_map(Value::as_array_mut) {
            let kept: Vec<Value> = rows
                .iter()
                .filter_map(|row| {
                    // A return line names the source line it returns.
                    let item = row
                        .as_object()?
                        .iter()
                        .filter(|(k, _)| k.ends_with("line_id"))
                        .find_map(|(_, v)| item_of.get(v.as_str()?).copied())
                        .or_else(|| uuid(&row["item_id"]))?;
                    let want = left.get_mut(&item)?;
                    let had = dec(&row["qty"])?;
                    let take = (*want).min(had);
                    if take <= Decimal::ZERO {
                        return None;
                    }
                    *want -= take;
                    let mut row = row.clone();
                    row["qty"] = json!(take.normalize().to_string());
                    trim_lots(&mut row, take / had);
                    Some(row)
                })
                .collect();
            if rows.iter().any(|r| r.get("qty").is_some()) {
                *rows = kept;
            }
        }
    }
    let version = draft["version"].as_i64().unwrap_or(1);
    run_as(
        kernel,
        actor,
        "document.update",
        json!({ "doc_type": return_type, "id": id, "version": version, "body": body }),
        None,
    )
    .await?;
    Ok(Some(id))
}

/// Cut a line's lots to `share` of what they were, in order.
fn trim_lots(row: &mut Value, share: Decimal) {
    let Some(lots) = row.get_mut("lots").and_then(Value::as_array_mut) else {
        return;
    };
    if share >= Decimal::ONE {
        return;
    }
    let total: Decimal = lots.iter().filter_map(|l| dec(&l["qty"])).sum();
    let mut need = total * share;
    let mut kept = vec![];
    for lot in lots.iter() {
        let Some(q) = dec(&lot["qty"]) else { continue };
        if need <= Decimal::ZERO {
            break;
        }
        let take = q.min(need);
        need -= take;
        let mut lot = lot.clone();
        lot["qty"] = json!(take.normalize().to_string());
        kept.push(lot);
    }
    *lots = kept;
}

/// A document posted that follows one an inbound shipment brings (the
/// receipt of a purchase order): the shipment is received.
async fn received_by_posting(
    kernel: &Kernel,
    actor: &Actor,
    payload: &Value,
    event: Uuid,
) -> Result<()> {
    let Some(posted) = uuid(&payload["output"]["id"]).or_else(|| uuid(&payload["input"]["id"]))
    else {
        return Ok(());
    };
    let shipments: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT s.document_id FROM document_link f
         JOIN document_link l ON l.from_id = f.from_id AND l.kind = $2 AND f.kind = 'receipt'
         JOIN shipping_shipment s ON s.document_id = l.to_id AND s.direction = 'inbound'
         JOIN document d ON d.id = s.document_id
         WHERE f.to_id = $1 AND d.status IN ('in_transit', 'delivered')",
    )
    .bind(posted)
    .bind(LINK_KIND)
    .fetch_all(kernel.pool())
    .await?;
    for shipment in shipments {
        let received = run_as(
            kernel,
            actor,
            "shipment.receive",
            json!({ "id": shipment, "receipt_id": posted }),
            Some(format!("shipping:received:{event}:{shipment}")),
        )
        .await;
        settle(received.map(drop))?;
    }
    Ok(())
}

/// Standard base64 with padding, for label bytes sent to a printer.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_pads() {
        assert_eq!(super::base64(b"^XA"), "XlhB");
        assert_eq!(super::base64(b"^X"), "Xlg=");
        assert_eq!(super::base64(b"^"), "Xg==");
    }
}
