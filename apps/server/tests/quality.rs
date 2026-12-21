//! Quality (#7): inspection plans, inspections opened when goods are
//! received and holding their lots through the stock status commands,
//! results, nonconformances and their dispositions (use as is, scrap,
//! return to vendor, rework), a first piece that holds its operation, and
//! a signature through a task.

use crate::common;
use crate::handling_units::{Plant, message, plant};

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn deliver(t: &TestApp) {
    erpcraft_kernel::outbox::deliver_batch(&t.kernel, 500)
        .await
        .unwrap();
}

async fn admin_id(t: &TestApp) -> String {
    let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind(common::ADMIN_EMAIL)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    id.to_string()
}

async fn list(t: &TestApp, entity: &str, query: &str) -> Vec<Value> {
    let (status, body) = t
        .get(&t.admin, &format!("/api/entities/{entity}?{query}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["items"].as_array().unwrap().clone()
}

async fn lot_status(t: &TestApp, company: &str, code: &str) -> String {
    let lots = list(t, "stock_lot", &format!("company_id={company}&code={code}")).await;
    lots[0]["status"].as_str().unwrap().to_owned()
}

/// A receipt plan for FLOUR: moisture within 12 +/- 1, two samples.
async fn receipt_plan(t: &TestApp, p: &Plant) -> String {
    ok(
        t,
        "quality.configure",
        json!({ "company_id": p.c, "run_as_id": admin_id(t).await }),
    )
    .await;
    let plan = t
        .create(
            "inspection_plan",
            json!({ "company_id": p.c, "code": "FLOUR-IN", "name": "Flour at receipt",
                    "item_id": p.flour, "stage": "receipt", "sample_size": 2 }),
        )
        .await;
    t.create(
        "inspection_characteristic",
        json!({ "plan_id": plan, "name": "moisture", "nominal": "12", "tolerance_minus": "1",
                "tolerance_plus": "1", "unit": "%", "method": "oven" }),
    )
    .await;
    plan
}

/// The inspection of a lot, opened by the subscriber.
async fn inspection_of(t: &TestApp, company: &str, code: &str) -> Value {
    let lots = list(t, "stock_lot", &format!("company_id={company}&code={code}")).await;
    let found = list(
        t,
        "inspection",
        &format!(
            "company_id={company}&lot_id={}",
            lots[0]["id"].as_str().unwrap()
        ),
    )
    .await;
    assert_eq!(found.len(), 1, "{found:?}");
    found[0].clone()
}

async fn characteristic(t: &TestApp, plan: &str) -> String {
    let found = list(t, "inspection_characteristic", &format!("plan_id={plan}")).await;
    id(&found[0])
}

#[tokio::test]
async fn an_inspected_receipt_is_held_until_it_is_used_as_is() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let plan = receipt_plan(&t, &p).await;
    let moisture = characteristic(&t, &plan).await;
    // A plan names an operation only for an operation.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/inspection_plan",
            json!({ "company_id": p.c, "code": "BAD", "name": "Bad", "item_id": p.flour,
                    "stage": "receipt", "operation_seq": 10 }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "20",
        json!([{ "lot": "L1", "qty": "20", "expiry_date": "2099-12-31" }]),
        None,
    )
    .await;
    // Bolts have no plan: nothing is opened for them.
    p.receive(&t, &p.bolt, &p.plant, "5", json!([]), None).await;
    deliver(&t).await;
    let inspection = inspection_of(&t, &p.c, "L1").await;
    assert_eq!(inspection["status"], "open");
    assert_eq!(inspection["stage"], "receipt");
    assert_eq!(inspection["held_lot"], true);
    assert_eq!(dec(&inspection["qty"]), 20.0);
    assert_eq!(lot_status(&t, &p.c, "L1").await, "hold");
    assert_eq!(
        list(&t, "inspection", &format!("company_id={}", p.c))
            .await
            .len(),
        1
    );
    // Delivering the events again opens nothing twice.
    ok(
        &t,
        "inspection.open_for",
        json!({ "doc_type": "purchase_receipt", "id": inspection["source_id"] }),
    )
    .await;
    assert_eq!(
        list(&t, "inspection", &format!("company_id={}", p.c))
            .await
            .len(),
        1
    );

    // The held lot cannot be delivered.
    let delivery = p
        .delivery(
            &t,
            &p.flour,
            &p.plant,
            "5",
            None,
            json!([{ "lot": "L1", "qty": "5" }]),
        )
        .await;
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("on hold"), "{body}");

    // Not complete before every sample is recorded.
    let i = id(&inspection);
    let done = ok(
        &t,
        "inspection.record",
        json!({ "id": i, "results": [
            { "characteristic_id": moisture, "sample_no": 1, "value": "12.5" }] }),
    )
    .await;
    assert_eq!(done["characteristics"][0]["recorded"], 1, "{done}");
    let (status, body) = t
        .command(&t.admin, "inspection.complete", json!({ "id": i }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(message(&body).contains("needs 2 samples"), "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "inspection.record",
            json!({ "id": i, "results": [
                { "characteristic_id": moisture, "sample_no": 3, "value": "12" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    ok(
        &t,
        "inspection.record",
        json!({ "id": i, "results": [
            { "characteristic_id": moisture, "sample_no": 2, "value": "14.2" }] }),
    )
    .await;

    // Too wet: it fails, a nonconformance holds the lot.
    let failed = ok(&t, "inspection.complete", json!({ "id": i })).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["characteristics"][0]["failed"], 1);
    let nc = failed["nonconformance_id"].as_str().unwrap().to_owned();
    assert_eq!(lot_status(&t, &p.c, "L1").await, "hold");
    let (status, _) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Used as is: closed, and the lot is released and goes.
    let (status, body) = t
        .command(
            &t.admin,
            "nonconformance.dispose",
            json!({ "id": nc, "kind": "use_as_is", "qty": "25", "reason": "dry it" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Nobody uses as is what they found nonconforming: the admin recorded
    // and completed the inspection.
    let (status, body) = t
        .command(
            &t.admin,
            "nonconformance.dispose",
            json!({ "id": nc, "kind": "use_as_is", "reason": "within the customer's spec" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // A person's own hold and the nonconformance's are independent.
    let lot = id(&list(&t, "stock_lot", &format!("company_id={}&code=L1", p.c)).await[0]);
    let manual = ok(
        &t,
        "stock_lot.set_status",
        json!({ "lot_id": lot, "status": "hold", "reason": "customer complaint" }),
    )
    .await;
    assert_eq!(manual["holders"].as_array().unwrap().len(), 2, "{manual}");
    let reviewer = t
        .user_with_role(
            "reviewer@example.com",
            &["nonconformance:dispose", "inspection:read", "stock_lot:set_status"],
            &p.c,
        )
        .await;
    let (status, closed) = t
        .command(
            &reviewer,
            "nonconformance.dispose",
            json!({ "id": nc, "kind": "use_as_is", "reason": "within the customer's spec" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{closed}");
    assert_eq!(closed["status"], "closed", "{closed}");
    assert_eq!(dec(&closed["remaining_qty"]), 0.0);
    assert_eq!(closed["dispositions"][0]["kind"], "use_as_is");
    assert_eq!(
        lot_status(&t, &p.c, "L1").await,
        "hold",
        "the person's hold stays"
    );
    let released = ok(
        &t,
        "stock_lot.set_status",
        json!({ "lot_id": lot, "status": "released", "reason": "complaint answered" }),
    )
    .await;
    assert_eq!(released["status"], "released", "{released}");
    assert_eq!(released["holders"], json!([]));
    assert_eq!(lot_status(&t, &p.c, "L1").await, "released");
    let (status, body) = p.deliver(&t, &delivery).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn scrap_and_a_return_to_the_vendor_post_their_documents() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let plan = receipt_plan(&t, &p).await;
    let moisture = characteristic(&t, &plan).await;
    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "30",
        json!([{ "lot": "L2", "qty": "30" }]),
        None,
    )
    .await;
    deliver(&t).await;
    let i = id(&inspection_of(&t, &p.c, "L2").await);
    ok(
        &t,
        "inspection.record",
        json!({ "id": i, "results": [
            { "characteristic_id": moisture, "sample_no": 1, "value": "9" },
            { "characteristic_id": moisture, "sample_no": 2, "value": "9.5" }] }),
    )
    .await;
    let failed = ok(&t, "inspection.complete", json!({ "id": i })).await;
    let nc = failed["nonconformance_id"].as_str().unwrap().to_owned();

    // Scrap needs an account to write off to.
    let (status, body) = t
        .command(
            &t.admin,
            "nonconformance.dispose",
            json!({ "id": nc, "kind": "scrap", "qty": "10", "reason": "mould" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "offset_account_id", "{body}");
    let expense = list(
        &t,
        "account",
        &format!("company_id={}&account_type=expense&is_group=false", p.c),
    )
    .await;
    ok(
        &t,
        "quality.configure",
        json!({ "company_id": p.c, "scrap_account_id": expense[0]["id"] }),
    )
    .await;
    let partly = ok(
        &t,
        "nonconformance.dispose",
        json!({ "id": nc, "kind": "scrap", "qty": "10", "reason": "mould" }),
    )
    .await;
    assert_eq!(partly["status"], "open", "{partly}");
    assert_eq!(dec(&partly["remaining_qty"]), 20.0);
    let scrap = partly["dispositions"][0]["document_id"].as_str().unwrap();
    let (_, adjustment) = t
        .get(
            &t.admin,
            &format!("/api/documents/stock_adjustment/{scrap}"),
        )
        .await;
    assert_eq!(adjustment["status"], "posted", "{adjustment}");
    assert_eq!(dec(&adjustment["body"]["lines"][0]["qty"]), -10.0);
    // Still held while the rest is undecided.
    assert_eq!(lot_status(&t, &p.c, "L2").await, "hold");

    let closed = ok(
        &t,
        "nonconformance.dispose",
        json!({ "id": nc, "kind": "return_to_vendor", "reason": "vendor takes it back" }),
    )
    .await;
    assert_eq!(closed["status"], "closed", "{closed}");
    let back = closed["dispositions"][1]["document_id"].as_str().unwrap();
    let (_, returned) = t
        .get(&t.admin, &format!("/api/documents/purchase_return/{back}"))
        .await;
    assert_eq!(returned["status"], "posted", "{returned}");
    let on_hand = ok(
        &t,
        "stock.on_hand",
        json!({ "company_id": p.c, "item_id": p.flour }),
    )
    .await;
    let left: f64 = on_hand["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| dec(&r["qty"]))
        .sum();
    assert_eq!(left, 0.0, "{on_hand}");
    t.stop().await;
}

// ------------------------------------------------------------ production

struct Shop {
    c: Company,
    product: String,
    order: Value,
}

async fn account(t: &TestApp, c: &Company, code: &str, kind: &str) -> String {
    t.create(
        "account",
        json!({ "company_id": c.id, "code": code, "name": format!("Account {code}"),
                "account_type": kind }),
    )
    .await
}

/// A product made in two operations (cut, then pack) from a sheet, and a
/// released order for 10.
async fn shop(t: &TestApp) -> Shop {
    let c = t.company("QSHOP", "USD").await;
    let main = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let materials = account(t, &c, "1300", "asset").await;
    let wip = account(t, &c, "1400", "asset").await;
    let absorbed = account(t, &c, "5900", "expense").await;
    let offset = account(t, &c, "5100", "expense").await;
    t.inventory_rule(&c.id, &materials).await;
    for (purpose, account) in [("wip", &wip), ("absorbed_cost", &absorbed)] {
        t.create(
            "account_rule",
            json!({ "company_id": c.id, "purpose": purpose, "account_id": account }),
        )
        .await;
    }
    let sheet = t
        .create("item", json!({ "code": "QSHEET", "name": "Sheet" }))
        .await;
    let product = t
        .create("item", json!({ "code": "QPANEL", "name": "Panel" }))
        .await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/stock_adjustment",
            json!({ "company_id": c.id, "doc_date": "2026-03-01", "body": {
                "offset_account_id": offset,
                "lines": [{ "item_id": sheet, "warehouse_id": main, "qty": "100",
                            "unit_cost": "2.00" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    ok(t, "stock_adjustment.post", json!({ "id": id(&draft) })).await;
    let bom = t
        .create(
            "bom",
            json!({ "item_id": product, "code": "QPANEL-1", "name": "Panel", "output_qty": "1" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": sheet, "qty": "1", "operation_seq": 10 }),
    )
    .await;
    let activity = t
        .create(
            "cost_activity",
            json!({ "code": "QSHOP", "name": "Shop time", "kind": "labor" }),
        )
        .await;
    for code in ["QCUT", "QPACK"] {
        let center = t
            .create(
                "work_center",
                json!({ "company_id": c.id, "code": code, "name": code,
                        "activity_id": activity, "hours_per_day": "8" }),
            )
            .await;
        t.create(
            "work_center_rate",
            json!({ "company_id": c.id, "work_center_id": center, "valid_from": "2026-03-01",
                    "labor_rate": "20", "machine_rate": "0", "overhead_rate": "0" }),
        )
        .await;
    }
    let routing = t
        .create(
            "routing",
            json!({ "bom_id": bom, "version": 1, "valid_from": "2026-01-01" }),
        )
        .await;
    for (seq, code) in [(10, "QCUT"), (20, "QPACK")] {
        t.create(
            "routing_operation",
            json!({ "routing_id": routing, "seq": seq, "work_center_code": code,
                    "run_hours": "0.1", "crew_size": "1" }),
        )
        .await;
    }
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/production_order",
            json!({ "company_id": c.id, "doc_date": "2026-03-10",
                    "body": { "bom_id": bom, "qty": "10", "warehouse_id": main } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let order = ok(t, "production_order.release", json!({ "id": id(&draft) })).await;
    Shop { c, product, order }
}

impl Shop {
    async fn status(&self, t: &TestApp, line: usize) -> String {
        let progress = ok(
            t,
            "production_order.progress",
            json!({ "id": self.order["id"] }),
        )
        .await;
        progress["operations"][line]["status"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn report(&self, t: &TestApp, line: i32, good: &str) -> (StatusCode, Value) {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/production_report",
                json!({ "company_id": self.c.id, "doc_date": "2026-03-10", "body": {
                    "order_id": self.order["id"], "line_no": line, "good_qty": good,
                    "hours": "0.1" } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        t.command(
            &t.admin,
            "production_report.post",
            json!({ "id": id(&draft) }),
        )
        .await
    }
}

#[tokio::test]
async fn an_operation_on_hold_takes_no_report_until_released() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    let order = &s.order["id"];
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.hold_operation",
            json!({ "id": order, "line_no": 1, "reason": " " }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let held = ok(
        &t,
        "production_order.hold_operation",
        json!({ "id": order, "line_no": 1, "reason": "gauge out of calibration" }),
    )
    .await;
    assert_eq!(held["status"], "blocked");
    assert_eq!(held["held_status"], "ready");
    assert_eq!(held["reason"], "gauge out of calibration");
    // Another holder holds it too: a person's release leaves its hold.
    ok(
        &t,
        "production_order.hold_operation",
        json!({ "id": order, "line_no": 1, "reason": "first piece open",
                "holder_type": "quality_inspection", "holder_id": "i-1" }),
    )
    .await;
    let still = ok(
        &t,
        "production_order.release_operation",
        json!({ "id": order, "line_no": 1, "reason": "calibrated" }),
    )
    .await;
    assert_eq!(still["status"], "blocked", "{still}");
    assert_eq!(still["holds"][0]["holder_type"], "quality_inspection");
    ok(
        &t,
        "production_order.hold_operation",
        json!({ "id": order, "line_no": 1, "reason": "gauge out of calibration" }),
    )
    .await;
    // Every hold at once takes a stronger right.
    let foreman = t
        .user_with_role("foreman@example.com", &["production_order:hold"], &s.c.id)
        .await;
    let (status, body) = t
        .command(
            &foreman,
            "production_order.release_operation",
            json!({ "id": order, "line_no": 1, "all": true }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    ok(
        &t,
        "production_order.release_operation",
        json!({ "id": order, "line_no": 1, "holder_type": "quality_inspection",
                "holder_id": "i-1" }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.start_operation",
            json!({ "id": order, "line_no": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = s.report(&t, 1, "2").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("on hold"), "{body}");
    let released = ok(
        &t,
        "production_order.release_operation",
        json!({ "id": order, "line_no": 1, "reason": "gauge replaced" }),
    )
    .await;
    assert_eq!(released["status"], "ready");
    assert!(released["reason"].is_null());
    let (status, body) = s.report(&t, 1, "2").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A pending operation held and released is ready once the one before
    // passed something on.
    ok(
        &t,
        "production_order.hold_operation",
        json!({ "id": order, "line_no": 2, "reason": "waiting on a fixture" }),
    )
    .await;
    let released = ok(
        &t,
        "production_order.release_operation",
        json!({ "id": order, "line_no": 2 }),
    )
    .await;
    assert_eq!(released["status"], "ready");
    t.stop().await;
}

#[tokio::test]
async fn a_failed_first_piece_blocks_its_operation_until_the_rework_passes() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    let plan = t
        .create(
            "inspection_plan",
            json!({ "company_id": s.c.id, "code": "PANEL-FP", "name": "Panel first piece",
                    "item_id": s.product, "stage": "first_piece", "operation_seq": 10 }),
        )
        .await;
    let fit = t
        .create(
            "inspection_characteristic",
            json!({ "plan_id": plan, "name": "fit", "kind": "attribute", "method": "go/no-go" }),
        )
        .await;
    let order = &s.order["id"];
    // Opened from the traveler: the order and the operation's line.
    let first = ok(
        &t,
        "inspection.open",
        json!({ "order_id": order, "line_no": 1, "station": "cell 1" }),
    )
    .await;
    assert_eq!(first["stage"], "first_piece", "{first}");
    assert_eq!(first["held_step"], true);
    assert_eq!(s.status(&t, 0).await, "blocked");
    let (status, body) = s.report(&t, 1, "1").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let i = id(&first);
    ok(
        &t,
        "inspection.record",
        json!({ "id": i, "results": [{ "characteristic_id": fit, "passed": false }] }),
    )
    .await;
    let failed = ok(&t, "inspection.complete", json!({ "id": i })).await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(
        s.status(&t, 0).await,
        "blocked",
        "a failed first piece stops it"
    );
    let nc = failed["nonconformance_id"].as_str().unwrap().to_owned();

    // Rework: inspected again by the same plan; the operation stays held.
    let reworked = ok(
        &t,
        "nonconformance.dispose",
        json!({ "id": nc, "kind": "rework", "reason": "re-machine the edge" }),
    )
    .await;
    assert_eq!(reworked["status"], "closed", "{reworked}");
    let again = reworked["dispositions"][0]["reinspection_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(s.status(&t, 0).await, "blocked");
    ok(
        &t,
        "inspection.record",
        json!({ "id": again, "results": [{ "characteristic_id": fit, "passed": true }] }),
    )
    .await;
    let passed = ok(&t, "inspection.complete", json!({ "id": again })).await;
    assert_eq!(passed["status"], "passed", "{passed}");
    assert_eq!(passed["reinspects_id"], i);
    assert_eq!(s.status(&t, 0).await, "ready");
    let (status, body) = s.report(&t, 1, "10").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_plan_that_takes_a_signature_completes_once_it_is_signed() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    ok(
        &t,
        "quality.configure",
        json!({ "company_id": p.c, "run_as_id": admin_id(&t).await }),
    )
    .await;
    let role = t
        .create(
            "role",
            json!({ "name": "Quality signer",
                    "permissions": ["inspection:read", "inspection:update", "inspection:record",
                                    "stock_hu:set_status"] }),
        )
        .await;
    let (status, signer_user) = t
        .command(
            &t.admin,
            "user.create",
            json!({ "email": "signer@example.com", "name": "Signer",
                    "password": common::PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{signer_user}");
    ok(
        &t,
        "user.assign_role",
        json!({ "user_id": signer_user["id"], "role_id": role, "company_id": p.c }),
    )
    .await;
    let signer = erpcraft_auth::login(&t.kernel, "signer@example.com", common::PASSWORD)
        .await
        .unwrap()
        .token;
    let plan = t
        .create(
            "inspection_plan",
            json!({ "company_id": p.c, "code": "BOLT-IN", "name": "Bolts at receipt",
                    "item_id": p.bolt, "stage": "receipt", "sign_off": true,
                    "signer_role_id": role }),
        )
        .await;
    let look = t
        .create(
            "inspection_characteristic",
            json!({ "plan_id": plan, "name": "thread", "kind": "attribute" }),
        )
        .await;
    let pallet = p.hu(&t, "pallet", &p.plant).await;
    p.receive(&t, &p.bolt, &p.plant, "10", json!([]), Some(&pallet))
        .await;
    deliver(&t).await;
    // Goods of no lot: their handling unit is held.
    let found = list(&t, "inspection", &format!("company_id={}", p.c)).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["hu_id"], pallet.as_str());
    assert_eq!(found[0]["held_hu"], true);
    assert_eq!(p.lookup(&t, &pallet).await["hu"]["status"], "hold");
    let i = id(&found[0]);
    ok(
        &t,
        "inspection.record",
        json!({ "id": i, "results": [{ "characteristic_id": look, "passed": true }] }),
    )
    .await;
    let waiting = ok(&t, "inspection.complete", json!({ "id": i })).await;
    assert_eq!(waiting["status"], "awaiting_signature", "{waiting}");
    let task = waiting["task_id"].as_str().unwrap().to_owned();
    // No more results while it awaits the signature.
    let (status, _) = t
        .command(
            &t.admin,
            "inspection.record",
            json!({ "id": i, "results": [{ "characteristic_id": look, "passed": false }] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = t
        .command(&t.admin, "inspection.complete", json!({ "id": i }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, image) = t
        .command(
            &signer,
            "attachment.add",
            json!({ "resource": "inspection", "record_id": i, "name": "signature.png",
                    "media_type": "image/png", "content_base64": "iVBORw0KGgo=" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{image}");
    let (status, body) = t
        .command(
            &signer,
            "task.complete",
            json!({ "id": task,
                    "signature": { "name": "Q. Signer", "attachment_id": image["id"] } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deliver(&t).await;
    let done = list(&t, "inspection", &format!("company_id={}", p.c)).await;
    assert_eq!(done[0]["status"], "passed", "{done:?}");
    assert_eq!(done[0]["signed_by"], signer_user["id"]);
    assert_eq!(p.lookup(&t, &pallet).await["hu"]["status"], "released");
    t.stop().await;
}

#[tokio::test]
async fn a_plan_holds_goods_as_they_are_received() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let plan = receipt_plan(&t, &p).await;
    let on = ok(&t, "inspection_plan.hold_on_receipt", json!({ "id": plan })).await;
    assert_eq!(on["contexts"], json!(["purchase_receipt"]), "{on}");
    // Loose goods of an untracked item cannot carry a hold.
    let bolts = t
        .create(
            "inspection_plan",
            json!({ "company_id": p.c, "code": "BOLT-IN", "name": "Bolts at receipt",
                    "item_id": p.bolt, "stage": "receipt" }),
        )
        .await;
    let (status, body) = t
        .command(&t.admin, "inspection_plan.hold_on_receipt", json!({ "id": bolts }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "quarantine_warehouse_id", "{body}");

    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "20",
        json!([{ "lot": "L7", "qty": "20" }]),
        None,
    )
    .await;
    // Held by the posting itself, before any inspection is opened.
    assert_eq!(lot_status(&t, &p.c, "L7").await, "hold");
    let lot = id(&list(&t, "stock_lot", &format!("company_id={}&code=L7", p.c)).await[0]);
    let open = |holds: Vec<Value>| -> Vec<String> {
        holds
            .into_iter()
            .filter(|h| h["released_at"].is_null())
            .map(|h| h["holder_type"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        open(list(&t, "stock_hold", &format!("lot_id={lot}")).await),
        vec!["quality_plan"]
    );
    deliver(&t).await;
    // The inspection holds it now, in the plan's place.
    let inspection = inspection_of(&t, &p.c, "L7").await;
    assert_eq!(inspection["held_lot"], true);
    assert_eq!(lot_status(&t, &p.c, "L7").await, "hold");
    assert_eq!(
        open(list(&t, "stock_hold", &format!("lot_id={lot}")).await),
        vec!["quality_inspection"]
    );
    ok(
        &t,
        "inspection.cancel",
        json!({ "id": inspection["id"], "reason": "sampled elsewhere" }),
    )
    .await;
    assert_eq!(lot_status(&t, &p.c, "L7").await, "released");
    t.stop().await;
}
