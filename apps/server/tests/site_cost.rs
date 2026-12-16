//! Standard cost per site: an item's standard at one site differs from the
//! company's. Stock in that site's warehouses is valued and revalued at the
//! site's standard, elsewhere at the company's; a transfer between the
//! sites puts the difference to the stock variance; production at the site
//! measures its variances against the site's standard; and a company with
//! no site standards works as before.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

struct Plants {
    c: String,
    plant: String,
    depot: String,
    /// Each site and its value of the SITE dimension.
    sites: Vec<(String, String)>,
    vendor: String,
    steel: String,
    bolt: String,
    widget: String,
    bom: String,
    revaluation: String,
    material_variance: String,
    rate_variance: String,
}

async fn plants(t: &TestApp) -> Plants {
    let (status, body) = t
        .command(
            &t.admin,
            "company.setup",
            json!({ "template": "us_manufacturer", "code": "SITES", "name": "Sites Inc",
                    "first_year": 2026, "years": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let c = body["company"]["id"].as_str().unwrap().to_owned();
    let account = |code: &'static str, purpose: &'static str| {
        let c = c.clone();
        async move {
            let account = t
                .create(
                    "account",
                    json!({ "company_id": c, "code": code, "name": purpose,
                            "account_type": "expense" }),
                )
                .await;
            t.create(
                "account_rule",
                json!({ "company_id": c, "purpose": purpose, "account_id": account }),
            )
            .await;
            account
        }
    };
    let revaluation = account("5071", "standard_cost_revaluation").await;
    let material_variance = account("5072", "material_variance").await;
    let rate_variance = account("5073", "production_rate_variance").await;
    let dimension = t
        .create(
            "dimension",
            json!({ "company_id": c, "code": "SITE", "name": "Site" }),
        )
        .await;
    let mut sites = vec![];
    for code in ["EAST", "WEST"] {
        let site = t
            .create(
                "site",
                json!({ "company_id": c, "code": code, "name": code }),
            )
            .await;
        let value = t
            .create(
                "dimension_value",
                json!({ "company_id": c, "dimension_id": dimension, "code": code, "name": code }),
            )
            .await;
        t.create(
            "dimension_rule",
            json!({ "company_id": c, "scope_type": "site", "scope_id": site, "value_id": value }),
        )
        .await;
        sites.push((site, value));
    }
    let plant = t
        .create(
            "warehouse",
            json!({ "company_id": c, "code": "PLANT", "name": "Plant", "site_id": sites[0].0 }),
        )
        .await;
    let depot = t
        .create(
            "warehouse",
            json!({ "company_id": c, "code": "DEPOT", "name": "Depot", "site_id": sites[1].0 }),
        )
        .await;
    t.create(
        "policy_rule",
        json!({ "company_id": c, "point": "stock_transfer.between_sites", "effect": "allow",
                "condition": null }),
    )
    .await;
    let vendor = t
        .create("vendor", json!({ "code": "MILL", "name": "Steel Mill" }))
        .await;
    let item = |code: &'static str| async move {
        t.create("item", json!({ "code": code, "name": code }))
            .await
    };
    let steel = item("STEEL").await;
    let bolt = item("BOLT").await;
    let widget = item("WIDGET").await;
    // A widget is 2 steel.
    let bom = t
        .create(
            "bom",
            json!({ "item_id": widget, "code": "W-1", "name": "Widget", "output_qty": "1" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": steel, "qty": "2" }),
    )
    .await;
    Plants {
        c,
        plant,
        depot,
        sites,
        vendor,
        steel,
        bolt,
        widget,
        bom,
        revaluation,
        material_variance,
        rate_variance,
    }
}

impl Plants {
    async fn draft(&self, t: &TestApp, doc_type: &str, date: &str, body: Value) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                &format!("/api/documents/{doc_type}"),
                json!({ "company_id": self.c, "doc_date": date, "body": body }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        draft
    }

    async fn ok(&self, t: &TestApp, command: &str, input: Value) -> Value {
        let (status, body) = t.command(&t.admin, command, input).await;
        assert_eq!(status, StatusCode::OK, "{command}: {body}");
        body
    }

    /// Bought and received into `warehouse`: `qty` at `price`.
    async fn buy(&self, t: &TestApp, item: &str, warehouse: &str, qty: &str, price: &str) {
        let order = self
            .draft(
                t,
                "purchase_order",
                "2026-03-02",
                json!({ "vendor_id": self.vendor, "lines": [
                    { "item_id": item, "warehouse_id": warehouse, "qty": qty,
                      "unit_price": price }] }),
            )
            .await;
        let order = self
            .ok(t, "purchase_order.approve", json!({ "id": id(&order) }))
            .await;
        let receipt = self
            .draft(
                t,
                "purchase_receipt",
                "2026-03-02",
                json!({ "purchase_order_id": order["id"], "lines": [
                    { "order_line_id": order["body"]["lines"][0]["id"], "qty": qty }] }),
            )
            .await;
        self.ok(t, "purchase_receipt.post", json!({ "id": id(&receipt) }))
            .await;
    }

    async fn transfer(&self, t: &TestApp, item: &str, qty: &str, date: &str) {
        let transfer = self
            .draft(
                t,
                "stock_transfer",
                date,
                json!({ "from_warehouse_id": self.plant, "to_warehouse_id": self.depot,
                        "lines": [{ "item_id": item, "qty": qty }] }),
            )
            .await;
        self.ok(t, "stock_transfer.post", json!({ "id": id(&transfer) }))
            .await;
    }

    /// Quantity and value of `item` in `warehouse`.
    async fn at(&self, t: &TestApp, item: &str, warehouse: &str) -> (f64, f64) {
        let body = self
            .ok(
                t,
                "stock.on_hand",
                json!({ "company_id": self.c, "item_id": item, "warehouse_id": warehouse }),
            )
            .await;
        body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .fold((0.0, 0.0), |(q, v), r| {
                (q + dec(&r["qty"]), v + dec(&r["value"]))
            })
    }

    async fn balance(&self, t: &TestApp, account: &str) -> f64 {
        let tb = self
            .ok(t, "gl.trial_balance", json!({ "company_id": self.c }))
            .await;
        tb["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["account_id"] == json!(account))
            .map(|r| dec(&r["debit"]) - dec(&r["credit"]))
            .sum()
    }

    async fn purpose_balance(&self, t: &TestApp, purpose: &str) -> f64 {
        let account: String = sqlx::query_scalar(
            "SELECT account_id::text FROM account_rule
             WHERE company_id = $1::uuid AND purpose = $2 LIMIT 1",
        )
        .bind(&self.c)
        .bind(purpose)
        .fetch_one(&t.pool)
        .await
        .unwrap();
        self.balance(t, &account).await
    }

    /// At each site, the inventory accounts equal the stock's value there.
    async fn sites_agree(&self, t: &TestApp) {
        let inventory: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT account_id::text FROM account_rule
             WHERE company_id = $1::uuid AND purpose IN ('inventory', 'inventory_in_transit')",
        )
        .bind(&self.c)
        .fetch_all(&t.pool)
        .await
        .unwrap();
        for (site, value) in &self.sites {
            let tb = self
                .ok(
                    t,
                    "gl.trial_balance",
                    json!({ "company_id": self.c, "dimension_value_ids": [value] }),
                )
                .await;
            let ledger: f64 = tb["rows"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|r| inventory.contains(&r["account_id"].as_str().unwrap().to_owned()))
                .map(|r| dec(&r["debit"]) - dec(&r["credit"]))
                .sum();
            let stock = self
                .ok(
                    t,
                    "stock.on_hand",
                    json!({ "company_id": self.c, "site_id": site }),
                )
                .await;
            assert!(
                (ledger - dec(&stock["total_value"])).abs() < 0.005,
                "site {site}: ledger {ledger}, stock {stock}"
            );
        }
    }

    async fn version(&self, t: &TestApp, date: &str, lines: Value) -> Value {
        self.draft(t, "cost_version", date, json!({ "lines": lines }))
            .await
    }
}

fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn each_site_values_its_stock_at_its_own_standard() {
    let t = TestApp::start().await;
    let p = plants(&t).await;
    let west = p.sites[1].0.clone();

    // Steel bought at average into the plant, 40 of it moved west.
    p.buy(&t, &p.steel, &p.plant, "100", "2.00").await;
    p.transfer(&t, &p.steel, "40", "2026-03-03").await;
    assert_eq!(p.at(&t, &p.steel, &p.plant).await, (60.0, 120.0));
    assert_eq!(p.at(&t, &p.steel, &p.depot).await, (40.0, 80.0));

    // Steel goes to standard: 2.50 for the company, 3.00 at the west site.
    let v1 = p
        .version(
            &t,
            "2026-03-05",
            json!([
                { "item_id": p.steel, "unit_cost": "2.50", "material_cost": "2.50",
                  "switch_to_standard": true },
                { "item_id": p.steel, "site_id": west, "unit_cost": "3.00",
                  "material_cost": "3.00" }]),
        )
        .await;
    // The same item twice for one site is refused.
    let mut twice = v1["body"].clone();
    twice["lines"][1]["id"] = Value::Null;
    twice["lines"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "item_id": p.steel, "site_id": west, "unit_cost": "3.10" }));
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/documents/cost_version/{}", id(&v1)),
            json!({ "version": v1["version"], "body": twice }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    p.ok(&t, "cost_version.activate", json!({ "id": id(&v1) }))
        .await;
    // Plant: 60 x 2.50; depot: 40 x 3.00. Revalued by 30 + 40.
    assert_eq!(p.at(&t, &p.steel, &p.plant).await, (60.0, 150.0));
    assert_eq!(p.at(&t, &p.steel, &p.depot).await, (40.0, 120.0));
    assert_eq!(p.balance(&t, &p.revaluation).await, -70.0);
    p.sites_agree(&t).await;
    let (_, standards) = t
        .get(
            &t.admin,
            &format!("/api/entities/item_site_standard?item_id={}", p.steel),
        )
        .await;
    assert_eq!(
        standards["items"].as_array().unwrap().len(),
        1,
        "{standards}"
    );
    assert_eq!(dec(&standards["items"][0]["unit_cost"]), 3.0);

    // Bought into the depot at 2.00: in at 3.00, the difference a price
    // variance.
    p.buy(&t, &p.steel, &p.depot, "10", "2.00").await;
    assert_eq!(p.at(&t, &p.steel, &p.depot).await, (50.0, 150.0));

    // Ten more go west: out at 2.50, in at 3.00; the 5.00 is a stock
    // variance.
    let variance_before = p.purpose_balance(&t, "stock_variance").await;
    p.transfer(&t, &p.steel, "10", "2026-03-06").await;
    assert_eq!(p.at(&t, &p.steel, &p.plant).await, (50.0, 125.0));
    assert_eq!(p.at(&t, &p.steel, &p.depot).await, (60.0, 180.0));
    assert_eq!(
        p.purpose_balance(&t, "stock_variance").await - variance_before,
        -5.0
    );
    p.sites_agree(&t).await;

    // Widgets at standard: 5.00 for the company, 6.20 at the west site.
    // One made in the depot from 2 steel (6.00 there) is short of the
    // site's standard by 0.20 of material, whatever the company's is.
    t.create(
        "item_costing",
        json!({ "company_id": p.c, "item_id": p.widget, "method": "standard" }),
    )
    .await;
    let v2 = p
        .version(
            &t,
            "2026-03-07",
            json!([
                { "item_id": p.widget, "unit_cost": "5.00", "material_cost": "5.00" },
                { "item_id": p.widget, "site_id": west, "unit_cost": "6.20",
                  "material_cost": "6.20" }]),
        )
        .await;
    p.ok(&t, "cost_version.activate", json!({ "id": id(&v2) }))
        .await;
    let order = p
        .draft(
            &t,
            "production_order",
            "2026-03-08",
            json!({ "bom_id": p.bom, "qty": "1", "warehouse_id": p.depot }),
        )
        .await;
    p.ok(&t, "production_order.release", json!({ "id": id(&order) }))
        .await;
    p.ok(&t, "production_order.complete", json!({ "id": id(&order) }))
        .await;
    assert_eq!(p.at(&t, &p.widget, &p.depot).await, (1.0, 6.2));
    assert_eq!(p.balance(&t, &p.material_variance).await, -0.2);
    assert_eq!(p.balance(&t, &p.rate_variance).await, 0.0);

    // A new company standard leaves the west site's stock where it is.
    let v3 = p
        .version(
            &t,
            "2026-03-20",
            json!([{ "item_id": p.steel, "unit_cost": "2.60", "material_cost": "2.60" }]),
        )
        .await;
    p.ok(&t, "cost_version.activate", json!({ "id": id(&v3) }))
        .await;
    assert_eq!(p.at(&t, &p.steel, &p.plant).await, (50.0, 130.0));
    assert_eq!(p.at(&t, &p.steel, &p.depot).await, (58.0, 174.0));

    // A site's standard, like the company's, is written only by a version.
    let refused =
        sqlx::query("UPDATE item_site_standard SET unit_cost = 1 WHERE item_id = $1::uuid")
            .bind(&p.steel)
            .execute(&t.pool)
            .await;
    assert!(refused.is_err());

    // It stays until a version clears it: a line that clears the west
    // site's standard of steel, and the depot's steel takes the company's
    // 2.60. A clearing line names its site and gives no costs.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/documents/cost_version",
            json!({ "company_id": p.c, "doc_date": "2026-03-21", "body": { "lines": [
                { "item_id": p.steel, "clear_site": true, "unit_cost": "1" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let v4 = p
        .version(
            &t,
            "2026-03-21",
            json!([{ "item_id": p.steel, "site_id": west, "clear_site": true }]),
        )
        .await;
    p.ok(&t, "cost_version.activate", json!({ "id": id(&v4) }))
        .await;
    assert_eq!(p.at(&t, &p.steel, &p.depot).await, (58.0, 150.8));
    assert_eq!(p.at(&t, &p.steel, &p.plant).await, (50.0, 130.0));
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM item_site_standard WHERE item_id = '{}'",
            p.steel
        ))
        .await,
        0
    );

    p.sites_agree(&t).await;
    let report = erpcraft_server::verify::verify(&t.pool, Some("SITES"))
        .await
        .unwrap();
    assert!(report.ok, "{}", report.text());
    t.stop().await;
}

#[tokio::test]
async fn a_site_standard_needs_the_companys_site_and_covers_every_level() {
    let t = TestApp::start().await;
    let p = plants(&t).await;
    let west = p.sites[1].0.clone();

    // Another company's site is not one of this company's.
    let (status, other) = t
        .command(
            &t.admin,
            "company.setup",
            json!({ "template": "us_manufacturer", "code": "OTHER", "name": "Other Inc",
                    "first_year": 2026, "years": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{other}");
    let elsewhere = t
        .create(
            "site",
            json!({ "company_id": other["company"]["id"], "code": "FAR", "name": "Far" }),
        )
        .await;
    let (status, body) = t
        .post(
            &t.admin,
            "/api/documents/cost_version",
            json!({ "company_id": p.c, "doc_date": "2026-03-05", "body": { "lines": [
                { "item_id": p.bolt, "site_id": elsewhere, "unit_cost": "1" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("site"), "{body}");

    // Bolts in the plant, switched to standard with a standard for the
    // west site only: the plant's bolts could not be valued.
    p.buy(&t, &p.bolt, &p.plant, "10", "1.00").await;
    let version = p
        .version(
            &t,
            "2026-03-05",
            json!([{ "item_id": p.bolt, "site_id": west, "unit_cost": "1.20",
                     "switch_to_standard": true }]),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "cost_version.activate",
            json!({ "id": id(&version) }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("PLANT"), "{body}");
    // Nothing changed.
    assert_eq!(p.at(&t, &p.bolt, &p.plant).await, (10.0, 10.0));
    assert_eq!(t.count("SELECT count(*) FROM item_site_standard").await, 0);
    t.stop().await;
}
