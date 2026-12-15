//! Saved views: a list's columns, filters, sort and grouping kept on the
//! server under a name, private to the one who made it or shared with
//! roles, laid out as a table, a board by state or a calendar by date.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use serde_json::{Value, json};

async fn role_of(t: &TestApp, user_id: &str) -> String {
    let role: uuid::Uuid =
        sqlx::query_scalar("SELECT role_id FROM role_assignment WHERE user_id = $1::uuid LIMIT 1")
            .bind(user_id)
            .fetch_one(&t.pool)
            .await
            .unwrap();
    role.to_string()
}

fn names(list: &Value) -> Vec<String> {
    let mut names: Vec<String> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

async fn list(t: &TestApp, token: &str) -> Value {
    let (status, list) = t
        .command(token, "view.list", json!({ "resource": "journal_entry" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list
}

#[tokio::test]
async fn a_view_is_private_until_shared_with_a_role() {
    let t = TestApp::start().await;
    let rules = json!(["journal_entry:read"]);
    let (alice, _) = t
        .user_with_rules("alice@example.com", rules.clone(), None)
        .await;
    let (bob, bob_id) = t.user_with_rules("bob@example.com", rules, None).await;

    let (status, view) = t
        .command(
            &alice,
            "view.save",
            json!({ "resource": "journal_entry", "name": "Drafts",
                    "columns": ["number", "doc_date", "memo"],
                    "filters": { "status": "draft" }, "sort": ["-doc_date"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["view_type"], json!("table"));
    assert_eq!(view["mine"], json!(true));
    assert_eq!(view["filters"], json!({ "status": "draft" }));
    let view_id = id(&view);

    // Bob sees nothing of it, and cannot tell it exists.
    assert!(names(&list(&t, &bob).await).is_empty());
    let (status, hidden) = t
        .command(&bob, "view.delete", json!({ "id": view_id }))
        .await;
    let (_, missing) = t
        .command(
            &bob,
            "view.delete",
            json!({ "id": "00000000-0000-0000-0000-000000000001" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{hidden}");
    assert_eq!(hidden, missing);

    // Sharing takes view:share; the administrator shares it with Bob's role.
    let bob_role = role_of(&t, &bob_id).await;
    let (status, body) = t
        .command(
            &alice,
            "view.save",
            json!({ "id": view_id, "resource": "journal_entry", "name": "Drafts",
                    "shared_with_roles": [bob_role] }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "view.save",
            json!({ "resource": "journal_entry", "name": "Team drafts",
                    "filters": { "status": "draft" }, "shared_with_roles": [bob_role] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shared = list(&t, &bob).await;
    assert_eq!(names(&shared), ["Team drafts"]);
    assert_eq!(shared["items"][0]["mine"], json!(false));
    // Bob may use it, not change it.
    let (status, body) = t
        .command(
            &bob,
            "view.save",
            json!({ "id": shared["items"][0]["id"], "resource": "journal_entry", "name": "Mine now" }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // Names are unique per person and list.
    let (status, body) = t
        .command(
            &alice,
            "view.save",
            json!({ "resource": "journal_entry", "name": "Drafts" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = t
        .command(&alice, "view.delete", json!({ "id": view_id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(names(&list(&t, &alice).await).is_empty());
    t.stop().await;
}

#[tokio::test]
async fn a_view_names_only_what_its_list_has() {
    let t = TestApp::start().await;
    let (status, body) = t
        .command(
            &t.admin,
            "custom_field.create",
            json!({ "resource": "journal_entry", "name": "due_on", "label": "Due on",
                    "kind": "date" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let save = |input: Value| {
        let t = &t;
        async move { t.command(&t.admin, "view.save", input).await }
    };

    // A board is laid out by the document's state.
    let (status, board) = save(json!({ "resource": "journal_entry", "name": "Board",
                                       "view_type": "board", "columns": ["number", "custom.due_on"] }))
    .await;
    assert_eq!(status, StatusCode::OK, "{board}");
    assert_eq!(board["group_by"], json!("status"));
    // A calendar by a date, its own or a custom one.
    let (status, calendar) = save(json!({ "resource": "journal_entry", "name": "Due",
                                          "view_type": "calendar", "date_field": "custom.due_on",
                                          "where": "record.custom.due_on != null" }))
    .await;
    assert_eq!(status, StatusCode::OK, "{calendar}");
    assert_eq!(calendar["date_field"], json!("custom.due_on"));

    for (input, field) in [
        (
            json!({ "resource": "journal_entry", "name": "x", "columns": ["nothing"] }),
            "columns",
        ),
        (
            json!({ "resource": "journal_entry", "name": "x", "sort": ["-nothing"] }),
            "sort",
        ),
        (
            json!({ "resource": "journal_entry", "name": "x", "filters": { "nothing": "1" } }),
            "filters",
        ),
        (
            json!({ "resource": "journal_entry", "name": "x", "where": "record.number ==" }),
            "where",
        ),
        (
            json!({ "resource": "journal_entry", "name": "x", "view_type": "calendar" }),
            "date_field",
        ),
        (
            json!({ "resource": "journal_entry", "name": "x", "view_type": "calendar",
                 "date_field": "memo" }),
            "date_field",
        ),
        (json!({ "resource": "nothing", "name": "x" }), "resource"),
    ] {
        let (status, body) = save(input.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{input}: {body}");
        assert_eq!(body["error"]["field"], json!(field), "{input}: {body}");
    }

    // One who may not read the list can neither save nor list its views.
    let (clerk, _) = t
        .user_with_rules("clerk@example.com", json!(["account:read"]), None)
        .await;
    let (status, body) = t
        .command(
            &clerk,
            "view.save",
            json!({ "resource": "journal_entry", "name": "x" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(&clerk, "view.list", json!({ "resource": "journal_entry" }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_list_opens_with_ones_own_default_before_the_roles() {
    let t = TestApp::start().await;
    let (bob, bob_id) = t
        .user_with_rules("bob@example.com", json!(["journal_entry:read"]), None)
        .await;
    let bob_role = role_of(&t, &bob_id).await;
    let (_, team) = t
        .command(
            &t.admin,
            "view.save",
            json!({ "resource": "journal_entry", "name": "Team", "shared_with_roles": [bob_role] }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "view.set_default",
            json!({ "resource": "journal_entry", "view_id": team["id"], "role_id": bob_role }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let default = |list: &Value| {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["default"] == json!(true))
            .map(|v| v["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(default(&list(&t, &bob).await), ["Team"]);

    // Bob's own choice wins; clearing it brings the role's back.
    let (_, own) = t
        .command(
            &bob,
            "view.save",
            json!({ "resource": "journal_entry", "name": "Own" }),
        )
        .await;
    let (status, body) = t
        .command(
            &bob,
            "view.set_default",
            json!({ "resource": "journal_entry", "view_id": own["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["view_id"], own["id"]);
    assert_eq!(default(&list(&t, &bob).await), ["Own"]);
    let (status, body) = t
        .command(
            &bob,
            "view.set_default",
            json!({ "resource": "journal_entry", "view_id": null }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["view_id"], team["id"]);
    // Setting a role's default is not Bob's to do.
    let (status, body) = t
        .command(
            &bob,
            "view.set_default",
            json!({ "resource": "journal_entry", "view_id": own["id"], "role_id": bob_role }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}
