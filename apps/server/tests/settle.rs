//! Stock consumption (goods used up for a cost object, each line charged
//! to its own account), warehouses held by a party, and cost settlement:
//! a cost object's costs over a period settled into its output at actual
//! cost per unit.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

struct Fixture {
    c: Company,
    equity: String,
    inventory: String,
    materials: String,
    labour: String,
    building: String,
    provisional: String,
    settled: String,
    variance: String,
    cogs: String,
    job: String,
    herd: String,
    material: String,
    output: String,
    byproduct: String,
    main: String,
    silo: String,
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
    let equity = account("3000", "equity").await;
    let inventory = account("1300", "asset").await;
    let building = account("1700", "asset").await;
    let materials = account("6000", "expense").await;
    let labour = account("6100", "expense").await;
    let provisional = account("5900", "expense").await;
    let settled = account("5910", "expense").await;
    let variance = account("5950", "expense").await;
    let cogs = account("5000", "expense").await;
    t.inventory_rule(&c.id, &inventory).await;
    // Output received at a provisional value is credited to 5900.
    t.create(
        "account_rule",
        json!({ "company_id": c.id, "purpose": "provisional_cost", "account_id": provisional }),
    )
    .await;
    let job = t
        .create(
            "dimension",
            json!({ "company_id": c.id, "code": "JOB", "name": "Job" }),
        )
        .await;
    let herd = t
        .create(
            "dimension_value",
            json!({ "company_id": c.id, "dimension_id": job, "code": "H1", "name": "Pool one" }),
        )
        .await;
    let item = |code: &'static str| async move {
        t.create("item", json!({ "code": code, "name": code }))
            .await
    };
    let material = item("MAT").await;
    let output = item("OUT").await;
    let byproduct = item("BY").await;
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
    let silo = warehouse("SILO").await;
    let f = Fixture {
        c,
        equity,
        inventory,
        materials,
        labour,
        building,
        provisional,
        settled,
        variance,
        cogs,
        job,
        herd,
        material,
        output,
        byproduct,
        main,
        silo,
    };
    // 100 of the material at 2 in the silo.
    f.adjust(
        t,
        "2026-02-01",
        &f.equity,
        json!([{ "item_id": f.material, "warehouse_id": f.silo, "qty": "100", "unit_cost": "2" }]),
    )
    .await;
    f
}

impl Fixture {
    async fn adjust(&self, t: &TestApp, date: &str, offset: &str, lines: Value) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/stock_adjustment",
                json!({ "company_id": self.c.id, "doc_date": date, "body": {
                    "offset_account_id": offset, "lines": lines,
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

    async fn consumption(&self, t: &TestApp, token: &str, body: Value) -> (StatusCode, Value) {
        t.post(
            token,
            "/api/documents/stock_consumption",
            json!({ "company_id": self.c.id, "doc_date": "2026-03-10", "body": body }),
        )
        .await
    }

    async fn on_hand(&self, t: &TestApp, input: Value) -> Vec<Value> {
        let mut input = input;
        input["company_id"] = json!(self.c.id);
        let (status, body) = t.command(&t.admin, "stock.on_hand", input).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["rows"].as_array().unwrap().clone()
    }

    /// The value on hand of an item in a warehouse.
    async fn value_of(&self, t: &TestApp, item: &str, warehouse: &str) -> f64 {
        self.on_hand(t, json!({ "item_id": item, "warehouse_id": warehouse }))
            .await
            .first()
            .map_or(0.0, |r| dec(&r["value"]))
    }

    /// What the cost object collected per account, from gl.cost_objects.
    async fn collected(&self, t: &TestApp, account: &str) -> f64 {
        let (status, body) = t
            .command(
                &t.admin,
                "gl.cost_objects",
                json!({ "company_id": self.c.id, "dimension_id": self.job }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["cost_objects"][0]["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["account_id"] == account)
            .map_or(0.0, |a| dec(&a["amount"]))
    }

    fn settings(&self, extra: Value) -> Value {
        let mut settings = json!({
            "pool_accounts": [{ "account_id": self.materials }, { "account_id": self.labour }],
            "outputs": [{ "item_id": self.output },
                        { "item_id": self.byproduct, "weight": "0" }],
        });
        for (k, v) in extra.as_object().unwrap() {
            settings[k] = v.clone();
        }
        settings
    }

    /// Settle cost objects for a period with the default settings.
    async fn run_for(
        &self,
        t: &TestApp,
        objects: &[&str],
        from: &str,
        to: &str,
        extra: Value,
    ) -> (StatusCode, Value) {
        t.command(
            &t.admin,
            "cost_settlement.run",
            json!({ "company_id": self.c.id, "cost_object_ids": objects,
                    "period_from": from, "period_to": to, "settings": self.settings(extra) }),
        )
        .await
    }

    async fn preview(&self, t: &TestApp, settlement: &Value) -> Value {
        let (status, preview) = t
            .command(
                &t.admin,
                "cost_settlement.preview",
                json!({ "id": settlement }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        preview
    }

    /// Labour charged to a cost object.
    async fn labour(&self, t: &TestApp, date: &str, amount: &str, object: &str) -> Value {
        let (status, journal) = t
            .post(
                &t.admin,
                "/api/documents/journal_entry",
                json!({ "company_id": self.c.id, "doc_date": date, "body": { "lines": [
                    { "account_id": self.labour, "debit": amount,
                      "dimension_value_ids": [object] },
                    { "account_id": self.c.cash, "credit": amount }] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{journal}");
        let (status, body) = t
            .command(
                &t.admin,
                "journal_entry.post",
                json!({ "id": id(&journal) }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    async fn settlement_rules(&self, t: &TestApp) {
        t.create(
            "account_rule",
            json!({ "company_id": self.c.id, "purpose": "cost_settlement",
                    "account_id": self.settled }),
        )
        .await;
        t.create(
            "account_rule",
            json!({ "company_id": self.c.id, "purpose": "cost_settlement_variance",
                    "account_id": self.variance }),
        )
        .await;
    }

    async fn run(&self, t: &TestApp, extra: Value) -> (StatusCode, Value) {
        let mut extra = extra;
        let post = extra.as_object_mut().unwrap().remove("post");
        t.command(
            &t.admin,
            "cost_settlement.run",
            json!({ "company_id": self.c.id, "cost_object_ids": [self.herd],
                    "period_from": "2026-03-01", "period_to": "2026-03-31",
                    "post": post, "settings": self.settings(extra) }),
        )
        .await
    }
}

fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn gl_of(doc: &Value) -> Vec<Value> {
    doc["postings"][0]["entries"]["gl"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn amount_on(gl: &[Value], account: &str) -> f64 {
    gl.iter()
        .filter(|e| e["account_id"] == account)
        .map(|e| dec(&e["debit"]) - dec(&e["credit"]))
        .sum()
}

#[tokio::test]
async fn consumption_charges_each_line_to_its_account_and_cost_object() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // The default charge account, and one for the cost object (something
    // being built).
    t.create(
        "account_rule",
        json!({ "company_id": f.c.id, "purpose": "stock_consumption", "account_id": f.materials }),
    )
    .await;
    t.create(
        "account_rule",
        json!({ "company_id": f.c.id, "purpose": "stock_consumption", "account_id": f.building,
                "scope_type": "dimension_value", "scope_id": f.herd }),
    )
    .await;

    // A quantity must be above zero; an account another ledger keeps is refused.
    let (status, body) = f
        .consumption(
            &t,
            &t.admin,
            json!({ "lines": [
            { "item_id": f.material, "warehouse_id": f.silo, "qty": "-1" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = f
        .consumption(
            &t,
            &t.admin,
            json!({ "lines": [
            { "item_id": f.material, "warehouse_id": f.silo, "qty": "1",
              "account_id": f.inventory }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("inventory account"), "{body}");

    let (status, draft) = f
        .consumption(
            &t,
            &t.admin,
            json!({ "source_key": "day-2026-03-10", "lines": [
                { "item_id": f.material, "warehouse_id": f.silo, "qty": "30",
                  "cost_object_id": f.herd, "account_id": f.labour },
                { "item_id": f.material, "warehouse_id": f.silo, "qty": "10",
                  "cost_object_id": f.herd },
                { "item_id": f.material, "warehouse_id": f.silo, "qty": "5" },
            ]}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["body"]["source_key"], "day-2026-03-10");
    // One document per source key.
    let (status, body) = f
        .consumption(
            &t,
            &t.admin,
            json!({ "source_key": "day-2026-03-10", "lines": [] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, doc) = t
        .command(
            &t.admin,
            "stock_consumption.post",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["status"], "posted");
    assert_eq!(dec(&doc["summary"]["total_value"]), 90.0);
    let gl = gl_of(&doc);
    assert_eq!(amount_on(&gl, &f.labour), 60.0, "the line's own account");
    assert_eq!(
        amount_on(&gl, &f.building),
        20.0,
        "the rule for the cost object"
    );
    assert_eq!(amount_on(&gl, &f.materials), 10.0, "the default rule");
    assert_eq!(amount_on(&gl, &f.inventory), -90.0);
    // The stock movements and the charges carry the cost object.
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM stock_entry WHERE cost_object_id = '{}'",
            f.herd
        ))
        .await,
        2
    );
    assert_eq!(f.collected(&t, &f.labour).await, 60.0);
    assert_eq!(f.collected(&t, &f.building).await, 20.0);
    assert_eq!(f.collected(&t, &f.materials).await, 0.0);
    assert_eq!(f.value_of(&t, &f.material, &f.silo).await, 110.0);

    // Reversed, the goods come back at the value they left at.
    let (status, doc) = t
        .command(
            &t.admin,
            "stock_consumption.reverse",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    assert_eq!(doc["status"], "reversed");
    assert_eq!(f.value_of(&t, &f.material, &f.silo).await, 200.0);
    assert_eq!(f.collected(&t, &f.labour).await, 0.0);
    t.stop().await;
}

#[tokio::test]
async fn consumption_respects_holds() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let (status, draft) = f
        .consumption(
            &t,
            &t.admin,
            json!({ "account_id": f.materials, "lines": [
            { "item_id": f.material, "warehouse_id": f.silo, "qty": "10",
              "cost_object_id": f.herd }] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let hold = json!({ "item_id": f.material, "warehouse_id": f.silo,
                       "holder_type": "inspection", "holder_id": "I-1", "reason": "check" });
    let (status, body) = t.command(&t.admin, "stock_hold.place", hold.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "stock_consumption.post",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "held goods are not used: {body}");
    assert!(message(&body).contains("held"), "{body}");
    let (status, body) = t.command(&t.admin, "stock_hold.release", hold).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "stock_consumption.post",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Posting again changes nothing.
    let (status, again) = t
        .command(
            &t.admin,
            "stock_consumption.post",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["postings"].as_array().unwrap().len(), 1);
    t.stop().await;
}

#[tokio::test]
async fn a_program_drafts_one_consumption_per_record() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    t.create(
        "external_system",
        json!({ "code": "daily", "name": "Daily records" }),
    )
    .await;
    let (status, principal) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": "drafter", "name": "Drafter" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{principal}");
    let role = t
        .create(
            "role",
            json!({ "name": "drafting", "permissions": [
                "stock_consumption:create", "stock_consumption:read"] }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": principal["id"], "role_id": role, "company_id": f.c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": principal["id"], "key_systems": ["daily"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, issued) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": principal["id"], "name": "drafter", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{issued}");
    let token = issued["token"].as_str().unwrap().to_owned();
    let draft = || {
        json!({ "company_id": f.c.id, "doc_date": "2026-03-11",
                "$external_key": { "system": "daily", "id": "R-0311" },
                "body": { "source_key": "R-0311", "lines": [
                    { "item_id": f.material, "warehouse_id": f.silo, "qty": "4",
                      "cost_object_id": f.herd }] } })
    };
    let (status, first) = t
        .post(&token, "/api/documents/stock_consumption", draft())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, same) = t
        .post(&token, "/api/documents/stock_consumption", draft())
        .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["id"], first["id"]);
    // The program may draft but not post.
    let (status, body) = t
        .command(
            &token,
            "stock_consumption.post",
            json!({ "id": id(&first) }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn warehouses_held_by_a_party() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let vendor = t
        .create("vendor", json!({ "code": "PACK", "name": "Packer" }))
        .await;
    let (status, held) = t
        .post(
            &t.admin,
            "/api/entities/warehouse",
            json!({ "company_id": f.c.id, "code": "AT-PACK", "name": "At the packer",
                    "held_by_party_type": "vendor", "held_by_party_id": vendor }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{held}");
    // A party that does not exist, or a type without an id, is refused.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/warehouse",
            json!({ "company_id": f.c.id, "code": "BAD", "name": "Bad",
                    "held_by_party_type": "customer", "held_by_party_id": vendor }),
        )
        .await;
    assert_ne!(status, StatusCode::CREATED, "{body}");
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/warehouse",
            json!({ "company_id": f.c.id, "code": "BAD2", "name": "Bad",
                    "held_by_party_type": "vendor" }),
        )
        .await;
    assert_ne!(status, StatusCode::CREATED, "{body}");

    let (status, list) = t
        .get(
            &t.admin,
            &format!(
                "/api/entities/warehouse?company_id={}&held_by_party_id={vendor}",
                f.c.id
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let rows = list["items"]
        .as_array()
        .or(list["rows"].as_array())
        .unwrap();
    assert_eq!(rows.len(), 1, "{list}");
    assert_eq!(rows[0]["code"], "AT-PACK");

    // Own goods at the packer: still the company's stock, told apart.
    f.adjust(
        &t,
        "2026-02-02",
        &f.equity,
        json!([{ "item_id": f.material, "warehouse_id": id(&held), "qty": "5", "unit_cost": "2" }]),
    )
    .await;
    let elsewhere = f.on_hand(&t, json!({ "held_by_party": true })).await;
    assert_eq!(elsewhere.len(), 1);
    assert_eq!(elsewhere[0]["held_by_party_id"], json!(vendor));
    assert_eq!(elsewhere[0]["held_by_party_type"], "vendor");
    let own = f.on_hand(&t, json!({ "held_by_party": false })).await;
    assert_eq!(own.len(), 1);
    assert!(own[0]["held_by_party_id"].is_null());
    let by_party = f.on_hand(&t, json!({ "held_by_party_id": vendor })).await;
    assert_eq!(by_party.len(), 1);
    t.stop().await;
}

/// Costs collected on the cost object in March: 40 of the material (80)
/// and labour (120). Output: 100 received at a provisional 1 each, 10 of
/// a by-product at nothing; 40 of the output sold since.
async fn march(t: &TestApp, f: &Fixture) {
    let (status, draft) = f
        .consumption(
            t,
            &t.admin,
            json!({ "account_id": f.materials, "lines": [
            { "item_id": f.material, "warehouse_id": f.silo, "qty": "40",
              "cost_object_id": f.herd }] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, body) = t
        .command(
            &t.admin,
            "stock_consumption.post",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, journal) = t
        .post(
            &t.admin,
            "/api/documents/journal_entry",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-20", "body": { "lines": [
                { "account_id": f.labour, "debit": "120", "dimension_value_ids": [f.herd] },
                { "account_id": f.c.cash, "credit": "120" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{journal}");
    let (status, body) = t
        .command(
            &t.admin,
            "journal_entry.post",
            json!({ "id": id(&journal) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.adjust(
        t,
        "2026-03-25",
        &f.provisional,
        json!([{ "item_id": f.output, "warehouse_id": f.main, "qty": "100", "unit_cost": "1",
                 "cost_object_id": f.herd },
               { "item_id": f.byproduct, "warehouse_id": f.main, "qty": "10", "unit_cost": "0",
                 "cost_object_id": f.herd }]),
    )
    .await;
    f.adjust(
        t,
        "2026-03-28",
        &f.cogs,
        json!([{ "item_id": f.output, "warehouse_id": f.main, "qty": "-40" }]),
    )
    .await;
}

#[tokio::test]
async fn costs_settle_into_the_output_at_actual_cost() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    t.create(
        "account_rule",
        json!({ "company_id": f.c.id, "purpose": "cost_settlement", "account_id": f.settled }),
    )
    .await;
    t.create(
        "account_rule",
        json!({ "company_id": f.c.id, "purpose": "cost_settlement_variance",
                "account_id": f.variance }),
    )
    .await;
    // Nothing produced yet: nothing to settle into.
    let (status, body) = f.run(&t, json!({ "post": false })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let draft = body["settlements"][0]["id"].as_str().unwrap().to_owned();
    let (status, body) = t
        .command(&t.admin, "cost_settlement.preview", json!({ "id": draft }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("no output"), "{body}");

    march(&t, &f).await;
    let (status, preview) = t
        .command(&t.admin, "cost_settlement.preview", json!({ "id": draft }))
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(dec(&preview["cost"]), 200.0, "{preview}");
    assert_eq!(dec(&preview["output_qty"]), 100.0);
    assert_eq!(dec(&preview["unit_cost"]), 2.0);
    assert_eq!(dec(&preview["provisional_value"]), 100.0);
    assert_eq!(dec(&preview["to_settle"]), 100.0);
    let out = &preview["outputs"][0];
    assert_eq!(dec(&out["actual_value"]), 200.0);
    assert_eq!(dec(&out["kept_qty"]), 60.0);
    assert_eq!(dec(&out["revalued"]), 60.0);
    assert_eq!(dec(&preview["outputs"][1]["actual_value"]), 0.0);
    assert_eq!(dec(&preview["variance"]), 40.0);
    assert_eq!(preview["settlement_account_id"], json!(f.settled));
    // A preview posts nothing.
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 60.0);

    // Run again: the draft is used and posted, not a second one made.
    let (status, body) = f.run(&t, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settlements"][0]["id"], json!(draft));
    assert_eq!(body["settlements"][0]["status"], "posted");
    let (_, doc) = t
        .get(&t.admin, &format!("/api/documents/cost_settlement/{draft}"))
        .await;
    let gl = gl_of(&doc);
    assert_eq!(amount_on(&gl, &f.settled), -100.0);
    assert_eq!(amount_on(&gl, &f.inventory), 60.0);
    assert_eq!(amount_on(&gl, &f.variance), 40.0);
    assert_eq!(dec(&doc["summary"]["unit_cost"]), 2.0);
    // The 60 still on hand now stand at 2 each.
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 120.0);
    assert_eq!(f.collected(&t, &f.settled).await, -100.0);
    assert_eq!(f.collected(&t, &f.variance).await, 40.0);

    // Again: the same settlement, nothing new.
    let (status, body) = f.run(&t, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settlements"][0]["id"], json!(draft));
    assert_eq!(body["settlements"][0]["outcome"], "existing");
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 120.0);
    // An overlapping period is refused.
    let (status, other) = t
        .post(
            &t.admin,
            "/api/documents/cost_settlement",
            json!({ "company_id": f.c.id, "doc_date": "2026-04-15", "body": {
                "cost_object_id": f.herd, "period_from": "2026-03-15",
                "period_to": "2026-04-15",
                "pool_accounts": [{ "account_id": f.materials }],
                "outputs": [{ "item_id": f.output }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    let (status, body) = t
        .command(
            &t.admin,
            "cost_settlement.post",
            json!({ "id": id(&other) }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Reversed, the stock is back at its provisional value; settled again
    // at standard, only the variance is posted.
    let (status, body) = t
        .command(&t.admin, "cost_settlement.reverse", json!({ "id": draft }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "reversed");
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 60.0);
    let (status, body) = f.run(&t, json!({ "mode": "standard" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["settlements"][0]["outcome"], "created");
    assert_ne!(body["settlements"][0]["id"], json!(draft));
    let (status, preview) = t
        .command(
            &t.admin,
            "cost_settlement.preview",
            json!({ "id": body["settlements"][0]["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(dec(&preview["revalued"]), 0.0);
    assert_eq!(dec(&preview["variance"]), 100.0);
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 60.0);
    assert_eq!(f.collected(&t, &f.variance).await, 100.0);
    t.stop().await;
}

#[tokio::test]
async fn output_can_come_from_statistics_and_accounts_are_checked() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    march(&t, &f).await;
    let units = t
        .create(
            "statistical_account",
            json!({ "company_id": f.c.id, "code": "UNITS", "name": "Units made", "unit": "unit" }),
        )
        .await;
    let (status, journal) = t
        .post(
            &t.admin,
            "/api/documents/statistical_journal",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-31", "body": { "lines": [
                { "statistical_account_id": units, "qty": "50",
                  "dimension_value_ids": [f.herd] }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{journal}");
    let (status, body) = t
        .command(
            &t.admin,
            "statistical_journal.post",
            json!({ "id": id(&journal) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let draft = |settings: Value| {
        let mut body = f.settings(settings);
        body["cost_object_id"] = json!(f.herd);
        body["period_from"] = json!("2026-03-01");
        body["period_to"] = json!("2026-03-31");
        let company = f.c.id.clone();
        let t = &t;
        async move {
            t.post(
                &t.admin,
                "/api/documents/cost_settlement",
                json!({ "company_id": company, "doc_date": "2026-03-31", "body": body }),
            )
            .await
        }
    };
    // The settlement account cannot be in the pool.
    let (status, body) = draft(json!({ "settlement_account_id": f.materials })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Statistics need their account.
    let (status, body) = draft(json!({ "output_source": "statistics" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, doc) = draft(json!({ "output_source": "statistics",
                                     "statistical_account_id": units,
                                     "settlement_account_id": f.settled,
                                     "variance_account_id": f.variance }))
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    let (status, preview) = t
        .command(
            &t.admin,
            "cost_settlement.preview",
            json!({ "id": id(&doc) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    // 200 over 50 units: 4 each; the 100 received are worth 400.
    assert_eq!(dec(&preview["output_qty"]), 50.0);
    assert_eq!(dec(&preview["unit_cost"]), 4.0);
    assert_eq!(dec(&preview["outputs"][0]["actual_value"]), 400.0);
    // 60 of 100 still on hand: 60% of the 300 difference.
    assert_eq!(dec(&preview["revalued"]), 180.0);
    assert_eq!(dec(&preview["variance"]), -80.0);
    let (status, posted) = t
        .command(&t.admin, "cost_settlement.post", json!({ "id": id(&doc) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 240.0);
    let gl = gl_of(&posted);
    assert_eq!(amount_on(&gl, &f.settled), -100.0);
    assert_eq!(amount_on(&gl, &f.variance), -80.0);
    t.stop().await;
}

/// Only what was credited to provisional_cost is provisional; a by-product
/// of weight 0 keeps the value it was received at; a year-end close on
/// the pool accounts is not cost (the cost before it, never settled, is).
#[tokio::test]
async fn weightless_output_keeps_its_value_and_closes_are_not_cost() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.settlement_rules(&t).await;
    march(&t, &f).await;
    // 10 more of the by-product, received at a credit value of 1 each
    // (firm: not against provisional_cost).
    f.adjust(
        &t,
        "2026-03-26",
        &f.equity,
        json!([{ "item_id": f.byproduct, "warehouse_id": f.main, "qty": "10", "unit_cost": "1",
                 "cost_object_id": f.herd }]),
    )
    .await;
    // 50 of labour on the cost object in 2025, never settled, and the
    // year-end close of 2025 taking it off labour (by dimension set).
    t.create(
        "fiscal_period",
        json!({ "company_id": f.c.id, "name": "2025", "start_date": "2025-01-01",
                "end_date": "2025-12-31" }),
    )
    .await;
    let period: String = sqlx::query_scalar(
        "SELECT id::text FROM fiscal_period WHERE company_id = $1::text::uuid AND name = '2025'",
    )
    .bind(&f.c.id)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    f.labour(&t, "2025-12-15", "50", &f.herd).await;
    let (status, close) = t
        .post(
            &t.admin,
            "/api/documents/year_end_close",
            json!({ "company_id": f.c.id, "doc_date": "2025-12-31", "body": {
                "fiscal_period_id": period, "retained_earnings_account_id": f.equity } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{close}");
    let (status, body) = t
        .command(&t.admin, "year_end_close.post", json!({ "id": id(&close) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = f.run(&t, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let preview = f.preview(&t, &body["settlements"][0]["id"]).await;
    // March's 200 and 2025's unsettled 50; the close is not cost.
    assert_eq!(dec(&preview["cost"]), 250.0, "{preview}");
    assert_eq!(dec(&preview["received_value"]), 110.0);
    assert_eq!(dec(&preview["provisional_value"]), 100.0);
    assert_eq!(dec(&preview["firm_value"]), 10.0);
    assert_eq!(dec(&preview["shared_cost"]), 250.0);
    assert_eq!(dec(&preview["unit_cost"]), 2.5);
    let by = &preview["outputs"][1];
    assert_eq!(dec(&by["received_qty"]), 20.0);
    assert_eq!(dec(&by["actual_value"]), 10.0);
    assert_eq!(dec(&by["difference"]), 0.0);
    assert_eq!(dec(&by["revalued"]), 0.0);
    // 150 to settle: 60 of 100 still on hand take 90.
    assert_eq!(dec(&preview["to_settle"]), 150.0);
    assert_eq!(dec(&preview["revalued"]), 90.0);
    assert_eq!(dec(&preview["variance"]), 60.0);
    assert_eq!(f.value_of(&t, &f.byproduct, &f.main).await, 10.0);
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 150.0);
    t.stop().await;
}

/// A batch's material is firm value: it shares the cost with the pool and
/// is not written off; the batch cannot be reversed while settled.
#[tokio::test]
async fn material_a_batch_consumed_stays_in_the_output() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.settlement_rules(&t).await;
    // One of the output takes 0.4 of the material.
    let bom = t
        .create(
            "bom",
            json!({ "item_id": f.output, "code": "OUT-1", "name": "Out", "output_qty": "1" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": f.material, "qty": "0.4" }),
    )
    .await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/production_order",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-15", "body": {
                "bom_id": bom, "qty": "100", "warehouse_id": f.silo,
                "cost_object_id": f.herd } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, order) = t
        .command(
            &t.admin,
            "production_order.release",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{order}");
    // 40 of the material at 2: the 100 made are received at 80.
    let (status, batch) = t
        .command(
            &t.admin,
            "production_order.report_batch",
            json!({ "order_id": id(&order), "date": "2026-03-20",
                    "outputs": [{ "qty": "100" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{batch}");
    assert_eq!(f.value_of(&t, &f.output, &f.silo).await, 80.0);
    f.labour(&t, "2026-03-21", "120", &f.herd).await;

    let (status, body) = f.run(&t, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let preview = f.preview(&t, &body["settlements"][0]["id"]).await;
    assert_eq!(dec(&preview["cost"]), 120.0, "{preview}");
    assert_eq!(dec(&preview["provisional_value"]), 0.0);
    assert_eq!(dec(&preview["firm_value"]), 80.0);
    assert_eq!(dec(&preview["unit_cost"]), 2.0);
    assert_eq!(dec(&preview["to_settle"]), 120.0);
    assert_eq!(dec(&preview["revalued"]), 120.0);
    assert_eq!(dec(&preview["variance"]), 0.0);
    // Material and labour: 200 for the 100.
    assert_eq!(f.value_of(&t, &f.output, &f.silo).await, 200.0);

    // The batch is part of the settlement.
    let (status, body) = t
        .command(
            &t.admin,
            "production_batch.reverse",
            json!({ "id": id(&batch) }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        message(&body).contains("reverse the cost settlement first"),
        "{body}"
    );
    let settlement = body_id(&f, &t).await;
    let (status, body) = t
        .command(
            &t.admin,
            "cost_settlement.reverse",
            json!({ "id": settlement }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "production_batch.reverse",
            json!({ "id": id(&batch) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

/// The posted settlement of the fixture's cost object.
async fn body_id(f: &Fixture, t: &TestApp) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT d.id::text FROM cost_settlement s JOIN document d ON d.id = s.document_id
         WHERE s.cost_object_id = $1::text::uuid AND d.status = 'posted'",
    )
    .bind(&f.herd)
    .fetch_one(&t.pool)
    .await
    .unwrap()
}

/// Two cost objects whose output is the same item: stock on hand is
/// revalued once, by the first settled; the second's difference is
/// variance.
#[tokio::test]
async fn stock_on_hand_is_revalued_once_across_cost_objects() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.settlement_rules(&t).await;
    let other = t
        .create(
            "dimension_value",
            json!({ "company_id": f.c.id, "dimension_id": f.job, "code": "H2",
                    "name": "Pool two" }),
        )
        .await;
    for object in [&f.herd, &other] {
        f.adjust(
            &t,
            "2026-03-25",
            &f.provisional,
            json!([{ "item_id": f.output, "warehouse_id": f.main, "qty": "100",
                     "unit_cost": "1", "cost_object_id": object }]),
        )
        .await;
        f.labour(&t, "2026-03-20", "300", object).await;
    }
    // 100 of the 200 sold: 100 left, at 100.
    f.adjust(
        &t,
        "2026-03-28",
        &f.cogs,
        json!([{ "item_id": f.output, "warehouse_id": f.main, "qty": "-100" }]),
    )
    .await;
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 100.0);

    let (status, body) = f
        .run_for(
            &t,
            &[&f.herd, &other],
            "2026-03-01",
            "2026-03-31",
            json!({}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let first = f.preview(&t, &body["settlements"][0]["id"]).await;
    assert_eq!(dec(&first["outputs"][0]["kept_qty"]), 100.0, "{first}");
    assert_eq!(dec(&first["revalued"]), 200.0);
    let second = f.preview(&t, &body["settlements"][1]["id"]).await;
    assert_eq!(dec(&second["outputs"][0]["available_qty"]), 0.0, "{second}");
    assert_eq!(dec(&second["outputs"][0]["kept_qty"]), 0.0);
    assert_eq!(dec(&second["revalued"]), 0.0);
    assert_eq!(dec(&second["variance"]), 200.0);
    // The 100 on hand at 3 each, not 5.
    assert_eq!(f.value_of(&t, &f.output, &f.main).await, 300.0);
    t.stop().await;
}

/// A posting dated in a period already settled is settled by the next;
/// periods settle in order; receipts in a settled period cannot be
/// reversed; the pool cannot hold provisional or stock accounts.
#[tokio::test]
async fn late_postings_settle_next_and_settled_periods_hold() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    f.settlement_rules(&t).await;
    march(&t, &f).await;
    let (status, body) = f.run(&t, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 30 of labour dated in March, posted after March was settled.
    f.labour(&t, "2026-03-15", "30", &f.herd).await;
    let april = f
        .adjust(
            &t,
            "2026-04-10",
            &f.provisional,
            json!([{ "item_id": f.output, "warehouse_id": f.main, "qty": "50",
                     "unit_cost": "1", "cost_object_id": f.herd }]),
        )
        .await;
    f.labour(&t, "2026-04-20", "70", &f.herd).await;
    let (status, body) = f
        .run_for(&t, &[&f.herd], "2026-04-01", "2026-04-30", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let preview = f.preview(&t, &body["settlements"][0]["id"]).await;
    // March's 200 settled already; the late 30 and April's 70 now.
    assert_eq!(dec(&preview["cost"]), 100.0, "{preview}");
    assert_eq!(dec(&preview["unit_cost"]), 2.0);

    // The April receipt is part of April's settlement.
    let (status, body) = t
        .command(
            &t.admin,
            "stock_adjustment.reverse",
            json!({ "id": id(&april) }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        message(&body).contains("reverse the cost settlement first"),
        "{body}"
    );

    // An earlier period after a later one is refused.
    let draft = |settings: Value, from: &str, to: &str| {
        let mut body = f.settings(settings);
        body["cost_object_id"] = json!(f.herd);
        body["period_from"] = json!(from);
        body["period_to"] = json!(to);
        let company = f.c.id.clone();
        let t = &t;
        async move {
            t.post(
                &t.admin,
                "/api/documents/cost_settlement",
                json!({ "company_id": company, "doc_date": "2026-02-28", "body": body }),
            )
            .await
        }
    };
    let (status, feb) = draft(json!({}), "2026-02-01", "2026-02-28").await;
    assert_eq!(status, StatusCode::CREATED, "{feb}");
    let (status, body) = t
        .command(&t.admin, "cost_settlement.post", json!({ "id": id(&feb) }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(message(&body).contains("later period"), "{body}");

    // Neither the provisional_cost account nor an inventory account can
    // be in the pool.
    for account in [&f.provisional, &f.inventory] {
        let (status, body) = draft(
            json!({ "pool_accounts": [{ "account_id": account }] }),
            "2026-05-01",
            "2026-05-31",
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("cannot be in the pool"), "{body}");
    }
    t.stop().await;
}
