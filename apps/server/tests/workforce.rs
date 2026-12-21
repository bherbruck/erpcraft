//! Workforce (#14): crews, shifts and who is on shift; tasks for a crew or
//! a shift (#13), resolved through the workforce queries by command name;
//! signatures as what completing a task takes.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

const HEADER: &str = "erpcraft-acting-person";

async fn ok(t: &TestApp, token: &str, command: &str, input: Value) -> Value {
    let (status, body) = t.command(token, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

/// A new person holding a role with these permissions in the company:
/// their token, id and the role.
async fn person(
    t: &TestApp,
    email: &str,
    permissions: Value,
    company: &str,
) -> (String, String, String) {
    let user = ok(
        t,
        &t.admin,
        "user.create",
        json!({ "email": email, "name": "Someone", "password": common::PASSWORD }),
    )
    .await;
    let role = t
        .create(
            "role",
            json!({ "name": format!("role of {email}"), "permissions": permissions }),
        )
        .await;
    ok(
        t,
        &t.admin,
        "user.assign_role",
        json!({ "user_id": id(&user), "role_id": role, "company_id": company }),
    )
    .await;
    let token = erpcraft_auth::login(&t.kernel, email, common::PASSWORD)
        .await
        .unwrap()
        .token;
    (token, id(&user), role)
}

async fn crew(
    t: &TestApp,
    company: &str,
    code: &str,
    lead: Option<&str>,
    members: &[&str],
) -> String {
    let crew = t
        .create(
            "crew",
            json!({ "company_id": company, "code": code, "name": code, "lead_id": lead }),
        )
        .await;
    for member in members {
        t.create("crew_member", json!({ "crew_id": crew, "user_id": member }))
            .await;
    }
    crew
}

/// A shift of a new pattern in the time zone.
async fn shift(
    t: &TestApp,
    company: &str,
    zone: &str,
    days: Value,
    start: &str,
    end: &str,
) -> String {
    let pattern = t
        .create(
            "shift_pattern",
            json!({ "company_id": company, "code": format!("P{start}{end}"), "name": "Pattern",
                    "time_zone": zone }),
        )
        .await;
    t.create(
        "shift",
        json!({ "shift_pattern_id": pattern, "name": "Shift", "days": days,
                "start_time": start, "end_time": end }),
    )
    .await
}

async fn assign_shift(t: &TestApp, shift: &str, who: Value) {
    let mut data = json!({ "shift_id": shift, "valid_from": "2026-01-01" });
    for (k, v) in who.as_object().unwrap() {
        data[k] = v.clone();
    }
    t.create("shift_assignment", data).await;
}

const ALL_DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

#[tokio::test]
async fn a_crew_task_is_claimed_by_a_member_and_refused_to_others() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (member, member_id, _) =
        person(&t, "member@example.com", json!(["warehouse:read"]), &c.id).await;
    let (other, _, _) = person(&t, "other@example.com", json!(["task:read"]), &c.id).await;
    let (_lead, lead_id, _) =
        person(&t, "lead@example.com", json!(["warehouse:read"]), &c.id).await;
    let crew = crew(&t, &c.id, "C1", Some(&lead_id), &[&member_id]).await;

    // The published queries answer anyone with standing in the company.
    let members = ok(&t, &member, "workforce.members", json!({ "crew_id": crew })).await;
    assert_eq!(
        members["items"][0]["user_id"],
        json!(member_id),
        "{members}"
    );
    let leads = ok(
        &t,
        &member,
        "workforce.lead_of",
        json!({ "user_id": member_id }),
    )
    .await;
    assert_eq!(leads["leads"], json!([lead_id]));

    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Clear the dock",
                "assign_to": { "kind": "crew", "crew_id": crew },
                "escalate_after_minutes": 15 }),
    )
    .await;
    assert_eq!(task["assignee_crew_id"], json!(crew));
    let task_id = id(&task);

    // The member has it in their list; someone outside the crew who reads
    // the company's tasks may not claim it.
    let mine = ok(&t, &member, "task.my_list", json!({})).await;
    assert_eq!(mine["counts"]["tasks"], 1, "{mine}");
    let (status, body) = t
        .command(&other, "task.claim", json!({ "id": task_id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let theirs = ok(&t, &other, "task.my_list", json!({})).await;
    assert_eq!(theirs["counts"]["tasks"], 0, "{theirs}");

    // Nobody claims it: the crew's lead is told, from workforce.lead_of.
    sqlx::query("UPDATE task SET opened_at = now() - interval '16 minutes' WHERE id = $1::uuid")
        .bind(&task_id)
        .execute(&t.pool)
        .await
        .unwrap();
    let ran = ok(
        &t,
        &t.admin,
        "task.escalate_due",
        json!({ "company_id": c.id }),
    )
    .await;
    assert_eq!(ran["escalated"], 1, "{ran}");
    let told = t
        .count(&format!(
            "SELECT count(*) FROM outbox_event WHERE topic = 'tasks.escalated'
             AND payload->'payload'->>'notify_user_id' = '{lead_id}'"
        ))
        .await;
    assert_eq!(told, 1);

    let claimed = ok(&t, &member, "task.claim", json!({ "id": task_id })).await;
    assert_eq!(claimed["state"], "claimed");
    assert_eq!(claimed["claimed_by"], json!(member_id));

    // A crew of another company is refused.
    let d = t.company("OTHER", "USD").await;
    let elsewhere = self::crew(&t, &d.id, "C2", None, &[]).await;
    let (status, body) = t
        .command(
            &t.admin,
            "task.create",
            json!({ "company_id": c.id, "title": "x",
                    "assign_to": { "kind": "crew", "crew_id": elsewhere } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_night_shift_crosses_midnight_in_its_time_zone() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (night, night_id, _) =
        person(&t, "night@example.com", json!(["warehouse:read"]), &c.id).await;
    // Mondays, 22:00 to 06:00 in a zone one hour ahead of UTC in December.
    let shift = shift(&t, &c.id, "Europe/Berlin", json!(["mon"]), "22:00", "06:00").await;
    assign_shift(&t, &shift, json!({ "user_id": night_id })).await;

    let on = |at: &str| json!({ "company_id": c.id, "shift_id": shift, "at": at });
    // 2026-12-21 is a Monday.
    for (at, expected) in [
        ("2026-12-21T20:30:00Z", 0), // 21:30 local: not yet
        ("2026-12-21T21:30:00Z", 1), // 22:30 local
        ("2026-12-22T04:30:00Z", 1), // 05:30 local on Tuesday: Monday's shift
        ("2026-12-22T05:30:00Z", 0), // 06:30 local: over
        ("2026-12-22T21:30:00Z", 0), // Tuesday night: no shift
    ] {
        let answer = ok(&t, &night, "workforce.on_shift", on(at)).await;
        let items = answer["items"].as_array().unwrap();
        assert_eq!(items.len(), expected, "{at}: {answer}");
        if expected == 1 {
            assert_eq!(items[0]["user_id"], json!(night_id));
            assert_eq!(items[0]["starts_at"], "2026-12-21T21:00:00Z", "{answer}");
            assert_eq!(items[0]["ends_at"], "2026-12-22T05:00:00Z", "{answer}");
        }
    }

    // A shift that runs all day every day, worked by a crew: a task for
    // it goes to whoever is on it when they act.
    let (worker, worker_id, _) =
        person(&t, "worker@example.com", json!(["workforce:clock"]), &c.id).await;
    let (idle, _, _) = person(&t, "idle@example.com", json!(["task:read"]), &c.id).await;
    let crew = crew(&t, &c.id, "DAY", None, &[&worker_id]).await;
    let always = self::shift(&t, &c.id, "UTC", json!(ALL_DAYS), "00:00", "00:00").await;
    assign_shift(&t, &always, json!({ "crew_id": crew })).await;
    let now = ok(
        &t,
        &worker,
        "workforce.on_shift",
        json!({ "user_id": worker_id }),
    )
    .await;
    assert_eq!(now["items"][0]["crew_id"], json!(crew), "{now}");
    assert_eq!(now["items"][0]["clocked_in"], false);
    ok(
        &t,
        &worker,
        "clock.record",
        json!({ "company_id": c.id, "direction": "in", "station": "gate 1" }),
    )
    .await;
    let present = ok(
        &t,
        &worker,
        "workforce.on_shift",
        json!({ "company_id": c.id, "present_only": true }),
    )
    .await;
    assert_eq!(present["items"].as_array().unwrap().len(), 1, "{present}");
    // Clock events are never changed.
    let changed = sqlx::query("UPDATE clock_event SET direction = 'out'")
        .execute(&t.pool)
        .await;
    assert!(changed.is_err());

    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Walk the line",
                "assign_to": { "kind": "shift", "shift_id": always } }),
    )
    .await;
    let (status, body) = t
        .command(&idle, "task.claim", json!({ "id": task["id"] }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let claimed = ok(&t, &worker, "task.claim", json!({ "id": task["id"] })).await;
    assert_eq!(claimed["claimed_by"], json!(worker_id));
    t.stop().await;
}

#[tokio::test]
async fn crew_tasks_are_refused_while_workforce_is_off() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (member, member_id, _) =
        person(&t, "member@example.com", json!(["warehouse:read"]), &c.id).await;
    let crew = crew(&t, &c.id, "C1", None, &[&member_id]).await;
    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Before",
                "assign_to": { "kind": "crew", "crew_id": crew } }),
    )
    .await;
    ok(
        &t,
        &t.admin,
        "module.disable",
        json!({ "module": "workforce", "company_id": c.id }),
    )
    .await;

    let (status, body) = t
        .command(
            &t.admin,
            "task.create",
            json!({ "company_id": c.id, "title": "After",
                    "assign_to": { "kind": "crew", "crew_id": crew } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "assign_to");
    assert!(body.to_string().contains("turned off"), "{body}");

    // The task given before cannot be worked on, and says why.
    let (status, body) = t
        .command(&member, "task.claim", json!({ "id": task["id"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("turned off"), "{body}");
    // Lists still answer.
    ok(&t, &member, "task.my_list", json!({})).await;

    // Reassigned to a person, it goes on.
    ok(
        &t,
        &t.admin,
        "task.reassign",
        json!({ "id": task["id"], "assign_to": { "kind": "user", "user_id": member_id } }),
    )
    .await;
    ok(&t, &member, "task.claim", json!({ "id": task["id"] })).await;
    t.stop().await;
}

/// A reminder whose people cannot be learnt (workforce off) is not taken
/// as sent: it waits, and is sent once they can be.
#[tokio::test]
async fn a_crew_reminder_waits_while_its_people_cannot_be_learnt() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (_member, member_id, _) =
        person(&t, "member@example.com", json!(["warehouse:read"]), &c.id).await;
    let crew = crew(&t, &c.id, "C1", None, &[&member_id]).await;
    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Clear the dock",
                "assign_to": { "kind": "crew", "crew_id": crew },
                "remind_after_minutes": 5 }),
    )
    .await;
    let task_id = id(&task);
    sqlx::query("UPDATE task SET opened_at = now() - interval '6 minutes' WHERE id = $1::uuid")
        .bind(&task_id)
        .execute(&t.pool)
        .await
        .unwrap();
    ok(
        &t,
        &t.admin,
        "module.disable",
        json!({ "module": "workforce", "company_id": c.id }),
    )
    .await;
    let escalate = || async {
        ok(
            &t,
            &t.admin,
            "task.escalate_due",
            json!({ "company_id": c.id }),
        )
        .await
    };
    let ran = escalate().await;
    assert_eq!(ran["reminded"], 0, "{ran}");
    assert_eq!(ran["deferred"], 1, "{ran}");
    let (reminded, retry): (bool, bool) = sqlx::query_as(
        "SELECT reminded_at IS NOT NULL, remind_retry_at > now() FROM task WHERE id = $1::uuid",
    )
    .bind(&task_id)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(!reminded, "not reminded");
    assert!(retry, "tried again later");
    // Not asked again on the next run.
    let ran = escalate().await;
    assert_eq!(ran["deferred"], 0, "{ran}");

    // Workforce back on, and the wait over: the member is reminded.
    ok(
        &t,
        &t.admin,
        "module.enable",
        json!({ "module": "workforce", "company_id": c.id }),
    )
    .await;
    sqlx::query(
        "UPDATE task SET remind_retry_at = now() - interval '1 minute' WHERE id = $1::uuid",
    )
    .bind(&task_id)
    .execute(&t.pool)
    .await
    .unwrap();
    let ran = escalate().await;
    assert_eq!(ran["reminded"], 1, "{ran}");
    let told = t
        .count(&format!(
            "SELECT count(*) FROM outbox_event WHERE topic = 'tasks.escalated'
             AND payload->'payload'->>'notify_user_id' = '{member_id}'"
        ))
        .await;
    assert_eq!(told, 1);
    t.stop().await;
}

#[tokio::test]
async fn a_signature_is_the_persons_and_is_kept_unchanged() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (driver, driver_id, role) = person(
        &t,
        "driver@example.com",
        json!(["warehouse:read", "warehouse:update"]),
        &c.id,
    )
    .await;
    // A shared device that holds the same role.
    let device = ok(
        &t,
        &t.admin,
        "service_principal.create",
        json!({ "code": "dock.tablet", "name": "dock tablet" }),
    )
    .await;
    let device_id = id(&device);
    ok(
        &t,
        &t.admin,
        "user.assign_role",
        json!({ "user_id": device_id, "role_id": role, "company_id": c.id }),
    )
    .await;
    let token = ok(
        &t,
        &t.admin,
        "service_principal.issue_token",
        json!({ "user_id": device_id, "name": "key", "expires_in_days": 30 }),
    )
    .await["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let dock = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "D1", "name": "D1" }),
        )
        .await;

    // A signature needs a record to attach it to.
    let (status, body) = t
        .command(
            &t.admin,
            "task.create",
            json!({ "company_id": c.id, "title": "Sign", "assign_to": { "kind": "role", "role_id": role },
                    "requires": { "kind": "signature" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Sign for the delivery",
                "resource": "warehouse", "record_id": dock,
                "assign_to": { "kind": "role", "role_id": role },
                "requires": { "kind": "signature", "meaning": "received in good order" } }),
    )
    .await;
    let task_id = id(&task);

    let (status, image) = t
        .send(
            "POST",
            "/api/commands/attachment.add",
            Some(&token),
            Some(
                json!({ "resource": "warehouse", "record_id": dock, "name": "signature.png",
                         "media_type": "image/png", "content_base64": "iVBORw0KGgo=" }),
            ),
            &[(HEADER, driver.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{image}");
    let signature = json!({ "name": "A. Driver", "attachment_id": image["id"] });

    // The device alone does not sign.
    let (status, body) = t
        .send(
            "POST",
            "/api/commands/task.complete",
            Some(&token),
            Some(json!({ "id": task_id, "signature": signature })),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("signature"), "{body}");

    // Without the signature, it is asked for.
    let (status, body) = t
        .send(
            "POST",
            "/api/commands/task.complete",
            Some(&token),
            Some(json!({ "id": task_id })),
            &[(HEADER, driver.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "signature");

    // An image someone else attached is not the signer's drawing.
    let (status, theirs) = t
        .command(
            &t.admin,
            "attachment.add",
            json!({ "resource": "warehouse", "record_id": dock, "name": "other.png",
                    "media_type": "image/png", "content_base64": "iVBORw0KGgoAAAAN" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{theirs}");
    let (status, body) = t
        .send(
            "POST",
            "/api/commands/task.complete",
            Some(&token),
            Some(json!({ "id": task_id,
                         "signature": { "name": "A. Driver", "attachment_id": theirs["id"] } })),
            &[(HEADER, driver.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "signature");
    assert!(body.to_string().contains("signer attached"), "{body}");

    // The person at the device signs.
    let (status, done) = t
        .send(
            "POST",
            "/api/commands/task.complete",
            Some(&token),
            Some(json!({ "id": task_id, "signature": signature })),
            &[(HEADER, driver.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["result"]["kind"], "signature");
    assert_eq!(done["result"]["signer_id"], json!(driver_id));
    assert_eq!(done["result"]["meaning"], "received in good order");

    // The same drawing does not sign a second task.
    let second = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Sign again",
                "resource": "warehouse", "record_id": dock,
                "assign_to": { "kind": "role", "role_id": role },
                "requires": { "kind": "signature" } }),
    )
    .await;
    let (status, body) = t
        .send(
            "POST",
            "/api/commands/task.complete",
            Some(&token),
            Some(json!({ "id": id(&second), "signature": signature })),
            &[(HEADER, driver.as_str())],
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("already another"), "{body}");

    let (signer, on_device, name): (uuid::Uuid, Option<uuid::Uuid>, String) = sqlx::query_as(
        "SELECT signer_id, device_id, typed_name FROM task_signature WHERE task_id = $1::uuid",
    )
    .bind(&task_id)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(signer.to_string(), driver_id);
    assert_eq!(on_device.map(|d| d.to_string()), Some(device_id));
    assert_eq!(name, "A. Driver");
    // Kept unchanged, and named in the audit log of the completion.
    assert!(
        sqlx::query("UPDATE task_signature SET typed_name = 'someone else'")
            .execute(&t.pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM task_signature")
            .execute(&t.pool)
            .await
            .is_err()
    );
    let audited = t
        .count(
            "SELECT count(*) FROM audit_subject s JOIN audit_log l ON l.id = s.audit_id
             WHERE s.resource = 'task_signature' AND l.command = 'task.complete'",
        )
        .await;
    assert_eq!(audited, 1);
    let detail = ok(&t, &driver, "task.get", json!({ "id": task_id })).await;
    let completed = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "completed")
        .unwrap();
    assert!(completed["detail"]["signature_id"].is_string(), "{detail}");
    t.stop().await;
}

#[tokio::test]
async fn workforce_is_a_silo_zone_module_tasks_use_by_name() {
    let t = TestApp::start().await;
    let registry = t.kernel.registry();
    assert_eq!(
        registry.zone_of("workforce"),
        Some(erpcraft_kernel::zone::Zone::Silo)
    );
    for name in [
        "workforce.on_shift",
        "workforce.members",
        "workforce.lead_of",
    ] {
        assert!(registry.has_command(name), "{name}");
    }
    let tasks = serde_json::to_value(registry.module("tasks").unwrap()).unwrap();
    assert!(tasks.to_string().contains("workforce"), "{tasks}");
    t.stop().await;
}
