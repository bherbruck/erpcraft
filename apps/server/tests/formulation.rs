//! Recipes (K8): bills in force by date and site with versions, item
//! properties fed by inspections, recipe specifications, and least-cost
//! formulation saved as a new bill version.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn item(t: &TestApp, code: &str) -> String {
    t.create("item", json!({ "code": code, "name": code }))
        .await
}

async fn deliver(t: &TestApp) {
    erpcraft_kernel::outbox::deliver_batch(&t.kernel, 500)
        .await
        .unwrap();
}

fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn the_bill_in_force_by_date_and_site_is_what_an_order_releases() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let base = item(&t, "BASE").await;
    let addin = item(&t, "ADDIN").await;
    let product = item(&t, "BLEND").await;
    let site = t
        .create(
            "site",
            json!({ "company_id": c.id, "code": "NORTH", "name": "North plant" }),
        )
        .await;
    let north = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "N1", "name": "North", "site_id": site }),
        )
        .await;
    let south = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "S1", "name": "South" }),
        )
        .await;
    // Version 1: no dates, every site.
    let v1 = t
        .create(
            "bom",
            json!({ "item_id": product, "code": "BLEND-1", "name": "Blend", "output_qty": "10" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": v1, "item_id": base, "qty": "10" }),
    )
    .await;
    // Version 2 from April, new lines: version 1 ends on March 31.
    let v2 = ok(
        &t,
        "bom.create_version",
        json!({
            "supersedes_id": v1, "code": "BLEND-2", "valid_from": "2026-04-01",
            "lines": [{ "item_id": base, "qty": "8" }, { "item_id": addin, "qty": "2" }],
        }),
    )
    .await;
    assert_eq!(v2["version"], 2, "{v2}");
    assert_eq!(v2["supersedes_id"], json!(v1));
    let (status, old) = t.get(&t.admin, &format!("/api/entities/bom/{v1}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(old["valid_to"], "2026-03-31", "{old}");
    // The north site's own version from May, copying version 2's lines;
    // version 2 holds on elsewhere.
    let north_bill = ok(
        &t,
        "bom.create_version",
        json!({ "supersedes_id": id(&v2), "code": "BLEND-2N", "valid_from": "2026-05-01",
                "site_id": site }),
    )
    .await;
    assert_eq!(north_bill["version"], 3);
    let lines = t
        .count(&format!(
            "SELECT count(*) FROM bom_line WHERE bom_id = '{}'",
            id(&north_bill)
        ))
        .await;
    assert_eq!(lines, 2, "the lines are copied");
    let (_, v2_now) = t
        .get(&t.admin, &format!("/api/entities/bom/{}", id(&v2)))
        .await;
    assert!(
        v2_now["valid_to"].is_null(),
        "another site's version ends nothing"
    );

    let in_force = |on: &'static str, warehouse: Option<String>| {
        let mut input = json!({ "item_id": product, "on": on });
        if let Some(w) = warehouse {
            input["warehouse_id"] = json!(w);
        }
        let t = &t;
        async move { ok(t, "bom.in_force", input).await["bill"]["code"].clone() }
    };
    assert_eq!(in_force("2026-03-15", None).await, "BLEND-1");
    assert_eq!(in_force("2026-04-15", None).await, "BLEND-2");
    assert_eq!(in_force("2026-05-15", None).await, "BLEND-2");
    assert_eq!(
        in_force("2026-05-15", Some(north.clone())).await,
        "BLEND-2N"
    );
    assert_eq!(in_force("2026-05-15", Some(south.clone())).await, "BLEND-2");

    // Orders drafted against version 1 release the version in force.
    let release = |date: &'static str, warehouse: String| {
        let t = &t;
        let company = c.id.clone();
        let bill = v1.clone();
        async move {
            let (status, draft) = t
                .post(
                    &t.admin,
                    "/api/documents/production_order",
                    json!({
                        "company_id": company, "doc_date": date,
                        "body": { "bom_id": bill, "qty": "20", "warehouse_id": warehouse },
                    }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{draft}");
            t.command(
                &t.admin,
                "production_order.release",
                json!({ "id": id(&draft) }),
            )
            .await
        }
    };
    let (status, march) = release("2026-03-15", south.clone()).await;
    assert_eq!(status, StatusCode::OK, "{march}");
    assert_eq!(march["body"]["bom_id"], json!(v1));
    assert_eq!(march["body"]["components"].as_array().unwrap().len(), 1);
    let (status, april) = release("2026-04-15", south.clone()).await;
    assert_eq!(status, StatusCode::OK, "{april}");
    assert_eq!(april["body"]["bom_id"], v2["id"]);
    let components = april["body"]["components"].as_array().unwrap();
    assert_eq!(components.len(), 2);
    assert_eq!(dec(&components[0]["qty"]), 16.0, "{april}");
    let (status, may) = release("2026-05-15", north.clone()).await;
    assert_eq!(status, StatusCode::OK, "{may}");
    assert_eq!(may["body"]["bom_id"], north_bill["id"]);

    // A released order keeps what it took when the bill changes.
    ok(
        &t,
        "bom.create_version",
        json!({ "supersedes_id": id(&v2), "code": "BLEND-3", "valid_from": "2026-04-10",
                "end_superseded": false,
                "lines": [{ "item_id": base, "qty": "5" }] }),
    )
    .await;
    let (_, kept) = t
        .get(
            &t.admin,
            &format!("/api/documents/production_order/{}", id(&april)),
        )
        .await;
    assert_eq!(kept["body"]["components"].as_array().unwrap().len(), 2);

    // A chain with no version in force on the day refuses the release.
    let later = t
        .create(
            "bom",
            json!({ "item_id": product, "code": "BLEND-X", "name": "Blend next year",
                    "valid_from": "2027-01-01" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": later, "item_id": base, "qty": "1" }),
    )
    .await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/production_order",
            json!({
                "company_id": c.id, "doc_date": "2026-06-01",
                "body": { "bom_id": later, "qty": "1", "warehouse_id": south },
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, body) = t
        .command(
            &t.admin,
            "production_order.release",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("in force"), "{body}");

    // A version starting before the bill it supersedes is refused.
    let (status, body) = t
        .command(
            &t.admin,
            "bom.create_version",
            json!({ "supersedes_id": later, "code": "BLEND-Y", "valid_from": "2026-12-01" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn property_values_hold_from_their_day_and_inspections_set_them() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let grain = item(&t, "GRAIN").await;
    t.create(
        "item_property",
        json!({ "code": "PROTEIN", "name": "Protein", "unit": "%" }),
    )
    .await;
    let record = |value: &'static str, as_of: &'static str| {
        let t = &t;
        let grain = grain.clone();
        async move {
            ok(
                t,
                "item_property.record",
                json!({ "item_id": grain, "property": "PROTEIN", "value": value, "as_of": as_of }),
            )
            .await
        }
    };
    record("10", "2026-01-01").await;
    record("12", "2026-03-01").await;
    let value_on = |on: &'static str| {
        let t = &t;
        let grain = grain.clone();
        async move {
            let rows = ok(
                t,
                "item_property.values",
                json!({ "item_ids": [grain], "on": on }),
            )
            .await["rows"]
                .clone();
            rows.as_array().unwrap().first().cloned()
        }
    };
    assert!(value_on("2025-12-31").await.is_none());
    assert_eq!(dec(&value_on("2026-02-01").await.unwrap()["value"]), 10.0);
    assert_eq!(dec(&value_on("2026-04-01").await.unwrap()["value"]), 12.0);
    let (status, body) = t
        .command(
            &t.admin,
            "item_property.record",
            json!({ "item_id": grain, "property": "NOPE", "value": "1" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Only the system records values from an inspection or an import.
    for source in ["inspection", "Import"] {
        let (status, body) = t
            .command(
                &t.admin,
                "item_property.record",
                json!({ "item_id": grain, "property": "PROTEIN", "value": "99",
                        "source": source, "source_ref": "forged" }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(message(&body).contains("recorded by the system"), "{body}");
    }

    // An inspection whose characteristic names the property records the
    // mean of its results once the pass has committed; a second completion
    // adds nothing.
    let plan = t
        .create(
            "inspection_plan",
            json!({ "company_id": c.id, "code": "GRAIN-LAB", "name": "Grain lab",
                    "item_id": grain, "stage": "in_process", "sample_size": 2 }),
        )
        .await;
    let protein = t
        .create(
            "inspection_characteristic",
            json!({ "plan_id": plan, "name": "protein", "nominal": "11",
                    "tolerance_minus": "2", "tolerance_plus": "2", "unit": "%",
                    "property_code": "PROTEIN" }),
        )
        .await;
    // A second characteristic measuring the same property: each records
    // its own value.
    let again = t
        .create(
            "inspection_characteristic",
            json!({ "plan_id": plan, "name": "protein again", "nominal": "11",
                    "tolerance_minus": "2", "tolerance_plus": "2", "unit": "%",
                    "property_code": "PROTEIN", "position": 2 }),
        )
        .await;
    let opened = ok(
        &t,
        "inspection.open",
        json!({ "company_id": c.id, "plan_id": plan, "item_id": grain, "stage": "in_process" }),
    )
    .await;
    let i = id(&opened);
    ok(
        &t,
        "inspection.record",
        json!({ "id": i, "results": [
            { "characteristic_id": protein, "sample_no": 1, "value": "11" },
            { "characteristic_id": protein, "sample_no": 2, "value": "12" },
            { "characteristic_id": again, "sample_no": 1, "value": "12" },
            { "characteristic_id": again, "sample_no": 2, "value": "12" },
        ] }),
    )
    .await;
    // With nobody to record them as, a pass that sets properties is
    // refused up front.
    let (status, body) = t
        .command(&t.admin, "inspection.complete", json!({ "id": i }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(message(&body).contains("quality.configure"), "{body}");
    let admin: uuid::Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind(common::ADMIN_EMAIL)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    ok(
        &t,
        "quality.configure",
        json!({ "company_id": c.id, "run_as_id": admin }),
    )
    .await;
    // A pass whose characteristic names no property, or an inactive one,
    // is refused up front.
    t.create(
        "item_property",
        json!({ "code": "RETIRED", "name": "Retired", "active": false }),
    )
    .await;
    for (code, why) in [("NOPE", "no item property"), ("RETIRED", "not active")] {
        let bad_plan = t
            .create(
                "inspection_plan",
                json!({ "company_id": c.id, "code": format!("LAB-{code}"), "name": "Lab",
                        "item_id": grain, "stage": "in_process", "sample_size": 1 }),
            )
            .await;
        let bad = t
            .create(
                "inspection_characteristic",
                json!({ "plan_id": bad_plan, "name": "bad", "nominal": "1",
                        "tolerance_minus": "1", "tolerance_plus": "1",
                        "property_code": code }),
            )
            .await;
        let opened = ok(
            &t,
            "inspection.open",
            json!({ "company_id": c.id, "plan_id": bad_plan, "item_id": grain,
                    "stage": "in_process" }),
        )
        .await;
        ok(
            &t,
            "inspection.record",
            json!({ "id": id(&opened), "results": [
                { "characteristic_id": bad, "sample_no": 1, "value": "1" },
            ] }),
        )
        .await;
        let (status, body) = t
            .command(
                &t.admin,
                "inspection.complete",
                json!({ "id": id(&opened) }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(message(&body).contains(why), "{body}");
    }
    let passed = ok(&t, "inspection.complete", json!({ "id": i })).await;
    assert_eq!(passed["status"], "passed", "{passed}");
    let counted = format!(
        "SELECT count(*) FROM item_property_value
         WHERE item_id = '{grain}' AND source = 'inspection'"
    );
    let from_inspection = || t.count(&counted);
    assert_eq!(from_inspection().await, 0, "not until the pass committed");
    deliver(&t).await;
    let today = erpcraft_kernel::Utc::now().date_naive().to_string();
    let recorded: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT source_ref, trim_scale(value)::text FROM item_property_value
         WHERE item_id = '{grain}' AND source = 'inspection' ORDER BY value"
    ))
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        recorded,
        vec![
            (format!("{i}:{protein}"), "11.5".to_owned()),
            (format!("{i}:{again}"), "12".to_owned()),
        ]
    );
    let rows = ok(
        &t,
        "item_property.values",
        json!({ "item_ids": [grain], "on": today }),
    )
    .await;
    assert_eq!(rows["rows"][0]["source"], "inspection", "{rows}");
    ok(&t, "inspection.complete", json!({ "id": i })).await;
    deliver(&t).await;
    assert_eq!(
        from_inspection().await,
        2,
        "a second completion adds nothing"
    );

    // A completion that does not stay records nothing.
    let rolled = ok(
        &t,
        "inspection.open",
        json!({ "company_id": c.id, "plan_id": plan, "item_id": grain, "stage": "in_process" }),
    )
    .await;
    ok(
        &t,
        "inspection.record",
        json!({ "id": id(&rolled), "results": [
            { "characteristic_id": protein, "sample_no": 1, "value": "10" },
            { "characteristic_id": protein, "sample_no": 2, "value": "10" },
            { "characteristic_id": again, "sample_no": 1, "value": "10" },
            { "characteristic_id": again, "sample_no": 2, "value": "10" },
        ] }),
    )
    .await;
    let (status, body) = t
        .post(
            &t.admin,
            "/api/commands/inspection.complete?preview=true",
            json!({ "id": id(&rolled) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deliver(&t).await;
    assert_eq!(from_inspection().await, 2, "a preview records nothing");

    // Someone who may not record property values cannot pass an
    // inspection that sets them.
    let other = ok(
        &t,
        "inspection.open",
        json!({ "company_id": c.id, "plan_id": plan, "item_id": grain, "stage": "in_process" }),
    )
    .await;
    ok(
        &t,
        "inspection.record",
        json!({ "id": id(&other), "results": [
            { "characteristic_id": protein, "sample_no": 1, "value": "11" },
            { "characteristic_id": protein, "sample_no": 2, "value": "11" },
            { "characteristic_id": again, "sample_no": 1, "value": "11" },
            { "characteristic_id": again, "sample_no": 2, "value": "11" },
        ] }),
    )
    .await;
    let inspector = t
        .user_with_role(
            "inspector@example.test",
            &["inspection:read", "inspection:record"],
            &c.id,
        )
        .await;
    let (status, body) = t
        .command(
            &inspector,
            "inspection.complete",
            json!({ "id": id(&other) }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

struct Recipe {
    company: String,
    rich: String,
    lean: String,
    product: String,
    spec: String,
}

/// RICH costs 10 with 40 % of the property, LEAN costs 2 with 10 %; the
/// mix needs at least 20 % in batches of 100. The least cost is a third
/// of RICH: 14/3 a unit, and each point more of the minimum costs 8/30.
async fn recipe(t: &TestApp) -> Recipe {
    let c = t.company("ACME", "USD").await;
    let rich = item(t, "RICH").await;
    let lean = item(t, "LEAN").await;
    let product = item(t, "MIX").await;
    let protein = t
        .create(
            "item_property",
            json!({ "code": "PROTEIN", "name": "Protein", "unit": "%" }),
        )
        .await;
    for (ingredient, value) in [(&rich, "40"), (&lean, "10")] {
        ok(
            t,
            "item_property.record",
            json!({ "item_id": ingredient, "property": "PROTEIN", "value": value,
                    "as_of": "2026-01-01" }),
        )
        .await;
    }
    let spec = t
        .create(
            "recipe_spec",
            json!({ "item_id": product, "code": "MIX-SPEC", "name": "Mix", "batch_size": "100" }),
        )
        .await;
    t.create(
        "recipe_spec_property",
        json!({ "spec_id": spec, "property_id": protein, "min_value": "20" }),
    )
    .await;
    for ingredient in [&rich, &lean] {
        t.create(
            "recipe_spec_ingredient",
            json!({ "spec_id": spec, "item_id": ingredient }),
        )
        .await;
    }
    Recipe {
        company: c.id,
        rich,
        lean,
        product,
        spec,
    }
}

impl Recipe {
    fn problem(&self) -> Value {
        json!({
            "company_id": self.company,
            "spec_id": self.spec,
            "on": "2026-06-01",
            "ingredients": [
                { "item_id": self.rich, "cost": "10" },
                { "item_id": self.lean, "cost": "2" },
            ],
        })
    }
}

#[tokio::test]
async fn formulation_finds_the_least_cost_mix_and_says_what_binds() {
    let t = TestApp::start().await;
    let r = recipe(&t).await;
    let solved = ok(&t, "formulation.solve", r.problem()).await;
    assert_eq!(solved["feasible"], true, "{solved}");
    assert!(
        (dec(&solved["unit_cost"]) - 14.0 / 3.0).abs() < 1e-5,
        "{solved}"
    );
    let rich = &solved["ingredients"][0];
    assert!((dec(&rich["share"]) - 1.0 / 3.0).abs() < 1e-5);
    let qty: f64 = solved["ingredients"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| dec(&i["qty"]))
        .sum();
    assert_eq!(qty, 100.0, "the quantities add up to the batch");
    assert!((dec(&solved["properties"][0]["value"]) - 20.0).abs() < 1e-5);
    let binding = &solved["binding"][0];
    assert_eq!(binding["kind"], "property");
    assert_eq!(binding["property"], "PROTEIN");
    assert_eq!(binding["bound"], "min");
    assert!(
        (dec(&binding["shadow_price"]) - 8.0 / 30.0).abs() < 1e-5,
        "{binding}"
    );

    // A share limit moves the optimum: at least half RICH.
    let mut limited = r.problem();
    limited["ingredients"][0]["min_share"] = json!("0.5");
    let solved = ok(&t, "formulation.solve", limited).await;
    assert!((dec(&solved["unit_cost"]) - 6.0).abs() < 1e-5, "{solved}");
    assert!(
        solved["binding"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["kind"] == "ingredient" && b["item_id"] == json!(r.rich)),
        "{solved}"
    );
    t.stop().await;
}

#[tokio::test]
async fn an_impossible_specification_says_which_limits_conflict() {
    let t = TestApp::start().await;
    let r = recipe(&t).await;
    let mut problem = r.problem();
    problem["spec"] = json!({ "properties": [{ "property": "PROTEIN", "min": "50" }] });
    let solved = ok(&t, "formulation.solve", problem.clone()).await;
    assert_eq!(solved["feasible"], false, "{solved}");
    let relaxation = solved["relaxation"].as_array().unwrap();
    assert_eq!(relaxation.len(), 1, "{solved}");
    assert_eq!(relaxation[0]["property"], "PROTEIN");
    assert!((dec(&relaxation[0]["relax_by"]) - 10.0).abs() < 1e-5);

    // Shares that cannot add up conflict with each other.
    let mut shares = r.problem();
    shares["ingredients"][0]["min_share"] = json!("0.8");
    shares["ingredients"][1]["min_share"] = json!("0.5");
    let solved = ok(&t, "formulation.solve", shares).await;
    assert_eq!(solved["feasible"], false);
    let total: f64 = solved["relaxation"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| dec(&r["relax_by"]))
        .sum();
    assert!((total - 0.3).abs() < 1e-5, "{solved}");

    // Saving it is refused with the same reasons.
    problem["code"] = json!("MIX-NOPE");
    problem["valid_from"] = json!("2026-06-01");
    let (status, body) = t
        .command(&t.admin, "formulation.save_as_bill", problem)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("PROTEIN"), "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_formulation_is_saved_as_a_bill_version_in_force_from_its_day() {
    let t = TestApp::start().await;
    let r = recipe(&t).await;
    let mut save = r.problem();
    save["code"] = json!("MIX-1");
    save["valid_from"] = json!("2026-06-01");
    // A preview solves and saves nothing.
    let (status, preview) = t
        .post(
            &t.admin,
            "/api/commands/formulation.save_as_bill?preview=true",
            save.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["preview"], true);
    assert_eq!(t.count("SELECT count(*) FROM bom").await, 0);
    assert_eq!(t.count("SELECT count(*) FROM formulation_run").await, 0);

    let saved = ok(&t, "formulation.save_as_bill", save).await;
    let bom = &saved["bom"];
    assert_eq!(bom["code"], "MIX-1", "{saved}");
    assert_eq!(bom["item_id"], json!(r.product));
    assert_eq!(bom["spec_id"], json!(r.spec));
    assert_eq!(bom["valid_from"], "2026-06-01");
    assert_eq!(dec(&bom["output_qty"]), 100.0);
    let lines: Vec<(String,)> = sqlx::query_as(&format!(
        "SELECT trim_scale(qty)::text FROM bom_line WHERE bom_id = '{}' ORDER BY qty",
        id(bom)
    ))
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        lines,
        vec![("33.333333".to_owned(),), ("66.666667".to_owned(),)]
    );
    assert_eq!(t.count("SELECT count(*) FROM formulation_run").await, 1);

    // A new formulation supersedes it from a later day.
    let mut next = r.problem();
    next["code"] = json!("MIX-2");
    next["valid_from"] = json!("2026-07-01");
    next["supersedes_id"] = bom["id"].clone();
    next["ingredients"][1]["cost"] = json!("8");
    let saved = ok(&t, "formulation.save_as_bill", next).await;
    assert_eq!(saved["bom"]["version"], 2, "{saved}");
    let in_force = |on: &'static str| {
        let t = &t;
        let product = r.product.clone();
        async move {
            ok(t, "bom.in_force", json!({ "item_id": product, "on": on })).await["bill"]["code"]
                .clone()
        }
    };
    assert_eq!(in_force("2026-06-15").await, "MIX-1");
    assert_eq!(in_force("2026-07-15").await, "MIX-2");
    t.stop().await;
}

#[tokio::test]
async fn a_new_version_with_new_lines_makes_its_output_in_stock_units() {
    let t = TestApp::start().await;
    let part = item(&t, "PART").await;
    let product = t
        .create(
            "item",
            json!({ "code": "BOX", "name": "Box", "uom": "each" }),
        )
        .await;
    t.create(
        "item_uom",
        json!({ "item_id": product, "uom": "dozen", "factor": "12", "purchase": false,
                "sales": true }),
    )
    .await;
    // One run of the first bill makes a dozen.
    let v1 = t
        .create(
            "bom",
            json!({ "item_id": product, "code": "BOX-1", "name": "Boxes",
                    "output_qty": "1", "output_uom": "dozen" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": v1, "item_id": part, "qty": "12" }),
    )
    .await;
    let output = |bill: String| {
        let t = &t;
        async move {
            let row: (String, Option<String>, String) = sqlx::query_as(&format!(
                "SELECT trim_scale(output_qty)::text, output_uom, trim_scale(output_factor)::text
                 FROM bom WHERE id = '{bill}'"
            ))
            .fetch_one(&t.pool)
            .await
            .unwrap();
            row
        }
    };
    // New lines with an output given: the output is in stock units.
    let v2 = ok(
        &t,
        "bom.create_version",
        json!({ "supersedes_id": v1, "code": "BOX-2", "output_qty": "24",
                "lines": [{ "item_id": part, "qty": "24" }] }),
    )
    .await;
    assert_eq!(
        output(id(&v2)).await,
        ("24".to_owned(), None, "1".to_owned()),
        "24 boxes, not 24 dozen"
    );
    // New lines without an output: the superseded output, in stock units.
    let v3 = ok(
        &t,
        "bom.create_version",
        json!({ "supersedes_id": v1, "code": "BOX-3", "end_superseded": false,
                "lines": [{ "item_id": part, "qty": "12" }] }),
    )
    .await;
    assert_eq!(
        output(id(&v3)).await,
        ("12".to_owned(), None, "1".to_owned())
    );
    // The lines copied: the output keeps its unit.
    let v4 = ok(
        &t,
        "bom.create_version",
        json!({ "supersedes_id": v1, "code": "BOX-4", "end_superseded": false }),
    )
    .await;
    assert_eq!(
        output(id(&v4)).await,
        ("1".to_owned(), Some("dozen".to_owned()), "12".to_owned())
    );
    t.stop().await;
}

#[tokio::test]
async fn saving_a_formulation_again_returns_the_same_bill_and_records_the_run_once() {
    let t = TestApp::start().await;
    let r = recipe(&t).await;
    let mut save = r.problem();
    save["code"] = json!("MIX-1");
    save["valid_from"] = json!("2026-06-01");
    let first = ok(&t, "formulation.save_as_bill", save.clone()).await;
    let bill = id(&first["bom"]);
    // The bill committed and the run did not (its transaction failed):
    // a retry gets the same bill back and records the run.
    sqlx::query("DELETE FROM formulation_run")
        .execute(&t.pool)
        .await
        .unwrap();
    let retry = ok(&t, "formulation.save_as_bill", save.clone()).await;
    assert_eq!(id(&retry["bom"]), bill, "{retry}");
    assert_eq!(t.count("SELECT count(*) FROM bom").await, 1);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM formulation_run WHERE bom_id = '{bill}'"
        ))
        .await,
        1
    );
    // Once both stayed, a retry returns what they did.
    let again = ok(&t, "formulation.save_as_bill", save).await;
    assert_eq!(id(&again["bom"]), bill);
    assert_eq!(again["formulation_run_id"], retry["formulation_run_id"]);
    assert_eq!(t.count("SELECT count(*) FROM formulation_run").await, 1);
    assert_eq!(t.count("SELECT count(*) FROM bom_line").await, 2);
    t.stop().await;
}
