//! Silo-zone modules turned off for one company: a module's own command
//! counts as a write to that module, whatever record it names; commands on
//! one record of a module's own tables find the record's company through
//! `Module::owned_resources`, so they work in every other company; and a
//! task closes itself in a company where tasks are on.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use erpcraft_kernel::outbox;
use serde_json::{Value, json};

async fn deliver(t: &TestApp) {
    for _ in 0..20 {
        if outbox::deliver_batch(&t.kernel, 100).await.unwrap().total() == 0 {
            return;
        }
    }
}

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

fn turned_off(command: &str, status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::CONFLICT, "{command}: {body}");
    assert!(body.to_string().contains("turned off"), "{command}: {body}");
}

async fn disable(t: &TestApp, module: &str, company: &str) {
    ok(
        t,
        "module.disable",
        json!({ "module": module, "company_id": company }),
    )
    .await;
}

async fn warehouse(t: &TestApp, company: &str, code: &str) -> String {
    t.create(
        "warehouse",
        json!({ "company_id": company, "code": code, "name": code }),
    )
    .await
}

#[tokio::test]
async fn a_comment_on_another_modules_record_is_a_write_to_comments() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("OTHER", "USD").await;
    let in_a = warehouse(&t, &a.id, "WA").await;
    let in_b = warehouse(&t, &b.id, "WB").await;
    disable(&t, "comments", &a.id).await;

    // Naming a warehouse does not make the comment a write to the
    // warehouse's module, which cannot be turned off.
    let (status, body) = t
        .command(
            &t.admin,
            "comment.post",
            json!({ "resource": "warehouse", "record_id": in_a, "body": "Loose guard" }),
        )
        .await;
    turned_off("comment.post", status, &body);
    // In the other company comments are on.
    ok(
        &t,
        "comment.post",
        json!({ "resource": "warehouse", "record_id": in_b, "body": "Loose guard" }),
    )
    .await;
    // The warehouse itself is still changed as ever.
    ok(
        &t,
        "entity.update",
        json!({ "entity": "warehouse", "id": in_a, "data": { "name": "Renamed" } }),
    )
    .await;
    t.stop().await;
}

#[tokio::test]
async fn commands_on_one_record_work_in_every_company_but_the_one_turned_off() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("OTHER", "USD").await;
    let me = t.kernel.authenticate(&t.admin).await.unwrap().user_id;
    let assign = json!({ "kind": "user", "user_id": me });

    // Records in both companies, made while everything is on.
    let mut tasks = vec![];
    let mut comments = vec![];
    let mut subscriptions = vec![];
    for company in [&a.id, &b.id] {
        let task = ok(
            &t,
            "task.create",
            json!({ "company_id": company, "title": "Count", "assign_to": assign }),
        )
        .await;
        tasks.push(id(&task));
        let place = warehouse(&t, company, &format!("W{}", tasks.len())).await;
        let comment = ok(
            &t,
            "comment.post",
            json!({ "resource": "warehouse", "record_id": place, "body": "Note" }),
        )
        .await;
        comments.push(id(&comment));
        let subscription = ok(
            &t,
            "subscription.create",
            json!({ "company_id": company, "topic": "warehouse.*" }),
        )
        .await;
        subscriptions.push(id(&subscription));
    }
    for module in ["tasks", "comments", "notifications"] {
        disable(&t, module, &a.id).await;
    }

    // Company A: refused, by the record's company.
    let (status, body) = t
        .command(&t.admin, "task.claim", json!({ "id": tasks[0] }))
        .await;
    turned_off("task.claim", status, &body);
    let (status, body) = t
        .command(&t.admin, "comment.remove", json!({ "id": comments[0] }))
        .await;
    turned_off("comment.remove", status, &body);
    let (status, body) = t
        .command(
            &t.admin,
            "subscription.delete",
            json!({ "id": subscriptions[0] }),
        )
        .await;
    turned_off("subscription.delete", status, &body);

    // Company B: the same commands work, though nothing in the input
    // names a company.
    ok(&t, "task.claim", json!({ "id": tasks[1] })).await;
    ok(&t, "task.complete", json!({ "id": tasks[1] })).await;
    ok(&t, "comment.remove", json!({ "id": comments[1] })).await;
    ok(&t, "subscription.delete", json!({ "id": subscriptions[1] })).await;

    // A task closes itself in company B: task.satisfy finds its company
    // through the task.
    let draft = t.draft(&t.admin, &b, "10.00").await;
    let closing = ok(
        &t,
        "task.create",
        json!({ "company_id": b.id, "title": "Post it", "resource": "journal_entry",
                "record_id": id(&draft), "assign_to": assign,
                "close_command": "journal_entry.post" }),
    )
    .await;
    ok(&t, "journal_entry.post", json!({ "id": id(&draft) })).await;
    deliver(&t).await;
    let task = ok(&t, "task.get", json!({ "id": id(&closing) })).await;
    assert_eq!(task["state"], "done", "{task}");
    t.stop().await;
}
