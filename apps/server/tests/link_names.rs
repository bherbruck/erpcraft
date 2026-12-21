//! Links show the name of the record they name, through the registry,
//! whatever module keeps it; when that module is absent or off, the link
//! keeps its id and reads "not available".

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::common::{self, TestApp};

async fn ok(t: &TestApp, token: &str, name: &str, input: Value) -> Value {
    let (status, body) = t.command(token, name, input).await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

async fn names(t: &TestApp, token: &str, input: Value) -> Vec<Value> {
    ok(t, token, "link.names", input).await["items"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn links_show_names_and_hold_their_ids_when_the_module_is_not_there() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let w = t
        .create(
            "warehouse",
            json!({ "company_id": a.id, "code": "MAIN", "name": "Main store" }),
        )
        .await;
    ok(
        &t,
        &t.admin,
        "record_type.define",
        json!({
            "name": "x_ref.site", "label": "Site",
            "fields": [{ "name": "code", "label": "Code", "kind": "text" }],
            "display_fields": ["code"],
        }),
    )
    .await;
    let site = common::id(
        &ok(
            &t,
            &t.admin,
            "record.create",
            json!({ "type": "x_ref.site", "company_id": a.id, "custom": { "code": "North" } }),
        )
        .await,
    );
    let nobody = uuid::Uuid::new_v4().to_string();

    // An entity of another module: its display fields.
    let got = names(
        &t,
        &t.admin,
        json!({ "resource": "warehouse", "ids": [w, nobody], "company_id": a.id }),
    )
    .await;
    assert_eq!(got[0]["available"], true);
    assert!(
        got[0]["label"].as_str().unwrap().contains("MAIN"),
        "{got:?}"
    );
    assert_eq!(got[1]["available"], false);
    assert_eq!(got[1]["label"], "not available");
    assert_eq!(got[1]["id"], nobody, "the id holds");

    // A record type: its display fields; off for the company, not shown.
    let got = names(
        &t,
        &t.admin,
        json!({ "resource": "x_ref.site", "ids": [site], "company_id": a.id }),
    )
    .await;
    assert_eq!(got[0]["label"], "North");
    ok(
        &t,
        &t.admin,
        "module.disable",
        json!({ "module": "x_ref", "company_id": a.id }),
    )
    .await;
    let got = names(
        &t,
        &t.admin,
        json!({ "resource": "x_ref.site", "ids": [site] }),
    )
    .await;
    assert_eq!(got[0]["available"], false, "{got:?}");
    assert_eq!(got[0]["label"], "not available");
    assert_eq!(got[0]["id"], site);
    ok(
        &t,
        &t.admin,
        "module.enable",
        json!({ "module": "x_ref", "company_id": a.id }),
    )
    .await;

    // A module this installation does not have: ids hold, nothing more.
    let got = names(
        &t,
        &t.admin,
        json!({ "resource": "absent_thing", "ids": [site] }),
    )
    .await;
    assert_eq!(got[0]["available"], false);
    assert_eq!(got[0]["id"], site);

    // A record the reader may not read reads the same as one that is not.
    let clerk = t
        .user_with_role("clerk@example.com", &["x_ref.site:read"], &a.id)
        .await;
    let got = names(
        &t,
        &clerk,
        json!({ "resource": "warehouse", "ids": [w, nobody] }),
    )
    .await;
    assert_eq!(
        got[0],
        json!({ "id": w, "available": false, "name": null,
                                "label": "not available" })
    );
    assert_eq!(got[0]["label"], got[1]["label"]);
    let got = names(
        &t,
        &clerk,
        json!({ "resource": "x_ref.site", "ids": [site] }),
    )
    .await;
    assert_eq!(got[0]["label"], "North");

    let many: Vec<String> = (0..201).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    let (status, _) = t
        .command(
            &t.admin,
            "link.names",
            json!({ "resource": "warehouse", "ids": many }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    t.stop().await;
}

/// A link field whose target's module is gone keeps its value for its
/// readers, instead of showing them nothing.
#[tokio::test]
async fn a_link_to_a_module_that_is_gone_keeps_its_id() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    ok(
        &t,
        &t.admin,
        "record_type.define",
        json!({
            "name": "x_ref.visit", "label": "Visit",
            "fields": [{ "name": "note", "label": "Note", "kind": "text" }],
        }),
    )
    .await;
    // A field defined while a module was installed that is no longer.
    sqlx::query(
        "INSERT INTO custom_field (id, resource, name, label, kind, settings)
         VALUES (gen_random_uuid(), 'x_ref.visit', 'machine', 'Machine', 'link',
                 '{\"target\": \"absent_machine\"}')",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    let held = uuid::Uuid::new_v4().to_string();
    let visit = common::id(
        &ok(
            &t,
            &t.admin,
            "record.create",
            json!({ "type": "x_ref.visit", "company_id": a.id, "custom": { "note": "n" } }),
        )
        .await,
    );
    sqlx::query("UPDATE custom_record SET custom = custom || jsonb_build_object('machine', $1::text) WHERE id = $2::uuid")
        .bind(&held)
        .bind(&visit)
        .execute(&t.pool)
        .await
        .unwrap();
    // Servers look for changed definitions at most once a second.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let clerk = t
        .user_with_role("clerk@example.com", &["x_ref.visit:read"], &a.id)
        .await;
    let got = ok(
        &t,
        &clerk,
        "record.get",
        json!({ "type": "x_ref.visit", "id": visit }),
    )
    .await;
    assert_eq!(got["custom"]["machine"], held, "{got}");
    let shown = names(
        &t,
        &clerk,
        json!({ "resource": "absent_machine", "ids": [held] }),
    )
    .await;
    assert_eq!(shown[0]["label"], "not available");
    t.stop().await;
}
