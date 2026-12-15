//! Review 10: units of measure in production, transfers and planning.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

struct Co {
    c: String,
    plant: String,
    offset: String,
}

async fn company(t: &TestApp) -> Co {
    let created = run(
        t,
        "company.setup",
        json!({ "template": "us_manufacturer", "code": "RTEN", "name": "Review Ten",
                "first_year": 2026, "years": 1 }),
    )
    .await;
    let c = created["company"]["id"].as_str().unwrap().to_owned();
    let plant = t
        .create(
            "warehouse",
            json!({ "company_id": c, "code": "PLANT", "name": "Plant" }),
        )
        .await;
    let offset = t
        .create(
            "account",
            json!({ "company_id": c, "code": "5190", "name": "Stock found",
                    "account_type": "expense" }),
        )
        .await;
    Co { c, plant, offset }
}

async fn draft(t: &TestApp, co: &Co, doc_type: &str, body: Value) -> Value {
    let (status, d) = t
        .post(
            &t.admin,
            &format!("/api/documents/{doc_type}"),
            json!({ "company_id": co.c, "doc_date": "2026-03-02", "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{doc_type}: {d}");
    d
}

/// A bill written per dozen of the product, an order to make ten each:
/// ten twelfths of a run. The component takes 24 kg a dozen, so 20 kg,
/// reckoned in one step (24 x 10 / 12), not through 0.8333... runs.
#[tokio::test]
async fn an_order_in_stock_units_of_a_bill_by_the_dozen_releases() {
    let t = TestApp::start().await;
    let co = company(&t).await;
    let steel = t
        .create(
            "item",
            json!({ "code": "STEEL", "name": "Steel", "uom": "kg" }),
        )
        .await;
    let frame = t
        .create(
            "item",
            json!({ "code": "FRAME", "name": "Frame", "uom": "each" }),
        )
        .await;
    t.create(
        "item_uom",
        json!({ "item_id": frame, "uom": "dozen", "factor": "12", "purchase": false,
                "sales": true }),
    )
    .await;
    let bom = t
        .create(
            "bom",
            json!({ "item_id": frame, "code": "FRAME-12", "name": "Frames by the dozen",
                    "output_qty": "1", "output_uom": "dozen" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": steel, "qty": "24" }),
    )
    .await;
    let order = draft(
        &t,
        &co,
        "production_order",
        json!({ "bom_id": bom, "qty": "10", "warehouse_id": co.plant }),
    )
    .await;
    let (status, released) = t
        .command(
            &t.admin,
            "production_order.release",
            json!({ "id": id(&order) }),
        )
        .await;
    let component = if status == StatusCode::OK {
        dec(&released["body"]["components"][0]["qty"])
    } else {
        -1.0
    };
    t.stop().await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(component, 20.0, "{released}");
}

/// Sound: an adjustment in pounds of an item kept in kilograms at a cost
/// per pound, moved in pounds, both reversed: the ledgers agree and the
/// level is back to nothing.
#[tokio::test]
async fn pounds_of_steel_found_moved_and_taken_back() {
    let t = TestApp::start().await;
    let co = company(&t).await;
    let steel = t
        .create(
            "item",
            json!({ "code": "STEEL", "name": "Steel", "uom": "kg" }),
        )
        .await;
    t.create(
        "item_uom",
        json!({ "item_id": steel, "uom": "lb", "factor": "0.453592", "purchase": false,
                "sales": false }),
    )
    .await;
    let yard = t
        .create(
            "warehouse",
            json!({ "company_id": co.c, "code": "YARD", "name": "Yard" }),
        )
        .await;
    let found = draft(
        &t,
        &co,
        "stock_adjustment",
        json!({ "offset_account_id": co.offset, "lines": [
            { "item_id": steel, "warehouse_id": co.plant, "qty": "7", "uom": "lb",
              "unit_cost": "0.37" }] }),
    )
    .await;
    let shown = dec(&found["body"]["lines"][0]["qty"]);
    run(&t, "stock_adjustment.post", json!({ "id": id(&found) })).await;
    let transfer = draft(
        &t,
        &co,
        "stock_transfer",
        json!({ "from_warehouse_id": co.plant, "to_warehouse_id": yard, "lines": [
            { "item_id": steel, "qty": "3", "uom": "lb" }] }),
    )
    .await;
    run(&t, "stock_transfer.post", json!({ "id": id(&transfer) })).await;
    let levels: Vec<(String, String)> = sqlx::query_as(
        "SELECT qty::text, value::text FROM stock_level WHERE item_id = $1::uuid ORDER BY qty",
    )
    .bind(&steel)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    let mid = erpcraft_server::verify::verify(&t.pool, None)
        .await
        .unwrap();
    run(&t, "stock_transfer.reverse", json!({ "id": id(&transfer) })).await;
    run(&t, "stock_adjustment.reverse", json!({ "id": id(&found) })).await;
    let after: Vec<(String, String)> = sqlx::query_as(
        "SELECT qty::text, value::text FROM stock_level WHERE item_id = $1::uuid ORDER BY qty",
    )
    .bind(&steel)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    let end = erpcraft_server::verify::verify(&t.pool, None)
        .await
        .unwrap();
    t.stop().await;
    assert_eq!(shown, 7.0);
    // 3 lb = 1.360776 kg at the yard, 4 lb = 1.814368 kg at the plant;
    // 7 lb at 0.37 = 2.59: 1.11 moved, 1.48 left.
    assert_eq!(
        levels,
        vec![
            ("1.360776".to_owned(), "1.1100".to_owned()),
            ("1.814368".to_owned(), "1.4800".to_owned())
        ],
        "{levels:?}"
    );
    assert!(mid.ok, "{}", mid.text());
    assert!(end.ok, "{}", end.text());
    assert!(
        after
            .iter()
            .all(|(q, v)| q.parse::<f64>().unwrap() == 0.0 && v.parse::<f64>().unwrap() == 0.0),
        "{after:?}"
    );
}

/// A draft saved in a unit keeps the factor it was saved with: the
/// product's dozen becoming ten, saving the draft again as it reads (one
/// dozen) still makes twelve, and an adjustment's line still adds twelve.
#[tokio::test]
async fn saving_a_draft_again_after_its_units_factor_changed_keeps_its_stock_quantity() {
    let t = TestApp::start().await;
    let co = company(&t).await;
    let steel = t
        .create(
            "item",
            json!({ "code": "STEEL", "name": "Steel", "uom": "kg" }),
        )
        .await;
    let frame = t
        .create(
            "item",
            json!({ "code": "FRAME", "name": "Frame", "uom": "each" }),
        )
        .await;
    let dozen = t
        .create(
            "item_uom",
            json!({ "item_id": frame, "uom": "dozen", "factor": "12" }),
        )
        .await;
    let bom = t
        .create(
            "bom",
            json!({ "item_id": frame, "code": "FRAME-1", "name": "Frame",
                    "output_qty": "1" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": steel, "qty": "2" }),
    )
    .await;
    let order = draft(
        &t,
        &co,
        "production_order",
        json!({ "bom_id": bom, "qty": "1", "uom": "dozen", "warehouse_id": co.plant }),
    )
    .await;
    let adjustment = draft(
        &t,
        &co,
        "stock_adjustment",
        json!({ "offset_account_id": co.offset, "lines": [
            { "item_id": frame, "warehouse_id": co.plant, "qty": "1", "uom": "dozen",
              "unit_cost": "120" }] }),
    )
    .await;
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/item_uom/{dozen}"),
            json!({ "factor": "10" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for (doc_type, d) in [
        ("production_order", &order),
        ("stock_adjustment", &adjustment),
    ] {
        let (status, saved) = t
            .patch(
                &t.admin,
                &format!("/api/documents/{doc_type}/{}", id(d)),
                json!({ "version": d["version"], "body": d["body"] }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{doc_type}: {saved}");
    }
    let made: String =
        sqlx::query_scalar("SELECT qty::text FROM production_order WHERE document_id = $1::uuid")
            .bind(id(&order))
            .fetch_one(&t.pool)
            .await
            .unwrap();
    let added: String = sqlx::query_scalar(
        "SELECT qty::text FROM stock_adjustment_line WHERE document_id = $1::uuid",
    )
    .bind(id(&adjustment))
    .fetch_one(&t.pool)
    .await
    .unwrap();
    t.stop().await;
    assert_eq!(made.parse::<f64>().unwrap(), 12.0, "made {made}");
    assert_eq!(added.parse::<f64>().unwrap(), 12.0, "added {added}");
}
