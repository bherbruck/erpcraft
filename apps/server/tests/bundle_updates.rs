//! Bundles over time: a new version keeps what the company changed, with
//! a choice per conflict, and removing a bundle takes away what it added
//! without deleting any data.

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::common::{self, TestApp};

const TICKET: &str = "x_ops.ticket";

async fn ok(t: &TestApp, token: &str, name: &str, input: Value) -> Value {
    let (status, body) = t.command(token, name, input).await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

/// A bundle of a record type, a field of a built-in entity, a view and a
/// wire of one company.
fn bundle(version: &str, type_label: &str, field_label: &str, extra_field: bool) -> Value {
    let mut fields = vec![
        json!({ "name": "title", "label": "Title", "kind": "text", "required": true }),
        json!({ "name": "priority", "label": "Priority", "kind": "choice",
                "settings": { "options": [{ "value": "low" }, { "value": "high" }] } }),
    ];
    if extra_field {
        fields.push(json!({ "name": "due", "label": "Due", "kind": "date" }));
    }
    json!({
        "format": "erpcraft.bundle",
        "format_version": 1,
        "name": "ops",
        "version": version,
        "record_types": [{
            "name": TICKET,
            "label": type_label,
            "fields": fields,
            "display_fields": ["title"],
            "states": [{ "name": "open" }, { "name": "done" }],
            "transitions": [{ "from": ["open"], "to": "done" }],
        }],
        "custom_fields": [{
            "resource": "item",
            "field": { "name": "grade", "label": field_label, "kind": "text" },
        }],
        "saved_views": [{
            "resource": TICKET, "name": "Open tickets", "view_type": "board",
            "definition": { "columns": ["custom.title"] },
        }],
        "wires": [{
            "code": "ops.follow_up",
            "topic": "x_ops.ticket.created",
            "command": "task.create",
            "input": { "company_id": "$company", "resource": TICKET },
            "mapping": {
                "record_id": { "from": "payload.id" },
                "title": { "expr": "'Follow up'" },
                "assign_to.kind": { "expr": "'user'" },
                "assign_to.user_id": { "from": "user_id" },
            },
            "per_company": true,
        }],
    })
}

async fn preview(t: &TestApp, bundle: &Value, company: &str, choices: Value) -> Value {
    ok(
        t,
        &t.admin,
        "bundle.preview",
        json!({ "bundle": bundle, "company_id": company, "choices": choices }),
    )
    .await
}

async fn apply(t: &TestApp, bundle: &Value, company: &str, choices: Value) -> Value {
    let plan = preview(t, bundle, company, choices.clone()).await;
    ok(
        t,
        &t.admin,
        "bundle.apply",
        json!({ "bundle": bundle, "company_id": company, "choices": choices,
                "digest": plan["digest"] }),
    )
    .await
}

fn item<'a>(plan: &'a Value, kind: &str) -> &'a Value {
    plan["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} in {plan}"))
}

async fn grade_label(t: &TestApp) -> String {
    sqlx::query_scalar("SELECT label FROM custom_field WHERE resource = 'item' AND name = 'grade'")
        .fetch_one(&t.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_update_keeps_what_the_company_changed_unless_told_otherwise() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let v1 = bundle("1.0.0", "Ticket", "Grade", false);
    let applied = apply(&t, &v1, &a.id, json!({})).await;
    assert_eq!(applied["adds"], 4, "{applied}");
    assert_eq!(
        t.count("SELECT count(*) FROM bundle_item WHERE bundle = 'ops'")
            .await,
        4
    );
    let installed: String =
        sqlx::query_scalar("SELECT version FROM bundle_install WHERE name = 'ops'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(installed, "1.0.0");

    // The company renames the field and turns the wire off.
    let field_id: String = sqlx::query_scalar(
        "SELECT id::text FROM custom_field WHERE resource = 'item' AND name = 'grade'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    ok(
        &t,
        &t.admin,
        "custom_field.update",
        json!({ "id": field_id, "label": "Quality grade" }),
    )
    .await;
    let wire_id: String =
        sqlx::query_scalar("SELECT id::text FROM wire WHERE code = 'ops.follow_up.acme'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    ok(
        &t,
        &t.admin,
        "wire.update",
        json!({ "id": wire_id, "active": false }),
    )
    .await;

    // The same version again: what was changed here is a conflict, kept.
    let plan = preview(&t, &v1, &a.id, json!({})).await;
    assert_eq!(plan["installed_version"], "1.0.0");
    assert_eq!(plan["conflicts"], 2, "{plan}");
    assert_eq!(plan["changes"], 0, "{plan}");
    let field = item(&plan, "custom_field");
    assert_eq!(field["action"], "conflict");
    assert_eq!(field["changed_here"], json!(["label"]));
    assert_eq!(field["choice"], "keep_mine");
    let again = ok(
        &t,
        &t.admin,
        "bundle.apply",
        json!({ "bundle": v1, "company_id": a.id, "digest": plan["digest"] }),
    )
    .await;
    assert_eq!(again["applied_id"], Value::Null, "nothing to do: {again}");
    assert_eq!(grade_label(&t).await, "Quality grade");

    // Version 2 renames the type, adds a field and renames the field too.
    let v2 = bundle("2.0.0", "Service ticket", "Grade (A-C)", true);
    let plan = preview(&t, &v2, &a.id, json!({})).await;
    let ty = item(&plan, "record_type");
    assert_eq!(ty["action"], "change", "untouched here: {plan}");
    assert_eq!(ty["changes"], json!(["fields.due", "label"]));
    let field = item(&plan, "custom_field");
    assert_eq!(field["action"], "conflict");
    assert_eq!(field["changes"], json!(["label"]));
    assert_eq!(field["changed_here"], json!(["label"]));
    assert_eq!(item(&plan, "saved_view")["action"], "same");
    assert_eq!(item(&plan, "wire")["action"], "conflict");

    // A choice that names no conflict is a mistake.
    let (status, body) = t
        .command(
            &t.admin,
            "bundle.preview",
            json!({ "bundle": v2, "company_id": a.id,
                    "choices": { "saved_view:x_ops.ticket/Open tickets": "take_theirs" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "choices");

    // The digest covers the choices: one previewed keeping cannot apply
    // taking theirs.
    let take = json!({ "custom_field:item.grade": "take_theirs" });
    let (status, body) = t
        .command(
            &t.admin,
            "bundle.apply",
            json!({ "bundle": v2, "company_id": a.id, "choices": take,
                    "digest": plan["digest"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Keep mine: the type takes the new version, the field stays.
    let applied = ok(
        &t,
        &t.admin,
        "bundle.apply",
        json!({ "bundle": v2, "company_id": a.id, "digest": plan["digest"] }),
    )
    .await;
    assert_eq!(applied["version"], "2.0.0");
    let ty = ok(&t, &t.admin, "record_type.get", json!({ "name": TICKET })).await;
    assert_eq!(ty["label"], "Service ticket");
    assert!(
        ty["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "due")
    );
    assert_eq!(grade_label(&t).await, "Quality grade");
    let active: bool =
        sqlx::query_scalar("SELECT active FROM wire WHERE code = 'ops.follow_up.acme'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert!(!active, "the wire stays off");

    // Take theirs: the field becomes the bundle's.
    let applied = apply(&t, &v2, &a.id, take.clone()).await;
    assert!(applied["applied_id"].is_string(), "{applied}");
    assert_eq!(grade_label(&t).await, "Grade (A-C)");
    let plan = preview(&t, &v2, &a.id, json!({})).await;
    assert_eq!(item(&plan, "custom_field")["action"], "same", "{plan}");
    assert_eq!(plan["conflicts"], 1, "only the wire: {plan}");
    t.stop().await;
}

#[tokio::test]
async fn removing_a_bundle_takes_away_its_definitions_and_keeps_the_data() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let v1 = bundle("1.0.0", "Ticket", "Grade", false);
    apply(&t, &v1, &a.id, json!({})).await;
    let rec = ok(
        &t,
        &t.admin,
        "record.create",
        json!({ "type": TICKET, "company_id": a.id, "custom": { "title": "Leak" } }),
    )
    .await;
    let rec_id = common::id(&rec);
    // The company makes the field its own.
    let field_id: String = sqlx::query_scalar(
        "SELECT id::text FROM custom_field WHERE resource = 'item' AND name = 'grade'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    ok(
        &t,
        &t.admin,
        "custom_field.update",
        json!({ "id": field_id, "help": "A to C" }),
    )
    .await;

    let plan = ok(
        &t,
        &t.admin,
        "bundle.preview_remove",
        json!({ "name": "ops", "company_id": a.id }),
    )
    .await;
    assert_eq!(plan["removes"], 3, "{plan}");
    assert_eq!(plan["kept"], 1, "{plan}");
    let field = item(&plan, "custom_field");
    assert_eq!(field["action"], "keep");
    assert_eq!(field["changed_here"], json!(["help"]));
    assert_eq!(item(&plan, "record_type")["detail"], "archive");
    assert_eq!(item(&plan, "wire")["detail"], "turn_off");
    // Previewing changed nothing.
    assert_eq!(t.count("SELECT count(*) FROM saved_view").await, 1);

    let (status, body) = t
        .command(
            &t.admin,
            "bundle.remove",
            json!({ "name": "ops", "company_id": a.id, "digest": "0" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let removed = ok(
        &t,
        &t.admin,
        "bundle.remove",
        json!({ "name": "ops", "company_id": a.id, "digest": plan["digest"] }),
    )
    .await;
    assert!(removed["applied_id"].is_string());

    // The record stays readable; none is made or changed.
    let got = ok(
        &t,
        &t.admin,
        "record.get",
        json!({ "type": TICKET, "id": rec_id }),
    )
    .await;
    assert_eq!(got["custom"]["title"], "Leak");
    let list = ok(&t, &t.admin, "record.list", json!({ "type": TICKET })).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let (status, body) = t
        .command(
            &t.admin,
            "record.create",
            json!({ "type": TICKET, "company_id": a.id, "custom": { "title": "New" } }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("archived"), "{body}");
    let ty = ok(&t, &t.admin, "record_type.get", json!({ "name": TICKET })).await;
    assert!(ty["archived_at"].is_string(), "{ty}");
    // The field changed here is the company's; the wire is off, its log
    // kept; the view is gone.
    assert_eq!(
        t.count("SELECT count(*) FROM custom_field WHERE name = 'grade' AND NOT hidden")
            .await,
        1
    );
    assert_eq!(
        t.count("SELECT count(*) FROM wire WHERE code = 'ops.follow_up.acme' AND NOT active")
            .await,
        1
    );
    assert_eq!(t.count("SELECT count(*) FROM saved_view").await, 0);
    assert_eq!(t.count("SELECT count(*) FROM bundle_install").await, 0);
    assert_eq!(t.count("SELECT count(*) FROM bundle_item").await, 0);
    let (status, _) = t
        .command(
            &t.admin,
            "bundle.preview_remove",
            json!({ "name": "ops", "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Applying it again brings the type back.
    let plan = preview(&t, &v1, &a.id, json!({})).await;
    let ty = item(&plan, "record_type");
    assert_eq!(ty["action"], "change", "{plan}");
    assert_eq!(ty["changes"], json!(["archived"]));
    apply(&t, &v1, &a.id, json!({})).await;
    ok(
        &t,
        &t.admin,
        "record.create",
        json!({ "type": TICKET, "company_id": a.id, "custom": { "title": "Again" } }),
    )
    .await;
    t.stop().await;
}

#[tokio::test]
async fn removing_from_one_company_keeps_what_another_still_uses() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    let v1 = bundle("1.0.0", "Ticket", "Grade", false);
    apply(&t, &v1, &a.id, json!({})).await;
    apply(&t, &v1, &b.id, json!({})).await;
    let plan = ok(
        &t,
        &t.admin,
        "bundle.preview_remove",
        json!({ "name": "ops", "company_id": a.id }),
    )
    .await;
    let wire = item(&plan, "wire");
    assert_eq!(wire["key"], "ops.follow_up.acme");
    assert_eq!(wire["action"], "remove");
    assert_eq!(item(&plan, "record_type")["action"], "keep");
    assert_eq!(
        item(&plan, "record_type")["detail"],
        "still installed for another company"
    );
    ok(
        &t,
        &t.admin,
        "bundle.remove",
        json!({ "name": "ops", "company_id": a.id, "digest": plan["digest"] }),
    )
    .await;
    // Beta's wire and the shared type are untouched.
    assert_eq!(
        t.count("SELECT count(*) FROM wire WHERE code = 'ops.follow_up.beta' AND active")
            .await,
        1
    );
    ok(
        &t,
        &t.admin,
        "record.create",
        json!({ "type": TICKET, "company_id": b.id, "custom": { "title": "Fine" } }),
    )
    .await;
    // Who may not manage bundles may not remove one.
    let clerk = t
        .user_with_role("clerk@example.com", &["x_ops.ticket:read"], &b.id)
        .await;
    let (status, _) = t
        .command(
            &clerk,
            "bundle.preview_remove",
            json!({ "name": "ops", "company_id": b.id }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    t.stop().await;
}

/// A bundle applied before what it installed was recorded item by item
/// (kernel 0040): an item that differs from the new version may have been
/// changed here, so it is a conflict kept unless chosen otherwise.
#[tokio::test]
async fn an_update_of_an_install_with_nothing_recorded_keeps_what_differs() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let v1 = bundle("1.0.0", "Ticket", "Grade", false);
    apply(&t, &v1, &a.id, json!({})).await;
    // As an install from before items were recorded leaves it.
    sqlx::query("DELETE FROM bundle_item WHERE bundle = 'ops'")
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM bundle_install WHERE name = 'ops'")
        .execute(&t.pool)
        .await
        .unwrap();
    let field_id: String = sqlx::query_scalar(
        "SELECT id::text FROM custom_field WHERE resource = 'item' AND name = 'grade'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    ok(
        &t,
        &t.admin,
        "custom_field.update",
        json!({ "id": field_id, "label": "Quality grade" }),
    )
    .await;

    let v2 = bundle("2.0.0", "Service ticket", "Grade (A-C)", true);
    let plan = preview(&t, &v2, &a.id, json!({})).await;
    assert_eq!(plan["changes"], 0, "{plan}");
    let field = item(&plan, "custom_field");
    assert_eq!(field["action"], "conflict", "{plan}");
    assert_eq!(field["changed_here"], json!(["not recorded"]));
    assert_eq!(field["choice"], "keep_mine");
    assert_eq!(item(&plan, "record_type")["action"], "conflict", "{plan}");
    assert_eq!(item(&plan, "saved_view")["action"], "same", "{plan}");
    apply(&t, &v2, &a.id, json!({})).await;
    assert_eq!(grade_label(&t).await, "Quality grade");
    let ty = ok(&t, &t.admin, "record_type.get", json!({ "name": TICKET })).await;
    assert_eq!(ty["label"], "Ticket", "kept as it is here");

    // Taking theirs for one takes the new version of it.
    let take = json!({ "record_type:x_ops.ticket": "take_theirs" });
    apply(&t, &v2, &a.id, take).await;
    let ty = ok(&t, &t.admin, "record_type.get", json!({ "name": TICKET })).await;
    assert_eq!(ty["label"], "Service ticket");
    assert_eq!(grade_label(&t).await, "Quality grade");
    t.stop().await;
}
