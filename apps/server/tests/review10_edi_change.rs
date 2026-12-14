//! Review 10: order changes (ORDCHG) against the draft. Fixture copied from edifact.rs.
//! tests/edi.rs on ORDERS, ORDRSP, DESADV and INVOIC, with a CONTRL each
//! way.
//!
//! The parties are made up: a retailer that is not a real company orders
//! from a toolmaker that is not one either, with identifiers that are not
//! real GLNs. The ORDERS is written here in this module's own words.

mod common;

use axum::http::StatusCode;
use base64::Engine;
use common::{Company, TestApp, dec};
use serde_json::{Value, json};

/// The buyer's and the seller's identifiers (UNB, qualifier 14).
const BUYER: &str = "4012345000016";
const SELLER: &str = "4098765000010";

/// The buyer's order: a decimal comma, a name in ISO 8859-1, a line in
/// pieces and a line in cartons of six.
fn orders() -> Vec<u8> {
    let text = format!(
        "UNA:+,? '\
UNB+UNOC:3+{BUYER}:14+{SELLER}:14+261118:0930+EU0417'\
UNH+1+ORDERS:D:96A:UN:EAN008'\
BGM+220+PO-88001+9'\
DTM+137:20261118:102'\
DTM+2:20261202:102'\
RFF+CT:K-2026-17'\
NAD+BY+{BUYER}::9++Lindenhof Märkte GmbH'\
NAD+SU+{SELLER}::9'\
NAD+DP+4012345000092::9++Zentrallager Ost+Lagerweg 3+Erfurt++99084+DE'\
CUX+2:EUR:9'\
LIN+1++4098765100017:EN'\
PIA+1+HM-100:SA'\
IMD+F++:::Hammer 500 g'\
QTY+21:48:PCE'\
PRI+AAA:12,5'\
LIN+2++4098765100024:EN'\
QTY+21:20:CT'\
PRI+AAA:31,2'\
UNS+S'\
CNT+2:2'\
UNT+20+1'\
UNZ+1+EU0417'"
    );
    text.chars().map(|c| c as u32 as u8).collect()
}

/// The buyer's CONTRL for our interchange `interchange`, acknowledging
/// its message `kind`.
fn partner_contrl(control: &str, interchange: &str, kind: &str) -> Vec<u8> {
    format!(
        "UNA:+.? '\
UNB+UNOC:3+{BUYER}:14+{SELLER}:14+261121:0800+{control}'\
UNH+1+CONTRL:2:2:UN'\
UCI+{interchange}+{SELLER}:14+{BUYER}:14+7'\
UCM+1+{kind}:D:96A:UN+7'\
UNT+4+1'\
UNZ+1+{control}'"
    )
    .into_bytes()
}

struct Fixture {
    c: Company,
    hammer: String,
    tape: String,
    dc: String,
}

async fn setup(t: &TestApp) -> Fixture {
    let c = t.company("EU", "EUR").await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let account = |code: &'static str, name: &'static str, kind: &'static str| {
        let company = c.id.clone();
        async move {
            t.create(
                "account",
                json!({ "company_id": company, "code": code, "name": name, "account_type": kind }),
            )
            .await
        }
    };
    let receivable = account("1200", "Accounts receivable", "asset").await;
    let inventory = account("1300", "Inventory", "asset").await;
    let cogs = account("5000", "Cost of goods sold", "expense").await;
    let adjustments = account("5100", "Adjustments", "expense").await;
    let vat = account("2100", "VAT", "liability").await;
    t.create(
        "sales_settings",
        json!({ "company_id": c.id, "receivable_account_id": receivable,
                "revenue_account_id": c.revenue, "cogs_account_id": cogs }),
    )
    .await;
    t.inventory_rule(&c.id, &inventory).await;
    let customer = t
        .create(
            "customer",
            json!({ "code": "LH", "name": "Lindenhof Märkte" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "party.set",
            json!({ "party_type": "customer", "party_id": customer, "addresses": [
                { "kind": "billing", "street": "Marktplatz 1", "city": "Weimar",
                  "postcode": "99423", "country_code": "DE", "is_default": true },
                { "kind": "shipping", "street": "Lagerweg 3", "city": "Erfurt",
                  "postcode": "99084", "country_code": "DE", "is_default": true },
            ] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let dc: String = sqlx::query_scalar(
        "SELECT id::text FROM party_address WHERE party_id = $1::uuid AND kind = 'shipping'",
    )
    .bind(&customer)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let hammer = t
        .create(
            "item",
            json!({ "code": "HM-100", "name": "Hammer", "uom": "each" }),
        )
        .await;
    let tape = t
        .create(
            "item",
            json!({ "code": "TM-200", "name": "Tape measure", "uom": "each" }),
        )
        .await;
    let admin: String = sqlx::query_scalar("SELECT id::text FROM app_user WHERE is_admin LIMIT 1")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    let partner = t
        .create(
            "edi_partner",
            json!({
                "company_id": c.id, "code": "LH", "name": "Lindenhof Märkte",
                "customer_id": customer, "warehouse_id": warehouse, "usage": "production",
                "syntax": "edifact", "version": "D96A", "ack_form": "contrl",
                "decimal_mark": ",", "charset": "UNOC",
                "our_qualifier": "14", "our_id": SELLER,
                "their_qualifier": "14", "their_id": BUYER,
                "run_as_user_id": admin,
            }),
        )
        .await;
    t.create(
        "edi_uom_xref",
        json!({ "company_id": c.id, "partner_uom": "PCE", "uom": "each" }),
    )
    .await;
    t.create(
        "edi_item_xref",
        json!({ "company_id": c.id, "item_id": hammer, "kind": "gtin", "value": "4098765100017" }),
    )
    .await;
    t.create(
        "edi_item_xref",
        json!({ "company_id": c.id, "partner_id": partner, "item_id": tape, "kind": "gtin",
                "value": "4098765100024", "partner_uom": "CT", "units_per": "6" }),
    )
    .await;
    t.create(
        "edi_location_xref",
        json!({ "company_id": c.id, "partner_id": partner, "qualifier": "UL",
                "code": "4012345000092", "address_id": dc }),
    )
    .await;

    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/stock_adjustment",
            json!({ "company_id": c.id, "doc_date": "2026-11-01", "body": {
                "offset_account_id": adjustments,
                "lines": [
                    { "item_id": hammer, "warehouse_id": warehouse, "qty": "500", "unit_cost": "6" },
                    { "item_id": tape, "warehouse_id": warehouse, "qty": "1000", "unit_cost": "2" },
                ] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    run(t, "stock_adjustment.post", json!({ "id": draft["id"] })).await;
    t.create(
        "edi_settings",
        json!({ "company_id": c.id, "gs1_company_prefix": "4098765" }),
    )
    .await;
    let tax = t
        .create(
            "tax_code",
            json!({ "code": "VAT19", "name": "VAT 19 %", "rate": "19" }),
        )
        .await;
    t.create(
        "tax_settings",
        json!({ "company_id": c.id, "tax_code_id": tax, "collected_account_id": vat,
                "paid_account_id": vat }),
    )
    .await;
    t.create(
        "tax_rule",
        json!({ "company_id": c.id, "tax_code_id": tax }),
    )
    .await;
    Fixture {
        c,
        hammer,
        tape,
        dc,
    }
}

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

async fn content(t: &TestApp, interchange: &str) -> String {
    let body = run(t, "edi_interchange.content", json!({ "id": interchange })).await;
    body["content"].as_str().unwrap().to_owned()
}

async fn deliver_events(t: &TestApp) {
    erpcraft_kernel::outbox::deliver_batch(&t.kernel, 100)
        .await
        .unwrap();
}

/// The newest message made for a document: its id, state, interchange
/// control, and the interchange as text.
async fn made(t: &TestApp, document: &Value, message: &str) -> (String, String, String, String) {
    let (id, interchange, state, group): (String, String, String, String) = sqlx::query_as(
        "SELECT id::text, interchange_id::text, state, group_control FROM edi_message
         WHERE document_id = $1::uuid AND message = $2 AND direction = 'out'
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(document["id"].as_str().unwrap())
    .bind(message)
    .fetch_one(&t.pool)
    .await
    .unwrap_or_else(|_| panic!("no {message} for {}", document["id"]));
    let bytes = content(t, &interchange).await;
    (id, state, group, bytes)
}


fn ordchg(control: &str, number: &str, price: &str, cartons: &str) -> String {
    format!(
        "UNA:+,? '\
UNB+UNOC:3+{BUYER}:14+{SELLER}:14+261119:1000+{control}'\
UNH+1+ORDCHG:D:96A:UN'\
BGM+230+{number}+4'\
RFF+ON:PO-88001'\
LIN+1+3+4098765100017:EN'\
QTY+21:48:PCE'\
PRI+AAA:{price}'\
LIN+2+3+4098765100024:EN'\
QTY+21:{cartons}:CT'\
UNS+S'\
CNT+2:2'\
UNT+11+1'\
UNZ+1+{control}'"
    )
}

/// An ORDERS line priced at nothing asks edi_order.price_zero (refused by
/// default). An ORDCHG that changes the same line's price to 0 is applied
/// without asking it: the hammers become free.
#[tokio::test]
async fn an_ordchg_to_a_price_of_zero_asks_the_price_zero_policy() {
    let t = TestApp::start().await;
    let _f = setup(&t).await;
    let got = receive(&t, &orders()).await;
    run(
        &t,
        "edi.draft",
        json!({ "message_id": got["messages"][0]["id"], "accept_notes": true }),
    )
    .await;
    let got = receive(&t, ordchg("EU0420", "CH-1", "0", "20").as_bytes()).await;
    let message = got["messages"][0].clone();
    let p = run(&t, "edi.change_proposal", json!({ "message_id": message["id"] })).await;
    let (status, changed) = t
        .command(
            &t.admin,
            "edi.apply_change",
            json!({ "message_id": message["id"], "accept_notes": true }),
        )
        .await;
    let report = erpcraft_server::verify::verify(&t.pool, None).await.unwrap();
    t.stop().await;
    assert!(report.ok, "{}", report.text());
    let price = changed["body"]["lines"][0]["unit_price"].clone();
    assert!(
        status != StatusCode::OK,
        "applied: line price now {price}; proposal {p}"
    );
}

/// Change CH-2 (twenty cartons to fifteen) is applied; then change CH-1,
/// sent before it and delivered late, sets ten. The change's own number
/// (BGM 1004, BCH05) is read and never compared: the older change wins.
#[tokio::test]
async fn an_older_change_arriving_late_does_not_undo_a_newer_one() {
    let t = TestApp::start().await;
    let _f = setup(&t).await;
    let got = receive(&t, &orders()).await;
    run(
        &t,
        "edi.draft",
        json!({ "message_id": got["messages"][0]["id"], "accept_notes": true }),
    )
    .await;
    let got = receive(&t, ordchg("EU0421", "2", "12,5", "15").as_bytes()).await;
    run(
        &t,
        "edi.apply_change",
        json!({ "message_id": got["messages"][0]["id"], "accept_notes": true }),
    )
    .await;
    let got = receive(&t, ordchg("EU0422", "1", "12,5", "10").as_bytes()).await;
    let (status, changed) = t
        .command(
            &t.admin,
            "edi.apply_change",
            json!({ "message_id": got["messages"][0]["id"], "accept_notes": true }),
        )
        .await;
    t.stop().await;
    let qty = changed["body"]["lines"][1]["qty"].clone();
    assert!(
        status != StatusCode::OK,
        "the older change was applied over the newer: qty now {qty}"
    );
}
