//! Cost objects: dimension values with a life (start, end, close), dated
//! dimension rules and requirements, a cost object per line of stock
//! documents carried into the stock ledger and the general ledger, and the
//! cost-object report with its drill-down.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

struct Fixture {
    c: Company,
    expense: String,
    inventory: String,
    job: String,
    alpha: String,
    beta: String,
    item: String,
    main: String,
    yard: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("ACME", "USD").await;
    let account = |code: &'static str, kind: &'static str| {
        let company = c.id.clone();
        async move {
            t.create(
                "account",
                json!({ "company_id": company, "code": code, "name": code, "account_type": kind }),
            )
            .await
        }
    };
    let expense = account("6000", "expense").await;
    let inventory = account("1300", "asset").await;
    t.inventory_rule(&c.id, &inventory).await;
    let job = t
        .create(
            "dimension",
            json!({ "company_id": c.id, "code": "JOB", "name": "Job" }),
        )
        .await;
    let alpha = t
        .create(
            "dimension_value",
            json!({ "company_id": c.id, "dimension_id": job, "code": "ALPHA", "name": "Alpha",
                    "start_date": "2026-02-01" }),
        )
        .await;
    let beta = t
        .create(
            "dimension_value",
            json!({ "company_id": c.id, "dimension_id": job, "code": "BETA", "name": "Beta" }),
        )
        .await;
    let item = t
        .create("item", json!({ "code": "PART", "name": "Part" }))
        .await;
    let warehouse = |code: &'static str| {
        let company = c.id.clone();
        async move {
            t.create(
                "warehouse",
                json!({ "company_id": company, "code": code, "name": code }),
            )
            .await
        }
    };
    let main = warehouse("MAIN").await;
    let yard = warehouse("YARD").await;
    Fixture {
        c,
        expense,
        inventory,
        job,
        alpha,
        beta,
        item,
        main,
        yard,
    }
}

impl Fixture {
    async fn journal_as(
        &self,
        t: &TestApp,
        token: &str,
        date: &str,
        lines: Value,
    ) -> (StatusCode, Value) {
        let (status, draft) = t
            .post(
                token,
                "/api/documents/journal_entry",
                json!({ "company_id": self.c.id, "doc_date": date, "body": { "lines": lines } }),
            )
            .await;
        if status != StatusCode::CREATED {
            return (status, draft);
        }
        t.command(token, "journal_entry.post", json!({ "id": id(&draft) }))
            .await
    }

    /// Expense 10 against cash on `date`, with these values on the expense.
    async fn journal(&self, t: &TestApp, date: &str, values: Value) -> (StatusCode, Value) {
        self.journal_as(
            t,
            &t.admin,
            date,
            json!([{ "account_id": self.expense, "debit": "10", "dimension_value_ids": values },
                   { "account_id": self.c.cash, "credit": "10" }]),
        )
        .await
    }

    async fn adjustment(&self, t: &TestApp, lines: Value) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/stock_adjustment",
                json!({ "company_id": self.c.id, "doc_date": "2026-03-15", "body": {
                    "offset_account_id": self.expense, "lines": lines,
                }}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, doc) = t
            .command(
                &t.admin,
                "stock_adjustment.post",
                json!({ "id": id(&draft) }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{doc}");
        doc
    }

    async fn report(&self, t: &TestApp, input: Value) -> Value {
        let mut input = input;
        input["company_id"] = json!(self.c.id);
        input["dimension_id"] = json!(self.job);
        let (status, body) = t.command(&t.admin, "gl.cost_objects", input).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

fn dims(doc: &Value) -> Vec<Value> {
    doc["postings"][0]["entries"]["gl"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["dimensions"].clone())
        .collect()
}

fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

/// The row of a cost object in the report.
fn object<'a>(report: &'a Value, code: &str) -> &'a Value {
    report["cost_objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["code"] == code)
        .unwrap()
}

fn account_amount(object: &Value, account_id: &str) -> f64 {
    object["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["account_id"] == account_id)
        .map_or(0.0, |a| dec(&a["amount"]))
}

#[tokio::test]
async fn dimension_rules_hold_between_their_dates_and_do_not_overlap() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // The expense account belongs to ALPHA up to March, to BETA from April.
    let rule = |value: String, from: Option<&'static str>, to: Option<&'static str>| {
        let (company, expense) = (f.c.id.clone(), f.expense.clone());
        let t = &t;
        async move {
            t.post(
                &t.admin,
                "/api/entities/dimension_rule",
                json!({ "company_id": company, "scope_type": "account", "scope_id": expense,
                        "value_id": value, "valid_from": from, "valid_to": to }),
            )
            .await
        }
    };
    let (status, body) = rule(f.alpha.clone(), None, Some("2026-03-31")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = rule(f.beta.clone(), Some("2026-04-01"), None).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // One that overlaps either is refused.
    let (status, body) = rule(f.beta.clone(), Some("2026-03-15"), Some("2026-03-20")).await;
    assert_ne!(status, StatusCode::CREATED, "{body}");

    let (status, march) = f.journal(&t, "2026-03-15", json!([])).await;
    assert_eq!(status, StatusCode::OK, "{march}");
    assert_eq!(dims(&march)[0], json!("JOB:ALPHA"));
    let (status, april) = f.journal(&t, "2026-04-15", json!([])).await;
    assert_eq!(status, StatusCode::OK, "{april}");
    assert_eq!(dims(&april)[0], json!("JOB:BETA"));
    // A stated value still beats the rule.
    let (status, stated) = f.journal(&t, "2026-04-16", json!([f.alpha.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{stated}");
    assert_eq!(dims(&stated)[0], json!("JOB:ALPHA"));
    t.stop().await;
}

#[tokio::test]
async fn accounts_require_or_refuse_dimensions_from_a_date() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // From April every expense needs a job; cash never takes one.
    t.create(
        "dimension_requirement",
        json!({ "company_id": f.c.id, "dimension_id": f.job, "account_type": "expense",
                "requirement": "required", "valid_from": "2026-04-01" }),
    )
    .await;
    t.create(
        "dimension_requirement",
        json!({ "company_id": f.c.id, "dimension_id": f.job, "account_id": f.c.cash,
                "requirement": "refused" }),
    )
    .await;
    // Before April: no job is fine.
    let (status, body) = f.journal(&t, "2026-03-15", json!([])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // From April: refused without, accepted with.
    let (status, body) = f.journal(&t, "2026-04-15", json!([])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        message(&body).contains("account 6000 needs a value of the dimension JOB"),
        "{body}"
    );
    let (status, body) = f.journal(&t, "2026-04-15", json!([f.beta.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Cash refuses one.
    let (status, body) = f
        .journal_as(
            &t,
            &t.admin,
            "2026-04-15",
            json!([{ "account_id": f.expense, "debit": "10", "dimension_value_ids": [f.beta] },
                   { "account_id": f.c.cash, "credit": "10", "dimension_value_ids": [f.beta] }]),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("takes no value of the dimension JOB"));
    // The account's own rule lifts its type's.
    t.create(
        "dimension_requirement",
        json!({ "company_id": f.c.id, "dimension_id": f.job, "account_id": f.expense,
                "requirement": "allowed" }),
    )
    .await;
    let (status, body) = f.journal(&t, "2026-04-15", json!([])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Two requirements of one account and dimension cannot overlap.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/dimension_requirement",
            json!({ "company_id": f.c.id, "dimension_id": f.job, "account_id": f.expense,
                    "requirement": "required", "valid_from": "2026-06-01" }),
        )
        .await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn postings_outside_a_cost_objects_life_are_refused_allowed_or_approved() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // ALPHA starts on 1 February.
    let (status, body) = f.journal(&t, "2026-01-15", json!([f.alpha.clone()])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        message(&body).contains("JOB:ALPHA starts on 2026-02-01"),
        "{body}"
    );
    let (status, body) = f.journal(&t, "2026-03-15", json!([f.alpha.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Closed on 20 March: later postings are refused, that day's are not.
    let (status, closed) = t
        .command(
            &t.admin,
            "dimension_value.close",
            json!({ "id": f.alpha, "closed_on": "2026-03-20" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["status"], "closed");
    let (status, body) = f.journal(&t, "2026-03-25", json!([f.alpha.clone()])).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        message(&body).contains("was closed on 2026-03-20"),
        "{body}"
    );
    let (status, body) = f.journal(&t, "2026-03-20", json!([f.alpha.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // It cannot close before it starts, and the status is not set by hand.
    let (status, _) = t
        .command(
            &t.admin,
            "dimension_value.close",
            json!({ "id": f.alpha, "closed_on": "2026-01-01" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Late costs within five days need a controller's approval.
    t.create(
        "policy_rule",
        json!({ "company_id": f.c.id, "point": "gl.dimension_value_dates", "effect": "approve",
                "condition": "facts.reason == 'closed' && facts.days_outside <= 5",
                "approver_permission": "dimension_value:close", "approvals_needed": 1,
                "priority": 10 }),
    )
    .await;
    let clerk = t
        .user_with_role(
            "clerk@example.com",
            &[
                "journal_entry:create",
                "journal_entry:read",
                "journal_entry:post",
                "account:read",
            ],
            &f.c.id,
        )
        .await;
    let controller = t
        .user_with_role(
            "controller@example.com",
            &[
                "dimension_value:close",
                "dimension_value:read",
                "approval:read",
            ],
            &f.c.id,
        )
        .await;
    let lines = json!([{ "account_id": f.expense, "debit": "10", "dimension_value_ids": [f.alpha] },
                       { "account_id": f.c.cash, "credit": "10" }]);
    let (status, body) = f.journal_as(&t, &clerk, "2026-03-23", lines.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        body["approval_request"]["point"],
        "gl.dimension_value_dates"
    );
    let request = body["approval_request"]["id"].as_str().unwrap().to_owned();
    let (status, body) = t
        .command(&controller, "approval.approve", json!({ "id": request }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let posted = t
        .count(&format!(
            "SELECT count(*) FROM gl_entry g JOIN dimension_set_value v ON v.set_id = g.dimension_set_id
             WHERE v.value_id = '{}' AND g.posting_date = '2026-03-23'",
            f.alpha
        ))
        .await;
    assert_eq!(posted, 1);
    // Beyond five days: still refused.
    let (status, body) = f.journal_as(&t, &clerk, "2026-03-30", lines).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Reopened: open again within its dates.
    let (status, body) = t
        .command(&t.admin, "dimension_value.reopen", json!({ "id": f.alpha }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = f.journal(&t, "2026-03-30", json!([f.alpha.clone()])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn stock_documents_carry_a_cost_object_into_both_ledgers_and_the_report() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // 10 in at 3.00, then 4 issued to ALPHA.
    f.adjustment(
        &t,
        json!([{ "item_id": f.item, "warehouse_id": f.main, "qty": "10", "unit_cost": "3" }]),
    )
    .await;
    let issue = f
        .adjustment(
            &t,
            json!([{ "item_id": f.item, "warehouse_id": f.main, "qty": "-4",
                     "cost_object_id": f.alpha }]),
        )
        .await;
    assert_eq!(
        issue["body"]["lines"][0]["cost_object_id"],
        f.alpha.as_str()
    );
    assert_eq!(dims(&issue), vec![json!("JOB:ALPHA"), json!("JOB:ALPHA")]);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_entry WHERE cost_object_id = '{}'",
            f.alpha
        ))
        .await,
        1
    );
    // A value of another company or an unknown one is refused on the line.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/documents/stock_adjustment",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-15", "body": {
                "offset_account_id": f.expense,
                "lines": [{ "item_id": f.item, "warehouse_id": f.main, "qty": "-1",
                            "cost_object_id": f.c.cash }],
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // 2 transferred to the yard for BETA: only the arriving side is BETA's.
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/stock_transfer",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-16", "body": {
                "from_warehouse_id": f.main, "to_warehouse_id": f.yard,
                "lines": [{ "item_id": f.item, "qty": "2", "cost_object_id": f.beta }],
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, transfer) = t
        .command(&t.admin, "stock_transfer.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{transfer}");
    assert_eq!(dims(&transfer), vec![json!("JOB:BETA"), Value::Null]);

    let report = f
        .report(&t, json!({ "from": "2026-03-01", "to": "2026-03-31" }))
        .await;
    let alpha = object(&report, "ALPHA");
    assert_eq!(account_amount(alpha, &f.expense), 12.0);
    assert_eq!(account_amount(alpha, &f.inventory), -12.0);
    assert_eq!(dec(&alpha["cost"]), 12.0);
    assert_eq!(dec(&alpha["stock"][0]["qty_out"]), 4.0);
    assert_eq!(dec(&alpha["stock"][0]["value"]), -12.0);
    let beta = object(&report, "BETA");
    assert_eq!(account_amount(beta, &f.inventory), 6.0);
    assert_eq!(dec(&beta["cost"]), 0.0);
    assert_eq!(dec(&beta["stock"][0]["qty_in"]), 2.0);
    // Only open ones, only some.
    let report = f
        .report(&t, json!({ "value_ids": [f.beta], "status": "open" }))
        .await;
    assert_eq!(report["cost_objects"].as_array().unwrap().len(), 1);

    // The drill-down names the documents.
    let (status, entries) = t
        .command(
            &t.admin,
            "gl.cost_object_entries",
            json!({ "value_id": f.alpha, "account_id": f.expense }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{entries}");
    assert_eq!(entries["entries"].as_array().unwrap().len(), 1);
    assert_eq!(entries["entries"][0]["doc_type"], "stock_adjustment");
    assert_eq!(entries["entries"][0]["document_id"], issue["id"]);
    let (_, entries) = t
        .command(
            &t.admin,
            "gl.cost_object_entries",
            json!({ "value_id": f.alpha }),
        )
        .await;
    assert_eq!(entries["entries"].as_array().unwrap().len(), 2);
    assert_eq!(entries["stock"].as_array().unwrap().len(), 1);

    // Reversing the issue takes it back from ALPHA in both ledgers.
    let (status, body) = t
        .command(
            &t.admin,
            "stock_adjustment.reverse",
            json!({ "id": issue["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let report = f.report(&t, json!({})).await;
    let alpha = object(&report, "ALPHA");
    assert_eq!(dec(&alpha["cost"]), 0.0);
    assert_eq!(dec(&alpha["stock"][0]["qty"]), 0.0);
    assert_eq!(dec(&alpha["stock"][0]["qty_in"]), 4.0);
    t.stop().await;
}

#[tokio::test]
async fn a_production_order_runs_for_a_cost_object() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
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
        json!({ "bom_id": bom, "item_id": f.item, "qty": "2" }),
    )
    .await;
    f.adjustment(
        &t,
        json!([{ "item_id": f.item, "warehouse_id": f.main, "qty": "10", "unit_cost": "3" }]),
    )
    .await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/production_order",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-15", "body": {
                "bom_id": bom, "qty": "1", "warehouse_id": f.main, "cost_object_id": f.beta,
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["body"]["cost_object_id"], f.beta.as_str());
    for step in ["release", "complete"] {
        let (status, body) = t
            .command(
                &t.admin,
                &format!("production_order.{step}"),
                json!({ "id": id(&draft) }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // Components out and the product in, both for BETA.
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_entry WHERE cost_object_id = '{}'",
            f.beta
        ))
        .await,
        2
    );
    let report = f.report(&t, json!({})).await;
    let beta = object(&report, "BETA");
    let stock = beta["stock"].as_array().unwrap();
    assert_eq!(stock.len(), 2, "{beta}");
    t.stop().await;
}

#[tokio::test]
async fn goods_received_for_a_cost_object_carry_it_on_their_stock_value() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let mut accounts = vec![];
    for (code, kind) in [
        ("2000", "liability"),
        ("2100", "liability"),
        ("5200", "expense"),
    ] {
        accounts.push(
            t.create(
                "account",
                json!({ "company_id": f.c.id, "code": code, "name": code, "account_type": kind }),
            )
            .await,
        );
    }
    t.create(
        "purchasing_settings",
        json!({ "company_id": f.c.id, "grni_account_id": accounts[1],
                "payable_account_id": accounts[0], "price_variance_account_id": accounts[2] }),
    )
    .await;
    let vendor = t
        .create("vendor", json!({ "code": "V001", "name": "Parts Inc" }))
        .await;
    let (status, order) = t
        .post(
            &t.admin,
            "/api/documents/purchase_order",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-10", "body": {
                "vendor_id": vendor,
                "lines": [{ "item_id": f.item, "warehouse_id": f.main, "qty": "5", "unit_price": "4.00" }],
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    let (status, order) = t
        .command(
            &t.admin,
            "purchase_order.approve",
            json!({ "id": order["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{order}");
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/purchase_receipt",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-12", "body": {
                "purchase_order_id": order["id"],
                "lines": [{ "order_line_id": order["body"]["lines"][0]["id"], "qty": "5",
                            "cost_object_id": f.alpha }],
            }}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, receipt) = t
        .command(
            &t.admin,
            "purchase_receipt.post",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{receipt}");
    // Inventory is ALPHA's; what is owed to the vendor is not.
    let gl = receipt["postings"][0]["entries"]["gl"].as_array().unwrap();
    for entry in gl {
        let expected = if entry["account_id"] == f.inventory.as_str() {
            json!("JOB:ALPHA")
        } else {
            Value::Null
        };
        assert_eq!(entry["dimensions"], expected, "{entry}");
    }
    let report = f.report(&t, json!({})).await;
    let alpha = object(&report, "ALPHA");
    assert_eq!(account_amount(alpha, &f.inventory), 20.0);
    assert_eq!(dec(&alpha["stock"][0]["qty_in"]), 5.0);

    // Two go back: they leave ALPHA's stock value, in both ledgers.
    let line = order["body"]["lines"][0]["id"].clone();
    let post = |doc_type: &'static str, date: &'static str, body: Value| {
        let t = &t;
        let company = f.c.id.clone();
        async move {
            let (status, draft) = t
                .post(
                    &t.admin,
                    &format!("/api/documents/{doc_type}"),
                    json!({ "company_id": company, "doc_date": date, "body": body }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{draft}");
            let (status, doc) = t
                .command(
                    &t.admin,
                    &format!("{doc_type}.post"),
                    json!({ "id": id(&draft) }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{doc}");
            doc
        }
    };
    let returned = post(
        "purchase_return",
        "2026-03-13",
        json!({ "purchase_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "2" }] }),
    )
    .await;
    let gl = returned["postings"][0]["entries"]["gl"].as_array().unwrap();
    let inventory = gl
        .iter()
        .find(|e| e["account_id"] == f.inventory.as_str())
        .unwrap();
    assert_eq!(inventory["dimensions"], json!("JOB:ALPHA"), "{returned}");
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_entry WHERE cost_object_id = '{}' AND qty < 0",
            f.alpha
        ))
        .await,
        1
    );

    // The other three are invoiced at 4.50: the price variance of 1.50 is
    // ALPHA's too.
    let invoice = post(
        "vendor_invoice",
        "2026-03-14",
        json!({ "purchase_order_id": order["id"],
                "lines": [{ "order_line_id": line, "qty": "3", "unit_price": "4.50" }] }),
    )
    .await;
    let gl = invoice["postings"][0]["entries"]["gl"].as_array().unwrap();
    let variance = gl
        .iter()
        .find(|e| e["account_id"] == accounts[2].as_str())
        .unwrap_or_else(|| panic!("no variance: {invoice}"));
    assert_eq!(variance["dimensions"], json!("JOB:ALPHA"), "{invoice}");
    let report = f.report(&t, json!({})).await;
    let alpha = object(&report, "ALPHA");
    assert_eq!(account_amount(alpha, &f.inventory), 12.0);
    assert_eq!(account_amount(alpha, &accounts[2]), 1.5);
    t.stop().await;
}

#[tokio::test]
async fn closing_a_value_ends_the_rules_that_default_to_it() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // The expense account defaults to ALPHA, with no end.
    let rule = t
        .create(
            "dimension_rule",
            json!({ "company_id": f.c.id, "scope_type": "account", "scope_id": f.expense,
                    "value_id": f.alpha }),
        )
        .await;
    let (status, body) = f.journal(&t, "2026-03-15", json!([])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(dims(&body)[0], json!("JOB:ALPHA"));

    let (status, closed) = t
        .command(
            &t.admin,
            "dimension_value.close",
            json!({ "id": f.alpha, "closed_on": "2026-03-20" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["rules_ended"], json!([rule]), "{closed}");
    // Later postings to the account no longer take ALPHA, and are not
    // refused for it; those up to the close still take it.
    let (status, body) = f.journal(&t, "2026-03-25", json!([])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(dims(&body)[0], Value::Null, "{body}");
    let (status, body) = f.journal(&t, "2026-03-20", json!([])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(dims(&body)[0], json!("JOB:ALPHA"));
    t.stop().await;
}
