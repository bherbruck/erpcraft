//! Prices by ship-to address, and the freight inside a price.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec};
use serde_json::{Value, json};

struct Fixture {
    c: Company,
    item: String,
    warehouse: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("ACME", "USD").await;
    let item = t
        .create("item", json!({ "code": "BLOCK", "name": "Block" }))
        .await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let mut account = std::collections::BTreeMap::new();
    for (code, kind) in [
        ("1200", "asset"),
        ("1300", "asset"),
        ("2000", "liability"),
        ("2100", "liability"),
        ("4100", "income"),
        ("5000", "expense"),
        ("5200", "expense"),
    ] {
        let created = t
            .create(
                "account",
                json!({ "company_id": c.id, "code": code, "name": code, "account_type": kind }),
            )
            .await;
        account.insert(code, created);
    }
    t.create(
        "purchasing_settings",
        json!({
            "company_id": c.id,
            "grni_account_id": account["2100"],
            "payable_account_id": account["2000"],
            "price_variance_account_id": account["5200"],
        }),
    )
    .await;
    t.create(
        "sales_settings",
        json!({
            "company_id": c.id,
            "receivable_account_id": account["1200"],
            "revenue_account_id": c.revenue,
            "cogs_account_id": account["5000"],
        }),
    )
    .await;
    t.inventory_rule(&c.id, &account["1300"]).await;
    // Freight earned is kept apart from the goods.
    t.create(
        "account_rule",
        json!({ "company_id": c.id, "purpose": "freight_revenue", "account_id": account["4100"] }),
    )
    .await;
    let vendor = t
        .create("vendor", json!({ "code": "V001", "name": "Maker" }))
        .await;
    let f = Fixture { c, item, warehouse };
    // Stock to sell.
    let order = f
        .done(
            t,
            "purchase_order",
            "purchase_order.approve",
            json!({
                "vendor_id": vendor,
                "lines": [{ "item_id": f.item, "warehouse_id": f.warehouse, "qty": "100", "unit_price": "3" }],
            }),
        )
        .await;
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        t,
        "purchase_receipt",
        "purchase_receipt.post",
        json!({ "purchase_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "100" }] }),
    )
    .await;
    f
}

impl Fixture {
    async fn create(&self, t: &TestApp, doc_type: &str, body: Value) -> (StatusCode, Value) {
        t.post(
            &t.admin,
            &format!("/api/documents/{doc_type}"),
            json!({ "company_id": self.c.id, "doc_date": "2026-03-15", "body": body }),
        )
        .await
    }

    async fn done(&self, t: &TestApp, doc_type: &str, command: &str, body: Value) -> Value {
        let (status, draft) = self.create(t, doc_type, body).await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, doc) = t
            .command(&t.admin, command, json!({ "id": draft["id"] }))
            .await;
        assert_eq!(status, StatusCode::OK, "{doc}");
        doc
    }

    async fn list(&self, t: &TestApp, code: &str, scope: Option<(&str, &str)>, line: Value) {
        let list = t
            .create(
                "price_list",
                json!({ "company_id": self.c.id, "code": code, "name": code, "side": "sales",
                        "currency": "USD", "scope_type": scope.map(|s| s.0),
                        "scope_id": scope.map(|s| s.1) }),
            )
            .await;
        let mut line = line;
        line["price_list_id"] = json!(list);
        line["item_id"] = json!(self.item);
        t.create("price_list_line", line).await;
    }

    /// A draft order of 10 for `customer`, shipped to `ship_to` (the
    /// customer's default when `None`), priced by the lists.
    async fn draft(&self, t: &TestApp, customer: &str, ship_to: Option<&str>) -> Value {
        let (status, draft) = self
            .create(
                t,
                "sales_order",
                json!({
                    "customer_id": customer,
                    "shipping_address_id": ship_to,
                    "lines": [{ "item_id": self.item, "warehouse_id": self.warehouse, "qty": "10" }],
                }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        draft
    }
}

async fn customer(t: &TestApp, code: &str) -> String {
    t.create("customer", json!({ "code": code, "name": code }))
        .await
}

#[tokio::test]
async fn a_price_is_found_by_ship_to_then_customer_then_group_then_list() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let with_sites = customer(&t, "C1").await;
    let own_list = customer(&t, "C2").await;
    let in_group = customer(&t, "C3").await;
    let anyone = customer(&t, "C4").await;
    let (status, party) = t
        .command(
            &t.admin,
            "party.set",
            json!({ "party_type": "customer", "party_id": with_sites, "addresses": [
                { "kind": "shipping", "street": "1 Yard Rd", "country_code": "US", "is_default": true },
                { "kind": "shipping", "street": "2 Site Ave", "country_code": "US" },
            ] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{party}");
    let site_a = party["addresses"][0]["id"].as_str().unwrap().to_owned();
    let site_b = party["addresses"][1]["id"].as_str().unwrap().to_owned();
    let group = t
        .create(
            "price_group",
            json!({ "kind": "customer", "code": "TRADE", "name": "Trade" }),
        )
        .await;
    t.create(
        "price_group_member",
        json!({ "group_id": group, "member_id": in_group }),
    )
    .await;

    f.list(&t, "ALL", None, json!({ "unit_price": "10" })).await;
    f.list(
        &t,
        "TRADE",
        Some(("customer_group", &group)),
        json!({ "unit_price": "9.5" }),
    )
    .await;
    f.list(
        &t,
        "C2",
        Some(("customer", &own_list)),
        json!({ "unit_price": "9" }),
    )
    .await;
    f.list(
        &t,
        "C1",
        Some(("customer", &with_sites)),
        json!({ "unit_price": "8.8" }),
    )
    .await;
    // Site A: 7 for the goods and 2 freight on top.
    f.list(
        &t,
        "SITE-A",
        Some(("ship_to", &site_a)),
        json!({ "unit_price": "7", "freight": "2", "freight_included": false }),
    )
    .await;
    // Site B: delivered at 8, of which 1.50 freight.
    f.list(
        &t,
        "SITE-B",
        Some(("ship_to", &site_b)),
        json!({ "unit_price": "8", "freight": "1.5" }),
    )
    .await;

    let price = |doc: &Value| dec(&doc["body"]["lines"][0]["unit_price"]);
    let freight = |doc: &Value| dec(&doc["body"]["lines"][0]["freight_unit_price"]);
    let default_site = f.draft(&t, &with_sites, None).await;
    assert_eq!(price(&default_site), 9.0, "{default_site}");
    assert_eq!(freight(&default_site), 2.0);
    assert_eq!(
        dec(&default_site["body"]["lines"][0]["product_unit_price"]),
        7.0
    );
    let other_site = f.draft(&t, &with_sites, Some(&site_b)).await;
    assert_eq!(price(&other_site), 8.0, "{other_site}");
    assert_eq!(freight(&other_site), 1.5);
    assert_eq!(price(&f.draft(&t, &own_list, None).await), 9.0);
    assert_eq!(price(&f.draft(&t, &in_group, None).await), 9.5);
    let plain = f.draft(&t, &anyone, None).await;
    assert_eq!(price(&plain), 10.0);
    assert!(
        plain["body"]["lines"][0]["freight_unit_price"].is_null(),
        "{plain}"
    );

    // A ship-to list must name a shipping address of a customer.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/price_list",
            json!({ "company_id": f.c.id, "code": "BAD", "name": "Bad", "side": "sales",
                    "currency": "USD", "scope_type": "ship_to", "scope_id": with_sites }),
        )
        .await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn the_freight_in_a_price_is_shown_and_posted_apart() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let buyer = customer(&t, "C1").await;
    let (status, party) = t
        .command(
            &t.admin,
            "party.set",
            json!({ "party_type": "customer", "party_id": buyer, "addresses": [
                { "kind": "shipping", "street": "2 Site Ave", "country_code": "US", "is_default": true },
            ] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{party}");
    let site = party["addresses"][0]["id"].as_str().unwrap().to_owned();
    f.list(
        &t,
        "SITE",
        Some(("ship_to", &site)),
        json!({ "unit_price": "8", "freight": "1.5" }),
    )
    .await;

    let draft = f.draft(&t, &buyer, None).await;
    let (status, order) = t
        .command(
            &t.admin,
            "sales_order.approve",
            json!({ "id": draft["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{order}");
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        &t,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "10" }] }),
    )
    .await;
    let invoice = f
        .done(
            &t,
            "sales_invoice",
            "sales_invoice.post",
            json!({
                "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "10", "unit_price": "8" }],
            }),
        )
        .await;
    let shown = &invoice["body"]["lines"][0];
    assert_eq!(dec(&shown["net_amount"]), 80.0, "{invoice}");
    assert_eq!(dec(&shown["freight_amount"]), 15.0, "{invoice}");

    let (_, tb) = t
        .command(
            &t.admin,
            "gl.trial_balance",
            json!({ "company_id": f.c.id }),
        )
        .await;
    let balance = |code: &str| {
        tb["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == code)
            .map(|r| dec(&r["balance"]))
            .unwrap_or(0.0)
    };
    assert_eq!(balance("1200"), 80.0, "{tb}");
    assert_eq!(balance("4100"), -15.0, "{tb}");
    assert_eq!(balance("4000"), -65.0, "{tb}");

    // A freight beyond the price is refused.
    let (status, body) = f
        .create(
            &t,
            "sales_order",
            json!({
                "customer_id": buyer,
                "lines": [{ "item_id": f.item, "warehouse_id": f.warehouse, "qty": "1",
                            "unit_price": "5", "freight_unit_price": "6" }],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "freight_unit_price", "{body}");
    t.stop().await;
}

/// Balances by account code.
async fn balances(t: &TestApp, f: &Fixture) -> impl Fn(&str) -> f64 + use<> {
    let (status, tb) = t
        .command(
            &t.admin,
            "gl.trial_balance",
            json!({ "company_id": f.c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tb}");
    move |code: &str| {
        tb["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == code)
            .map(|r| dec(&r["balance"]))
            .unwrap_or(0.0)
    }
}

#[tokio::test]
async fn freight_in_a_foreign_currency_posts_and_is_credited_back() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let buyer = customer(&t, "C1").await;
    t.create(
        "exchange_rate",
        json!({ "from_currency": "EUR", "to_currency": "USD", "rate_date": "2026-03-01",
                "rate": "1.5" }),
    )
    .await;
    // One at 0.02 EUR, half of it freight. Each half is worth 0.015 USD,
    // which rounds up; the whole is worth 0.03.
    let order = f
        .done(
            &t,
            "sales_order",
            "sales_order.approve",
            json!({
                "customer_id": buyer, "currency": "EUR",
                "lines": [{ "item_id": f.item, "warehouse_id": f.warehouse, "qty": "1",
                            "unit_price": "0.02", "freight_unit_price": "0.01" }],
            }),
        )
        .await;
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        &t,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "1" }] }),
    )
    .await;
    let invoice = f
        .done(
            &t,
            "sales_invoice",
            "sales_invoice.post",
            json!({
                "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "1", "unit_price": "0.02" }],
            }),
        )
        .await;
    assert_eq!(dec(&invoice["body"]["lines"][0]["freight_amount"]), 0.01);
    let balance = balances(&t, &f).await;
    assert_eq!(balance("1200"), 0.03);
    assert_eq!(balance("4100"), -0.02);
    assert_eq!(balance("4000"), -0.01);
    t.stop().await;
}

#[tokio::test]
async fn a_credit_note_takes_freight_back_as_the_invoice_charged_it() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let buyer = customer(&t, "C1").await;
    // Ten at 8, 1.50 of it freight: 15 freight, 65 goods.
    let order = f
        .done(
            &t,
            "sales_order",
            "sales_order.approve",
            json!({
                "customer_id": buyer,
                "lines": [{ "item_id": f.item, "warehouse_id": f.warehouse, "qty": "10",
                            "unit_price": "8", "freight_unit_price": "1.5" }],
            }),
        )
        .await;
    let line = &order["body"]["lines"][0]["id"].as_str().unwrap().to_owned();
    f.done(
        &t,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "10" }] }),
    )
    .await;
    let invoice = f
        .done(
            &t,
            "sales_invoice",
            "sales_invoice.post",
            json!({
                "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "10", "unit_price": "8" }],
            }),
        )
        .await;
    let invoice_line = invoice["body"]["lines"][0]["id"].clone();

    // The order's freight changes afterwards: the invoice keeps what it
    // charged.
    // (Written underneath the order's guard, as an amendment would.)
    let mut tx = t.pool.begin().await.unwrap();
    sqlx::query("SET LOCAL session_replication_role = replica")
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE line_freight SET freight = 3 WHERE line_id = $1::uuid")
        .bind(line)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let (status, now) = t
        .get(
            &t.admin,
            &format!(
                "/api/documents/sales_invoice/{}",
                invoice["id"].as_str().unwrap()
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{now}");
    assert_eq!(
        dec(&now["body"]["lines"][0]["freight_amount"]),
        15.0,
        "{now}"
    );

    // Three come back and are credited: 24, of it 4.50 freight.
    f.done(
        &t,
        "sales_return",
        "sales_return.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "3" }] }),
    )
    .await;
    f.done(
        &t,
        "sales_credit_note",
        "sales_credit_note.post",
        json!({ "sales_invoice_id": invoice["id"],
                "lines": [{ "invoice_line_id": invoice_line, "qty": "3" }] }),
    )
    .await;
    let balance = balances(&t, &f).await;
    assert_eq!(balance("1200"), 56.0);
    assert_eq!(balance("4100"), -10.5);
    assert_eq!(balance("4000"), -45.5);
    // The rest, seven: the freight comes to exactly what was charged.
    f.done(
        &t,
        "sales_return",
        "sales_return.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "7" }] }),
    )
    .await;
    f.done(
        &t,
        "sales_credit_note",
        "sales_credit_note.post",
        json!({ "sales_invoice_id": invoice["id"],
                "lines": [{ "invoice_line_id": invoice_line, "qty": "7" }] }),
    )
    .await;
    let balance = balances(&t, &f).await;
    assert_eq!(balance("1200"), 0.0);
    assert_eq!(balance("4100"), 0.0);
    assert_eq!(balance("4000"), 0.0);
    t.stop().await;
}
