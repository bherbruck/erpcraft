//! External keys: records known by the ids of other systems. `$external`
//! stands for a record's id anywhere in an input, `$external_key` makes a
//! create happen once however often it is sent, and a key never leaks
//! whether a record the caller may not read exists.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp};
use serde_json::{Value, json};

/// `{"$external": ...}` for a record of `resource` known to `shop` as `id`.
fn ext(resource: &str, id: &str) -> Value {
    json!({ "$external": { "system": "shop", "resource": resource, "id": id } })
}

async fn system(t: &TestApp, code: &str) {
    t.create("external_system", json!({ "code": code, "name": code }))
        .await;
}

async fn bind(t: &TestApp, token: &str, resource: &str, external_id: &str, record_id: &str) {
    let (status, body) = t
        .command(
            token,
            "external_key.bind",
            json!({ "system": "shop", "resource": resource, "external_id": external_id,
                    "record_id": record_id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn warehouse(c: &Company, code: &str, key: Option<&str>) -> Value {
    let mut data = json!({ "company_id": c.id, "code": code, "name": code });
    if let Some(key) = key {
        data["$external_key"] = json!({ "system": "shop", "id": key });
    }
    data
}

#[tokio::test]
async fn references_resolve_anywhere_in_an_input() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    system(&t, "shop").await;
    bind(&t, &t.admin, "company", "C1", &c.id).await;
    bind(&t, &t.admin, "account", "CASH", &c.cash).await;
    bind(&t, &t.admin, "account", "SALES", &c.revenue).await;

    // In a link field of an entity.
    let (status, created) = t
        .post(
            &t.admin,
            "/api/entities/warehouse",
            json!({ "company_id": ext("company", "C1"), "code": "W1", "name": "One" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["company_id"], json!(c.id));
    // The outbox and the audit log keep the input as resolved.
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM outbox_event WHERE topic = 'entity.create'
         ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        payload["input"]["data"]["company_id"],
        json!(c.id),
        "{payload}"
    );
    let audited: Value = sqlx::query_scalar(
        "SELECT input FROM audit_log WHERE command = 'entity.create' ORDER BY at DESC LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(audited["data"]["company_id"], json!(c.id), "{audited}");

    // In a line of a document's body.
    let (status, doc) = t
        .post(
            &t.admin,
            "/api/documents/journal_entry",
            json!({ "company_id": c.id, "doc_date": "2026-03-15", "body": { "lines": [
                { "account_id": ext("account", "CASH"), "debit": "10" },
                { "account_id": ext("account", "SALES"), "credit": "10" },
            ]}}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    assert_eq!(doc["body"]["lines"][0]["account_id"], json!(c.cash));

    // In a typed command's input.
    let role = t
        .create(
            "role",
            json!({ "name": "Clerks", "permissions": ["warehouse:read"] }),
        )
        .await;
    bind(&t, &t.admin, "role", "CLERK", &role).await;
    let (_, user) = t
        .command(
            &t.admin,
            "user.create",
            json!({ "email": "c@example.com", "name": "C", "password": "a long enough password" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": user["id"], "role_id": ext("role", "CLERK"), "company_id": c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A key that names nothing, a reference beside other keys, and a
    // resource that is nothing are refused at their place in the input.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/documents/journal_entry",
            json!({ "company_id": c.id, "doc_date": "2026-03-15", "body": { "lines": [
                { "account_id": ext("account", "NOPE"), "debit": "10" },
            ]}}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "body.lines.0.account_id", "{body}");
    let mut beside = ext("company", "C1");
    beside["other"] = json!(1);
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/warehouse",
            json!({ "company_id": beside, "code": "W2", "name": "Two" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "entity.get",
            json!({ "entity": "warehouse", "id": ext("nothing", "X") }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // MCP resolves the same way.
    let called = t
        .tool(
            &t.admin,
            "entity_get",
            json!({ "entity": "account", "id": ext("account", "CASH") }),
        )
        .await;
    assert_eq!(called["isError"], false, "{called}");
    assert_eq!(called["structuredContent"]["id"], json!(c.cash));
    t.stop().await;
}

#[tokio::test]
async fn a_key_the_caller_may_not_read_reads_as_none() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    system(&t, "shop").await;
    let w1 = t.create("warehouse", warehouse(&a, "W1", None)).await;
    bind(&t, &t.admin, "warehouse", "W1", &w1).await;
    let reader = t
        .user_with_role("b@example.com", &["warehouse:read"], &b.id)
        .await;

    let get = |key: &str| json!({ "entity": "warehouse", "id": ext("warehouse", key) });
    let (status, hidden) = t.command(&reader, "entity.get", get("W1")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{hidden}");
    let (status, missing) = t.command(&reader, "entity.get", get("W9")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{missing}");
    assert_eq!(
        hidden["error"]["message"]
            .as_str()
            .unwrap()
            .replace("W1", "W9"),
        missing["error"]["message"].as_str().unwrap()
    );
    // Lookup and list show nothing of it either.
    let (status, found) = t
        .command(
            &reader,
            "external_key.lookup",
            json!({ "system": "shop", "resource": "warehouse", "external_ids": ["W1"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["items"], json!([]));
    let (status, _) = t
        .command(
            &reader,
            "external_key.list",
            json!({ "resource": "warehouse", "record_id": w1 }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, keys) = t
        .command(
            &t.admin,
            "external_key.list",
            json!({ "resource": "warehouse", "record_id": w1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{keys}");
    assert_eq!(keys["items"][0]["external_id"], "W1");
    // Binding takes the right to update the record, and a key is bound once.
    let (status, body) = t
        .command(
            &reader,
            "external_key.bind",
            json!({ "system": "shop", "resource": "warehouse", "external_id": "X",
                    "record_id": w1 }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let w2 = t.create("warehouse", warehouse(&a, "W2", None)).await;
    let (status, body) = t
        .command(
            &t.admin,
            "external_key.bind",
            json!({ "system": "shop", "resource": "warehouse", "external_id": "W1",
                    "record_id": w2 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // Never changed by SQL either.
    assert!(
        sqlx::query("UPDATE external_key SET external_id = 'X'")
            .execute(&t.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM external_key")
            .execute(&t.pool)
            .await
            .is_err()
    );
    t.stop().await;
}

#[tokio::test]
async fn a_create_with_a_key_happens_once() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    system(&t, "shop").await;
    let (status, first) = t
        .post(
            &t.admin,
            "/api/entities/warehouse",
            warehouse(&c, "W1", Some("K1")),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");

    // Long after: the idempotency keys are gone, the external key is not.
    sqlx::query("DELETE FROM idempotency_key")
        .execute(&t.pool)
        .await
        .unwrap();
    let mut request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/entities/warehouse")
        .header("authorization", format!("Bearer {}", t.admin))
        .header("content-type", "application/json");
    request = request.header("idempotency-key", "another");
    let response = tower::ServiceExt::oneshot(
        t.app.clone(),
        request
            .body(axum::body::Body::from(
                warehouse(&c, "W1", Some("K1")).to_string(),
            ))
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["erpcraft-existing"], "true");
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    let again: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(again["id"], first["id"]);
    assert_eq!(
        t.count("SELECT count(*) FROM warehouse WHERE code = 'W1'")
            .await,
        1
    );
    assert_eq!(
        t.count(
            "SELECT count(*) FROM outbox_event WHERE topic = 'entity.create'
             AND payload->'input'->'data'->>'code' = 'W1'"
        )
        .await,
        1
    );

    // Over MCP the same, said in the structured content.
    let called = t
        .tool(
            &t.admin,
            "entity_create",
            json!({ "entity": "warehouse", "data": { "company_id": c.id, "code": "W1",
                    "name": "W1" }, "$external_key": { "system": "shop", "id": "K1" } }),
        )
        .await;
    assert_eq!(called["isError"], false, "{called}");
    assert_eq!(called["structuredContent"]["existing"], true, "{called}");
    assert_eq!(called["structuredContent"]["id"], first["id"]);

    // Two at once make one record.
    let (one, two) = tokio::join!(
        t.post(
            &t.admin,
            "/api/entities/warehouse",
            warehouse(&c, "W2", Some("K2"))
        ),
        t.post(
            &t.admin,
            "/api/entities/warehouse",
            warehouse(&c, "W2", Some("K2"))
        ),
    );
    let mut statuses = [one.0, two.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CREATED],
        "{one:?} {two:?}"
    );
    assert_eq!(one.1["id"], two.1["id"]);

    // A key is taken only by a create.
    let (status, body) = t
        .command(
            &t.admin,
            "entity.update",
            json!({ "entity": "warehouse", "id": first["id"], "data": { "name": "X" },
                    "$external_key": { "system": "shop", "id": "K1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn an_existing_record_the_caller_may_not_read_is_a_duplicate_without_its_id() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    system(&t, "shop").await;
    t.create("warehouse", warehouse(&c, "W1", Some("K1"))).await;
    let writer = t
        .user_with_role("w@example.com", &["warehouse:create"], &c.id)
        .await;
    let (status, body) = t
        .post(
            &writer,
            "/api/entities/warehouse",
            warehouse(&c, "W9", Some("K1")),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let text = body.to_string();
    let id = t
        .count("SELECT count(*) FROM warehouse WHERE code = 'W1'")
        .await;
    assert_eq!(id, 1);
    let w1: uuid::Uuid = sqlx::query_scalar("SELECT id FROM warehouse WHERE code = 'W1'")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert!(!text.contains(&w1.to_string()), "{text}");
    t.stop().await;
}

#[tokio::test]
async fn deleting_a_draft_frees_its_key() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    system(&t, "shop").await;
    let entry = || {
        json!({ "company_id": c.id, "doc_date": "2026-03-15",
        "$external_key": { "system": "shop", "id": "JE-1" },
        "body": { "lines": [
            { "account_id": c.cash, "debit": "5" },
            { "account_id": c.revenue, "credit": "5" },
        ]}})
    };
    let (status, first) = t
        .post(&t.admin, "/api/documents/journal_entry", entry())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, same) = t
        .post(&t.admin, "/api/documents/journal_entry", entry())
        .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["id"], first["id"]);

    let (status, body) = t
        .command(
            &t.admin,
            "document.delete",
            json!({ "doc_type": "journal_entry", "id": first["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(t.count("SELECT count(*) FROM external_key").await, 0);
    let (status, second) = t
        .post(&t.admin, "/api/documents/journal_entry", entry())
        .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_ne!(second["id"], first["id"]);

    // An entity's keys go with it too.
    let w = t.create("warehouse", warehouse(&c, "W1", Some("K1"))).await;
    let (status, body) = t
        .send(
            "DELETE",
            &format!("/api/entities/warehouse/{w}"),
            Some(&t.admin),
            None,
            &[],
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(
        t.count("SELECT count(*) FROM external_key WHERE resource = 'warehouse'")
            .await,
        0
    );
    t.stop().await;
}

/// A service principal, its token, and its id.
async fn principal(t: &TestApp, code: &str, permissions: Value) -> (String, String) {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": code, "name": code }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": format!("role {code}"), "permissions": permissions }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": id, "role_id": role, "company_id": null }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": id, "name": "t", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (body["token"].as_str().unwrap().to_owned(), id)
}

#[tokio::test]
async fn principals_bind_keys_only_in_their_systems_and_approved_creates_bind() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    system(&t, "shop").await;
    system(&t, "other").await;
    let (token, id) = principal(&t, "shop", json!(["warehouse:*"])).await;
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": id, "key_systems": ["shop"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut other = warehouse(&c, "W1", None);
    other["$external_key"] = json!({ "system": "other", "id": "K1" });
    let (status, body) = t.post(&token, "/api/entities/warehouse", other).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Its writes wait for a person; the approved run binds the key.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": null, "point": "service.command", "effect": "approve",
                    "priority": 1, "condition": null,
                    "approver_permission": "warehouse:approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let approver = t
        .user_with_role("approver@example.com", &["warehouse:approve"], &c.id)
        .await;
    let (status, pending) = t
        .post(
            &token,
            "/api/entities/warehouse",
            warehouse(&c, "W1", Some("K1")),
        )
        .await;
    // A REST create that waits for approval says so.
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    assert_eq!(t.count("SELECT count(*) FROM external_key").await, 0);
    let (status, done) = t
        .command(
            &approver,
            "approval.approve",
            json!({ "id": pending["approval_request"]["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["status"], "executed", "{done}");
    let (status, found) = t
        .command(
            &token,
            "external_key.lookup",
            json!({ "system": "shop", "resource": "warehouse", "external_ids": ["K1", "K2"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!(found["items"].as_array().unwrap().len(), 1, "{found}");
    assert_eq!(found["items"][0]["record_id"], done["result"]["id"]);
    t.stop().await;
}
