//! Fixed assets built up before use and depreciated by what they give:
//! costs collected on a cost object and moved onto an asset under
//! construction, put into service at that value, units of production from
//! statistics, changes of estimate, transfers between classes and the
//! disposal of some of the units of a group.

use crate::common;

use std::collections::BTreeMap;

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

struct Fixture {
    c: Company,
    account: BTreeMap<&'static str, String>,
    /// Being developed: straight line over 10 months once in service, its
    /// value collected on 1520 until then.
    developing: String,
    /// In use: units of production.
    in_use: String,
    /// A cost object and its dimension.
    job: String,
    other_job: String,
    /// Statistical account of the units given.
    output: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("ACME", "USD").await;
    let mut account = BTreeMap::new();
    for (code, kind) in [
        ("1200", "asset"),
        ("1500", "asset"),
        ("1510", "asset"),
        ("1520", "asset"),
        ("1600", "asset"),
        ("1610", "asset"),
        ("1620", "asset"),
        ("4900", "income"),
        ("6000", "expense"),
        ("6030", "expense"),
        ("6100", "expense"),
        ("6900", "expense"),
    ] {
        let id = t
            .create(
                "account",
                json!({ "company_id": c.id, "code": code, "name": code, "account_type": kind }),
            )
            .await;
        account.insert(code, id);
    }
    let developing = t
        .create(
            "asset_class",
            json!({ "company_id": c.id, "code": "DEV", "name": "Being developed",
                    "method": "straight_line", "useful_life_months": 10 }),
        )
        .await;
    let in_use = t
        .create(
            "asset_class",
            json!({ "company_id": c.id, "code": "USE", "name": "In use",
                    "method": "units_of_production" }),
        )
        .await;
    for (class, cost, accumulated, construction) in [
        (&developing, "1500", "1510", "1520"),
        (&in_use, "1600", "1610", "1620"),
    ] {
        for (purpose, code) in [
            ("asset_cost", cost),
            ("accumulated_depreciation", accumulated),
            ("asset_under_construction", construction),
        ] {
            t.create(
                "account_rule",
                json!({ "company_id": c.id, "purpose": purpose, "scope_type": "asset_class",
                        "scope_id": class, "account_id": account[code] }),
            )
            .await;
        }
    }
    for (purpose, code) in [
        ("depreciation_expense", "6030"),
        ("asset_disposal_gain", "4900"),
        ("asset_disposal_loss", "6900"),
    ] {
        t.create(
            "account_rule",
            json!({ "company_id": c.id, "purpose": purpose, "account_id": account[code] }),
        )
        .await;
    }
    let dimension = t
        .create(
            "dimension",
            json!({ "company_id": c.id, "code": "JOB", "name": "Cost object" }),
        )
        .await;
    let mut values = vec![];
    for code in ["G1", "G2"] {
        values.push(
            t.create(
                "dimension_value",
                json!({ "company_id": c.id, "dimension_id": dimension, "code": code, "name": code }),
            )
            .await,
        );
    }
    let output = t
        .create(
            "statistical_account",
            json!({ "company_id": c.id, "code": "OUT", "name": "Units given", "unit": "units" }),
        )
        .await;
    Fixture {
        c,
        account,
        developing,
        in_use,
        job: values[0].clone(),
        other_job: values[1].clone(),
        output,
    }
}

impl Fixture {
    /// Post a journal entry: `debit` on `on` (with the cost object when
    /// given), cash credited.
    async fn spend(&self, t: &TestApp, on: &str, amount: &str, date: &str, object: Option<&str>) {
        let mut line = json!({ "account_id": self.account[on], "debit": amount });
        if let Some(object) = object {
            line["dimension_value_ids"] = json!([object]);
        }
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/journal_entry",
                json!({ "company_id": self.c.id, "doc_date": date, "body": { "lines": [
                    line, { "account_id": self.c.cash, "credit": amount },
                ] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, posted) = t
            .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
            .await;
        assert_eq!(status, StatusCode::OK, "{posted}");
    }

    /// An asset of `class` bought for `amount` on `date`, capitalised and
    /// not in service yet.
    async fn bought(
        &self,
        t: &TestApp,
        code: &str,
        class: &str,
        cost_account: &str,
        amount: &str,
        date: &str,
    ) -> String {
        let asset = t
            .create(
                "asset",
                json!({ "company_id": self.c.id, "class_id": class, "code": code, "name": code }),
            )
            .await;
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/journal_entry",
                json!({ "company_id": self.c.id, "doc_date": date, "body": { "lines": [
                    { "account_id": self.account[cost_account], "debit": amount },
                    { "account_id": self.c.cash, "credit": amount },
                ] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, entry) = t
            .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
            .await;
        assert_eq!(status, StatusCode::OK, "{entry}");
        let (status, body) = t
            .command(
                &t.admin,
                "asset.capitalise",
                json!({ "id": asset, "line_id": entry["body"]["lines"][0]["id"] }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        asset
    }

    async fn statistic(&self, t: &TestApp, date: &str, qty: &str, object: &str) {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/statistical_journal",
                json!({ "company_id": self.c.id, "doc_date": date, "body": { "lines": [
                    { "statistical_account_id": self.output, "qty": qty,
                      "dimension_value_ids": [object] },
                ] } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, posted) = t
            .command(
                &t.admin,
                "statistical_journal.post",
                json!({ "id": id(&draft) }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{posted}");
    }

    async fn depreciate(&self, t: &TestApp, period_end: &str) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/depreciation_run",
                json!({ "company_id": self.c.id, "doc_date": period_end, "body": {} }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        let (status, run) = t
            .command(
                &t.admin,
                "depreciation_run.post",
                json!({ "id": id(&draft) }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{run}");
        run
    }

    /// The amount a posted run depreciated `asset` by.
    fn amount_of(run: &Value, asset: &str) -> f64 {
        run["body"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["asset_id"] == asset)
            .map_or(0.0, |l| dec(&l["amount"]))
    }

    async fn balance(&self, t: &TestApp, code: &str) -> f64 {
        let sql = format!(
            "SELECT COALESCE(sum(debit - credit), 0)::float8 FROM gl_entry
             WHERE account_id = '{}'",
            self.account[code]
        );
        sqlx::query_scalar(&sql).fetch_one(&t.pool).await.unwrap()
    }

    async fn register(&self, t: &TestApp, as_of: &str) -> Value {
        let (status, register) = t
            .command(
                &t.admin,
                "asset.register",
                json!({ "company_id": self.c.id, "as_of": as_of }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{register}");
        assert_eq!(register["ties"], true, "{register}");
        register
    }

    async fn document(
        &self,
        t: &TestApp,
        doc_type: &str,
        date: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let (status, draft) = t
            .post(
                &t.admin,
                &format!("/api/documents/{doc_type}"),
                json!({ "company_id": self.c.id, "doc_date": date, "body": body }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        t.command(
            &t.admin,
            &format!("{doc_type}.post"),
            json!({ "id": id(&draft) }),
        )
        .await
    }
}

fn row<'a>(register: &'a Value, asset: &str) -> &'a Value {
    register["assets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["asset_id"] == asset)
        .unwrap_or(&Value::Null)
}

async fn entity(t: &TestApp, asset: &str) -> Value {
    let (status, body) = t
        .get(&t.admin, &format!("/api/entities/asset/{asset}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn costs_on_a_cost_object_build_an_asset_that_goes_into_service_at_their_value() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let asset = t
        .create(
            "asset",
            json!({ "company_id": f.c.id, "class_id": f.developing, "code": "B-1", "name": "Group" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.start_construction",
            json!({ "id": asset, "cost_object_id": f.job, "from": "2026-01-01", "quantity": "100" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "under_construction");

    // Costs on the cost object, and one that is not.
    f.spend(&t, "6000", "1000", "2026-01-15", Some(&f.job))
        .await;
    f.spend(&t, "6100", "500", "2026-01-20", Some(&f.job)).await;
    f.spend(&t, "6000", "300", "2026-01-20", None).await;
    f.spend(&t, "6000", "70", "2026-01-21", Some(&f.other_job))
        .await;

    let (status, run) = t
        .command(
            &t.admin,
            "asset.capitalise_costs",
            json!({ "company_id": f.c.id, "period_end": "2026-01-31" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(run["status"], "posted");
    assert_eq!(run["body"]["lines"].as_array().unwrap().len(), 2, "{run}");
    assert_eq!(dec(&run["summary"]["amount"]), 1500.0);
    assert_eq!(f.balance(&t, "1520").await, 1500.0);
    assert_eq!(f.balance(&t, "6000").await, 370.0);
    assert_eq!(f.balance(&t, "6100").await, 0.0);
    // Once per period: asking again gives the same run.
    let (status, again) = t
        .command(
            &t.admin,
            "asset.capitalise_costs",
            json!({ "company_id": f.c.id, "period_end": "2026-01-31" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["id"], run["id"]);
    assert_eq!(f.balance(&t, "1520").await, 1500.0);

    let register = f.register(&t, "2026-01-31").await;
    assert_eq!(dec(&row(&register, &asset)["cost"]), 1500.0);
    assert_eq!(row(&register, &asset)["under_construction"], true);

    // February's cost, and one dated in January but posted now.
    f.spend(&t, "6000", "200", "2026-02-10", Some(&f.job)).await;
    f.spend(&t, "6100", "50", "2026-01-25", Some(&f.job)).await;
    // Not before the last run.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-01-20" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-02-15" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "in_service");
    assert_eq!(dec(&body["cost"]), 1750.0);
    assert_eq!(body["recorded_on"], "2026-02-15");
    assert_eq!(body["acquisition_date"], "2026-01-01");
    assert_eq!(dec(&body["quantity"]), 100.0);
    assert_eq!(f.balance(&t, "1520").await, 0.0);
    assert_eq!(f.balance(&t, "1500").await, 1750.0);
    assert_eq!(f.balance(&t, "6000").await, 370.0);

    // The register on each day: under construction in January (the late
    // cost was moved in February), in service after.
    let january = f.register(&t, "2026-01-31").await;
    assert_eq!(dec(&row(&january, &asset)["cost"]), 1500.0);
    let february = f.register(&t, "2026-02-28").await;
    assert_eq!(dec(&row(&february, &asset)["cost"]), 1750.0);
    assert_eq!(row(&february, &asset)["under_construction"], false);

    // Depreciated from February: 1750 over 10 months.
    let run = f.depreciate(&t, "2026-02-28").await;
    assert_eq!(Fixture::amount_of(&run, &asset), 175.0);

    // A completion is reversed only while nothing followed it.
    let completion: String = sqlx::query_scalar(
        "SELECT id::text FROM document WHERE doc_type = 'construction_run'
         AND doc_date = '2026-02-15'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let (status, body) = t
        .command(
            &t.admin,
            "construction_run.reverse",
            json!({ "id": completion }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "depreciation_run.reverse",
            json!({ "id": run["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "construction_run.reverse",
            json!({ "id": completion }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let back = entity(&t, &asset).await;
    assert_eq!(back["status"], "under_construction");
    assert!(back["cost"].is_null());
    assert_eq!(f.balance(&t, "1520").await, 1500.0);
    assert_eq!(f.balance(&t, "1500").await, 0.0);
    f.register(&t, "2026-02-28").await;
    t.stop().await;
}

#[tokio::test]
async fn units_of_production_from_statistics_and_changes_of_estimate() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let asset = f
        .bought(&t, "M-1", &f.in_use, "1600", "1200", "2026-01-05")
        .await;
    // Units of production need an estimate and where the units come from.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-01-05" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/asset/{asset}"),
            json!({ "units_source": "statistic", "units_account_id": f.output,
                    "units_value_id": f.job }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-01-05", "total_units": "1000" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A straight-line asset beside it, for a change of its life.
    let line = f
        .bought(&t, "L-1", &f.developing, "1500", "1000", "2026-01-05")
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": line, "in_service_date": "2026-01-05" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // January: 100 units on the asset's value, 50 on another.
    f.statistic(&t, "2026-01-31", "100", &f.job).await;
    f.statistic(&t, "2026-01-31", "50", &f.other_job).await;
    let january = f.depreciate(&t, "2026-01-31").await;
    assert_eq!(Fixture::amount_of(&january, &asset), 120.0);
    assert_eq!(Fixture::amount_of(&january, &line), 100.0);
    f.statistic(&t, "2026-02-27", "300", &f.job).await;
    let february = f.depreciate(&t, "2026-02-28").await;
    assert_eq!(Fixture::amount_of(&february, &asset), 360.0);

    // A revision for a month already depreciated is refused: no restating.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.revise_estimate",
            json!({ "id": asset, "from": "2026-02-01", "remaining_units": "200" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // From March: 200 units left instead of 600; 720 left to depreciate.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.revise_estimate",
            json!({ "id": asset, "from": "2026-03-01", "remaining_units": "200",
                    "reason": "less output expected" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The straight line: 800 left over 4 months instead of 8, salvage 200.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.revise_estimate",
            json!({ "id": line, "from": "2026-03-15", "remaining_life_months": 4,
                    "salvage_value": "200" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, schedule) = t
        .command(&t.admin, "asset.schedule", json!({ "id": line }))
        .await;
    assert_eq!(status, StatusCode::OK, "{schedule}");
    assert_eq!(schedule["current"]["from_month"], "2026-03-01");
    assert_eq!(dec(&schedule["current"]["accumulated"]), 200.0);
    let months = schedule["months"].as_array().unwrap();
    assert_eq!(months.len(), 6, "{schedule}");
    assert_eq!(dec(&months[2]["amount"]), 150.0);
    assert_eq!(dec(&months[5]["book_value"]), 200.0);

    // The run before the revisions is no longer reversed.
    let (status, body) = t
        .command(
            &t.admin,
            "depreciation_run.reverse",
            json!({ "id": february["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    f.statistic(&t, "2026-03-31", "100", &f.job).await;
    let march = f.depreciate(&t, "2026-03-31").await;
    assert_eq!(Fixture::amount_of(&march, &asset), 360.0);
    assert_eq!(Fixture::amount_of(&march, &line), 150.0);
    // More units than expected: never below the salvage value.
    f.statistic(&t, "2026-04-30", "500", &f.job).await;
    let april = f.depreciate(&t, "2026-04-30").await;
    assert_eq!(Fixture::amount_of(&april, &asset), 360.0);
    assert_eq!(entity(&t, &asset).await["status"], "fully_depreciated");
    let register = f.register(&t, "2026-04-30").await;
    assert_eq!(dec(&row(&register, &asset)["book_value"]), 0.0);
    assert_eq!(dec(&row(&register, &line)["book_value"]), 500.0);

    // Units stated by hand, and days in service times the quantity.
    let stated = f
        .bought(&t, "S-1", &f.in_use, "1600", "600", "2026-05-01")
        .await;
    let daily = f
        .bought(&t, "D-1", &f.in_use, "1600", "3100", "2026-05-01")
        .await;
    for (asset, source) in [(&stated, "stated"), (&daily, "days")] {
        let (status, body) = t
            .patch(
                &t.admin,
                &format!("/api/entities/asset/{asset}"),
                json!({ "units_source": source }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for (asset, units, quantity) in [(&stated, "60", "1"), (&daily, "620", "2")] {
        let (status, body) = t
            .command(
                &t.admin,
                "asset.put_in_service",
                json!({ "id": asset, "in_service_date": "2026-05-01", "total_units": units,
                        "quantity": quantity }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = t
        .command(
            &t.admin,
            "asset.record_units",
            json!({ "id": stated, "month": "2026-05-12", "units": "6" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let may = f.depreciate(&t, "2026-05-31").await;
    assert_eq!(Fixture::amount_of(&may, &stated), 60.0);
    // 31 days times 2 units: a tenth of 620 unit-days.
    assert_eq!(Fixture::amount_of(&may, &daily), 310.0);
    t.stop().await;
}

#[tokio::test]
async fn a_transfer_moves_an_asset_and_its_balances_to_another_class() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let asset = f
        .bought(&t, "T-1", &f.developing, "1500", "1000", "2026-01-05")
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-01-05" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.depreciate(&t, "2026-01-31").await;
    f.depreciate(&t, "2026-02-28").await;

    // Not into a month already depreciated, nor ahead of the depreciation.
    let (status, body) = f
        .document(
            &t,
            "asset_transfer",
            "2026-02-10",
            json!({ "asset_id": asset, "to_class_id": f.in_use }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = f
        .document(
            &t,
            "asset_transfer",
            "2026-03-31",
            json!({ "asset_id": asset, "to_class_id": f.in_use }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let (status, transfer) = f
        .document(
            &t,
            "asset_transfer",
            "2026-02-28",
            json!({ "asset_id": asset, "to_class_id": f.in_use }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{transfer}");
    assert_eq!(dec(&transfer["body"]["cost"]), 1000.0);
    assert_eq!(dec(&transfer["body"]["accumulated"]), 200.0);
    assert_eq!(f.balance(&t, "1500").await, 0.0);
    assert_eq!(f.balance(&t, "1510").await, 0.0);
    assert_eq!(f.balance(&t, "1600").await, 1000.0);
    assert_eq!(f.balance(&t, "1610").await, -200.0);
    assert_eq!(entity(&t, &asset).await["class_id"], f.in_use);
    // The register on a day before the transfer still has the old class.
    let before = f.register(&t, "2026-02-27").await;
    assert_eq!(row(&before, &asset)["class_code"], "DEV");
    let after = f.register(&t, "2026-02-28").await;
    assert_eq!(row(&after, &asset)["class_code"], "USE");

    // Depreciation goes on as before, on the new class's accounts.
    let march = f.depreciate(&t, "2026-03-31").await;
    assert_eq!(Fixture::amount_of(&march, &asset), 100.0);
    assert_eq!(f.balance(&t, "1610").await, -300.0);
    // Reversed only while nothing followed.
    let (status, body) = t
        .command(
            &t.admin,
            "asset_transfer.reverse",
            json!({ "id": transfer["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "depreciation_run.reverse",
            json!({ "id": march["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset_transfer.reverse",
            json!({ "id": transfer["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(entity(&t, &asset).await["class_id"], f.developing);
    assert_eq!(f.balance(&t, "1500").await, 1000.0);
    assert_eq!(f.balance(&t, "1510").await, -200.0);
    f.register(&t, "2026-03-31").await;

    // Under construction, what was collected moves to the new class's
    // construction account.
    let building = t
        .create(
            "asset",
            json!({ "company_id": f.c.id, "class_id": f.developing, "code": "T-2", "name": "Group" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.start_construction",
            json!({ "id": building, "cost_object_id": f.job, "from": "2026-04-01" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.spend(&t, "6000", "400", "2026-04-10", Some(&f.job)).await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.capitalise_costs",
            json!({ "company_id": f.c.id, "period_end": "2026-04-30" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, moved) = f
        .document(
            &t,
            "asset_transfer",
            "2026-05-01",
            json!({ "asset_id": building, "to_class_id": f.in_use }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(dec(&moved["body"]["construction"]), 400.0);
    assert_eq!(f.balance(&t, "1520").await, 0.0);
    assert_eq!(f.balance(&t, "1620").await, 400.0);
    f.register(&t, "2026-05-01").await;
    t.stop().await;
}

#[tokio::test]
async fn a_disposal_of_some_units_takes_their_share_and_drafts_the_invoice() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let asset = f
        .bought(&t, "P-1", &f.developing, "1500", "1000", "2026-01-05")
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-01-05", "quantity": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.depreciate(&t, "2026-01-31").await;
    f.depreciate(&t, "2026-02-28").await;
    let customer = t
        .create("customer", json!({ "code": "BUYER", "name": "Buyer" }))
        .await;

    // More units than there are is refused.
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/asset_disposal",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-31",
                    "body": { "asset_id": asset, "quantity": "11" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{draft}");

    // Four of ten in March: March is depreciated first (100), then 4/10 of
    // the cost (400) and of the depreciation (300 -> 120) leave; sold for
    // 300 against a book value of 280.
    let (status, disposal) = f
        .document(
            &t,
            "asset_disposal",
            "2026-03-31",
            json!({ "asset_id": asset, "quantity": "4", "proceeds": "300",
                    "proceeds_account_id": f.account["1200"], "customer_id": customer }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{disposal}");
    let body = &disposal["body"];
    assert_eq!(body["partial"], true);
    assert_eq!(dec(&body["depreciation"]), 100.0);
    assert_eq!(dec(&body["cost"]), 400.0);
    assert_eq!(dec(&body["accumulated"]), 120.0);
    assert_eq!(dec(&body["gain"]), 20.0);
    assert_eq!(f.balance(&t, "1500").await, 600.0);
    assert_eq!(f.balance(&t, "1510").await, -180.0);
    assert_eq!(f.balance(&t, "1200").await, 300.0);
    assert_eq!(f.balance(&t, "4900").await, -20.0);
    let left = entity(&t, &asset).await;
    assert_eq!(left["status"], "in_service");
    assert_eq!(dec(&left["quantity"]), 6.0);

    // The invoice for the proceeds is a draft to the customer, on the
    // proceeds account.
    let invoice = body["sales_invoice_id"].as_str().unwrap().to_owned();
    let (status, sale) = t
        .get(&t.admin, &format!("/api/documents/sales_invoice/{invoice}"))
        .await;
    assert_eq!(status, StatusCode::OK, "{sale}");
    assert_eq!(sale["status"], "draft");
    assert_eq!(sale["body"]["customer_id"], customer);
    let line = &sale["body"]["lines"][0];
    assert_eq!(line["account_id"], f.account["1200"]);
    assert_eq!(dec(&line["qty"]), 4.0);
    assert_eq!(dec(&line["unit_price"]), 75.0);

    // The six left: 420 over the seven months left.
    let april = f.depreciate(&t, "2026-04-30").await;
    assert_eq!(Fixture::amount_of(&april, &asset), 60.0);
    let register = f.register(&t, "2026-04-30").await;
    assert_eq!(dec(&row(&register, &asset)["cost"]), 600.0);
    assert_eq!(dec(&row(&register, &asset)["accumulated"]), 240.0);
    let march = f.register(&t, "2026-03-30").await;
    assert_eq!(dec(&row(&march, &asset)["cost"]), 1000.0);

    // Reversing it waits for the depreciation after it.
    let (status, body) = t
        .command(
            &t.admin,
            "asset_disposal.reverse",
            json!({ "id": disposal["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "depreciation_run.reverse",
            json!({ "id": april["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset_disposal.reverse",
            json!({ "id": disposal["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(dec(&entity(&t, &asset).await["quantity"]), 10.0);
    assert_eq!(f.balance(&t, "1500").await, 1000.0);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM document WHERE id = '{invoice}'"
        ))
        .await,
        0
    );

    // The rest go: all of what is left.
    let (status, all) = f
        .document(
            &t,
            "asset_disposal",
            "2026-04-30",
            json!({ "asset_id": asset }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{all}");
    assert_eq!(all["body"]["partial"], false);
    assert_eq!(dec(&all["body"]["cost"]), 1000.0);
    assert_eq!(dec(&all["body"]["accumulated"]), 400.0);
    assert_eq!(entity(&t, &asset).await["status"], "disposed");
    f.register(&t, "2026-04-30").await;
    t.stop().await;
}

/// Review fixes: what a sweep moves leaves out the year-end close and the
/// asset's own disposals; a disposal does not go behind a sweep; one asset
/// under construction per cost object; a disposal of some units under
/// construction and the completion after it.
#[tokio::test]
async fn a_sweep_moves_only_costs_and_a_cost_object_builds_one_asset() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let equity = t
        .create(
            "account",
            json!({ "company_id": f.c.id, "code": "3000", "name": "Retained",
                    "account_type": "equity" }),
        )
        .await;
    let asset = t
        .create(
            "asset",
            json!({ "company_id": f.c.id, "class_id": f.developing, "code": "R-1", "name": "Group" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.start_construction",
            json!({ "id": asset, "cost_object_id": f.job, "from": "2026-11-01", "quantity": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // One asset under construction per cost object, by the command and by
    // the database.
    let second = t
        .create(
            "asset",
            json!({ "company_id": f.c.id, "class_id": f.developing, "code": "R-2", "name": "Other" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.start_construction",
            json!({ "id": second, "cost_object_id": f.job, "from": "2026-11-01" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("R-1"), "{body}");
    let raw = sqlx::query(
        "UPDATE asset SET status = 'under_construction', cost_object_id = $2,
             construction_from = '2026-11-01'
         WHERE id = $1",
    )
    .bind(uuid::Uuid::parse_str(&second).unwrap())
    .bind(uuid::Uuid::parse_str(&f.job).unwrap())
    .execute(&t.pool)
    .await;
    let error = raw.expect_err("a second asset under construction on the same cost object");
    assert!(
        error.to_string().contains("asset_constructing_cost_object"),
        "{error}"
    );

    f.spend(&t, "6000", "1000", "2026-11-10", Some(&f.job))
        .await;
    let (status, run) = t
        .command(
            &t.admin,
            "asset.capitalise_costs",
            json!({ "company_id": f.c.id, "period_end": "2026-11-30" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(f.balance(&t, "1520").await, 1000.0);

    // A disposal under construction does not go behind the sweep: what
    // the sweep moved after its date would stay on the construction
    // account.
    let (status, body) = f
        .document(
            &t,
            "asset_disposal",
            "2026-11-15",
            json!({ "asset_id": asset, "quantity": "4" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Four of ten go for nothing: a loss of 400 on the cost object.
    let (status, disposal) = f
        .document(
            &t,
            "asset_disposal",
            "2026-12-01",
            json!({ "asset_id": asset, "quantity": "4" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{disposal}");
    assert_eq!(dec(&disposal["body"]["cost"]), 400.0);
    assert_eq!(f.balance(&t, "1520").await, 600.0);
    assert_eq!(f.balance(&t, "6900").await, 400.0);

    // December's cost, then the year is closed before its last sweep.
    f.spend(&t, "6000", "500", "2026-12-10", Some(&f.job)).await;
    let (status, close) = f
        .document(
            &t,
            "year_end_close",
            "2026-12-31",
            json!({ "fiscal_period_id": f.c.period, "retained_earnings_account_id": equity }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{close}");
    let (status, body) = t
        .command(
            &t.admin,
            "fiscal_period.reopen",
            json!({ "id": f.c.period }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The sweep moves December's 500: not nothing (the close brought the
    // expense account to zero on the cost object) and not the loss.
    let (status, run) = t
        .command(
            &t.admin,
            "asset.capitalise_costs",
            json!({ "company_id": f.c.id, "period_end": "2026-12-31" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{run}");
    assert_eq!(dec(&run["summary"]["amount"]), 500.0, "{run}");
    assert_eq!(f.balance(&t, "1520").await, 1100.0);
    let lines = run["body"]["lines"].as_array().unwrap();
    assert!(
        lines.iter().all(|l| l["account_id"] != f.account["6900"]),
        "{run}"
    );

    // Into service at 1100. Some units that went under construction went
    // before: the completion is reversed past them, and they are not
    // brought back onto an asset in service.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-12-31" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(dec(&body["cost"]), 1100.0);
    let (status, body) = t
        .command(
            &t.admin,
            "asset_disposal.reverse",
            json!({ "id": disposal["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let completion: String = sqlx::query_scalar(
        "SELECT d.id::text FROM document d JOIN construction_run r ON r.document_id = d.id
         WHERE r.kind = 'completion' AND r.asset_id = $1::uuid",
    )
    .bind(&asset)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let (status, body) = t
        .command(
            &t.admin,
            "construction_run.reverse",
            json!({ "id": completion }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Under construction again, the cost object is still its own.
    let (status, body) = t
        .command(
            &t.admin,
            "asset_disposal.reverse",
            json!({ "id": disposal["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.balance(&t, "1520").await, 1500.0);
    t.stop().await;
}

/// Review fixes: a transfer and a disposal of some units on the same day
/// are reversed in the order they were posted; where the units come from
/// changes by a revision once the asset is depreciated.
#[tokio::test]
async fn transfers_and_disposals_reverse_in_order_and_units_change_by_revision() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let asset = f
        .bought(&t, "X-1", &f.developing, "1500", "1000", "2026-01-05")
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": asset, "in_service_date": "2026-01-05", "quantity": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    f.depreciate(&t, "2026-01-31").await;
    f.depreciate(&t, "2026-02-28").await;

    // Transferred, then four of ten disposed of, both on 28 February.
    let (status, transfer) = f
        .document(
            &t,
            "asset_transfer",
            "2026-02-28",
            json!({ "asset_id": asset, "to_class_id": f.in_use }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{transfer}");
    let (status, disposal) = f
        .document(
            &t,
            "asset_disposal",
            "2026-02-28",
            json!({ "asset_id": asset, "quantity": "4" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{disposal}");
    assert_eq!(f.balance(&t, "1600").await, 600.0);

    // The transfer waits for the disposal after it.
    let (status, body) = t
        .command(
            &t.admin,
            "asset_transfer.reverse",
            json!({ "id": transfer["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset_disposal.reverse",
            json!({ "id": disposal["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset_transfer.reverse",
            json!({ "id": transfer["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(f.balance(&t, "1500").await, 1000.0);

    // The other way round: a disposal waits for the transfer after it.
    let (status, disposal) = f
        .document(
            &t,
            "asset_disposal",
            "2026-02-28",
            json!({ "asset_id": asset, "quantity": "4" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{disposal}");
    let (status, transfer) = f
        .document(
            &t,
            "asset_transfer",
            "2026-02-28",
            json!({ "asset_id": asset, "to_class_id": f.in_use }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{transfer}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset_disposal.reverse",
            json!({ "id": disposal["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // A revision after the transfer holds it too.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.revise_estimate",
            json!({ "id": asset, "from": "2026-03-01", "salvage_value": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset_transfer.reverse",
            json!({ "id": transfer["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Units of production: where the units come from is fixed on the
    // asset once depreciated, and changes by a revision.
    let machine = f
        .bought(&t, "U-1", &f.in_use, "1600", "600", "2026-05-01")
        .await;
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/asset/{machine}"),
            json!({ "units_source": "stated" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset.put_in_service",
            json!({ "id": machine, "in_service_date": "2026-05-01", "total_units": "60" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset.record_units",
            json!({ "id": machine, "month": "2026-05-01", "units": "6" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let may = f.depreciate(&t, "2026-05-31").await;
    assert_eq!(Fixture::amount_of(&may, &machine), 60.0);
    for change in [
        json!({ "units_source": "statistic", "units_account_id": f.output }),
        json!({ "units_value_id": f.other_job }),
    ] {
        let (status, body) = t
            .patch(&t.admin, &format!("/api/entities/asset/{machine}"), change)
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    // Statistics without an account are refused.
    let (status, body) = t
        .command(
            &t.admin,
            "asset.revise_estimate",
            json!({ "id": machine, "from": "2026-06-01", "units_source": "statistic" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "asset.revise_estimate",
            json!({ "id": machine, "from": "2026-06-01", "units_source": "statistic",
                    "units_account_id": f.output, "units_value_id": f.job,
                    "reason": "metered from June" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["units_source"], "statistic");
    assert_eq!(body["units_account_id"], f.output);
    // June reads the statistics: 9 of the 54 units left, 90.
    f.statistic(&t, "2026-06-30", "9", &f.job).await;
    let june = f.depreciate(&t, "2026-06-30").await;
    assert_eq!(Fixture::amount_of(&june, &machine), 90.0);
    t.stop().await;
}
