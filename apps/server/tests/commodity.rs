//! Commodity contracts: purchase and sale contracts priced flat, by basis,
//! hedge to arrive, later or with a floor; deliveries applied to them first
//! in first out with what goes past their tolerance left to a policy;
//! fixings, amendments, accruals trued up at pricing and settlement, and
//! settlement drafting the vendor or sales invoice with a deferred due
//! date; positions and the exposure a hedging module nets.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

pub(crate) struct Desk {
    pub c: String,
    pub vendor: String,
    pub customer: String,
    pub item: String,
    pub warehouse: String,
}

pub(crate) async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn refused(t: &TestApp, command: &str, input: Value) -> String {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert!(
        status == StatusCode::UNPROCESSABLE_ENTITY || status == StatusCode::CONFLICT,
        "{command}: {status} {body}"
    );
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

pub(crate) async fn account(t: &TestApp, company: &str, code: &str) -> String {
    let (status, body) = t
        .get(
            &t.admin,
            &format!("/api/entities/account?company_id={company}&code={code}"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    id(&body["items"][0])
}

pub(crate) async fn desk(t: &TestApp, code: &str) -> Desk {
    let body = ok(
        t,
        "company.setup",
        json!({ "template": "us_manufacturer", "code": code, "name": format!("{code} Inc"),
                "first_year": 2026, "years": 1 }),
    )
    .await;
    let c = body["company"]["id"].as_str().unwrap().to_owned();
    Desk {
        warehouse: t
            .create(
                "warehouse",
                json!({ "company_id": c, "code": "SILO", "name": "Bulk store" }),
            )
            .await,
        vendor: t
            .create(
                "vendor",
                json!({ "code": format!("{code}-V"), "name": "Seller" }),
            )
            .await,
        customer: t
            .create(
                "customer",
                json!({ "code": format!("{code}-C"), "name": "Buyer" }),
            )
            .await,
        item: t
            .create(
                "item",
                json!({ "code": format!("{code}-BULK"), "name": "Bulk commodity", "uom": "kg" }),
            )
            .await,
        c,
    }
}

impl Desk {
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

    /// A posted receipt of `qty` on an order of its own; its id.
    pub(crate) async fn receive(&self, t: &TestApp, qty: &str) -> String {
        let order = self
            .draft(
                t,
                "purchase_order",
                json!({ "vendor_id": self.vendor, "lines": [
                    { "item_id": self.item, "warehouse_id": self.warehouse, "qty": qty,
                      "unit_price": "1.00" }] }),
            )
            .await;
        let order = ok(t, "purchase_order.approve", json!({ "id": id(&order) })).await;
        let receipt = self
            .draft(
                t,
                "purchase_receipt",
                json!({ "purchase_order_id": order["id"], "lines": [
                    { "order_line_id": order["body"]["lines"][0]["id"], "qty": qty }] }),
            )
            .await;
        ok(t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await;
        id(&receipt)
    }

    /// A posted delivery of `qty` on a sales order of its own; its id.
    async fn deliver(&self, t: &TestApp, qty: &str) -> String {
        let sale = self
            .draft(
                t,
                "sales_order",
                json!({ "customer_id": self.customer, "lines": [
                    { "item_id": self.item, "warehouse_id": self.warehouse, "qty": qty,
                      "unit_price": "9.00" }] }),
            )
            .await;
        ok(t, "sales_order.approve", json!({ "id": id(&sale) })).await;
        let delivery = ok(t, "sales_order.deliver", json!({ "id": id(&sale) })).await;
        ok(t, "sales_delivery.post", json!({ "id": id(&delivery) })).await;
        id(&delivery)
    }

    async fn settings(&self, t: &TestApp) {
        let a = |code: &'static str| account(t, &self.c, code);
        let data = json!({
            "company_id": self.c,
            "purchase_account_id": a("5010").await,
            "purchase_accrual_account_id": a("2200").await,
            "sale_account_id": a("4010").await,
            "sale_accrual_account_id": a("1400").await,
        });
        t.create("commodity_contract_settings", data).await;
    }

    async fn contract(&self, t: &TestApp, extra: Value) -> Value {
        let mut input = json!({ "company_id": self.c, "direction": "purchase",
                                "party_id": self.vendor, "item_id": self.item,
                                "warehouse_id": self.warehouse });
        for (k, v) in extra.as_object().unwrap() {
            input[k] = v.clone();
        }
        ok(t, "commodity_contract.create", input).await
    }
}

async fn show(t: &TestApp, contract: &Value) -> Value {
    ok(t, "commodity_contract.get", json!({ "id": contract["id"] })).await
}

fn open_accrual(view: &Value) -> Option<Value> {
    view["accruals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["status"] == "open")
        .cloned()
}

#[tokio::test]
async fn a_purchase_is_applied_priced_accrued_and_settled() {
    let t = TestApp::start().await;
    let d = desk(&t, "CCA").await;
    d.settings(&t).await;

    let basis = d
        .contract(
            &t,
            json!({ "qty": "100", "delivery_from": "2026-03-01", "delivery_to": "2026-03-31",
                    "pricing_type": "basis", "basis": "-0.30", "futures_symbol": "ZX",
                    "futures_month": "2026-12", "payment_date": "2027-01-15" }),
        )
        .await;
    assert_eq!(basis["status"], "open");
    assert!(basis["number"].as_str().unwrap().starts_with("PC-2026-"));
    let flat = d
        .contract(
            &t,
            json!({ "qty": "50", "tolerance_percent": "10", "delivery_from": "2026-04-01",
                    "delivery_to": "2026-04-30", "pricing_type": "flat", "price": "4.00" }),
        )
        .await;
    assert_eq!(dec(&flat["totals"]["priced"]), 50.0);
    // A basis contract names its basis and month; its futures come later.
    let message = refused(
        &t,
        "commodity_contract.create",
        json!({ "company_id": d.c, "direction": "purchase", "party_id": d.vendor,
                "item_id": d.item, "qty": "10", "delivery_from": "2026-03-01",
                "delivery_to": "2026-03-31", "pricing_type": "basis", "basis": "-0.1",
                "futures_month": "2026-12", "futures_price": "4" }),
    )
    .await;
    assert!(message.contains("fixed later"), "{message}");

    // 120 received: the basis contract (whose window holds the day) takes
    // its 100, the flat one the rest.
    let receipt = d.receive(&t, "120").await;
    let applied = ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "purchase_receipt", "source_id": receipt }),
    )
    .await;
    assert_eq!(dec(&applied["delivered_qty"]), 120.0);
    let apps = applied["applications"].as_array().unwrap();
    assert_eq!(apps.len(), 2, "{applied}");
    assert_eq!(apps[0]["contract_id"], basis["id"]);
    assert_eq!(dec(&apps[0]["qty"]), 100.0);
    assert_eq!(dec(&apps[1]["qty"]), 20.0);
    // A delivery is counted once.
    let message = refused(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "purchase_receipt", "source_id": receipt }),
    )
    .await;
    assert!(message.contains("in full"), "{message}");

    // Not priced and no provisional price: not accrued until one is set.
    let accrued = ok(
        &t,
        "commodity_contract.accrue",
        json!({ "company_id": d.c, "as_of": "2026-03-31" }),
    )
    .await;
    let rows = accrued["rows"].as_array().unwrap();
    let of = |rows: &[Value], c: &Value| {
        rows.iter()
            .find(|r| r["contract_id"] == c["id"])
            .cloned()
            .unwrap()
    };
    assert!(
        of(rows, &basis)["outcome"]
            .as_str()
            .unwrap()
            .starts_with("skipped: no provisional price"),
        "{accrued}"
    );
    assert_eq!(of(rows, &flat)["outcome"], "posted");
    assert_eq!(dec(&of(rows, &flat)["amount"]), 80.0);

    // An amendment is kept with what it changed.
    let amended = ok(
        &t,
        "commodity_contract.amend",
        json!({ "id": basis["id"], "reason": "agreed provisional value",
                "provisional_price": "4.10" }),
    )
    .await;
    assert_eq!(amended["version"], 2);
    let changes = &amended["amendments"][0]["changes"];
    assert_eq!(
        dec(&changes["provisional_price"]["after"]),
        4.1,
        "{changes}"
    );
    assert!(changes["provisional_price"]["before"].is_null());
    refused(
        &t,
        "commodity_contract.amend",
        json!({ "id": basis["id"], "reason": "nothing", "provisional_price": "4.10" }),
    )
    .await;

    let accrued = ok(
        &t,
        "commodity_contract.accrue",
        json!({ "company_id": d.c, "as_of": "2026-03-31", "contract_id": basis["id"] }),
    )
    .await;
    assert_eq!(dec(&accrued["rows"][0]["amount"]), 410.0, "{accrued}");
    let first_je = accrued["rows"][0]["journal_entry_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let je = t
        .get(
            &t.admin,
            &format!("/api/documents/journal_entry/{first_je}"),
        )
        .await
        .1;
    assert_eq!(je["status"], "posted", "{je}");
    // Asked again, nothing changes.
    let again = ok(
        &t,
        "commodity_contract.accrue",
        json!({ "company_id": d.c, "as_of": "2026-03-31", "contract_id": basis["id"] }),
    )
    .await;
    assert_eq!(again["rows"][0]["outcome"], "unchanged");

    // A fixing of 60 at futures 4.60: 4.30 with the basis; the accrual is
    // trued up at once: 60 x 4.30 + 40 x 4.10.
    let priced = ok(
        &t,
        "commodity_contract.price",
        json!({ "id": basis["id"], "qty": "60", "futures_price": "4.60",
                "priced_on": "2026-04-02" }),
    )
    .await;
    assert_eq!(dec(&priced["pricings"][0]["price"]), 4.3);
    let accrual = open_accrual(&priced).unwrap();
    assert_eq!(dec(&accrual["amount"]), 422.0, "{priced}");
    assert_eq!(dec(&accrual["priced_qty"]), 60.0);
    let je = t
        .get(
            &t.admin,
            &format!("/api/documents/journal_entry/{first_je}"),
        )
        .await
        .1;
    assert_eq!(je["status"], "reversed", "{je}");
    // At most the quantity is priced.
    let message = refused(
        &t,
        "commodity_contract.price",
        json!({ "id": basis["id"], "qty": "50", "futures_price": "4.60" }),
    )
    .await;
    assert!(message.contains("only 40"), "{message}");

    // Settled: the vendor invoice of the 60 priced, due on the deferred
    // payment date.
    let settled = ok(
        &t,
        "commodity_contract.settle",
        json!({ "id": basis["id"], "doc_date": "2026-04-03" }),
    )
    .await;
    assert_eq!(settled["doc_type"], "vendor_invoice");
    assert_eq!(dec(&settled["qty"]), 60.0);
    assert_eq!(dec(&settled["amount"]), 258.0);
    let invoice = t
        .get(
            &t.admin,
            &format!(
                "/api/documents/vendor_invoice/{}",
                settled["document_id"].as_str().unwrap()
            ),
        )
        .await
        .1;
    assert_eq!(invoice["status"], "draft", "{invoice}");
    assert_eq!(invoice["body"]["due_date"], "2027-01-15");
    assert_eq!(invoice["body"]["vendor_id"], d.vendor.as_str());
    assert_eq!(dec(&invoice["body"]["lines"][0]["qty"]), 60.0);
    assert_eq!(dec(&invoice["body"]["lines"][0]["unit_price"]), 4.3);
    ok(
        &t,
        "vendor_invoice.post",
        json!({ "id": settled["document_id"] }),
    )
    .await;
    let due: erpcraft_kernel::NaiveDate = sqlx::query_scalar(
        "SELECT i.due_date FROM open_item i JOIN posting p ON p.id = i.posting_id
         WHERE p.document_id = $1::text::uuid",
    )
    .bind(settled["document_id"].as_str().unwrap())
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(due.to_string(), "2027-01-15");
    // What is left accrued: the 40 not priced.
    let accrual = open_accrual(&settled["contract"]).unwrap();
    assert_eq!(dec(&accrual["amount"]), 164.0);
    assert_eq!(dec(&settled["contract"]["settleable_qty"]), 0.0);
    refused(
        &t,
        "commodity_contract.settle",
        json!({ "id": basis["id"] }),
    )
    .await;

    // Past the flat contract's tolerance: refused by policy, or left
    // unapplied when asked.
    let second = d.receive(&t, "40").await;
    let message = refused(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "purchase_receipt", "source_id": second }),
    )
    .await;
    assert!(message.contains("tolerance"), "{message}");
    let applied = ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "purchase_receipt", "source_id": second,
                "leave_unapplied": true }),
    )
    .await;
    assert_eq!(dec(&applied["applications"][0]["qty"]), 35.0, "{applied}");
    assert_eq!(dec(&applied["unapplied_qty"]), 5.0);

    // Positions per item and month.
    let positions = ok(
        &t,
        "commodity_contract.positions",
        json!({ "company_id": d.c }),
    )
    .await;
    let rows = positions["rows"].as_array().unwrap();
    let march = rows.iter().find(|r| r["month"] == "2026-03").unwrap();
    assert_eq!(dec(&march["contracted"]), 100.0);
    assert_eq!(dec(&march["delivered"]), 100.0);
    assert_eq!(dec(&march["priced"]), 60.0);
    assert_eq!(dec(&march["delivered_unpriced"]), 40.0);
    assert_eq!(dec(&march["settled"]), 60.0);
    let april = rows.iter().find(|r| r["month"] == "2026-04").unwrap();
    assert_eq!(dec(&april["delivered"]), 55.0);
    assert_eq!(dec(&april["open"]), 0.0);
    // The flat contract settles all that was delivered on it at its price.
    let settled = ok(
        &t,
        "commodity_contract.settle",
        json!({ "id": flat["id"], "doc_date": "2026-04-30" }),
    )
    .await;
    assert_eq!(dec(&settled["amount"]), 220.0);
    // Taking a settled delivery off is refused.
    let app = show(&t, &flat).await["applications"][0]["id"].clone();
    refused(&t, "commodity_application.unapply", json!({ "id": app })).await;

    // The exposure: the basis contract's 40 not priced against 2026-12.
    let exposure = ok(
        &t,
        "commodity_contract.exposure",
        json!({ "company_id": d.c }),
    )
    .await;
    assert_eq!(exposure["rows"].as_array().unwrap().len(), 1, "{exposure}");
    assert_eq!(exposure["rows"][0]["futures_month"], "2026-12");
    assert_eq!(dec(&exposure["rows"][0]["net_qty"]), 40.0);
}

#[tokio::test]
async fn sales_close_short_by_policy_and_settle_to_a_sales_invoice() {
    let t = TestApp::start().await;
    let d = desk(&t, "CCB").await;
    d.settings(&t).await;
    d.receive(&t, "200").await;

    let later = d
        .contract(
            &t,
            json!({ "direction": "sale", "party_id": d.customer, "qty": "80",
                    "delivery_from": "2026-03-01", "delivery_to": "2026-03-31",
                    "pricing_type": "price_later", "provisional_price": "8" }),
        )
        .await;
    assert!(later["number"].as_str().unwrap().starts_with("SC-2026-"));
    let hta = d
        .contract(
            &t,
            json!({ "direction": "sale", "party_id": d.customer, "qty": "50",
                    "delivery_from": "2026-04-01", "delivery_to": "2026-04-30",
                    "pricing_type": "hedge_to_arrive", "futures_price": "9.00",
                    "futures_month": "2026-12" }),
        )
        .await;
    let floor = d
        .contract(
            &t,
            json!({ "qty": "10", "delivery_from": "2026-05-01", "delivery_to": "2026-05-31",
                    "pricing_type": "minimum_price", "min_price": "3.00" }),
        )
        .await;
    // A purchase contract with the customer as its party is refused.
    let message = refused(
        &t,
        "commodity_contract.create",
        json!({ "company_id": d.c, "direction": "purchase", "party_id": d.customer,
                "item_id": d.item, "qty": "1", "delivery_from": "2026-03-01",
                "delivery_to": "2026-03-01", "pricing_type": "price_later" }),
    )
    .await;
    assert!(message.contains("no such vendor"), "{message}");

    // A delivery of 60 to the chosen contract.
    let delivery = d.deliver(&t, "60").await;
    // A delivery is not applied to a purchase contract.
    refused(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "sales_delivery", "source_id": delivery,
                "contract_id": floor["id"] }),
    )
    .await;
    let applied = ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "sales_delivery", "source_id": delivery,
                "contract_id": later["id"] }),
    )
    .await;
    assert_eq!(dec(&applied["applications"][0]["qty"]), 60.0);

    // Accrued at the provisional price: sales accrued against sales.
    let accrued = ok(
        &t,
        "commodity_contract.accrue",
        json!({ "company_id": d.c, "as_of": "2026-03-31", "contract_id": later["id"] }),
    )
    .await;
    assert_eq!(dec(&accrued["rows"][0]["amount"]), 480.0);

    // Priced later, in two fixings; the minimum-price contract never below
    // its floor; the hedge to arrive by its basis.
    ok(
        &t,
        "commodity_contract.price",
        json!({ "id": later["id"], "qty": "40", "price": "9.50" }),
    )
    .await;
    let priced = ok(
        &t,
        "commodity_contract.price",
        json!({ "id": later["id"], "qty": "20", "futures_price": "9.80", "basis": "-0.20" }),
    )
    .await;
    assert_eq!(dec(&priced["pricings"][1]["price"]), 9.6);
    let floor_priced = ok(
        &t,
        "commodity_contract.price",
        json!({ "id": floor["id"], "price": "2.50" }),
    )
    .await;
    assert_eq!(dec(&floor_priced["pricings"][0]["price"]), 3.0);
    let hta_priced = ok(
        &t,
        "commodity_contract.price",
        json!({ "id": hta["id"], "qty": "50", "basis": "0.15" }),
    )
    .await;
    assert_eq!(dec(&hta_priced["pricings"][0]["price"]), 9.15);
    // Everything delivered is priced: the accrual holds it at its prices.
    let accrual = open_accrual(&priced).unwrap();
    assert_eq!(dec(&accrual["amount"]), 572.0, "{priced}");

    // Settled: a sales invoice, a line per price.
    let settled = ok(
        &t,
        "commodity_contract.settle",
        json!({ "id": later["id"], "doc_date": "2026-04-01" }),
    )
    .await;
    assert_eq!(settled["doc_type"], "sales_invoice");
    assert_eq!(dec(&settled["amount"]), 572.0);
    let invoice = t
        .get(
            &t.admin,
            &format!(
                "/api/documents/sales_invoice/{}",
                settled["document_id"].as_str().unwrap()
            ),
        )
        .await
        .1;
    assert_eq!(
        invoice["body"]["customer_id"],
        d.customer.as_str(),
        "{invoice}"
    );
    assert_eq!(invoice["body"]["lines"].as_array().unwrap().len(), 2);
    // Nothing left unsettled: the accrual is reversed and none stands.
    assert!(open_accrual(&settled["contract"]).is_none());

    // Closing short is refused unless the company allows it.
    let message = refused(
        &t,
        "commodity_contract.close",
        json!({ "id": later["id"], "reason": "buyer took less" }),
    )
    .await;
    assert!(message.contains("short"), "{message}");
    t.create(
        "policy_rule",
        json!({ "company_id": d.c, "point": "commodity_contract.close_short",
                "effect": "allow", "condition": "facts.short_percent <= 30" }),
    )
    .await;
    let closed = ok(
        &t,
        "commodity_contract.close",
        json!({ "id": later["id"], "reason": "buyer took less" }),
    )
    .await;
    assert_eq!(closed["status"], "closed");
    assert_eq!(dec(&closed["open_qty"]), 0.0);
    // A closed contract takes no more deliveries.
    let more = d.deliver(&t, "5").await;
    refused(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "sales_delivery", "source_id": more,
                "contract_id": later["id"] }),
    )
    .await;

    // A contract nothing happened on is cancelled; one priced is not.
    let spare = d
        .contract(
            &t,
            json!({ "qty": "5", "delivery_from": "2026-06-01", "delivery_to": "2026-06-30",
                    "pricing_type": "flat", "price": "1" }),
        )
        .await;
    let cancelled = ok(
        &t,
        "commodity_contract.cancel",
        json!({ "id": spare["id"], "reason": "entered twice" }),
    )
    .await;
    assert_eq!(cancelled["status"], "cancelled");
    refused(
        &t,
        "commodity_contract.cancel",
        json!({ "id": floor["id"], "reason": "no" }),
    )
    .await;

    // Not found and not allowed look alike.
    let (token, _) = t
        .user_with_rules("reader@example.com", json!(["item:read"]), None)
        .await;
    let (status, _) = t
        .command(
            &token,
            "commodity_contract.get",
            json!({ "id": later["id"] }),
        )
        .await;
    let (missing, _) = t
        .command(
            &t.admin,
            "commodity_contract.get",
            json!({ "id": uuid::Uuid::new_v4() }),
        )
        .await;
    assert_eq!(status, missing);
}

/// A scale weighing in grams, and a complete ticket of goods coming in from
/// the desk's vendor: `net` grams of `item`.
async fn ticket(t: &TestApp, d: &Desk, item: &str, gross: &str, tare: &str) -> Value {
    let scale = t
        .create(
            "scale",
            json!({ "company_id": d.c, "code": format!("S-{gross}-{item}"), "name": "Scale",
                    "capacity": "100000000", "weight_uom": "g" }),
        )
        .await;
    ok(
        t,
        "scale_ticket.record",
        json!({ "company_id": d.c, "direction": "in", "scale_id": scale, "gross": gross,
                "tare": tare, "party_id": d.vendor, "item_id": item }),
    )
    .await
}

#[tokio::test]
async fn a_ticket_and_the_receipt_it_made_are_one_delivery() {
    let t = TestApp::start().await;
    let d = desk(&t, "CCT").await;
    let contract = d
        .contract(
            &t,
            json!({ "qty": "300", "delivery_from": "2026-01-01", "delivery_to": "2026-12-31",
                    "pricing_type": "flat", "price": "4.00" }),
        )
        .await;

    // Weighed in grams, kept in kilograms: 100 000 g is applied as 100.
    let weighed = ticket(&t, &d, &d.item, "150000", "50000").await;
    let applied = ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "scale_ticket", "source_id": id(&weighed) }),
    )
    .await;
    assert_eq!(dec(&applied["delivered_qty"]), 100.0, "{applied}");
    assert_eq!(dec(&applied["applications"][0]["qty"]), 100.0);

    // The ticket then makes its receipt: applying the receipt finds the
    // ticket's goods counted already.
    let order = d
        .draft(
            &t,
            "purchase_order",
            json!({ "vendor_id": d.vendor, "lines": [
                { "item_id": d.item, "warehouse_id": d.warehouse, "qty": "100",
                  "unit_price": "4.00" }] }),
        )
        .await;
    let order = ok(&t, "purchase_order.approve", json!({ "id": id(&order) })).await;
    let receipt = ok(
        &t,
        "scale_ticket.create_receipt",
        json!({ "id": id(&weighed), "purchase_order_id": id(&order), "weight_per_unit": "1000" }),
    )
    .await;
    ok(&t, "purchase_receipt.post", json!({ "id": id(&receipt) })).await;
    let message = refused(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "purchase_receipt", "source_id": id(&receipt) }),
    )
    .await;
    assert!(message.contains("in full"), "{message}");
    let message = refused(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "scale_ticket", "source_id": id(&weighed) }),
    )
    .await;
    assert!(message.contains("in full"), "{message}");
    assert_eq!(
        dec(&show(&t, &contract).await["totals"]["delivered"]),
        100.0
    );

    // A ticket of an item kept in a unit that is not a weight is not
    // applied by its weight.
    let counted = t
        .create(
            "item",
            json!({ "code": "CCT-BAG", "name": "Bagged goods", "uom": "bag" }),
        )
        .await;
    let bags = ticket(&t, &d, &counted, "90000", "40000").await;
    let message = refused(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "scale_ticket", "source_id": id(&bags) }),
    )
    .await;
    assert!(message.contains("weighs in g"), "{message}");
}

/// Journal entries of a contract's accruals in a status.
async fn entries(t: &TestApp, number: &Value, status: &str) -> i64 {
    t.count(&format!(
        "SELECT count(*) FROM document WHERE doc_type = 'journal_entry' AND status = '{status}'
           AND memo LIKE 'Accrual of contract {}:%'",
        number.as_str().unwrap()
    ))
    .await
}

#[tokio::test]
async fn an_accrual_run_checks_every_contract_first_and_a_retry_posts_once() {
    let t = TestApp::start().await;
    let d = desk(&t, "CCR").await;
    let a = |code: &'static str| account(&t, &d.c, code);
    // Purchases accounts only: a sale contract cannot be accrued.
    let settings = t
        .create(
            "commodity_contract_settings",
            json!({ "company_id": d.c, "purchase_account_id": a("5010").await,
                    "purchase_accrual_account_id": a("2200").await }),
        )
        .await;
    let bought = d
        .contract(
            &t,
            json!({ "qty": "100", "delivery_from": "2026-03-01", "delivery_to": "2026-03-31",
                    "pricing_type": "flat", "price": "4.00" }),
        )
        .await;
    let sold = d
        .contract(
            &t,
            json!({ "direction": "sale", "party_id": d.customer, "qty": "40",
                    "delivery_from": "2026-03-01", "delivery_to": "2026-03-31",
                    "pricing_type": "flat", "price": "9.00" }),
        )
        .await;
    let receipt = d.receive(&t, "100").await;
    ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "purchase_receipt", "source_id": receipt,
                "contract_id": bought["id"] }),
    )
    .await;
    let delivery = d.deliver(&t, "40").await;
    ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "sales_delivery", "source_id": delivery,
                "contract_id": sold["id"] }),
    )
    .await;
    let message = refused(
        &t,
        "commodity_contract.accrue",
        json!({ "company_id": d.c, "as_of": "2026-03-31" }),
    )
    .await;
    assert!(message.contains("sale"), "{message}");
    // Refused before anything was posted for the purchase.
    assert_eq!(entries(&t, &bought["number"], "posted").await, 0);
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/commodity_contract_settings/{settings}"),
            json!({ "sale_account_id": a("4010").await,
                    "sale_accrual_account_id": a("1400").await }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A sale in another currency with no rate on record: the purchase's
    // entry is posted (by a call of its own), then the sale's is refused
    // and the run rolls back.
    let euro = d
        .contract(
            &t,
            json!({ "direction": "sale", "party_id": d.customer, "qty": "10",
                    "delivery_from": "2026-03-01", "delivery_to": "2026-03-31",
                    "pricing_type": "flat", "price": "9.00", "currency": "EUR" }),
        )
        .await;
    let delivery = d.deliver(&t, "10").await;
    ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "sales_delivery", "source_id": delivery,
                "contract_id": euro["id"] }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "commodity_contract.accrue",
            json!({ "company_id": d.c, "as_of": "2026-03-31" }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM commodity_accrual WHERE company_id = '{}'",
            d.c
        ))
        .await,
        0
    );
    t.create(
        "exchange_rate",
        json!({ "from_currency": "EUR", "to_currency": "USD", "rate_date": "2026-01-01",
                "rate": "1.10" }),
    )
    .await;

    // Run again by someone else and as of another day: what the first run
    // posted is not posted twice, nor is the retry refused.
    let clerk = t
        .user_with_role(
            "accruals@example.test",
            &[
                "commodity_contract:settle",
                "commodity_contract:read",
                "journal_entry:*",
                "document:*",
                "account:read",
            ],
            &d.c,
        )
        .await;
    let (status, body) = t
        .command(
            &clerk,
            "commodity_contract.accrue",
            json!({ "company_id": d.c, "as_of": "2026-04-01" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for c in [&bought, &sold, &euro] {
        assert_eq!(entries(&t, &c["number"], "posted").await, 1, "{c}");
        let view = show(&t, c).await;
        let open = open_accrual(&view).unwrap();
        let je = t
            .get(
                &t.admin,
                &format!(
                    "/api/documents/journal_entry/{}",
                    open["journal_entry_id"].as_str().unwrap()
                ),
            )
            .await
            .1;
        assert_eq!(je["status"], "posted", "{je}");
        assert_eq!(je["doc_date"], "2026-04-01", "{je}");
    }
    // The first run's entry for the purchase, dated another day, is
    // reversed.
    assert_eq!(entries(&t, &bought["number"], "reversed").await, 1);
    // And once more: nothing changes.
    let again = ok(
        &t,
        "commodity_contract.accrue",
        json!({ "company_id": d.c, "as_of": "2026-04-01" }),
    )
    .await;
    for row in again["rows"].as_array().unwrap() {
        assert_eq!(row["outcome"], "unchanged", "{again}");
    }
}

#[tokio::test]
async fn a_settlement_retried_reuses_the_invoice_an_earlier_attempt_drafted() {
    let t = TestApp::start().await;
    let d = desk(&t, "CCS").await;
    d.settings(&t).await;
    let contract = d
        .contract(
            &t,
            json!({ "qty": "100", "delivery_from": "2026-03-01", "delivery_to": "2026-03-31",
                    "pricing_type": "flat", "price": "4.00" }),
        )
        .await;
    let receipt = d.receive(&t, "100").await;
    ok(
        &t,
        "commodity_contract.apply",
        json!({ "source_type": "purchase_receipt", "source_id": receipt }),
    )
    .await;
    let first = ok(
        &t,
        "commodity_contract.settle",
        json!({ "id": contract["id"], "qty": "60", "doc_date": "2026-04-03" }),
    )
    .await;
    let invoice = first["document_id"].as_str().unwrap().to_owned();
    // As if the settlement had rolled back after its invoice was drafted:
    // the invoice (made in a transaction of its own) stays.
    sqlx::query("DELETE FROM commodity_settlement WHERE id = $1::text::uuid")
        .bind(first["id"].as_str().unwrap())
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE commodity_pricing SET settled_qty = 0 WHERE contract_id = $1::text::uuid")
        .bind(contract["id"].as_str().unwrap())
        .execute(&t.pool)
        .await
        .unwrap();
    // Retried by someone else, for another quantity and day: the draft is
    // reused, brought up to what is settled now.
    let clerk = t
        .user_with_role(
            "settlements@example.test",
            &[
                "commodity_contract:settle",
                "commodity_contract:read",
                "vendor_invoice:*",
                "document:*",
                "journal_entry:*",
                "account:read",
                "vendor:read",
            ],
            &d.c,
        )
        .await;
    let (status, retried) = t
        .command(
            &clerk,
            "commodity_contract.settle",
            json!({ "id": contract["id"], "qty": "80", "doc_date": "2026-04-04" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert_eq!(retried["document_id"], invoice.as_str());
    let drafted = t
        .get(
            &t.admin,
            &format!("/api/documents/vendor_invoice/{invoice}"),
        )
        .await
        .1;
    assert_eq!(drafted["status"], "draft", "{drafted}");
    assert_eq!(drafted["doc_date"], "2026-04-04");
    assert_eq!(dec(&drafted["body"]["lines"][0]["qty"]), 80.0);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM document WHERE doc_type = 'vendor_invoice' AND company_id = '{}'",
            d.c
        ))
        .await,
        1
    );
}

#[tokio::test]
async fn taking_a_delivery_off_keeps_what_is_priced_within_its_cap() {
    let t = TestApp::start().await;
    let d = desk(&t, "CCU").await;
    let contract = d
        .contract(
            &t,
            json!({ "qty": "100", "tolerance_percent": "50", "delivery_from": "2026-03-01",
                    "delivery_to": "2026-03-31", "pricing_type": "price_later",
                    "provisional_price": "4.00" }),
        )
        .await;
    for qty in ["100", "50"] {
        let receipt = d.receive(&t, qty).await;
        ok(
            &t,
            "commodity_contract.apply",
            json!({ "source_type": "purchase_receipt", "source_id": receipt }),
        )
        .await;
    }
    // Delivered past the quantity: all 150 priced.
    ok(
        &t,
        "commodity_contract.price",
        json!({ "id": contract["id"], "qty": "150", "price": "4.20" }),
    )
    .await;
    let view = show(&t, &contract).await;
    let last = view["applications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| dec(&a["qty"]) == 50.0)
        .cloned()
        .unwrap();
    let message = refused(
        &t,
        "commodity_application.unapply",
        json!({ "id": last["id"] }),
    )
    .await;
    assert!(message.contains("priced"), "{message}");
}
