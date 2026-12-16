//! Handling units: pallets and cases with SSCCs, filled by receipts,
//! nested, moved whole, split, merged and shipped, their contents kept by
//! the stock ledger.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

/// A manufacturer from the template with two warehouses, a vendor, a
/// customer, a lot-tracked item and an untracked one.
pub(crate) struct Plant {
    pub c: String,
    pub plant: String,
    pub store: String,
    pub vendor: String,
    pub customer: String,
    pub flour: String,
    pub bolt: String,
}

pub(crate) async fn plant(t: &TestApp) -> Plant {
    let (status, body) = t
        .command(
            &t.admin,
            "company.setup",
            json!({ "template": "us_manufacturer", "code": "PACK", "name": "Packer Inc",
                    "first_year": 2026, "years": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let c = body["company"]["id"].as_str().unwrap().to_owned();
    let warehouse = |code: &'static str| {
        let c = c.clone();
        async move {
            t.create(
                "warehouse",
                json!({ "company_id": c, "code": code, "name": code }),
            )
            .await
        }
    };
    Plant {
        plant: warehouse("PLANT").await,
        store: warehouse("STORE").await,
        vendor: t
            .create("vendor", json!({ "code": "SUP", "name": "Supplier" }))
            .await,
        customer: t
            .create("customer", json!({ "code": "CUST", "name": "Customer" }))
            .await,
        flour: t
            .create(
                "item",
                json!({ "code": "FLOUR", "name": "Flour", "uom": "kg", "tracking": "lot",
                        "shelf_life_days": 30 }),
            )
            .await,
        bolt: t
            .create("item", json!({ "code": "BOLT", "name": "Bolt" }))
            .await,
        c,
    }
}

pub(crate) fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

impl Plant {
    pub async fn draft(&self, t: &TestApp, doc_type: &str, body: Value) -> Value {
        let (status, draft) = t
            .post(
                &t.admin,
                &format!("/api/documents/{doc_type}"),
                json!({ "company_id": self.c, "doc_date": "2026-03-02", "body": body }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        draft
    }

    pub async fn ok(&self, t: &TestApp, command: &str, input: Value) -> Value {
        let (status, body) = t.command(&t.admin, command, input).await;
        assert_eq!(status, StatusCode::OK, "{command}: {body}");
        body
    }

    pub async fn edit(&self, t: &TestApp, draft: &Value, change: impl FnOnce(&mut Value)) -> Value {
        let mut body = draft["body"].clone();
        change(&mut body);
        let (status, changed) = t
            .patch(
                &t.admin,
                &format!(
                    "/api/documents/{}/{}",
                    draft["doc_type"].as_str().unwrap(),
                    id(draft)
                ),
                json!({ "version": draft["version"], "body": body }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        changed
    }

    /// Receive `qty` of an item into a warehouse, by lot and into an HU
    /// when given, on a purchase order of its own.
    pub async fn receive(
        &self,
        t: &TestApp,
        item: &str,
        warehouse: &str,
        qty: &str,
        lots: Value,
        hu: Option<&str>,
    ) {
        let order = self
            .draft(
                t,
                "purchase_order",
                json!({ "vendor_id": self.vendor, "lines": [
                    { "item_id": item, "warehouse_id": warehouse, "qty": qty,
                      "unit_price": "2.00" }] }),
            )
            .await;
        let order = self
            .ok(t, "purchase_order.approve", json!({ "id": id(&order) }))
            .await;
        let receipt = self
            .draft(
                t,
                "purchase_receipt",
                json!({ "purchase_order_id": order["id"], "lines": [
                    { "order_line_id": order["body"]["lines"][0]["id"], "qty": qty,
                      "lots": lots, "hu_id": hu }] }),
            )
            .await;
        if let Some(hu) = hu {
            assert_eq!(receipt["body"]["lines"][0]["hu_id"], hu, "{receipt}");
        }
        self.ok(t, "purchase_receipt.post", json!({ "id": id(&receipt) }))
            .await;
    }

    /// A sales order of `qty` from a warehouse, approved, and its
    /// delivery drafted with the HU and lots given. Returns the delivery.
    pub async fn delivery(
        &self,
        t: &TestApp,
        item: &str,
        warehouse: &str,
        qty: &str,
        hu: Option<&str>,
        lots: Value,
    ) -> Value {
        let sale = self
            .draft(
                t,
                "sales_order",
                json!({ "customer_id": self.customer, "lines": [
                    { "item_id": item, "warehouse_id": warehouse, "qty": qty,
                      "unit_price": "10.00" }] }),
            )
            .await;
        self.ok(t, "sales_order.approve", json!({ "id": id(&sale) }))
            .await;
        let delivery = self
            .ok(t, "sales_order.deliver", json!({ "id": id(&sale) }))
            .await;
        self.edit(t, &delivery, |b| {
            b["lines"][0]["lots"] = lots;
            if let Some(hu) = hu {
                b["lines"][0]["hu_id"] = json!(hu);
            }
        })
        .await
    }

    /// Post a delivery.
    pub async fn deliver(&self, t: &TestApp, delivery: &Value) -> (StatusCode, Value) {
        t.command(
            &t.admin,
            "sales_delivery.post",
            json!({ "id": id(delivery) }),
        )
        .await
    }

    pub async fn hu(&self, t: &TestApp, kind: &str, warehouse: &str) -> String {
        let hu = self
            .ok(
                t,
                "stock_hu.create",
                json!({ "company_id": self.c, "warehouse_id": warehouse, "kind": kind }),
            )
            .await;
        hu["id"].as_str().unwrap().to_owned()
    }

    pub async fn lookup(&self, t: &TestApp, hu: &str) -> Value {
        self.ok(
            t,
            "stock_hu.lookup",
            json!({ "company_id": self.c, "hu_id": hu }),
        )
        .await
    }

    /// (item code, warehouse code, qty) on hand.
    pub async fn on_hand(&self, t: &TestApp) -> Vec<(String, String, f64)> {
        let body = self
            .ok(t, "stock.on_hand", json!({ "company_id": self.c }))
            .await;
        body["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["item_code"].as_str().unwrap().to_owned(),
                    r["warehouse_code"].as_str().unwrap().to_owned(),
                    dec(&r["qty"]),
                )
            })
            .collect()
    }
}

/// What an HU and those inside it hold: (HU code, item code, lot, qty),
/// sorted.
fn contents(lookup: &Value, codes: &[(&str, &str)]) -> Vec<(String, String, String, f64)> {
    let name = |hu: &str| {
        codes
            .iter()
            .find(|(id, _)| *id == hu)
            .map(|(_, code)| code.to_string())
            .unwrap_or_else(|| hu.to_owned())
    };
    let mut rows: Vec<(String, String, String, f64)> = lookup["contents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                name(c["hu_id"].as_str().unwrap()),
                c["item_code"].as_str().unwrap().to_owned(),
                c["lot"].as_str().unwrap_or("").to_owned(),
                dec(&c["qty"]),
            )
        })
        .collect();
    rows.sort_by(|a, b| a.partial_cmp(b).unwrap());
    rows
}

#[tokio::test]
async fn ssccs_carry_a_gs1_check_digit() {
    let t = TestApp::start().await;
    let p = plant(&t).await;

    // No GS1 company prefix: no SSCCs, but licence plate numbers.
    let setting = t
        .create(
            "stock_hu_setting",
            json!({ "company_id": p.c, "lpn_prefix": "LP" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "stock_hu.create",
            json!({ "company_id": p.c, "warehouse_id": p.plant, "sscc": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("GS1 company prefix"), "{body}");
    let lpn = p
        .ok(
            &t,
            "stock_hu.create",
            json!({ "company_id": p.c, "warehouse_id": p.plant }),
        )
        .await;
    assert_eq!(lpn["code"], "LP00000001");
    assert_eq!(lpn["sscc"], false);

    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/stock_hu_setting/{setting}"),
            json!({ "gs1_company_prefix": "7610425", "extension_digit": 3 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let made = p
        .ok(
            &t,
            "stock_hu.create",
            json!({ "company_id": p.c, "warehouse_id": p.plant, "sscc": true, "kind": "case" }),
        )
        .await;
    // Extension 3, prefix 7610425, serial 2 on nine digits, check digit.
    assert_eq!(made["code"], "376104250000000024", "{made}");
    assert_eq!(made["sscc"], true);
    assert_eq!(made["kind"], "case");

    // A label's code is taken when its check digit is right.
    let (status, body) = t
        .command(
            &t.admin,
            "stock_hu.create",
            json!({ "company_id": p.c, "warehouse_id": p.plant, "code": "376104250021234568" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("check digit"), "{body}");
    let scanned = p
        .ok(
            &t,
            "stock_hu.create",
            json!({ "company_id": p.c, "warehouse_id": p.plant, "code": "376104250021234569" }),
        )
        .await;
    assert_eq!(scanned["sscc"], true);
    // A code is given once in a company.
    let (status, body) = t
        .command(
            &t.admin,
            "stock_hu.create",
            json!({ "company_id": p.c, "warehouse_id": p.plant, "code": "376104250021234569" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("exists already"), "{body}");

    // Found by its barcode as scanned, with the application identifier.
    let found = p
        .ok(
            &t,
            "stock_hu.lookup",
            json!({ "company_id": p.c, "code": "(00)376104250021234569" }),
        )
        .await;
    assert_eq!(found["hu"]["id"], scanned["id"]);
    assert_eq!(found["barcode"], "(00)376104250021234569");
    let found = p
        .ok(
            &t,
            "stock_hu.lookup",
            json!({ "company_id": p.c, "code": "00376104250021234569" }),
        )
        .await;
    assert_eq!(found["hu"]["id"], scanned["id"]);
    // Another company's code is not found.
    let other = t.company("OTHER", "USD").await;
    let (status, _) = t
        .command(
            &t.admin,
            "stock_hu.lookup",
            json!({ "company_id": other.id, "code": "376104250021234569" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    t.stop().await;
}

#[tokio::test]
async fn a_nested_pallet_moves_whole_and_ships_by_its_ssccs() {
    let t = TestApp::start().await;
    let p = plant(&t).await;
    let pallet = p.hu(&t, "pallet", &p.plant).await;
    let case = p.hu(&t, "case", &p.plant).await;
    let names = [(pallet.as_str(), "P"), (case.as_str(), "C")];

    // Goods are received into the HUs, and some loose.
    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "60",
        json!([{ "lot": "L1", "qty": "60", "manufactured_date": "2026-03-01" }]),
        Some(&pallet),
    )
    .await;
    p.receive(
        &t,
        &p.flour,
        &p.plant,
        "40",
        json!([{ "lot": "L2", "qty": "40", "expiry_date": "2099-12-31" }]),
        Some(&case),
    )
    .await;
    p.receive(&t, &p.bolt, &p.plant, "10", json!([]), Some(&case))
        .await;
    p.receive(&t, &p.bolt, &p.plant, "5", json!([]), None).await;

    // The case goes on the pallet.
    let nested = p
        .ok(
            &t,
            "stock_hu.nest",
            json!({ "hu_id": case, "parent_id": pallet }),
        )
        .await;
    assert_eq!(nested["parent_id"], pallet.as_str());
    // Nothing sits inside itself.
    let (status, body) = t
        .command(
            &t.admin,
            "stock_hu.nest",
            json!({ "hu_id": pallet, "parent_id": case }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("inside itself"), "{body}");

    // Packed goods do not leave as loose goods: the ledger refuses.
    let loose = p
        .delivery(&t, &p.bolt, &p.plant, "6", None, json!([]))
        .await;
    let (status, body) = p.deliver(&t, &loose).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("not packed"), "{body}");

    // The pallet moves with the case on it, in one document.
    let moved = p
        .ok(
            &t,
            "stock_hu.move",
            json!({ "hu_id": pallet, "to_warehouse_id": p.store }),
        )
        .await;
    assert_eq!(moved["hu"]["warehouse_id"], p.store.as_str());
    assert_eq!(moved["document"]["status"], "posted");
    assert_eq!(
        moved["document"]["body"]["lines"].as_array().unwrap().len(),
        3
    );
    let found = p.lookup(&t, &pallet).await;
    assert_eq!(found["inside"][0]["id"], case.as_str());
    assert_eq!(found["inside"][0]["warehouse_id"], p.store.as_str());
    assert_eq!(
        contents(&found, &names),
        vec![
            ("C".into(), "BOLT".into(), "".into(), 10.0),
            ("C".into(), "FLOUR".into(), "L2".into(), 40.0),
            ("P".into(), "FLOUR".into(), "L1".into(), 60.0),
        ]
    );
    let mut stock = p.on_hand(&t).await;
    stock.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(
        stock,
        vec![
            ("BOLT".into(), "PLANT".into(), 5.0),
            ("BOLT".into(), "STORE".into(), 10.0),
            ("FLOUR".into(), "STORE".into(), 100.0),
        ]
    );
    // The loose bolts left behind still go.
    let loose = p
        .delivery(&t, &p.bolt, &p.plant, "5", None, json!([]))
        .await;
    let (status, body) = p.deliver(&t, &loose).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The case ships from the store; its lots come from what it holds.
    let shipped = p
        .delivery(&t, &p.flour, &p.store, "40", Some(&case), json!([]))
        .await;
    assert_eq!(shipped["body"]["lines"][0]["hu_id"], case.as_str());
    let (status, body) = p.deliver(&t, &shipped).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // What a despatch advice reads: the case's SSCC, on its pallet.
    let packed = p
        .ok(
            &t,
            "stock_hu.for_document",
            json!({ "document_id": id(&shipped) }),
        )
        .await;
    let hus = packed["hus"].as_array().unwrap();
    assert_eq!(hus.len(), 2, "{packed}");
    let shipped_case = hus.iter().find(|h| h["id"] == case.as_str()).unwrap();
    assert_eq!(shipped_case["parent_id"], pallet.as_str());
    assert_eq!(shipped_case["moved"][0]["lot"], "L2");
    assert_eq!(dec(&shipped_case["moved"][0]["qty"]), -40.0);
    let outer = hus.iter().find(|h| h["id"] == pallet.as_str()).unwrap();
    assert_eq!(outer["moved"], json!([]));

    // Unpacking the pallet leaves its own flour loose; the case keeps its
    // bolts.
    p.ok(&t, "stock_hu.unpack", json!({ "hu_id": pallet }))
        .await;
    let found = p.lookup(&t, &pallet).await;
    assert_eq!(
        contents(&found, &names),
        vec![("C".into(), "BOLT".into(), "".into(), 10.0)]
    );

    // Split and merge: 20 kg packed into a new case, 5 of them over to a
    // third, then the third merged back.
    let second = p.hu(&t, "case", &p.store).await;
    let third = p.hu(&t, "case", &p.store).await;
    p.ok(
        &t,
        "stock_hu.pack",
        json!({ "hu_id": second, "lines": [
            { "item_id": p.flour, "qty": "20", "lots": [{ "lot": "L1", "qty": "20" }] }] }),
    )
    .await;
    p.ok(
        &t,
        "stock_hu.pack",
        json!({ "hu_id": third, "from_hu_id": second, "lines": [
            { "item_id": p.flour, "qty": "5" }] }),
    )
    .await;
    let names = [(second.as_str(), "2"), (third.as_str(), "3")];
    assert_eq!(
        contents(&p.lookup(&t, &third).await, &names),
        vec![("3".into(), "FLOUR".into(), "L1".into(), 5.0)]
    );
    p.ok(
        &t,
        "stock_hu.pack",
        json!({ "hu_id": second, "from_hu_id": third }),
    )
    .await;
    assert_eq!(
        contents(&p.lookup(&t, &second).await, &names),
        vec![("2".into(), "FLOUR".into(), "L1".into(), 20.0)]
    );
    assert_eq!(p.lookup(&t, &third).await["contents"], json!([]));
    // Packing and moving changed no value: flour is worth what it cost.
    let stock = p
        .ok(
            &t,
            "stock.on_hand",
            json!({ "company_id": p.c, "item_id": p.flour }),
        )
        .await;
    assert_eq!(dec(&stock["total_value"]), 120.0, "{stock}");

    // An HU's contents change only through stock entries.
    let error = sqlx::query(&format!(
        "UPDATE stock_hu_level SET qty = 1 WHERE hu_id = '{second}'"
    ))
    .execute(&t.pool)
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains("only through stock entries"), "{error}");
    t.stop().await;
}
