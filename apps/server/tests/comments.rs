//! Comments (#13): one conversation on any record, with rights that
//! follow the record; mentions and followers as events; questions that
//! are resolved; a comment that becomes a task; removal that hides.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

async fn person(t: &TestApp, email: &str, permissions: Value, company: &str) -> (String, String) {
    t.user_with_rules(email, permissions, Some(company)).await
}

async fn ok(t: &TestApp, token: &str, command: &str, input: Value) -> Value {
    let (status, body) = t.command(token, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn events(t: &TestApp, topic: &str, user: &str) -> i64 {
    t.count(&format!(
        "SELECT count(*) FROM outbox_event WHERE topic = '{topic}'
         AND payload->'payload'->>'user_id' = '{user}'"
    ))
    .await
}

#[tokio::test]
async fn the_conversation_follows_the_records_rights() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let machine = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "M1", "name": "M1" }),
        )
        .await;
    let (writer, writer_id) = person(
        &t,
        "writer@example.com",
        json!(["warehouse:read", "comment:post"]),
        &c.id,
    )
    .await;
    let (reader, reader_id) =
        person(&t, "reader@example.com", json!(["warehouse:read"]), &c.id).await;
    let (outsider, outsider_id) = person(
        &t,
        "outsider@example.com",
        json!(["item:read", "comment:post"]),
        &c.id,
    )
    .await;
    let on = |body: &str| json!({ "resource": "warehouse", "record_id": machine, "body": body });

    let first = ok(&t, &writer, "comment.post", on("The guard is loose")).await;
    assert_eq!(first["author_id"], json!(writer_id));
    assert_eq!(first["company_id"], json!(c.id));

    // A reader reads, but does not post without comment:post.
    let thread = ok(
        &t,
        &reader,
        "comment.list",
        json!({ "resource": "warehouse", "record_id": machine }),
    )
    .await;
    assert_eq!(thread["items"].as_array().unwrap().len(), 1);
    let (status, body) = t.command(&reader, "comment.post", on("me too")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Who may not read the record sees nothing of it: the same answers as
    // for a record that does not exist.
    let missing = json!({ "resource": "warehouse", "record_id": uuid::Uuid::new_v4() });
    let (status, hidden) = t
        .command(
            &outsider,
            "comment.list",
            json!({ "resource": "warehouse", "record_id": machine }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, absent) = t.command(&outsider, "comment.list", missing).await;
    assert_eq!(hidden, absent);
    let (status, _) = t
        .command(&outsider, "comment.get", json!({ "id": id(&first) }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t.command(&outsider, "comment.post", on("hello")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Mentioning someone who may not read the record is refused.
    let (status, body) = t
        .command(&writer, "comment.post", on(&format!("@{outsider_id} look")))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "mentions");

    // A mention is an event for that person; the reader follows the
    // record and hears of the next comment.
    let mention = ok(
        &t,
        &writer,
        "comment.post",
        on(&format!("@{reader_id} can you look?")),
    )
    .await;
    assert_eq!(mention["mentions"], json!([reader_id]));
    assert_eq!(events(&t, "comments.mentioned", &reader_id).await, 1);
    ok(
        &t,
        &reader,
        "comment.follow",
        json!({ "resource": "warehouse", "record_id": machine }),
    )
    .await;
    ok(&t, &writer, "comment.post", on("Fixed it")).await;
    assert_eq!(events(&t, "comments.replied", &reader_id).await, 1);
    assert_eq!(
        events(&t, "comments.replied", &writer_id).await,
        0,
        "not the author"
    );
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM outbox_event WHERE topic = 'comments.replied' LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(
        !payload.to_string().contains("Fixed it"),
        "no text in the event: {payload}"
    );
    ok(
        &t,
        &reader,
        "comment.unfollow",
        json!({ "resource": "warehouse", "record_id": machine }),
    )
    .await;
    ok(&t, &writer, "comment.post", on("And oiled it")).await;
    assert_eq!(events(&t, "comments.replied", &reader_id).await, 1);

    // Unfollowing again changes nothing, and publishes nothing.
    let unfollows = "SELECT count(*) FROM outbox_event WHERE topic = 'comment.unfollow'";
    let before = t.count(unfollows).await;
    ok(
        &t,
        &reader,
        "comment.unfollow",
        json!({ "resource": "warehouse", "record_id": machine }),
    )
    .await;
    assert_eq!(t.count(unfollows).await, before);
    // Unfollowing a record one may not read answers as one that does not
    // exist.
    let (status, hidden) = t
        .command(
            &outsider,
            "comment.unfollow",
            json!({ "resource": "warehouse", "record_id": machine }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
    let (_, absent) = t
        .command(
            &outsider,
            "comment.unfollow",
            json!({ "resource": "warehouse", "record_id": uuid::Uuid::new_v4() }),
        )
        .await;
    assert_eq!(hidden, absent);
    t.stop().await;
}

#[tokio::test]
async fn questions_are_resolved_removal_hides_and_a_comment_becomes_a_task() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let machine = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "M1", "name": "M1" }),
        )
        .await;
    let (writer, writer_id) = person(
        &t,
        "writer@example.com",
        json!(["warehouse:read", "comment:post", "task:create"]),
        &c.id,
    )
    .await;
    let (other, _) = person(
        &t,
        "other@example.com",
        json!(["warehouse:read", "comment:post"]),
        &c.id,
    )
    .await;
    let question = ok(
        &t,
        &writer,
        "comment.post",
        json!({ "resource": "warehouse", "record_id": machine, "body": "Who has the key?",
                "question": true }),
    )
    .await;
    let answer = ok(
        &t,
        &other,
        "comment.post",
        json!({ "resource": "warehouse", "record_id": machine, "body": "The night shift",
                "parent_id": id(&question) }),
    )
    .await;
    assert_eq!(answer["parent_id"], question["id"]);
    let thread = ok(
        &t,
        &writer,
        "comment.list",
        json!({ "resource": "warehouse", "record_id": machine }),
    )
    .await;
    assert_eq!(thread["open_questions"], 1);
    assert_eq!(thread["following"], true);

    // Only the asker resolves it (or a manager); an answer is no question.
    let (status, _) = t
        .command(&other, "comment.resolve", json!({ "id": id(&question) }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = t
        .command(&other, "comment.resolve", json!({ "id": id(&answer) }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let resolved = ok(
        &t,
        &writer,
        "comment.resolve",
        json!({ "id": id(&question) }),
    )
    .await;
    assert_eq!(resolved["resolved_by"], json!(writer_id));

    // Removing hides the text and keeps the place.
    let (status, _) = t
        .command(&writer, "comment.remove", json!({ "id": id(&answer) }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "only its author");
    let removed = ok(&t, &other, "comment.remove", json!({ "id": id(&answer) })).await;
    assert!(removed["body"].is_null());
    let thread = ok(
        &t,
        &writer,
        "comment.list",
        json!({ "resource": "warehouse", "record_id": machine }),
    )
    .await;
    assert_eq!(thread["items"].as_array().unwrap().len(), 2);
    assert!(thread["items"][1]["body"].is_null());
    assert!(thread["items"][1]["removed_at"].is_string());
    let kept = t
        .count(&format!(
            "SELECT count(*) FROM comment WHERE id = '{}' AND body = 'The night shift'",
            id(&answer)
        ))
        .await;
    assert_eq!(kept, 1);

    // A comment becomes a task, through task.create, once.
    let made = ok(
        &t,
        &writer,
        "comment.to_task",
        json!({ "id": id(&question), "assign_to": { "kind": "user", "user_id": writer_id } }),
    )
    .await;
    assert_eq!(made["task"]["title"], "Who has the key?");
    assert_eq!(made["task"]["record_id"], json!(machine));
    assert_eq!(made["comment"]["task_id"], made["task"]["id"]);
    let (status, _) = t
        .command(
            &writer,
            "comment.to_task",
            json!({ "id": id(&question), "assign_to": { "kind": "user", "user_id": writer_id } }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Who may not make tasks cannot make one this way either.
    let other_comment = ok(
        &t,
        &other,
        "comment.post",
        json!({ "resource": "warehouse", "record_id": machine, "body": "Order a spare" }),
    )
    .await;
    let (status, _) = t
        .command(
            &other,
            "comment.to_task",
            json!({ "id": id(&other_comment), "assign_to": { "kind": "user", "user_id": writer_id } }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    t.stop().await;
}
