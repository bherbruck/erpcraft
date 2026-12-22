//! Production batches: actual quantities consumed and made per batch,
//! several batches per order, the material usage variance, co-products
//! and by-products sharing an order's cost by the bill's basis, collect
//! steps with no components received at zero or a provisional cost, and
//! lot genealogy per batch.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

struct Plant {
    c: Company,
    main: String,
    offset: String,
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

async fn plant(t: &TestApp) -> Plant {
    let c = t.company("ACME", "USD").await;
    let main = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let materials = account(t, &c, "1300", "asset").await;
    let offset = account(t, &c, "5100", "expense").await;
    let usage = account(t, &c, "5910", "expense").await;
    let variance = account(t, &c, "5950", "expense").await;
    let provisional = account(t, &c, "5960", "expense").await;
    t.inventory_rule(&c.id, &materials).await;
    rule(t, &c, "material_usage_variance", &usage).await;
    rule(t, &c, "production_variance", &variance).await;
    rule(t, &c, "provisional_cost", &provisional).await;
    Plant { c, main, offset }
}

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

impl Plant {
    async fn item(&self, t: &TestApp, code: &str, tracking: &str) -> String {
        t.create(
            "item",
            json!({ "code": code, "name": code, "tracking": tracking }),
        )
        .await
    }

    async fn stock(&self, t: &TestApp, item: &str, qty: &str, cost: &str, lots: Value) {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/stock_adjustment",
                json!({ "company_id": self.c.id, "doc_date": "2026-03-01", "body": {
                    "offset_account_id": self.offset,
                    "lines": [{ "item_id": item, "warehouse_id": self.main, "qty": qty,
                                "unit_cost": cost, "lots": lots }] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        ok(t, "stock_adjustment.post", json!({ "id": id(&draft) })).await;
    }

    async fn order(&self, t: &TestApp, bom: &str, qty: &str, extra: Value) -> Value {
        let mut body = json!({ "bom_id": bom, "qty": qty, "warehouse_id": self.main });
        if let Value::Object(more) = extra {
            body.as_object_mut().unwrap().extend(more);
        }
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/production_order",
                json!({ "company_id": self.c.id, "doc_date": "2026-03-15", "body": body }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        ok(t, "production_order.release", json!({ "id": id(&draft) })).await
    }

    /// Quantity on hand and its value in cents.
    async fn level(&self, t: &TestApp, item: &str) -> (String, i64) {
        sqlx::query_as(&format!(
            "SELECT trim_scale(qty)::text, (value * 100)::bigint FROM stock_level
             WHERE item_id = '{item}' AND warehouse_id = '{}'",
            self.main
        ))
        .fetch_optional(&t.pool)
        .await
        .unwrap()
        .unwrap_or(("0".into(), 0))
    }

    /// An account's balance; the trial balance must balance.
    async fn balance(&self, t: &TestApp, code: &str) -> f64 {
        let tb = ok(t, "gl.trial_balance", json!({ "company_id": self.c.id })).await;
        assert_eq!(tb["total_debit"], tb["total_credit"]);
        tb["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == code)
            .map(|r| dec(&r["balance"]))
            .unwrap_or(0.0)
    }
}

/// What each output of an order's posted batches was received at, in
/// cents, by item.
async fn received(t: &TestApp, order: &Value, item: &str) -> i64 {
    t.count(&format!(
        "SELECT COALESCE((sum(o.value) * 100)::bigint, 0) FROM production_batch_output o
         JOIN production_batch b ON b.document_id = o.document_id
         JOIN document d ON d.id = o.document_id AND d.status = 'posted'
         WHERE b.order_id = '{}' AND o.item_id = '{item}'",
        id(order)
    ))
    .await
}

#[tokio::test]
async fn partial_batches_consume_actual_quantities_and_post_the_usage_variance() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let raw = p.item(&t, "RAW", "none").await;
    let add = p.item(&t, "ADD", "none").await;
    let mix = p.item(&t, "MIX", "none").await;
    p.stock(&t, &raw, "100", "2.00", json!([])).await;
    p.stock(&t, &add, "100", "1.00", json!([])).await;
    // Ten of the product take 8 of one input and 2 of the other.
    let bom = t
        .create(
            "bom",
            json!({ "item_id": mix, "code": "MIX-1", "name": "Mix", "output_qty": "10" }),
        )
        .await;
    for (item, qty) in [(&raw, "8"), (&add, "2")] {
        t.create(
            "bom_line",
            json!({ "bom_id": bom, "item_id": item, "qty": qty }),
        )
        .await;
    }
    let order = p.order(&t, &bom, "100", json!({})).await;

    // Half the order made with 42 of the first input, 2 more than the bill
    // says for 50: 4.00 of usage variance. The other is backflushed: 10.
    let batch = ok(
        &t,
        "production_order.report_batch",
        json!({ "order_id": id(&order), "date": "2026-03-16",
                "inputs": [{ "item_id": raw, "qty": "42" }],
                "outputs": [{ "qty": "50" }] }),
    )
    .await;
    assert_eq!(batch["status"], "posted", "{batch}");
    assert_eq!(batch["number"], "PB-2026-00001");
    assert_eq!(dec(&batch["body"]["output_fraction"]), 0.5);
    assert_eq!(dec(&batch["body"]["usage_variance"]), 4.0);
    let inputs = batch["body"]["inputs"].as_array().unwrap();
    assert_eq!(inputs.len(), 2, "{batch}");
    assert_eq!(dec(&inputs[0]["expected_qty"]), 40.0);
    assert_eq!(inputs[1]["explicit"], false);
    assert_eq!(dec(&inputs[1]["qty"]), 10.0);
    // 84.00 + 10.00 consumed; 4.00 is the variance, 90.00 the product's.
    assert_eq!(p.level(&t, &mix).await, ("50".into(), 9000));
    assert_eq!(p.level(&t, &raw).await, ("58".into(), 11600));
    assert_eq!(p.balance(&t, "5910").await, 4.0);
    // The order is still open, and holds no more than it still needs.
    let open = ok(
        &t,
        "document.get",
        json!({ "doc_type": "production_order", "id": id(&order) }),
    )
    .await;
    assert_eq!(open["status"], "released", "{open}");
    assert_eq!(
        t.count(&format!(
            "SELECT (sum(qty))::bigint FROM stock_reservation WHERE document_id = '{}'",
            id(&order)
        ))
        .await,
        48,
        "38 of the first input and 10 of the second"
    );
    // It cannot be cancelled with a batch posted.
    let (status, _) = t
        .command(
            &t.admin,
            "production_order.cancel",
            json!({ "id": id(&order) }),
        )
        .await;
    assert_ne!(status, StatusCode::OK);
    // Nor completed as a whole.
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.complete",
            json!({ "id": id(&order) }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The last batch makes 48 with 37: 1.4 less than the bill says, a
    // variance of -2.80. It finishes the order.
    let last = ok(
        &t,
        "production_order.report_batch",
        json!({ "order_id": id(&order), "date": "2026-03-17", "finish": true,
                "inputs": [{ "item_id": raw, "qty": "37" }],
                "outputs": [{ "qty": "48" }] }),
    )
    .await;
    assert_eq!(dec(&last["body"]["usage_variance"]), -2.8);
    // 74.00 + 9.60 consumed, plus the 2.80 saved: 86.40.
    assert_eq!(p.level(&t, &mix).await, ("98".into(), 17640));
    assert_eq!(p.level(&t, &add).await, ("80.4".into(), 8040));
    assert_eq!(p.balance(&t, "5910").await, 1.2);
    let done = ok(
        &t,
        "document.get",
        json!({ "doc_type": "production_order", "id": id(&order) }),
    )
    .await;
    assert_eq!(done["status"], "completed");
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_reservation WHERE document_id = '{}'",
            id(&order)
        ))
        .await,
        0
    );

    // Reversing the order reverses both batches.
    let reversed = ok(&t, "production_order.reverse", json!({ "id": id(&order) })).await;
    assert_eq!(reversed["status"], "reversed");
    assert_eq!(p.level(&t, &mix).await, ("0".into(), 0));
    assert_eq!(p.level(&t, &raw).await, ("100".into(), 20000));
    assert_eq!(p.balance(&t, "5910").await, 0.0);
    assert_eq!(
        t.count(
            "SELECT count(*) FROM document WHERE doc_type = 'production_batch'
             AND status = 'reversed'"
        )
        .await,
        2
    );

    t.stop().await;
}

#[tokio::test]
async fn co_products_share_the_cost_by_the_bills_basis_and_by_products_take_their_credit() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let raw = p.item(&t, "RAW", "none").await;
    let a = p.item(&t, "PRIME", "none").await;
    let b = p.item(&t, "SECOND", "none").await;
    let w = p.item(&t, "REST", "none").await;
    p.stock(&t, &raw, "100", "2.00", json!([])).await;
    let bill = |code: &'static str, split: &'static str| {
        let a = a.clone();
        let raw = raw.clone();
        let t = &t;
        async move {
            let bom = t
                .create(
                    "bom",
                    json!({ "item_id": a, "code": code, "name": code, "output_qty": "10",
                            "cost_split": split, "sales_price": "2" }),
                )
                .await;
            t.create(
                "bom_line",
                json!({ "bom_id": bom, "item_id": raw, "qty": "10" }),
            )
            .await;
            bom
        }
    };

    // By sales value: 10 at 2 and 5 at 4 weigh the same. The by-product's
    // 2 at 1.00 come off the 20.00 consumed first.
    let bom = bill("SPLIT-SV", "sales_value").await;
    t.create(
        "bom_output",
        json!({ "bom_id": bom, "item_id": b, "kind": "co_product", "qty": "5",
                "sales_price": "4" }),
    )
    .await;
    t.create(
        "bom_output",
        json!({ "bom_id": bom, "item_id": w, "kind": "by_product", "qty": "2",
                "credit_value": "1" }),
    )
    .await;
    let order = p.order(&t, &bom, "10", json!({})).await;
    assert_eq!(order["body"]["outputs"].as_array().unwrap().len(), 2);
    let done = ok(&t, "production_order.complete", json!({ "id": id(&order) })).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(received(&t, &order, &a).await, 900);
    assert_eq!(received(&t, &order, &b).await, 900);
    assert_eq!(received(&t, &order, &w).await, 200);

    // By fixed share: the co-product takes 25 percent, the product the rest.
    let bom = bill("SPLIT-FS", "fixed_share").await;
    t.create(
        "bom_output",
        json!({ "bom_id": bom, "item_id": b, "kind": "co_product", "qty": "5",
                "cost_share": "25" }),
    )
    .await;
    let order = p.order(&t, &bom, "10", json!({})).await;
    ok(&t, "production_order.complete", json!({ "id": id(&order) })).await;
    assert_eq!(received(&t, &order, &a).await, 1500);
    assert_eq!(received(&t, &order, &b).await, 500);

    // By quantity, with actual quantities: 8 and 7 made from 10 consumed.
    let bom = bill("SPLIT-Q", "quantity").await;
    t.create(
        "bom_output",
        json!({ "bom_id": bom, "item_id": b, "kind": "co_product", "qty": "5" }),
    )
    .await;
    let order = p.order(&t, &bom, "10", json!({})).await;
    let components = order["body"]["components"].as_array().unwrap();
    ok(
        &t,
        "production_order.complete",
        json!({ "id": id(&order), "qty": "8",
                "components": [{ "line_id": components[0]["id"], "qty": "10" }],
                "outputs": [{ "item_id": b, "qty": "7" }] }),
    )
    .await;
    // The output is all of what was planned (15), so 10 is what the bill
    // expects: no variance; 20.00 split 8 to 7.
    assert_eq!(received(&t, &order, &a).await, 1067);
    assert_eq!(received(&t, &order, &b).await, 933);
    assert_eq!(p.balance(&t, "5910").await, 0.0);

    // A co-product's share is at most what is left of 100 percent.
    let bom = bill("SPLIT-BAD", "fixed_share").await;
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/bom_output",
            json!({ "bom_id": bom, "item_id": b, "kind": "co_product", "qty": "5",
                    "cost_share": "101" }),
        )
        .await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    // The product is not a secondary output of its own bill.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/bom_output",
            json!({ "bom_id": bom, "item_id": a, "qty": "5" }),
        )
        .await;
    assert_ne!(status, StatusCode::CREATED, "{body}");

    t.stop().await;
}

#[tokio::test]
async fn a_collect_order_receives_output_at_zero_or_a_provisional_cost() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let out = p.item(&t, "OUT", "none").await;
    let dimension = t
        .create(
            "dimension",
            json!({ "company_id": p.c.id, "code": "POOL", "name": "Pool" }),
        )
        .await;
    let pool = t
        .create(
            "dimension_value",
            json!({ "company_id": p.c.id, "dimension_id": dimension, "code": "G1",
                    "name": "Group 1", "start_date": "2026-01-01" }),
        )
        .await;
    // A bill with no components at all.
    let bom = t
        .create(
            "bom",
            json!({ "item_id": out, "code": "COLLECT", "name": "Collect" }),
        )
        .await;
    let order = p
        .order(&t, &bom, "1000", json!({ "cost_object_id": pool }))
        .await;
    assert_eq!(order["status"], "released", "{order}");
    assert_eq!(order["body"]["components"], json!([]));

    // A preview leaves nothing behind.
    let input = json!({ "order_id": id(&order), "date": "2026-03-20",
                        "outputs": [{ "qty": "100", "provisional_unit_cost": "0.50" }] });
    let (status, preview) = t
        .post(
            &t.admin,
            "/api/commands/production_order.report_batch?preview=true",
            input.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["preview"], true);
    assert_eq!(t.count("SELECT count(*) FROM production_batch").await, 0);

    // At a provisional 0.50, credited to the provisional cost account; a
    // retry with the same key changes nothing.
    let key = [("idempotency-key", "collect-1")];
    let send = || {
        t.send(
            "POST",
            "/api/commands/production_order.report_batch",
            Some(&t.admin),
            Some(input.clone()),
            &key,
        )
    };
    let (status, first) = send().await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, again) = send().await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(first["id"], again["id"]);
    assert_eq!(t.count("SELECT count(*) FROM production_batch").await, 1);
    assert_eq!(p.level(&t, &out).await, ("100".into(), 5000));
    assert_eq!(p.balance(&t, "5960").await, -50.0);

    // At zero, finishing the order.
    ok(
        &t,
        "production_order.report_batch",
        json!({ "order_id": id(&order), "date": "2026-04-02", "finish": true,
                "outputs": [{ "qty": "10" }] }),
    )
    .await;
    assert_eq!(p.level(&t, &out).await, ("110".into(), 5000));
    // Every receipt carries the cost object, for settlement.
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_entry WHERE item_id = '{out}' AND qty > 0
             AND cost_object_id = '{pool}'"
        ))
        .await,
        2
    );
    let rows = ok(
        &t,
        "production_batch.outputs",
        json!({ "company_id": p.c.id, "from": "2026-03-01", "to": "2026-03-31",
                "cost_object_id": pool }),
    )
    .await;
    let rows = rows["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(dec(&rows[0]["value"]), 50.0);
    assert_eq!(dec(&rows[0]["provisional_unit_cost"]), 0.5);
    assert_eq!(rows[0]["kind"], "main");
    let provisional = ok(
        &t,
        "production_batch.outputs",
        json!({ "company_id": p.c.id, "from": "2026-01-01", "to": "2026-12-31",
                "provisional_only": true }),
    )
    .await;
    assert_eq!(provisional["rows"].as_array().unwrap().len(), 1);

    t.stop().await;
}

#[tokio::test]
async fn each_batch_links_its_input_lots_to_its_output_lots_only() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let raw = p.item(&t, "LRAW", "lot").await;
    let prime = p.item(&t, "LPRIME", "lot").await;
    let side = p.item(&t, "LSIDE", "lot").await;
    p.stock(
        &t,
        &raw,
        "10",
        "1.00",
        json!([{ "lot": "L1", "qty": "5" }, { "lot": "L2", "qty": "5" }]),
    )
    .await;
    let bom = t
        .create(
            "bom",
            json!({ "item_id": prime, "code": "SORT", "name": "Sort" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": raw, "qty": "1" }),
    )
    .await;
    t.create(
        "bom_output",
        json!({ "bom_id": bom, "item_id": side, "kind": "co_product", "qty": "1" }),
    )
    .await;
    let order = p.order(&t, &bom, "10", json!({})).await;
    ok(
        &t,
        "production_order.report_batch",
        json!({ "order_id": id(&order), "date": "2026-03-16",
                "inputs": [{ "item_id": raw, "qty": "5", "lots": [{ "lot": "L1", "qty": "5" }] }],
                "outputs": [{ "qty": "5", "lots": [{ "lot": "P1", "qty": "5" }] },
                            { "item_id": side, "qty": "5",
                              "lots": [{ "lot": "C1", "qty": "5" }] }] }),
    )
    .await;
    // The second batch leaves the input's quantity to the bill: 5.
    ok(
        &t,
        "production_order.report_batch",
        json!({ "order_id": id(&order), "date": "2026-03-17", "finish": true,
                "inputs": [{ "item_id": raw, "lots": [{ "lot": "L2", "qty": "5" }] }],
                "outputs": [{ "qty": "5", "lots": [{ "lot": "P2", "qty": "5" }] },
                            { "item_id": side, "qty": "5",
                              "lots": [{ "lot": "C2", "qty": "5" }] }] }),
    )
    .await;
    let trace = |item: &str, lot: &str, direction: &str| {
        let input = json!({ "company_id": p.c.id, "item_id": item, "lot": lot,
                            "direction": direction });
        let t = &t;
        async move {
            let body = ok(t, "stock.trace", input).await;
            let mut lots: Vec<String> = body["lots"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["lot"].as_str().unwrap().to_owned())
                .collect();
            lots.sort();
            lots
        }
    };
    assert_eq!(trace(&raw, "L1", "forward").await, ["C1", "L1", "P1"]);
    assert_eq!(trace(&side, "C2", "backward").await, ["C2", "L2"]);

    t.stop().await;
}
