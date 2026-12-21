//! Identification (#5): codes linked to records, scan.resolve with the
//! actions a person may take now, GS1 strings, SSCCs found without a code
//! row, unknown codes that change nothing, labels in ZPL sent to a printer
//! double, and travelers whose operation codes offer to start them.

use std::sync::{Arc, Mutex, OnceLock};

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use erpcraft_kernel::{Kernel, async_trait};
use erpcraft_printing::printer::{self, Driver, Payload, Printer};
use serde_json::{Value, json};

/// What the printer double was sent, by printer id.
fn sent() -> &'static Mutex<Vec<(uuid::Uuid, String)>> {
    static SENT: OnceLock<Mutex<Vec<(uuid::Uuid, String)>>> = OnceLock::new();
    SENT.get_or_init(Mutex::default)
}

/// A label printer that keeps what it is sent.
struct Double;

#[async_trait]
impl Driver for Double {
    fn accepts(&self) -> &'static [&'static str] {
        &["zpl", "pdf"]
    }

    async fn send(&self, _: &Kernel, printer: &Printer, payload: &Payload) -> Result<(), String> {
        sent().lock().unwrap().push((
            printer.id,
            String::from_utf8_lossy(&payload.data).into_owned(),
        ));
        Ok(())
    }
}

fn double() {
    let _ = printer::register_driver("test_double", Arc::new(Double));
}

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn scan(t: &TestApp, token: &str, raw: &str) -> Value {
    let (status, body) = t
        .command(
            token,
            "scan.resolve",
            json!({ "raw": raw, "station": "DOCK-1" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// A company with a warehouse, a lot-tracked item with a GTIN and a lot.
struct Stock {
    c: String,
    main: String,
    item: String,
    lot: String,
}

const GTIN: &str = "09501101530003";

async fn stock(t: &TestApp) -> Stock {
    let c = t.company("IDNT", "USD").await.id;
    let main = t
        .create(
            "warehouse",
            json!({ "company_id": c, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let item = t
        .create(
            "item",
            json!({ "code": "WIDGET", "name": "Widget^XZ", "tracking": "lot" }),
        )
        .await;
    ok(
        t,
        "code.link",
        json!({ "value": "9501101530003", "symbology": "gtin", "resource": "item",
                "record_id": item }),
    )
    .await;
    let lot = t
        .create(
            "stock_lot",
            json!({ "company_id": c, "item_id": item, "code": "L-42" }),
        )
        .await;
    Stock { c, main, item, lot }
}

#[tokio::test]
async fn a_gs1_string_resolves_to_its_lot_and_codes_follow_permissions() {
    let t = TestApp::start().await;
    let s = stock(&t).await;

    // GS1-128 as a scanner sends it: AIM identifier, GTIN, expiry, lot.
    let raw = format!("]C101{GTIN}17270131\u{1d}10L-42\u{1d}3712");
    let found = scan(&t, &t.admin, &raw).await;
    assert_eq!(found["outcome"], "found", "{found}");
    let lot = &found["matches"][0];
    assert_eq!(lot["resource"], "stock_lot");
    assert_eq!(lot["id"], s.lot.as_str());
    assert_eq!(lot["via"], "gs1");
    assert_eq!(lot["station"], "DOCK-1");
    assert_eq!(found["gs1"]["expiry"], "2027-01-31");
    assert_eq!(found["gs1"]["quantity"], "12");
    assert!(found["link"].is_null());

    // The GTIN alone, as an EAN-13, names the item; a lot not in the
    // system names the item too, with the lot read.
    let item = scan(&t, &t.admin, "9501101530003").await;
    assert_eq!(item["matches"][0]["id"], s.item.as_str(), "{item}");
    let new_lot = scan(&t, &t.admin, &format!("(01){GTIN}(10)NEW")).await;
    assert_eq!(new_lot["matches"][0]["resource"], "item", "{new_lot}");
    assert_eq!(new_lot["gs1"]["lot"], "NEW");
    // The item's own code is a key: no code row needed.
    let by_key = scan(&t, &t.admin, "WIDGET").await;
    assert_eq!(by_key["matches"][0]["via"], "key", "{by_key}");

    // Someone who may not read lots or items: the lot's string answers as
    // a string that names nothing.
    let token = t
        .user_with_role("viewer@example.com", &["warehouse:read"], &s.c)
        .await;
    let hidden = scan(&t, &token, &raw).await;
    let unknown = scan(&t, &token, &format!("]C101{GTIN}17270131\u{1d}10NOPE")).await;
    assert_eq!(hidden["outcome"], "unknown", "{hidden}");
    assert_eq!(hidden["matches"], json!([]));
    assert_eq!(hidden["link"]["command"], unknown["link"]["command"]);
    assert_eq!(
        hidden["link"]["input"]["symbology"],
        unknown["link"]["input"]["symbology"]
    );
    assert_eq!(hidden["link"]["input"]["value"], hidden["value"]);
    assert_eq!(hidden["gs1"]["lot"], "L-42");
    assert_eq!(hidden["outcome"], unknown["outcome"]);
    // Nor may they see or link codes on it: not found, as if it were not
    // there; and a reader who may not update the item may not link.
    let (status, _) = t
        .command(
            &token,
            "code.list",
            json!({ "resource": "item", "record_id": s.item }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t
        .command(
            &token,
            "code.link",
            json!({ "value": "X1", "symbology": "code128", "resource": "item",
                    "record_id": s.item }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let reader = t
        .user_with_role("reader@example.com", &["item:read"], &s.c)
        .await;
    let (status, body) = t
        .command(
            &reader,
            "code.link",
            json!({ "value": "X1", "symbology": "code128", "resource": "item",
                    "record_id": s.item }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // A bad GTIN check digit is refused when linking.
    let (status, _) = t
        .command(
            &t.admin,
            "code.link",
            json!({ "value": "9501101530004", "symbology": "gtin", "resource": "item",
                    "record_id": s.item }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let _ = s.main;
}

#[tokio::test]
async fn an_unknown_code_offers_to_link_it_and_changes_nothing() {
    let t = TestApp::start().await;
    let s = stock(&t).await;
    let codes = t.count("SELECT count(*) FROM code").await;
    let audit = t.count("SELECT count(*) FROM audit_log").await;
    let unknown = scan(&t, &t.admin, "  SHELF-9  ").await;
    assert_eq!(unknown["outcome"], "unknown", "{unknown}");
    assert_eq!(unknown["value"], "SHELF-9");
    assert_eq!(unknown["matches"], json!([]));
    assert_eq!(unknown["link"]["command"], "code.link");
    assert_eq!(unknown["link"]["input"]["value"], "SHELF-9");
    assert_eq!(t.count("SELECT count(*) FROM code").await, codes);
    assert_eq!(t.count("SELECT count(*) FROM audit_log").await, audit);

    // Linked, it names the record; linking again changes nothing;
    // unlinked, it is unknown again.
    let mut input = unknown["link"]["input"].clone();
    input["resource"] = json!("warehouse");
    input["record_id"] = json!(s.main);
    let code = ok(&t, "code.link", input.clone()).await;
    let again = ok(&t, "code.link", input).await;
    assert_eq!(code["id"], again["id"]);
    assert_eq!(code["company_id"], s.c.as_str());
    let found = scan(&t, &t.admin, "SHELF-9").await;
    assert_eq!(found["matches"][0]["id"], s.main.as_str(), "{found}");
    assert_eq!(found["matches"][0]["via"], "code");
    ok(&t, "code.unlink", json!({ "id": code["id"] })).await;
    assert_eq!(scan(&t, &t.admin, "SHELF-9").await["outcome"], "unknown");
}

#[tokio::test]
async fn an_sscc_resolves_to_its_handling_unit_without_a_code_row() {
    let t = TestApp::start().await;
    let s = stock(&t).await;
    t.create(
        "stock_hu_setting",
        json!({ "company_id": s.c, "gs1_company_prefix": "7610425", "extension_digit": 3 }),
    )
    .await;
    let hu = ok(
        &t,
        "stock_hu.create",
        json!({ "company_id": s.c, "warehouse_id": s.main, "sscc": true }),
    )
    .await;
    let sscc = hu["code"].as_str().unwrap().to_owned();
    assert_eq!(
        t.count("SELECT count(*) FROM code WHERE resource = 'stock_hu'")
            .await,
        0
    );
    for raw in [
        format!("]C100{sscc}"),
        format!("00{sscc}"),
        format!("(00){sscc}"),
        sscc.clone(),
    ] {
        let found = scan(&t, &t.admin, &raw).await;
        assert_eq!(found["outcome"], "found", "{raw}: {found}");
        assert_eq!(found["matches"][0]["resource"], "stock_hu");
        assert_eq!(found["matches"][0]["id"], hu["id"]);
    }
}

#[tokio::test]
async fn labels_for_an_item_a_lot_and_a_handling_unit_reach_the_printer() {
    double();
    let t = TestApp::start().await;
    let s = stock(&t).await;
    t.create(
        "stock_hu_setting",
        json!({ "company_id": s.c, "gs1_company_prefix": "7610425", "extension_digit": 3 }),
    )
    .await;
    let hu = ok(
        &t,
        "stock_hu.create",
        json!({ "company_id": s.c, "warehouse_id": s.main, "sscc": true }),
    )
    .await;
    let printer = t
        .create(
            "label_printer",
            json!({ "company_id": s.c, "name": "Dock", "kind": "test_double" }),
        )
        .await;
    let printer_id: uuid::Uuid = printer.parse().unwrap();

    // A template of the company's for lots.
    t.create(
        "label_template",
        json!({ "resource": "stock_lot", "name": "Lot", "format": "zpl", "is_default": true,
                "company_id": s.c,
                "body": "^XA^FO20,20^FH^FDLOT {{ record.code }}^FS^FO20,60^BCN,80,Y,N,N,D^FH^FD{{ gs1 }}^FS^XZ" }),
    )
    .await;
    for (resource, record) in [
        ("item", s.item.as_str()),
        ("stock_lot", s.lot.as_str()),
        ("stock_hu", hu["id"].as_str().unwrap()),
    ] {
        let job = ok(
            &t,
            "label.print",
            json!({ "printer_id": printer, "resource": resource, "id": record }),
        )
        .await;
        assert_eq!(job["status"], "queued", "{job}");
    }
    // Nothing is sent until the command commits and the sender runs.
    assert!(!sent().lock().unwrap().iter().any(|(p, _)| *p == printer_id));
    assert_eq!(printer::send_due(&t.kernel).await.unwrap(), 3);
    let got: Vec<String> = sent()
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| *p == printer_id)
        .map(|(_, data)| data.clone())
        .collect();
    assert_eq!(got.len(), 3);
    // The item: its name escaped, so it cannot end the label, and its GTIN.
    assert!(got[0].contains("Widget_5EXZ"), "{}", got[0]);
    assert!(got[0].contains(&format!("(01){GTIN}")), "{}", got[0]);
    // The lot, with its own template: GTIN and lot.
    assert!(got[1].contains("LOT L-42"), "{}", got[1]);
    assert!(
        got[1].contains(&format!("(01){GTIN}(10)L-42")),
        "{}",
        got[1]
    );
    // The handling unit: its SSCC.
    let sscc = hu["code"].as_str().unwrap();
    assert!(got[2].contains(&format!("(00){sscc}")), "{}", got[2]);
    let sent_jobs = t
        .count("SELECT count(*) FROM print_job WHERE status = 'sent'")
        .await;
    assert_eq!(sent_jobs, 3);

    // A PDF label renders too.
    let pdf = ok(
        &t,
        "label.render",
        json!({ "resource": "item", "id": s.item, "format": "pdf" }),
    )
    .await;
    assert_eq!(pdf["content_type"], "pdf");
    assert!(pdf["pdf"].as_str().unwrap().starts_with("JVBER"));

    // A raw printer on the private network is not reached unless the
    // operator opened its range: the job waits and says why.
    let raw = t
        .create(
            "label_printer",
            json!({ "company_id": s.c, "name": "Line", "kind": "zpl_tcp", "host": "127.0.0.1" }),
        )
        .await;
    let job = ok(
        &t,
        "label.print",
        json!({ "printer_id": raw, "resource": "item", "id": s.item }),
    )
    .await;
    printer::send_due(&t.kernel).await.unwrap();
    let after = ok(&t, "print_job.get", json!({ "id": job["id"] })).await;
    assert_eq!(after["status"], "queued", "{after}");
    assert_eq!(after["attempts"], 1);
    assert!(
        after["last_error"].as_str().unwrap().contains("egress"),
        "{after}"
    );
    // Any port other than a printer's is refused when the printer is saved.
    let (status, _) = t
        .post(
            &t.admin,
            "/api/entities/label_printer",
            json!({ "company_id": s.c, "name": "Bad", "kind": "zpl_tcp", "host": "10.0.0.5",
                    "port": 22 }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    ok(&t, "print_job.cancel", json!({ "id": job["id"] })).await;
}

#[tokio::test]
async fn a_traveler_scan_offers_to_start_its_operation() {
    let t = TestApp::start().await;
    let c = t.company("SHOP", "USD").await;
    let main = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let product = t
        .create("item", json!({ "code": "PANEL", "name": "Panel" }))
        .await;
    let bom = t
        .create(
            "bom",
            json!({ "item_id": product, "code": "PANEL-1", "name": "Panel", "output_qty": "1" }),
        )
        .await;
    let sheet = t
        .create("item", json!({ "code": "SHEET", "name": "Sheet" }))
        .await;
    t.create(
        "bom_line",
        json!({ "bom_id": bom, "item_id": sheet, "qty": "1", "operation_seq": 10 }),
    )
    .await;
    let activity = t
        .create(
            "cost_activity",
            json!({ "code": "SHOP", "name": "Shop time", "kind": "labor" }),
        )
        .await;
    for code in ["CUT", "PACK"] {
        let center = t
            .create(
                "work_center",
                json!({ "company_id": c.id, "code": code, "name": code,
                        "activity_id": activity, "hours_per_day": "8" }),
            )
            .await;
        t.create(
            "work_center_rate",
            json!({ "company_id": c.id, "work_center_id": center, "valid_from": "2026-01-01",
                    "labor_rate": "20", "machine_rate": "0", "overhead_rate": "0" }),
        )
        .await;
    }
    let routing = t
        .create(
            "routing",
            json!({ "bom_id": bom, "version": 1, "valid_from": "2026-01-01" }),
        )
        .await;
    for (seq, code) in [(10, "CUT"), (20, "PACK")] {
        t.create(
            "routing_operation",
            json!({ "routing_id": routing, "seq": seq, "work_center_code": code,
                    "run_hours": "0.1", "crew_size": "1" }),
        )
        .await;
    }
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/production_order",
            json!({ "company_id": c.id, "doc_date": "2026-03-10",
                    "body": { "bom_id": bom, "qty": "5", "warehouse_id": main } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let order = id(&draft);
    ok(&t, "production_order.release", json!({ "id": order })).await;

    let traveler = ok(&t, "traveler.render", json!({ "id": order })).await;
    assert!(traveler["pdf"].as_str().unwrap().starts_with("JVBER"));
    let ops = traveler["operations"].as_array().unwrap();
    assert_eq!(ops.len(), 2, "{traveler}");
    // The same codes the next time.
    let again = ok(&t, "traveler.render", json!({ "id": order })).await;
    assert_eq!(again["operations"], traveler["operations"]);

    let first = ops[0]["code"].as_str().unwrap();
    let found = scan(&t, &t.admin, first).await;
    assert_eq!(found["outcome"], "found", "{found}");
    let m = &found["matches"][0];
    assert_eq!(m["resource"], "production_order");
    assert_eq!(m["line_no"], ops[0]["line_no"]);
    let commands: Vec<&str> = m["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["command"].as_str().unwrap())
        .collect();
    assert!(
        commands.contains(&"production_order.start_operation"),
        "{found}"
    );
    let start = m["actions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["command"] == "production_order.start_operation")
        .unwrap();
    assert_eq!(start["input"]["id"], order.as_str());
    // Run what was offered: then it offers to finish, not to start.
    ok(
        &t,
        "production_order.start_operation",
        start["input"].clone(),
    )
    .await;
    let after = scan(&t, &t.admin, first).await;
    let commands: Vec<&str> = after["matches"][0]["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["command"].as_str().unwrap())
        .collect();
    assert!(
        !commands.contains(&"production_order.start_operation"),
        "{after}"
    );
    assert!(
        commands.contains(&"production_order.finish_operation"),
        "{after}"
    );

    // The order's own code names no operation: no operation actions.
    let whole = scan(&t, &t.admin, traveler["code"].as_str().unwrap()).await;
    assert_eq!(whole["matches"][0]["line_no"], Value::Null);
    assert!(
        !whole["matches"][0]["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["command"] == "production_order.start_operation")
    );

    // Someone who may read the order but not operate it is offered nothing.
    let viewer = t
        .user_with_role("floor@example.com", &["production_order:read"], &c.id)
        .await;
    let seen = scan(&t, &viewer, first).await;
    assert_eq!(seen["outcome"], "found", "{seen}");
    assert_eq!(seen["matches"][0]["actions"], json!([]));
}

#[tokio::test]
async fn print_jobs_are_claimed_one_at_a_time_and_guarded() {
    double();
    let t = TestApp::start().await;
    let s = stock(&t).await;
    let printer = t
        .create(
            "label_printer",
            json!({ "company_id": s.c, "name": "Bench", "kind": "test_double" }),
        )
        .await;
    let printer_id: uuid::Uuid = printer.parse().unwrap();
    let print = || async {
        ok(
            &t,
            "label.print",
            json!({ "printer_id": printer, "resource": "item", "id": s.item }),
        )
        .await
    };
    let printed = || {
        sent()
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| *p == printer_id)
            .count()
    };

    // A job a stopped server left 'sending' is sent again once its claim
    // runs out, not before; one recorded sent never is.
    let held = print().await;
    let lapsed = print().await;
    let done = print().await;
    sqlx::query(
        "UPDATE print_job SET status = 'sending', attempts = 1,
                claimed_until = now() + interval '1 minute' WHERE id = $1::uuid",
    )
    .bind(held["id"].as_str().unwrap())
    .execute(&t.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE print_job SET status = 'sending', attempts = 1,
                claimed_until = now() - interval '1 second' WHERE id = $1::uuid",
    )
    .bind(lapsed["id"].as_str().unwrap())
    .execute(&t.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE print_job SET status = 'sent', sent_at = now() WHERE id = $1::uuid")
        .bind(done["id"].as_str().unwrap())
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(printer::send_due(&t.kernel).await.unwrap(), 1);
    assert_eq!(printed(), 1);
    let after = ok(&t, "print_job.get", json!({ "id": lapsed["id"] })).await;
    assert_eq!(after["status"], "sent", "{after}");
    assert_eq!(after["attempts"], 2);

    // A job being sent cannot be cancelled; a queued one cannot be
    // retried into a second copy.
    let (status, body) = t
        .command(&t.admin, "print_job.cancel", json!({ "id": held["id"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let queued = print().await;
    let again = ok(&t, "print_job.retry", json!({ "id": queued["id"] })).await;
    assert_eq!(again["attempts"], 0);
    ok(&t, "print_job.cancel", json!({ "id": queued["id"] })).await;
    let retried = ok(&t, "print_job.retry", json!({ "id": queued["id"] })).await;
    assert_eq!(retried["status"], "queued");

    // The bytes of a label are the record's data: print_job:read alone does
    // not take them; reading the record, or print_job:fetch, does.
    let clerk = t
        .user_with_role("clerk@example.com", &["print_job:read"], &s.c)
        .await;
    let (status, _) = t
        .command(&clerk, "print_job.get", json!({ "id": queued["id"] }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let agent = t
        .user_with_role(
            "agent@example.com",
            &["print_job:read", "print_job:fetch"],
            &s.c,
        )
        .await;
    let (status, body) = t
        .command(&agent, "print_job.get", json!({ "id": queued["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data_base64"].as_str().is_some());
}
