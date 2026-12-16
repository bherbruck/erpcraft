//! Statistical quantities: non-money amounts in their own ledger, posted by
//! the statistical journal with dimensions, reversed with their posting,
//! reported per account and dimension and beside the money of a cost
//! object, and never part of balances or the trial balance.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec, id};
use serde_json::{Value, json};

struct Fixture {
    c: Company,
    expense: String,
    object: String,
    north: String,
    south: String,
    unit_days: String,
    headcount: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("ACME", "USD").await;
    let expense = t
        .create(
            "account",
            json!({ "company_id": c.id, "code": "6000", "name": "Costs", "account_type": "expense" }),
        )
        .await;
    let object = t
        .create(
            "dimension",
            json!({ "company_id": c.id, "code": "LOT", "name": "Cost object" }),
        )
        .await;
    let value = |code: &'static str| {
        let (company, object) = (c.id.clone(), object.clone());
        async move {
            t.create(
                "dimension_value",
                json!({ "company_id": company, "dimension_id": object, "code": code, "name": code }),
            )
            .await
        }
    };
    let north = value("NORTH").await;
    let south = value("SOUTH").await;
    let stat = |code: &'static str, unit: &'static str| {
        let company = c.id.clone();
        async move {
            t.create(
                "statistical_account",
                json!({ "company_id": company, "code": code, "name": code, "unit": unit }),
            )
            .await
        }
    };
    let unit_days = stat("UNITDAYS", "unit-days").await;
    let headcount = stat("HEADS", "people").await;
    Fixture {
        c,
        expense,
        object,
        north,
        south,
        unit_days,
        headcount,
    }
}

impl Fixture {
    async fn journal(&self, t: &TestApp, date: &str, lines: Value) -> (StatusCode, Value) {
        let (status, draft) = t
            .post(
                &t.admin,
                "/api/documents/statistical_journal",
                json!({ "company_id": self.c.id, "doc_date": date, "body": { "lines": lines } }),
            )
            .await;
        if status != StatusCode::CREATED {
            return (status, draft);
        }
        t.command(
            &t.admin,
            "statistical_journal.post",
            json!({ "id": id(&draft) }),
        )
        .await
    }

    async fn statistics(&self, t: &TestApp, input: Value) -> Vec<Value> {
        let mut input = input;
        input["company_id"] = json!(self.c.id);
        let (status, body) = t.command(&t.admin, "gl.statistics", input).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["rows"].as_array().unwrap().clone()
    }
}

fn qty_of(rows: &[Value], code: &str, value: Option<&str>) -> f64 {
    rows.iter()
        .find(|r| r["code"] == code && r["dimension_value_id"].as_str() == value)
        .map_or(0.0, |r| dec(&r["qty"]))
}

#[tokio::test]
async fn statistical_quantities_post_with_dimensions_and_stay_out_of_the_money() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let (status, doc) = f
        .journal(
            &t,
            "2026-03-31",
            json!([
                { "statistical_account_id": f.unit_days, "qty": "3000", "dimension_value_ids": [f.north] },
                { "statistical_account_id": f.unit_days, "qty": "1000", "dimension_value_ids": [f.south] },
                { "statistical_account_id": f.headcount, "qty": "12" },
            ]),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{doc}");
    let entries = doc["postings"][0]["entries"]["statistics"]
        .as_array()
        .unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["dimensions"], "LOT:NORTH");
    assert_eq!(entries[0]["unit"], "unit-days");
    assert!(doc["postings"][0]["entries"].get("gl").is_none());

    // Totals, per value of the dimension: an allocation basis.
    let rows = f.statistics(&t, json!({})).await;
    assert_eq!(qty_of(&rows, "UNITDAYS", None), 4000.0);
    assert_eq!(qty_of(&rows, "HEADS", None), 12.0);
    let rows = f
        .statistics(&t, json!({ "group_by_dimension_id": f.object }))
        .await;
    assert_eq!(qty_of(&rows, "UNITDAYS", Some(&f.north)), 3000.0);
    assert_eq!(qty_of(&rows, "UNITDAYS", Some(&f.south)), 1000.0);
    let rows = f
        .statistics(&t, json!({ "dimension_value_ids": [f.south] }))
        .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(qty_of(&rows, "UNITDAYS", None), 1000.0);
    let rows = f.statistics(&t, json!({ "from": "2026-04-01" })).await;
    assert!(rows.is_empty());

    // The trial balance knows nothing of them.
    let (status, tb) = t
        .command(
            &t.admin,
            "gl.trial_balance",
            json!({ "company_id": f.c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tb}");
    assert_eq!(dec(&tb["total_debit"]), 0.0);
    assert_eq!(t.count("SELECT count(*) FROM gl_entry").await, 0);

    // Beside the money of a cost object: cost per unit-day.
    let (status, je) = t
        .post(
            &t.admin,
            "/api/documents/journal_entry",
            json!({ "company_id": f.c.id, "doc_date": "2026-03-31", "body": { "lines": [
                { "account_id": f.expense, "debit": "600", "dimension_value_ids": [f.north] },
                { "account_id": f.c.cash, "credit": "600" },
            ]}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{je}");
    let (status, body) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&je) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, report) = t
        .command(
            &t.admin,
            "gl.cost_objects",
            json!({ "company_id": f.c.id, "dimension_id": f.object, "value_ids": [f.north] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    let north = &report["cost_objects"][0];
    assert_eq!(dec(&north["cost"]), 600.0);
    assert_eq!(north["statistics"][0]["code"], "UNITDAYS");
    assert_eq!(dec(&north["statistics"][0]["qty"]), 3000.0);
    let (_, drill) = t
        .command(
            &t.admin,
            "gl.cost_object_entries",
            json!({ "value_id": f.north }),
        )
        .await;
    assert_eq!(drill["statistics"].as_array().unwrap().len(), 1);
    assert_eq!(drill["statistics"][0]["doc_type"], "statistical_journal");

    // Reversal negates them.
    let (status, body) = t
        .command(
            &t.admin,
            "statistical_journal.reverse",
            json!({ "id": doc["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = f.statistics(&t, json!({})).await;
    assert_eq!(qty_of(&rows, "UNITDAYS", None), 0.0);
    t.stop().await;
}

#[tokio::test]
async fn statistical_lines_are_checked() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    // Zero, an account of no company of ours, and a closed cost object.
    let (status, body) = f
        .journal(
            &t,
            "2026-03-31",
            json!([{ "statistical_account_id": f.unit_days, "qty": "0" }]),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = f
        .journal(
            &t,
            "2026-03-31",
            json!([{ "statistical_account_id": f.expense, "qty": "1" }]),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "dimension_value.close",
            json!({ "id": f.south, "closed_on": "2026-03-01" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = f
        .journal(
            &t,
            "2026-03-31",
            json!([{ "statistical_account_id": f.unit_days, "qty": "5",
                     "dimension_value_ids": [f.south] }]),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("was closed on 2026-03-01"),
        "{body}"
    );
    // The unit of an account with entries does not change.
    let (status, _) = f
        .journal(
            &t,
            "2026-03-31",
            json!([{ "statistical_account_id": f.unit_days, "qty": "5" }]),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/statistical_account/{}", f.unit_days),
            json!({ "unit": "hours" }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    t.stop().await;
}
