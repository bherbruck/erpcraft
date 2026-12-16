//! Policies that set a value: a tolerance, a default, an adjustment. A
//! value point's rules have effect `value` and an expression for it,
//! worked out with exact decimals; the first rule that applies sets it,
//! or every one counts when the point combines by min, max or sum.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use erpcraft_kernel::JsonSchema;
use erpcraft_kernel::async_trait;
use erpcraft_kernel::policy::Combine;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, Module, PolicyPoint, Result, command,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const ADJUSTMENT: &str = "sample.adjustment";
const METHOD: &str = "sample.method";
const DAYS: &str = "sample.days";
const TOLERANCE: &str = "purchase_receipt.over_receipt_tolerance";

/// A module that asks value points: an adjustment to a unit price that
/// adds up from several rules, a choice and a whole number.
struct Sample;

impl Module for Sample {
    fn name(&self) -> &'static str {
        "sample"
    }

    fn policies(&self) -> Vec<PolicyPoint> {
        vec![
            PolicyPoint::new(
                ADJUSTMENT,
                "What a unit price is adjusted by, from measurements.",
            )
            .text("grade", "The grade measured")
            .number("price", "The unit price before adjustment")
            .as_unit_price(None)
            .number("moisture", "Moisture measured, in percent")
            .as_percent()
            .yields_unit_price("0", None)
            .combined_by(Combine::Sum),
            PolicyPoint::new(METHOD, "How something is done.")
                .text("group", "The group")
                .yields_choice(&["first", "second"], "first"),
            PolicyPoint::new(DAYS, "How many days.")
                .text("group", "The group")
                .yields_integer(30)
                .combined_by(Combine::Max),
        ]
    }

    fn commands(&self) -> Vec<std::sync::Arc<dyn DynCommand>> {
        vec![command(Ask)]
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "erpcraft_kernel::schemars")]
struct AskInput {
    /// The company.
    company_id: Uuid,
    /// The point.
    point: String,
    /// The facts.
    facts: Value,
}

struct Ask;

#[async_trait]
impl Command for Ask {
    type Input = AskInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query("sample.ask", "Ask a value point.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AskInput) -> Result<Value> {
        let value = ctx
            .policy_value(&input.point, input.company_id, input.facts)
            .await?;
        Ok(json!({ "value": value.value, "rules": value.rule_ids, "default": value.is_default() }))
    }
}

async fn rule(t: &TestApp, data: Value) -> (StatusCode, Value) {
    t.post(&t.admin, "/api/entities/policy_rule", data).await
}

async fn saved(t: &TestApp, data: Value) -> String {
    let (status, body) = rule(t, data).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    id(&body)
}

async fn refused(t: &TestApp, data: Value) -> String {
    let (status, body) = rule(t, data).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    body["error"]["message"].as_str().unwrap().to_owned()
}

async fn ask(t: &TestApp, company: &str, point: &str, facts: Value) -> (StatusCode, Value) {
    t.command(
        &t.admin,
        "sample.ask",
        json!({ "company_id": company, "point": point, "facts": facts }),
    )
    .await
}

fn measured(grade: &str, price: &str, moisture: &str) -> Value {
    json!({ "grade": grade, "price": price, "moisture": moisture })
}

#[tokio::test]
async fn value_rules_add_up_exactly() {
    let t = TestApp::start_with(|b| b.module(Sample)).await;
    let c = t.company("ACME", "USD").await;

    // Nothing configured: the default.
    let (status, body) = ask(&t, &c.id, ADJUSTMENT, measured("A", "10.10", "12")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "value": "0", "rules": [], "default": true }));

    // A discount for grade B, and one per point of moisture over 14:
    // they add up. The rule of another company does not count.
    let grade = saved(
        &t,
        json!({ "company_id": c.id, "point": ADJUSTMENT, "effect": "value",
                "condition": "facts.grade == 'B'", "value": "-0.10", "priority": 10 }),
    )
    .await;
    let moisture = saved(
        &t,
        json!({ "company_id": c.id, "point": ADJUSTMENT, "effect": "value", "condition": null,
                "value": "facts.moisture > 14 ? (facts.moisture - 14) * facts.price * -0.01 : null",
                "priority": 20 }),
    )
    .await;
    let other = t.company("OTHER", "USD").await;
    saved(
        &t,
        json!({ "company_id": other.id, "point": ADJUSTMENT, "effect": "value",
                "condition": null, "value": "100" }),
    )
    .await;

    let (_, body) = ask(&t, &c.id, ADJUSTMENT, measured("A", "10.10", "12")).await;
    assert_eq!(body["value"], "0");
    assert_eq!(body["default"], true);
    let (_, body) = ask(&t, &c.id, ADJUSTMENT, measured("B", "10.10", "12")).await;
    assert_eq!(body["value"], "-0.1");
    assert_eq!(body["rules"], json!([grade]));
    // 0.3 points over at 10.10: -0.0303, and -0.10 for grade B. Floats
    // would give -0.13030000000000003 before rounding.
    let (_, body) = ask(&t, &c.id, ADJUSTMENT, measured("B", "10.10", "14.3")).await;
    assert_eq!(body["value"], "-0.1303", "{body}");
    assert_eq!(body["rules"], json!([grade, moisture]));
    // A long exact decimal stays exact, rounded to the point's six places.
    let (_, body) = ask(
        &t,
        &c.id,
        ADJUSTMENT,
        measured("A", "1234567890.123456789", "15"),
    )
    .await;
    assert_eq!(body["value"], "-12345678.901235", "{body}");
}

#[tokio::test]
async fn the_first_rule_sets_a_choice_and_max_combines_numbers() {
    let t = TestApp::start_with(|b| b.module(Sample)).await;
    let c = t.company("ACME", "USD").await;
    saved(
        &t,
        json!({ "company_id": c.id, "point": METHOD, "effect": "value",
                "condition": "facts.group == 'X'", "value": "'second'", "priority": 10 }),
    )
    .await;
    saved(
        &t,
        json!({ "company_id": null, "point": METHOD, "effect": "value",
                "condition": null, "value": "'first'", "priority": 20 }),
    )
    .await;
    let (_, body) = ask(&t, &c.id, METHOD, json!({ "group": "X" })).await;
    assert_eq!(body["value"], "second");
    assert_eq!(body["rules"].as_array().unwrap().len(), 1);
    let (_, body) = ask(&t, &c.id, METHOD, json!({ "group": "Y" })).await;
    assert_eq!(body["value"], "first");
    assert_eq!(body["default"], false);

    for days in ["45", "60", "facts.group == 'X' ? 90 : 10"] {
        saved(
            &t,
            json!({ "company_id": c.id, "point": DAYS, "effect": "value",
                    "condition": null, "value": days }),
        )
        .await;
    }
    let (_, body) = ask(&t, &c.id, DAYS, json!({ "group": "X" })).await;
    assert_eq!(body["value"], 90);
    let (_, body) = ask(&t, &c.id, DAYS, json!({ "group": "Y" })).await;
    assert_eq!(body["value"], 60);
}

#[tokio::test]
async fn a_rule_is_checked_against_its_point_and_a_broken_one_stops_the_command() {
    let t = TestApp::start_with(|b| b.module(Sample)).await;
    let c = t.company("ACME", "USD").await;

    // A value point's rules set a value; others' do not.
    let why = refused(
        &t,
        json!({ "point": ADJUSTMENT, "effect": "allow", "condition": null }),
    )
    .await;
    assert!(why.contains("sets a value"), "{why}");
    let why = refused(
        &t,
        json!({ "point": ADJUSTMENT, "effect": "value", "condition": null }),
    )
    .await;
    assert!(why.contains("says it in 'value'"), "{why}");
    let why = refused(
        &t,
        json!({ "point": "posting.date", "effect": "value", "condition": null, "value": "1" }),
    )
    .await;
    assert!(why.contains("decides"), "{why}");
    // The value reads only the point's facts, and a literal must fit.
    let why = refused(
        &t,
        json!({ "point": ADJUSTMENT, "effect": "value", "condition": null,
                "value": "facts.weight * 2" }),
    )
    .await;
    assert!(why.contains("supplies no fact 'weight'"), "{why}");
    let why = refused(
        &t,
        json!({ "point": METHOD, "effect": "value", "condition": null, "value": "'third'" }),
    )
    .await;
    assert!(why.contains("sets one of first, second"), "{why}");
    let why = refused(
        &t,
        json!({ "point": DAYS, "effect": "value", "condition": null, "value": "1.5" }),
    )
    .await;
    assert!(why.contains("sets a whole number"), "{why}");

    // A value that cannot be worked out stops the command, naming the
    // rule, instead of going on with another value.
    let broken = saved(
        &t,
        json!({ "company_id": c.id, "point": ADJUSTMENT, "effect": "value", "condition": null,
                "value": "facts.price / (facts.moisture - 14)" }),
    )
    .await;
    // A value alone cannot be checked against the point's facts.
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/policy_rule/{broken}"),
            json!({ "value": "1" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("send 'point' together with 'value'")
    );
    let (status, body) = ask(&t, &c.id, ADJUSTMENT, measured("A", "10", "14")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains(&broken), "{message}");
    assert!(message.contains("division by zero"), "{message}");
    // A text where a number is set, likewise.
    let (status, _) = t
        .patch(
            &t.admin,
            &format!("/api/entities/policy_rule/{broken}"),
            json!({ "point": ADJUSTMENT, "effect": "value", "condition": null,
                    "value": "facts.grade" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = ask(&t, &c.id, ADJUSTMENT, measured("A", "10", "14")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not a text")
    );
}

#[tokio::test]
async fn a_rule_is_not_moved_between_a_value_point_and_one_that_decides() {
    let t = TestApp::start_with(|b| b.module(Sample)).await;
    let c = t.company("ACME", "USD").await;
    let value_rule = saved(
        &t,
        json!({ "company_id": c.id, "point": ADJUSTMENT, "effect": "value", "condition": null,
                "value": "1" }),
    )
    .await;
    let deciding = saved(
        &t,
        json!({ "company_id": c.id, "point": "posting.date", "effect": "allow",
                "condition": null }),
    )
    .await;
    let patch = |id: &str, data: Value| {
        let path = format!("/api/entities/policy_rule/{id}");
        let t = &t;
        async move { t.patch(&t.admin, &path, data).await }
    };
    let message = |body: &Value| body["error"]["message"].as_str().unwrap_or("").to_owned();

    // A value rule moved onto a point that decides: the point alone is
    // refused, and with its effect the effect is checked.
    let (status, body) = patch(
        &value_rule,
        json!({ "point": "posting.date", "condition": null }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "effect", "{body}");
    let (status, body) = patch(
        &value_rule,
        json!({ "point": "posting.date", "effect": "value", "condition": null, "value": "1" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("decides"), "{body}");
    // The reverse: a deciding rule moved onto a value point.
    let (status, body) = patch(&deciding, json!({ "point": ADJUSTMENT, "condition": null })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = patch(
        &deciding,
        json!({ "point": ADJUSTMENT, "effect": "allow", "condition": null }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("sets a value"), "{body}");
    // Nor is the effect changed without the point.
    let (status, body) = patch(&value_rule, json!({ "effect": "allow", "value": null })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "point", "{body}");
    // Both are as they were.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT point, effect FROM policy_rule WHERE id IN ($1::uuid, $2::uuid) ORDER BY effect",
    )
    .bind(&value_rule)
    .bind(&deciding)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("posting.date".to_owned(), "allow".to_owned()),
            (ADJUSTMENT.to_owned(), "value".to_owned()),
        ]
    );
    // Other fields change as ever.
    let (status, body) = patch(&deciding, json!({ "priority": 5 })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn meta_describe_lists_what_a_value_point_sets() {
    let t = TestApp::start_with(|b| b.module(Sample)).await;
    let (status, meta) = t.get(&t.admin, "/api/meta?module=sample").await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    let point = meta["policies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == ADJUSTMENT)
        .unwrap();
    assert_eq!(point["value"]["type"], "decimal");
    assert_eq!(point["value"]["combine"], "sum");
    assert_eq!(point["value"]["default"], "0");
    assert_eq!(point["value"]["decimal"]["role"], "unit_price");
    assert_eq!(point["approvable"], false);
    let (_, meta) = t.get(&t.admin, "/api/meta?module=purchasing").await;
    let tolerance = meta["policies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == TOLERANCE)
        .unwrap();
    assert_eq!(tolerance["value"]["type"], "decimal");
    assert_eq!(tolerance["value"]["decimal"]["role"], "percent");
    // A deciding point has no value.
    let (_, meta) = t.get(&t.admin, "/api/meta?module=kernel").await;
    let posting = meta["policies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "posting.date")
        .unwrap();
    assert!(posting.get("value").is_none());
}

// ------------------------------------------------- over-receipt tolerance

struct Buying {
    company: String,
    vendor: String,
    item: String,
    warehouse: String,
}

async fn buying(t: &TestApp) -> Buying {
    let c = t.company("ACME", "USD").await;
    let item = t
        .create("item", json!({ "code": "PART", "name": "Part" }))
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "V001", "name": "Parts Inc" }))
        .await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let account = |code: &'static str, name: &'static str, kind: &'static str| {
        let company = c.id.clone();
        async move {
            t.create(
                "account",
                json!({ "company_id": company, "code": code, "name": name, "account_type": kind }),
            )
            .await
        }
    };
    let inventory = account("1300", "Inventory", "asset").await;
    let payable = account("2000", "Accounts payable", "liability").await;
    let grni = account("2100", "Goods received not invoiced", "liability").await;
    let variance = account("5200", "Purchase price variance", "expense").await;
    t.create(
        "purchasing_settings",
        json!({ "company_id": c.id, "grni_account_id": grni, "payable_account_id": payable,
                "price_variance_account_id": variance }),
    )
    .await;
    t.inventory_rule(&c.id, &inventory).await;
    Buying {
        company: c.id,
        vendor,
        item,
        warehouse,
    }
}

impl Buying {
    async fn order(&self, t: &TestApp, qty: &str) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/purchase_order",
                json!({ "company_id": self.company, "doc_date": "2026-03-15", "body": {
                    "vendor_id": self.vendor,
                    "lines": [{ "item_id": self.item, "warehouse_id": self.warehouse,
                                "qty": qty, "unit_price": "2" }],
                }}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, order) = t
            .command(
                &t.admin,
                "purchase_order.approve",
                json!({ "id": id(&draft) }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{order}");
        order
    }

    async fn receive(&self, t: &TestApp, order: &Value, qty: &str) -> (StatusCode, Value) {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/purchase_receipt",
                json!({ "company_id": self.company, "doc_date": "2026-03-15", "body": {
                    "purchase_order_id": order["id"],
                    "lines": [{ "order_line_id": order["body"]["lines"][0]["id"], "qty": qty }],
                }}),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        t.command(
            &t.admin,
            "purchase_receipt.post",
            json!({ "id": id(&draft) }),
        )
        .await
    }
}

#[tokio::test]
async fn an_over_receipt_tolerance_accepts_a_little_more_than_was_ordered() {
    let t = TestApp::start().await;
    let b = buying(&t).await;

    // Without a tolerance, one more than ordered is refused, as before.
    let order = b.order(&t, "100").await;
    let (status, body) = b.receive(&t, &order, "101").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // 2% for everyone, 5% from this vendor: the first rule that applies.
    saved(
        &t,
        json!({ "company_id": b.company, "point": TOLERANCE, "effect": "value",
                "condition": "facts.vendor_code == 'V001' && facts.item_code == 'PART'",
                "value": "5", "priority": 10 }),
    )
    .await;
    saved(
        &t,
        json!({ "company_id": b.company, "point": TOLERANCE, "effect": "value",
                "condition": null, "value": "2", "priority": 20 }),
    )
    .await;
    let (status, body) = b.receive(&t, &order, "105").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "posted");

    // Beyond it, the over-receipt point decides, and refuses by default.
    let order = b.order(&t, "100").await;
    let (status, body) = b.receive(&t, &order, "105.5").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = b.receive(&t, &order, "100").await;
    assert_eq!(status, StatusCode::OK);
}
