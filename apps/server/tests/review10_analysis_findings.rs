//! Review 10, business analysis, document.blockers: findings shown as
//! failing tests. Each test asserts what should hold.

mod common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.005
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

    async fn sell(&self, t: &TestApp, customer: &str, qty: &str, date: &str) -> (Value, Value) {
        let order = self.approved_order(t, customer, qty, date).await;
        let delivery = run(
            t,
            "sales_order.deliver",
            json!({ "id": id(&order), "doc_date": date }),
        )
        .await;
        run(t, "sales_delivery.post", json!({ "id": id(&delivery) })).await;
        let invoice = run(
            t,
            "sales_order.invoice",
            json!({ "id": id(&order), "doc_date": date }),
        )
        .await;
        let invoice = run(t, "sales_invoice.post", json!({ "id": id(&invoice) })).await;
        (order, invoice)
    }

    async fn sales(&self, t: &TestApp, from: &str, to: &str) -> Value {
        run(
            t,
            "analysis.sales",
            json!({ "company_id": self.company, "from": from, "to": to }),
        )
        .await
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

/// The cost of a sales line is the average of its order line's deliveries
/// less its returns. When all of them came back, that average is 0/0 and
/// the invoice's cost becomes 0: the period it was invoiced in now shows
/// the whole net as margin, though nothing about that period changed.
#[tokio::test]
async fn a_return_does_not_change_the_cost_of_an_earlier_invoice() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.buy(&t, "2026-01-10", "5.00").await;
    let (order, invoice) = s.sell(&t, &s.first, "6", "2026-01-20").await;
    let before = s.sales(&t, "2026-01-01", "2026-01-31").await;
    let cost_before = dec(&before["totals"]["cost"]);

    // All six come back in March and are credited.
    let back = run(
        &t,
        "sales_order.return",
        json!({ "id": id(&order), "doc_date": "2026-03-01" }),
    )
    .await;
    run(&t, "sales_return.post", json!({ "id": id(&back) })).await;
    let credit = run(
        &t,
        "sales_invoice.credit",
        json!({ "id": id(&invoice), "doc_date": "2026-03-02" }),
    )
    .await;
    run(&t, "sales_credit_note.post", json!({ "id": id(&credit) })).await;

    let after = s.sales(&t, "2026-01-01", "2026-01-31").await;
    let cost_after = dec(&after["totals"]["cost"]);
    let march = s.sales(&t, "2026-03-01", "2026-03-31").await;
    let march_cost = dec(&march["totals"]["cost"]);
    let report = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    t.stop().await;
    assert!(report.ok, "{}", report.text());
    assert!(close(cost_before, 30.0), "{before}");
    assert!(
        close(cost_after, cost_before),
        "January's cost was {cost_before} and is now {cost_after}: {after}"
    );
    assert!(close(march_cost, -30.0), "the credit takes back the cost: {march}");
}

/// A credit note after an early-payment discount: its line's entries are
/// revenue (debit, what is credited) and discount given (credit, the
/// discount's share). The analysis counts the second as sales, so a fully
/// credited invoice keeps the discount as net sales, though revenue nets
/// to zero; the invoice side never counted the discount (the payment
/// posted it, without a source line).
#[tokio::test]
async fn a_full_credit_after_a_discount_leaves_no_net_sales() {
    let t = TestApp::start().await;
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
    let two_ten = t
        .create(
            "payment_terms",
            json!({ "code": "2-10-NET30", "name": "2 % 10, net 30", "net_days": 30,
                    "discount_percent": "2", "discount_days": 10 }),
        )
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "V1", "name": "Parts Inc" }))
        .await;
    let customer = t
        .create(
            "customer",
            json!({ "code": "C1", "name": "Buyer Ltd", "payment_terms_id": two_ten }),
        )
        .await;
    let mut account = std::collections::BTreeMap::new();
    for (code, kind) in [
        ("1200", "asset"),
        ("1300", "asset"),
        ("2000", "liability"),
        ("2100", "liability"),
        ("4030", "income"),
        ("5000", "expense"),
        ("5200", "expense"),
    ] {
        let data = json!({ "company_id": c.id, "code": code, "name": code, "account_type": kind });
        account.insert(code, t.create("account", data).await);
    }
    t.create(
        "purchasing_settings",
        json!({ "company_id": c.id, "grni_account_id": account["2100"],
                "payable_account_id": account["2000"], "price_variance_account_id": account["5200"] }),
    )
    .await;
    t.create(
        "sales_settings",
        json!({ "company_id": c.id, "receivable_account_id": account["1200"],
                "revenue_account_id": c.revenue, "cogs_account_id": account["5000"] }),
    )
    .await;
    t.inventory_rule(&c.id, &account["1300"]).await;
    t.create(
        "account_rule",
        json!({ "company_id": c.id, "purpose": "discount_given", "account_id": account["4030"] }),
    )
    .await;
    let posted = |doc_type: &'static str, date: &'static str, body: Value| {
        let t = &t;
        let company = c.id.clone();
        async move {
            let (status, draft) = t
                .post(
                    &t.admin,
                    &format!("/api/documents/{doc_type}"),
                    json!({ "company_id": company, "doc_date": date, "body": body }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{doc_type}: {draft}");
            run(t, &format!("{doc_type}.post"), json!({ "id": id(&draft) })).await
        }
    };
    let approved = |kind: &'static str, party: Value| {
        let t = &t;
        let company = c.id.clone();
        let (item, warehouse) = (item.clone(), warehouse.clone());
        async move {
            let mut body = party;
            body["lines"] = json!([{ "item_id": item, "warehouse_id": warehouse,
                                      "qty": "10", "unit_price": if kind == "purchase" { "1.00" } else { "10.00" } }]);
            let (status, draft) = t
                .post(
                    &t.admin,
                    &format!("/api/documents/{kind}_order"),
                    json!({ "company_id": company, "doc_date": "2026-03-01", "body": body }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{draft}");
            run(t, &format!("{kind}_order.approve"), json!({ "id": id(&draft) })).await
        }
    };
    let bought = approved("purchase", json!({ "vendor_id": vendor })).await;
    posted(
        "purchase_receipt",
        "2026-03-02",
        json!({ "purchase_order_id": bought["id"],
                "lines": [{ "order_line_id": bought["body"]["lines"][0]["id"], "qty": "10" }] }),
    )
    .await;
    let order = approved("sales", json!({ "customer_id": customer })).await;
    let line = order["body"]["lines"][0]["id"].clone();
    posted(
        "sales_delivery",
        "2026-03-25",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "10" }] }),
    )
    .await;
    let invoice = posted(
        "sales_invoice",
        "2026-03-25",
        json!({ "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "10", "unit_price": "10.00" }] }),
    )
    .await;
    // 100.00 on 2 % 10, paid 98.00 with 2.00 kept back.
    let (_, items) = t
        .command(
            &t.admin,
            "open_item.list",
            json!({ "company_id": c.id, "kind": "receivable", "include_settled": true }),
        )
        .await;
    let item_id = items["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["document_id"] == invoice["id"])
        .unwrap()["id"]
        .clone();
    posted(
        "payment",
        "2026-04-03",
        json!({ "direction": "incoming", "bank_account_id": c.cash,
                "allocations": [{ "open_item_id": item_id, "amount": "98.00", "discount": "2.00" }] }),
    )
    .await;
    // All ten come back and are credited.
    posted(
        "sales_return",
        "2026-04-05",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "10" }] }),
    )
    .await;
    let credit = run(
        &t,
        "sales_invoice.credit",
        json!({ "id": invoice["id"], "doc_date": "2026-04-05" }),
    )
    .await;
    run(&t, "sales_credit_note.post", json!({ "id": id(&credit) })).await;

    let (_, report) = t
        .command(
            &t.admin,
            "analysis.sales",
            json!({ "company_id": c.id, "from": "2026-01-01", "to": "2026-12-31" }),
        )
        .await;
    let revenue: erpcraft_kernel::Decimal = sqlx::query_scalar(
        "SELECT COALESCE(sum(credit - debit), 0) FROM gl_entry WHERE account_id = $1::uuid",
    )
    .bind(&c.revenue)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let net = dec(&report["totals"]["net"]);
    let verified = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    t.stop().await;
    assert!(verified.ok, "{}", verified.text());
    assert!(revenue.is_zero(), "revenue nets to {revenue}");
    assert!(
        close(net, 0.0),
        "a fully credited sale shows {net} of net sales: {report}"
    );
}

/// slow_movers takes any `days`: one beyond the calendar panics while
/// working out the first day (`today - days`), a 500 rather than a refusal
/// of the input. (analysis.kpis clamps its `days`; this one does not.)
#[tokio::test]
async fn slow_movers_refuse_days_beyond_the_calendar() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    let (status, body) = t
        .command(
            &t.admin,
            "analysis.slow_movers",
            json!({ "company_id": s.company, "days": 4_000_000_000u32 }),
        )
        .await;
    t.stop().await;
    assert!(
        status == StatusCode::BAD_REQUEST || status == StatusCode::OK,
        "{status}: {body}"
    );
}

/// A role that may read stock entries but not their value (a deny of
/// stock_entry:read limited to value, unit_cost, value_after, variance,
/// as api_contract.rs grants): stock.on_hand leaves the value out. The
/// analysis reports only ask `can("stock_entry:read")`, which a deny
/// limited to fields does not refuse, and show every value: aging,
/// slow movers, turnover, and the cost and margin of the sales analysis.
#[tokio::test]
async fn analysis_withholds_stock_values_as_the_stock_reports_do() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.buy(&t, "2026-01-10", "5.00").await;
    s.sell(&t, &s.first, "4", "2026-01-20").await;
    let (clerk, _) = t
        .user_with_rules(
            "stock@example.com",
            json!(["stock_entry:read", "sales_invoice:read", "customer:read", "item:read",
                   { "deny": "stock_entry:read",
                     "fields": ["value", "unit_cost", "value_after", "variance"] }]),
            Some(&s.company),
        )
        .await;
    let (status, on_hand) = t
        .command(&clerk, "stock.on_hand", json!({ "company_id": s.company }))
        .await;
    let (aging_status, aging) = t
        .command(
            &clerk,
            "analysis.inventory_aging",
            json!({ "company_id": s.company }),
        )
        .await;
    let (_, sales) = t
        .command(
            &clerk,
            "analysis.sales",
            json!({ "company_id": s.company, "from": "2026-01-01", "to": "2026-01-31" }),
        )
        .await;
    t.stop().await;
    assert_eq!(status, StatusCode::OK, "{on_hand}");
    assert!(
        on_hand["rows"][0]["value"].is_null(),
        "stock.on_hand withholds the value: {on_hand}"
    );
    assert_eq!(aging_status, StatusCode::OK, "{aging}");
    assert!(
        aging["rows"][0]["value"].is_null() || aging["rows"][0]["value"] == json!("0"),
        "aging shows the value stock.on_hand withholds: {aging}"
    );
    assert!(
        sales["totals"]["cost"].is_null(),
        "the sales analysis shows the cost of goods from withheld stock values: {sales}"
    );
}
