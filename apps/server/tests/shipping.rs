//! Shipping (#22): a delivery packed into two packages, labeled through a
//! carrier's connection (a test double) and shipped without EDI; partial
//! shipments and several orders in one package; a late inbound parcel
//! moving its purchase order's date and blocking the production order
//! that needs it; "delivered" asking a person to count, never receiving;
//! damage drafting a return; a load with stops, fill, tender and dispatch.

use crate::common;
use crate::handling_units::{Plant, plant};

use std::time::Duration;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use erpcraft_kernel::Utc;
use erpcraft_kernel::outbox;
use serde_json::{Value, json};

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn get(t: &TestApp, doc_type: &str, doc: &str) -> Value {
    ok(
        t,
        "document.get",
        json!({ "doc_type": doc_type, "id": doc }),
    )
    .await
}

/// Run the outbox and the jobs until `done` holds, or fail after a while.
async fn until<F, Fut>(t: &TestApp, what: &str, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..100 {
        outbox::deliver_batch(&t.kernel, 100).await.unwrap();
        if done().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never happened: {what}");
}

fn day(offset: i64) -> String {
    let mut date = Utc::now().date_naive();
    for _ in 0..offset.abs() {
        date = if offset > 0 {
            date.succ_opt().unwrap()
        } else {
            date.pred_opt().unwrap()
        };
    }
    date.to_string()
}

/// A carrier whose connection is a test double: the label action answers
/// with two labels and a tracking number; the rate action is an inline
/// read.
async fn carrier(t: &TestApp, p: &Plant, code: &str) -> String {
    let connection = ok(
        t,
        "connection.create",
        json!({ "company_id": p.c, "code": format!("{}-api", code.to_lowercase()),
                "system": "Parcel carrier", "base_url": "https://carrier.example.com/v1",
                "auth": { "kind": "none" }, "test_double": true }),
    )
    .await;
    let connection = id(&connection);
    ok(
        t,
        "connection.set_action",
        json!({ "id": connection, "name": "label", "method": "POST", "path": "/labels",
                "body": { "shipment": { "from": "input.shipment" },
                          "packages": { "from": "input.packages" } },
                "example": { "status": 200, "body": {
                    "tracking_number": "PCL999",
                    "amount": "12.50", "currency": "USD",
                    "packages": [
                        { "package_no": 1, "tracking_number": "PCL999-1",
                          "label": "^XA^FO50,50^FDBOX 1^FS^XZ" },
                        { "package_no": 2, "tracking_number": "PCL999-2",
                          "label": "^XA^FO50,50^FDBOX 2^FS^XZ" }
                    ] } } }),
    )
    .await;
    ok(
        t,
        "connection.set_action",
        json!({ "id": connection, "name": "rate", "method": "GET", "path": "/rates",
                "inline": true,
                "example": { "status": 200, "body": { "rates": [
                    { "service": "ground", "amount": "12.50", "currency": "USD",
                      "transit_days": 3 },
                    { "service": "express", "amount": "31.00", "currency": "USD",
                      "transit_days": 1 }
                ] } } }),
    )
    .await;
    t.create(
        "carrier_account",
        json!({ "company_id": p.c, "code": code, "name": "Parcel carrier",
                "carrier_code": "PCL", "mode": "parcel", "connection_id": connection,
                "label_action": "label", "rate_action": "rate",
                "default_service": "ground" }),
    )
    .await
}

/// The load's tender waiting for an answer.
async fn live(t: &TestApp, load: &Value) -> Value {
    let tenders = ok(t, "load.tenders", json!({ "id": id(load) })).await;
    tenders["tenders"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["status"] == "sent")
        .unwrap_or_else(|| panic!("no live tender: {tenders}"))["id"]
        .clone()
}

async fn sales_order(t: &TestApp, p: &Plant, qty: &str) -> Value {
    let sale = p
        .draft(
            t,
            "sales_order",
            json!({ "customer_id": p.customer, "lines": [
                { "item_id": p.bolt, "warehouse_id": p.plant, "qty": qty,
                  "unit_price": "10.00" }] }),
        )
        .await;
    ok(t, "sales_order.approve", json!({ "id": id(&sale) })).await
}

async fn edit(t: &TestApp, doc: &Value, change: impl FnOnce(&mut Value)) -> Value {
    let mut body = doc["body"].clone();
    change(&mut body);
    let (status, changed) = t
        .patch(
            &t.admin,
            &format!(
                "/api/documents/{}/{}",
                doc["doc_type"].as_str().unwrap(),
                id(doc)
            ),
            json!({ "version": doc["version"], "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    changed
}

#[tokio::test]
async fn a_delivery_ships_in_two_packages_labeled_by_a_carrier_double() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    p.receive(&t, &p.bolt, &p.plant, "20", json!([]), None)
        .await;
    t.create(
        "shipping_settings",
        json!({ "company_id": p.c, "post_on_ship": true }),
    )
    .await;
    let boxes = t
        .create(
            "package_type",
            json!({ "company_id": p.c, "code": "BOX", "name": "Box", "length": "40",
                    "width": "30", "height": "20", "tare_weight": "0.4" }),
        )
        .await;
    let account = carrier(&t, &p, "PARCEL").await;

    // An ordinary delivery: no EDI anywhere.
    let order = sales_order(&t, &p, "10").await;
    let delivery = ok(&t, "sales_order.deliver", json!({ "id": id(&order) })).await;
    let shipment = ok(
        &t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "outbound",
                "document_ids": [id(&delivery)], "carrier_account_id": account }),
    )
    .await;
    assert_eq!(shipment["status"], "draft");
    assert_eq!(shipment["body"]["lines"].as_array().unwrap().len(), 1);
    assert_eq!(dec(&shipment["body"]["lines"][0]["qty"]), 10.0);
    assert!(
        shipment["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["id"] == delivery["id"]),
        "{shipment}"
    );

    // Two boxes: six in one, four in the other.
    let packed = edit(&t, &shipment, |b| {
        b["packages"] = json!([
            { "package_no": 1, "package_type_id": boxes },
            { "package_no": 2, "package_type_id": boxes },
        ]);
        b["contents"] = json!([
            { "package_no": 1, "shipment_line_no": 1, "qty": "6" },
            { "package_no": 2, "shipment_line_no": 1, "qty": "4" },
        ]);
    })
    .await;
    // Booking wants every package weighed.
    let (status, body) = t
        .command(&t.admin, "shipment.book", json!({ "id": id(&packed) }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("weigh"));
    for (no, weight) in [(1, "6.2"), (2, "4.1")] {
        ok(
            &t,
            "shipment.weigh",
            json!({ "id": id(&packed), "package_no": no, "weight": weight,
                    "scale": "dock-scale-1" }),
        )
        .await;
    }
    let weighed = get(&t, "shipment", &id(&packed)).await;
    assert_eq!(weighed["body"]["packages"][0]["weight_source"], "scale");
    assert_eq!(weighed["body"]["packages"][0]["weight_uom"], "kg");

    // Rates: the double answers inline.
    let rates = ok(&t, "shipment.rate", json!({ "id": id(&packed) })).await;
    assert_eq!(rates["rates"].as_array().unwrap().len(), 2, "{rates}");
    assert_eq!(rates["rates"][0]["service"], "ground");

    // Booked: the label is asked for after commit and comes back.
    let booked = ok(&t, "shipment.book", json!({ "id": id(&packed) })).await;
    assert_eq!(booked["status"], "booked");
    assert_eq!(booked["body"]["label_pending"], true);
    let (status, body) = t
        .command(&t.admin, "shipment.ship", json!({ "id": id(&packed) }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "not before its label: {body}");
    until(&t, "the label is kept", || async {
        get(&t, "shipment", &id(&packed)).await["body"]["label_pending"] == false
    })
    .await;
    let labeled = get(&t, "shipment", &id(&packed)).await;
    assert_eq!(labeled["body"]["tracking_number"], "PCL999", "{labeled}");
    assert_eq!(labeled["body"]["label_error"], Value::Null);
    assert_eq!(dec(&labeled["body"]["freight_amount"]), 12.5);
    let packages = labeled["body"]["packages"].as_array().unwrap();
    assert_eq!(packages[1]["tracking_number"], "PCL999-2");
    let labels = ok(
        &t,
        "attachment.list",
        json!({ "resource": "shipment", "record_id": id(&packed) }),
    )
    .await;
    let rows = labels["rows"]
        .as_array()
        .or(labels["items"].as_array())
        .unwrap();
    assert_eq!(rows.len(), 2, "{labels}");
    assert!(
        rows.iter().any(|r| Some(id(r))
            == packages[0]["label_attachment_id"]
                .as_str()
                .map(str::to_owned)),
        "{labels}"
    );

    // Shipped: in transit, the event carries the tracking, the delivery is
    // posted after commit.
    let shipped = ok(&t, "shipment.ship", json!({ "id": id(&packed) })).await;
    assert_eq!(shipped["status"], "in_transit");
    assert_eq!(shipped["body"]["freight_to"], "expense");
    let event: Value = sqlx::query_scalar(
        "SELECT payload FROM outbox_event WHERE topic = 'shipping.shipped' ORDER BY id LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(event["payload"]["tracking_number"], "PCL999");
    assert_eq!(event["payload"]["packages"].as_array().unwrap().len(), 2);
    assert_eq!(
        event["payload"]["documents"][0]["doc_type"],
        "sales_delivery"
    );
    until(&t, "the delivery is posted", || async {
        get(&t, "sales_delivery", &id(&delivery)).await["status"] == "posted"
    })
    .await;
    assert_eq!(
        t.count("SELECT count(*) FROM document WHERE doc_type LIKE 'edi%'")
            .await,
        0
    );
    t.stop().await;
}

#[tokio::test]
async fn partial_shipments_and_several_orders_in_one_package() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let first = sales_order(&t, &p, "10").await;
    let second = sales_order(&t, &p, "5").await;

    // Six of the first order go now.
    let now = ok(
        &t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "outbound", "document_ids": [id(&first)] }),
    )
    .await;
    let now = edit(&t, &now, |b| b["lines"][0]["qty"] = json!("6")).await;
    // The rest of it and the second order share one box.
    let later = ok(
        &t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "outbound",
                "document_ids": [id(&first), id(&second)] }),
    )
    .await;
    let lines = later["body"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2, "{later}");
    assert_eq!(dec(&lines[0]["qty"]), 4.0, "what is left of the first");
    assert_eq!(dec(&lines[1]["qty"]), 5.0);
    let later = edit(&t, &later, |b| {
        b["packages"] = json!([{ "package_no": 1, "weight": "9" }]);
        b["contents"] = json!([
            { "package_no": 1, "shipment_line_no": 1, "qty": "4" },
            { "package_no": 1, "shipment_line_no": 2, "qty": "5" },
        ]);
    })
    .await;
    assert_eq!(later["body"]["packages"][0]["weight_source"], "manual");
    // A box cannot hold more of a line than it has.
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/documents/shipment/{}", id(&later)),
            json!({ "version": later["version"], "body": {
                "direction": "outbound", "lines": later["body"]["lines"],
                "packages": [{ "package_no": 1 }],
                "contents": [{ "package_no": 1, "shipment_line_no": 1, "qty": "7" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Nothing is left of either order for a third shipment.
    let (status, body) = t
        .command(
            &t.admin,
            "shipment.draft_from",
            json!({ "company_id": p.c, "direction": "outbound",
                    "document_ids": [id(&first), id(&second)] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A company that charges freight on the invoice says so.
    let (status, rule) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": p.c, "point": "shipment.freight", "effect": "value",
                    "condition": "facts.direction == 'outbound'", "value": "'invoice'" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rule}");
    let shipped = ok(
        &t,
        "shipment.ship",
        json!({ "id": id(&later), "freight_amount": "20" }),
    )
    .await;
    assert_eq!(shipped["status"], "in_transit");
    assert_eq!(shipped["body"]["freight_to"], "invoice");
    // Cancelling the first frees its six for another shipment.
    ok(&t, "shipment.cancel", json!({ "id": id(&now) })).await;
    let again = ok(
        &t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "outbound", "document_ids": [id(&first)] }),
    )
    .await;
    assert_eq!(dec(&again["body"]["lines"][0]["qty"]), 6.0);
    t.stop().await;
}

/// A purchase order for 50 bolts expected in ten days, and a production
/// order due in twelve that needs them.
async fn inbound(t: &TestApp, p: &Plant) -> (Value, Value, Value) {
    let product = t
        .create("item", json!({ "code": "KIT", "name": "Kit" }))
        .await;
    let bom = t
        .create(
            "bom",
            json!({ "item_id": product, "code": "KIT-1", "name": "Kit", "output_qty": "1" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": p.bolt, "qty": "4" }),
    )
    .await;
    let job = p
        .draft(
            t,
            "production_order",
            json!({ "bom_id": bom, "qty": "5", "warehouse_id": p.plant, "due_date": day(12) }),
        )
        .await;
    let job = ok(t, "production_order.release", json!({ "id": id(&job) })).await;
    let po = p
        .draft(
            t,
            "purchase_order",
            json!({ "vendor_id": p.vendor, "expected_date": day(10), "lines": [
                { "item_id": p.bolt, "warehouse_id": p.plant, "qty": "50",
                  "unit_price": "2.00" }] }),
        )
        .await;
    let po = ok(t, "purchase_order.approve", json!({ "id": id(&po) })).await;
    let shipment = ok(
        t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "inbound", "document_ids": [id(&po)],
                "tracking_number": "TRK-1", "expected_date": day(10),
                "party_id": p.vendor }),
    )
    .await;
    (job, po, shipment)
}

fn late(blockers: &Value) -> Vec<Value> {
    blockers["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["kind"] == "arrival_late")
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_late_parcel_moves_the_order_date_and_blocks_the_job_that_needs_it() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let (job, po, shipment) = inbound(&t, &p).await;
    assert_eq!(shipment["body"]["promised_date"], day(10));
    let before = ok(
        &t,
        "document.blockers",
        json!({ "doc_type": "production_order", "id": id(&job) }),
    )
    .await;
    assert!(late(&before).is_empty(), "{before}");

    // The carrier says it moved: now expected in twenty days.
    let tracked = ok(
        &t,
        "shipment.track_number",
        json!({ "company_id": p.c, "tracking_number": "TRK-1", "events": [
            { "status": "delayed", "occurred_at": Utc::now(), "expected_date": day(20),
              "external_id": "ev-1", "location": "Hub" }] }),
    )
    .await;
    assert_eq!(tracked["status"], "in_transit");
    assert_eq!(tracked["body"]["expected_date"], day(20));
    assert_eq!(
        tracked["body"]["promised_date"],
        day(10),
        "the promise stays"
    );
    // The same event again is kept once.
    ok(
        &t,
        "shipment.track_number",
        json!({ "company_id": p.c, "tracking_number": "TRK-1", "events": [
            { "status": "delayed", "occurred_at": Utc::now(), "external_id": "ev-1" }] }),
    )
    .await;
    let tracking = ok(&t, "shipping.tracking", json!({ "id": id(&shipment) })).await;
    assert_eq!(
        tracking["events"].as_array().unwrap().len(),
        1,
        "{tracking}"
    );

    // The purchase order's expected date moves, which planning reads.
    until(&t, "the order's date moves", || async {
        get(&t, "purchase_order", &id(&po)).await["body"]["expected_date"] == json!(day(20))
    })
    .await;

    // The production order that needs the bolts is blocked by it.
    let after = ok(
        &t,
        "document.blockers",
        json!({ "doc_type": "production_order", "id": id(&job) }),
    )
    .await;
    let found = late(&after);
    assert_eq!(found.len(), 1, "{after}");
    assert_eq!(found[0]["facts"]["shipment_id"], shipment["id"]);
    assert_eq!(found[0]["facts"]["item_id"], json!(p.bolt));
    assert_eq!(
        found[0]["resolve"][0]["command"],
        "shipment.refresh_tracking"
    );
    // The purchase order itself is not blocked by what it brings.
    let own = ok(
        &t,
        "document.blockers",
        json!({ "doc_type": "purchase_order", "id": id(&po), "step": "purchase_order.receive" }),
    )
    .await;
    assert!(late(&own).is_empty(), "{own}");

    // The dock shows it late, with the job waiting for it.
    let dock = ok(
        &t,
        "shipping.dock",
        json!({ "company_id": p.c, "waiting_doc_types": ["production_order"] }),
    )
    .await;
    let row = &dock["late"][0];
    assert_eq!(row["id"], shipment["id"], "{dock}");
    assert_eq!(row["late_by_days"], 10);
    assert_eq!(row["waiting"][0]["id"], job["id"]);
    t.stop().await;
}

#[tokio::test]
async fn delivered_asks_a_person_to_count_and_damage_drafts_a_return() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let (_, po, shipment) = inbound(&t, &p).await;
    let receipts = "SELECT count(*) FROM document WHERE doc_type = 'purchase_receipt'";
    let delivered = ok(
        &t,
        "shipment.track",
        json!({ "id": id(&shipment), "source": "carrier", "events": [
            { "status": "in_transit", "occurred_at": "2026-12-01T08:00:00Z" },
            { "status": "delivered", "occurred_at": Utc::now(), "location": "Dock 4" }] }),
    )
    .await;
    assert_eq!(delivered["status"], "delivered");
    until(&t, "a task asks someone to count it", || async {
        t.count(&format!(
            "SELECT count(*) FROM task WHERE record_id = '{}' AND state = 'open'",
            id(&shipment)
        ))
        .await
            == 1
    })
    .await;
    // Delivered is not received: no receipt was made, the order is open.
    assert_eq!(t.count(receipts).await, 0);
    assert_eq!(get(&t, "purchase_order", &id(&po)).await["status"], "open");

    // A receipt of part of it does not take the shipment in.
    let part = ok(&t, "purchase_order.receive", json!({ "id": id(&po) })).await;
    let part = edit(&t, &part, |b| b["lines"][0]["qty"] = json!("20")).await;
    ok(&t, "purchase_receipt.post", json!({ "id": id(&part) })).await;
    for _ in 0..5 {
        outbox::deliver_batch(&t.kernel, 100).await.unwrap();
    }
    assert_eq!(
        get(&t, "shipment", &id(&shipment)).await["status"],
        "delivered"
    );

    // A person counts the rest and posts its receipt: the shipment is
    // received, and the task closes.
    let receipt = ok(&t, "purchase_order.receive", json!({ "id": id(&po) })).await;
    ok(&t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await;
    until(&t, "the shipment is received", || async {
        get(&t, "shipment", &id(&shipment)).await["status"] == "received"
    })
    .await;
    until(&t, "the task closes", || async {
        t.count(&format!(
            "SELECT count(*) FROM task WHERE record_id = '{}' AND state = 'open'",
            id(&shipment)
        ))
        .await
            == 0
    })
    .await;

    // Two were damaged: a photo, and a return of those two is drafted.
    let photo = ok(
        &t,
        "attachment.add",
        json!({ "resource": "shipment", "record_id": id(&shipment), "name": "crushed.jpg",
                "kind": "photo", "media_type": "image/jpeg", "content_base64": "/9j/4AAQ" }),
    )
    .await;
    let reported = ok(
        &t,
        "shipment.report_exception",
        json!({ "id": id(&shipment), "photo_ids": [id(&photo)], "lines": [
            { "kind": "damaged", "item_id": p.bolt, "qty": "2", "note": "crushed box" }] }),
    )
    .await;
    assert_eq!(reported["rows"][0]["source_document_id"], po["id"]);
    until(&t, "a return is drafted", || async {
        let rows = ok(&t, "shipment.exceptions", json!({ "id": id(&shipment) })).await;
        !rows["rows"][0]["return_document_id"].is_null()
            || !rows["rows"][0]["return_error"].is_null()
    })
    .await;
    let rows = ok(&t, "shipment.exceptions", json!({ "id": id(&shipment) })).await;
    assert_eq!(rows["rows"][0]["return_error"], Value::Null, "{rows}");
    let ret = get(
        &t,
        "purchase_return",
        rows["rows"][0]["return_document_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(ret["status"], "draft");
    let lines = ret["body"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "{ret}");
    assert_eq!(dec(&lines[0]["qty"]), 2.0);

    // The vendor's on-time record counts it: delivered late? No, early.
    let on_time = ok(
        &t,
        "shipping.on_time",
        json!({ "company_id": p.c, "from": day(-1), "to": day(1) }),
    )
    .await;
    let vendor = &on_time["parties"][0];
    assert_eq!(vendor["party_id"], json!(p.vendor), "{on_time}");
    assert_eq!(vendor["shipments"], 1);
    assert_eq!(vendor["on_time"], 1);
    assert_eq!(vendor["exceptions"], 1);
    t.stop().await;
}

#[tokio::test]
async fn a_load_with_stops_is_filled_tendered_and_dispatched() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let pallet = t
        .create(
            "package_type",
            json!({ "company_id": p.c, "code": "PAL", "name": "Pallet", "length": "120",
                    "width": "100", "height": "100", "floor_positions": "1",
                    "stack_limit": 2 }),
        )
        .await;
    let trailer = t
        .create(
            "vehicle_type",
            json!({ "company_id": p.c, "code": "VAN", "name": "Small van",
                    "floor_positions": "2", "max_weight": "1000", "max_volume": "10" }),
        )
        .await;
    let truckload = t
        .create(
            "carrier_account",
            json!({ "company_id": p.c, "code": "TL", "name": "Truckload carrier",
                    "mode": "truckload" }),
        )
        .await;
    let hu = erpcraft_kernel::new_id().to_string();
    let mut shipments = vec![];
    for (n, weights) in [vec!["100", "100", "100"], vec!["900"]]
        .into_iter()
        .enumerate()
    {
        let draft = p
            .draft(
                &t,
                "shipment",
                json!({ "direction": "outbound", "lines": [
                    { "description": format!("goods {n}"), "qty": "1" }] }),
            )
            .await;
        let packages: Vec<Value> = weights
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let mut p = json!({ "package_no": i + 1, "package_type_id": pallet,
                                    "weight": w });
                if n == 0 && i == 0 {
                    p["hu_id"] = json!(hu);
                }
                p
            })
            .collect();
        let draft = edit(&t, &draft, |b| {
            b["packages"] = json!(packages);
            b["contents"] = json!([{ "package_no": 1, "shipment_line_no": 1, "qty": "1" }]);
        })
        .await;
        shipments.push(id(&draft));
    }
    let load = p
        .draft(
            &t,
            "load",
            json!({ "carrier_account_id": truckload, "vehicle_type_id": trailer,
                    "dock": "door-3", "planned_date": day(1),
                    "stops": [
                        { "stop_no": 1, "address": "First customer",
                          "appointment_from": "2026-12-22T08:00:00Z",
                          "appointment_to": "2026-12-22T10:00:00Z" },
                        { "stop_no": 2, "address": "Second customer" }],
                    "shipments": [
                        { "shipment_id": shipments[0], "stop_no": 1 },
                        { "shipment_id": shipments[1], "stop_no": 2 }] }),
        )
        .await;
    // Three pallets stacked two high take two positions; the fourth a
    // third: over the van's two, and over its weight.
    let fill = ok(&t, "load.fill", json!({ "id": id(&load) })).await;
    assert_eq!(dec(&fill["used"]["floor_positions"]), 3.0, "{fill}");
    assert_eq!(dec(&fill["used"]["weight"]), 1200.0);
    assert_eq!(dec(&fill["used"]["volume"]), 4.8);
    assert_eq!(fill["over"], json!(["floor_positions", "weight"]));
    assert_eq!(dec(&fill["by_stop"][0]["used"]["floor_positions"]), 2.0);

    let (status, body) = t
        .command(&t.admin, "load.tender", json!({ "id": id(&load) }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Tendered anyway: kept for a person to send, as the carrier has no
    // connection.
    let tendered = ok(
        &t,
        "load.tender",
        json!({ "id": id(&load), "rate": "800", "currency": "USD", "allow_over": true }),
    )
    .await;
    assert_eq!(tendered["status"], "tendered");
    let rejected = ok(
        &t,
        "load.respond",
        json!({ "id": id(&load), "tender_id": live(&t, &load).await, "accepted": false,
                "reason": "no trucks" }),
    )
    .await;
    assert_eq!(rejected["status"], "rejected");
    let rejected_tender =
        ok(&t, "load.tenders", json!({ "id": id(&load) })).await["tenders"][0]["id"].clone();
    ok(
        &t,
        "load.tender",
        json!({ "id": id(&load), "rate": "900", "allow_over": true }),
    )
    .await;
    // An answer is to the live tender, not to one answered before.
    let (status, body) = t
        .command(
            &t.admin,
            "load.respond",
            json!({ "id": id(&load), "tender_id": rejected_tender, "accepted": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let accepted = ok(
        &t,
        "load.respond",
        json!({ "id": id(&load), "tender_id": live(&t, &load).await, "accepted": true,
                "carrier_reference": "PRO-77" }),
    )
    .await;
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(dec(&accepted["body"]["rate"]), 900.0);
    // A change after acceptance: tendered again, the accepted one
    // superseded.
    ok(
        &t,
        "load.tender",
        json!({ "id": id(&load), "rate": "950", "allow_over": true }),
    )
    .await;
    let tenders = ok(&t, "load.tenders", json!({ "id": id(&load) })).await;
    let statuses: Vec<&str> = tenders["tenders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["sent", "superseded", "rejected"], "{tenders}");
    ok(
        &t,
        "load.respond",
        json!({ "id": id(&load), "tender_id": live(&t, &load).await, "accepted": true }),
    )
    .await;

    // A pallet scanned on at the dock.
    let scanned = ok(&t, "load.scan_on", json!({ "id": id(&load), "hu_id": hu })).await;
    assert_eq!(scanned["package_no"], 1);
    assert_eq!(scanned["remaining"], 3);

    let dispatched = ok(
        &t,
        "load.dispatch",
        json!({ "id": id(&load), "seal_number": "S-1", "allow_over": true }),
    )
    .await;
    assert_eq!(dispatched["status"], "dispatched");
    for s in &shipments {
        assert_eq!(get(&t, "shipment", s).await["status"], "in_transit");
    }
    let stop = ok(
        &t,
        "load.record_stop",
        json!({ "id": id(&load), "stop_no": 1, "arrived_at": "2026-12-22T08:30:00Z",
                "departed_at": "2026-12-22T09:00:00Z" }),
    )
    .await;
    assert_eq!(stop["status"], "dispatched");
    assert_eq!(
        get(&t, "shipment", &shipments[0]).await["status"],
        "delivered"
    );
    assert_eq!(
        get(&t, "shipment", &shipments[1]).await["status"],
        "in_transit"
    );
    let done = ok(
        &t,
        "load.record_stop",
        json!({ "id": id(&load), "stop_no": 2, "departed_at": "2026-12-22T12:00:00Z" }),
    )
    .await;
    assert_eq!(done["status"], "completed");
    t.stop().await;
}

/// The same goods are planned once: through an order and its delivery, a
/// document named twice, or a line keyed in by hand.
#[tokio::test]
async fn the_same_goods_are_not_on_two_shipments() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let order = sales_order(&t, &p, "10").await;
    let order_line = order["body"]["lines"][0]["id"].clone();
    let delivery = ok(&t, "sales_order.deliver", json!({ "id": id(&order) })).await;

    // Named twice, an order gives its goods once.
    let first = ok(
        &t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "outbound",
                "document_ids": [id(&order), id(&order)] }),
    )
    .await;
    let lines = first["body"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 1, "{first}");
    assert_eq!(lines[0]["origin_line_id"], order_line);
    // Its delivery carries the same goods: nothing is left of them.
    let (status, body) = t
        .command(
            &t.admin,
            "shipment.draft_from",
            json!({ "company_id": p.c, "direction": "outbound",
                    "document_ids": [id(&delivery)] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Six go on the first; the delivery's shipment takes the other four.
    let first = edit(&t, &first, |b| b["lines"][0]["qty"] = json!("6")).await;
    let second = ok(
        &t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "outbound",
                "document_ids": [id(&delivery)] }),
    )
    .await;
    assert_eq!(dec(&second["body"]["lines"][0]["qty"]), 4.0, "{second}");
    assert_eq!(second["body"]["lines"][0]["origin_line_id"], order_line);

    // Neither can be raised past the order's ten, nor a line of it keyed
    // in by hand on a third.
    let mut body = second["body"].clone();
    body["lines"][0]["qty"] = json!("5");
    let (status, out) = t
        .patch(
            &t.admin,
            &format!("/api/documents/shipment/{}", id(&second)),
            json!({ "version": second["version"], "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    let mut body = first["body"].clone();
    body["lines"][0]["qty"] = json!("7");
    let (status, out) = t
        .patch(
            &t.admin,
            &format!("/api/documents/shipment/{}", id(&first)),
            json!({ "version": first["version"], "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    let (status, out) = t
        .post(
            &t.admin,
            "/api/documents/shipment",
            json!({ "company_id": p.c, "body": { "direction": "outbound", "lines": [
                { "source_document_id": id(&order), "source_line_id": order_line,
                  "item_id": p.bolt, "qty": "1" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{out}");
    t.stop().await;
}

/// Only an answer to a call shipping made is kept: a call made by anyone
/// else with a key that looks like shipping's writes nothing; an answer
/// kept twice attaches its labels once; an answer to an earlier booking
/// does not touch the next.
#[tokio::test]
async fn only_answers_to_shippings_own_calls_are_kept() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let account = carrier(&t, &p, "PARCEL").await;
    let order = sales_order(&t, &p, "2").await;
    let shipment = ok(
        &t,
        "shipment.draft_from",
        json!({ "company_id": p.c, "direction": "outbound", "document_ids": [id(&order)],
                "carrier_account_id": account }),
    )
    .await;
    let shipment = edit(&t, &shipment, |b| {
        b["packages"] =
            json!([{ "package_no": 1, "weight": "2" }, { "package_no": 2, "weight": "2" }]);
        b["contents"] = json!([
            { "package_no": 1, "shipment_line_no": 1, "qty": "1" },
            { "package_no": 2, "shipment_line_no": 1, "qty": "1" }]);
    })
    .await;
    let sid = id(&shipment);
    ok(&t, "shipment.book", json!({ "id": sid })).await;
    until(&t, "the label is kept", || async {
        get(&t, "shipment", &sid).await["body"]["label_pending"] == false
    })
    .await;
    let labels = || async {
        t.count(&format!(
            "SELECT count(*) FROM attachment WHERE record_id = '{sid}' AND removed_at IS NULL"
        ))
        .await
    };
    assert_eq!(labels().await, 2);

    // The same answer again: nothing more is attached.
    let replay = format!(
        "INSERT INTO outbox_event (id, topic, payload)
         SELECT gen_random_uuid(), topic, jsonb_set(payload, '{{payload,result,tracking_number}}', $1)
         FROM outbox_event WHERE topic = 'connectors.call_succeeded'
           AND payload->'payload'->>'key' LIKE 'shipping:label:{sid}:%'"
    );
    sqlx::query(&replay)
        .bind(json!("PCL999"))
        .execute(&t.pool)
        .await
        .unwrap();
    for _ in 0..5 {
        outbox::deliver_batch(&t.kernel, 100).await.unwrap();
    }
    assert_eq!(labels().await, 2);

    // Booked again, with an account that asks for no label: the first
    // booking's answer, coming late, is not kept on this one.
    ok(&t, "shipment.unbook", json!({ "id": sid })).await;
    let plain = t
        .create(
            "carrier_account",
            json!({ "company_id": p.c, "code": "OWN", "name": "Own truck",
                    "mode": "own_fleet" }),
        )
        .await;
    ok(
        &t,
        "shipment.book",
        json!({ "id": sid, "carrier_account_id": plain }),
    )
    .await;
    sqlx::query(&replay)
        .bind(json!("OLD-1"))
        .execute(&t.pool)
        .await
        .unwrap();
    for _ in 0..5 {
        outbox::deliver_batch(&t.kernel, 100).await.unwrap();
    }
    let rebooked = get(&t, "shipment", &sid).await;
    assert_eq!(
        rebooked["body"]["tracking_number"],
        Value::Null,
        "{rebooked}"
    );

    // Someone calls a connection of their own with shipping's kind of key:
    // no pickup and no rates are written.
    let other = ok(
        &t,
        "connection.create",
        json!({ "company_id": p.c, "code": "other-api", "system": "Other",
                "base_url": "https://other.example.com", "auth": { "kind": "none" },
                "test_double": true }),
    )
    .await;
    ok(
        &t,
        "connection.set_action",
        json!({ "id": id(&other), "name": "answer", "method": "POST", "path": "/x",
                "example": { "status": 200, "body": {
                    "confirmation": "FORGED",
                    "rates": [{ "service": "forged", "amount": "0.01" }] } } }),
    )
    .await;
    for what in ["pickup", "rate"] {
        ok(
            &t,
            "connection.call",
            json!({ "id": id(&other), "action": "answer", "input": {},
                    "key": format!("shipping:{what}:{sid}:1") }),
        )
        .await;
    }
    until(&t, "the calls are answered", || async {
        t.count("SELECT count(*) FROM connector_call WHERE key LIKE 'shipping:%:1' AND status = 'succeeded'")
            .await
            == 2
    })
    .await;
    for _ in 0..5 {
        outbox::deliver_batch(&t.kernel, 100).await.unwrap();
    }
    let after = get(&t, "shipment", &sid).await;
    assert_eq!(after["body"]["pickup_confirmation"], Value::Null, "{after}");
    assert_eq!(
        t.count("SELECT count(*) FROM shipping_rate WHERE service = 'forged'")
            .await,
        0
    );
    t.stop().await;
}
