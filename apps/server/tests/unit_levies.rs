//! Levies per unit: a tax of an amount per unit of measure, converted from
//! the line's unit through the item's units, stacking with percent taxes.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec};
use serde_json::{Value, json};

struct Fixture {
    c: Company,
    item: String,
    warehouse: String,
    vendor: String,
    customer: String,
    levy: String,
    vat: String,
    group: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("ACME", "USD").await;
    // Kept in bottles; sold by the case of 12; the levy is per litre, and
    // a litre is two bottles.
    let item = t
        .create(
            "item",
            json!({ "code": "BOTTLE", "name": "Bottle", "uom": "bottle" }),
        )
        .await;
    for (uom, factor) in [("case", "12"), ("l", "2")] {
        t.create(
            "item_uom",
            json!({ "item_id": item, "uom": uom, "factor": factor }),
        )
        .await;
    }
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "V001", "name": "Maker" }))
        .await;
    let customer = t
        .create("customer", json!({ "code": "C001", "name": "Shop" }))
        .await;
    let mut account = std::collections::BTreeMap::new();
    for (code, kind) in [
        ("1200", "asset"),
        ("1300", "asset"),
        ("1400", "asset"),
        ("2000", "liability"),
        ("2100", "liability"),
        ("2300", "liability"),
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
    let levy = t
        .create(
            "tax_code",
            json!({ "code": "LEVY", "name": "Levy per litre", "rate": "0", "basis": "per_unit",
                    "unit": "l", "unit_amount": "0.10", "unit_currency": "USD" }),
        )
        .await;
    let vat = t
        .create(
            "tax_code",
            json!({ "code": "VAT10", "name": "VAT 10%", "rate": "10", "compound": true }),
        )
        .await;
    let group = t
        .create(
            "tax_code",
            json!({ "code": "LEVY+VAT", "name": "Levy and VAT", "rate": "0" }),
        )
        .await;
    for (position, component) in [(1, &levy), (2, &vat)] {
        t.create(
            "tax_code_component",
            json!({ "group_id": group, "component_id": component, "position": position }),
        )
        .await;
    }
    for code in [&levy, &vat] {
        t.create(
            "tax_settings",
            json!({ "company_id": c.id, "tax_code_id": code,
                    "collected_account_id": account["2300"], "paid_account_id": account["1400"] }),
        )
        .await;
    }
    Fixture {
        c,
        item,
        warehouse,
        vendor,
        customer,
        levy,
        vat,
        group,
    }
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

    /// Buy bottles, taxed with `code` on the invoice.
    async fn buy(&self, t: &TestApp, qty: &str, code: &str) -> Value {
        let order = self
            .done(
                t,
                "purchase_order",
                "purchase_order.approve",
                json!({
                    "vendor_id": self.vendor,
                    "lines": [{ "item_id": self.item, "warehouse_id": self.warehouse, "qty": qty, "unit_price": "1" }],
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
                "lines": [{ "order_line_id": line, "qty": qty, "unit_price": "1", "tax_code_id": code }],
            }),
        )
        .await
    }

    /// Order and deliver `qty` of `item` in `uom`; returns the order.
    async fn order(&self, t: &TestApp, item: &str, qty: &str, uom: &str, price: &str) -> Value {
        let order = self
            .done(
                t,
                "sales_order",
                "sales_order.approve",
                json!({
                    "customer_id": self.customer,
                    "lines": [{ "item_id": item, "warehouse_id": self.warehouse, "qty": qty,
                                "uom": uom, "unit_price": price }],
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
        order
    }

    async fn report(&self, t: &TestApp) -> Value {
        let (status, report) = t
            .command(
                &t.admin,
                "tax.report",
                json!({ "company_id": self.c.id, "from": "2026-01-01", "to": "2026-12-31" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{report}");
        report
    }
}

fn row<'a>(report: &'a Value, code: &str) -> &'a Value {
    report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["code"] == code)
        .unwrap_or_else(|| panic!("no row for {code}: {report}"))
}

#[tokio::test]
async fn a_levy_per_unit_is_charged_on_the_quantity_and_stacks_with_a_percent() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // 48 bottles bought with the levy alone: 24 litres, 2.40.
    let bought = f.buy(&t, "48", &f.levy).await;
    assert_eq!(
        dec(&bought["body"]["lines"][0]["tax_amount"]),
        2.4,
        "{bought}"
    );

    // 3 cases sold at 24: 36 bottles, 18 litres, a levy of 1.80; the VAT
    // after it compounds: 10% of 73.80.
    let order = f.order(&t, &f.item, "3", "case", "24").await;
    let line = &order["body"]["lines"][0]["id"];
    let draft_body = json!({
        "sales_order_id": order["id"],
        "lines": [{ "order_line_id": line, "qty": "3", "unit_price": "24", "tax_code_id": f.group }],
    });
    let (status, draft) = f.create(&t, "sales_invoice", draft_body).await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    // The draft shows the tax it will charge.
    assert_eq!(
        dec(&draft["body"]["lines"][0]["tax_amount"]),
        9.18,
        "{draft}"
    );
    let (status, invoice) = t
        .command(&t.admin, "sales_invoice.post", json!({ "id": draft["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{invoice}");
    assert_eq!(dec(&invoice["body"]["lines"][0]["tax_amount"]), 9.18);

    let report = f.report(&t).await;
    let levy = row(&report, "LEVY");
    assert_eq!(levy["unit"], "l", "{report}");
    assert_eq!(dec(&levy["collected"]), 1.8);
    assert_eq!(dec(&levy["collected_quantity"]), 18.0);
    assert_eq!(dec(&levy["paid"]), 2.4);
    assert_eq!(dec(&levy["paid_quantity"]), 24.0);
    let vat = row(&report, "VAT10");
    assert_eq!(dec(&vat["collected"]), 7.38);
    assert_eq!(dec(&vat["collected_base"]), 73.8);
    assert!(vat["collected_quantity"].is_null(), "{report}");

    // Reversed, the quantity goes back too.
    let (status, reversed) = t
        .command(
            &t.admin,
            "sales_invoice.reverse",
            json!({ "id": invoice["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reversed}");
    let report = f.report(&t).await;
    let levy = row(&report, "LEVY");
    assert_eq!(dec(&levy["collected"]), 0.0);
    assert_eq!(dec(&levy["collected_quantity"]), 0.0, "{report}");
    t.stop().await;
}

#[tokio::test]
async fn a_levy_needs_a_way_to_the_levy_unit() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // An item with no litre among its units.
    let jar = t
        .create(
            "item",
            json!({ "code": "JAR", "name": "Jar", "uom": "jar" }),
        )
        .await;
    let order = f
        .done(
            &t,
            "purchase_order",
            "purchase_order.approve",
            json!({
                "vendor_id": f.vendor,
                "lines": [{ "item_id": jar, "warehouse_id": f.warehouse, "qty": "5", "unit_price": "1" }],
            }),
        )
        .await;
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        &t,
        "purchase_receipt",
        "purchase_receipt.post",
        json!({ "purchase_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "5" }] }),
    )
    .await;
    let (status, draft) = f
        .create(
            &t,
            "vendor_invoice",
            json!({
                "purchase_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "5", "unit_price": "1", "tax_code_id": f.levy }],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, body) = t
        .command(
            &t.admin,
            "vendor_invoice.post",
            json!({ "id": draft["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["line"], 1, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no such unit"),
        "{body}"
    );

    // A per-unit code says its unit, amount and currency, and has no rate.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/tax_code",
            json!({ "code": "BAD", "name": "Bad", "rate": "5", "basis": "per_unit",
                    "unit": "l", "unit_amount": "1", "unit_currency": "USD" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn an_exempt_line_is_charged_no_levy() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.buy(&t, "24", &f.vat).await;
    // An exempt line carries an exempt code, as it would from the customer's
    // tax rule or exemption certificate: no levy, whatever its quantity.
    let exempt = t
        .create(
            "tax_code",
            json!({ "code": "EXEMPT", "name": "Exempt", "rate": "0" }),
        )
        .await;
    let order = f.order(&t, &f.item, "1", "case", "24").await;
    let line = &order["body"]["lines"][0]["id"];
    let account: String = sqlx::query_scalar(
        "SELECT collected_account_id::text FROM tax_settings WHERE tax_code_id = $1::uuid",
    )
    .bind(&f.levy)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    t.create(
        "tax_settings",
        json!({ "company_id": f.c.id, "tax_code_id": exempt,
                "collected_account_id": account, "paid_account_id": account }),
    )
    .await;
    let invoice = f
        .done(
            &t,
            "sales_invoice",
            "sales_invoice.post",
            json!({
                "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "1", "unit_price": "24", "tax_code_id": exempt }],
            }),
        )
        .await;
    assert_eq!(dec(&invoice["body"]["lines"][0]["tax_amount"]), 0.0);
    let report = f.report(&t).await;
    assert!(
        report["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["code"] != "LEVY"),
        "{report}"
    );
    t.stop().await;
}

/// The balance of an account in the trial balance, by code.
async fn balance(t: &TestApp, f: &Fixture, code: &str) -> f64 {
    let (status, tb) = t
        .command(
            &t.admin,
            "gl.trial_balance",
            json!({ "company_id": f.c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tb}");
    tb["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["code"] == code)
        .map(|r| dec(&r["balance"]))
        .unwrap_or(0.0)
}

#[tokio::test]
async fn a_levy_in_the_accounting_currency_balances_on_a_foreign_invoice() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.buy(&t, "48", &f.vat).await;
    t.create(
        "exchange_rate",
        json!({ "from_currency": "GBP", "to_currency": "USD", "rate_date": "2026-03-01",
                "rate": "1.3" }),
    )
    .await;
    let order = f
        .done(
            &t,
            "sales_order",
            "sales_order.approve",
            json!({
                "customer_id": f.customer, "currency": "GBP",
                "lines": [{ "item_id": f.item, "warehouse_id": f.warehouse, "qty": "3",
                            "uom": "case", "unit_price": "24" }],
            }),
        )
        .await;
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        &t,
        "sales_delivery",
        "sales_delivery.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "3" }] }),
    )
    .await;
    // 18 litres at 0.10 USD: 1.80 USD, charged as 1.38 GBP. At 1.3 that is
    // worth 1.79 USD, which the levy account and the receivable both take.
    let invoice = f
        .done(
            &t,
            "sales_invoice",
            "sales_invoice.post",
            json!({
                "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "3", "unit_price": "24", "tax_code_id": f.levy }],
            }),
        )
        .await;
    assert_eq!(dec(&invoice["body"]["lines"][0]["tax_amount"]), 1.38);
    assert_eq!(balance(&t, &f, "2300").await, -1.79);
    assert_eq!(balance(&t, &f, "1200").await, 95.39);
    let levy = row(&f.report(&t).await, "LEVY").clone();
    assert_eq!(dec(&levy["collected"]), 1.79, "{levy}");
    assert_eq!(dec(&levy["collected_quantity"]), 18.0);
    t.stop().await;
}

#[tokio::test]
async fn a_credit_of_price_only_takes_back_no_levy() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.buy(&t, "48", &f.vat).await;
    let order = f.order(&t, &f.item, "3", "case", "24").await;
    let line = &order["body"]["lines"][0]["id"];
    let invoice = f
        .done(
            &t,
            "sales_invoice",
            "sales_invoice.post",
            json!({
                "sales_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "3", "unit_price": "24", "tax_code_id": f.levy }],
            }),
        )
        .await;
    let invoice_line = &invoice["body"]["lines"][0]["id"];
    t.create(
        "policy_rule",
        json!({ "company_id": f.c.id, "point": "sales_credit_note.without_return",
                "effect": "allow", "condition": null }),
    )
    .await;
    // 1.00 off two of the cases, nothing back: the levy stays.
    let (status, draft) = f
        .create(
            &t,
            "sales_credit_note",
            json!({ "sales_invoice_id": invoice["id"],
                    "lines": [{ "invoice_line_id": invoice_line, "qty": "2", "unit_price": "1" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(
        dec(&draft["body"]["lines"][0]["tax_amount"]),
        0.0,
        "{draft}"
    );
    let (status, credit) = t
        .command(
            &t.admin,
            "sales_credit_note.post",
            json!({ "id": draft["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{credit}");
    assert_eq!(dec(&credit["body"]["lines"][0]["tax_amount"]), 0.0);
    let levy = row(&f.report(&t).await, "LEVY").clone();
    assert_eq!(dec(&levy["collected"]), 1.8, "{levy}");
    assert_eq!(dec(&levy["collected_quantity"]), 18.0, "{levy}");

    // One case comes back and is credited: its 6 litres and 0.60 go back.
    f.done(
        &t,
        "sales_return",
        "sales_return.post",
        json!({ "sales_order_id": order["id"], "lines": [{ "order_line_id": line, "qty": "1" }] }),
    )
    .await;
    let credit = f
        .done(
            &t,
            "sales_credit_note",
            "sales_credit_note.post",
            json!({ "sales_invoice_id": invoice["id"],
                    "lines": [{ "invoice_line_id": invoice_line, "qty": "1", "unit_price": "23" }] }),
        )
        .await;
    assert_eq!(dec(&credit["body"]["lines"][0]["tax_amount"]), 0.6);
    let levy = row(&f.report(&t).await, "LEVY").clone();
    assert_eq!(dec(&levy["collected"]), 1.2, "{levy}");
    assert_eq!(dec(&levy["collected_quantity"]), 12.0, "{levy}");
    t.stop().await;
}

#[tokio::test]
async fn a_levy_charged_at_nothing_records_no_quantity() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.buy(&t, "24", &f.vat).await;
    let free = t
        .create(
            "tax_code",
            json!({ "code": "FREE", "name": "Levy at nothing", "rate": "0", "basis": "per_unit",
                    "unit": "l", "unit_amount": "0", "unit_currency": "USD" }),
        )
        .await;
    let account: String = sqlx::query_scalar(
        "SELECT collected_account_id::text FROM tax_settings WHERE tax_code_id = $1::uuid",
    )
    .bind(&f.levy)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    t.create(
        "tax_settings",
        json!({ "company_id": f.c.id, "tax_code_id": free,
                "collected_account_id": account, "paid_account_id": account }),
    )
    .await;
    let order = f.order(&t, &f.item, "1", "case", "24").await;
    let line = &order["body"]["lines"][0]["id"];
    f.done(
        &t,
        "sales_invoice",
        "sales_invoice.post",
        json!({
            "sales_order_id": order["id"],
            "lines": [{ "order_line_id": line, "qty": "1", "unit_price": "24", "tax_code_id": free }],
        }),
    )
    .await;
    let report = f.report(&t).await;
    let free = row(&report, "FREE");
    assert_eq!(dec(&free["collected"]), 0.0, "{report}");
    assert!(free["collected_quantity"].is_null(), "{report}");
    t.stop().await;
}

#[tokio::test]
async fn a_credit_without_an_invoice_shows_its_levy_before_it_is_posted() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // 10 litres back at 0.10.
    let (status, draft) = f
        .create(
            &t,
            "sales_credit",
            json!({ "customer_id": f.customer,
                    "lines": [{ "account_id": f.c.revenue, "qty": "10", "unit_price": "2",
                                "tax_code_id": f.levy }] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(dec(&draft["summary"]["total_tax"]), 1.0, "{draft}");
    t.stop().await;
}
