//! Lot and handling unit status, usable warehouses and shelf life: held or
//! rejected goods are left out of what is available and are refused by the
//! ledger when they would be delivered, unless the company's policy allows
//! it, with approval if it says so.

use crate::common;
use crate::handling_units::{message, plant};

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

/// The lot of FLOUR with this code, as the entity list shows it.
async fn lot(t: &TestApp, company: &str, code: &str) -> Value {
    let (status, body) = t
        .get(
            &t.admin,
            &format!("/api/entities/stock_lot?company_id={company}&code={code}"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["items"][0].clone()
}

#[tokio::test]
async fn held_lots_are_refused_and_left_out_of_what_is_available() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    // FLOUR keeps 30 days: a lot made on 1 March expires on 31 March.
    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "20",
        json!([{ "lot": "L1", "qty": "20", "manufactured_date": "2099-03-01" }]),
        None,
    )
    .await;
    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "10",
        json!([{ "lot": "L2", "qty": "10", "expiry_date": "2099-12-31" }]),
        None,
    )
    .await;
    let l1 = lot(&t, &p.c, "L1").await;
    assert_eq!(l1["expiry_date"], "2099-03-31", "{l1}");
    assert_eq!(l1["status"], "released");
    assert_eq!(lot(&t, &p.c, "L2").await["expiry_date"], "2099-12-31");

    // On hold, with a reason; the change is kept.
    let (status, body) = t
        .command(
            &t.admin,
            "stock_lot.set_status",
            json!({ "lot_id": l1["id"], "status": "hold", "reason": " " }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let held = p
        .ok(
            &t,
            "stock_lot.set_status",
            json!({ "lot_id": l1["id"], "status": "hold", "reason": "awaiting lab results" }),
        )
        .await;
    assert_eq!(held["from_status"], "released");
    assert_eq!(held["status"], "hold");
    let (_, changes) = t
        .get(
            &t.admin,
            &format!("/api/entities/stock_status_change?company_id={}", p.c),
        )
        .await;
    assert_eq!(
        changes["items"][0]["reason"], "awaiting lab results",
        "{changes}"
    );
    assert_eq!(changes["items"][0]["to_status"], "hold");
    // The status is not edited by hand.
    let (status, _) = t
        .patch(
            &t.admin,
            &format!("/api/entities/stock_lot/{}", l1["id"].as_str().unwrap()),
            json!({ "status": "released" }),
        )
        .await;
    assert_ne!(status, StatusCode::OK);
    assert_eq!(lot(&t, &p.c, "L1").await["status"], "hold");

    // Left out of what is available: on hand shows it blocked, the
    // proposal skips it, and an order reserves only the rest.
    let stock = p
        .ok(
            &t,
            "stock.on_hand",
            json!({ "company_id": p.c, "item_id": p.flour }),
        )
        .await;
    assert_eq!(dec(&stock["rows"][0]["qty"]), 30.0);
    assert_eq!(dec(&stock["rows"][0]["blocked"]), 20.0);
    let proposal = p
        .ok(
            &t,
            "stock.lot_proposal",
            json!({ "company_id": p.c, "item_id": p.flour, "warehouse_id": p.plant,
                    "qty": "15" }),
        )
        .await;
    assert_eq!(proposal["lots"], json!([{ "lot": "L2", "qty": "10" }]));
    assert_eq!(dec(&proposal["short"]), 5.0);

    let delivery = p
        .delivery(
            &t,
            &p.flour,
            &p.plant,
            "15",
            None,
            json!([{ "lot": "L1", "qty": "15" }]),
        )
        .await;
    let reserved = p
        .ok(
            &t,
            "stock.reservations",
            json!({ "company_id": p.c, "item_id": p.flour }),
        )
        .await;
    assert_eq!(dec(&reserved["rows"][0]["qty"]), 10.0, "{reserved}");

    // The ledger refuses to deliver it.
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("on hold"), "{body}");
    // Moving it is not using it: a transfer takes it to the store.
    let transfer = p
        .draft(
            &t,
            "stock_transfer",
            json!({ "from_warehouse_id": p.plant, "to_warehouse_id": p.store, "lines": [
                { "item_id": p.flour, "qty": "5", "lots": [{ "lot": "L1", "qty": "5" }] }] }),
        )
        .await;
    p.ok(&t, "stock_transfer.post", json!({ "id": id(&transfer) }))
        .await;

    // Released, it goes.
    p.ok(
        &t,
        "stock_lot.set_status",
        json!({ "lot_id": l1["id"], "status": "released", "reason": "lab results clean" }),
    )
    .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_held_pallet_an_unusable_warehouse_or_an_expired_lot_stops_a_delivery() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let pallet = p.hu(&t, "pallet", &p.plant).await;
    p.receive(&t, &p.bolt, &p.plant, "10", json!([]), Some(&pallet))
        .await;
    p.receive(&t, &p.bolt, &p.store, "10", json!([]), None)
        .await;
    p.receive(
        &t,
        &p.flour,
        &p.store,
        "10",
        json!([{ "lot": "OLD", "qty": "10", "manufactured_date": "2020-01-01",
                 "expiry_date": "2020-02-01" }]),
        None,
    )
    .await;

    // A pallet on hold: what is on it stays.
    p.ok(
        &t,
        "stock_hu.set_status",
        json!({ "hu_id": pallet, "status": "hold", "reason": "damaged wrap" }),
    )
    .await;
    let found = p.lookup(&t, &pallet).await;
    assert_eq!(found["hu"]["status"], "hold");
    assert_eq!(found["released"], false);
    let delivery = p
        .delivery(&t, &p.bolt, &p.plant, "4", Some(&pallet), json!([]))
        .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("is on hold"), "{body}");
    let stock = p
        .ok(
            &t,
            "stock.on_hand",
            json!({ "company_id": p.c, "item_id": p.bolt, "warehouse_id": p.plant }),
        )
        .await;
    assert_eq!(dec(&stock["rows"][0]["blocked"]), 10.0);

    // A warehouse that is not usable: nothing in it goes out to customers.
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/warehouse/{}", p.store),
            json!({ "usable": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let delivery = p
        .delivery(&t, &p.bolt, &p.store, "4", None, json!([]))
        .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("not usable"), "{body}");
    t.patch(
        &t.admin,
        &format!("/api/entities/warehouse/{}", p.store),
        json!({ "usable": true }),
    )
    .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // An expired lot is not delivered unless the company allows it.
    let delivery = p
        .delivery(
            &t,
            &p.flour,
            &p.store,
            "2",
            None,
            json!([{ "lot": "OLD", "qty": "2" }]),
        )
        .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("expired"), "{body}");
    t.create(
        "policy_rule",
        json!({ "company_id": p.c, "point": "stock.status_issue", "effect": "allow",
                "condition": "facts.why == 'expired'" }),
    )
    .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn held_goods_go_out_with_approval_where_the_policy_says() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    // New lots of this item wait on hold until quality releases them.
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/item/{}", p.flour),
            json!({ "new_lot_status": "hold" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "10",
        json!([{ "lot": "Q1", "qty": "10" }]),
        None,
    )
    .await;
    let q1 = lot(&t, &p.c, "Q1").await;
    assert_eq!(q1["status"], "hold", "{q1}");

    // Held goods may go to a customer with a quality manager's approval.
    t.create(
        "policy_rule",
        json!({ "company_id": p.c, "point": "stock.status_issue", "effect": "approve",
                "condition": "facts.why == 'hold' && facts.context == 'sales_delivery'",
                "approver_permission": "stock_lot:release_held",
                "approvals_needed": 1,
                "message": "lot {lot} is on hold: quality must agree" }),
    )
    .await;
    let (quality, _) = t
        .user_with_rules(
            "quality@example.com",
            json!([
                "stock_lot:release_held",
                "sales_delivery:read",
                "approval:read"
            ]),
            Some(&p.c),
        )
        .await;
    let delivery = p
        .delivery(
            &t,
            &p.flour,
            &p.plant,
            "4",
            None,
            json!([{ "lot": "Q1", "qty": "4" }]),
        )
        .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["status"], "pending_approval");
    let request = body["approval_request"]["id"].clone();
    assert_eq!(
        body["approval_request"]["message"],
        "lot Q1 is on hold: quality must agree"
    );
    let (status, done) = t
        .command(&quality, "approval.approve", json!({ "id": request }))
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["status"], "executed", "{done}");
    let stock = p
        .ok(
            &t,
            "stock.lots",
            json!({ "company_id": p.c, "item_id": p.flour }),
        )
        .await;
    assert_eq!(dec(&stock["rows"][0]["qty"]), 6.0);
    assert_eq!(stock["rows"][0]["status"], "hold");

    // Rejected goods are not covered by that rule.
    p.ok(
        &t,
        "stock_lot.set_status",
        json!({ "lot_id": q1["id"], "status": "rejected", "reason": "failed retest" }),
    )
    .await;
    let delivery = p
        .delivery(
            &t,
            &p.flour,
            &p.plant,
            "1",
            None,
            json!([{ "lot": "Q1", "qty": "1" }]),
        )
        .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("rejected"), "{body}");
    // But they can be written off or sent back: only issues are asked.
    t.stop().await;
}

/// Post a stock transfer drafted with `body`: its status and answer.
async fn transfer(
    t: &TestApp,
    p: &crate::handling_units::Plant,
    body: Value,
) -> (StatusCode, Value) {
    let draft = p.draft(t, "stock_transfer", body).await;
    t.command(&t.admin, "stock_transfer.post", json!({ "id": id(&draft) }))
        .await
}

#[tokio::test]
async fn goods_do_not_shed_a_hold_by_leaving_their_handling_unit() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let pallet = p.hu(&t, "pallet", &p.plant).await;
    let case = p.hu(&t, "case", &p.plant).await;
    p.ok(
        &t,
        "stock_hu.nest",
        json!({ "hu_id": case, "parent_id": pallet }),
    )
    .await;
    p.receive(&t, &p.bolt, &p.plant, "10", json!([]), Some(&pallet))
        .await;
    p.receive(&t, &p.bolt, &p.plant, "6", json!([]), Some(&case))
        .await;
    p.ok(
        &t,
        "stock_hu.set_status",
        json!({ "hu_id": pallet, "status": "hold", "reason": "damaged wrap" }),
    )
    .await;
    // Someone who may only move goods.
    let (mover, _) = t
        .user_with_rules(
            "mover@example.com",
            json!([
                "stock_hu_movement:create",
                "stock_hu_movement:post",
                "stock_hu:read",
                "stock_hu:update",
                "stock_transfer:create",
                "stock_transfer:post"
            ]),
            Some(&p.c),
        )
        .await;

    // Unpacked, the goods would be loose and free: refused.
    let (status, body) = t
        .command(&mover, "stock_hu.unpack", json!({ "hu_id": pallet }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("on hold"), "{body}");
    // Split into a released case: refused too.
    let spare = p.hu(&t, "case", &p.plant).await;
    let (status, body) = t
        .command(
            &mover,
            "stock_hu.pack",
            json!({ "hu_id": spare, "from_hu_id": pallet,
                    "lines": [{ "item_id": p.bolt, "qty": "2" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // The case taken off the pallet, by nesting or moving it: refused.
    let (status, body) = t
        .command(
            &mover,
            "stock_hu.nest",
            json!({ "hu_id": case, "parent_id": null }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &mover,
            "stock_hu.move",
            json!({ "hu_id": case, "to_warehouse_id": p.store }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Transferred out of it loose: refused.
    let (status, body) = transfer(
        &t,
        &p,
        json!({ "from_warehouse_id": p.plant, "to_warehouse_id": p.store, "lines": [
            { "item_id": p.bolt, "qty": "3", "hu_id": pallet }] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("on hold"), "{body}");
    // Into a handling unit held as strictly, it may go.
    let cage = p.hu(&t, "pallet", &p.store).await;
    p.ok(
        &t,
        "stock_hu.set_status",
        json!({ "hu_id": cage, "status": "hold", "reason": "quality cage" }),
    )
    .await;
    let (status, body) = transfer(
        &t,
        &p,
        json!({ "from_warehouse_id": p.plant, "to_warehouse_id": p.store, "lines": [
            { "item_id": p.bolt, "qty": "3", "hu_id": pallet, "to_hu_id": cage }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Nothing loose has come free: the store's goods are all held.
    let stock = p
        .ok(
            &t,
            "stock.on_hand",
            json!({ "company_id": p.c, "item_id": p.bolt, "warehouse_id": p.store }),
        )
        .await;
    assert_eq!(dec(&stock["rows"][0]["blocked"]), 3.0, "{stock}");

    // Where the company allows unpacking held goods, it goes.
    t.create(
        "policy_rule",
        json!({ "company_id": p.c, "point": "stock.status_issue", "effect": "allow",
                "condition": "facts.why == 'hold' && facts.context == 'unpack'" }),
    )
    .await;
    let (status, body) = t
        .command(
            &mover,
            "stock_hu.unpack",
            json!({ "hu_id": pallet, "lines": [{ "item_id": p.bolt, "qty": "1" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn goods_leave_an_unusable_warehouse_for_a_usable_one_only_if_allowed() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    p.receive(&t, &p.bolt, &p.store, "10", json!([]), None)
        .await;
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/warehouse/{}", p.store),
            json!({ "usable": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let lines = json!({ "from_warehouse_id": p.store, "to_warehouse_id": p.plant, "lines": [
        { "item_id": p.bolt, "qty": "4" }] });
    let (status, body) = transfer(&t, &p, lines.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("not usable"), "{body}");
    t.create(
        "policy_rule",
        json!({ "company_id": p.c, "point": "stock.status_issue", "effect": "allow",
                "condition": "facts.why == 'unusable' && facts.context == 'transfer'" }),
    )
    .await;
    let (status, body) = transfer(&t, &p, lines).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn packing_never_puts_more_in_handling_units_than_is_on_hand() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    // The company lets stock go below zero for handling unit movements.
    t.create(
        "policy_rule",
        json!({ "company_id": p.c, "point": "stock.negative", "effect": "allow",
                "condition": "facts.context == 'hu_movement'" }),
    )
    .await;
    p.receive(&t, &p.bolt, &p.plant, "4", json!([]), None).await;
    let pallet = p.hu(&t, "pallet", &p.plant).await;
    // 10 packed with 4 on hand: the loose goods may go below zero, but the
    // pallet may not hold more than is there.
    let (status, body) = t
        .command(
            &t.admin,
            "stock_hu.pack",
            json!({ "hu_id": pallet, "lines": [{ "item_id": p.bolt, "qty": "10" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("on hand"), "{body}");
    // The 4 on hand go in.
    p.ok(
        &t,
        "stock_hu.pack",
        json!({ "hu_id": pallet, "lines": [{ "item_id": p.bolt, "qty": "4" }] }),
    )
    .await;
    t.stop().await;
}

#[tokio::test]
async fn a_lot_without_dates_expires_from_its_receipts_posting_date() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    // Received on 2 March 2026 (the document date), entered today: FLOUR
    // keeps 30 days, so it expires on 1 April 2026.
    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "5",
        json!([{ "lot": "N1", "qty": "5" }]),
        None,
    )
    .await;
    assert_eq!(lot(&t, &p.c, "N1").await["expiry_date"], "2026-04-01");
    t.stop().await;
}

#[tokio::test]
async fn a_transfer_through_transit_names_no_handling_unit_to_arrive_in() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let transit = t
        .create(
            "warehouse",
            json!({ "company_id": p.c, "code": "ROAD", "name": "On the road",
                    "transit": true }),
        )
        .await;
    let pallet = p.hu(&t, "pallet", &p.store).await;
    let (status, body) = t
        .post(
            &t.admin,
            "/api/documents/stock_transfer",
            json!({ "company_id": p.c, "doc_date": "2026-03-02", "body": {
                "from_warehouse_id": p.plant, "to_warehouse_id": p.store,
                "transit_warehouse_id": transit, "lines": [
                    { "item_id": p.bolt, "qty": "1", "to_hu_id": pallet }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("travel loose"), "{body}");
    t.stop().await;
}

/// Stock 0024 on a database with lots on hold from before it: each gets
/// one manual holder, so that releasing it by hand works as before.
#[tokio::test]
async fn stock_0024_gives_lots_on_hold_a_manual_holder() {
    use crate::common::upgrade::Upgrade;
    let u = Upgrade::at(&[("stock", 23)]).await;
    u.sql(
        "INSERT INTO company (id, code, name, base_currency)
         VALUES ('00000000-0000-0000-0000-00000000c001', 'UPG', 'Upgrade', 'USD');
         INSERT INTO item (id, code, name, tracking)
         VALUES ('00000000-0000-0000-0000-00000000a001', 'UPG-ITEM', 'Upgrade item', 'lot');
         INSERT INTO stock_lot (id, company_id, item_id, code, status, status_reason)
         VALUES ('00000000-0000-0000-0000-00000000b001', '00000000-0000-0000-0000-00000000c001',
                 '00000000-0000-0000-0000-00000000a001', 'HELD', 'hold', 'complaint'),
                ('00000000-0000-0000-0000-00000000b002', '00000000-0000-0000-0000-00000000c001',
                 '00000000-0000-0000-0000-00000000a001', 'FREE', 'released', NULL);",
    )
    .await;
    let upgraded = u.upgrade().await;
    let held = u
        .count(
            "SELECT count(*) FROM stock_hold
             WHERE lot_id = '00000000-0000-0000-0000-00000000b001' AND holder_type = 'manual'
               AND holder_id = '' AND reason = 'complaint' AND released_at IS NULL",
        )
        .await;
    let all = u.count("SELECT count(*) FROM stock_hold").await;
    u.stop().await;
    upgraded.unwrap();
    assert_eq!((held, all), (1, 1));
}
