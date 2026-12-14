//! Review 10: remittance advice in (REMADV), its matching and drafting.

mod common;

use axum::http::StatusCode;
use base64::Engine;
use common::{Company, TestApp};
use serde_json::{Value, json};

const BUYER: &str = "4012345000016";
const SELLER: &str = "4098765000010";

async fn run(t: &TestApp, name: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, name, input).await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

async fn receive(t: &TestApp, bytes: &[u8]) -> Value {
    run(
        t,
        "edi.receive",
        json!({ "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes) }),
    )
    .await
}

struct Fixture {
    c: Company,
    customer: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("EU", "EUR").await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let receivable = t
        .create(
            "account",
            json!({ "company_id": c.id, "code": "1200", "name": "AR", "account_type": "asset" }),
        )
        .await;
    let cogs = t
        .create(
            "account",
            json!({ "company_id": c.id, "code": "5000", "name": "COGS", "account_type": "expense" }),
        )
        .await;
    t.create(
        "sales_settings",
        json!({ "company_id": c.id, "receivable_account_id": receivable,
                "revenue_account_id": c.revenue, "cogs_account_id": cogs }),
    )
    .await;
    let customer = t
        .create("customer", json!({ "code": "LH", "name": "Lindenhof" }))
        .await;
    let admin: String = sqlx::query_scalar("SELECT id::text FROM app_user WHERE is_admin LIMIT 1")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    t.create(
        "edi_partner",
        json!({
            "company_id": c.id, "code": "LH", "name": "Lindenhof",
            "customer_id": customer, "warehouse_id": warehouse, "usage": "production",
            "syntax": "edifact", "version": "D96A", "ack_form": "contrl",
            "decimal_mark": ",", "charset": "UNOC",
            "our_qualifier": "14", "our_id": SELLER,
            "their_qualifier": "14", "their_id": BUYER,
            "run_as_user_id": admin,
        }),
    )
    .await;
    Fixture { c, customer }
}

async fn invoice(t: &TestApp, f: &Fixture, amount: &str) -> String {
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/sales_invoice",
            json!({ "company_id": f.c.id, "doc_date": "2026-11-10", "body": {
                "customer_id": f.customer,
                "lines": [{ "account_id": f.c.revenue, "description": "Werkzeug",
                            "qty": "1", "unit_price": amount }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let posted = run(t, "sales_invoice.post", json!({ "id": draft["id"] })).await;
    posted["number"].as_str().unwrap().to_owned()
}

fn remadv(control: &str, trace: &str, total: &str, number: &str, paid: &str) -> Vec<u8> {
    format!(
        "UNA:+,? '\
UNB+UNOC:3+{BUYER}:14+{SELLER}:14+261120:1000+{control}'\
UNH+1+REMADV:D:96A:UN'\
BGM+481+{trace}+9'\
DTM+137:20261120:102'\
MOA+9:{total}'\
DOC+380+{number}'\
MOA+12:{paid}'\
UNS+S'\
UNT+8+1'\
UNZ+1+{control}'"
    )
    .into_bytes()
}

async fn open_of(t: &TestApp, number: &str) -> String {
    sqlx::query_scalar(
        "SELECT (i.amount - i.settled)::text FROM open_item i
         JOIN posting p ON p.id = i.posting_id JOIN document d ON d.id = p.document_id
         WHERE d.number = $1",
    )
    .bind(number)
    .fetch_one(&t.pool)
    .await
    .unwrap()
}

/// The same remittance (same trace number, PAY-1, paying 40 of 100) sent
/// again under a new interchange control reference, as partners do when
/// they resend, is proposed, drafted and posted a second time: the
/// invoice is settled 80 for 40 received. Orders have edi_order.duplicate;
/// remittances have no duplicate check at all.
#[tokio::test]
async fn a_remittance_resent_under_a_new_control_is_not_drafted_twice() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let number = invoice(&t, &f, "100").await;

    let mut payments = vec![];
    let mut second_would_draft = Value::Null;
    for (i, control) in ["R0001", "R0002"].iter().enumerate() {
        let got = receive(&t, &remadv(control, "PAY-1", "40", &number, "40")).await;
        let message = got["messages"][0].clone();
        let p = run(
            &t,
            "edi.remittance_proposal",
            json!({ "message_id": message["id"] }),
        )
        .await;
        if i == 1 {
            second_would_draft = p["would_draft"].clone();
        }
        let (status, payment) = t
            .command(
                &t.admin,
                "edi.draft_remittance",
                json!({ "message_id": message["id"], "bank_account_id": f.c.cash,
                        "accept_notes": true }),
            )
            .await;
        if status == StatusCode::OK {
            let (s, posted) = t
                .command(&t.admin, "payment.post", json!({ "id": payment["id"] }))
                .await;
            payments.push((s, posted["status"].clone()));
        }
    }
    let open = open_of(&t, &number).await;
    let report = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    t.stop().await;
    assert!(report.ok, "{}", report.text());
    assert_eq!(
        second_would_draft,
        json!(false),
        "the resent remittance PAY-1 is proposed as draftable again; payments posted: \
         {payments:?}; open on the invoice now {open}"
    );
}

/// A REMADV that states its amounts in USD (MOA 0004:5004:6345) against
/// an invoice in EUR is drafted as a EUR payment of the same figures: the
/// currency of the MOA is never read.
#[tokio::test]
async fn a_remadv_in_another_currency_is_not_drafted_in_the_invoices() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let number = invoice(&t, &f, "100").await;
    let bytes = format!(
        "UNA:+,? '\
UNB+UNOC:3+{BUYER}:14+{SELLER}:14+261120:1000+R0100'\
UNH+1+REMADV:D:96A:UN'\
BGM+481+PAY-USD+9'\
DTM+137:20261120:102'\
MOA+9:50:USD'\
DOC+380+{number}'\
MOA+12:50:USD'\
UNS+S'\
UNT+8+1'\
UNZ+1+R0100'"
    );
    let got = receive(&t, bytes.as_bytes()).await;
    let p = run(
        &t,
        "edi.remittance_proposal",
        json!({ "message_id": got["messages"][0]["id"] }),
    )
    .await;
    t.stop().await;
    assert!(
        p["would_draft"] == json!(false)
            || p["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|f| f["code"] == "currency"),
        "a USD remittance against a EUR invoice reads as EUR: {p}"
    );
}

/// A remittance paying a fraction of a cent (100,005 of 119,00): what
/// becomes of it in the payment and the ledger.
#[tokio::test]
async fn a_remadv_paying_a_fraction_of_a_cent_is_refused_or_rounded() {
    let t = TestApp::start().await;
    let f = setup(&t).await;
    let number = invoice(&t, &f, "100").await;
    let got = receive(&t, &remadv("R0200", "PAY-SUB", "50,005", &number, "50,005")).await;
    let message = got["messages"][0].clone();
    let p = run(
        &t,
        "edi.remittance_proposal",
        json!({ "message_id": message["id"] }),
    )
    .await;
    let (status, payment) = t
        .command(
            &t.admin,
            "edi.draft_remittance",
            json!({ "message_id": message["id"], "bank_account_id": f.c.cash,
                    "accept_notes": true }),
        )
        .await;
    let posted = if status == StatusCode::OK {
        Some(
            t.command(&t.admin, "payment.post", json!({ "id": payment["id"] }))
                .await,
        )
    } else {
        None
    };
    let open = open_of(&t, &number).await;
    let report = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    t.stop().await;
    assert!(report.ok, "{}", report.text());
    // Either refused before drafting, or a payment that settles whole cents.
    if let Some((s, body)) = posted {
        assert!(
            s != StatusCode::OK || !open.contains("49.995"),
            "settled a fraction of a cent: open {open}; {body}; proposal {p}"
        );
    }
}
