//! Amending approved orders, following documents across companies, and
//! intercompany orders both ways with their amendments carried over.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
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

/// Draft a document as the administrator, and run `command` on it unless
/// it is empty.
async fn doc(t: &TestApp, company: &str, doc_type: &str, command: &str, body: Value) -> Value {
    let (status, draft) = t
        .post(
            &t.admin,
            &format!("/api/documents/{doc_type}"),
            json!({ "company_id": company, "doc_date": "2026-03-15", "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{doc_type}: {draft}");
    if command.is_empty() {
        return draft;
    }
    run(t, command, json!({ "id": id(&draft) })).await
}

async fn stock(t: &TestApp, side: &Side, item: &str, qty: &str) {
    doc(
        t,
        &side.id,
        "stock_adjustment",
        "stock_adjustment.post",
        json!({ "offset_account_id": side.cogs, "lines": [
            { "item_id": item, "warehouse_id": side.warehouse, "qty": qty, "unit_cost": "4" }] }),
    )
    .await;
}

async fn deliver_events(t: &TestApp) {
    for _ in 0..4 {
        let delivered = outbox::deliver_batch(&t.kernel, 500).await.unwrap();
        assert_eq!(delivered.failed, 0);
        if delivered.total() == 0 {
            break;
        }
    }
}

fn qty(order: &Value, line: usize) -> f64 {
    dec(&order["body"]["lines"][line]["qty"])
}

#[tokio::test]
async fn an_approved_order_is_amended_under_its_policy_and_kept() {
    let t = TestApp::start().await;
    let c = company(&t, "AMND").await;
    let bolt = t
        .create("item", json!({ "code": "BOLT", "name": "Bolt" }))
        .await;
    let nut = t
        .create("item", json!({ "code": "NUT", "name": "Nut" }))
        .await;
    let customer = t
        .create("customer", json!({ "code": "C-1", "name": "Customer One" }))
        .await;
    stock(&t, &c, &bolt, "20").await;
    stock(&t, &c, &nut, "20").await;
    let order = doc(
        &t,
        &c.id,
        "sales_order",
        "sales_order.approve",
        json!({ "customer_id": customer, "customer_reference": "PO-77", "lines": [
            { "item_id": bolt, "warehouse_id": c.warehouse, "qty": "10", "unit_price": "2.00" },
            { "item_id": nut, "warehouse_id": c.warehouse, "qty": "10", "unit_price": "1.00" }] }),
    )
    .await;
    let bolt_line = order["body"]["lines"][0]["id"].clone();
    let nut_line = order["body"]["lines"][1]["id"].clone();
    // Three bolts go out.
    doc(
        &t,
        &c.id,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": bolt_line, "qty": "3" }] }),
    )
    .await;

    // Not below what was delivered, and a delivered line stays.
    let (status, body) = t
        .command(
            &t.admin,
            "sales_order.amend",
            json!({ "id": order["id"], "lines": [{ "id": bolt_line, "qty": "2" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "sales_order.amend",
            json!({ "id": order["id"], "lines": [{ "id": bolt_line, "remove": true }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A preview tells what would happen and keeps nothing.
    let amendment = json!({
        "id": order["id"],
        "version": order["version"],
        "requested_date": "2026-12-01",
        "lines": [
            { "id": bolt_line, "qty": "6", "requested_date": "2026-11-20" },
            { "id": nut_line, "remove": true },
            { "item_id": nut, "warehouse_id": c.warehouse, "qty": "4", "unit_price": "1.10" }],
        "reason": "the customer called",
    });
    let (status, preview) = t
        .post(
            &t.admin,
            "/api/commands/sales_order.amend?preview=true",
            amendment.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let result = &preview["result"];
    assert_eq!(result["amendment_no"], 1, "{preview}");
    assert_eq!(result["removed_line_ids"], json!([nut_line]));
    let released: f64 = result["reservations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| dec(&r["released"]))
        .sum();
    // The bolt line holds 3 instead of 7, the removed nut line nothing
    // instead of 10, the new one 4.
    assert_eq!(released, 14.0, "{preview}");
    assert_eq!(
        t.count("SELECT count(*) FROM sales_order_amendment").await,
        0
    );
    let (_, same) = t
        .get(
            &t.admin,
            &format!("/api/documents/sales_order/{}", id(&order)),
        )
        .await;
    assert_eq!(same["version"], order["version"]);
    assert_eq!(qty(&same, 0), 10.0);

    // Done: in place, versioned, reserved anew, kept.
    let done = run(&t, "sales_order.amend", amendment.clone()).await;
    let amended = &done["order"];
    assert_eq!(amended["status"], "open");
    assert_eq!(
        amended["version"].as_i64().unwrap(),
        order["version"].as_i64().unwrap() + 1
    );
    assert_eq!(amended["number"], order["number"]);
    let lines = amended["body"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2, "{amended}");
    assert_eq!(lines[0]["id"], bolt_line);
    assert_eq!(dec(&lines[0]["qty"]), 6.0);
    assert_eq!(dec(&lines[0]["qty_delivered"]), 3.0);
    assert_eq!(lines[0]["requested_date"], "2026-11-20");
    assert_eq!(amended["body"]["requested_date"], "2026-12-01");
    assert_eq!(dec(&lines[1]["qty"]), 4.0);
    assert_eq!(
        t.count(&format!(
            "SELECT sum(qty)::bigint FROM stock_reservation WHERE document_id = '{}'",
            id(&order)
        ))
        .await,
        7
    );
    let history = run(&t, "sales_order.amendments", json!({ "id": order["id"] })).await;
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["source"], "manual");
    assert_eq!(history[0]["reason"], "the customer called");
    // A version read before is stale now.
    let (status, body) = t.command(&t.admin, "sales_order.amend", amendment).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The event says what changed, before and after.
    let payload: Value =
        sqlx::query_scalar("SELECT payload FROM outbox_event WHERE topic = 'sales_order.amend'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    let change = &payload["changes"][format!("lines.{}.qty", bolt_line.as_str().unwrap())];
    assert_eq!(dec(&change["before"]), 10.0, "{payload}");
    assert_eq!(dec(&change["after"]), 6.0, "{payload}");

    // The policy: a cutoff before the requested date.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": c.id, "point": "sales_order.amend", "effect": "refuse",
                    "condition": "facts.has_requested_date && facts.days_to_requested_date < 2",
                    "message": "too close to the requested date" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let today = erpcraft_kernel::Utc::now().date_naive().to_string();
    let (status, body) = t
        .command(
            &t.admin,
            "sales_order.amend",
            json!({ "id": order["id"], "requested_date": today,
                    "lines": [{ "id": bolt_line, "clear_requested_date": true }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("too close"), "{body}");

    // Amending takes its own right.
    let (token, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["sales_order:read", "sales_order:update"]),
            Some(&c.id),
        )
        .await;
    let (status, body) = t
        .command(
            &token,
            "sales_order.amend",
            json!({ "id": order["id"], "lines": [{ "id": bolt_line, "qty": "8" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_trail_follows_documents_and_shows_only_what_the_reader_may_read() {
    let t = TestApp::start().await;
    let c = company(&t, "TRAL").await;
    let item = t
        .create("item", json!({ "code": "PIPE", "name": "Pipe" }))
        .await;
    let customer = t
        .create("customer", json!({ "code": "C-2", "name": "Customer Two" }))
        .await;
    stock(&t, &c, &item, "10").await;
    let order = doc(
        &t,
        &c.id,
        "sales_order",
        "sales_order.approve",
        json!({ "customer_id": customer, "customer_reference": "REF-9", "lines": [
            { "item_id": item, "warehouse_id": c.warehouse, "qty": "5", "unit_price": "3.00" }] }),
    )
    .await;
    let line = order["body"]["lines"][0]["id"].clone();
    let delivery = doc(
        &t,
        &c.id,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "5" }] }),
    )
    .await;
    let invoice = doc(
        &t,
        &c.id,
        "sales_invoice",
        "sales_invoice.post",
        json!({ "sales_order_id": order["id"], "lines": [
            { "order_line_id": line, "qty": "5", "unit_price": "3.00" }] }),
    )
    .await;

    // From the invoice: the order it came from, and the order's delivery.
    let trail = run(&t, "document.trail", json!({ "id": invoice["id"] })).await;
    assert_eq!(trail["count"], 3, "{trail}");
    let root = &trail["roots"][0];
    assert_eq!(root["id"], invoice["id"]);
    assert_eq!(root["status"], "posted");
    let up = &root["children"][0];
    assert_eq!(up["id"], order["id"]);
    assert_eq!(up["relation"], "source");
    assert_eq!(up["children"][0]["id"], delivery["id"]);
    assert_eq!(up["children"][0]["relation"], "result");

    // From the customer's reference.
    let trail = run(
        &t,
        "document.trail",
        json!({ "reference": { "doc_type": "sales_order", "field": "customer_reference",
                               "value": "REF-9" } }),
    )
    .await;
    assert_eq!(trail["roots"][0]["id"], order["id"]);
    assert_eq!(trail["count"], 3);

    // A reader of orders and invoices, not of deliveries: the delivery is
    // simply not there.
    let (token, _) = t
        .user_with_rules(
            "reader@example.com",
            json!(["sales_order:read", "sales_invoice:read"]),
            Some(&c.id),
        )
        .await;
    let (status, trail) = t
        .command(&token, "document.trail", json!({ "id": order["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{trail}");
    assert_eq!(trail["count"], 2, "{trail}");
    assert!(!trail.to_string().contains(delivery["id"].as_str().unwrap()));
    // A start the reader may not read answers as one that does not exist.
    let (status, hidden) = t
        .command(&token, "document.trail", json!({ "id": delivery["id"] }))
        .await;
    let (missing_status, missing) = t
        .command(
            &token,
            "document.trail",
            json!({ "id": "00000000-0000-0000-0000-000000000001" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
    assert_eq!(missing_status, status);
    assert_eq!(hidden["error"]["message"], missing["error"]["message"]);

    // Cut at depth 0, the documents the reader may not read do not say
    // there is more.
    let (token_orders, _) = t
        .user_with_rules(
            "orders-only@example.com",
            json!(["sales_order:read"]),
            Some(&c.id),
        )
        .await;
    let (status, cut) = t
        .command(
            &token_orders,
            "document.trail",
            json!({ "id": order["id"], "depth": 0 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{cut}");
    assert_eq!(cut["count"], 1, "{cut}");
    assert_eq!(
        cut["truncated"], false,
        "hidden links are not hinted at: {cut}"
    );
    // The administrator, who reads them, is told there is more.
    let cut = run(
        &t,
        "document.trail",
        json!({ "id": order["id"], "depth": 0 }),
    )
    .await;
    assert_eq!(cut["truncated"], true, "{cut}");

    // Many earlier orders of another company with the same reference do
    // not crowd out the one the reader may read.
    let other = company(&t, "TRL2").await;
    sqlx::query(
        "INSERT INTO document
         SELECT (jsonb_populate_record(d, jsonb_build_object(
             'id', gen_random_uuid(), 'company_id', $2::uuid, 'number', NULL,
             'doc_date', '2026-01-01'))).*
         FROM document d, generate_series(1, 60) WHERE d.id = $1::uuid",
    )
    .bind(order["id"].as_str().unwrap())
    .bind(&other.id)
    .execute(&t.pool)
    .await
    .unwrap();
    let (status, found) = t
        .command(
            &token,
            "document.trail",
            json!({ "reference": { "doc_type": "sales_order", "field": "customer_reference",
                                   "value": "REF-9" }, "depth": 0 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["roots"][0]["id"], order["id"], "{found}");
    assert_eq!(found["roots"].as_array().unwrap().len(), 1, "{found}");
    t.stop().await;
}

struct Pair {
    seller: Side,
    buyer: Side,
    item: String,
    vendor: String,
}

/// Two companies, a rule both ways, and users on each side.
async fn pair(t: &TestApp) -> Pair {
    let seller = company(t, "SELL").await;
    let buyer = company(t, "BUYR").await;
    let item = t
        .create("item", json!({ "code": "GEAR", "name": "Gear" }))
        .await;
    let customer = t
        .create("customer", json!({ "code": "C-BUYR", "name": "Buyer Inc" }))
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "V-SELL", "name": "Seller Inc" }))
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
                "purchase_order:*",
                "vendor_invoice:*",
                "intercompany:mirror"
            ]),
            Some(&buyer.id),
        )
        .await;
    let (_, seller_user) = t
        .user_with_rules(
            "seller@example.com",
            json!(["sales_order:*", "intercompany:mirror"]),
            Some(&seller.id),
        )
        .await;
    t.create(
        "intercompany_rule",
        json!({ "company_id": seller.id, "buyer_company_id": buyer.id,
                "customer_id": customer, "vendor_id": vendor, "run_as_user_id": buyer_user,
                "warehouse_id": buyer.warehouse, "mirror_purchase_orders": true,
                "seller_run_as_user_id": seller_user, "seller_warehouse_id": seller.warehouse }),
    )
    .await;
    stock(t, &seller, &item, "50").await;
    Pair {
        seller,
        buyer,
        item,
        vendor,
    }
}

async fn mirror(t: &TestApp, source: &Value, doc_type: &str) -> Value {
    let mirror: uuid::Uuid = sqlx::query_scalar(
        "SELECT mirror_id FROM intercompany_document WHERE source_id = $1::uuid",
    )
    .bind(id(source))
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let (status, doc) = t
        .get(&t.admin, &format!("/api/documents/{doc_type}/{mirror}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    doc
}

#[tokio::test]
async fn a_purchase_order_becomes_a_sales_order_and_amendments_carry_both_ways() {
    let t = TestApp::start().await;
    let p = pair(&t).await;
    // The buyer orders from the sister company.
    let po = doc(
        &t,
        &p.buyer.id,
        "purchase_order",
        "purchase_order.approve",
        json!({ "vendor_id": p.vendor, "expected_date": "2026-04-01", "lines": [
            { "item_id": p.item, "warehouse_id": p.buyer.warehouse, "qty": "8", "unit_price": "5.00" }] }),
    )
    .await;
    deliver_events(&t).await;
    let so = mirror(&t, &po, "sales_order").await;
    assert_eq!(so["status"], "draft");
    assert_eq!(so["company_id"], json!(p.seller.id));
    assert_eq!(so["body"]["customer_reference"], po["number"]);
    assert_eq!(so["body"]["requested_date"], "2026-04-01");
    assert_eq!(qty(&so, 0), 8.0);
    assert_eq!(
        so["body"]["lines"][0]["warehouse_id"],
        json!(p.seller.warehouse)
    );

    // The seller approves its mirror: it is not mirrored back.
    run(&t, "sales_order.approve", json!({ "id": so["id"] })).await;
    deliver_events(&t).await;
    assert_eq!(
        t.count("SELECT count(*) FROM document WHERE doc_type = 'purchase_order'")
            .await,
        1
    );

    // The buyer amends its order: the seller's order follows, and the
    // amendment carried over is not carried back.
    let po_line = po["body"]["lines"][0]["id"].clone();
    run(
        &t,
        "purchase_order.amend",
        json!({ "id": po["id"], "expected_date": "2026-04-10", "lines": [
            { "id": po_line, "qty": "12" },
            { "item_id": p.item, "warehouse_id": p.buyer.warehouse, "qty": "2", "unit_price": "5.00" }] }),
    )
    .await;
    deliver_events(&t).await;
    let (_, so) = t
        .get(&t.admin, &format!("/api/documents/sales_order/{}", id(&so)))
        .await;
    assert_eq!(qty(&so, 0), 12.0, "{so}");
    assert_eq!(qty(&so, 1), 2.0, "{so}");
    assert_eq!(so["body"]["requested_date"], "2026-04-10");
    let history = run(&t, "sales_order.amendments", json!({ "id": so["id"] })).await;
    assert_eq!(history.as_array().unwrap().len(), 1);
    assert_eq!(history[0]["source"], "intercompany");
    assert_eq!(
        t.count("SELECT count(*) FROM outbox_event WHERE topic = 'purchase_order.amend'")
            .await,
        1,
        "the amendment echoed back"
    );
    let (status,): (Option<String>,) = sqlx::query_as(
        "SELECT carried_status FROM intercompany_document WHERE source_id = $1::uuid",
    )
    .bind(id(&po))
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(status.as_deref(), Some("carried"));

    // And the seller's amendment of the new line reaches the buyer.
    let so_line = so["body"]["lines"][1]["id"].clone();
    run(
        &t,
        "sales_order.amend",
        json!({ "id": so["id"], "lines": [{ "id": so_line, "qty": "3" }] }),
    )
    .await;
    deliver_events(&t).await;
    let (_, po) = t
        .get(
            &t.admin,
            &format!("/api/documents/purchase_order/{}", id(&po)),
        )
        .await;
    assert_eq!(qty(&po, 1), 3.0, "{po}");
    assert_eq!(
        t.count("SELECT count(*) FROM outbox_event WHERE topic = 'sales_order.amend'")
            .await,
        2
    );

    // The trail from the buyer's order crosses into the seller's.
    let trail = run(&t, "document.trail", json!({ "id": po["id"] })).await;
    assert_eq!(trail["roots"][0]["children"][0]["id"], so["id"], "{trail}");
    assert_eq!(trail["roots"][0]["children"][0]["kind"], "intercompany");
    assert_eq!(
        trail["roots"][0]["children"][0]["company_id"],
        json!(p.seller.id)
    );
    t.stop().await;
}

#[tokio::test]
async fn an_amended_sales_order_updates_its_draft_purchase_order_mirror() {
    let t = TestApp::start().await;
    let p = pair(&t).await;
    let customer: String =
        sqlx::query_scalar("SELECT customer_id::text FROM intercompany_rule LIMIT 1")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    let so = doc(
        &t,
        &p.seller.id,
        "sales_order",
        "sales_order.approve",
        json!({ "customer_id": customer, "lines": [
            { "item_id": p.item, "warehouse_id": p.seller.warehouse, "qty": "5", "unit_price": "9.00" }] }),
    )
    .await;
    deliver_events(&t).await;
    let po = mirror(&t, &so, "purchase_order").await;
    assert_eq!(po["status"], "draft");
    let line = so["body"]["lines"][0]["id"].clone();
    run(
        &t,
        "sales_order.amend",
        json!({ "id": so["id"], "lines": [{ "id": line, "qty": "7", "unit_price": "8.50" }] }),
    )
    .await;
    deliver_events(&t).await;
    let (_, po) = t
        .get(
            &t.admin,
            &format!("/api/documents/purchase_order/{}", id(&po)),
        )
        .await;
    assert_eq!(po["status"], "draft");
    assert_eq!(qty(&po, 0), 7.0, "{po}");
    assert_eq!(dec(&po["body"]["lines"][0]["unit_price"]), 8.5);
    t.stop().await;
}

/// Where an amendment comes from is the system's to say; a purchase order
/// amended above its price list goes to the price override policy; a
/// sales order amended down to what was delivered and invoiced closes.
#[tokio::test]
async fn amendments_keep_their_source_prices_and_close_a_completed_order() {
    let t = TestApp::start().await;
    let c = company(&t, "AMDX").await;
    let bolt = t
        .create("item", json!({ "code": "BOLT", "name": "Bolt" }))
        .await;
    let nut = t
        .create("item", json!({ "code": "NUT", "name": "Nut" }))
        .await;
    let customer = t
        .create("customer", json!({ "code": "C-1", "name": "Customer One" }))
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "V-1", "name": "Vendor One" }))
        .await;
    stock(&t, &c, &bolt, "20").await;
    stock(&t, &c, &nut, "20").await;
    let order = doc(
        &t,
        &c.id,
        "sales_order",
        "sales_order.approve",
        json!({ "customer_id": customer, "lines": [
            { "item_id": bolt, "warehouse_id": c.warehouse, "qty": "10", "unit_price": "2.00" },
            { "item_id": nut, "warehouse_id": c.warehouse, "qty": "10", "unit_price": "1.00" }] }),
    )
    .await;
    let bolt_line = order["body"]["lines"][0]["id"].clone();
    let nut_line = order["body"]["lines"][1]["id"].clone();

    // A caller cannot claim to be a partner's change, or the other
    // company's.
    for source in ["edi", "intercompany"] {
        let (status, body) = t
            .command(
                &t.admin,
                "sales_order.amend",
                json!({ "id": order["id"], "source": source,
                        "lines": [{ "id": bolt_line, "qty": "9" }] }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{source}: {body}");
    }

    // Three bolts go out and are invoiced; amended down to those three and
    // without the nuts, the order is complete: closed, nothing reserved.
    doc(
        &t,
        &c.id,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": bolt_line, "qty": "3" }] }),
    )
    .await;
    doc(
        &t,
        &c.id,
        "sales_invoice",
        "sales_invoice.post",
        json!({ "sales_order_id": order["id"], "lines": [
            { "order_line_id": bolt_line, "qty": "3", "unit_price": "2.00" }] }),
    )
    .await;
    let done = run(
        &t,
        "sales_order.amend",
        json!({ "id": order["id"], "lines": [
            { "id": bolt_line, "qty": "3" }, { "id": nut_line, "remove": true }] }),
    )
    .await;
    assert_eq!(done["order"]["status"], "closed", "{done}");
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_reservation WHERE document_id = '{}'",
            id(&order)
        ))
        .await,
        0
    );

    // Purchase prices: a list, and a company that refuses paying over it.
    let list = t
        .create(
            "price_list",
            json!({ "company_id": c.id, "code": "BUY", "name": "Buying", "side": "purchase",
                    "currency": "USD" }),
        )
        .await;
    t.create(
        "price_list_line",
        json!({ "price_list_id": list, "item_id": bolt, "unit_price": "2.00" }),
    )
    .await;
    t.create(
        "price_list_line",
        json!({ "price_list_id": list, "item_id": nut, "unit_price": "1.00" }),
    )
    .await;
    t.create(
        "policy_rule",
        json!({ "company_id": c.id, "point": "price.override", "effect": "refuse",
                "condition": "facts.change_percent > 2", "message": "over the price list" }),
    )
    .await;
    let po = doc(
        &t,
        &c.id,
        "purchase_order",
        "purchase_order.approve",
        json!({ "vendor_id": vendor, "lines": [
            { "item_id": bolt, "warehouse_id": c.warehouse, "qty": "10" }] }),
    )
    .await;
    let po_line = po["body"]["lines"][0]["id"].clone();
    let (status, body) = t
        .command(
            &t.admin,
            "purchase_order.amend",
            json!({ "id": po["id"], "source": "edi", "lines": [{ "id": po_line, "qty": "12" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    for lines in [
        json!([{ "id": po_line, "unit_price": "5.00" }]),
        json!([{ "item_id": nut, "warehouse_id": c.warehouse, "qty": "4",
                 "unit_price": "3.00" }]),
    ] {
        let (status, body) = t
            .command(
                &t.admin,
                "purchase_order.amend",
                json!({ "id": po["id"], "lines": lines }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("over the price list"), "{body}");
    }
    // At the list's price it goes through.
    let done = run(
        &t,
        "purchase_order.amend",
        json!({ "id": po["id"], "lines": [
            { "id": po_line, "qty": "12" },
            { "item_id": nut, "warehouse_id": c.warehouse, "qty": "4" }] }),
    )
    .await;
    assert_eq!(done["order"]["body"]["lines"].as_array().unwrap().len(), 2);
    t.stop().await;
}
