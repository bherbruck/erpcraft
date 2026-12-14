//! Review 10: the 820 sent to a vendor from a posted payment run.

mod common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

async fn run(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

/// A vendor whose name has an X12 separator in it (`Parts*Supply`) is a
/// name, free text: the architecture says free text has the separator
/// replaced by what the guide says, and only identifiers are refused. The
/// 820 refuses the whole advice instead, so the run's vendor never gets
/// one, and the automation only logs it.
#[tokio::test]
async fn a_vendor_named_with_a_separator_still_gets_its_820() {
    let t = TestApp::start().await;
    let (status, body) = t
        .command(
            &t.admin,
            "company.setup",
            json!({ "template": "us_small_business", "code": "OHIO", "name": "OHIO Ltd",
                    "first_year": 2026, "years": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let company = body["company"]["id"].as_str().unwrap().to_owned();
    let bank = body["roles"]["bank"]["id"].as_str().unwrap().to_owned();
    let services = t
        .create(
            "account",
            json!({ "company_id": company, "code": "6990", "name": "Services",
                    "account_type": "expense" }),
        )
        .await;
    let parts = t
        .create("vendor", json!({ "code": "PARTS", "name": "Parts*Supply" }))
        .await;
    let admin: String = sqlx::query_scalar("SELECT id::text FROM app_user WHERE is_admin LIMIT 1")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    t.create(
        "edi_partner",
        json!({ "company_id": company, "code": "PARTS", "name": "Parts Supply",
                "vendor_id": parts, "usage": "production", "remittance_out": true,
                "our_qualifier": "ZZ", "our_id": "OHIOWIDGETS",
                "their_qualifier": "ZZ", "their_id": "PARTSSUPPLY", "run_as_user_id": admin }),
    )
    .await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/vendor_invoice",
            json!({ "company_id": company, "doc_date": "2026-03-01", "body": {
                "vendor_id": parts, "vendor_reference": "P-1001",
                "lines": [{ "account_id": services, "description": "Service", "qty": "1",
                            "unit_price": "100.00" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    run(&t, "vendor_invoice.post", json!({ "id": id(&draft) })).await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/payment_run",
            json!({ "company_id": company, "doc_date": "2026-03-15", "body": {
                "bank_account_id": bank, "due_by": "2026-03-15" } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    run(&t, "payment_run.propose", json!({ "id": id(&draft) })).await;
    run(&t, "payment_run.approve", json!({ "id": id(&draft) })).await;
    run(&t, "payment_run.post", json!({ "id": id(&draft) })).await;
    erpcraft_kernel::outbox::deliver_batch(&t.kernel, 100)
        .await
        .unwrap();
    let made: Vec<(String, String)> = sqlx::query_as(
        "SELECT state, findings::text FROM edi_message WHERE message = '820' AND direction = 'out'",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    let payment: Option<String> = sqlx::query_scalar(
        "SELECT payment_id::text FROM payment_run_payment WHERE document_id = $1::uuid",
    )
    .bind(id(&draft))
    .fetch_optional(&t.pool)
    .await
    .unwrap();
    let preview = match &payment {
        Some(p) => Some(
            t.command(
                &t.admin,
                "edi.remittance_advice",
                json!({ "payment_id": p, "preview": true }),
            )
            .await,
        ),
        None => None,
    };
    let report = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    t.stop().await;
    assert!(report.ok, "{}", report.text());
    assert!(
        made.iter().any(|(s, _)| s == "ready"),
        "no 820 ready for the vendor: made {made:?}; preview {preview:?}"
    );
}
