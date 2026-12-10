//! Review 10: holes in commission runs.

mod common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

struct Shop {
    company: String,
    warehouse: Value,
    bank: Value,
    item: String,
    vendor: String,
    #[allow(dead_code)]
    anna: String,
    first: String,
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
        let vendor = t
            .create("vendor", json!({ "code": "PARTS", "name": "Parts Supply" }))
            .await;
        let anna = t
            .create("sales_rep", json!({ "code": "ANNA", "name": "Anna" }))
            .await;
        let first = t
            .create(
                "customer",
                json!({ "code": "FIRST", "name": "First Co", "salesperson_id": anna }),
            )
            .await;
        let expense = t
            .create(
                "account",
                json!({ "company_id": company, "code": "6900", "name": "Commissions",
                        "account_type": "expense" }),
            )
            .await;
        let payable = t
            .create(
                "account",
                json!({ "company_id": company, "code": "2150", "name": "Commissions payable",
                        "account_type": "liability" }),
            )
            .await;
        t.create(
            "commission_settings",
            json!({ "company_id": company, "expense_account_id": expense,
                    "payable_account_id": payable }),
        )
        .await;
        let s = Shop {
            company,
            warehouse: created["warehouse_id"].clone(),
            bank: created["roles"]["bank"]["id"].clone(),
            item,
            vendor,
            anna,
            first,
        };
        s.buy(t, "2026-01-02", "5.00").await;
        s
    }

    async fn plan(&self, t: &TestApp, code: &str, extra: Value, tiers: &[(&str, &str)]) -> String {
        let mut body = json!({ "company_id": self.company, "code": code, "name": code });
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        let plan = t.create("commission_plan", body).await;
        for (from, percent) in tiers {
            t.create(
                "commission_tier",
                json!({ "plan_id": plan, "from_amount": from, "percent": percent }),
            )
            .await;
        }
        plan
    }

    async fn buy(&self, t: &TestApp, date: &str, price: &str) {
        let (status, order) = t
            .post(
                &t.admin,
                "/api/documents/purchase_order",
                json!({ "company_id": self.company, "doc_date": date, "body": {
                    "vendor_id": self.vendor, "lines": [{ "item_id": self.item,
                    "warehouse_id": self.warehouse, "qty": "100", "unit_price": price }] } }),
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
    }

    async fn sell(&self, t: &TestApp, qty: &str, price: &str, date: &str) -> (Value, Value) {
        let (status, order) = t
            .post(
                &t.admin,
                "/api/documents/sales_order",
                json!({ "company_id": self.company, "doc_date": date, "body": {
                    "customer_id": self.first, "lines": [{ "item_id": self.item,
                    "warehouse_id": self.warehouse, "qty": qty, "unit_price": price }] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{order}");
        let order = run(t, "sales_order.approve", json!({ "id": id(&order) })).await;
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

    async fn pay(&self, t: &TestApp, invoice: &Value, date: &str) -> Value {
        let item = invoice["postings"][0]["entries"]["open_items"][0]["id"].clone();
        let payment = run(
            t,
            "payment.draft",
            json!({ "company_id": self.company, "open_item_ids": [item],
                    "bank_account_id": self.bank, "doc_date": date }),
        )
        .await;
        run(t, "payment.post", json!({ "id": payment["id"] })).await
    }

    async fn credit_all(&self, t: &TestApp, order: &Value, invoice: &Value, date: &str) -> Value {
        let back = run(
            t,
            "sales_order.return",
            json!({ "id": id(order), "doc_date": date }),
        )
        .await;
        run(t, "sales_return.post", json!({ "id": id(&back) })).await;
        let credit = run(
            t,
            "sales_invoice.credit",
            json!({ "id": id(invoice), "doc_date": date }),
        )
        .await;
        run(t, "sales_credit_note.post", json!({ "id": id(&credit) })).await
    }

    async fn draft_run(&self, t: &TestApp, token: &str, from: &str, to: &str) -> Value {
        let (status, draft) = t
            .post(
                token,
                "/api/documents/commission_run",
                json!({ "company_id": self.company, "doc_date": to,
                        "body": { "from_date": from, "to_date": to } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        draft
    }

    async fn proposed(&self, t: &TestApp, from: &str, to: &str) -> Value {
        let draft = self.draft_run(t, &t.admin, from, to).await;
        run(t, "commission_run.propose", json!({ "id": id(&draft) })).await
    }

    async fn posted(&self, t: &TestApp, from: &str, to: &str) -> Value {
        let run_ = self.proposed(t, from, to).await;
        run(t, "commission_run.post", json!({ "id": id(&run_) })).await
    }
}

fn total(run: &Value) -> f64 {
    dec(&run["summary"]["total"])
}

/// ARCHITECTURE: "a sale invoiced before a period was run and posted late
/// is in the next run". A run only reads postings dated in its own range,
/// so a sale dated in an already-run period is never earned.
#[tokio::test]
async fn a_sale_posted_late_into_a_run_period_is_earned_in_the_next_run() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.plan(&t, "ALL", json!({}), &[("0", "10")]).await;
    s.sell(&t, "1", "100.00", "2026-03-10").await;
    let march = s.posted(&t, "2026-03-01", "2026-03-31").await;
    let march_total = total(&march);
    // Posted after March was run, dated in March.
    s.sell(&t, "1", "50.00", "2026-03-25").await;
    let april = s.proposed(&t, "2026-04-01", "2026-04-30").await;
    let april_total = total(&april);
    let report = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    let (ok, text) = (report.ok, report.text());
    t.stop().await;
    assert!(ok, "{text}");
    assert!((march_total - 10.0).abs() < 0.005, "{march}");
    assert!(
        (april_total - 5.0).abs() < 0.005,
        "the late sale earns nothing in the next run: {april}"
    );
}

/// An invoice reversed after its period was run is reversed on its own
/// date by default: the claw-back lands in the run period and no later
/// run takes it back. The salesperson keeps commission on a cancelled sale.
#[tokio::test]
async fn an_invoice_reversed_after_its_run_is_taken_back_in_the_next_run() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.plan(&t, "ALL", json!({}), &[("0", "10")]).await;
    let (_, invoice) = s.sell(&t, "1", "100.00", "2026-03-10").await;
    let march = s.posted(&t, "2026-03-01", "2026-03-31").await;
    let march_total = total(&march);
    run(&t, "sales_invoice.reverse", json!({ "id": id(&invoice) })).await;
    let april = s.proposed(&t, "2026-04-01", "2026-04-30").await;
    let april_total = total(&april);
    t.stop().await;
    assert!((march_total - 10.0).abs() < 0.005, "{march}");
    assert!(
        (april_total + 10.0).abs() < 0.005,
        "the reversal is never taken back: {april}"
    );
}

/// The company moves from a plan on invoicing to a plan on payment. An
/// invoice of March earned when posted; paid in April it earns again.
#[tokio::test]
async fn an_invoice_earns_once_when_the_plan_moves_from_invoicing_to_payment() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.plan(
        &t,
        "OLD",
        json!({ "valid_to": "2026-03-31" }),
        &[("0", "10")],
    )
    .await;
    s.plan(
        &t,
        "NEW",
        json!({ "valid_from": "2026-04-01", "trigger": "payment" }),
        &[("0", "10")],
    )
    .await;
    let (_, invoice) = s.sell(&t, "1", "100.00", "2026-03-10").await;
    let march = s.posted(&t, "2026-03-01", "2026-03-31").await;
    let march_total = total(&march);
    s.pay(&t, &invoice, "2026-04-05").await;
    let april = s.proposed(&t, "2026-04-01", "2026-04-30").await;
    let april_total = total(&april);
    t.stop().await;
    assert!((march_total - 10.0).abs() < 0.005, "{march}");
    assert!(
        april_total.abs() < 0.005,
        "earned twice on one invoice (10 + {april_total}): {april}"
    );
}

/// A plan with a threshold: a sale below it earns nothing, but crediting
/// it takes back at the first tier's rate what was never paid.
#[tokio::test]
async fn a_credit_takes_back_no_more_than_its_sale_earned() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.plan(&t, "ALL", json!({}), &[("1000", "10")]).await;
    let (order, invoice) = s.sell(&t, "1", "400.00", "2026-03-10").await;
    let march = s.posted(&t, "2026-03-01", "2026-03-31").await;
    let march_total = total(&march);
    s.credit_all(&t, &order, &invoice, "2026-04-06").await;
    let april = s.proposed(&t, "2026-04-01", "2026-04-30").await;
    let april_total = total(&april);
    t.stop().await;
    assert!(march_total.abs() < 0.005, "{march}");
    assert!(
        april_total.abs() < 0.005,
        "takes back {april_total} of a sale that earned {march_total}: {april}"
    );
}

/// The proposal reads sales through the proposer's read rights: one who
/// may read invoices but not credit notes proposes, and posts, a run
/// without its claw-backs.
#[tokio::test]
async fn a_proposal_does_not_depend_on_what_the_proposer_may_read() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.plan(&t, "ALL", json!({}), &[("0", "10")]).await;
    let (order, invoice) = s.sell(&t, "1", "100.00", "2026-03-10").await;
    s.posted(&t, "2026-03-01", "2026-03-31").await;
    s.credit_all(&t, &order, &invoice, "2026-04-06").await;
    let clerk = t
        .user_with_role(
            "clerk@example.com",
            &[
                "commission_run:create",
                "commission_run:read",
                "commission_run:update",
                "commission_run:post",
                "sales_invoice:read",
            ],
            &s.company,
        )
        .await;
    let draft = s.draft_run(&t, &clerk, "2026-04-01", "2026-04-30").await;
    let (status, theirs) = t
        .command(&clerk, "commission_run.propose", json!({ "id": id(&draft) }))
        .await;
    let (post_status, posted) = t
        .command(&clerk, "commission_run.post", json!({ "id": id(&draft) }))
        .await;
    // What an administrator's run of the same range then finds: the
    // claw-back nobody held.
    let admins = s.proposed(&t, "2026-04-01", "2026-04-30").await;
    t.stop().await;
    assert_eq!(status, StatusCode::OK, "{theirs}");
    assert_eq!(post_status, StatusCode::OK, "{posted}");
    assert!(
        (total(&theirs) + 10.0).abs() < 0.005,
        "the clerk's run leaves the credit note out: {theirs}; an administrator's: {admins}"
    );
}

/// Two runs proposed over the same range, posted at once: one posts.
#[tokio::test]
async fn two_runs_posted_at_once_earn_once() {
    let t = TestApp::start().await;
    let s = Shop::new(&t).await;
    s.plan(&t, "ALL", json!({}), &[("0", "10")]).await;
    s.sell(&t, "1", "100.00", "2026-03-10").await;
    // Both proposed before either holds: the second proposal is made while
    // the first draft is cancelled, then the first is proposed again.
    let a = s.draft_run(&t, &t.admin, "2026-03-01", "2026-03-31").await;
    let b = s.draft_run(&t, &t.admin, "2026-03-01", "2026-03-31").await;
    let (pa, pb) = tokio::join!(
        t.command(&t.admin, "commission_run.propose", json!({ "id": id(&a) })),
        t.command(&t.admin, "commission_run.propose", json!({ "id": id(&b) })),
    );
    let both = total(&pa.1) + total(&pb.1);
    let (ra, rb) = tokio::join!(
        t.command(&t.admin, "commission_run.post", json!({ "id": id(&a) })),
        t.command(&t.admin, "commission_run.post", json!({ "id": id(&b) })),
    );
    let accrued: f64 = sqlx::query_scalar::<_, String>(
        "SELECT COALESCE(sum(c.commission), 0)::text FROM commission_run_line c
         JOIN document d ON d.id = c.document_id WHERE d.status = 'posted'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap()
    .parse()
    .unwrap();
    let report = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    let (ok, text) = (report.ok, report.text());
    t.stop().await;
    assert!(ok, "{text}");
    assert_eq!(pa.0, StatusCode::OK, "{}", pa.1);
    assert_eq!(pb.0, StatusCode::OK, "{}", pb.1);
    eprintln!("proposed together: {both}; posts: {} {}", ra.0, rb.0);
    assert!((accrued - 10.0).abs() < 0.005, "accrued {accrued}");
}
