//! Review 10: accountant exports (DATEV, information returns, gl.export,
//! export_log). Each test states what should hold; a failing test is a
//! finding.

mod common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn account(t: &TestApp, company: &str, code: &str) -> String {
    let (_, list) = t
        .get(
            &t.admin,
            &format!("/api/entities/account?company_id={company}&code={code}"),
        )
        .await;
    list["items"][0]["id"].as_str().unwrap().to_owned()
}

async fn invoice(
    t: &TestApp,
    doc_type: &str,
    company: &str,
    party: (&str, &str),
    date: &str,
    line: Value,
) -> Value {
    let mut body = json!({ "lines": [line] });
    body[party.0] = json!(party.1);
    if doc_type == "vendor_invoice" {
        body["vendor_reference"] = json!(format!("V-{date}-{}", party.1));
    }
    let (status, draft) = t
        .post(
            &t.admin,
            &format!("/api/documents/{doc_type}"),
            json!({ "company_id": company, "doc_date": date, "body": body }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    run(t, &format!("{doc_type}.post"), json!({ "id": id(&draft) })).await
}

async fn pay(t: &TestApp, company: &str, bank: &Value, invoice: &Value, date: &str) -> Value {
    let item = invoice["postings"][0]["entries"]["open_items"][0]["id"].clone();
    let draft = run(
        t,
        "payment.draft",
        json!({ "company_id": company, "open_item_ids": [item], "bank_account_id": bank,
                "doc_date": date }),
    )
    .await;
    run(t, "payment.post", json!({ "id": draft["id"] })).await
}

async fn journal(
    t: &TestApp,
    company: &str,
    date: &str,
    memo: &str,
    debit: &str,
    credit: &str,
    amount: &str,
) {
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/journal_entry",
            json!({ "company_id": company, "doc_date": date, "memo": memo,
                    "body": { "lines": [
                        { "account_id": debit, "debit": amount },
                        { "account_id": credit, "credit": amount }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    run(t, "journal_entry.post", json!({ "id": draft["id"] })).await;
}

/// A US company with one 1099 vendor paid $2,500 in 2026.
async fn us_with_1099_vendor(t: &TestApp) -> String {
    let created = run(
        t,
        "company.setup",
        json!({ "template": "us_small_business", "code": "OHIO", "name": "Ohio Widgets",
                "first_year": 2026 }),
    )
    .await;
    let c = created["company"]["id"].as_str().unwrap().to_owned();
    let bank = created["roles"]["bank"]["id"].clone();
    let expense = account(t, &c, "6070").await;
    let v = t
        .create("vendor", json!({ "code": "JANE", "name": "Jane Doe" }))
        .await;
    t.create(
        "vendor_information_return",
        json!({ "vendor_id": v, "form": "us_1099", "box": "nec_1" }),
    )
    .await;
    run(
        t,
        "party.set",
        json!({ "party_type": "vendor", "party_id": v,
                "addresses": [{ "kind": "billing", "is_default": true, "street": "1 Main St",
                                "city": "Columbus", "region": "OH", "postcode": "43004",
                                "country_code": "US" }],
                "tax_ids": [{ "scheme": "us_ssn", "value": "123-45-6789" }] }),
    )
    .await;
    let bill = invoice(
        t,
        "vendor_invoice",
        &c,
        ("vendor_id", &v),
        "2026-02-10",
        json!({ "account_id": expense, "description": "Consulting", "qty": "1",
                "unit_price": "2500.00" }),
    )
    .await;
    pay(t, &c, &bank, &bill, "2026-03-01").await;
    c
}

/// A preview runs the export, returns the whole file and rolls back the
/// export_log row: a file leaves the system with no record that it did.
#[tokio::test]
async fn a_preview_of_an_export_does_not_hand_out_an_unrecorded_file() {
    let t = TestApp::start().await;
    let c = us_with_1099_vendor(&t).await;
    let before = t.count("SELECT count(*) FROM export_log").await;
    let (status, body) = t
        .post(
            &t.admin,
            "/api/commands/information_return.export?preview=true",
            json!({ "company_id": c, "form": "us_1099", "year": 2026 }),
        )
        .await;
    let (gl_status, gl) = t
        .post(
            &t.admin,
            "/api/commands/gl.export?preview=true",
            json!({ "company_id": c, "from": "2026-01-01", "to": "2026-12-31", "format": "csv" }),
        )
        .await;
    let after = t.count("SELECT count(*) FROM export_log").await;
    t.stop().await;
    let leaked = status == StatusCode::OK
        && body["result"]["text"]
            .as_str()
            .is_some_and(|s| s.contains("123-45-6789"));
    let gl_leaked = gl_status == StatusCode::OK && gl["result"]["file"]["text"].is_string();
    assert!(
        !(leaked || gl_leaked) || after > before,
        "a preview handed out the file (1099: {leaked}, gl: {gl_leaked}) and export_log has \
         {after} rows (was {before})"
    );
}

/// information_return.export is an ordinary (not sensitive) action, so the
/// kernel writes its whole output (the CSV with full SSNs, as text and as
/// base64) to outbox_event, from where webhooks send it on.
#[tokio::test]
async fn the_full_tins_of_an_information_return_do_not_reach_the_outbox() {
    let t = TestApp::start().await;
    let c = us_with_1099_vendor(&t).await;
    run(
        &t,
        "information_return.export",
        json!({ "company_id": c, "form": "us_1099", "year": 2026 }),
    )
    .await;
    let in_outbox = t
        .count(
            "SELECT count(*) FROM outbox_event
             WHERE topic = 'information_return.export' AND payload::text LIKE '%123-45-6789%'",
        )
        .await;
    // The whole general ledger CSV goes there too.
    run(
        &t,
        "gl.export",
        json!({ "company_id": c, "from": "2026-01-01", "to": "2026-12-31", "format": "csv" }),
    )
    .await;
    let gl_file = t
        .count(
            "SELECT count(*) FROM outbox_event
             WHERE topic = 'gl.export' AND payload->'output'->'file'->>'data' IS NOT NULL",
        )
        .await;
    t.stop().await;
    assert_eq!(in_outbox, 0, "the outbox holds the vendor's full SSN");
    assert_eq!(gl_file, 0, "the outbox holds the whole general ledger file");
}

/// export_log is never changed: not through the generic entity API, not
/// in SQL.
#[tokio::test]
async fn the_export_log_cannot_be_written_or_changed() {
    let t = TestApp::start().await;
    let co = t.company("LOG", "USD").await;
    journal(&t, &co.id, "2026-03-15", "x", &co.cash, &co.revenue, "1.00").await;
    run(
        &t,
        "gl.export",
        json!({ "company_id": co.id, "from": "2026-01-01", "to": "2026-12-31", "format": "csv" }),
    )
    .await;
    let (_, list) = t
        .get(
            &t.admin,
            &format!("/api/entities/export_log?company_id={}", co.id),
        )
        .await;
    let log_id = list["items"][0]["id"].as_str().unwrap().to_owned();
    let (create, _) = t
        .post(
            &t.admin,
            "/api/entities/export_log",
            json!({ "company_id": co.id, "kind": "gl", "rows": 0, "filename": "x",
                    "sha256": "0".repeat(64), "created_by": list["items"][0]["created_by"] }),
        )
        .await;
    let (patch, _) = t
        .patch(
            &t.admin,
            &format!("/api/entities/export_log/{log_id}"),
            json!({ "rows": 99 }),
        )
        .await;
    let (delete, _) = t
        .send(
            "DELETE",
            &format!("/api/entities/export_log/{log_id}"),
            Some(&t.admin),
            None,
            &[],
        )
        .await;
    let sql = sqlx::query("UPDATE export_log SET rows = 5")
        .execute(&t.pool)
        .await;
    t.stop().await;
    assert!(!create.is_success(), "created: {create}");
    assert!(!patch.is_success(), "patched: {patch}");
    assert!(!delete.is_success(), "deleted: {delete}");
    assert!(sql.is_err());
}
