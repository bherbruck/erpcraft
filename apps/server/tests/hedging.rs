//! Hedging: futures and options contracts, quotes recorded by a price service with
//! durable keys, trades, the net position with the physical exposure of
//! contracts whose futures price is open, and a mark to market at a
//! period's end posted and reversed through the general ledger.

use crate::commodity::{account, desk, ok};
use crate::common;

use axum::http::StatusCode;
use common::{TestApp, dec, id};
use serde_json::{Value, json};

/// A price service: a service principal that may only record quotes.
async fn price_service(t: &TestApp, company: &str) -> String {
    let body = ok(
        t,
        "service_principal.create",
        json!({ "code": "quotes", "name": "Quote service" }),
    )
    .await;
    let service = id(&body);
    let role = t
        .create(
            "role",
            json!({ "name": "quote service", "permissions": ["futures_quote:record"] }),
        )
        .await;
    ok(
        t,
        "user.assign_role",
        json!({ "user_id": service, "role_id": role, "company_id": company }),
    )
    .await;
    ok(
        t,
        "service_principal.set_policy",
        json!({ "user_id": service, "allowed_commands": ["futures_quote.record"] }),
    )
    .await;
    let body = ok(
        t,
        "service_principal.issue_token",
        json!({ "user_id": service, "name": "t", "expires_in_days": 30 }),
    )
    .await;
    body["token"].as_str().unwrap().to_owned()
}

async fn net_row(t: &TestApp, company: &str, month: &str) -> Value {
    let positions = ok(
        t,
        "hedging.positions",
        json!({ "company_id": company, "as_of": "2026-03-31" }),
    )
    .await;
    assert_eq!(positions["physical_known"], true, "{positions}");
    positions["net"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["month"] == month)
        .cloned()
        .unwrap_or_else(|| panic!("{positions}"))
}

#[tokio::test]
async fn quotes_trades_positions_and_a_mark_to_market() {
    let t = TestApp::start().await;
    let d = desk(&t, "HDG").await;
    t.create(
        "hedging_settings",
        json!({ "company_id": d.c, "derivative_account_id": account(&t, &d.c, "1400").await,
                "gain_loss_account_id": account(&t, &d.c, "4900").await }),
    )
    .await;
    let future = t
        .create(
            "futures_contract",
            json!({ "company_id": d.c, "symbol": "ZX", "month": "2026-12", "unit_size": "100",
                    "uom": "kg", "currency": "USD", "item_id": d.item }),
        )
        .await;
    let call = t
        .create(
            "futures_contract",
            json!({ "company_id": d.c, "symbol": "ZX", "month": "2026-12", "kind": "option",
                    "option_type": "call", "strike": "4.50", "unit_size": "100",
                    "currency": "USD" }),
        )
        .await;
    // An option names its type and strike.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/futures_contract",
            json!({ "company_id": d.c, "symbol": "ZX", "month": "2026-12", "kind": "option",
                    "unit_size": "100", "currency": "USD" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // The price service records quotes; sending one again changes nothing, another
    // price revises it, and an unknown contract is rejected.
    let token = price_service(&t, &d.c).await;
    let quotes = |price: &str| {
        json!({ "company_id": d.c, "source": "exchange", "quotes": [
            { "symbol": "ZX", "month": "2026-12", "quote_date": "2026-03-31", "price": price,
              "source_key": "ZX-2026-12-20260331" },
            { "symbol": "ZX", "month": "2026-12", "option_type": "call", "strike": "4.5",
              "quote_date": "2026-03-31", "price": "0.05", "source_key": "ZXC450-20260331" },
            { "symbol": "QQ", "month": "2026-12", "quote_date": "2026-03-31", "price": "1",
              "source_key": "QQ-20260331" },
        ] })
    };
    let (status, body) = t
        .command(&token, "futures_quote.record", quotes("4.40"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["recorded"], 2, "{body}");
    assert_eq!(body["rejected"][0]["index"], 2);
    let (_, body) = t
        .command(&token, "futures_quote.record", quotes("4.40"))
        .await;
    assert_eq!(body["unchanged"], 2, "{body}");
    let (_, body) = t
        .command(&token, "futures_quote.record", quotes("4.45"))
        .await;
    assert_eq!(body["revised"], 1, "{body}");
    assert_eq!(body["unchanged"], 1, "{body}");
    // The price service records quotes and nothing else.
    let (status, _) = t
        .command(
            &token,
            "hedge_trade.record",
            json!({ "company_id": d.c, "futures_contract_id": future, "side": "buy",
                    "lots": "1", "price": "1", "trade_date": "2026-03-10" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Two lots sold at 4.60, recorded twice by their reference; a call
    // bought at a premium of 0.10.
    let trade = json!({ "company_id": d.c, "futures_contract_id": future, "side": "sell",
                        "lots": "2", "price": "4.60", "trade_date": "2026-03-10",
                        "broker_id": d.vendor, "account_ref": "ACC-1", "external_ref": "T1" });
    let first = ok(&t, "hedge_trade.record", trade.clone()).await;
    let again = ok(&t, "hedge_trade.record", trade).await;
    assert_eq!(first["id"], again["id"]);
    ok(
        &t,
        "hedge_trade.record",
        json!({ "company_id": d.c, "futures_contract_id": call, "side": "buy", "lots": "1",
                "price": "0.10", "trade_date": "2026-03-12" }),
    )
    .await;

    // The physical side: a basis contract of 1000 priced against ZX
    // 2026-12, bought and open.
    ok(
        &t,
        "commodity_contract.create",
        json!({ "company_id": d.c, "direction": "purchase", "party_id": d.vendor,
                "item_id": d.item, "qty": "1000", "delivery_from": "2026-03-01",
                "delivery_to": "2026-05-31", "pricing_type": "basis", "basis": "-0.25",
                "futures_symbol": "ZX", "futures_month": "2026-12" }),
    )
    .await;
    let row = net_row(&t, &d.c, "2026-12").await;
    assert_eq!(dec(&row["futures_qty"]), -200.0, "{row}");
    assert_eq!(dec(&row["options_qty"]), 100.0);
    assert_eq!(dec(&row["physical_qty"]), 1000.0);
    assert_eq!(dec(&row["net_qty"]), 800.0);

    // Marked at the quotes: the futures gained 2 x 100 x 0.15, the call
    // lost 100 x 0.05.
    let mark = ok(
        &t,
        "hedge_mark.post",
        json!({ "company_id": d.c, "period_end": "2026-03-31" }),
    )
    .await;
    assert_eq!(dec(&mark["journals"][0]["amount"]), 25.0, "{mark}");
    let je = mark["journals"][0]["journal_entry_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let entry = t
        .get(&t.admin, &format!("/api/documents/journal_entry/{je}"))
        .await
        .1;
    assert_eq!(entry["status"], "posted", "{entry}");
    assert_eq!(
        entry["body"]["lines"][0]["account_id"],
        account(&t, &d.c, "1400").await.as_str()
    );
    assert_eq!(dec(&entry["body"]["lines"][0]["debit"]), 25.0);
    // One mark stands at a time.
    let (status, body) = t
        .command(
            &t.admin,
            "hedge_mark.post",
            json!({ "company_id": d.c, "period_end": "2026-04-30" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let reversed = ok(&t, "hedge_mark.reverse", json!({ "id": mark["id"] })).await;
    assert_eq!(reversed["status"], "reversed");
    let entry = t
        .get(&t.admin, &format!("/api/documents/journal_entry/{je}"))
        .await
        .1;
    assert_eq!(entry["status"], "reversed", "{entry}");

    // A contract traded without a quote is not marked.
    let march = t
        .create(
            "futures_contract",
            json!({ "company_id": d.c, "symbol": "ZX", "month": "2027-03", "unit_size": "100",
                    "currency": "USD" }),
        )
        .await;
    ok(
        &t,
        "hedge_trade.record",
        json!({ "company_id": d.c, "futures_contract_id": march, "side": "buy", "lots": "1",
                "price": "4.70", "trade_date": "2026-04-02" }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "hedge_mark.post",
            json!({ "company_id": d.c, "period_end": "2026-04-30" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("ZX 2027-03"),
        "{body}"
    );
}

#[tokio::test]
async fn a_source_does_not_overwrite_another_sources_quote() {
    let t = TestApp::start().await;
    let d = desk(&t, "HDQ").await;
    t.create(
        "futures_contract",
        json!({ "company_id": d.c, "symbol": "ZQ", "month": "2026-12", "unit_size": "100",
                "currency": "USD" }),
    )
    .await;
    let quote = |source: &str, price: &str, key: &str| {
        json!({ "company_id": d.c, "source": source, "quotes": [
            { "symbol": "ZQ", "month": "2026-12", "quote_date": "2026-03-31", "price": price,
              "source_key": key }] })
    };
    let body = ok(&t, "futures_quote.record", quote("exchange", "4.40", "E-1")).await;
    assert_eq!(body["recorded"], 1, "{body}");
    // Another source's price for the day is rejected; the same price is no
    // change.
    let body = ok(
        &t,
        "futures_quote.record",
        quote("data_vendor", "4.10", "V-1"),
    )
    .await;
    assert_eq!(body["rejected"][0]["index"], 0, "{body}");
    assert!(
        body["rejected"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("exchange"),
        "{body}"
    );
    let body = ok(
        &t,
        "futures_quote.record",
        quote("data_vendor", "4.40", "V-1"),
    )
    .await;
    assert_eq!(body["unchanged"], 1, "{body}");
    // The source holding the day revises it.
    let body = ok(&t, "futures_quote.record", quote("exchange", "4.45", "E-1")).await;
    assert_eq!(body["revised"], 1, "{body}");
    let price: String = sqlx::query_scalar(
        "SELECT price::text FROM futures_quote WHERE company_id = $1::text::uuid",
    )
    .bind(&d.c)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(price.parse::<f64>().unwrap(), 4.45);
}

#[tokio::test]
async fn a_mark_checks_every_currency_first_and_a_retry_posts_each_once() {
    let t = TestApp::start().await;
    let d = desk(&t, "HDM").await;
    t.create(
        "hedging_settings",
        json!({ "company_id": d.c, "derivative_account_id": account(&t, &d.c, "1400").await,
                "gain_loss_account_id": account(&t, &d.c, "4900").await }),
    )
    .await;
    for (symbol, currency) in [("ZD", "USD"), ("ZE", "EUR")] {
        let future = t
            .create(
                "futures_contract",
                json!({ "company_id": d.c, "symbol": symbol, "month": "2026-12",
                        "unit_size": "100", "currency": currency }),
            )
            .await;
        ok(
            &t,
            "hedge_trade.record",
            json!({ "company_id": d.c, "futures_contract_id": future, "side": "buy",
                    "lots": "1", "price": "4.00", "trade_date": "2026-03-10" }),
        )
        .await;
        ok(
            &t,
            "futures_quote.record",
            json!({ "company_id": d.c, "source": "exchange", "quotes": [
                { "symbol": symbol, "month": "2026-12", "quote_date": "2026-03-31",
                  "price": "4.50", "source_key": format!("{symbol}-0331") }] }),
        )
        .await;
    }
    let marks = |status: &'static str| {
        let sql = format!(
            "SELECT count(*) FROM document WHERE doc_type = 'journal_entry'
               AND company_id = '{}' AND status = '{status}'
               AND memo LIKE 'Mark to market of hedges%'",
            d.c
        );
        let t = &t;
        async move { t.count(&sql).await }
    };
    // No rate for the second currency: refused before the first is posted.
    let (status, body) = t
        .command(
            &t.admin,
            "hedge_mark.post",
            json!({ "company_id": d.c, "period_end": "2026-03-31" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]["message"].as_str().unwrap().contains("EUR"),
        "{body}"
    );
    assert_eq!(marks("posted").await, 0);
    t.create(
        "exchange_rate",
        json!({ "from_currency": "EUR", "to_currency": "USD", "rate_date": "2026-01-01",
                "rate": "1.10" }),
    )
    .await;
    let first = ok(
        &t,
        "hedge_mark.post",
        json!({ "company_id": d.c, "period_end": "2026-03-31" }),
    )
    .await;
    let ids = |mark: &Value| -> Vec<String> {
        mark["journals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|j| j["journal_entry_id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids(&first).len(), 2, "{first}");
    // As if the mark had rolled back after its entries were posted (each in
    // a transaction of its own): a retry with the same reuses them.
    let forget = || async {
        sqlx::query("DELETE FROM hedge_mark WHERE company_id = $1::text::uuid")
            .bind(&d.c)
            .execute(&t.pool)
            .await
            .unwrap();
    };
    forget().await;
    let again = ok(
        &t,
        "hedge_mark.post",
        json!({ "company_id": d.c, "period_end": "2026-03-31" }),
    )
    .await;
    assert_eq!(ids(&again), ids(&first));
    assert_eq!(marks("posted").await, 2);
    // And by someone else, for another day: the earlier entries are
    // reversed, each currency posted once.
    forget().await;
    let clerk = t
        .user_with_role(
            "marks@example.test",
            &[
                "hedge_mark:post",
                "hedge_trade:read",
                "journal_entry:*",
                "document:*",
                "account:read",
                "exchange_rate:read",
            ],
            &d.c,
        )
        .await;
    let (status, later) = t
        .command(
            &clerk,
            "hedge_mark.post",
            json!({ "company_id": d.c, "period_end": "2026-04-30" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{later}");
    assert_eq!(marks("posted").await, 2);
    assert_eq!(marks("reversed").await, 2);
    for je in ids(&first) {
        assert!(!ids(&later).contains(&je));
    }
}
