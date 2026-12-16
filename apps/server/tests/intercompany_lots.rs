//! Lot continuity across companies: goods one company sells to a sister
//! company keep their lot. The buyer's lot is linked to the seller's when
//! the receipt is posted, and traces cross from one company to the other
//! only for a reader of both; anyone else sees that something is hidden.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use erpcraft_kernel::outbox;
use serde_json::{Value, json};

struct Side {
    id: String,
    warehouse: String,
    cogs: String,
}

async fn company(t: &TestApp, code: &str) -> Side {
    let (status, body) = t
        .command(
            &t.admin,
            "company.setup",
            json!({ "template": "us_small_business", "code": code, "name": format!("{code} Inc"),
                    "first_year": 2026, "years": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    Side {
        id: body["company"]["id"].as_str().unwrap().to_owned(),
        warehouse: body["warehouse_id"].as_str().unwrap().to_owned(),
        cogs: body["roles"]["cogs"]["id"].as_str().unwrap().to_owned(),
    }
}

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn draft(t: &TestApp, company: &str, doc_type: &str, body: Value) -> Value {
    let (status, draft) = t
        .post(
            &t.admin,
            &format!("/api/documents/{doc_type}"),
            json!({ "company_id": company, "doc_date": "2026-03-15", "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{doc_type}: {draft}");
    draft
}

async fn deliver(t: &TestApp) {
    let delivered = outbox::deliver_batch(&t.kernel, 500).await.unwrap();
    assert_eq!(delivered.failed, 0);
}

fn lots_of(trace: &Value) -> Vec<(String, String, String)> {
    let mut lots: Vec<(String, String, String)> = trace["lots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["lot"].as_str().unwrap().to_owned(),
                l["company_id"].as_str().unwrap().to_owned(),
                l["link"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    lots.sort();
    lots
}

#[tokio::test]
async fn a_lot_sold_to_a_sister_company_keeps_its_trace() {
    let t = TestApp::start().await;
    let seller = company(&t, "MAKER").await;
    let buyer = company(&t, "SELLS").await;
    let item = t
        .create(
            "item",
            json!({ "code": "GOODS", "name": "Goods", "tracking": "lot" }),
        )
        .await;
    let customer = t
        .create(
            "customer",
            json!({ "code": "C-SELLS", "name": "Sister Sells" }),
        )
        .await;
    let vendor = t
        .create(
            "vendor",
            json!({ "code": "V-MAKER", "name": "Sister Maker" }),
        )
        .await;
    t.create(
        "intercompany_party",
        json!({ "party_type": "customer", "party_id": customer, "company_id": buyer.id }),
    )
    .await;
    t.create(
        "intercompany_party",
        json!({ "party_type": "vendor", "party_id": vendor, "company_id": seller.id }),
    )
    .await;
    let (_, buyer_user) = t
        .user_with_rules(
            "buyer@example.com",
            json!([
                "purchase_order:create",
                "purchase_order:read",
                "intercompany:mirror"
            ]),
            Some(&buyer.id),
        )
        .await;
    t.create(
        "intercompany_rule",
        json!({ "company_id": seller.id, "buyer_company_id": buyer.id,
                "customer_id": customer, "vendor_id": vendor, "run_as_user_id": buyer_user,
                "warehouse_id": buyer.warehouse, "mirror_invoices": false }),
    )
    .await;

    // The seller makes lot L-7 (an adjustment stands for it).
    let made = draft(
        &t,
        &seller.id,
        "stock_adjustment",
        json!({ "offset_account_id": seller.cogs, "lines": [
            { "item_id": item, "warehouse_id": seller.warehouse, "qty": "10", "unit_cost": "4",
              "lots": [{ "lot": "L-7", "qty": "10" }] }] }),
    )
    .await;
    run(&t, "stock_adjustment.post", json!({ "id": id(&made) })).await;

    // Sold to the sister company, mirrored, delivered and received.
    let order = draft(
        &t,
        &seller.id,
        "sales_order",
        json!({ "customer_id": customer, "lines": [
            { "item_id": item, "warehouse_id": seller.warehouse, "qty": "5",
              "unit_price": "9.00" }] }),
    )
    .await;
    let order = run(&t, "sales_order.approve", json!({ "id": id(&order) })).await;
    deliver(&t).await;
    let po: uuid::Uuid = sqlx::query_scalar(
        "SELECT mirror_id FROM intercompany_document WHERE source_id = $1::uuid",
    )
    .bind(id(&order))
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let po = run(&t, "purchase_order.approve", json!({ "id": po })).await;
    let delivery = draft(
        &t,
        &seller.id,
        "sales_delivery",
        json!({ "sales_order_id": order["id"], "lines": [
            { "order_line_id": order["body"]["lines"][0]["id"], "qty": "5",
              "lots": [{ "lot": "L-7", "qty": "5" }] }] }),
    )
    .await;
    run(&t, "sales_delivery.post", json!({ "id": id(&delivery) })).await;
    let receipt = draft(
        &t,
        &buyer.id,
        "purchase_receipt",
        json!({ "purchase_order_id": po["id"], "lines": [
            { "order_line_id": po["body"]["lines"][0]["id"], "qty": "5",
              "lots": [{ "lot": "L-7", "qty": "5" }] }] }),
    )
    .await;
    let receipt = run(&t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await;
    deliver(&t).await;

    // The buyer's L-7 is the seller's L-7.
    let (lot, origin, origin_company): (String, String, String) = sqlx::query_as(
        "SELECT b.id::text, s.id::text, b.origin_company_id::text
         FROM stock_lot b JOIN stock_lot s ON s.id = b.origin_lot_id
         WHERE b.company_id = $1::uuid AND b.code = 'L-7'",
    )
    .bind(&buyer.id)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(origin_company, seller.id);
    assert_ne!(lot, origin);
    // Linking again by hand changes nothing.
    let again = run(&t, "intercompany.link_lots", json!({ "id": id(&receipt) })).await;
    assert_eq!(again["linked"], 0);
    // The link is set once.
    let moved = sqlx::query("UPDATE stock_lot SET origin_lot_id = NULL WHERE id = $1::uuid")
        .bind(&lot)
        .execute(&t.pool)
        .await;
    assert!(moved.is_err());

    // Forward from the seller's lot: into the buyer's.
    let forward = run(
        &t,
        "stock.trace_source",
        json!({ "company_id": seller.id, "item_id": item, "lot": "L-7" }),
    )
    .await;
    assert_eq!(
        lots_of(&forward),
        {
            let mut want = vec![
                ("L-7".to_owned(), seller.id.clone(), "start".to_owned()),
                ("L-7".to_owned(), buyer.id.clone(), "origin".to_owned()),
            ];
            want.sort();
            want
        },
        "{forward}"
    );
    // Backward from the buyer's lot: the seller's, and its making.
    let backward = run(
        &t,
        "stock.trace_source",
        json!({ "company_id": buyer.id, "item_id": item, "lot": "L-7",
                "direction": "backward" }),
    )
    .await;
    assert_eq!(backward["lots"].as_array().unwrap().len(), 2, "{backward}");
    assert!(
        backward["movements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["doc_type"] == "stock_adjustment" && m["company_id"] == json!(seller.id)),
        "{backward}"
    );
    // stock.trace stays in its company and names the lot across.
    let (status, trace) = t
        .command(
            &t.admin,
            "stock.trace",
            json!({ "company_id": buyer.id, "item_id": item, "lot": "L-7",
                    "direction": "backward" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{trace}");
    assert_eq!(
        trace["other_companies"][0]["lot_id"],
        json!(origin),
        "{trace}"
    );
    assert_eq!(trace["hidden_other_companies"], 0);

    // A reader of the buyer's stock only sees that the trace goes on.
    let (reader, _) = t
        .user_with_rules(
            "reader@example.com",
            json!(["stock_entry:read"]),
            Some(&buyer.id),
        )
        .await;
    let (status, seen) = t
        .command(
            &reader,
            "stock.trace_source",
            json!({ "company_id": buyer.id, "item_id": item, "lot": "L-7",
                    "direction": "backward" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["lots"].as_array().unwrap().len(), 1, "{seen}");
    assert_eq!(seen["hidden"]["lots"], 1, "{seen}");
    assert!(
        seen["movements"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["company_id"] == json!(buyer.id)),
        "{seen}"
    );
    let (status, trace) = t
        .command(
            &reader,
            "stock.trace",
            json!({ "company_id": buyer.id, "item_id": item, "lot": "L-7",
                    "direction": "backward" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{trace}");
    assert_eq!(trace["other_companies"], json!([]));
    assert_eq!(trace["hidden_other_companies"], 1);
    // The seller's side, the other way round.
    let (seller_reader, _) = t
        .user_with_rules(
            "maker@example.com",
            json!(["stock_entry:read"]),
            Some(&seller.id),
        )
        .await;
    let (status, seen) = t
        .command(
            &seller_reader,
            "stock.trace_source",
            json!({ "company_id": seller.id, "item_id": item, "lot": "L-7" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["lots"].as_array().unwrap().len(), 1, "{seen}");
    assert_eq!(seen["hidden"]["lots"], 1, "{seen}");
    // A reader of both companies' stock follows it across.
    let (both, _) = t
        .user_with_rules("group@example.com", json!(["stock_entry:read"]), None)
        .await;
    let (status, seen) = t
        .command(
            &both,
            "stock.trace_source",
            json!({ "company_id": seller.id, "item_id": item, "lot": "L-7" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["lots"].as_array().unwrap().len(), 2, "{seen}");
    assert_eq!(seen["hidden"]["lots"], 0);

    // Linking by hand is not open to someone who may not mirror there.
    let (status, _) = t
        .command(
            &reader,
            "intercompany.link_lots",
            json!({ "id": id(&receipt) }),
        )
        .await;
    assert!(
        status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
        "{status}"
    );
    t.stop().await;
}

/// Two sister companies trading through an intercompany rule, and a lot
/// tracked item. Returns (seller, buyer, item, customer).
async fn sisters(t: &TestApp) -> (Side, Side, String, String) {
    let seller = company(t, "MAKER").await;
    let buyer = company(t, "SELLS").await;
    let item = t
        .create(
            "item",
            json!({ "code": "GOODS", "name": "Goods", "tracking": "lot" }),
        )
        .await;
    let customer = t
        .create(
            "customer",
            json!({ "code": "C-SELLS", "name": "Sister Sells" }),
        )
        .await;
    let vendor = t
        .create(
            "vendor",
            json!({ "code": "V-MAKER", "name": "Sister Maker" }),
        )
        .await;
    t.create(
        "intercompany_party",
        json!({ "party_type": "customer", "party_id": customer, "company_id": buyer.id }),
    )
    .await;
    t.create(
        "intercompany_party",
        json!({ "party_type": "vendor", "party_id": vendor, "company_id": seller.id }),
    )
    .await;
    let (_, buyer_user) = t
        .user_with_rules(
            "buyer@example.com",
            json!([
                "purchase_order:create",
                "purchase_order:read",
                "intercompany:mirror"
            ]),
            Some(&buyer.id),
        )
        .await;
    t.create(
        "intercompany_rule",
        json!({ "company_id": seller.id, "buyer_company_id": buyer.id,
                "customer_id": customer, "vendor_id": vendor, "run_as_user_id": buyer_user,
                "warehouse_id": buyer.warehouse, "mirror_invoices": false }),
    )
    .await;
    (seller, buyer, item, customer)
}

/// Make `qty` of lot `lot` in a company (an adjustment stands for it).
async fn make_lot(t: &TestApp, side: &Side, item: &str, lot: &str, qty: &str) {
    let made = draft(
        t,
        &side.id,
        "stock_adjustment",
        json!({ "offset_account_id": side.cogs, "lines": [
            { "item_id": item, "warehouse_id": side.warehouse, "qty": qty, "unit_cost": "4",
              "lots": [{ "lot": lot, "qty": qty }] }] }),
    )
    .await;
    run(t, "stock_adjustment.post", json!({ "id": id(&made) })).await;
}

#[tokio::test]
async fn a_buyer_lot_that_was_there_before_is_not_linked() {
    let t = TestApp::start().await;
    let (seller, buyer, item, customer) = sisters(&t).await;
    make_lot(&t, &seller, &item, "L-9", "10").await;
    // The buyer has a lot L-9 of its own already, from elsewhere.
    make_lot(&t, &buyer, &item, "L-9", "3").await;

    let order = draft(
        &t,
        &seller.id,
        "sales_order",
        json!({ "customer_id": customer, "lines": [
            { "item_id": item, "warehouse_id": seller.warehouse, "qty": "5",
              "unit_price": "9.00" }] }),
    )
    .await;
    let order = run(&t, "sales_order.approve", json!({ "id": id(&order) })).await;
    deliver(&t).await;
    let po: uuid::Uuid = sqlx::query_scalar(
        "SELECT mirror_id FROM intercompany_document WHERE source_id = $1::uuid",
    )
    .bind(id(&order))
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let po = run(&t, "purchase_order.approve", json!({ "id": po })).await;
    let delivery = draft(
        &t,
        &seller.id,
        "sales_delivery",
        json!({ "sales_order_id": order["id"], "lines": [
            { "order_line_id": order["body"]["lines"][0]["id"], "qty": "5",
              "lots": [{ "lot": "L-9", "qty": "5" }] }] }),
    )
    .await;
    run(&t, "sales_delivery.post", json!({ "id": id(&delivery) })).await;
    let receipt = draft(
        &t,
        &buyer.id,
        "purchase_receipt",
        json!({ "purchase_order_id": po["id"], "lines": [
            { "order_line_id": po["body"]["lines"][0]["id"], "qty": "5",
              "lots": [{ "lot": "L-9", "qty": "5" }] }] }),
    )
    .await;
    let receipt = run(&t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await;
    deliver(&t).await;

    // The buyer's L-9 is its own lot that shares the code: not linked,
    // by the subscriber or by hand.
    let origin: Option<String> = sqlx::query_scalar(
        "SELECT origin_lot_id::text FROM stock_lot WHERE company_id = $1::uuid AND code = 'L-9'",
    )
    .bind(&buyer.id)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(origin, None);
    let again = run(&t, "intercompany.link_lots", json!({ "id": id(&receipt) })).await;
    assert_eq!(again["linked"], 0);
    t.stop().await;
}
