//! Mixed-source lots: a bulk lot filled from several sources over a time
//! window (receipts from two suppliers, a supplier's batch kept elsewhere,
//! and a lot blended in), packed by production, and delivered; traced from
//! a source forward to the customer and from the packed lot back to every
//! source, showing only what the caller may read. Lot-transforming
//! document types come from the registry.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

struct Plant {
    c: String,
    plant: String,
    offset: String,
    north: String,
    south: String,
    customer: String,
    raw: String,
    bulk: String,
    pack: String,
}

async fn plant(t: &TestApp) -> Plant {
    let (status, body) = t
        .command(
            &t.admin,
            "company.setup",
            json!({ "template": "us_manufacturer", "code": "BULK", "name": "Bulk Inc",
                    "first_year": 2026, "years": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let c = body["company"]["id"].as_str().unwrap().to_owned();
    let plant = t
        .create(
            "warehouse",
            json!({ "company_id": c, "code": "PLANT", "name": "Plant" }),
        )
        .await;
    let offset = t
        .create(
            "account",
            json!({ "company_id": c, "code": "6900", "name": "Offset", "account_type": "expense" }),
        )
        .await;
    let north = t
        .create(
            "vendor",
            json!({ "code": "NORTH", "name": "North Supplier" }),
        )
        .await;
    let south = t
        .create(
            "vendor",
            json!({ "code": "SOUTH", "name": "South Supplier" }),
        )
        .await;
    let customer = t
        .create("customer", json!({ "code": "SHOP", "name": "Corner Shop" }))
        .await;
    let item = |code: &'static str| async move {
        t.create(
            "item",
            json!({ "code": code, "name": code, "uom": "l", "tracking": "lot" }),
        )
        .await
    };
    Plant {
        raw: item("RAW").await,
        bulk: item("BULK").await,
        pack: item("PACK").await,
        c,
        plant,
        offset,
        north,
        south,
        customer,
    }
}

impl Plant {
    async fn draft(&self, t: &TestApp, doc_type: &str, body: Value) -> Value {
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

    async fn ok(&self, t: &TestApp, command: &str, input: Value) -> Value {
        let (status, body) = t.command(&t.admin, command, input).await;
        assert_eq!(status, StatusCode::OK, "{command}: {body}");
        body
    }

    /// `qty` of `item` received from `vendor` under lot `lot`; returns the
    /// receipt.
    async fn receive(&self, t: &TestApp, vendor: &str, item: &str, lot: &str) -> Value {
        let order = self
            .draft(
                t,
                "purchase_order",
                json!({ "vendor_id": vendor, "lines": [
                    { "item_id": item, "warehouse_id": self.plant, "qty": "100",
                      "unit_price": "1.00" }] }),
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
                    { "order_line_id": order["body"]["lines"][0]["id"], "qty": "100",
                      "lots": [{ "lot": lot, "qty": "100" }] }] }),
            )
            .await;
        self.ok(t, "purchase_receipt.post", json!({ "id": id(&receipt) }))
            .await
    }
}

fn lots_of(trace: &Value) -> Vec<(String, i64, String)> {
    let mut lots: Vec<(String, i64, String)> = trace["lots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["lot"].as_str().unwrap().to_owned(),
                l["depth"].as_i64().unwrap(),
                l["link"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    lots.sort();
    lots
}

fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn a_bulk_lot_from_many_sources_is_traced_both_ways() {
    let t = TestApp::start().await;
    let p = plant(&t).await;

    // Production batches, production orders and their progress reports are
    // the registered lot-transforming document types.
    let transforming: Vec<String> = t
        .kernel
        .registry()
        .doc_types()
        .filter(|d| d.handler.transforms_lots())
        .map(|d| d.meta.name.clone())
        .collect();
    assert_eq!(
        transforming,
        vec![
            "production_batch".to_owned(),
            "production_order".to_owned(),
            "production_report".to_owned()
        ]
    );

    // Two deliveries of raw material, one per supplier, and a bulk lot
    // TANK-1 filled from them over a morning (a stock adjustment stands
    // for the filling), with a supplier's batch known only by its key.
    let north_receipt = p.receive(&t, &p.north, &p.raw, "R-1").await;
    let south_receipt = p.receive(&t, &p.south, &p.raw, "R-2").await;
    let filled = p
        .draft(
            &t,
            "stock_adjustment",
            json!({ "offset_account_id": p.offset, "lines": [{
                "item_id": p.bulk, "warehouse_id": p.plant, "qty": "100", "unit_cost": "1.00",
                "lots": [{ "lot": "TANK-1", "qty": "100" }] }] }),
        )
        .await;
    p.ok(&t, "stock_adjustment.post", json!({ "id": id(&filled) }))
        .await;
    let sources = json!({ "company_id": p.c, "item_id": p.bulk, "lot": "TANK-1", "sources": [
        { "source_type": "purchase_receipt", "source_id": north_receipt["id"], "qty": "60",
          "valid_from": "2026-03-02T06:00:00Z", "valid_to": "2026-03-02T09:00:00Z" },
        { "source_type": "purchase_receipt", "source_id": south_receipt["id"], "share": "0.4",
          "valid_from": "2026-03-02T09:00:00Z", "valid_to": "2026-03-02T12:00:00Z" },
        { "source_type": "supplier_batch", "source_key": "SB-77",
          "valid_from": "2026-03-02T06:00:00Z", "valid_to": "2026-03-02T12:00:00Z" },
        { "source_type": "stock_lot", "item_id": p.raw, "lot": "R-1", "qty": "10" }] });
    let recorded = p.ok(&t, "stock.lot_source_record", sources.clone()).await;
    assert_eq!(
        recorded["sources"].as_array().unwrap().len(),
        4,
        "{recorded}"
    );
    // Recording the same again changes nothing.
    let again = p.ok(&t, "stock.lot_source_record", sources).await;
    assert_eq!(again["sources"].as_array().unwrap().len(), 4);

    // Sources that are not sources.
    for (bad, why) in [
        (
            json!({ "source_type": "purchase_receipt", "source_id": uuid::Uuid::nil() }),
            "no purchase_receipt",
        ),
        (
            json!({ "source_type": "supplier_batch", "source_key": "X",
                    "source_id": north_receipt["id"] }),
            "either a record",
        ),
        (
            json!({ "source_type": "machine", "source_id": north_receipt["id"] }),
            "entity or document type",
        ),
        (
            json!({ "source_type": "Bad Type", "source_key": "X" }),
            "lowercase",
        ),
        (
            json!({ "source_type": "stock_lot", "item_id": p.bulk, "lot": "TANK-1" }),
            "not its own source",
        ),
        (
            json!({ "source_type": "machine", "source_key": "M1", "share": "1.5" }),
            "share",
        ),
    ] {
        let (status, body) = t
            .command(
                &t.admin,
                "stock.lot_source_record",
                json!({ "company_id": p.c, "item_id": p.bulk, "lot": "TANK-1",
                        "sources": [bad] }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(message(&body).contains(why), "{why}: {body}");
    }

    // TANK-1 is packed into lot P-1, and the shop gets it.
    let bom = t
        .create(
            "bom",
            json!({ "item_id": p.pack, "code": "PACK", "name": "Pack", "output_qty": "1" }),
        )
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": p.bulk, "qty": "1" }),
    )
    .await;
    let order = p
        .draft(
            &t,
            "production_order",
            json!({ "bom_id": bom, "qty": "50", "warehouse_id": p.plant }),
        )
        .await;
    let released = p
        .ok(&t, "production_order.release", json!({ "id": id(&order) }))
        .await;
    p.ok(
        &t,
        "production_order.complete",
        json!({ "id": id(&order), "lots": [{ "lot": "P-1", "qty": "50" }],
                "components": [{ "line_id": released["body"]["components"][0]["id"],
                                 "lots": [{ "lot": "TANK-1", "qty": "50" }] }] }),
    )
    .await;
    let sale = p
        .draft(
            &t,
            "sales_order",
            json!({ "customer_id": p.customer, "lines": [
                { "item_id": p.pack, "warehouse_id": p.plant, "qty": "20",
                  "unit_price": "5.00" }] }),
        )
        .await;
    p.ok(&t, "sales_order.approve", json!({ "id": id(&sale) }))
        .await;
    let delivery = p
        .ok(&t, "sales_order.deliver", json!({ "id": id(&sale) }))
        .await;
    let mut body = delivery["body"].clone();
    body["lines"][0]["lots"] = json!([{ "lot": "P-1", "qty": "20" }]);
    let (status, delivery) = t
        .patch(
            &t.admin,
            &format!("/api/documents/sales_delivery/{}", id(&delivery)),
            json!({ "version": delivery["version"], "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{delivery}");
    p.ok(&t, "sales_delivery.post", json!({ "id": id(&delivery) }))
        .await;

    // Forward from the supplier's batch: the tank, the packs, the shop.
    let forward = p
        .ok(
            &t,
            "stock.trace_source",
            json!({ "source_type": "supplier_batch", "source_key": "SB-77" }),
        )
        .await;
    assert_eq!(
        lots_of(&forward),
        vec![
            ("P-1".into(), 1, "document".into()),
            ("TANK-1".into(), 0, "start".into())
        ],
        "{forward}"
    );
    assert_eq!(forward["parties"][0]["name"], "Corner Shop", "{forward}");
    assert_eq!(forward["sources"].as_array().unwrap().len(), 1);
    // From the north receipt, within its window; outside the window,
    // nothing.
    let in_window = p
        .ok(
            &t,
            "stock.trace_source",
            json!({ "source_type": "purchase_receipt", "source_id": north_receipt["id"],
                    "window_from": "2026-03-02T08:00:00Z", "window_to": "2026-03-02T08:30:00Z" }),
        )
        .await;
    assert_eq!(
        in_window["lots"].as_array().unwrap().len(),
        2,
        "{in_window}"
    );
    let later = p
        .ok(
            &t,
            "stock.trace_source",
            json!({ "source_type": "purchase_receipt", "source_id": north_receipt["id"],
                    "window_from": "2026-03-02T10:00:00Z" }),
        )
        .await;
    assert_eq!(later["lots"], json!([]), "{later}");
    // Forward from raw lot R-1: blended into the tank, then the packs.
    let from_raw = p
        .ok(
            &t,
            "stock.trace_source",
            json!({ "company_id": p.c, "item_id": p.raw, "lot": "R-1" }),
        )
        .await;
    assert_eq!(
        lots_of(&from_raw),
        vec![
            ("P-1".into(), 2, "document".into()),
            ("R-1".into(), 0, "start".into()),
            ("TANK-1".into(), 1, "source".into())
        ],
        "{from_raw}"
    );

    // Backward from the packs: the tank, the lot blended in, every outside
    // source, and the supplier of R-1.
    let backward = p
        .ok(
            &t,
            "stock.trace_source",
            json!({ "company_id": p.c, "item_id": p.pack, "lot": "P-1",
                    "direction": "backward" }),
        )
        .await;
    assert_eq!(
        lots_of(&backward),
        vec![
            ("P-1".into(), 0, "start".into()),
            ("R-1".into(), 2, "source".into()),
            ("TANK-1".into(), 1, "document".into())
        ],
        "{backward}"
    );
    let mut kinds: Vec<&str> = backward["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["source_type"].as_str().unwrap())
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        vec!["purchase_receipt", "purchase_receipt", "supplier_batch"]
    );
    assert_eq!(
        backward["parties"][0]["name"], "North Supplier",
        "{backward}"
    );
    assert_eq!(backward["hidden"], json!({ "lots": 0, "sources": 0 }));
    // stock.trace follows the blend too.
    let (status, trace) = t
        .command(
            &t.admin,
            "stock.trace",
            json!({ "company_id": p.c, "item_id": p.pack, "lot": "P-1",
                    "direction": "backward" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{trace}");
    assert_eq!(trace["lots"].as_array().unwrap().len(), 3, "{trace}");

    // A reader of stock who may not read receipts sees the receipts as
    // hidden sources, and cannot name one as a source either.
    let (reader, _) = t
        .user_with_rules(
            "reader@example.com",
            json!(["stock_entry:read", "stock_lot:update"]),
            Some(&p.c),
        )
        .await;
    let (status, seen) = t
        .command(
            &reader,
            "stock.trace_source",
            json!({ "company_id": p.c, "item_id": p.pack, "lot": "P-1",
                    "direction": "backward" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    assert_eq!(seen["sources"].as_array().unwrap().len(), 1, "{seen}");
    assert_eq!(seen["hidden"]["sources"], 2, "{seen}");
    assert!(
        seen["movements"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["number"].is_null() && m["party_id"].is_null()),
        "{seen}"
    );
    let (status, body) = t
        .command(
            &reader,
            "stock.lot_source_record",
            json!({ "company_id": p.c, "item_id": p.bulk, "lot": "TANK-1", "sources": [
                { "source_type": "purchase_receipt", "source_id": south_receipt["id"],
                  "valid_from": "2026-03-03T00:00:00Z" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Someone who reads only another company's stock learns nothing of
    // what the source fed here: not even how many lots (no oracle across
    // companies).
    let other = t.company("OTHER", "USD").await;
    let (outsider, _) = t
        .user_with_rules(
            "outsider@example.com",
            json!(["stock_entry:read"]),
            Some(&other.id),
        )
        .await;
    let (status, _) = t
        .command(
            &outsider,
            "stock.trace_source",
            json!({ "source_type": "supplier_batch", "source_key": "SB-77", "company_id": p.c }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, nothing) = t
        .command(
            &outsider,
            "stock.trace_source",
            json!({ "source_type": "supplier_batch", "source_key": "SB-77" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{nothing}");
    assert_eq!(nothing["lots"], json!([]));
    assert_eq!(
        nothing["hidden"],
        json!({ "lots": 0, "sources": 0 }),
        "{nothing}"
    );

    // A source recorded by mistake is removed.
    let listed = p
        .ok(
            &t,
            "stock.lot_sources",
            json!({ "company_id": p.c, "item_id": p.bulk, "lot": "TANK-1" }),
        )
        .await;
    let batch = listed["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source_type"] == "supplier_batch")
        .unwrap()["id"]
        .clone();
    p.ok(
        &t,
        "stock.lot_source_remove",
        json!({ "company_id": p.c, "id": batch }),
    )
    .await;
    let gone = p
        .ok(
            &t,
            "stock.trace_source",
            json!({ "source_type": "supplier_batch", "source_key": "SB-77" }),
        )
        .await;
    assert_eq!(gone["lots"], json!([]));
    t.stop().await;
}
