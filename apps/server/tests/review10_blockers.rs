//! Review 10: document.blockers shows stock figures and other orders
//! only to who may read them.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

struct Shop {
    company: String,
    warehouse: Value,
    item: String,
    first: String,
    second: String,
    vendor: String,
}

impl Shop {
    async fn new(t: &TestApp) -> Shop {
        let created = run(
            t,
            "company.setup",
            json!({ "template": "us_small_business", "code": "OHIO", "name": "Ohio Widgets",
                    "first_year": 2026, "years": 1 }),
        )
        .await;
        let company = created["company"]["id"].as_str().unwrap().to_owned();
        let item = t
            .create("item", json!({ "code": "W", "name": "Widget" }))
            .await;
        let first = t
            .create("customer", json!({ "code": "FIRST", "name": "First Co" }))
            .await;
        let second = t
            .create("customer", json!({ "code": "SECOND", "name": "Second Co" }))
            .await;
        let vendor = t
            .create("vendor", json!({ "code": "PARTS", "name": "Parts Supply" }))
            .await;
        Shop {
            company,
            warehouse: created["warehouse_id"].clone(),
            item,
            first,
            second,
            vendor,
        }
    }

    async fn buy(&self, t: &TestApp, date: &str, price: &str) {
        let (status, order) = t
            .post(
                &t.admin,
                "/api/documents/purchase_order",
                json!({ "company_id": self.company, "doc_date": date, "body": {
                    "vendor_id": self.vendor, "lines": [{ "item_id": self.item,
                    "warehouse_id": self.warehouse, "qty": "10", "unit_price": price }] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{order}");
        let order = run(t, "purchase_order.approve", json!({ "id": id(&order) })).await;
        let receipt = run(
            t,
            "purchase_order.receive",
            json!({ "id": id(&order), "doc_date": date }),
        )
        .await;
        run(t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await;
        let invoice = run(
            t,
            "purchase_order.invoice",
            json!({ "id": id(&order), "doc_date": date }),
        )
        .await;
        run(t, "vendor_invoice.post", json!({ "id": id(&invoice) })).await;
    }

    async fn approved_order(&self, t: &TestApp, customer: &str, qty: &str, date: &str) -> Value {
        let (status, order) = t
            .post(
                &t.admin,
                "/api/documents/sales_order",
                json!({ "company_id": self.company, "doc_date": date, "body": {
                    "customer_id": customer, "lines": [{ "item_id": self.item,
                    "warehouse_id": self.warehouse, "qty": qty, "unit_price": "10.00" }] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{order}");
        run(t, "sales_order.approve", json!({ "id": id(&order) })).await
    }
}

/// document.blockers runs the sales module's stock check for anyone who
/// may read the order, whatever else they may read: a clerk who may read
/// only First Co's orders, and not the stock ledger, learns what is on
/// hand and which other orders (by id and number) hold the stock, and how
/// much each holds. stock.on_hand and stock.reservations need
/// stock_entry:read; sales_order:read of the other order is not held.
#[tokio::test]
async fn blockers_do_not_show_stock_or_other_orders_to_who_may_not_read_them() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.buy(&t, "2026-01-10", "5.00").await;
    // Second Co's order holds six of the ten; First Co's wants six.
    let theirs = s.approved_order(&t, &s.second, "6", "2026-01-12").await;
    let mine = s.approved_order(&t, &s.first, "6", "2026-01-13").await;
    let (status, rule) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": s.company, "point": "sales_delivery.reserved_elsewhere",
                    "effect": "refuse", "condition": "facts.short > 0", "priority": 10 }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rule}");
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!([{ "allow": "sales_order:read",
                     "where": format!("record.summary.customer_id == '{}'", s.first) }]),
            Some(&s.company),
        )
        .await;
    // The clerk may not read the other order, nor the stock.
    let (status, _) = t
        .command(
            &clerk,
            "document.get",
            json!({ "doc_type": "sales_order", "id": theirs["id"] }),
        )
        .await;
    let other_unreadable = status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND;
    let (status, _) = t
        .command(
            &clerk,
            "stock.on_hand",
            json!({ "company_id": s.company, "item_id": s.item }),
        )
        .await;
    let stock_unreadable = status == StatusCode::FORBIDDEN;
    let (status, out) = t
        .command(
            &clerk,
            "document.blockers",
            json!({ "doc_type": "sales_order", "id": mine["id"] }),
        )
        .await;
    let text = out.to_string();
    let leaks_other_order = text.contains(theirs["id"].as_str().unwrap());
    let leaks_on_hand = out["blockers"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|b| !b["facts"]["on_hand"].is_null() || !b["facts"]["held_by"].is_null());
    t.stop().await;
    assert!(other_unreadable, "the clerk reads the other order");
    assert!(stock_unreadable, "the clerk reads stock");
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(
        !leaks_other_order,
        "an order the clerk may not read is named to them: {out}"
    );
    assert!(
        !leaks_on_hand,
        "stock figures shown to who may not read stock: {out}"
    );
}
