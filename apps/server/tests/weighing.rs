//! Weighing: scale tickets weighed in two passes or one against a stored
//! tare, received from a scale's software once, voided and corrected, and
//! received on a purchase order whose receipt is adjusted for quality by
//! discount schedules.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn refused(t: &TestApp, command: &str, input: Value) -> (StatusCode, String) {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert!(status.is_client_error(), "{command}: {status} {body}");
    (
        status,
        body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
}

struct Site {
    company: String,
    scale: String,
    truck: String,
    vendor: String,
    item: String,
    warehouse: String,
}

async fn site(t: &TestApp) -> Site {
    let setup = run(
        t,
        "company.setup",
        json!({ "template": "us_small_business", "code": "YARD", "name": "Yard Inc",
                "first_year": 2026, "years": 1 }),
    )
    .await;
    let company = setup["company"]["id"].as_str().unwrap().to_owned();
    let scale = t
        .create(
            "scale",
            json!({ "company_id": company, "code": "S1", "name": "Truck scale",
                    "capacity": "50000", "weight_uom": "kg" }),
        )
        .await;
    let truck = t
        .create(
            "vehicle",
            json!({ "company_id": company, "code": "TRK-7", "name": "Truck 7" }),
        )
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "V1", "name": "Supplier" }))
        .await;
    let item = t
        .create("item", json!({ "code": "BULK", "name": "Bulk goods" }))
        .await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": company, "code": "BIN", "name": "Bin" }),
        )
        .await;
    Site {
        company,
        scale,
        truck,
        vendor,
        item,
        warehouse,
    }
}

#[tokio::test]
async fn a_ticket_is_weighed_in_two_passes_or_once_against_a_stored_tare() {
    let t = TestApp::start().await;
    let s = site(&t).await;

    // In: loaded on arrival (gross), empty on leaving (tare).
    let ticket = run(
        &t,
        "scale_ticket.weigh_in",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                "weight": "30000", "vehicle_id": s.truck, "party_id": s.vendor,
                "item_id": s.item, "weighed_at": "2026-03-02T08:00:00Z",
                "readings": [{ "attribute": "moisture", "value": "16.5", "uom": "%" },
                             { "attribute": "grade", "text_value": "2" }] }),
    )
    .await;
    assert_eq!(ticket["status"], "open");
    assert!(
        ticket["number"].as_str().unwrap().starts_with("WT"),
        "{ticket}"
    );
    assert_eq!(dec(&ticket["body"]["gross"]), 30000.0);
    assert!(ticket["body"]["tare"].is_null());
    assert_eq!(ticket["body"]["party_entity"], "vendor");
    assert_eq!(ticket["doc_date"], "2026-03-02");

    // Over the scale's capacity.
    let (status, message) = refused(
        &t,
        "scale_ticket.weigh_out",
        json!({ "id": id(&ticket), "weight": "60000" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(message.contains("can weigh"), "{message}");

    let done = run(
        &t,
        "scale_ticket.weigh_out",
        json!({ "id": id(&ticket), "weight": "12000", "store_tare": true,
                "weighed_at": "2026-03-02T08:40:00Z" }),
    )
    .await;
    assert_eq!(done["status"], "complete");
    assert_eq!(dec(&done["body"]["tare"]), 12000.0);
    assert_eq!(dec(&done["body"]["net"]), 18000.0);
    // Typed, not read from the scale: kept as entered.
    assert_eq!(done["body"]["tare_source"], "entered");
    assert_eq!(done["body"]["gross_source"], "entered");
    assert_eq!(done["body"]["tare_at"], "2026-03-02T08:40:00Z");
    assert_eq!(
        done["summary"]["net"]
            .as_str()
            .map(|n| n.parse::<f64>().unwrap()),
        Some(18000.0)
    );
    let truck: f64 = t
        .count(&format!(
            "SELECT tare::bigint FROM weighing_vehicle WHERE id = '{}'",
            s.truck
        ))
        .await as f64;
    assert_eq!(truck, 12000.0);
    // A complete ticket is not weighed again.
    refused(
        &t,
        "scale_ticket.weigh_out",
        json!({ "id": id(&ticket), "weight": "12000" }),
    )
    .await;

    // Once, against the stored tare, in lb on a kg scale.
    let once = run(
        &t,
        "scale_ticket.weigh_in",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                "weight": "66138.6786", "weight_uom": "lb", "vehicle_id": s.truck,
                "stored_tare": true }),
    )
    .await;
    assert_eq!(once["status"], "complete");
    assert_eq!(once["body"]["tare_source"], "stored");
    assert_eq!(dec(&once["body"]["net"]), 18000.0);

    // Out: empty on arrival (tare), loaded on leaving (gross).
    let out = run(
        &t,
        "scale_ticket.weigh_in",
        json!({ "company_id": s.company, "direction": "out", "scale_id": s.scale,
                "weight": "11000" }),
    )
    .await;
    assert_eq!(dec(&out["body"]["tare"]), 11000.0);
    let out = run(
        &t,
        "scale_ticket.weigh_out",
        json!({ "id": id(&out), "weight": "26000" }),
    )
    .await;
    assert_eq!(dec(&out["body"]["gross"]), 26000.0);
    assert_eq!(dec(&out["body"]["net"]), 15000.0);

    // A scale with no connection is not read.
    let (_, message) = refused(
        &t,
        "scale_ticket.weigh_in",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale }),
    )
    .await;
    assert!(message.contains("no connection"), "{message}");

    // The record view and the list.
    let read = run(&t, "scale_ticket.get", json!({ "id": id(&ticket) })).await;
    assert_eq!(read["readings"].as_array().unwrap().len(), 2);
    assert_eq!(read["readings"][1]["text_value"], "2");
    let list = run(
        &t,
        "scale_ticket.list",
        json!({ "company_id": s.company, "status": "complete", "direction": "in" }),
    )
    .await;
    assert_eq!(list["total"], 2);
    let events = t
        .count("SELECT count(*) FROM outbox_event WHERE topic = 'weighing.ticket_completed'")
        .await;
    assert_eq!(events, 3);
    t.stop().await;
}

#[tokio::test]
async fn a_ticket_from_a_scale_system_is_received_once_and_corrected_by_another() {
    let t = TestApp::start().await;
    let s = site(&t).await;
    let input = json!({
        "company_id": s.company, "direction": "in", "scale_id": s.scale,
        "gross": "25000", "tare": "10000", "gross_at": "2026-03-03T09:00:00Z",
        "tare_at": "2026-03-03T09:30:00Z", "source_system": "scalehouse",
        "external_id": "T-1001", "item_id": s.item,
        "$external_key": { "system": "scalehouse", "id": "T-1001" },
    });
    // The external system has to exist for keys.
    t.create(
        "external_system",
        json!({ "code": "scalehouse", "name": "Scale house" }),
    )
    .await;
    let first = run(&t, "scale_ticket.record", input.clone()).await;
    assert_eq!(first["status"], "complete");
    assert_eq!(dec(&first["body"]["net"]), 15000.0);
    assert_eq!(first["body"]["external_id"], "T-1001");
    let again = run(&t, "scale_ticket.record", input).await;
    assert_eq!(id(&again), id(&first));

    // Without the key, the same source id is refused while it stands.
    let (status, _) = refused(
        &t,
        "scale_ticket.record",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                "gross": "25000", "tare": "10000", "source_system": "scalehouse",
                "external_id": "T-1001" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Void needs a reason; a correction voids and replaces.
    let (_, message) = refused(
        &t,
        "scale_ticket.void",
        json!({ "id": id(&first), "reason": " " }),
    )
    .await;
    assert!(message.contains("reason"), "{message}");
    let fixed = run(
        &t,
        "scale_ticket.correct",
        json!({ "id": id(&first), "reason": "tare keyed wrong", "tare": "9500" }),
    )
    .await;
    assert_eq!(fixed["status"], "complete");
    assert_eq!(dec(&fixed["body"]["net"]), 15500.0);
    assert_eq!(fixed["body"]["tare_source"], "entered");
    assert_eq!(fixed["body"]["corrects_id"], id(&first));
    assert_eq!(fixed["body"]["external_id"], "T-1001");
    assert_ne!(fixed["number"], first["number"]);
    let old = run(&t, "scale_ticket.get", json!({ "id": id(&first) })).await;
    assert_eq!(old["status"], "voided");
    assert_eq!(old["void_reason"], "tare keyed wrong");
    refused(
        &t,
        "scale_ticket.void",
        json!({ "id": id(&first), "reason": "again" }),
    )
    .await;
    t.stop().await;
}

#[tokio::test]
async fn a_ticket_is_received_for_what_its_quality_leaves() {
    let t = TestApp::start().await;
    let s = site(&t).await;

    // Moisture: 1.5 % shrink per point over 15. Damage: 0.10 off the price
    // per unit from over 2 to 5; over 8 refused.
    let moisture = t
        .create(
            "discount_schedule",
            json!({ "company_id": s.company, "code": "MOIST", "name": "Moisture shrink",
                    "attribute": "moisture", "method": "linear", "basis": "over",
                    "increment": "1", "item_id": s.item }),
        )
        .await;
    t.create(
        "discount_schedule_step",
        json!({ "schedule_id": moisture, "from_value": "15", "shrink_percent": "1.5" }),
    )
    .await;
    let damage = t
        .create(
            "discount_schedule",
            json!({ "company_id": s.company, "code": "DMG", "name": "Damage",
                    "attribute": "damage", "method": "stepped" }),
        )
        .await;
    t.create(
        "discount_schedule_step",
        json!({ "schedule_id": damage, "from_value": "2", "to_value": "5",
                "price_adjustment": "-0.10" }),
    )
    .await;
    t.create(
        "discount_schedule_step",
        json!({ "schedule_id": damage, "from_value": "8", "refuse": true }),
    )
    .await;
    // A handling shrink of half a percent, by the company's policy.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": s.company, "point": "purchase_receipt.handling_shrink",
                    "effect": "value", "condition": null, "value": "0.5", "priority": 10 }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // What the schedules make of it, without receiving.
    let preview = run(
        &t,
        "discount_schedule.evaluate",
        json!({ "company_id": s.company, "item_id": s.item, "measured_qty": "720",
                "measures": { "moisture": "17", "damage": "3" } }),
    )
    .await;
    assert_eq!(dec(&preview["qty"]), 698.4);
    assert_eq!(preview["adjustments"].as_array().unwrap().len(), 2);
    let (_, message) = refused(
        &t,
        "discount_schedule.evaluate",
        json!({ "company_id": s.company, "measured_qty": "720", "measures": { "damage": "9" } }),
    )
    .await;
    assert!(message.contains("not accepted"), "{message}");

    // An order at 4 a unit of 25 kg.
    let (status, po) = t
        .post(
            &t.admin,
            "/api/documents/purchase_order",
            json!({ "company_id": s.company, "doc_date": "2026-03-02",
                    "body": { "vendor_id": s.vendor, "lines": [
                        { "item_id": s.item, "warehouse_id": s.warehouse,
                          "qty": "1000", "unit_price": "4" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{po}");
    let po = run(&t, "purchase_order.approve", json!({ "id": id(&po) })).await;

    let ticket = run(
        &t,
        "scale_ticket.record",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                "gross": "30000", "tare": "12000", "gross_at": "2026-03-04T10:00:00Z",
                "party_id": s.vendor, "item_id": s.item,
                "readings": [{ "attribute": "moisture", "value": "17" },
                             { "attribute": "damage", "value": "3" },
                             { "attribute": "grade", "text_value": "B" }] }),
    )
    .await;
    // The order line is not in kg: the weight of a unit is needed.
    let (_, message) = refused(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&ticket), "purchase_order_id": id(&po) }),
    )
    .await;
    assert!(message.contains("weight_per_unit"), "{message}");
    let receipt = run(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&ticket), "purchase_order_id": id(&po), "weight_per_unit": "25" }),
    )
    .await;
    assert_eq!(receipt["status"], "draft");
    let line = &receipt["body"]["lines"][0];
    assert_eq!(dec(&line["measured_qty"]), 720.0);
    // 720 less 3 % for moisture and 0.5 % for handling.
    assert_eq!(dec(&line["qty"]), 694.8);
    let adjustments = receipt["body"]["adjustments"].as_array().unwrap();
    assert_eq!(adjustments.len(), 3, "{adjustments:?}");
    let damage_row = adjustments
        .iter()
        .find(|a| a["attribute"] == "damage")
        .unwrap();
    assert_eq!(dec(&damage_row["amount"]), -69.48);
    // Received once.
    refused(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&ticket), "purchase_order_id": id(&po), "weight_per_unit": "25" }),
    )
    .await;
    let read = run(&t, "scale_ticket.get", json!({ "id": id(&ticket) })).await;
    assert_eq!(read["receipt_id"], id(&receipt));

    // Booked at the net quantity, valued with the discount.
    let posted = run(&t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await;
    assert_eq!(dec(&posted["body"]["lines"][0]["value"]), 2709.72);
    let on_hand = t
        .count(&format!(
            "SELECT (COALESCE(sum(qty), 0) * 10)::bigint FROM stock_entry WHERE item_id = '{}'",
            s.item
        ))
        .await;
    assert_eq!(on_hand, 6948);
    // A ticket whose receipt is posted is neither voided nor re-measured.
    let (_, message) = refused(
        &t,
        "scale_ticket.void",
        json!({ "id": id(&ticket), "reason": "wrong truck" }),
    )
    .await;
    assert!(message.contains("reverse it first"), "{message}");

    // The invoice drafted from the order carries the discount.
    let bill = run(&t, "purchase_order.invoice", json!({ "id": id(&po) })).await;
    let bill_line = &bill["body"]["lines"][0];
    assert_eq!(dec(&bill_line["qty"]), 694.8);
    assert_eq!(dec(&bill_line["discount_amount"]), 69.48);
    let bill = run(
        &t,
        "document.update",
        json!({ "doc_type": "vendor_invoice", "id": id(&bill), "version": bill["version"],
                "body": { "purchase_order_id": id(&po), "vendor_reference": "INV-9",
                          "lines": bill["body"]["lines"] } }),
    )
    .await;
    let bill = run(&t, "vendor_invoice.post", json!({ "id": id(&bill) })).await;
    assert_eq!(bill["status"], "posted");
    // Nothing went to price variance: the invoice clears what was received.
    let variance = t
        .count(&format!(
            "SELECT count(*) FROM gl_entry e JOIN posting p ON p.id = e.posting_id
             JOIN purchasing_settings s ON s.price_variance_account_id = e.account_id
             WHERE p.document_id = '{}'",
            id(&bill)
        ))
        .await;
    assert_eq!(variance, 0);
    t.stop().await;
}

/// An approved order for `qty` units of the site's item at `price`.
async fn order(t: &TestApp, s: &Site, qty: &str, price: &str) -> Value {
    let (status, po) = t
        .post(
            &t.admin,
            "/api/documents/purchase_order",
            json!({ "company_id": s.company, "doc_date": "2026-03-02",
                    "body": { "vendor_id": s.vendor, "lines": [
                        { "item_id": s.item, "warehouse_id": s.warehouse,
                          "qty": qty, "unit_price": price }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{po}");
    run(t, "purchase_order.approve", json!({ "id": id(&po) })).await
}

/// A complete ticket of the site's item from its vendor.
async fn ticket(t: &TestApp, s: &Site, gross: &str, tare: &str, readings: Value) -> Value {
    run(
        t,
        "scale_ticket.record",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                "gross": gross, "tare": tare, "gross_at": "2026-03-04T10:00:00Z",
                "party_id": s.vendor, "item_id": s.item, "readings": readings }),
    )
    .await
}

#[tokio::test]
async fn a_ticket_with_a_draft_receipt_is_neither_voided_nor_corrected() {
    let t = TestApp::start().await;
    let s = site(&t).await;
    let po = order(&t, &s, "1000", "4").await;
    let first = ticket(&t, &s, "30000", "12000", json!([])).await;
    let receipt = run(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&first), "purchase_order_id": id(&po), "weight_per_unit": "25" }),
    )
    .await;
    assert_eq!(receipt["status"], "draft");

    // Voided or corrected, the ticket would leave its draft to be posted
    // beside the receipt of its correction.
    let (_, message) = refused(
        &t,
        "scale_ticket.void",
        json!({ "id": id(&first), "reason": "wrong truck" }),
    )
    .await;
    assert!(message.contains("delete or cancel it first"), "{message}");
    let (_, message) = refused(
        &t,
        "scale_ticket.correct",
        json!({ "id": id(&first), "reason": "tare keyed wrong", "tare": "11000" }),
    )
    .await;
    assert!(message.contains("delete or cancel it first"), "{message}");

    // Once the draft is deleted the ticket is corrected, and its
    // correction is received.
    run(
        &t,
        "document.delete",
        json!({ "doc_type": "purchase_receipt", "id": id(&receipt) }),
    )
    .await;
    let fixed = run(
        &t,
        "scale_ticket.correct",
        json!({ "id": id(&first), "reason": "tare keyed wrong", "tare": "11000" }),
    )
    .await;
    assert_eq!(dec(&fixed["body"]["net"]), 19000.0);

    // A receipt that still stands for the ticket corrected (made before
    // this was refused) keeps the correction from being received twice.
    let stray = run(&t, "purchase_order.receive", json!({ "id": id(&po) })).await;
    sqlx::query(&format!(
        "INSERT INTO document_link (from_id, to_id, kind) VALUES ('{}', '{}', 'scale_ticket')",
        id(&first),
        id(&stray)
    ))
    .execute(&t.pool)
    .await
    .unwrap();
    let (_, message) = refused(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&fixed), "purchase_order_id": id(&po), "weight_per_unit": "25" }),
    )
    .await;
    assert!(message.contains("a ticket it corrects"), "{message}");
    run(
        &t,
        "document.delete",
        json!({ "doc_type": "purchase_receipt", "id": id(&stray) }),
    )
    .await;
    run(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&fixed), "purchase_order_id": id(&po), "weight_per_unit": "25" }),
    )
    .await;
    t.stop().await;
}

#[tokio::test]
async fn a_correction_never_swaps_gross_and_tare() {
    let t = TestApp::start().await;
    let s = site(&t).await;
    let first = ticket(&t, &s, "30000", "12000", json!([])).await;
    for input in [
        json!({ "id": id(&first), "reason": "keyed wrong", "tare": "31000" }),
        json!({ "id": id(&first), "reason": "keyed wrong", "gross": "12000" }),
        json!({ "id": id(&first), "reason": "keyed wrong", "gross": "10000", "tare": "20000" }),
    ] {
        let (_, message) = refused(&t, "scale_ticket.correct", input).await;
        assert!(message.contains("less than the gross"), "{message}");
    }
    // Nothing was voided by a refused correction.
    let read = run(&t, "scale_ticket.get", json!({ "id": id(&first) })).await;
    assert_eq!(read["status"], "complete");
    t.stop().await;
}

#[tokio::test]
async fn a_ticket_is_received_only_from_a_vendor() {
    let t = TestApp::start().await;
    let s = site(&t).await;
    let po = order(&t, &s, "1000", "4").await;
    let customer = t
        .create("customer", json!({ "code": "C1", "name": "Buyer" }))
        .await;
    let from_customer = run(
        &t,
        "scale_ticket.record",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                "gross": "30000", "tare": "12000", "party_id": customer,
                "party_entity": "customer", "item_id": s.item }),
    )
    .await;
    let (_, message) = refused(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&from_customer), "purchase_order_id": id(&po),
                "weight_per_unit": "25" }),
    )
    .await;
    assert!(message.contains("not a vendor"), "{message}");
    t.stop().await;
}

#[tokio::test]
async fn a_typed_weight_is_kept_as_entered_and_takes_its_own_permission() {
    let t = TestApp::start().await;
    let s = site(&t).await;
    let clerk = t
        .user_with_role(
            "clerk@example.com",
            &[
                "scale_ticket:create",
                "scale_ticket:update",
                "scale_ticket:read",
                "scale:read",
                "vehicle:read",
            ],
            &s.company,
        )
        .await;
    // Without scale_ticket:enter_weight a weight is read, never typed.
    let (status, body) = t
        .command(
            &clerk,
            "scale_ticket.weigh_in",
            json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                    "weight": "30000" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &clerk,
            "scale_ticket.record",
            json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                    "gross": "30000", "tare": "12000" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Typed by one who may, it says so.
    let open = run(
        &t,
        "scale_ticket.weigh_in",
        json!({ "company_id": s.company, "direction": "in", "scale_id": s.scale,
                "weight": "30000", "vehicle_id": s.truck }),
    )
    .await;
    assert_eq!(open["body"]["gross_source"], "entered");
    let (status, body) = t
        .command(
            &clerk,
            "scale_ticket.weigh_out",
            json!({ "id": id(&open), "weight": "12000" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A vehicle's stored tare is kept by a weighing only, never typed.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/vehicle",
            json!({ "company_id": s.company, "code": "TRK-8", "tare": "100" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    for field in [
        json!({ "tare": "100" }),
        json!({ "tare_at": "2026-03-01T00:00:00Z" }),
        json!({ "tare_scale_id": s.scale }),
        json!({ "tare_uom": "lb" }),
    ] {
        let (status, body) = t
            .patch(
                &t.admin,
                &format!("/api/entities/vehicle/{}", s.truck),
                field,
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    t.stop().await;
}

#[tokio::test]
async fn a_ticket_waits_for_a_linked_document_being_posted() {
    let t = TestApp::start().await;
    let s = site(&t).await;
    let po = order(&t, &s, "1000", "4").await;
    let first = ticket(&t, &s, "30000", "12000", json!([])).await;
    let receipt = run(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&first), "purchase_order_id": id(&po), "weight_per_unit": "25" }),
    )
    .await;
    // The receipt is held as posting holds it: the readings wait for it
    // rather than change under a posting that has not yet committed.
    let mut held = t.pool.begin().await.unwrap();
    sqlx::query(&format!(
        "SELECT id FROM document WHERE id = '{}' FOR UPDATE",
        id(&receipt)
    ))
    .execute(&mut *held)
    .await
    .unwrap();
    let measure =
        json!({ "id": id(&first), "readings": [{ "attribute": "moisture", "value": "14" }] });
    let waited = tokio::time::timeout(
        std::time::Duration::from_millis(700),
        t.command(&t.admin, "scale_ticket.measure", measure.clone()),
    )
    .await;
    assert!(waited.is_err(), "measured past a held receipt: {waited:?}");
    held.rollback().await.unwrap();
    run(&t, "scale_ticket.measure", measure).await;
    t.stop().await;
}

#[tokio::test]
async fn an_invoice_takes_the_adjustments_of_the_goods_it_is_for() {
    let t = TestApp::start().await;
    let s = site(&t).await;
    // Damage over 2: 0.10 off the price of a unit.
    let damage = t
        .create(
            "discount_schedule",
            json!({ "company_id": s.company, "code": "DMG", "name": "Damage",
                    "attribute": "damage", "method": "stepped" }),
        )
        .await;
    t.create(
        "discount_schedule_step",
        json!({ "schedule_id": damage, "from_value": "2", "price_adjustment": "-0.10" }),
    )
    .await;
    let po = order(&t, &s, "1000", "4").await;
    let receive = |ticket: Value| {
        let t = &t;
        let po = id(&po);
        async move {
            let receipt = run(
                t,
                "scale_ticket.create_receipt",
                json!({ "id": id(&ticket), "purchase_order_id": po, "weight_per_unit": "25" }),
            )
            .await;
            run(t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await
        }
    };
    // 100 units damaged (10 off), invoiced with the discount.
    let damaged = ticket(
        &t,
        &s,
        "14500",
        "12000",
        json!([{ "attribute": "damage", "value": "3" }]),
    )
    .await;
    receive(damaged).await;
    let bill = run(&t, "purchase_order.invoice", json!({ "id": id(&po) })).await;
    assert_eq!(dec(&bill["body"]["lines"][0]["discount_amount"]), 10.0);
    let bill = run(
        &t,
        "document.update",
        json!({ "doc_type": "vendor_invoice", "id": id(&bill), "version": bill["version"],
                "body": { "purchase_order_id": id(&po), "vendor_reference": "INV-1",
                          "lines": bill["body"]["lines"] } }),
    )
    .await;
    run(&t, "vendor_invoice.post", json!({ "id": id(&bill) })).await;

    // 100 more, sound: their invoice takes nothing off.
    let sound = ticket(&t, &s, "14500", "12000", json!([])).await;
    receive(sound).await;
    let bill = run(&t, "purchase_order.invoice", json!({ "id": id(&po) })).await;
    let line = &bill["body"]["lines"][0];
    assert_eq!(dec(&line["qty"]), 100.0);
    assert!(
        line["discount_amount"].is_null() || dec(&line["discount_amount"]) == 0.0,
        "{line}"
    );
    assert_eq!(dec(&line["unit_price"]), 4.0);
    t.stop().await;
}
