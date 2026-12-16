//! Netting: a business that is both a customer and a vendor is one legal
//! party; what it owes and what it is owed are settled against each other.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

struct Fixture {
    c: Company,
    item: String,
    warehouse: String,
    vendor: String,
    customer: String,
    legal_party: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("ACME", "USD").await;
    let item = t
        .create("item", json!({ "code": "WIDGET", "name": "Widget" }))
        .await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let vendor = t
        .create(
            "vendor",
            json!({ "code": "V001", "name": "Trader (supplier)" }),
        )
        .await;
    let customer = t
        .create(
            "customer",
            json!({ "code": "C001", "name": "Trader (buyer)" }),
        )
        .await;
    let mut account = std::collections::BTreeMap::new();
    for (code, kind) in [
        ("1200", "asset"),
        ("1300", "asset"),
        ("2000", "liability"),
        ("2100", "liability"),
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
    let legal_party = t
        .create(
            "legal_party",
            json!({ "code": "TRADER", "name": "Trader Ltd" }),
        )
        .await;
    for (party_type, party_id) in [("customer", &customer), ("vendor", &vendor)] {
        t.create(
            "legal_party_member",
            json!({ "legal_party_id": legal_party, "party_type": party_type, "party_id": party_id }),
        )
        .await;
    }
    Fixture {
        c,
        item,
        warehouse,
        vendor,
        customer,
        legal_party,
    }
}

impl Fixture {
    async fn done(&self, t: &TestApp, doc_type: &str, command: &str, body: Value) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                &format!("/api/documents/{doc_type}"),
                json!({ "company_id": self.c.id, "doc_date": "2026-03-15", "body": body }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, doc) = t
            .command(&t.admin, command, json!({ "id": draft["id"] }))
            .await;
        assert_eq!(status, StatusCode::OK, "{doc}");
        doc
    }

    async fn buy(&self, t: &TestApp, vendor: &str, qty: &str, price: &str) -> Value {
        let order = self
            .done(
                t,
                "purchase_order",
                "purchase_order.approve",
                json!({
                    "vendor_id": vendor,
                    "lines": [{ "item_id": self.item, "warehouse_id": self.warehouse, "qty": qty, "unit_price": price }],
                }),
            )
            .await;
        let line = &order["body"]["lines"][0]["id"];
        self.done(
            t,
            "purchase_receipt",
            "purchase_receipt.post",
            json!({ "purchase_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": qty }] }),
        )
        .await;
        self.done(
            t,
            "vendor_invoice",
            "vendor_invoice.post",
            json!({
                "purchase_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": qty, "unit_price": price }],
            }),
        )
        .await
    }

    async fn sell(&self, t: &TestApp, customer: &str, qty: &str, price: &str) -> Value {
        let order = self
            .done(
                t,
                "sales_order",
                "sales_order.approve",
                json!({
                    "customer_id": customer,
                    "lines": [{ "item_id": self.item, "warehouse_id": self.warehouse, "qty": qty, "unit_price": price }],
                }),
            )
            .await;
        let line = &order["body"]["lines"][0]["id"];
        self.done(
            t,
            "sales_delivery",
            "sales_delivery.post",
            json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": qty }] }),
        )
        .await;
        self.done(
            t,
            "sales_invoice",
            "sales_invoice.post",
            json!({
                "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": qty, "unit_price": price }],
            }),
        )
        .await
    }

    async fn balance(&self, t: &TestApp, code: &str) -> f64 {
        let (_, tb) = t
            .command(
                &t.admin,
                "gl.trial_balance",
                json!({ "company_id": self.c.id }),
            )
            .await;
        assert_eq!(tb["total_debit"], tb["total_credit"], "the books balance");
        tb["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == code)
            .map(|r| dec(&r["balance"]))
            .unwrap_or(0.0)
    }

    async fn statement(&self, t: &TestApp) -> Value {
        let (status, statement) = t
            .command(
                &t.admin,
                "legal_party.statement",
                json!({ "company_id": self.c.id, "legal_party_id": self.legal_party }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{statement}");
        statement
    }

    async fn draft(&self, t: &TestApp, input: Value) -> (StatusCode, Value) {
        let mut body = json!({
            "company_id": self.c.id,
            "legal_party_id": self.legal_party,
            "doc_date": "2026-03-20",
        });
        for (key, value) in input.as_object().unwrap() {
            body[key] = value.clone();
        }
        t.command(&t.admin, "netting.draft", body).await
    }
}

#[tokio::test]
async fn receivables_and_payables_of_one_legal_party_are_netted_in_part_and_reversed() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // The company owes the business 500 and is owed 400 by it.
    f.buy(&t, &f.vendor, "10", "50").await;
    f.sell(&t, &f.customer, "4", "100").await;

    let (status, proposal) = t
        .command(
            &t.admin,
            "netting.proposal",
            json!({ "company_id": f.c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{proposal}");
    let rows = proposal["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{proposal}");
    assert_eq!(rows[0]["code"], "TRADER");
    assert_eq!(dec(&rows[0]["receivable_open"]), 400.0);
    assert_eq!(dec(&rows[0]["payable_open"]), 500.0);
    assert_eq!(dec(&rows[0]["nettable"]), 400.0);

    let statement = f.statement(&t).await;
    assert_eq!(
        statement["items"].as_array().unwrap().len(),
        2,
        "{statement}"
    );
    assert_eq!(statement["members"].as_array().unwrap().len(), 2);
    assert_eq!(dec(&statement["totals"][0]["net"]), -100.0, "{statement}");

    // A part first: 150 on each side.
    let (status, draft) = f.draft(&t, json!({ "amount": "150" })).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    assert_eq!(draft["status"], "draft");
    assert_eq!(
        draft["body"]["lines"].as_array().unwrap().len(),
        2,
        "{draft}"
    );
    assert_eq!(dec(&draft["body"]["amount"]), 150.0);
    let (status, posted) = t
        .command(&t.admin, "netting.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    assert_eq!(posted["status"], "posted");
    assert_eq!(f.balance(&t, "1200").await, 250.0);
    assert_eq!(f.balance(&t, "2000").await, -350.0);
    let statement = f.statement(&t).await;
    assert_eq!(dec(&statement["totals"][0]["receivable_open"]), 250.0);
    assert_eq!(dec(&statement["totals"][0]["payable_open"]), 350.0);

    // The rest of what can be netted.
    let (status, draft) = f.draft(&t, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    assert_eq!(dec(&draft["body"]["amount"]), 250.0);
    let (status, second) = t
        .command(&t.admin, "netting.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(f.balance(&t, "1200").await, 0.0);
    assert_eq!(f.balance(&t, "2000").await, -100.0);
    // Nothing more to net: the customer side is settled.
    let (status, _) = f.draft(&t, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Reversing the first opens its share again.
    let (status, reversed) = t
        .command(&t.admin, "netting.reverse", json!({ "id": posted["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{reversed}");
    assert_eq!(reversed["status"], "reversed");
    assert_eq!(f.balance(&t, "1200").await, 150.0);
    assert_eq!(f.balance(&t, "2000").await, -250.0);
    let (_, items) = t
        .command(
            &t.admin,
            "open_item.list",
            json!({ "company_id": f.c.id, "kind": "receivable" }),
        )
        .await;
    assert_eq!(dec(&items["total_open"]), 150.0, "{items}");
    t.stop().await;
}

#[tokio::test]
async fn a_netting_is_checked_before_it_settles_anything() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let payable = f.buy(&t, &f.vendor, "10", "50").await;
    let receivable = f.sell(&t, &f.customer, "4", "100").await;
    let item_of = |doc: &Value| {
        let doc_id = id(doc);
        let t = &t;
        let company = f.c.id.clone();
        async move {
            let (_, list) = t
                .command(
                    &t.admin,
                    "open_item.list",
                    json!({ "company_id": company, "include_settled": true }),
                )
                .await;
            list["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["document_id"] == doc_id.as_str())
                .map(|i| i["id"].as_str().unwrap().to_owned())
                .unwrap()
        }
    };
    let ap = item_of(&payable).await;
    let ar = item_of(&receivable).await;
    let create = |lines: Value| {
        let t = &t;
        let body = json!({
            "company_id": f.c.id,
            "doc_date": "2026-03-20",
            "body": { "legal_party_id": f.legal_party, "lines": lines },
        });
        async move { t.post(&t.admin, "/api/documents/netting", body).await }
    };

    // The two sides must settle the same amount.
    let (status, draft) = create(json!([
        { "open_item_id": ar, "amount": "100" },
        { "open_item_id": ap, "amount": "90" },
    ]))
    .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, body) = t
        .command(&t.admin, "netting.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Not more than is open.
    let (_, draft) = create(json!([
        { "open_item_id": ar, "amount": "450" },
        { "open_item_id": ap, "amount": "450" },
    ]))
    .await;
    let (status, body) = t
        .command(&t.admin, "netting.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // One side alone is not a netting.
    let (_, draft) = create(json!([{ "open_item_id": ar, "amount": "50" }])).await;
    let (status, body) = t
        .command(&t.admin, "netting.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A vendor outside the legal party cannot be netted.
    let stranger = t
        .create("vendor", json!({ "code": "V002", "name": "Someone else" }))
        .await;
    let other = f.buy(&t, &stranger, "2", "50").await;
    let other_item = item_of(&other).await;
    let (status, body) = create(json!([
        { "open_item_id": ar, "amount": "100" },
        { "open_item_id": other_item, "amount": "100" },
    ]))
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["line"], 2, "{body}");

    // Amounts finer than the currency's cents are refused.
    let (status, body) = create(json!([
        { "open_item_id": ar, "amount": "100.005" },
        { "open_item_id": ap, "amount": "100.005" },
    ]))
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["line"], 1, "{body}");
    assert_eq!(body["error"]["field"], "amount", "{body}");

    // Nothing was settled by any of it.
    let statement = f.statement(&t).await;
    assert_eq!(dec(&statement["totals"][0]["receivable_open"]), 400.0);
    assert_eq!(dec(&statement["totals"][0]["payable_open"]), 500.0);
    t.stop().await;
}

#[tokio::test]
async fn a_netting_can_be_sent_for_approval() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.buy(&t, &f.vendor, "10", "50").await;
    f.sell(&t, &f.customer, "4", "100").await;
    let (status, rule) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": f.c.id, "point": "netting.post", "effect": "approve",
                    "condition": "facts.amount > 300", "approver_permission": "netting:approve",
                    "message": "large nettings need a second person" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rule}");
    let (_, draft) = f.draft(&t, json!({})).await;
    let (status, pending) = t
        .command(&t.admin, "netting.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    // Under the threshold it goes through.
    let (_, small) = f.draft(&t, json!({ "amount": "200" })).await;
    let (status, posted) = t
        .command(&t.admin, "netting.post", json!({ "id": small["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    assert_eq!(f.balance(&t, "1200").await, 200.0);
    t.stop().await;
}

#[tokio::test]
async fn items_in_a_foreign_currency_are_netted_at_their_own_rates() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    for (purpose, code) in [("fx_gain", "7100"), ("fx_loss", "7200")] {
        let account = t
            .create(
                "account",
                json!({ "company_id": f.c.id, "code": code, "name": code, "account_type": "income" }),
            )
            .await;
        t.create(
            "account_rule",
            json!({ "company_id": f.c.id, "purpose": purpose, "account_id": account }),
        )
        .await;
    }
    t.create(
        "exchange_rate",
        json!({ "from_currency": "EUR", "to_currency": "USD", "rate_date": "2026-03-01", "rate": "1.15" }),
    )
    .await;
    // Bought for 500 EUR at 1.20 (600 USD owed), sold for 400 EUR at 1.10
    // (440 USD owed to the company).
    let order = f
        .done(
            &t,
            "purchase_order",
            "purchase_order.approve",
            json!({
                "vendor_id": f.vendor, "currency": "EUR",
                "lines": [{ "item_id": f.item, "warehouse_id": f.warehouse, "qty": "10", "unit_price": "50" }],
            }),
        )
        .await;
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        &t,
        "purchase_receipt",
        "purchase_receipt.post",
        json!({ "purchase_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "10" }] }),
    )
    .await;
    f.done(
        &t,
        "vendor_invoice",
        "vendor_invoice.post",
        json!({
            "purchase_order_id": order["id"], "fx_rate": "1.20",
            "lines": [{ "order_line_id": line, "qty": "10", "unit_price": "50" }],
        }),
    )
    .await;
    let order = f
        .done(
            &t,
            "sales_order",
            "sales_order.approve",
            json!({
                "customer_id": f.customer, "currency": "EUR",
                "lines": [{ "item_id": f.item, "warehouse_id": f.warehouse, "qty": "4", "unit_price": "100" }],
            }),
        )
        .await;
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        &t,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "4" }] }),
    )
    .await;
    f.done(
        &t,
        "sales_invoice",
        "sales_invoice.post",
        json!({
            "sales_order_id": order["id"], "fx_rate": "1.10",
            "lines": [{ "order_line_id": line, "qty": "4", "unit_price": "100" }],
        }),
    )
    .await;
    assert_eq!(f.balance(&t, "1200").await, 440.0);
    assert_eq!(f.balance(&t, "2000").await, -600.0);

    // Nothing in dollars to net.
    let (status, _) = f.draft(&t, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, draft) = f.draft(&t, json!({ "currency": "EUR" })).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    assert_eq!(dec(&draft["body"]["amount"]), 400.0);
    let (status, posted) = t
        .command(&t.admin, "netting.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    // 400 EUR of the receivable is all of its 440 USD; 400 of the 500 EUR
    // payable is 480 USD of its 600. The 40 between is a gain.
    assert_eq!(f.balance(&t, "1200").await, 0.0);
    assert_eq!(f.balance(&t, "2000").await, -120.0);
    assert_eq!(f.balance(&t, "7100").await, -40.0);
    t.stop().await;
}
