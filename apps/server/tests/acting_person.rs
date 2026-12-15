//! The acting person: a shared device (a service principal) names the
//! person at it with `Erpcraft-Acting-Person`. The two hold only the rights
//! both hold, and the audit log names both.

use crate::common;

use axum::http::StatusCode;
use common::TestApp;
use serde_json::{Value, json};

const HEADER: &str = "erpcraft-acting-person";

/// A device for one station: a service principal that reads and updates
/// only the warehouses its attributes name. Returns its token and id.
async fn device(t: &TestApp, company: &str, code: &str, stations: Value) -> (String, String) {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": code, "name": "Station tablet" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let station = "record.code in user.stations";
    let role = t
        .create(
            "role",
            json!({ "name": format!("station {code}"), "permissions": [
                { "allow": "warehouse:read", "where": station },
                { "allow": "warehouse:update", "where": station },
            ]}),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": id, "role_id": role, "company_id": company }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.set_attributes(&id, json!({ "stations": stations })).await;
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": id, "name": "tablet", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (body["token"].as_str().unwrap().to_owned(), id)
}

async fn warehouse(t: &TestApp, company: &str, code: &str) -> String {
    t.create(
        "warehouse",
        json!({ "company_id": company, "code": code, "name": code }),
    )
    .await
}

async fn rename(
    t: &TestApp,
    token: &str,
    person: Option<&str>,
    id: &str,
    name: &str,
) -> (StatusCode, Value) {
    let headers: Vec<(&str, &str)> = person.map(|p| (HEADER, p)).into_iter().collect();
    t.send(
        "PATCH",
        &format!("/api/entities/warehouse/{id}"),
        Some(token),
        Some(json!({ "name": name })),
        &headers,
    )
    .await
}

#[tokio::test]
async fn rights_are_what_the_device_and_the_person_both_hold() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let w2 = warehouse(&t, &c.id, "W2").await;
    let (tablet, tablet_id) = device(&t, &c.id, "floor.tablet1", json!(["W1"])).await;
    let (operator, operator_id) = t
        .user_with_rules(
            "operator@example.com",
            json!(["warehouse:read", "warehouse:update"]),
            Some(&c.id),
        )
        .await;
    let (viewer, _) = t
        .user_with_rules("viewer@example.com", json!(["warehouse:read"]), Some(&c.id))
        .await;

    // The person alone reaches both stations; the device only its own.
    let (status, _) = rename(&t, &operator, None, &w2, "Two").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = rename(&t, &tablet, None, &w2, "Two").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Together: what both may.
    let (status, body) = rename(&t, &tablet, Some(&operator), &w1, "One").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = rename(&t, &tablet, Some(&operator), &w2, "Two again").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "a person does not take a device past its station"
    );
    let (status, _) = rename(&t, &tablet, Some(&viewer), &w1, "One again").await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a device does not take a person past their rights"
    );
    let (status, list) = t
        .send(
            "GET",
            "/api/entities/warehouse",
            Some(&tablet),
            None,
            &[(HEADER, &viewer)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let codes: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w["code"].as_str())
        .collect();
    assert_eq!(codes, ["W1"]);

    // The audit log names the device and the person.
    let (user, acting): (uuid::Uuid, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT a.user_id, a.acting_user_id FROM audit_log a
         JOIN audit_subject s ON s.audit_id = a.id
         WHERE a.command = 'entity.update' AND s.record_id = $1::uuid AND a.outcome = 'ok'
         ORDER BY a.at DESC LIMIT 1",
    )
    .bind(&w1)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(user.to_string(), tablet_id);
    assert_eq!(acting.map(|a| a.to_string()), Some(operator_id.clone()));
    // So does a refusal.
    assert_eq!(
        t.count(
            "SELECT count(*) FROM audit_log
             WHERE outcome = 'error' AND acting_user_id IS NOT NULL"
        )
        .await,
        2
    );
    let (_, history) = t
        .command(
            &t.admin,
            "audit.history",
            json!({ "resource": "warehouse", "id": w1 }),
        )
        .await;
    assert!(
        history.to_string().contains(&operator_id),
        "the history names the person: {history}"
    );

    // Who acts, as the device sees itself.
    let (status, me) = t
        .send(
            "GET",
            "/api/auth/me",
            Some(&tablet),
            None,
            &[(HEADER, &operator)],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["acting"]["user_id"], json!(operator_id));

    t.stop().await;
}

#[tokio::test]
async fn only_a_device_names_a_person_and_only_with_their_credential() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let (tablet, _) = device(&t, &c.id, "floor.tablet1", json!(["W1"])).await;
    let (other_tablet, _) = device(&t, &c.id, "floor.tablet2", json!(["W1"])).await;
    let (operator, _) = t
        .user_with_rules(
            "operator@example.com",
            json!(["warehouse:read", "warehouse:update"]),
            Some(&c.id),
        )
        .await;

    // Not a credential.
    let (status, _) = rename(&t, &tablet, Some("not-a-token"), &w1, "x").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // A person does not speak for another person.
    let (status, _) = rename(&t, &operator, Some(&t.admin), &w1, "x").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A device does not act for a device.
    let (status, _) = rename(&t, &tablet, Some(&other_tablet), &w1, "x").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A badge: a token the person makes for themselves, limited, written to
    // a card. Signing it out stops it at once.
    let (status, badge) = t
        .command(
            &operator,
            "auth.create_token",
            json!({ "name": "badge", "scopes": ["warehouse:*"], "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{badge}");
    let badge = badge["token"].as_str().unwrap().to_owned();
    let (status, body) = rename(&t, &tablet, Some(&badge), &w1, "By badge").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = t
        .send("POST", "/api/auth/logout", Some(&badge), None, &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = rename(&t, &tablet, Some(&badge), &w1, "Again").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    t.stop().await;
}

#[tokio::test]
async fn a_policy_can_require_a_person_for_every_change() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let (tablet, tablet_id) = device(&t, &c.id, "floor.tablet1", json!(["W1"])).await;
    let (operator, _) = t
        .user_with_rules(
            "operator@example.com",
            json!(["warehouse:read", "warehouse:update"]),
            Some(&c.id),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": tablet_id, "require_acting_person": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["require_acting_person"], true);

    let (status, body) = rename(&t, &tablet, None, &w1, "Alone").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Erpcraft-Acting-Person")
    );
    // Reading needs no one.
    let (status, _) = t
        .get(&tablet, &format!("/api/entities/warehouse/{w1}"))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = rename(&t, &tablet, Some(&operator), &w1, "Named").await;
    assert_eq!(status, StatusCode::OK);

    // Only an administrator lifts the requirement.
    let (owner, _) = t
        .user_with_rules("owner@example.com", json!(["client_policy:update"]), None)
        .await;
    let (status, body) = t
        .command(
            &owner,
            "service_principal.set_policy",
            json!({ "user_id": tablet_id }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    t.stop().await;
}

/// An offline device keeps its own ids for what it recorded, and sends
/// them when it is back, days later. Batch 1 already covers both kinds of
/// command: a create binds the device's id as an external key, kept for
/// good; any other command takes the id as its idempotency key, kept as
/// long as the device's client policy says (`idempotency_hours`, up to
/// 400 days) rather than the installation's day.
#[tokio::test]
async fn an_offline_device_s_event_ids_are_remembered_for_days() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let (tablet, tablet_id) = device(&t, &c.id, "floor.tablet1", json!(["W1"])).await;
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": tablet_id, "idempotency_hours": 24 * 30, "key_systems": ["floor"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.create(
        "external_system",
        json!({ "code": "floor", "name": "Floor devices", "active": true }),
    )
    .await;

    // A change recorded offline, sent with the device's own event id.
    let path = format!("/api/entities/warehouse/{w1}");
    let headers = [("idempotency-key", "tablet1-000042")];
    let send = || {
        t.send(
            "PATCH",
            &path,
            Some(&tablet),
            Some(json!({ "name": "Counted" })),
            &headers,
        )
    };
    let (status, first) = send().await;
    assert_eq!(status, StatusCode::OK, "{first}");
    // Three days pass, and the installation cleans its keys of a day.
    sqlx::query(
        "UPDATE idempotency_key SET created_at = created_at - interval '3 days',
                                    expires_at = expires_at - interval '3 days'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    erpcraft_kernel::maintenance::clean(&t.kernel, Default::default())
        .await
        .unwrap();
    // The device sends it again, not knowing whether it arrived.
    let (status, again) = send().await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again, first, "replayed, not run again");
    assert_eq!(
        t.count(
            "SELECT count(*) FROM audit_log WHERE command = 'entity.update' AND outcome = 'ok'"
        )
        .await,
        1
    );

    // A record created offline: its id in the device's system, kept for good.
    let create = || {
        t.post(
            &t.admin,
            "/api/entities/warehouse",
            json!({ "company_id": c.id, "code": "W9", "name": "Bin",
                    "$external_key": { "system": "floor", "id": "tablet1-000043" } }),
        )
    };
    let (status, created) = create().await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, existing) = create().await;
    assert_eq!(status, StatusCode::OK, "{existing}");
    assert_eq!(existing["id"], created["id"]);

    t.stop().await;
}

/// Give `user_id` these permissions in `company`.
async fn allow(t: &TestApp, user_id: &str, company: &str, permissions: Value) {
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
            json!({ "user_id": user_id, "role_id": role, "company_id": company }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn command_at(
    t: &TestApp,
    token: &str,
    person: Option<&str>,
    name: &str,
    input: Value,
    extra: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut headers: Vec<(&str, &str)> = person.map(|p| (HEADER, p)).into_iter().collect();
    headers.extend_from_slice(extra);
    t.send(
        "POST",
        &format!("/api/commands/{name}"),
        Some(token),
        Some(input),
        &headers,
    )
    .await
}

/// A request the person made at a device is theirs: they do not approve
/// it signed in on their own. It runs, once approved, as the device acting
/// for that person again (so a device that requires a person can run it),
/// and the audit log names the person. The events of the approving command
/// are linked to its own audit record, not to the approved run's.
#[tokio::test]
async fn a_request_made_at_a_device_is_the_person_s_own() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (tablet, tablet_id) = device(&t, &c.id, "floor.tablet1", json!(["W1"])).await;
    allow(&t, &tablet_id, &c.id, json!(["warehouse:create"])).await;
    let (operator, operator_id) = t
        .user_with_rules(
            "operator@example.com",
            json!(["warehouse:*", "approval:read"]),
            Some(&c.id),
        )
        .await;
    let (boss, _) = t
        .user_with_rules(
            "boss@example.com",
            json!(["warehouse:read", "warehouse:approve"]),
            Some(&c.id),
        )
        .await;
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

    let (status, pending) = command_at(
        &t,
        &tablet,
        Some(&operator),
        "entity.create",
        json!({ "entity": "warehouse",
                "data": { "company_id": c.id, "code": "W7", "name": "W7" } }),
        &[],
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    let id = pending["approval_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, request) = t
        .command(&operator, "approval.get", json!({ "id": id }))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the person sees their request: {request}"
    );
    assert_eq!(request["acting_user_id"], json!(operator_id));

    // The person holds the approver's permission, but it is their request.
    let (status, list) = t.command(&operator, "approval.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"], json!([]), "not theirs to approve");
    let (status, body) = t
        .command(&operator, "approval.approve", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Meanwhile the device was told to change nothing without a person:
    // the approved run is the device acting for the operator again.
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": tablet_id, "require_acting_person": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(&boss, "approval.approve", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "executed", "{body}");

    let (user, acting): (uuid::Uuid, Option<uuid::Uuid>) = sqlx::query_as(
        "SELECT user_id, acting_user_id FROM audit_log
         WHERE command = 'entity.create' AND origin = 'approval' AND outcome = 'ok'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(user.to_string(), tablet_id);
    assert_eq!(acting.map(|a| a.to_string()), Some(operator_id));

    // Each event is linked to the audit record of the command that wrote it.
    let links: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT e.topic, a.command FROM outbox_event e
         LEFT JOIN audit_log a ON a.id = e.audit_id
         WHERE e.topic IN ('approval.approved', 'approval.approve')
            OR (e.topic = 'entity.create' AND e.payload ? 'approval_request_id')
         ORDER BY e.topic",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        links,
        [
            ("approval.approve".into(), Some("approval.approve".into())),
            ("approval.approved".into(), Some("approval.approve".into())),
            ("entity.create".into(), Some("entity.create".into())),
        ]
    );

    t.stop().await;
}

/// Two people at one device do not share idempotency keys: one does not
/// replay what the other ran.
#[tokio::test]
async fn idempotency_keys_are_the_device_s_and_the_person_s() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let (tablet, _) = device(&t, &c.id, "floor.tablet1", json!(["W1"])).await;
    let mut people = vec![];
    for email in ["a@example.com", "b@example.com"] {
        let (token, _) = t
            .user_with_rules(
                email,
                json!(["warehouse:read", "warehouse:update"]),
                Some(&c.id),
            )
            .await;
        people.push(token);
    }
    let path = format!("/api/entities/warehouse/{w1}");
    let send = async |person: Option<&str>| {
        let mut headers = vec![("idempotency-key", "k-1")];
        headers.extend(person.map(|p| (HEADER, p)));
        t.send(
            "PATCH",
            &path,
            Some(&tablet),
            Some(json!({ "name": "Counted" })),
            &headers,
        )
        .await
    };
    let (status, first) = send(Some(&people[0])).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, again) = send(Some(&people[0])).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    let runs = || {
        t.count("SELECT count(*) FROM audit_log WHERE command = 'entity.update' AND outcome = 'ok'")
    };
    assert_eq!(runs().await, 1, "the same person replays");
    let (status, other) = send(Some(&people[1])).await;
    assert_eq!(status, StatusCode::OK, "{other}");
    assert_eq!(runs().await, 2, "another person at the device runs it");
    let (status, alone) = send(None).await;
    assert_eq!(status, StatusCode::OK, "{alone}");
    assert_eq!(runs().await, 3, "the device alone runs it");
    t.stop().await;
}

/// The person's own client policy holds at a device: its networks here.
#[tokio::test]
async fn the_person_s_client_policy_holds_at_the_device() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let (tablet, _) = device(&t, &c.id, "floor.tablet1", json!(["W1"])).await;
    let (operator, operator_id) = t
        .user_with_rules(
            "operator@example.com",
            json!(["warehouse:read", "warehouse:update"]),
            Some(&c.id),
        )
        .await;
    let (status, body) = rename(&t, &tablet, Some(&operator), &w1, "Before").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query(
        "INSERT INTO client_policy (user_id, allowed_cidrs)
         VALUES ($1::uuid, ARRAY['10.0.0.0/8']::cidr[])",
    )
    .bind(&operator_id)
    .execute(&t.pool)
    .await
    .unwrap();
    // The test server knows no address, which a list of networks refuses.
    let (status, body) = rename(&t, &tablet, Some(&operator), &w1, "After").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = rename(&t, &tablet, None, &w1, "Alone").await;
    assert_eq!(status, StatusCode::OK, "the device alone: {body}");
    t.stop().await;
}

/// Idempotency keys written before kernel 25 name no person and replay as
/// they did.
#[tokio::test]
async fn idempotency_keys_from_before_still_replay() {
    use common::upgrade::Upgrade;
    let u = Upgrade::at(&[("kernel", 24)]).await;
    u.sql(
        "INSERT INTO app_user (id, email, name, is_admin)
             VALUES ('00000000-0000-0000-0000-0000000000a1', 'old@example.com', 'Old', false);
         INSERT INTO idempotency_key (user_id, key, command, input_hash, output, created_at)
             VALUES ('00000000-0000-0000-0000-0000000000a1', 'k', 'x.y', 'h', '{}', now());",
    )
    .await;
    u.upgrade().await.unwrap();
    assert_eq!(
        u.count("SELECT count(*) FROM idempotency_key WHERE acting_user_id IS NULL")
            .await,
        1
    );
    // Still one key per caller: the same key again is a conflict.
    let again = sqlx::query(
        "INSERT INTO idempotency_key (user_id, key, command, input_hash)
         VALUES ('00000000-0000-0000-0000-0000000000a1', 'k', 'x.y', 'h')
         ON CONFLICT (user_id, acting_user_id, key) DO NOTHING",
    )
    .execute(&u.pool)
    .await
    .unwrap();
    assert_eq!(again.rows_affected(), 0);
    u.stop().await;
}
