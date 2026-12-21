//! Reminders of tasks for a crew whose crew is gone or empty: a crew that
//! is not there any more stops being asked about, with a note on the task,
//! until the task is reassigned; a crew with nobody in it is not taken as
//! reminded, and is asked about again later.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

async fn ok(t: &TestApp, token: &str, command: &str, input: Value) -> Value {
    let (status, body) = t.command(token, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

/// A person with standing in the company, and their id.
async fn person(t: &TestApp, email: &str, company: &str) -> String {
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
            json!({ "name": format!("role of {email}"), "permissions": ["task:read"] }),
        )
        .await;
    ok(
        t,
        &t.admin,
        "user.assign_role",
        json!({ "user_id": id(&user), "role_id": role, "company_id": company }),
    )
    .await;
    id(&user)
}

/// A task for the crew, due for its reminder.
async fn due_task(t: &TestApp, company: &str, crew: &str) -> String {
    let task = ok(
        t,
        &t.admin,
        "task.create",
        json!({ "company_id": company, "title": "Clear the dock",
                "assign_to": { "kind": "crew", "crew_id": crew },
                "remind_after_minutes": 5 }),
    )
    .await;
    let task = id(&task);
    sqlx::query("UPDATE task SET opened_at = now() - interval '6 minutes' WHERE id = $1::uuid")
        .bind(&task)
        .execute(&t.pool)
        .await
        .unwrap();
    task
}

async fn escalate(t: &TestApp, company: &str) -> Value {
    ok(
        t,
        &t.admin,
        "task.escalate_due",
        json!({ "company_id": company }),
    )
    .await
}

#[tokio::test]
async fn a_gone_crew_stops_with_a_note_until_the_task_is_reassigned() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let member = person(&t, "member@example.com", &c.id).await;
    let crew = t
        .create(
            "crew",
            json!({ "company_id": c.id, "code": "C1", "name": "C1" }),
        )
        .await;
    t.create("crew_member", json!({ "crew_id": crew, "user_id": member }))
        .await;
    let task = due_task(&t, &c.id, &crew).await;
    sqlx::query("DELETE FROM crew WHERE id = $1::uuid")
        .bind(&crew)
        .execute(&t.pool)
        .await
        .unwrap();

    let ran = escalate(&t, &c.id).await;
    assert_eq!(ran["stopped"], 1, "{ran}");
    assert_eq!(ran["reminded"], 0, "{ran}");
    assert_eq!(ran["deferred"], 0, "{ran}");
    let (reminded, retry, stopped): (bool, bool, bool) = sqlx::query_as(
        "SELECT reminded_at IS NOT NULL, remind_retry_at IS NOT NULL,
                remind_stopped_for IS NOT NULL
         FROM task WHERE id = $1::uuid",
    )
    .bind(&task)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(!reminded && !retry && stopped);
    let note: Value = sqlx::query_scalar(
        "SELECT detail FROM task_event WHERE task_id = $1::uuid AND kind = 'remind_stopped'",
    )
    .bind(&task)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(
        note["reason"]
            .as_str()
            .unwrap()
            .contains("crew is not there"),
        "{note}"
    );
    // Not asked about again.
    let ran = escalate(&t, &c.id).await;
    assert_eq!(ran["stopped"], 0, "{ran}");
    assert_eq!(ran["deferred"], 0, "{ran}");

    // Reassigned to a person: the reminder goes out.
    ok(
        &t,
        &t.admin,
        "task.reassign",
        json!({ "id": task, "assign_to": { "kind": "user", "user_id": member } }),
    )
    .await;
    sqlx::query("UPDATE task SET opened_at = now() - interval '6 minutes' WHERE id = $1::uuid")
        .bind(&task)
        .execute(&t.pool)
        .await
        .unwrap();
    let ran = escalate(&t, &c.id).await;
    assert_eq!(ran["reminded"], 1, "{ran}");
    t.stop().await;
}

#[tokio::test]
async fn an_empty_crew_is_not_marked_reminded() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let crew = t
        .create(
            "crew",
            json!({ "company_id": c.id, "code": "EMPTY", "name": "Empty" }),
        )
        .await;
    let task = due_task(&t, &c.id, &crew).await;
    let ran = escalate(&t, &c.id).await;
    assert_eq!(ran["reminded"], 0, "{ran}");
    assert_eq!(ran["deferred"], 1, "{ran}");
    assert_eq!(ran["events"], 0, "{ran}");
    let (reminded, retry): (bool, bool) = sqlx::query_as(
        "SELECT reminded_at IS NOT NULL, remind_retry_at > now() FROM task WHERE id = $1::uuid",
    )
    .bind(&task)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(!reminded, "not reminded");
    assert!(retry, "asked again later");

    // Someone joins, and the wait is over: they are reminded.
    let member = person(&t, "joined@example.com", &c.id).await;
    t.create("crew_member", json!({ "crew_id": crew, "user_id": member }))
        .await;
    sqlx::query(
        "UPDATE task SET remind_retry_at = now() - interval '1 second' WHERE id = $1::uuid",
    )
    .bind(&task)
    .execute(&t.pool)
    .await
    .unwrap();
    let ran = escalate(&t, &c.id).await;
    assert_eq!(ran["reminded"], 1, "{ran}");
    assert_eq!(ran["events"], 1, "{ran}");
    t.stop().await;
}

#[tokio::test]
async fn a_long_overdue_crew_is_asked_about_less_often() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let crew = t
        .create(
            "crew",
            json!({ "company_id": c.id, "code": "LATE", "name": "Late" }),
        )
        .await;
    let task = due_task(&t, &c.id, &crew).await;
    sqlx::query("UPDATE task SET opened_at = now() - interval '10 hours' WHERE id = $1::uuid")
        .bind(&task)
        .execute(&t.pool)
        .await
        .unwrap();
    let ran = escalate(&t, &c.id).await;
    assert_eq!(ran["deferred"], 1, "{ran}");
    assert_eq!(ran["stopped"], 0, "{ran}");
    // Half the time it is overdue, not the shortest wait.
    let (later, within_a_day): (bool, bool) = sqlx::query_as(
        "SELECT remind_retry_at > now() + interval '4 hours',
                remind_retry_at <= now() + interval '1 day'
         FROM task WHERE id = $1::uuid",
    )
    .bind(&task)
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(later && within_a_day);
    t.stop().await;
}
