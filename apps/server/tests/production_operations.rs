//! Production orders tracked by operation: a versioned routing copied onto
//! the order at release, progress reported per operation and shift,
//! work in progress posted per report and closed to variances by type, the
//! quantity rule and its policy, reversals, the load and queue queries,
//! and an order without a routing that works as before.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

struct Shop {
    c: Company,
    main: String,
    /// Components: one sheet per unit at the first operation, two
    /// fasteners per unit at the second.
    sheet: String,
    fastener: String,
    /// The product, kept at a standard of 22.40.
    product: String,
    bom: String,
    cut: String,
    assembly: String,
    pack: String,
    reason: String,
    wip: String,
    finished: String,
    materials: String,
    variances: Vec<(&'static str, String)>,
}

async fn account(t: &TestApp, c: &Company, code: &str, kind: &str) -> String {
    t.create(
        "account",
        json!({ "company_id": c.id, "code": code, "name": format!("Account {code}"),
                "account_type": kind }),
    )
    .await
}

async fn rule(t: &TestApp, c: &Company, purpose: &str, account: &str) {
    t.create(
        "account_rule",
        json!({ "company_id": c.id, "purpose": purpose, "account_id": account }),
    )
    .await;
}

async fn shop(t: &TestApp) -> Shop {
    let c = t.company("ACME", "USD").await;
    let main = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let materials = account(t, &c, "1300", "asset").await;
    let finished = account(t, &c, "1310", "asset").await;
    let wip = account(t, &c, "1400", "asset").await;
    let absorbed = account(t, &c, "5900", "expense").await;
    let offset = account(t, &c, "5100", "expense").await;
    t.inventory_rule(&c.id, &materials).await;
    rule(t, &c, "wip", &wip).await;
    rule(t, &c, "absorbed_cost", &absorbed).await;
    let mut variances = vec![];
    for (code, purpose) in [
        ("5910", "material_usage_variance"),
        ("5911", "labor_rate_variance"),
        ("5912", "labor_efficiency_variance"),
        ("5913", "overhead_variance"),
        ("5914", "scrap_variance"),
        ("5950", "production_variance"),
    ] {
        let a = account(t, &c, code, "expense").await;
        rule(t, &c, purpose, &a).await;
        variances.push((purpose, a));
    }
    let item = |code: &'static str| async move {
        t.create("item", json!({ "code": code, "name": code }))
            .await
    };
    let sheet = item("SHEET").await;
    let fastener = item("FASTENER").await;
    let product = item("PANEL").await;
    t.create(
        "account_rule",
        json!({ "company_id": c.id, "purpose": "inventory", "scope_type": "item",
                "scope_id": product, "account_id": finished }),
    )
    .await;
    // 100 sheets at 2.00 and 100 fasteners at 1.00.
    for (item, cost) in [(&sheet, "2.00"), (&fastener, "1.00")] {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/stock_adjustment",
                json!({ "company_id": c.id, "doc_date": "2026-03-01", "body": {
                    "offset_account_id": offset,
                    "lines": [{ "item_id": item, "warehouse_id": main, "qty": "100",
                                "unit_cost": cost }] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        ok(t, "stock_adjustment.post", json!({ "id": id(&draft) })).await;
    }
    let bom = t
        .create(
            "bom",
            json!({ "item_id": product, "code": "PANEL-1", "name": "Panel", "output_qty": "1" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": sheet, "qty": "1", "operation_seq": 10 }),
    )
    .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": fastener, "qty": "2", "operation_seq": 20 }),
    )
    .await;
    let activity = t
        .create(
            "cost_activity",
            json!({ "code": "SHOP", "name": "Shop time", "kind": "labor" }),
        )
        .await;
    let center = |code: &'static str| {
        let company = c.id.clone();
        let activity = activity.clone();
        async move {
            t.create(
                "work_center",
                json!({ "company_id": company, "code": code, "name": code,
                        "activity_id": activity, "hours_per_day": "8" }),
            )
            .await
        }
    };
    let cut = center("CUT").await;
    let assembly = center("ASSY").await;
    let pack = center("PACK").await;
    // Labor, machine and overhead per hour; overhead per person-hour.
    for (center, from, labor, machine, overhead) in [
        (&cut, "2026-03-01", "20", "10", "5"),
        (&assembly, "2026-03-01", "30", "0", "6"),
        (&assembly, "2026-03-11", "33", "0", "6"),
        (&pack, "2026-03-01", "10", "0", "0"),
    ] {
        t.create(
            "work_center_rate",
            json!({ "company_id": c.id, "work_center_id": center, "valid_from": from,
                    "labor_rate": labor, "machine_rate": machine, "overhead_rate": overhead }),
        )
        .await;
    }
    let routing = t
        .create(
            "routing",
            json!({ "bom_id": bom, "version": 1, "valid_from": "2026-01-01" }),
        )
        .await;
    for (seq, code, run, crew) in [
        (10, "CUT", "0.1", "1"),
        (20, "ASSY", "0.2", "2"),
        (30, "PACK", "0.05", "1"),
    ] {
        t.create(
            "routing_operation",
            json!({ "routing_id": routing, "seq": seq, "work_center_code": code,
                    "run_hours": run, "crew_size": crew }),
        )
        .await;
    }
    let reason = t
        .create("scrap_reason", json!({ "code": "DENT", "name": "Dented" }))
        .await;
    Shop {
        c,
        main,
        sheet,
        fastener,
        product,
        bom,
        cut,
        assembly,
        pack,
        reason,
        wip,
        finished,
        materials,
        variances,
    }
}

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

impl Shop {
    /// The product at a standard of 22.40: material 4.00 (a sheet at 2.00,
    /// two fasteners at 1.00) and 18.40 of conversion (0.1 h at the cutter
    /// at 35.00 an hour, 0.2 h at assembly with two people at 72.00, 0.05 h
    /// of packing at 10.00).
    async fn standard(&self, t: &TestApp) {
        t.create(
            "item_costing",
            json!({ "company_id": self.c.id, "item_id": self.product, "method": "standard" }),
        )
        .await;
        let (status, version) = t
            .post(
                &t.admin,
                "/api/documents/cost_version",
                json!({ "company_id": self.c.id, "doc_date": "2026-03-01", "body": {
                    "lines": [{ "item_id": self.product, "unit_cost": "22.40",
                                "material_cost": "4.00", "labour_cost": "18.40",
                                "overhead_cost": "0" }] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{version}");
        ok(t, "cost_version.activate", json!({ "id": id(&version) })).await;
    }

    async fn order(&self, t: &TestApp, bom: &str, qty: &str) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/production_order",
                json!({ "company_id": self.c.id, "doc_date": "2026-03-10",
                        "body": { "bom_id": bom, "qty": qty, "warehouse_id": self.main } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        ok(t, "production_order.release", json!({ "id": id(&draft) })).await
    }

    async fn draft_report(&self, t: &TestApp, date: &str, body: Value) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/production_report",
                json!({ "company_id": self.c.id, "doc_date": date, "body": body }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        draft
    }

    /// Draft and post a report; the status and body of the post.
    async fn report(&self, t: &TestApp, date: &str, body: Value) -> (StatusCode, Value) {
        let draft = self.draft_report(t, date, body).await;
        t.command(
            &t.admin,
            "production_report.post",
            json!({ "id": id(&draft) }),
        )
        .await
    }

    async fn balance(&self, t: &TestApp, account: &str) -> f64 {
        sqlx::query_scalar::<_, f64>(
            "SELECT COALESCE(sum(debit - credit), 0)::float8 FROM gl_entry
             WHERE account_id = $1::uuid",
        )
        .bind(account)
        .fetch_one(&t.pool)
        .await
        .unwrap()
    }

    async fn variance(&self, t: &TestApp, purpose: &str) -> f64 {
        let account = &self
            .variances
            .iter()
            .find(|(p, _)| *p == purpose)
            .unwrap()
            .1;
        self.balance(t, account).await
    }

    async fn on_hand(&self, t: &TestApp, item: &str) -> (f64, f64) {
        sqlx::query_as::<_, (f64, f64)>(
            "SELECT qty::float8, value::float8 FROM stock_level
             WHERE item_id = $1::uuid AND warehouse_id = $2::uuid",
        )
        .bind(item)
        .bind(&self.main)
        .fetch_optional(&t.pool)
        .await
        .unwrap()
        .unwrap_or((0.0, 0.0))
    }

    async fn progress(&self, t: &TestApp, order: &Value) -> Value {
        ok(t, "production_order.progress", json!({ "id": order["id"] })).await
    }

    async fn queue(&self, t: &TestApp, center: &str, pending: bool) -> Vec<Value> {
        let out = ok(
            t,
            "work_center.queue",
            json!({ "work_center_id": center, "include_pending": pending }),
        )
        .await;
        out["rows"].as_array().unwrap().clone()
    }

    /// The trial balance balances, and the inventory accounts are worth
    /// what the stock ledger holds.
    async fn books_agree(&self, t: &TestApp) {
        let tb = ok(t, "gl.trial_balance", json!({ "company_id": self.c.id })).await;
        assert_eq!(tb["total_debit"], tb["total_credit"]);
        let stock: f64 =
            sqlx::query_scalar("SELECT COALESCE(sum(value), 0)::float8 FROM stock_level")
                .fetch_one(&t.pool)
                .await
                .unwrap();
        let ledger = self.balance(t, &self.materials).await + self.balance(t, &self.finished).await;
        assert!(
            (stock - ledger).abs() < 0.005,
            "stock {stock}, ledger {ledger}"
        );
    }
}

#[tokio::test]
async fn an_order_goes_through_three_operations_and_closes_with_wip_at_zero() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    s.standard(&t).await;

    // Released on 10 March, the routing valid then is copied onto it.
    let order = s.order(&t, &s.bom, "10").await;
    assert!(order["body"]["routing_id"].is_string(), "{order}");
    assert_eq!(order["body"]["operations"], json!([]), "no simple routing");
    let progress = s.progress(&t, &order).await;
    assert_eq!(progress["tracked"], true);
    let ops = progress["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 3);
    let statuses: Vec<&str> = ops.iter().map(|o| o["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, ["ready", "pending", "pending"]);
    assert_eq!(dec(&ops[0]["planned_hours"]), 1.0);
    assert_eq!(dec(&ops[1]["planned_hours"]), 2.0);
    assert_eq!(dec(&ops[2]["planned_hours"]), 0.5);
    // The one-step completion is for orders not tracked by operation.
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.complete",
            json!({ "id": order["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(message(&body).contains("tracked by operation"), "{body}");

    // The cutter's queue has the first operation; assembly waits.
    let queue = s.queue(&t, &s.cut, false).await;
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["seq"], 10);
    assert_eq!(queue[0]["role"], "primary");
    assert!(s.queue(&t, &s.assembly, false).await.is_empty());
    assert_eq!(s.queue(&t, &s.assembly, true).await.len(), 1);

    // Operation 10, first shift: 10 cut in 1.2 h with the machine running.
    // Ten sheets backflushed (20.00); labor 1.2 h x 20, machine 1.2 h x
    // 10, overhead 1.2 h x 5: 62.00 in progress.
    let (status, r1) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 1, "shift": "1",
                    "good_qty": "10", "hours": "1.2", "machine_hours": "1.2" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{r1}");
    assert_eq!(dec(&r1["body"]["material_cost"]), 20.0);
    assert_eq!(dec(&r1["body"]["labor_cost"]), 24.0);
    assert_eq!(s.balance(&t, &s.wip).await, 62.0);
    assert_eq!(s.on_hand(&t, &s.sheet).await, (90.0, 180.0));
    assert_eq!(
        s.queue(&t, &s.assembly, false).await.len(),
        1,
        "assembly is ready"
    );

    // Operation 20, first shift: 5 good and 1 dented, two people for an
    // hour. Twelve fasteners (12.00), labor 2 h x 30, overhead 2 h x 6.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/documents/production_report",
            json!({ "company_id": s.c.id, "doc_date": "2026-03-10", "body": { "order_id": order["id"], "line_no": 2, "shift": "1",
                    "good_qty": "5", "scrap_qty": "1", "hours": "1" } }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "scrap needs a reason: {body}"
    );
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 2, "shift": "1",
                    "good_qty": "5", "scrap_qty": "1", "scrap_reason_id": s.reason,
                    "hours": "1" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(s.balance(&t, &s.wip).await, 146.0);

    // Second shift, the next day, at the new assembly rate of 33.00: 4
    // good. Posted by mistake, reversed, and posted again.
    let second = json!({ "order_id": order["id"], "line_no": 2, "shift": "2",
                         "good_qty": "4", "scrap_reason_id": null, "hours": "1" });
    let (status, r3) = s.report(&t, "2026-03-11", second.clone()).await;
    assert_eq!(status, StatusCode::OK, "{r3}");
    // 8 fasteners, 2 h x 33, 2 h x 6.
    assert_eq!(s.balance(&t, &s.wip).await, 232.0);
    assert_eq!(s.on_hand(&t, &s.fastener).await, (80.0, 80.0));

    // Operation 10 cannot be taken back while assembly used what it made.
    let (status, body) = t
        .command(
            &t.admin,
            "production_report.reverse",
            json!({ "id": r1["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let reversed = ok(&t, "production_report.reverse", json!({ "id": r3["id"] })).await;
    assert_eq!(reversed["status"], "reversed");
    assert_eq!(s.balance(&t, &s.wip).await, 146.0);
    assert_eq!(s.on_hand(&t, &s.fastener).await, (88.0, 88.0));
    let progress = s.progress(&t, &order).await;
    assert_eq!(dec(&progress["operations"][1]["good_qty"]), 5.0);
    assert_eq!(dec(&progress["wip_value"]), 146.0);
    let (status, again) = s.report(&t, "2026-03-11", second).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(s.balance(&t, &s.wip).await, 232.0);

    // Operation 30 may take the 9 good units assembly passed on, no more.
    assert_eq!(
        s.queue(&t, &s.pack, false).await.len(),
        1,
        "packing is ready"
    );
    let (status, body) = s
        .report(
            &t,
            "2026-03-11",
            json!({ "order_id": order["id"], "line_no": 3, "shift": "2",
                    "good_qty": "10", "hours": "0.5" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("may take 9 more"), "{body}");

    // Nine packed in half an hour (5.00), and received at standard:
    // 9 x 22.40 = 201.60 out of progress.
    let (status, done) = s
        .report(
            &t,
            "2026-03-11",
            json!({ "order_id": order["id"], "line_no": 3, "shift": "2",
                    "good_qty": "9", "hours": "0.5", "finish": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(dec(&done["body"]["output_value"]), 201.6);
    assert_eq!(s.on_hand(&t, &s.product).await, (9.0, 201.6));
    assert!((s.balance(&t, &s.wip).await - 35.4).abs() < 0.001);
    let progress = s.progress(&t, &order).await;
    assert_eq!(dec(&progress["received_qty"]), 9.0);
    assert_eq!(progress["operations"][2]["status"], "done");
    s.books_agree(&t).await;

    // Planned against reported time, by work center and day.
    let load = ok(
        &t,
        "work_center.operation_load",
        json!({ "company_id": s.c.id, "from": "2026-03-10", "to": "2026-03-11" }),
    )
    .await;
    let row = |code: &str, day: &str| {
        load["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == code && r["day"] == day)
            .unwrap()
            .clone()
    };
    let assembly = row("ASSY", "2026-03-10");
    assert_eq!(dec(&assembly["planned_hours"]), 2.0);
    assert_eq!(dec(&assembly["reported_hours"]), 1.0);
    assert_eq!(dec(&assembly["planned_percent"]), 25.0);
    assert_eq!(dec(&row("ASSY", "2026-03-11")["reported_hours"]), 1.0);
    assert_eq!(dec(&row("ASSY", "2026-03-11")["planned_hours"]), 0.0);
    let cut = row("CUT", "2026-03-10");
    assert_eq!(dec(&cut["planned_hours"]), 1.0);
    assert_eq!(dec(&cut["reported_hours"]), 1.2);
    assert_eq!(dec(&row("PACK", "2026-03-11")["reported_hours"]), 0.5);

    // Closing posts the 35.40 left to variances, by type:
    // - labor rate: 2 h at 33 instead of 30, 6.00;
    // - labor efficiency: cutting took 1.2 h for 1 h of standard (4.00),
    //   packing 0.5 h for 0.45 h (0.50);
    // - overhead: 0.2 h more at the cutter at 15.00 an hour, 3.00;
    // - scrap: a unit scrapped at assembly, worth 21.90 through it
    //   (4.00 of material, 3.50 of cutting, 14.40 of assembly);
    // - material: used as planned, nothing.
    let closed = ok(&t, "production_order.close", json!({ "id": order["id"] })).await;
    assert_eq!(closed["status"], "closed");
    assert_eq!(s.balance(&t, &s.wip).await, 0.0, "nothing left in progress");
    assert_eq!(s.variance(&t, "labor_rate_variance").await, 6.0);
    assert_eq!(s.variance(&t, "labor_efficiency_variance").await, 4.5);
    assert_eq!(s.variance(&t, "overhead_variance").await, 3.0);
    assert_eq!(s.variance(&t, "scrap_variance").await, 21.9);
    assert_eq!(s.variance(&t, "material_usage_variance").await, 0.0);
    assert_eq!(s.variance(&t, "production_variance").await, 0.0);
    assert_eq!(dec(&s.progress(&t, &order).await["wip_value"]), 0.0);
    s.books_agree(&t).await;
    // Nothing more is reported on a closed order, and nothing is held for it.
    let (status, _) = s
        .report(
            &t,
            "2026-03-12",
            json!({ "order_id": order["id"], "line_no": 3, "good_qty": "1" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_reservation WHERE document_id = '{}'",
            id(&order)
        ))
        .await,
        0
    );
    // Closing again changes nothing.
    let again = ok(&t, "production_order.close", json!({ "id": order["id"] })).await;
    assert_eq!(again["version"], closed["version"]);
    t.stop().await;
}

#[tokio::test]
async fn more_than_the_operation_before_passed_on_takes_a_policy() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    let order = s.order(&t, &s.bom, "10").await;
    let first = json!({ "order_id": order["id"], "line_no": 1, "good_qty": "12" });
    let (status, body) = s.report(&t, "2026-03-10", first.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("may take 10 more"), "{body}");

    // The company lets the first operation make extra.
    t.create(
        "policy_rule",
        json!({ "company_id": s.c.id, "point": "production_operation.over_report",
                "effect": "allow", "condition": "facts.first_operation" }),
    )
    .await;
    let (status, body) = s.report(&t, "2026-03-10", first).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Assembly still takes no more than the 12 cut.
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 2, "good_qty": "13" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, twelve) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 2, "good_qty": "12" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{twelve}");
    // Output is received at the last operation only, unless allowed.
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 2, "good_qty": "0", "hours": "0.1",
                    "receive_output": true }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "nothing good, nothing received: {body}"
    );
    let (status, _) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 1, "good_qty": "0", "hours": "0.1" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    // A skipped operation passes on what the one before it passed on.
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.skip_operation",
            json!({ "id": order["id"], "line_no": 2 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "it has reports: {body}");
    // Packing is the last operation: skipping it would leave the 12
    // assembly passed on with nothing to receive them.
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.skip_operation",
            json!({ "id": order["id"], "line_no": 3 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(message(&body).contains("passed on 12"), "{body}");
    ok(
        &t,
        "production_report.reverse",
        json!({ "id": twelve["id"] }),
    )
    .await;
    let progress = ok(
        &t,
        "production_order.skip_operation",
        json!({ "id": order["id"], "line_no": 3 }),
    )
    .await;
    assert_eq!(progress["operations"][2]["status"], "skipped");
    // Assembly is now the last operation; finishing it makes it done.
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 2, "good_qty": "0", "hours": "0.1",
                    "finish": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let progress = s.progress(&t, &order).await;
    assert_eq!(progress["operations"][1]["status"], "done");
    t.stop().await;
}

#[tokio::test]
async fn output_at_actual_cost_takes_its_share_of_work_in_progress() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    let order = s.order(&t, &s.bom, "10").await;
    // Cutting 10 (20.00 of sheets, 12.00 of labor and so on), assembly of
    // 10, packing of 4 then 6: the first four take 4/10 of what is in
    // progress, the last six the rest.
    for (line, good, hours) in [(1, "10", "0"), (2, "10", "0"), (3, "4", "0")] {
        let (status, body) = s
            .report(
                &t,
                "2026-03-10",
                json!({ "order_id": order["id"], "line_no": line, "good_qty": good,
                        "hours": hours }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // 10 sheets (20.00) and 20 fasteners (20.00) in progress: 4 out at 16.00.
    assert_eq!(s.on_hand(&t, &s.product).await, (4.0, 16.0));
    assert_eq!(s.balance(&t, &s.wip).await, 24.0);
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 3, "good_qty": "6", "hours": "1" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The last six take the rest, packing time included: 24.00 + 10.00.
    assert_eq!(s.on_hand(&t, &s.product).await, (10.0, 50.0));
    assert_eq!(s.balance(&t, &s.wip).await, 0.0);
    ok(&t, "production_order.close", json!({ "id": order["id"] })).await;
    assert_eq!(s.variance(&t, "production_variance").await, 0.0);
    s.books_agree(&t).await;
    t.stop().await;
}

#[tokio::test]
async fn an_order_without_a_routing_works_as_before() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    // A bill with no routing: one sheet and two fasteners make a kit.
    let kit = t
        .create("item", json!({ "code": "KIT", "name": "Kit" }))
        .await;
    let bom = t
        .create(
            "bom",
            json!({ "item_id": kit, "code": "KIT-1", "name": "Kit", "output_qty": "1" }),
        )
        .await;
    for (item, qty) in [(&s.sheet, "1"), (&s.fastener, "2")] {
        t.create(
            "bom_line",
            json!({ "bom_id": bom, "item_id": item, "qty": qty }),
        )
        .await;
    }
    let order = s.order(&t, &bom, "3").await;
    assert!(order["body"]["routing_id"].is_null(), "{order}");
    let progress = s.progress(&t, &order).await;
    assert_eq!(progress["tracked"], false);
    assert_eq!(progress["operations"], json!([]));
    // Reports are for orders tracked by operation.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/documents/production_report",
            json!({ "company_id": s.c.id, "doc_date": "2026-03-10",
                    "body": { "order_id": order["id"], "line_no": 1, "good_qty": "1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Nor is it closed: it is completed, in one step, at average cost.
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.close",
            json!({ "id": order["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let done = ok(
        &t,
        "production_order.complete",
        json!({ "id": order["id"] }),
    )
    .await;
    assert_eq!(done["status"], "completed");
    // 3 sheets at 2.00 and 6 fasteners at 1.00.
    assert_eq!(dec(&done["summary"]["total_value"]), 12.0);
    assert_eq!(s.balance(&t, &s.wip).await, 0.0, "no work in progress");
    s.books_agree(&t).await;
    let reversed = ok(&t, "production_order.reverse", json!({ "id": order["id"] })).await;
    assert_eq!(reversed["status"], "reversed");
    t.stop().await;
}

#[tokio::test]
async fn units_received_early_are_not_received_again() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    t.create(
        "policy_rule",
        json!({ "company_id": s.c.id, "point": "production_report.early_output",
                "effect": "allow", "condition": null }),
    )
    .await;
    let order = s.order(&t, &s.bom, "10").await;
    // All ten are received at the first operation.
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 1, "good_qty": "10",
                    "receive_output": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(dec(&body["body"]["output_qty"]), 10.0);
    assert_eq!(s.on_hand(&t, &s.product).await.0, 10.0);
    let progress = s.progress(&t, &order).await;
    assert_eq!(dec(&progress["operations"][1]["available_qty"]), 0.0);
    // Nothing reached assembly: they left the order at the first operation.
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 2, "good_qty": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("may take 0 more"), "{body}");

    // Where assembly may over-report, the receipt at the last operation is
    // still held to what the order has left to receive.
    t.create(
        "policy_rule",
        json!({ "company_id": s.c.id, "point": "production_operation.over_report",
                "effect": "allow", "condition": "facts.operation_seq == 20" }),
    )
    .await;
    for line in [2, 3] {
        let (status, body) = s
            .report(
                &t,
                "2026-03-10",
                json!({ "order_id": order["id"], "line_no": line, "good_qty": "10" }),
            )
            .await;
        if line == 2 {
            assert_eq!(status, StatusCode::OK, "{body}");
        } else {
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert!(message(&body).contains("may receive 0 more"), "{body}");
        }
    }
    assert_eq!(s.on_hand(&t, &s.product).await.0, 10.0, "received once");
    assert_eq!(dec(&s.progress(&t, &order).await["received_qty"]), 10.0);
    t.stop().await;
}

#[tokio::test]
async fn a_reversal_puts_the_next_operation_back_to_pending() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    let order = s.order(&t, &s.bom, "10").await;
    let (status, r1) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 1, "good_qty": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{r1}");
    let statuses = |p: &Value| -> Vec<String> {
        p["operations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["status"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        statuses(&s.progress(&t, &order).await),
        ["in_progress", "ready", "pending"]
    );
    ok(&t, "production_report.reverse", json!({ "id": r1["id"] })).await;
    assert_eq!(
        statuses(&s.progress(&t, &order).await),
        ["ready", "pending", "pending"]
    );
    assert!(s.queue(&t, &s.assembly, false).await.is_empty());
    t.stop().await;
}

#[tokio::test]
async fn a_tracked_order_does_not_copy_the_bills_activities() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    let activity = t
        .create(
            "cost_activity",
            json!({ "code": "SETUP", "name": "Setup", "kind": "labor" }),
        )
        .await;
    t.create(
        "cost_activity_rate",
        json!({ "company_id": s.c.id, "activity_id": activity, "rate": "50" }),
    )
    .await;
    t.create(
        "bom_activity",
        json!({ "bom_id": s.bom, "activity_id": activity, "qty": "1" }),
    )
    .await;
    // Its work centers' rates absorb its conversion cost, through reports.
    let order = s.order(&t, &s.bom, "10").await;
    assert!(order["body"]["routing_id"].is_string(), "{order}");
    assert_eq!(order["body"]["activities"], json!([]), "{order}");
    t.stop().await;
}

#[tokio::test]
async fn a_product_at_standard_without_a_standard_is_not_received() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    t.create(
        "item_costing",
        json!({ "company_id": s.c.id, "item_id": s.product, "method": "standard" }),
    )
    .await;
    let order = s.order(&t, &s.bom, "10").await;
    for line in [1, 2] {
        let (status, body) = s
            .report(
                &t,
                "2026-03-10",
                json!({ "order_id": order["id"], "line_no": line, "good_qty": "10" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 3, "good_qty": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("has no standard"), "{body}");
    assert_eq!(s.on_hand(&t, &s.product).await, (0.0, 0.0));
    t.stop().await;
}

#[tokio::test]
async fn extra_made_at_the_first_operation_shares_work_in_progress() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    t.create(
        "policy_rule",
        json!({ "company_id": s.c.id, "point": "production_operation.over_report",
                "effect": "allow", "condition": "facts.first_operation" }),
    )
    .await;
    let order = s.order(&t, &s.bom, "10").await;
    // Twelve cut and assembled: 12 sheets (24.00) and 24 fasteners (24.00).
    for (line, good) in [(1, "12"), (2, "12"), (3, "10")] {
        let (status, body) = s
            .report(
                &t,
                "2026-03-10",
                json!({ "order_id": order["id"], "line_no": line, "good_qty": good }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // The first ten packed take ten twelfths, not all of it.
    assert_eq!(s.on_hand(&t, &s.product).await, (10.0, 40.0));
    assert_eq!(s.balance(&t, &s.wip).await, 8.0);
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 3, "good_qty": "2" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(s.on_hand(&t, &s.product).await, (12.0, 48.0));
    assert_eq!(s.balance(&t, &s.wip).await, 0.0);
    s.books_agree(&t).await;
    t.stop().await;
}

#[tokio::test]
async fn closing_relieves_the_wip_account_each_report_used() {
    let t = TestApp::start().await;
    let s = shop(&t).await;
    let order = s.order(&t, &s.bom, "10").await;
    // Cutting posts to the first account for wip: 10 sheets, 20.00.
    let (status, body) = s
        .report(
            &t,
            "2026-03-10",
            json!({ "order_id": order["id"], "line_no": 1, "good_qty": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(s.balance(&t, &s.wip).await, 20.0);
    // Then the product's work in progress moves to another account.
    let other = account(&t, &s.c, "1401", "asset").await;
    t.create(
        "account_rule",
        json!({ "company_id": s.c.id, "purpose": "wip", "scope_type": "item",
                "scope_id": s.product, "account_id": other }),
    )
    .await;
    for line in [2, 3] {
        let (status, body) = s
            .report(
                &t,
                "2026-03-10",
                json!({ "order_id": order["id"], "line_no": line, "good_qty": "10" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // The output took all 40.00 out of the new account.
    assert_eq!(s.balance(&t, &s.wip).await, 20.0);
    assert_eq!(s.balance(&t, &other).await, -20.0);
    ok(&t, "production_order.close", json!({ "id": order["id"] })).await;
    assert_eq!(s.balance(&t, &s.wip).await, 0.0);
    assert_eq!(s.balance(&t, &other).await, 0.0);
    assert_eq!(s.variance(&t, "production_variance").await, 0.0);
    s.books_agree(&t).await;
    t.stop().await;
}
