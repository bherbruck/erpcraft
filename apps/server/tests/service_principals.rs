//! Service principals: users that are programs. They hold roles like any
//! user, sign in only with tokens their owner issues, are never
//! administrators, stop working with their owner, and are capped by their
//! client policy however a command reaches them, an approved run included.

use crate::common;

use axum::http::StatusCode;
use common::TestApp;
use serde_json::{Value, json};

/// Create a service principal as `token`; returns its user id.
async fn principal(t: &TestApp, token: &str, code: &str, owner: Option<&str>) -> String {
    let (status, body) = t
        .command(
            token,
            "service_principal.create",
            json!({ "code": code, "name": "Shop", "owner_id": owner }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["email"], format!("{code}@service.invalid"));
    body["id"].as_str().unwrap().to_owned()
}

/// Issue a token for a principal as `token`; returns the token and its id.
async fn issue(t: &TestApp, token: &str, user_id: &str) -> (String, String) {
    let (status, body) = t
        .command(
            token,
            "service_principal.issue_token",
            json!({ "user_id": user_id, "name": "shop", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (
        body["token"].as_str().unwrap().to_owned(),
        body["id"].as_str().unwrap().to_owned(),
    )
}

async fn user_id_of(t: &TestApp, email: &str) -> String {
    sqlx::query_scalar::<_, uuid::Uuid>("SELECT id FROM app_user WHERE email = $1")
        .bind(email)
        .fetch_one(&t.pool)
        .await
        .unwrap()
        .to_string()
}

/// Give a user a role for all companies, as the administrator.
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

async fn set_policy(t: &TestApp, token: &str, policy: Value) -> (StatusCode, Value) {
    t.command(token, "service_principal.set_policy", policy)
        .await
}

#[tokio::test]
async fn owners_create_principals_that_are_never_administrators() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let owner = t
        .user_with_role("owner@example.com", &["user:create", "user:read"], &c.id)
        .await;
    // user:create for one company is not enough: the directory is global.
    let (status, body) = t
        .command(
            &owner,
            "service_principal.create",
            json!({ "code": "shop.orders", "name": "Shop" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (owner, owner_id) = t
        .user_with_rules(
            "owner2@example.com",
            json!(["user:create", "user:read", "client_policy:update"]),
            None,
        )
        .await;
    let shop = principal(&t, &owner, "shop.orders", None).await;
    let (status, got) = t
        .command(&owner, "service_principal.get", json!({ "id": shop }))
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert_eq!(got["owner_id"], json!(owner_id));
    assert_eq!(got["policy"], Value::Null);
    let (_, user) = t.command(&t.admin, "user.get", json!({ "id": shop })).await;
    assert_eq!(user["kind"], "service");
    assert_eq!(user["code"], "shop.orders");

    // Only an administrator names another owner.
    let admin_id = user_id_of(&t, "admin@example.com").await;
    let (status, body) = t
        .command(
            &owner,
            "service_principal.create",
            json!({ "code": "other", "name": "Other", "owner_id": admin_id }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // A principal does not own a principal.
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": "nested", "name": "Nested", "owner_id": shop }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Codes are checked and unique.
    for code in ["Shop", "x", "1shop"] {
        let (status, body) = t
            .command(
                &owner,
                "service_principal.create",
                json!({ "code": code, "name": "Bad" }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{code}: {body}");
    }
    let (status, body) = t
        .command(
            &owner,
            "service_principal.create",
            json!({ "code": "shop.orders", "name": "Again" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Never an administrator, by command or by SQL.
    let (status, body) = t
        .command(
            &t.admin,
            "user.update",
            json!({ "id": shop, "is_admin": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        sqlx::query("UPDATE app_user SET is_admin = true WHERE code = 'shop.orders'")
            .execute(&t.pool)
            .await
            .is_err()
    );
    let (status, list) = t.command(&owner, "service_principal.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 1);
    t.stop().await;
}

#[tokio::test]
async fn a_principal_signs_in_only_with_tokens_its_owner_issues() {
    let t = TestApp::start().await;
    let shop = principal(&t, &t.admin, "shop", None).await;

    // No password, by any way in.
    let mut conn = t.pool.acquire().await.unwrap();
    let shop_id: uuid::Uuid = shop.parse().unwrap();
    assert!(
        erpcraft_auth::set_password(&mut conn, shop_id, "a long enough password")
            .await
            .is_err()
    );
    drop(conn);
    assert!(
        erpcraft_auth::login(&t.kernel, "shop@service.invalid", "a long enough password")
            .await
            .is_err()
    );
    // user.create takes no kind.
    let (status, body) = t
        .command(
            &t.admin,
            "user.create",
            json!({ "email": "x@example.com", "name": "X", "kind": "service" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (token, _) = issue(&t, &t.admin, &shop).await;
    let (status, me) = t.get(&token, "/api/auth/me").await;
    assert_eq!(status, StatusCode::OK, "{me}");

    // It does not mint its own tokens, by either command.
    let (status, body) = t
        .command(&token, "auth.create_token", json!({ "name": "mine" }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &token,
            "service_principal.issue_token",
            json!({ "user_id": shop, "name": "mine", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Nor is it bound to a single sign-on identity: refused for the
    // principal before the provider is even looked at.
    let (status, body) = t
        .command(
            &t.admin,
            "sso_identity.set",
            json!({ "user_id": shop, "provider_id": uuid::Uuid::new_v4(), "subject": "s1" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("must be a person"), "{body}");
    // Issuing is on record.
    assert_eq!(
        t.count("SELECT count(*) FROM auth_event WHERE kind = 'token'")
            .await,
        1
    );
    t.stop().await;
}

#[tokio::test]
async fn a_principal_stops_working_with_its_owner() {
    let t = TestApp::start().await;
    let (owner, owner_id) = t
        .user_with_rules("owner@example.com", json!(["user:create"]), None)
        .await;
    let shop = principal(&t, &owner, "shop", None).await;
    let (token, _) = issue(&t, &owner, &shop).await;
    let (status, _) = t.get(&token, "/api/auth/me").await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = t
        .command(&t.admin, "user.deactivate", json!({ "id": owner_id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = t.get(&token, "/api/auth/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = t
        .command(&t.admin, "user.activate", json!({ "id": owner_id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = t.get(&token, "/api/auth/me").await;
    assert_eq!(status, StatusCode::OK);
    t.stop().await;
}

#[tokio::test]
async fn rotation_overlaps_and_revocation_is_at_once() {
    let t = TestApp::start().await;
    let (owner, _) = t
        .user_with_rules("owner@example.com", json!(["user:create"]), None)
        .await;
    let shop = principal(&t, &owner, "shop", None).await;
    let (old, old_id) = issue(&t, &owner, &shop).await;

    // Someone else's principal's tokens are not found.
    let other = t
        .user_with_role(
            "other@example.com",
            &["user:read"],
            &t.company("ACME", "USD").await.id,
        )
        .await;
    let (status, body) = t
        .command(&other, "auth.rotate_token", json!({ "token_id": old_id }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Nor does the principal rotate its own.
    let (status, body) = t
        .command(&old, "auth.rotate_token", json!({ "token_id": old_id }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, rotated) = t
        .command(
            &owner,
            "auth.rotate_token",
            json!({ "token_id": old_id, "overlap_hours": 24 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    let new = rotated["token"].as_str().unwrap().to_owned();
    let new_id = rotated["id"].as_str().unwrap().to_owned();
    // Both work during the overlap, and the old one ends within it.
    for token in [&old, &new] {
        let (status, _) = t.get(token, "/api/auth/me").await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM api_token WHERE id = '{old_id}'
             AND expires_at <= now() + interval '24 hours'"
        ))
        .await,
        1
    );
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM api_token WHERE id = '{new_id}' AND rotated_from = '{old_id}'
             AND signed_in_with = 'service' AND expires_at > now() + interval '29 days'"
        ))
        .await,
        1
    );
    // The overlap passes.
    sqlx::query("UPDATE api_token SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(old_id.parse::<uuid::Uuid>().unwrap())
        .execute(&t.pool)
        .await
        .unwrap();
    let (status, _) = t.get(&old, "/api/auth/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // The owner sees the tokens, without hashes.
    let (status, tokens) = t
        .command(&owner, "auth.tokens", json!({ "user_id": shop }))
        .await;
    assert_eq!(status, StatusCode::OK, "{tokens}");
    assert_eq!(tokens["items"].as_array().unwrap().len(), 1);
    assert!(tokens["items"][0].get("token_hash").is_none());
    let (status, body) = t
        .command(&other, "auth.tokens", json!({ "user_id": shop }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = t
        .command(&owner, "auth.revoke_token", json!({ "token_id": new_id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = t.get(&new, "/api/auth/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        t.count("SELECT count(*) FROM auth_event WHERE kind = 'token'")
            .await,
        3
    );
    t.stop().await;
}

#[tokio::test]
async fn the_client_policy_caps_commands_and_what_is_offered() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (owner, _) = t
        .user_with_rules(
            "owner@example.com",
            json!(["user:create", "client_policy:update", "warehouse:*"]),
            None,
        )
        .await;
    let shop = principal(&t, &owner, "shop", None).await;
    grant(&t, &shop, json!(["warehouse:*"])).await;
    let (token, _) = issue(&t, &owner, &shop).await;
    let (status, body) = t
        .post(
            &token,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W1", "name": "One" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Only lists, and pages of at most 1.
    let (status, body) = set_policy(
        &t,
        &owner,
        json!({ "user_id": shop, "allowed_commands": ["entity.list", "entity.get"],
                "max_page_size": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .post(
            &token,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W2", "name": "Two" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("client policy"), "{body}");
    t.create(
        "warehouse",
        json!({ "company_id": c.id, "code": "W3", "name": "Three" }),
    )
    .await;
    let (status, page) = t.get(&token, "/api/entities/warehouse?limit=50").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["total"], 2);

    // What is offered follows the policy: meta and the MCP tool list.
    let (status, meta) = t.get(&token, "/api/meta").await;
    assert_eq!(status, StatusCode::OK);
    let commands: Vec<&str> = meta["access"]["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    assert!(commands.contains(&"entity.list"), "{commands:?}");
    assert!(!commands.contains(&"entity.create"), "{commands:?}");
    let tools: Vec<String> = t
        .all_tools(&token)
        .await
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(tools.iter().any(|n| n == "entity_list"), "{tools:?}");
    assert!(!tools.iter().any(|n| n == "entity_create"), "{tools:?}");
    let called = t
        .tool(
            &token,
            "entity_create",
            json!({ "entity": "warehouse", "data": { "company_id": c.id, "code": "W4", "name": "4" } }),
        )
        .await;
    assert_eq!(called["isError"], true, "{called}");

    // The owner narrows the policy, never widens it.
    let (status, body) = set_policy(
        &t,
        &owner,
        json!({ "user_id": shop, "allowed_commands": ["entity.*"], "max_page_size": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = set_policy(&t, &owner, json!({ "user_id": shop })).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = set_policy(
        &t,
        &owner,
        json!({ "user_id": shop, "allowed_commands": ["entity.list"], "max_page_size": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = set_policy(
        &t,
        &owner,
        json!({ "user_id": shop, "allowed_commands": ["Entity list"] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // An administrator widens it.
    let (status, body) = set_policy(
        &t,
        &t.admin,
        json!({ "user_id": shop, "allowed_commands": ["entity.*"],
                "allowed_cidrs": ["10.0.0.0/8"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = set_policy(
        &t,
        &t.admin,
        json!({ "user_id": shop, "allowed_cidrs": ["not a network"] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn row_rules_read_the_principals_attributes_and_kind() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    for code in ["W1", "W2"] {
        t.create(
            "warehouse",
            json!({ "company_id": c.id, "code": code, "name": code }),
        )
        .await;
    }
    let shop = principal(&t, &t.admin, "shop", None).await;
    grant(
        &t,
        &shop,
        json!([
            { "allow": "warehouse:read", "where": "record.code in user.warehouses" },
            { "allow": "warehouse:create" },
            { "deny": "warehouse:create", "where": "user.kind == 'service'" },
        ]),
    )
    .await;
    // Attributes cannot make a principal a person.
    t.set_attributes(
        &shop,
        json!({ "warehouses": ["W2"], "kind": "person", "code": "x" }),
    )
    .await;
    let (token, _) = issue(&t, &t.admin, &shop).await;
    let (status, page) = t.get(&token, "/api/entities/warehouse").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["code"], "W2");
    let (status, body) = t
        .post(
            &token,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W3", "name": "Three" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn service_commands_can_wait_for_a_person_and_stay_capped() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let shop = principal(&t, &t.admin, "shop", None).await;
    grant(&t, &shop, json!(["warehouse:*", "approval:*"])).await;
    let (token, _) = issue(&t, &t.admin, &shop).await;
    // Every write of the principal coded shop waits for a person; the
    // condition reads who acts.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": null, "point": "service.command", "effect": "approve",
                    "priority": 1, "condition": "actor.kind == 'service' && actor.code == 'shop' && facts.action == 'create'",
                    "approver_permission": "warehouse:approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let approver = t
        .user_with_role("approver@example.com", &["warehouse:approve"], &c.id)
        .await;

    // As a command: a REST create answers 201 whatever came of it.
    let create = |code: &str| json!({ "entity": "warehouse", "data": { "company_id": c.id, "code": code, "name": code } });
    let (status, pending) = t.command(&token, "entity.create", create("W1")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    assert_eq!(pending["status"], "pending_approval");
    let first = pending["approval_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // A principal decides no request, not even one it could otherwise.
    let (status, body) = t
        .command(&token, "approval.approve", json!({ "id": first }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, done) = t
        .command(&approver, "approval.approve", json!({ "id": first }))
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["status"], "executed", "{done}");
    assert_eq!(
        t.count("SELECT count(*) FROM warehouse WHERE code = 'W1'")
            .await,
        1
    );

    // Asked again, then the client policy no longer allows creating: the
    // approved run is refused, as the principal's own run would be.
    let (status, pending) = t.command(&token, "entity.create", create("W2")).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    let second = pending["approval_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, body) = set_policy(
        &t,
        &t.admin,
        json!({ "user_id": shop, "allowed_commands": ["entity.list"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, done) = t
        .command(&approver, "approval.approve", json!({ "id": second }))
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"].as_str().unwrap().contains("client policy"),
        "{done}"
    );
    assert_eq!(
        t.count("SELECT count(*) FROM warehouse WHERE code = 'W2'")
            .await,
        0
    );

    // A person is not asked at that point.
    let (status, body) = t.command(&t.admin, "entity.create", create("W5")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn idempotency_keys_are_kept_as_the_client_policy_says() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let shop = principal(&t, &t.admin, "shop", None).await;
    grant(&t, &shop, json!(["warehouse:*"])).await;
    let (token, _) = issue(&t, &t.admin, &shop).await;
    let (status, body) = set_policy(
        &t,
        &t.admin,
        json!({ "user_id": shop, "idempotency_hours": 720 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .send(
            "POST",
            "/api/entities/warehouse",
            Some(&token),
            Some(json!({ "company_id": c.id, "code": "W1", "name": "One" })),
            &[("idempotency-key", "k1")],
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // A day and more later, the key is still kept; a person's is not.
    let (status, body) = t
        .send(
            "POST",
            "/api/entities/warehouse",
            Some(&t.admin),
            Some(json!({ "company_id": c.id, "code": "W2", "name": "Two" })),
            &[("idempotency-key", "k1")],
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    sqlx::query("UPDATE idempotency_key SET created_at = now() - interval '48 hours'")
        .execute(&t.pool)
        .await
        .unwrap();
    let cleaned = erpcraft_kernel::maintenance::clean(&t.kernel, Default::default())
        .await
        .unwrap();
    assert_eq!(cleaned.idempotency_keys, 1);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM idempotency_key WHERE user_id = '{shop}'
             AND expires_at > now() + interval '28 days'"
        ))
        .await,
        1
    );
    // Once it expires, it goes too.
    sqlx::query("UPDATE idempotency_key SET expires_at = now() - interval '1 second'")
        .execute(&t.pool)
        .await
        .unwrap();
    let cleaned = erpcraft_kernel::maintenance::clean(&t.kernel, Default::default())
        .await
        .unwrap();
    assert_eq!(cleaned.idempotency_keys, 1);
    t.stop().await;
}
