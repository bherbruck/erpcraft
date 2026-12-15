//! `POST /api/batch`: commands run one after the other, each in its own
//! transaction, with what became of each in order.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp};
use serde_json::{Value, json};

fn warehouse(c: &Company, code: &str) -> Value {
    json!({ "command": "entity.create",
            "input": { "entity": "warehouse", "data": { "company_id": c.id, "code": code, "name": code } } })
}

async fn batch(
    t: &TestApp,
    token: &str,
    body: Value,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    t.send("POST", "/api/batch", Some(token), Some(body), headers)
        .await
}

#[tokio::test]
async fn items_run_in_order_each_on_its_own() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (status, body) = batch(
        &t,
        &t.admin,
        json!({ "items": [
            warehouse(&c, "W1"),
            warehouse(&c, "W1"),
            { "command": "no.such_command", "input": {} },
            warehouse(&c, "W2"),
        ]}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    for (index, item) in items.iter().enumerate() {
        assert_eq!(item["index"], index);
    }
    assert_eq!(items[0]["ok"], true);
    assert_eq!(items[0]["status"], 200);
    assert_eq!(items[0]["output"]["code"], "W1");
    // The second W1 fails; nothing it did stays, and the first stays.
    assert_eq!(items[1]["ok"], false);
    assert_eq!(items[1]["status"], 409, "{}", items[1]);
    assert!(items[1]["error"]["message"].is_string());
    assert_eq!(items[2]["status"], 404, "{}", items[2]);
    assert_eq!(items[3]["ok"], true);
    assert_eq!(
        (body["succeeded"].clone(), body["failed"].clone()),
        (json!(2), json!(2))
    );
    assert_eq!(t.count("SELECT count(*) FROM warehouse").await, 2);
    // Each item is on record as its place in the batch.
    let origins: Vec<String> = sqlx::query_scalar(
        "SELECT origin FROM audit_log WHERE command = 'entity.create' AND input->>'entity' = 'warehouse'
         ORDER BY at",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(origins, ["batch:0", "batch:1", "batch:3"]);

    // Stop on error: what follows a failure does not run.
    let (status, body) = batch(
        &t,
        &t.admin,
        json!({ "stop_on_error": true, "items": [
            warehouse(&c, "W3"),
            warehouse(&c, "W3"),
            warehouse(&c, "W4"),
        ]}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"][0]["ok"], true);
    assert_eq!(body["items"][1]["ok"], false);
    assert_eq!(body["items"][2]["skipped"], true);
    assert_eq!(body["skipped"], 1);
    assert_eq!(
        t.count("SELECT count(*) FROM warehouse WHERE code = 'W4'")
            .await,
        0
    );
    t.stop().await;
}

#[tokio::test]
async fn an_item_names_what_an_earlier_item_created() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    t.create("external_system", json!({ "code": "shop", "name": "Shop" }))
        .await;
    let mut first = warehouse(&c, "W1");
    first["input"]["$external_key"] = json!({ "system": "shop", "id": "WH-1" });
    let (status, body) = batch(
        &t,
        &t.admin,
        json!({ "items": [
            first,
            { "command": "entity.update",
              "input": { "entity": "warehouse",
                         "id": { "$external": { "system": "shop", "resource": "warehouse", "id": "WH-1" } },
                         "data": { "name": "Renamed" } } },
        ]}),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"][1]["ok"], true, "{body}");
    assert_eq!(body["items"][1]["output"]["name"], "Renamed");
    assert_eq!(
        body["items"][1]["output"]["id"],
        body["items"][0]["output"]["id"]
    );
    t.stop().await;
}

#[tokio::test]
async fn a_batch_sent_again_with_its_key_runs_nothing_twice() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let mut own = warehouse(&c, "W2");
    own["idempotency_key"] = json!("own-key");
    let body = json!({ "items": [warehouse(&c, "W1"), own] });
    let (status, first) = batch(&t, &t.admin, body.clone(), &[("idempotency-key", "load-7")]).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, again) = batch(&t, &t.admin, body, &[("idempotency-key", "load-7")]).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    for index in 0..2 {
        assert_eq!(again["items"][index]["ok"], true, "{again}");
        assert_eq!(again["items"][index]["replayed"], true, "{again}");
        assert_eq!(
            again["items"][index]["output"]["id"],
            first["items"][index]["output"]["id"]
        );
    }
    assert_eq!(t.count("SELECT count(*) FROM warehouse").await, 2);
    let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM idempotency_key ORDER BY key")
        .fetch_all(&t.pool)
        .await
        .unwrap();
    assert!(keys.iter().any(|k| k == "load-7#0"), "{keys:?}");
    assert!(keys.iter().any(|k| k == "own-key"), "{keys:?}");
    t.stop().await;
}

#[tokio::test]
async fn a_batch_costs_one_request_per_item_and_is_bounded() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    // A client of 5 requests a minute.
    let (_, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": "loader", "name": "Loader" }),
        )
        .await;
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": "Loaders", "permissions": ["warehouse:*"] }),
        )
        .await;
    t.command(
        &t.admin,
        "user.assign_role",
        json!({ "user_id": id, "role_id": role, "company_id": null }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": id, "requests_per_minute": 5, "burst": 5 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": id, "name": "t", "expires_in_days": 30 }),
        )
        .await;
    let token = body["token"].as_str().unwrap().to_owned();
    let items: Vec<Value> = (0..4).map(|i| warehouse(&c, &format!("W{i}"))).collect();
    let (status, body) = batch(&t, &token, json!({ "items": items }), &[]).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["succeeded"], 4, "{body}");
    // Four of five are spent: a batch of two waits.
    let items: Vec<Value> = (4..6).map(|i| warehouse(&c, &format!("W{i}"))).collect();
    let (status, body) = batch(&t, &token, json!({ "items": items }), &[]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(t.count("SELECT count(*) FROM warehouse").await, 4);

    // At most 500 items, and 8 MiB.
    let items: Vec<Value> = (0..501)
        .map(|_| json!({ "command": "meta.describe" }))
        .collect();
    let (status, body) = batch(&t, &t.admin, json!({ "items": items }), &[]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    let big = "x".repeat(9 * 1024 * 1024);
    let (status, _) = batch(
        &t,
        &t.admin,
        json!({ "items": [{ "command": "meta.describe", "input": { "memo": big } }] }),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    // One item no larger than its command takes alone.
    let big = "x".repeat(3 * 1024 * 1024);
    let mut item = warehouse(&c, "BIG");
    item["input"]["data"]["name"] = json!(big);
    let (status, body) = batch(&t, &t.admin, json!({ "items": [item] }), &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"][0]["status"], 422);
    // Unreadable.
    let (status, _) = batch(&t, &t.admin, json!({ "items": [{ "nope": 1 }] }), &[]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    t.stop().await;
}
