//! Dated forecasts: a program loads a version of expected supply and
//! demand in bulk, a planner makes it active, and MRP and availability
//! plan with what the sales orders have not consumed of it; then the
//! forecast is held against what happened, and one version against
//! another.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

struct Plant {
    c: String,
    site: String,
    main: String,
    yard: String,
    vendor: String,
    customer: String,
    crate_item: String,
}

async fn ok(t: &TestApp, token: &str, command: &str, input: Value) -> Value {
    let (status, body) = t.command(token, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn plant(t: &TestApp) -> Plant {
    let body = ok(
        t,
        &t.admin,
        "company.setup",
        json!({ "template": "us_manufacturer", "code": "PLANT", "name": "Plant Inc",
                "first_year": 2027, "years": 1 }),
    )
    .await;
    let c = body["company"]["id"].as_str().unwrap().to_owned();
    let site = t
        .create(
            "site",
            json!({ "company_id": c, "code": "NORTH", "name": "North" }),
        )
        .await;
    let main = t
        .create(
            "warehouse",
            json!({ "company_id": c, "code": "N1", "name": "North stores", "site_id": site }),
        )
        .await;
    let yard = t
        .create(
            "warehouse",
            json!({ "company_id": c, "code": "N2", "name": "North yard", "site_id": site }),
        )
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "SUP", "name": "Supplier" }))
        .await;
    let customer = t
        .create("customer", json!({ "code": "BUY", "name": "Buyer" }))
        .await;
    let crate_item = t
        .create(
            "item",
            json!({ "code": "CRATE", "name": "Crate", "uom": "each" }),
        )
        .await;
    // Crates are bought, two days ahead, and planned by MRP at the stores.
    t.create(
        "item_vendor",
        json!({ "company_id": c, "item_id": crate_item, "vendor_id": vendor,
                "lead_time_days": 2 }),
    )
    .await;
    t.create(
        "reorder_rule",
        json!({ "company_id": c, "item_id": crate_item, "warehouse_id": main,
                "method": "mrp", "vendor_id": vendor }),
    )
    .await;
    Plant {
        c,
        site,
        main,
        yard,
        vendor,
        customer,
        crate_item,
    }
}

/// A program that generates forecasts: a service principal allowed to
/// create, load and activate versions.
async fn generator(t: &TestApp) -> String {
    let principal = ok(
        t,
        &t.admin,
        "service_principal.create",
        json!({ "code": "projections", "name": "Projections" }),
    )
    .await;
    let role = t
        .create(
            "role",
            json!({ "name": "forecast generator", "permissions": [
                "forecast_version:read", "forecast_version:create",
                "forecast_version:update", "forecast_version:activate"] }),
        )
        .await;
    ok(
        t,
        &t.admin,
        "user.assign_role",
        json!({ "user_id": principal["id"], "role_id": role, "company_id": null }),
    )
    .await;
    let token = ok(
        t,
        &t.admin,
        "service_principal.issue_token",
        json!({ "user_id": principal["id"], "name": "loader", "expires_in_days": 30 }),
    )
    .await;
    token["token"].as_str().unwrap().to_owned()
}

fn entry(key: &str, p: &Plant, date: &str, end: &str, qty: &str, kind: &str) -> Value {
    json!({ "source_key": key, "item_id": p.crate_item, "warehouse_id": p.main,
            "date": date, "period_end": end, "qty": qty, "kind": kind })
}

async fn sell(t: &TestApp, p: &Plant, date: &str, qty: &str) -> Value {
    let (status, order) = t
        .post(
            &t.admin,
            "/api/documents/sales_order",
            json!({ "company_id": p.c, "doc_date": "2027-01-02", "body": {
                "customer_id": p.customer, "requested_date": date, "lines": [
                    { "item_id": p.crate_item, "warehouse_id": p.main, "qty": qty,
                      "unit_price": "10" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    ok(
        t,
        &t.admin,
        "sales_order.approve",
        json!({ "id": id(&order) }),
    )
    .await
}

#[tokio::test]
async fn a_generated_forecast_is_planned_once_active_and_consumed_by_orders() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let program = generator(&t).await;

    let version = ok(
        &t,
        &program,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "PLAN-2027", "name": "Base case",
                "source_system": "projections", "consume_back_days": 3,
                "consume_forward_days": 3 }),
    )
    .await;
    assert_eq!(version["status"], "draft", "{version}");
    assert_eq!(version["existing"], false);
    let v = id(&version);
    // Sent again, the same version.
    let again = ok(
        &t,
        &program,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "PLAN-2027", "name": "Base case",
                "source_system": "projections" }),
    )
    .await;
    assert_eq!((id(&again), &again["existing"]), (v.clone(), &json!(true)));

    // Two weeks of demand, one week of supply named by its site only.
    let mut entries = vec![
        entry("w1", &p, "2027-01-11", "2027-01-17", "40", "demand"),
        entry("w2", &p, "2027-01-18", "2027-01-24", "40", "demand"),
        entry("w3", &p, "2027-01-25", "2027-01-31", "40", "demand"),
    ];
    entries.push(
        json!({ "source_key": "in-1", "item_id": p.crate_item, "site_id": p.site,
                         "date": "2027-01-18", "qty": "15", "kind": "supply",
                         "party_type": "vendor", "party_id": p.vendor,
                         "note": "expected from the line" }),
    );
    let load = json!({ "version_id": v, "entries": entries });
    let loaded = ok(&t, &program, "forecast.replace_entries", load.clone()).await;
    assert_eq!(
        (
            &loaded["inserted"],
            &loaded["deleted"],
            &loaded["entry_count"]
        ),
        (&json!(4), &json!(0), &json!(4)),
        "{loaded}"
    );
    // The same load again changes nothing.
    let same = ok(&t, &program, "forecast.replace_entries", load).await;
    assert_eq!(
        (&same["inserted"], &same["updated"], &same["unchanged"]),
        (&json!(0), &json!(0), &json!(4)),
        "{same}"
    );
    // A reload: the first week changed, the third gone. The second keeps
    // its id.
    let before: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM forecast_entry WHERE source_key = 'w2' AND version_id = $1::uuid",
    )
    .bind(&v)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let reload = json!({ "version_id": v, "entries": [
        entry("w1", &p, "2027-01-11", "2027-01-17", "30", "demand"),
        entry("w2", &p, "2027-01-18", "2027-01-24", "40", "demand"),
        { "source_key": "in-1", "item_id": p.crate_item, "site_id": p.site,
          "date": "2027-01-18", "qty": "15", "kind": "supply",
          "party_type": "vendor", "party_id": p.vendor, "note": "expected from the line" },
    ]});
    let reloaded = ok(&t, &program, "forecast.replace_entries", reload).await;
    assert_eq!(
        (
            &reloaded["updated"],
            &reloaded["deleted"],
            &reloaded["entry_count"]
        ),
        (&json!(1), &json!(1), &json!(3)),
        "{reloaded}"
    );
    let after: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM forecast_entry WHERE source_key = 'w2' AND version_id = $1::uuid",
    )
    .bind(&v)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(before, after);

    // Refused, naming the line: a key twice, a warehouse of no company of
    // the version's, a period backwards.
    let (status, body) = t
        .command(
            &program,
            "forecast.replace_entries",
            json!({ "version_id": v, "entries": [
                entry("a", &p, "2027-01-11", "2027-01-11", "1", "demand"),
                entry("a", &p, "2027-01-12", "2027-01-12", "1", "demand")] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["line"], 2, "{body}");
    assert_eq!(body["error"]["field"], "source_key", "{body}");
    let mut stray = entry("b", &p, "2027-01-11", "2027-01-11", "1", "demand");
    stray["warehouse_id"] = json!(uuid::Uuid::new_v4());
    let (status, body) = t
        .command(
            &program,
            "forecast.replace_entries",
            json!({ "version_id": v, "entries": [stray] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "warehouse_id", "{body}");
    let (status, body) = t
        .command(
            &program,
            "forecast.replace_entries",
            json!({ "version_id": v, "entries": [
                entry("c", &p, "2027-01-11", "2027-01-10", "1", "demand")] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // A range: only what is dated within it is replaced.
    let (status, body) = t
        .command(
            &program,
            "forecast.replace_entries",
            json!({ "version_id": v, "from": "2027-01-18", "to": "2027-01-24", "entries": [
                entry("w1", &p, "2027-01-11", "2027-01-17", "30", "demand")] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A draft is not planned with.
    let plan = ok(
        &t,
        &t.admin,
        "planning.mrp",
        json!({ "company_id": p.c, "as_of": "2027-01-04" }),
    )
    .await;
    assert_eq!(plan["forecast_included"], true);
    assert!(plan["forecasts"].as_array().unwrap().is_empty(), "{plan}");
    assert!(
        plan["planned_orders"].as_array().unwrap().is_empty(),
        "{plan}"
    );

    // Active: 12 crates ordered for the 13th consume the first week; the
    // rest is planned, the supply placed at the stores (its reorder rule).
    let active = ok(&t, &program, "forecast.activate", json!({ "id": v })).await;
    assert_eq!(active["status"], "active", "{active}");
    sell(&t, &p, "2027-01-13", "12").await;
    let plan = ok(
        &t,
        &t.admin,
        "planning.mrp",
        json!({ "company_id": p.c, "as_of": "2027-01-04" }),
    )
    .await;
    let forecasts = plan["forecasts"].as_array().unwrap();
    assert_eq!(forecasts.len(), 3, "{plan}");
    let week1 = forecasts
        .iter()
        .find(|f| f["date"] == "2027-01-11")
        .unwrap();
    assert_eq!(
        (dec(&week1["consumed"]), dec(&week1["net"])),
        (12.0, 18.0),
        "{week1}"
    );
    let supply = forecasts.iter().find(|f| f["kind"] == "supply").unwrap();
    assert_eq!(supply["warehouse_id"], json!(p.main), "{supply}");
    assert_eq!(supply["planned_date"], "2027-01-18");
    let orders = plan["planned_orders"].as_array().unwrap();
    // The order's 12 on the 13th; the forecast's 18 on the 11th; the
    // second week's 40 less the 15 expected in on the 18th.
    let qtys: Vec<(f64, &str, bool)> = orders
        .iter()
        .map(|o| {
            (
                dec(&o["qty"]),
                o["due_date"].as_str().unwrap(),
                o["forecast_driven"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        qtys,
        vec![
            (18.0, "2027-01-11", true),
            (12.0, "2027-01-13", false),
            (25.0, "2027-01-18", true)
        ],
        "{plan}"
    );
    assert_eq!(orders[0]["pegs"][0]["kind"], "forecast");
    assert_eq!(orders[0]["pegs"][0]["version_id"], json!(v));

    // Availability: on top of the orders, what the forecast expects.
    let (status, rows) = t
        .command(
            &t.admin,
            "stock.availability",
            json!({ "company_id": p.c, "item_id": p.crate_item, "warehouse_id": p.main }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let row = &rows["rows"][0];
    assert_eq!(dec(&row["projected"]), -12.0, "{row}");
    assert!(row["forecast_demand"].is_string() || row["forecast_demand"].is_number());

    // Another scenario, built on the first: more in the second week.
    let high = ok(
        &t,
        &program,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "PLAN-2027-HIGH", "name": "High case",
                "source_system": "projections", "copy_from": v }),
    )
    .await;
    assert_eq!(high["entry_count"], 3, "{high}");
    let h = id(&high);
    ok(
        &t,
        &program,
        "forecast.replace_entries",
        json!({ "version_id": h, "from": "2027-01-18", "to": "2027-01-24", "entries": [
            entry("w2", &p, "2027-01-18", "2027-01-24", "55", "demand"),
            { "source_key": "in-1", "item_id": p.crate_item, "site_id": p.site,
              "date": "2027-01-18", "qty": "15", "kind": "supply",
              "party_type": "vendor", "party_id": p.vendor,
              "note": "expected from the line" }] }),
    )
    .await;
    let compared = ok(
        &t,
        &t.admin,
        "forecast.compare_versions",
        json!({ "version_id": v, "other_version_id": h, "period": "week", "kind": "demand" }),
    )
    .await;
    let rows = compared["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{compared}");
    assert_eq!(rows[1]["period"], "2027-01-18");
    assert_eq!(
        (
            dec(&rows[1]["qty"]),
            dec(&rows[1]["other_qty"]),
            dec(&rows[1]["difference"])
        ),
        (40.0, 55.0, 15.0)
    );
    assert_eq!(rows[0]["item_code"], "CRATE");

    // The high case active: the base case is archived, and frozen.
    let switched = ok(&t, &program, "forecast.activate", json!({ "id": h })).await;
    assert_eq!(switched["archived_id"], json!(v), "{switched}");
    let (status, body) = t
        .command(
            &program,
            "forecast.replace_entries",
            json!({ "version_id": v, "entries": [] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // The program may not delete.
    let (status, _) = t
        .command(&program, "forecast.delete_version", json!({ "id": v }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = t
        .command(&t.admin, "forecast.delete_version", json!({ "id": h }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let gone = ok(&t, &t.admin, "forecast.delete_version", json!({ "id": v })).await;
    assert_eq!(gone["entries"], 3, "{gone}");

    // Someone who may plan but not read forecasts plans without them, and
    // finds no version.
    let planner = t
        .user_with_role(
            "planner@example.com",
            &[
                "stock_entry:read",
                "sales_order:read",
                "purchase_order:read",
                "production_order:read",
                "reorder_rule:read",
            ],
            &p.c,
        )
        .await;
    let blind = ok(
        &t,
        &planner,
        "planning.mrp",
        json!({ "company_id": p.c, "as_of": "2027-01-04" }),
    )
    .await;
    assert_eq!(blind["forecast_included"], false);
    assert!(blind["forecasts"].as_array().unwrap().is_empty());
    let orders = blind["planned_orders"].as_array().unwrap();
    assert_eq!(orders.len(), 1, "{blind}");
    let (status, rows) = t
        .command(
            &planner,
            "stock.availability",
            json!({ "company_id": p.c, "item_id": p.crate_item }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert!(rows["rows"][0]["forecast_demand"].is_null(), "{rows}");
    let (status_known, known) = t
        .command(
            &planner,
            "forecast.compare_versions",
            json!({ "version_id": h, "other_version_id": h }),
        )
        .await;
    let (status_none, none) = t
        .command(
            &planner,
            "forecast.compare_versions",
            json!({ "version_id": uuid::Uuid::new_v4(), "other_version_id": h }),
        )
        .await;
    assert_eq!(status_known, status_none, "{known} {none}");
    let _ = &p.yard;
    t.stop().await;
}

async fn account(t: &TestApp, company: &str, kind: &str) -> String {
    sqlx::query_scalar::<_, uuid::Uuid>(
        "SELECT id FROM account WHERE company_id = $1::uuid AND account_type = $2
         AND NOT is_group ORDER BY code LIMIT 1",
    )
    .bind(company)
    .bind(kind)
    .fetch_one(&t.pool)
    .await
    .unwrap()
    .to_string()
}

async fn posted(t: &TestApp, p: &Plant, doc_type: &str, date: &str, body: Value) {
    let (status, draft) = t
        .post(
            &t.admin,
            &format!("/api/documents/{doc_type}"),
            json!({ "company_id": p.c, "doc_date": date, "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    ok(
        t,
        &t.admin,
        &format!("{doc_type}.post"),
        json!({ "id": id(&draft) }),
    )
    .await;
}

#[tokio::test]
async fn a_forecast_is_held_against_what_happened() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let offset = account(&t, &p.c, "expense").await;
    let v = id(&ok(
        &t,
        &t.admin,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "Q1", "name": "Quarter one" }),
    )
    .await);
    ok(
        &t,
        &t.admin,
        "forecast.replace_entries",
        json!({ "version_id": v, "entries": [
            entry("d-jan", &p, "2027-01-01", "2027-01-31", "100", "demand"),
            entry("s-jan", &p, "2027-01-01", "2027-01-31", "80", "supply"),
            entry("d-feb", &p, "2027-02-01", "2027-02-28", "100", "demand")] }),
    )
    .await;
    ok(&t, &t.admin, "forecast.activate", json!({ "id": v })).await;

    // January: 90 crates came in, 30 went out, 20 moved to the yard; 70
    // were ordered by customers.
    let adjust = |qty: &str| {
        json!({ "offset_account_id": offset, "lines": [
            { "item_id": p.crate_item, "warehouse_id": p.main, "qty": qty,
              "unit_cost": if qty.starts_with('-') { Value::Null } else { json!("2") } }] })
    };
    posted(&t, &p, "stock_adjustment", "2027-01-05", adjust("90")).await;
    posted(&t, &p, "stock_adjustment", "2027-01-20", adjust("-30")).await;
    posted(
        &t,
        &p,
        "stock_transfer",
        "2027-01-21",
        json!({ "from_warehouse_id": p.main, "to_warehouse_id": p.yard,
                "lines": [{ "item_id": p.crate_item, "qty": "20" }] }),
    )
    .await;
    sell(&t, &p, "2027-01-15", "70").await;

    let compared = ok(
        &t,
        &t.admin,
        "forecast.compare_actual",
        json!({ "company_id": p.c, "period": "month" }),
    )
    .await;
    let row = |rows: &Value, period: &str, kind: &str| -> (f64, f64, Value) {
        let r = rows["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["period"] == period && r["kind"] == kind)
            .unwrap_or_else(|| panic!("{period} {kind}: {rows}"))
            .clone();
        (dec(&r["forecast"]), dec(&r["actual"]), r["percent"].clone())
    };
    assert_eq!(compared["version_ids"], json!([v]));
    let (f, a, pct) = row(&compared, "2027-01-01", "demand");
    assert_eq!((f, a), (100.0, 70.0), "{compared}");
    assert_eq!(dec(&pct), 70.0);
    let (f, a, _) = row(&compared, "2027-01-01", "supply");
    assert_eq!((f, a), (80.0, 90.0), "{compared}");
    let (f, a, _) = row(&compared, "2027-02-01", "demand");
    assert_eq!((f, a), (100.0, 0.0), "{compared}");
    // Issued: what left the stores, the move to the yard left out.
    let issued = ok(
        &t,
        &t.admin,
        "forecast.compare_actual",
        json!({ "company_id": p.c, "version_id": v, "kind": "demand",
                "demand_actual": "issued" }),
    )
    .await;
    let (f, a, _) = row(&issued, "2027-01-01", "demand");
    assert_eq!((f, a), (100.0, 30.0), "{issued}");
    t.stop().await;
}

#[tokio::test]
async fn tens_of_thousands_of_entries_load_in_one_call() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let v = id(&ok(
        &t,
        &t.admin,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "DAILY", "name": "Daily to 2032",
                "source_system": "projections" }),
    )
    .await);
    // A row a day for six years, at two warehouses, both kinds: 8760.
    let mut day = erpcraft_kernel::NaiveDate::from_ymd_opt(2027, 1, 1).unwrap();
    let mut entries = vec![];
    for _ in 0..2190 {
        let date = day.to_string();
        day = day.succ_opt().unwrap();
        for (warehouse, w) in [(&p.main, "m"), (&p.yard, "y")] {
            for kind in ["demand", "supply"] {
                entries.push(json!({ "source_key": format!("{w}-{kind}-{date}"),
                    "item_id": p.crate_item, "warehouse_id": warehouse, "date": date,
                    "qty": "12.5", "kind": kind }));
            }
        }
    }
    let n = entries.len();
    let load = json!({ "version_id": v, "entries": entries });
    let loaded = ok(&t, &t.admin, "forecast.replace_entries", load.clone()).await;
    assert_eq!(loaded["inserted"], n, "{loaded}");
    let again = ok(&t, &t.admin, "forecast.replace_entries", load).await;
    assert_eq!(again["unchanged"], n, "{again}");
    // Too many in one call is refused, saying how to load instead.
    let too_many: Vec<Value> = (0..50_001)
        .map(|i| {
            json!({ "source_key": i.to_string(), "item_id": p.crate_item,
                          "warehouse_id": p.main, "date": "2027-01-01", "qty": "1",
                          "kind": "demand" })
        })
        .collect();
    let (status, body) = t
        .command(
            &t.admin,
            "forecast.replace_entries",
            json!({ "version_id": v, "entries": too_many }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "entries", "{body}");
    t.stop().await;
}

/// A sales order at a warehouse of the site, with a date on its line.
async fn sell_line(t: &TestApp, p: &Plant, warehouse: &str, date: &str, qty: &str) {
    let (status, order) = t
        .post(
            &t.admin,
            "/api/documents/sales_order",
            json!({ "company_id": p.c, "doc_date": "2027-01-02", "body": {
                "customer_id": p.customer, "requested_date": "2027-01-02", "lines": [
                    { "item_id": p.crate_item, "warehouse_id": warehouse, "qty": qty,
                      "unit_price": "10", "requested_date": date }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{order}");
    ok(
        t,
        &t.admin,
        "sales_order.approve",
        json!({ "id": id(&order) }),
    )
    .await;
}

#[tokio::test]
async fn site_forecasts_line_dates_far_dates_and_drafts_whoever_asks() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let v = id(&ok(
        &t,
        &t.admin,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "SITE", "name": "By site" }),
    )
    .await);
    // 40 crates a week for the site, no warehouse named: planned at the
    // stores (its reorder rule).
    ok(
        &t,
        &t.admin,
        "forecast.replace_entries",
        json!({ "version_id": v, "entries": [
            { "source_key": "s1", "item_id": p.crate_item, "site_id": p.site,
              "date": "2027-01-11", "period_end": "2027-01-17", "qty": "40",
              "kind": "demand" }] }),
    )
    .await;
    ok(&t, &t.admin, "forecast.activate", json!({ "id": v })).await;
    // Ordered from the yard and from the stores, each order dated the 2nd
    // but its line in the forecast's week: both consume the site's entry.
    sell_line(&t, &p, &p.yard, "2027-01-13", "10").await;
    sell_line(&t, &p, &p.main, "2027-01-14", "5").await;
    let plan = ok(
        &t,
        &t.admin,
        "planning.mrp",
        json!({ "company_id": p.c, "as_of": "2027-01-04" }),
    )
    .await;
    let f = &plan["forecasts"][0];
    assert_eq!(
        (dec(&f["consumed"]), dec(&f["net"])),
        (15.0, 25.0),
        "{plan}"
    );
    let planned: f64 = plan["planned_orders"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| dec(&o["qty"]))
        .sum();
    assert_eq!(planned, 30.0, "{plan}");

    // Someone who may draft orders but not read forecasts drafts what the
    // forecast needs too, and is shown nothing of it.
    let buyer = t
        .user_with_role(
            "buyer@example.com",
            &[
                "stock_entry:read",
                "sales_order:read",
                "purchase_order:read",
                "purchase_order:create",
                "production_order:read",
                "reorder_rule:read",
            ],
            &p.c,
        )
        .await;
    let drafted = ok(
        &t,
        &buyer,
        "planning.draft_purchase_orders",
        json!({ "company_id": p.c, "doc_date": "2027-01-04", "release_by": "2027-12-31" }),
    )
    .await;
    // No price for crates: nothing drafted, the planned orders returned.
    let unpriced = drafted["planned_without_price"].as_array().unwrap();
    let qty: f64 = unpriced.iter().map(|o| dec(&o["qty"])).sum();
    assert_eq!(qty, 30.0, "{drafted}");
    assert!(
        unpriced.iter().all(|o| o["forecast_driven"] == false
            && o["pegs"]
                .as_array()
                .unwrap()
                .iter()
                .all(|g| g["kind"] != "forecast")),
        "{drafted}"
    );

    // Availability of one item and warehouse: a row only the forecast
    // names, with its codes.
    let lid = t
        .create(
            "item",
            json!({ "code": "LID", "name": "Lid", "uom": "each" }),
        )
        .await;
    let far = id(&ok(
        &t,
        &t.admin,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "FAR", "name": "Far out",
                "source_system": "far", "consume_back_days": 366,
                "consume_forward_days": 366 }),
    )
    .await);
    // Dates outside 1900 to 9999 are refused; the last day of 9999 is
    // planned with.
    for (date, field) in [("1899-12-31", "date"), ("+262000-01-01", "date")] {
        let (status, body) = t
            .command(
                &t.admin,
                "forecast.replace_entries",
                json!({ "version_id": far, "entries": [
                    { "source_key": "x", "item_id": lid, "warehouse_id": p.yard,
                      "date": date, "qty": "1", "kind": "demand" }] }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{date}: {body}");
        if date.len() == 10 {
            assert_eq!(body["error"]["field"], field, "{body}");
        }
    }
    let (status, body) = t
        .command(
            &t.admin,
            "forecast.replace_entries",
            json!({ "version_id": far, "entries": [
                { "source_key": "x", "item_id": lid, "warehouse_id": p.yard,
                  "date": "9999-12-30", "period_end": "+10000-01-01", "qty": "1",
                  "kind": "demand" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    ok(
        &t,
        &t.admin,
        "forecast.replace_entries",
        json!({ "version_id": far, "entries": [
            { "source_key": "end", "item_id": p.crate_item, "warehouse_id": p.main,
              "date": "9999-12-25", "period_end": "9999-12-31", "qty": "1",
              "kind": "demand" },
            { "source_key": "start", "item_id": p.crate_item, "warehouse_id": p.main,
              "date": "1900-01-01", "qty": "1", "kind": "demand" },
            { "source_key": "lid", "item_id": lid, "warehouse_id": p.yard,
              "date": "2090-01-01", "qty": "7", "kind": "supply" }] }),
    )
    .await;
    ok(&t, &t.admin, "forecast.activate", json!({ "id": far })).await;
    ok(
        &t,
        &t.admin,
        "planning.mrp",
        json!({ "company_id": p.c, "as_of": "2027-01-04" }),
    )
    .await;
    let rows = ok(
        &t,
        &t.admin,
        "stock.availability",
        json!({ "company_id": p.c, "item_id": lid, "warehouse_id": p.yard }),
    )
    .await;
    let rows = rows["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (&rows[0]["item_code"], &rows[0]["warehouse_code"]),
        (&json!("LID"), &json!("N2"))
    );
    assert_eq!(dec(&rows[0]["forecast_supply"]), 7.0);
    let rows = ok(
        &t,
        &t.admin,
        "stock.availability",
        json!({ "company_id": p.c, "item_id": lid, "warehouse_id": p.main }),
    )
    .await;
    assert!(rows["rows"].as_array().unwrap().is_empty(), "{rows}");
    // The whole company, far dates and all.
    ok(
        &t,
        &t.admin,
        "stock.availability",
        json!({ "company_id": p.c }),
    )
    .await;
    t.stop().await;
}

#[tokio::test]
async fn forecast_bounds_and_rights() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let v = id(&ok(
        &t,
        &t.admin,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "B", "name": "Bounds" }),
    )
    .await);
    // A version is not compared with itself.
    let (status, body) = t
        .command(
            &t.admin,
            "forecast.compare_versions",
            json!({ "version_id": v, "other_version_id": v }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "other_version_id", "{body}");

    // Quantities the table cannot hold, and long notes, are refused.
    let mut big = entry(
        "big",
        &p,
        "2027-01-11",
        "2027-01-11",
        "100000000000000",
        "demand",
    );
    let (status, body) = t
        .command(
            &t.admin,
            "forecast.replace_entries",
            json!({ "version_id": v, "entries": [
                entry("ok", &p, "2027-01-11", "2027-01-11", "99999999999999.5", "demand"),
                big.clone()] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        (&body["error"]["line"], &body["error"]["field"]),
        (&json!(2), &json!("qty")),
        "{body}"
    );
    big["qty"] = json!("1");
    big["note"] = json!("n".repeat(2001));
    let (status, body) = t
        .command(
            &t.admin,
            "forecast.replace_entries",
            json!({ "version_id": v, "entries": [big] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "note", "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "forecast.create_version",
            json!({ "company_id": p.c, "code": "LONG", "name": "Long",
                    "note": "n".repeat(2001) }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "note", "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "forecast.update_version",
            json!({ "id": v, "note": "n".repeat(2001) }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Someone who may create versions but not read them gets no existing
    // one back.
    let writer = t
        .user_with_role("writer@example.com", &["forecast_version:create"], &p.c)
        .await;
    let (status, body) = t
        .command(
            &writer,
            "forecast.create_version",
            json!({ "company_id": p.c, "code": "B", "name": "Bounds" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.get("id").is_none(), "{body}");

    // Two versions of one source made active at once: one ends active,
    // the other archived, and neither call fails.
    let a = id(&ok(
        &t,
        &t.admin,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "RACE-A", "name": "A", "source_system": "race" }),
    )
    .await);
    let b = id(&ok(
        &t,
        &t.admin,
        "forecast.create_version",
        json!({ "company_id": p.c, "code": "RACE-B", "name": "B", "source_system": "race" }),
    )
    .await);
    let (ra, rb) = tokio::join!(
        t.command(&t.admin, "forecast.activate", json!({ "id": a })),
        t.command(&t.admin, "forecast.activate", json!({ "id": b })),
    );
    assert_eq!(ra.0, StatusCode::OK, "{}", ra.1);
    assert_eq!(rb.0, StatusCode::OK, "{}", rb.1);
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM forecast_version WHERE source_system = 'race' AND status = 'active'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(active, 1);

    // An entry belongs to a version of its own company: the key says so.
    let keyed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_constraint
                        WHERE conname = 'forecast_entry_version_company' AND contype = 'f')",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(keyed);
    t.stop().await;
}
