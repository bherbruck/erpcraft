//! Warehouse work (#21): put away to the suggested location, three orders
//! picked in one wave with one short, a held lot never proposed, stock by
//! location equal to the confirmed scans; replenishment, kanban cards,
//! supplies and containers.

use crate::common;
use crate::handling_units::{Plant, message, plant};

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

/// A location inside a warehouse, with its details.
async fn bin(
    t: &TestApp,
    p: &Plant,
    parent: &str,
    code: &str,
    kind: &str,
    walk: i32,
    pickable: bool,
) -> String {
    let id = t
        .create(
            "warehouse",
            json!({ "company_id": p.c, "code": code, "name": code, "parent_id": parent,
                    "pickable": pickable }),
        )
        .await;
    t.create(
        "location_detail",
        json!({ "company_id": p.c, "location_id": id, "kind": kind, "walk_seq": walk,
                "map_x": walk, "map_y": "1" }),
    )
    .await;
    id
}

/// (item code, location code, qty) on hand, without zero rows.
async fn stock(t: &TestApp, p: &Plant) -> Vec<(String, String, f64)> {
    let mut rows = p.on_hand(t).await;
    rows.retain(|r| r.2 != 0.0);
    rows.sort_by(|a, b| a.partial_cmp(b).unwrap());
    rows
}

fn row(item: &str, at: &str, qty: f64) -> (String, String, f64) {
    (item.into(), at.into(), qty)
}

/// An approved sales order of one line from a warehouse.
async fn order(t: &TestApp, p: &Plant, item: &str, warehouse: &str, qty: &str) -> Value {
    let sale = p
        .draft(
            t,
            "sales_order",
            json!({ "customer_id": p.customer, "lines": [
                { "item_id": item, "warehouse_id": warehouse, "qty": qty,
                  "unit_price": "10.00" }] }),
        )
        .await;
    p.ok(t, "sales_order.approve", json!({ "id": id(&sale) }))
        .await
}

async fn lot_id(t: &TestApp, p: &Plant, code: &str) -> String {
    let (status, body) = t
        .get(
            &t.admin,
            &format!("/api/entities/stock_lot?company_id={}&code={code}", p.c),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["items"][0]["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_receipt_is_put_away_to_the_suggested_location() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "storage", 1, true).await;
    let a2 = bin(&t, &p, &p.plant, "A2", "storage", 2, true).await;
    bin(&t, &p, &p.plant, "DOCK", "dock", 0, false).await;
    // BOLT goes to A2 by rule, though A1 comes first on the route.
    t.create(
        "putaway_rule",
        json!({ "company_id": p.c, "item_id": p.bolt, "location_id": a2, "priority": 1 }),
    )
    .await;
    p.receive(&t, &p.bolt, &p.plant, "10", json!([]), None)
        .await;

    let suggested = p
        .ok(
            &t,
            "putaway.suggest",
            json!({ "company_id": p.c, "code": "BOLT", "qty": "10",
                    "from_location_id": p.plant }),
        )
        .await;
    let first = &suggested["suggestions"][0];
    assert_eq!(first["code"], "A2", "{suggested}");
    assert_eq!(first["reason"], "rule");
    // The dock is never suggested; the empty A1 is the next choice.
    let codes: Vec<&str> = suggested["suggestions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["code"].as_str().unwrap())
        .collect();
    assert_eq!(codes, ["A2", "A1"], "{suggested}");

    // A wrong item scan says what was expected and moves nothing.
    let (status, body) = t
        .command(
            &t.admin,
            "putaway.confirm",
            json!({ "company_id": p.c, "location": "A2", "item_id": p.bolt, "item": "FLOUR",
                    "qty": "10", "from_location_id": p.plant }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("expected BOLT"), "{body}");

    let done = p
        .ok(
            &t,
            "putaway.confirm",
            json!({ "company_id": p.c, "location": "a2", "item": "BOLT", "qty": "10",
                    "from_location_id": p.plant }),
        )
        .await;
    assert_eq!(done["to_location_code"], "A2");
    assert_eq!(done["as_suggested"], true, "{done}");
    assert_eq!(stock(&t, &p).await, [row("BOLT", "A2", 10.0)]);

    // The next suggestion for BOLT: A2 again, by rule (it has no limit).
    let again = p
        .ok(
            &t,
            "putaway.suggest",
            json!({ "company_id": p.c, "item_id": p.bolt, "qty": "5",
                    "warehouse_id": p.plant }),
        )
        .await;
    assert_eq!(again["suggestions"][0]["code"], "A2", "{again}");
    let _ = a1;

    // Capacity: A2 holds at most 12, so 5 more go elsewhere.
    let (_, details) = t
        .get(
            &t.admin,
            &format!(
                "/api/entities/location_detail?company_id={}&location_id={a2}",
                p.c
            ),
        )
        .await;
    let detail = details["items"][0]["id"].as_str().unwrap().to_owned();
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/location_detail/{detail}"),
            json!({ "capacity": "12" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let full = p
        .ok(
            &t,
            "putaway.suggest",
            json!({ "company_id": p.c, "item_id": p.bolt, "qty": "5",
                    "warehouse_id": p.plant }),
        )
        .await;
    assert_eq!(full["suggestions"][0]["code"], "A1", "{full}");
    t.stop().await;
}

#[tokio::test]
async fn three_orders_are_picked_in_one_wave_one_of_them_short() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "pick", 2, true).await;
    let a2 = bin(&t, &p, &p.plant, "A2", "pick", 1, true).await;
    // FLOUR: L0 expires first but is held; L1 next (in A1), then L2 (A2).
    let flour = |lot: &str, qty: &str, expiry: &str| json!([{ "lot": lot, "qty": qty, "expiry_date": expiry }]);
    p.receive(
        &t,
        &p.flour,
        &a2,
        "20",
        flour("L0", "20", "2099-01-01"),
        None,
    )
    .await;
    p.receive(&t, &p.flour, &a1, "5", flour("L1", "5", "2099-06-01"), None)
        .await;
    p.receive(
        &t,
        &p.flour,
        &a2,
        "10",
        flour("L2", "10", "2099-12-31"),
        None,
    )
    .await;
    p.receive(&t, &p.bolt, &a1, "6", json!([]), None).await;
    p.ok(
        &t,
        "stock_lot.set_status",
        json!({ "lot_id": lot_id(&t, &p, "L0").await, "status": "hold",
                "reason": "awaiting results" }),
    )
    .await;

    let o1 = order(&t, &p, &p.flour, &p.plant, "8").await;
    let o2 = order(&t, &p, &p.bolt, &p.plant, "4").await;
    let o3 = order(&t, &p, &p.bolt, &p.plant, "2").await;
    let wave = p
        .ok(
            &t,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o1), id(&o2), id(&o3)] }),
        )
        .await;
    assert_eq!(wave["short"], json!([]), "{wave}");
    let tasks = wave["tasks"].as_array().unwrap();
    // Walking order: A2 first; the held lot is never proposed.
    let plan: Vec<(String, String, Option<String>, f64)> = tasks
        .iter()
        .map(|t| {
            (
                t["from_location_code"].as_str().unwrap().to_owned(),
                t["item_code"].as_str().unwrap().to_owned(),
                t["lot"].as_str().map(str::to_owned),
                dec(&t["qty"]),
            )
        })
        .collect();
    assert_eq!(
        plan,
        [
            ("A2".into(), "FLOUR".into(), Some("L2".into()), 3.0),
            ("A1".into(), "FLOUR".into(), Some("L1".into()), 5.0),
            ("A1".into(), "BOLT".into(), None, 4.0),
            ("A1".into(), "BOLT".into(), None, 2.0),
        ],
        "{wave}"
    );
    assert!(tasks.iter().all(|t| t["lot"] != "L0"));
    assert_eq!(tasks[0]["map_x"], "1", "{}", tasks[0]);

    // Released again, nothing is left to send for.
    let (status, _) = t
        .command(
            &t.admin,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o1)] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let claimed = p
        .ok(&t, "pick.claim", json!({ "wave_id": wave["id"] }))
        .await;
    assert_eq!(claimed["tasks"].as_array().unwrap().len(), 4);
    assert_eq!(claimed["next"]["id"], tasks[0]["id"]);

    // A wrong scan says what was expected; nothing moves.
    let (status, body) = t
        .command(
            &t.admin,
            "pick.confirm",
            json!({ "id": tasks[0]["id"], "location": "A1", "item": "FLOUR", "lot": "L2" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("expected A2, scanned A1"), "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "pick.confirm",
            json!({ "id": tasks[0]["id"], "location": "A2", "item": "FLOUR", "lot": "L0" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("expected L2"), "{body}");

    let confirm = |task: &Value, location: &str, item: &str, lot: Option<&str>| json!({ "id": task["id"], "location": location, "item": item, "lot": lot });
    let first = p
        .ok(
            &t,
            "pick.confirm",
            confirm(&tasks[0], "A2", "FLOUR", Some("L2")),
        )
        .await;
    assert_eq!(first["task"]["status"], "done", "{first}");
    assert_eq!(first["next"]["id"], tasks[1]["id"]);
    p.ok(
        &t,
        "pick.confirm",
        confirm(&tasks[1], "A1", "FLOUR", Some("l1")),
    )
    .await;
    p.ok(&t, "pick.confirm", confirm(&tasks[2], "A1", "BOLT", None))
        .await;
    // Only one BOLT is on the shelf for the third order.
    let short = p
        .ok(
            &t,
            "pick.short",
            json!({ "id": tasks[3]["id"], "location": "A1", "found": "1", "item": "BOLT",
                    "count": true }),
        )
        .await;
    assert_eq!(dec(&short["short"]), 1.0, "{short}");
    assert_eq!(short["alternatives"], json!([]));
    assert_eq!(dec(&short["unfound"]), 1.0);
    assert!(short["count_id"].is_string(), "{short}");
    assert_eq!(short["task"]["status"], "short");
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM outbox_event WHERE topic = 'warehouse.pick_short'
               AND payload->'payload'->>'task_id' = '{}'",
            tasks[3]["id"].as_str().unwrap()
        ))
        .await,
        1
    );
    let (_, after) = t
        .get(
            &t.admin,
            &format!("/api/entities/pick_wave/{}", wave["id"].as_str().unwrap()),
        )
        .await;
    assert_eq!(after["status"], "picked", "{after}");

    // Stock by location equals the confirmed scans: the bins lost what was
    // picked, and it waits in the orders' handling units in PLANT.
    assert_eq!(
        stock(&t, &p).await,
        [
            row("BOLT", "A1", 1.0),
            row("BOLT", "PLANT", 5.0),
            row("FLOUR", "A2", 27.0),
            row("FLOUR", "PLANT", 8.0),
        ]
    );

    let delivered = p
        .ok(
            &t,
            "pick_wave.deliver",
            json!({ "id": wave["id"], "post": true }),
        )
        .await;
    let deliveries = delivered["deliveries"].as_array().unwrap();
    assert_eq!(deliveries.len(), 3, "{delivered}");
    assert!(
        deliveries.iter().all(|d| d["status"] == "posted"),
        "{delivered}"
    );
    assert_eq!(
        stock(&t, &p).await,
        [row("BOLT", "A1", 1.0), row("FLOUR", "A2", 27.0)]
    );
    // The short order has the rest to deliver.
    let (_, third) = t
        .get(&t.admin, &format!("/api/documents/sales_order/{}", id(&o3)))
        .await;
    assert_eq!(
        dec(&third["body"]["lines"][0]["qty_delivered"]),
        1.0,
        "{third}"
    );
    t.stop().await;
}

#[tokio::test]
async fn replenishment_kanban_cards_supplies_and_containers() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let face = bin(&t, &p, &p.plant, "PICK1", "pick", 1, true).await;
    let bulk = bin(&t, &p, &p.plant, "BULK1", "bulk", 9, false).await;
    p.receive(&t, &p.bolt, &bulk, "50", json!([]), None).await;
    let rule = t
        .create(
            "replenishment_rule",
            json!({ "company_id": p.c, "item_id": p.bolt, "location_id": face,
                    "from_location_id": bulk, "min_qty": "5", "max_qty": "20" }),
        )
        .await;
    let run = p
        .ok(&t, "replenish.run", json!({ "company_id": p.c }))
        .await;
    let tasks = run["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1, "{run}");
    assert_eq!(dec(&tasks[0]["qty"]), 20.0);
    // Run again: what the open task brings counts, so nothing more.
    let again = p
        .ok(
            &t,
            "replenish.run",
            json!({ "company_id": p.c, "rule_id": rule }),
        )
        .await;
    assert_eq!(again["tasks"], json!([]), "{again}");
    let (status, body) = t
        .command(
            &t.admin,
            "replenish.confirm",
            json!({ "id": tasks[0]["id"], "location": "BULK1", "item": "BOLT",
                    "to_location": "A9" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("expected PICK1"), "{body}");
    p.ok(
        &t,
        "replenish.confirm",
        json!({ "id": tasks[0]["id"], "location": "BULK1", "item": "BOLT",
                "to_location": "PICK1" }),
    )
    .await;
    assert_eq!(
        stock(&t, &p).await,
        [row("BOLT", "BULK1", 30.0), row("BOLT", "PICK1", 20.0)]
    );

    // A two-bin card: scanned empty, it orders a move once.
    t.create(
        "kanban_card",
        json!({ "company_id": p.c, "code": "K-1", "item_id": p.bolt, "location_id": face,
                "qty": "10", "source": "transfer", "from_location_id": bulk }),
    )
    .await;
    let scanned = p
        .ok(
            &t,
            "kanban.scan",
            json!({ "company_id": p.c, "code": "k-1" }),
        )
        .await;
    assert_eq!(scanned["ordered"], true, "{scanned}");
    assert_eq!(scanned["card"]["status"], "empty");
    let again = p
        .ok(
            &t,
            "kanban.scan",
            json!({ "company_id": p.c, "code": "K-1" }),
        )
        .await;
    assert_eq!(again["ordered"], false);
    let task = scanned["card"]["task_id"].as_str().unwrap().to_owned();
    p.ok(
        &t,
        "replenish.confirm",
        json!({ "id": task, "location": "BULK1", "item": "BOLT", "to_location": "PICK1" }),
    )
    .await;
    let (_, cards) = t
        .get(
            &t.admin,
            &format!("/api/entities/kanban_card?company_id={}", p.c),
        )
        .await;
    assert_eq!(cards["items"][0]["status"], "full", "{cards}");

    // A card bought from a vendor drafts a purchase order.
    t.create(
        "kanban_card",
        json!({ "company_id": p.c, "code": "K-2", "item_id": p.bolt, "location_id": face,
                "qty": "100", "source": "purchase", "vendor_id": p.vendor,
                "unit_price": "0.10" }),
    )
    .await;
    let bought = p
        .ok(
            &t,
            "kanban.scan",
            json!({ "company_id": p.c, "code": "K-2" }),
        )
        .await;
    let po = bought["card"]["order_id"].as_str().unwrap().to_owned();
    let (status, order) = t
        .get(&t.admin, &format!("/api/documents/purchase_order/{po}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{order}");
    assert_eq!(order["status"], "draft");
    assert_eq!(dec(&order["body"]["lines"][0]["qty"]), 100.0);

    // Supplies: only a level, and a change is told.
    let gloves = t
        .create(
            "supply_item",
            json!({ "company_id": p.c, "code": "GLOVES", "name": "Gloves" }),
        )
        .await;
    let low = p
        .ok(&t, "supply.report", json!({ "id": gloves, "level": "low" }))
        .await;
    assert_eq!(low["level"], "low");
    p.ok(&t, "supply.report", json!({ "id": gloves, "level": "low" }))
        .await;
    assert_eq!(
        t.count("SELECT count(*) FROM outbox_event WHERE topic = 'warehouse.supply_level'")
            .await,
        1
    );

    // Containers: a tote moves with what is in it, and nests.
    let tote = p.hu(&t, "tote", &face).await;
    let cart = p.hu(&t, "cart", &face).await;
    p.ok(
        &t,
        "stock_hu.pack",
        json!({ "hu_id": tote, "lines": [{ "item_id": p.bolt, "qty": "3" }] }),
    )
    .await;
    let lookup = p.lookup(&t, &tote).await;
    let code = lookup["hu"]["code"].as_str().unwrap().to_owned();
    p.ok(
        &t,
        "container.pack",
        json!({ "company_id": p.c, "container": code, "into": cart }),
    )
    .await;
    p.ok(
        &t,
        "container.move",
        json!({ "company_id": p.c, "container": cart, "location": "BULK1" }),
    )
    .await;
    assert_eq!(p.lookup(&t, &tote).await["hu"]["warehouse_id"], bulk);
    assert_eq!(
        stock(&t, &p).await,
        [row("BOLT", "BULK1", 23.0), row("BOLT", "PICK1", 27.0)]
    );

    // The floor map, in walking order.
    let map = p
        .ok(&t, "location_detail.map", json!({ "company_id": p.c }))
        .await;
    assert_eq!(map["rows"][0]["code"], "PICK1", "{map}");
    t.stop().await;
}

#[tokio::test]
async fn work_needs_its_permissions_and_tasks_are_not_shared() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "pick", 1, true).await;
    p.receive(&t, &p.bolt, &a1, "5", json!([]), None).await;
    let o = order(&t, &p, &p.bolt, &p.plant, "2").await;
    let wave = p
        .ok(
            &t,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o)] }),
        )
        .await;
    let task = wave["tasks"][0]["id"].clone();
    p.ok(&t, "pick.claim", json!({ "id": task })).await;

    // Someone without the right sees no task at all.
    let nobody = t.user_with_role("nobody@example.com", &[], &p.c).await;
    let (status, _) = t
        .command(&nobody, "pick.claim", json!({ "id": task }))
        .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "{status}"
    );
    // A picker may not take a task someone else holds.
    let picker = t
        .user_with_role(
            "picker@example.com",
            &["warehouse_task:work", "warehouse_task:read"],
            &p.c,
        )
        .await;
    let (status, body) = t
        .command(
            &picker,
            "pick.confirm",
            json!({ "id": task, "location": "A1", "item": "BOLT" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    t.stop().await;
}

/// The stock moves of a task, and the wave's status.
async fn wave_status(t: &TestApp, wave: &Value) -> String {
    let (_, body) = t
        .get(
            &t.admin,
            &format!("/api/entities/pick_wave/{}", wave["id"].as_str().unwrap()),
        )
        .await;
    body["status"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_wave_handed_over_to_draft_deliveries_is_not_picked_again() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "pick", 1, true).await;
    p.receive(&t, &p.bolt, &a1, "10", json!([]), None).await;
    let o = order(&t, &p, &p.bolt, &p.plant, "4").await;
    let wave = p
        .ok(
            &t,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o)] }),
        )
        .await;
    let task = &wave["tasks"][0];
    p.ok(
        &t,
        "pick.confirm",
        json!({ "id": task["id"], "location": "A1", "item": "BOLT" }),
    )
    .await;
    // Drafted, not posted: handed over, and what was picked still counts.
    let handed = p
        .ok(&t, "pick_wave.deliver", json!({ "id": wave["id"] }))
        .await;
    assert_eq!(handed["status"], "handed_over", "{handed}");
    assert_eq!(handed["deliveries"][0]["status"], "draft", "{handed}");
    let (status, body) = t
        .command(
            &t.admin,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o)] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Posting the drafts delivers the wave.
    let done = p
        .ok(
            &t,
            "pick_wave.deliver",
            json!({ "id": wave["id"], "post": true }),
        )
        .await;
    assert_eq!(done["status"], "delivered", "{done}");
    assert_eq!(done["deliveries"][0]["status"], "posted", "{done}");
    assert_eq!(stock(&t, &p).await, [row("BOLT", "A1", 6.0)]);
    let (status, _) = t
        .command(
            &t.admin,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o)] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    t.stop().await;
}

#[tokio::test]
async fn releases_at_the_same_moment_do_not_send_for_the_same_goods() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "pick", 1, true).await;
    p.receive(&t, &p.bolt, &a1, "5", json!([]), None).await;
    let o1 = order(&t, &p, &p.bolt, &p.plant, "4").await;
    let o2 = order(&t, &p, &p.bolt, &p.plant, "4").await;
    let release = |o: &Value| {
        t.command(
            &t.admin,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(o)] }),
        )
    };
    let (a, b) = tokio::join!(release(&o1), release(&o2));
    let sent: f64 = [a, b]
        .iter()
        .filter(|(s, _)| *s == StatusCode::OK)
        .flat_map(|(_, w)| w["tasks"].as_array().unwrap().clone())
        .map(|t| dec(&t["qty"]))
        .sum();
    assert_eq!(sent, 5.0, "only what is on the shelf is sent for");
    t.stop().await;
}

#[tokio::test]
async fn a_retry_by_someone_else_finishes_the_move_instead_of_moving_twice() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "pick", 1, true).await;
    let a2 = bin(&t, &p, &p.plant, "A2", "storage", 2, true).await;
    p.receive(&t, &p.bolt, &a1, "10", json!([]), None).await;
    let o = order(&t, &p, &p.bolt, &p.plant, "4").await;
    let wave = p
        .ok(
            &t,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o)] }),
        )
        .await;
    let task = wave["tasks"][0]["id"].as_str().unwrap().to_owned();
    p.ok(
        &t,
        "pick.confirm",
        json!({ "id": task, "location": "A1", "item": "BOLT" }),
    )
    .await;
    assert_eq!(
        stock(&t, &p).await,
        [row("BOLT", "A1", 6.0), row("BOLT", "PLANT", 4.0)]
    );
    // As if the request failed after the goods moved: the move is left
    // pending and the task as it was.
    let undo = |sql: String| {
        let pool = t.pool.clone();
        async move { sqlx::query(&sql).execute(&pool).await.unwrap() }
    };
    undo(format!(
        "UPDATE warehouse_move SET status = 'pending' WHERE task_id = '{task}'"
    ))
    .await;
    undo(format!(
        "UPDATE warehouse_task SET status = 'open', qty_done = 0, confirmations = '[]',
             done_at = NULL, claimed_by = NULL WHERE id = '{task}'"
    ))
    .await;
    undo(format!(
        "UPDATE pick_wave SET status = 'open' WHERE id = '{}'",
        wave["id"].as_str().unwrap()
    ))
    .await;
    // Someone else sends it again: the move is finished, not made twice.
    let other = t.user_with_role("other@example.com", &["*"], &p.c).await;
    let (status, again) = t
        .command(
            &other,
            "pick.confirm",
            json!({ "id": task, "location": "A1", "item": "BOLT" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["task"]["status"], "done", "{again}");
    assert_eq!(dec(&again["task"]["qty_done"]), 4.0);
    assert_eq!(
        stock(&t, &p).await,
        [row("BOLT", "A1", 6.0), row("BOLT", "PLANT", 4.0)]
    );
    assert_eq!(wave_status(&t, &wave).await, "picked");

    // A put away the same way.
    let put = json!({ "company_id": p.c, "location": "A2", "item": "BOLT", "qty": "2",
                      "from_location_id": a1 });
    let first = p.ok(&t, "putaway.confirm", put.clone()).await;
    let put_id = first["id"].as_str().unwrap().to_owned();
    undo(format!(
        "UPDATE warehouse_move SET status = 'pending' WHERE putaway_id = '{put_id}'"
    ))
    .await;
    undo(format!(
        "UPDATE putaway SET status = 'pending' WHERE id = '{put_id}'"
    ))
    .await;
    let (status, second) = t.command(&other, "putaway.confirm", put).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["id"], first["id"], "{second}");
    assert_eq!(
        stock(&t, &p).await,
        [
            row("BOLT", "A1", 4.0),
            row("BOLT", "A2", 2.0),
            row("BOLT", "PLANT", 4.0)
        ]
    );
    let _ = a2;

    // A container moved, and the same request sent again: moved once.
    let tote = p.hu(&t, "tote", &a1).await;
    let mv = json!({ "company_id": p.c, "container": tote, "location": "A2" });
    p.ok(&t, "container.move", mv.clone()).await;
    let (status, body) = t.command(&other, "container.move", mv).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(p.lookup(&t, &tote).await["hu"]["warehouse_id"], a2);
    t.stop().await;
}

#[tokio::test]
async fn a_lot_held_after_release_is_not_taken() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "pick", 1, true).await;
    p.receive(
        &t,
        &p.flour,
        &a1,
        "10",
        json!([{ "lot": "L1", "qty": "10", "expiry_date": "2099-01-01" }]),
        None,
    )
    .await;
    let o = order(&t, &p, &p.flour, &p.plant, "4").await;
    let wave = p
        .ok(
            &t,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o)] }),
        )
        .await;
    let task = wave["tasks"][0]["id"].clone();
    p.ok(
        &t,
        "stock_lot.set_status",
        json!({ "lot_id": lot_id(&t, &p, "L1").await, "status": "hold",
                "reason": "awaiting results" }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "pick.confirm",
            json!({ "id": task, "location": "A1", "item": "FLOUR", "lot": "L1" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(message(&body).contains("pick.short"), "{body}");
    // Found some: the lot must be scanned on them.
    let (status, body) = t
        .command(
            &t.admin,
            "pick.short",
            json!({ "id": task, "location": "A1", "found": "1", "item": "FLOUR" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("expected L1"), "{body}");
    let short = p
        .ok(
            &t,
            "pick.short",
            json!({ "id": task, "location": "A1", "found": "0" }),
        )
        .await;
    assert_eq!(short["task"]["status"], "short", "{short}");
    assert_eq!(stock(&t, &p).await, [row("FLOUR", "A1", 10.0)]);
    t.stop().await;
}

#[tokio::test]
async fn kanban_cards_follow_all_their_tasks() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let face = bin(&t, &p, &p.plant, "PICK1", "pick", 1, true).await;
    let bulk = bin(&t, &p, &p.plant, "BULK1", "bulk", 9, false).await;
    let card = t
        .create(
            "kanban_card",
            json!({ "company_id": p.c, "code": "K-1", "item_id": p.bolt, "location_id": face,
                    "qty": "10", "source": "transfer", "from_location_id": bulk }),
        )
        .await;
    // Nothing at the source: nothing ordered, and the card stays full.
    let none = p.ok(&t, "kanban.scan", json!({ "id": card })).await;
    assert_eq!(none["ordered"], false, "{none}");
    assert_eq!(none["card"]["status"], "full", "{none}");
    assert_eq!(dec(&none["unfilled"]), 10.0);

    p.receive(&t, &p.bolt, &bulk, "20", json!([]), None).await;
    let scanned = p.ok(&t, "kanban.scan", json!({ "id": card })).await;
    assert_eq!(scanned["card"]["status"], "empty", "{scanned}");
    let task = scanned["card"]["task_id"].as_str().unwrap().to_owned();
    // Refused while its task is open.
    let (status, body) = t
        .command(&t.admin, "kanban.refill", json!({ "id": card }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // A replenishment may be short: found 6, scanned where it went.
    let short = p
        .ok(
            &t,
            "pick.short",
            json!({ "id": task, "location": "BULK1", "found": "6", "item": "BOLT",
                    "to_location": "PICK1" }),
        )
        .await;
    assert_eq!(short["task"]["status"], "short", "{short}");
    let (_, after) = t
        .get(&t.admin, &format!("/api/entities/kanban_card/{card}"))
        .await;
    assert_eq!(after["status"], "full", "{after}");
    assert_eq!(
        stock(&t, &p).await,
        [row("BOLT", "BULK1", 14.0), row("BOLT", "PICK1", 6.0)]
    );
    t.stop().await;
}

#[tokio::test]
async fn tasks_are_given_back_and_cancelled() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let a1 = bin(&t, &p, &p.plant, "A1", "pick", 1, true).await;
    p.receive(&t, &p.bolt, &a1, "10", json!([]), None).await;
    let o1 = order(&t, &p, &p.bolt, &p.plant, "2").await;
    let o2 = order(&t, &p, &p.bolt, &p.plant, "3").await;
    let wave = p
        .ok(
            &t,
            "pick.release",
            json!({ "company_id": p.c, "order_ids": [id(&o1), id(&o2)] }),
        )
        .await;
    let first = wave["tasks"][0]["id"].clone();
    let second = wave["tasks"][1]["id"].clone();
    let picker = t
        .user_with_role(
            "picker@example.com",
            &["warehouse_task:work", "warehouse_task:read"],
            &p.c,
        )
        .await;
    p.ok(&t, "pick.claim", json!({ "id": first })).await;
    // Not one's own: refused to a picker, done by a supervisor.
    let (status, body) = t
        .command(&picker, "warehouse_task.unclaim", json!({ "id": first }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let given = p
        .ok(&t, "warehouse_task.unclaim", json!({ "id": first }))
        .await;
    assert!(given["claimed_by"].is_null(), "{given}");
    let (status, body) = t
        .command(&picker, "pick.claim", json!({ "id": first }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(&picker, "warehouse_task.unclaim", json!({ "id": first }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Cancelling is for a supervisor.
    let (status, _) = t
        .command(
            &picker,
            "warehouse_task.cancel",
            json!({ "id": second, "reason": "order changed" }),
        )
        .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "{status}"
    );
    let cancelled = p
        .ok(
            &t,
            "warehouse_task.cancel",
            json!({ "id": second, "reason": "order changed" }),
        )
        .await;
    assert_eq!(cancelled["status"], "cancelled", "{cancelled}");
    assert_eq!(wave_status(&t, &wave).await, "open");
    p.ok(
        &t,
        "pick.confirm",
        json!({ "id": first, "location": "A1", "item": "BOLT" }),
    )
    .await;
    // The wave is picked with a cancelled task, and delivers what was.
    assert_eq!(wave_status(&t, &wave).await, "picked");
    let done = p
        .ok(
            &t,
            "pick_wave.deliver",
            json!({ "id": wave["id"], "post": true }),
        )
        .await;
    assert_eq!(done["status"], "delivered", "{done}");
    assert_eq!(done["deliveries"].as_array().unwrap().len(), 1, "{done}");
    t.stop().await;
}
