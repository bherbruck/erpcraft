//! Regressions for defects an independent review found in service
//! principals, external keys, approvals and the scheduler.

use crate::common;

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::scheduler;
use serde_json::{Value, json};

/// A service principal made by the administrator, owned by `owner`.
async fn principal(t: &TestApp, code: &str, owner: Option<&str>) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": code, "name": code, "owner_id": owner }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

async fn grant(t: &TestApp, user_id: &str, permissions: Value) {
    let role = t
        .create(
            "role",
            json!({ "name": format!("role {}", uuid::Uuid::new_v4()), "permissions": permissions }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": user_id, "role_id": role, "company_id": null }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn token_of(t: &TestApp, user_id: &str) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": user_id, "name": "t", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_scoped_token_schedules_nothing_beyond_its_scopes() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (status, body) = t
        .command(
            &t.admin,
            "auth.create_token",
            json!({ "name": "scheduler", "scopes": ["schedule:*"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let scoped = body["token"].as_str().unwrap().to_owned();
    let admin_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'admin@example.com'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    let make = json!({ "entity": "warehouse",
                       "data": { "company_id": c.id, "code": "W1", "name": "W1" } });
    let (status, body) = t
        .command(
            &scoped,
            "schedule.create",
            json!({ "code": "make.w1", "command": "entity.create", "input": make,
                    "cron": "0 * * * *", "run_as": admin_id, "active": true }),
        )
        .await;
    if status == StatusCode::OK {
        // Kept, its runs are capped by the token's scopes.
        let id = uuid::Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
        sqlx::query(
            "UPDATE scheduled_command SET next_run_at = now() - interval '1 hour' WHERE id = $1",
        )
        .bind(id)
        .execute(&t.pool)
        .await
        .unwrap();
        assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
        assert_eq!(
            t.count("SELECT count(*) FROM warehouse WHERE code = 'W1'")
                .await,
            0,
            "the run had more rights than the token that set it up"
        );
        let outcome: String =
            sqlx::query_scalar("SELECT outcome FROM schedule_run WHERE schedule_id = $1")
                .bind(id)
                .fetch_one(&t.pool)
                .await
                .unwrap();
        assert_ne!(outcome, "succeeded");
    } else {
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    // A schedule the administrator set up with full rights is not set off
    // by the scoped token.
    let (status, body) = t
        .command(
            &t.admin,
            "schedule.create",
            json!({ "code": "make.w2", "command": "entity.create",
                    "input": { "entity": "warehouse",
                               "data": { "company_id": c.id, "code": "W2", "name": "W2" } },
                    "cron": "0 3 * * *", "run_as": admin_id, "active": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(&scoped, "schedule.run_now", json!({ "id": body["id"] }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_command_whose_output_is_redacted_is_not_scheduled() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let admin_id: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM app_user WHERE email = 'admin@example.com'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    let (status, body) = t
        .command(
            &t.admin,
            "schedule.create",
            json!({ "code": "export.gl", "command": "gl.export",
                    "input": { "company_id": c.id, "from": "2026-01-01", "to": "2026-12-31" },
                    "cron": "0 3 * * *", "run_as": admin_id, "active": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("idempotency"), "{body}");
    t.stop().await;
}

#[tokio::test]
async fn an_owner_neither_widens_key_systems_nor_gives_attributes() {
    let t = TestApp::start().await;
    let (owner, owner_id) = t
        .user_with_rules(
            "owner@example.com",
            json!(["user:create", "user:read", "client_policy:update"]),
            None,
        )
        .await;
    // Attributes at creation are an administrator's to give.
    let (status, body) = t
        .command(
            &owner,
            "service_principal.create",
            json!({ "code": "shop", "name": "Shop", "attributes": { "sites": ["S1"] } }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &owner,
            "service_principal.create",
            json!({ "code": "shop", "name": "Shop" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shop = body["id"].as_str().unwrap().to_owned();
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": "crm", "name": "CRM", "owner_id": owner_id,
                    "attributes": { "sites": ["S1"] } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // No key systems is none: naming one widens the policy.
    let (status, body) = t
        .command(
            &owner,
            "service_principal.set_policy",
            json!({ "user_id": shop, "key_systems": ["shop"] }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": shop, "key_systems": ["shop"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &owner,
            "service_principal.set_policy",
            json!({ "user_id": shop, "key_systems": ["shop", "erp"] }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &owner,
            "service_principal.set_policy",
            json!({ "user_id": shop, "key_systems": [] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn an_owner_does_not_decide_their_principals_requests() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (owner, owner_id) = t
        .user_with_rules(
            "owner@example.com",
            json!(["warehouse:approve", "approval:delegate"]),
            Some(&c.id),
        )
        .await;
    let (deputy, deputy_id) = t
        .user_with_rules("deputy@example.com", json!(["warehouse:read"]), Some(&c.id))
        .await;
    let other = t
        .user_with_role("other@example.com", &["warehouse:approve"], &c.id)
        .await;
    let shop = principal(&t, "shop", Some(&owner_id)).await;
    grant(&t, &shop, json!(["warehouse:*"])).await;
    let token = token_of(&t, &shop).await;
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
    let (status, pending) = t
        .command(
            &token,
            "entity.create",
            json!({ "entity": "warehouse",
                    "data": { "company_id": c.id, "code": "W1", "name": "W1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    let id = pending["approval_request"]["id"].clone();

    let (status, body) = t
        .command(&owner, "approval.approve", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Nor through someone standing in for them.
    let (status, body) = t
        .command(
            &owner,
            "approval.delegate",
            json!({ "delegate_id": deputy_id, "ends_on": "2099-12-31" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(&deputy, "approval.approve", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(&other, "approval.approve", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "executed", "{body}");
    t.stop().await;
}

#[tokio::test]
async fn keys_in_use_are_refused_in_words_that_tell_nothing() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    t.create("external_system", json!({ "code": "shop", "name": "Shop" }))
        .await;
    let w1 = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "W1", "name": "W1",
                    "$external_key": { "system": "shop", "id": "K1" } }),
        )
        .await;
    let writer = t
        .user_with_role(
            "w@example.com",
            &["warehouse:create", "warehouse:update"],
            &c.id,
        )
        .await;
    let (status, created) = t
        .post(
            &writer,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W2", "name": "W2",
                    "$external_key": { "system": "shop", "id": "K1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{created}");
    let text = created.to_string();
    assert!(
        !text.contains("external") && !text.contains("K1") && !text.contains(&w1),
        "{text}"
    );
    // Binding a key in use, the same words.
    let (status, w2) = t
        .post(
            &writer,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W2", "name": "W2" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{w2}");
    let (status, bound) = t
        .command(
            &writer,
            "external_key.bind",
            json!({ "system": "shop", "resource": "warehouse", "external_id": "K1",
                    "record_id": w2["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{bound}");
    assert_eq!(bound["error"]["message"], created["error"]["message"]);
    t.stop().await;
}

#[tokio::test]
async fn a_principal_without_a_policy_binds_keys_in_no_system() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    t.create("external_system", json!({ "code": "shop", "name": "Shop" }))
        .await;
    let shop = principal(&t, "shop", None).await;
    grant(&t, &shop, json!(["warehouse:*"])).await;
    let token = token_of(&t, &shop).await;
    let (status, body) = t
        .post(
            &token,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W1", "name": "W1",
                    "$external_key": { "system": "shop", "id": "K1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // A person with no policy is not held.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W1", "name": "W1",
                    "$external_key": { "system": "shop", "id": "K1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    t.stop().await;
}
