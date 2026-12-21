//! Bundles: definitions exported from one installation, previewed and
//! applied to a fresh one, idempotently.

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::common::{self, TestApp};

const COMPLAINT: &str = "x_quality.complaint";

async fn ok(t: &TestApp, token: &str, name: &str, input: Value) -> Value {
    let (status, body) = t.command(token, name, input).await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

async fn admin_id(t: &TestApp) -> String {
    sqlx::query_scalar("SELECT id::text FROM app_user WHERE email = $1")
        .bind(common::ADMIN_EMAIL)
        .fetch_one(&t.pool)
        .await
        .unwrap()
}

/// A record type, a field on a built-in entity, a view, a wire of one
/// company, and a policy rule of that company.
async fn source(t: &TestApp, company: &str) {
    ok(
        t,
        &t.admin,
        "record_type.define",
        json!({
            "name": "x_quality.site",
            "label": "Site",
            "fields": [{ "name": "code", "label": "Code", "kind": "text", "required": true }],
            "display_fields": ["code"],
        }),
    )
    .await;
    ok(t, &t.admin, "record_type.define", json!({
        "name": COMPLAINT,
        "label": "Customer complaint",
        "fields": [
            { "name": "title", "label": "Title", "kind": "text", "required": true },
            { "name": "site", "label": "Site", "kind": "link", "settings": { "target": "x_quality.site" } },
            { "name": "severity", "label": "Severity", "kind": "choice",
              "settings": { "options": [{ "value": "low" }, { "value": "high" }] } },
        ],
        "display_fields": ["number", "title"],
        "states": [{ "name": "open" }, { "name": "closed", "editable": false }],
        "transitions": [{ "from": ["open"], "to": "closed", "label": "Close" }],
        "number_prefix": "QC",
    })).await;
    ok(t, &t.admin, "custom_field.create", json!({
        "resource": "item", "name": "shelf_life_days", "label": "Shelf life (days)", "kind": "number",
    })).await;
    ok(
        t,
        &t.admin,
        "view.save",
        json!({
            "resource": COMPLAINT, "name": "By state", "view_type": "board",
            "columns": ["number", "custom.title"],
        }),
    )
    .await;
    ok(
        t,
        &t.admin,
        "wire.create",
        json!({
            "code": "quality.follow_up",
            "topic": "x_quality.complaint.created",
            "command": "task.create",
            "company_id": company,
            "input": { "company_id": company, "resource": COMPLAINT },
            "mapping": {
                "record_id": { "from": "payload.id" },
                "title": { "expr": "'Follow up ' + event.payload.number" },
                "assign_to.kind": { "expr": "'user'" },
                "assign_to.user_id": { "from": "user_id" },
            },
            "run_as": admin_id(t).await,
        }),
    )
    .await;
    t.create(
        "policy_rule",
        json!({
            "company_id": company, "point": "record.change", "effect": "refuse",
            "condition": "facts.type == 'x_quality.complaint' && facts.custom.severity == 'high'",
            "message": "high severity goes to the lead",
        }),
    )
    .await;
}

async fn export(t: &TestApp, company: &str) -> Value {
    ok(
        t,
        &t.admin,
        "bundle.export",
        json!({
            "name": "quality",
            "version": "1.0.0",
            "description": "Complaints and their follow-up",
            "namespaces": ["x_quality"],
            "custom_fields_of": ["item"],
            "policy_points": ["record.change"],
            "company_id": company,
        }),
    )
    .await
}

#[tokio::test]
async fn a_bundle_travels_to_a_fresh_company_and_applies_once() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    source(&t, &a.id).await;
    let bundle = export(&t, &a.id).await;
    t.stop().await;

    // What travels: definitions by name and code, no ids, no data.
    assert_eq!(bundle["format"], "erpcraft.bundle");
    assert_eq!(bundle["format_version"], 1);
    let names: Vec<&str> = bundle["record_types"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [COMPLAINT, "x_quality.site"]);
    assert_eq!(
        bundle["record_types"][0]["fields"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        bundle["custom_fields"][0]["field"]["name"],
        "shelf_life_days"
    );
    assert_eq!(bundle["saved_views"][0]["name"], "By state");
    assert_eq!(
        bundle["wires"][0]["code"], "quality.follow_up",
        "the company's code is not kept"
    );
    assert_eq!(bundle["wires"][0]["per_company"], true);
    assert_eq!(bundle["wires"][0]["input"]["company_id"], "$company");
    assert_eq!(bundle["policy_rules"][0]["per_company"], true);
    assert_eq!(bundle["number_series"], json!([{ "prefix": "QC" }]));
    let text = bundle.to_string();
    assert!(
        !text.contains(&a.id),
        "the source company's id does not travel"
    );
    let uuid = regex_like_uuid(&text);
    assert!(uuid.is_none(), "no ids in a bundle: {uuid:?}");

    // A fresh installation, a fresh company.
    let t = TestApp::start().await;
    let b = t.company("BETA", "USD").await;
    let plan = ok(
        &t,
        &t.admin,
        "bundle.preview",
        json!({ "bundle": bundle, "company_id": b.id }),
    )
    .await;
    assert_eq!(plan["changes"], 0, "{plan}");
    assert_eq!(plan["same"], 0, "{plan}");
    assert_eq!(plan["adds"], 7, "{plan}");
    let wire = plan["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["kind"] == "wire")
        .unwrap();
    assert_eq!(wire["key"], "quality.follow_up.beta");
    // The preview changed nothing.
    assert_eq!(t.count("SELECT count(*) FROM record_type").await, 0);

    // Applying needs the digest of what was previewed.
    let (status, body) = t
        .command(
            &t.admin,
            "bundle.apply",
            json!({ "bundle": bundle, "company_id": b.id, "digest": "0000" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let applied = ok(
        &t,
        &t.admin,
        "bundle.apply",
        json!({ "bundle": bundle, "company_id": b.id, "digest": plan["digest"] }),
    )
    .await;
    assert_eq!(applied["adds"], 7);
    assert!(applied["applied_id"].is_string());
    assert_eq!(t.count("SELECT count(*) FROM bundle_applied").await, 1);

    // It works here: the type, its fields, the wire and the rule.
    let rec = ok(&t, &t.admin, "record.create", json!({
        "type": COMPLAINT, "company_id": b.id, "custom": { "title": "Cracked", "severity": "low" },
    })).await;
    assert!(rec["number"].as_str().unwrap().starts_with("QC-"));
    let (status, body) = t.command(&t.admin, "record.create", json!({
        "type": COMPLAINT, "company_id": b.id, "custom": { "title": "Broken", "severity": "high" },
    })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let wire_company: String = sqlx::query_scalar(
        "SELECT input->>'company_id' FROM wire WHERE code = 'quality.follow_up.beta'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(wire_company, b.id);
    let fields = ok(
        &t,
        &t.admin,
        "custom_field.list",
        json!({ "resource": "item" }),
    )
    .await;
    assert_eq!(fields["items"][0]["name"], "shelf_life_days");
    let views = ok(&t, &t.admin, "view.list", json!({ "resource": COMPLAINT })).await;
    assert_eq!(views["items"][0]["name"], "By state", "{views}");

    // Again: nothing to do, and nothing done.
    let again = ok(
        &t,
        &t.admin,
        "bundle.preview",
        json!({ "bundle": bundle, "company_id": b.id }),
    )
    .await;
    assert_eq!(again["adds"], 0, "{again}");
    assert_eq!(again["changes"], 0, "{again}");
    assert_eq!(again["same"], 7);
    let audit_before = t
        .count("SELECT count(*) FROM audit_log WHERE command <> 'bundle.apply'")
        .await;
    let applied = ok(
        &t,
        &t.admin,
        "bundle.apply",
        json!({ "bundle": bundle, "company_id": b.id, "digest": again["digest"] }),
    )
    .await;
    assert_eq!(applied["applied_id"], Value::Null);
    assert_eq!(t.count("SELECT count(*) FROM bundle_applied").await, 1);
    assert_eq!(t.count("SELECT count(*) FROM wire").await, 1);
    assert_eq!(
        t.count("SELECT count(*) FROM policy_rule WHERE point = 'record.change'")
            .await,
        1
    );
    assert_eq!(
        t.count("SELECT count(*) FROM audit_log WHERE command <> 'bundle.apply'")
            .await,
        audit_before
    );

    // A change made here since the bundle installed it shows in the
    // preview as a conflict, kept unless the apply takes the bundle's;
    // what the bundle does not name stays either way.
    ok(
        &t,
        &t.admin,
        "record_type.update",
        json!({
            "name": COMPLAINT, "label": "Complaint",
            "fields": [{ "name": "extra", "label": "Extra", "kind": "text" }],
        }),
    )
    .await;
    let choices = json!({ "record_type:x_quality.complaint": "take_theirs" });
    let plan = ok(
        &t,
        &t.admin,
        "bundle.preview",
        json!({ "bundle": bundle, "company_id": b.id, "choices": choices }),
    )
    .await;
    assert_eq!(plan["conflicts"], 1, "{plan}");
    let item = plan["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["action"] == "conflict")
        .unwrap();
    assert_eq!(item["key"], COMPLAINT);
    assert_eq!(item["changes"], json!(["label"]));
    assert_eq!(item["changed_here"], json!(["label"]));
    assert_eq!(item["choice"], "take_theirs");
    ok(
        &t,
        &t.admin,
        "bundle.apply",
        json!({ "bundle": bundle, "company_id": b.id, "choices": choices,
                "digest": plan["digest"] }),
    )
    .await;
    let ty = ok(
        &t,
        &t.admin,
        "record_type.get",
        json!({ "name": COMPLAINT }),
    )
    .await;
    assert_eq!(ty["label"], "Customer complaint");
    assert!(
        ty["fields"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["name"] == "extra")
    );

    // Someone without the right to manage bundles cannot even preview.
    let clerk = t
        .user_with_role("clerk@example.com", &["x_quality.complaint:read"], &b.id)
        .await;
    let (status, _) = t
        .command(
            &clerk,
            "bundle.preview",
            json!({ "bundle": bundle, "company_id": b.id }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    t.stop().await;
}

/// The first id-shaped text in `text`, if any.
fn regex_like_uuid(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    (0..bytes.len().saturating_sub(36)).find_map(|i| {
        let candidate = &text[i..i + 36];
        uuid::Uuid::parse_str(candidate)
            .ok()
            .map(|_| candidate.to_owned())
    })
}

#[tokio::test]
async fn a_bundle_with_a_foreign_id_does_not_export_and_one_may_need_approval() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    source(&t, &a.id).await;

    // A wire whose input names another company's record cannot travel.
    ok(
        &t,
        &t.admin,
        "wire.create",
        json!({
            "code": "quality.elsewhere",
            "topic": "entity.create",
            "command": "task.create",
            "input": { "company_id": b.id },
            "run_as": admin_id(&t).await,
        }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "bundle.export",
            json!({
                "name": "quality", "version": "1", "wires": ["quality.elsewhere"],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("by its id"),
        "{body}"
    );
    let bundle = export(&t, &a.id).await;

    // Applying to a company that asks for approval waits for someone else.
    t.create(
        "policy_rule",
        json!({
            "company_id": b.id, "point": "bundle.apply", "effect": "approve",
            "condition": null, "approver_permission": "bundle:approve",
        }),
    )
    .await;
    let approver = t
        .user_with_role("lead@example.com", &["bundle:approve"], &b.id)
        .await;
    let plan = ok(
        &t,
        &t.admin,
        "bundle.preview",
        json!({ "bundle": bundle, "company_id": b.id }),
    )
    .await;
    assert_eq!(
        plan["same"], 4,
        "the installation-wide definitions are there: {plan}"
    );
    let (status, body) = t
        .command(
            &t.admin,
            "bundle.apply",
            json!({ "bundle": bundle, "company_id": b.id, "digest": plan["digest"] }),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let request = body["approval_request"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        t.count("SELECT count(*) FROM wire WHERE code = 'quality.follow_up.beta'")
            .await,
        0
    );
    let (status, _) = t
        .command(&t.admin, "approval.approve", json!({ "id": request }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "nobody approves their own");
    let done = ok(&t, &approver, "approval.approve", json!({ "id": request })).await;
    assert_eq!(done["status"], "executed", "{done}");
    assert_eq!(
        t.count("SELECT count(*) FROM wire WHERE code = 'quality.follow_up.beta'")
            .await,
        1
    );
    t.stop().await;
}

/// What looks like a secret does not leave in a bundle unless the
/// exporter says it is not one, and no id of the source travels inside a
/// saved view or a policy rule.
#[tokio::test]
async fn secrets_and_ids_inside_definitions_do_not_export() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    source(&t, &a.id).await;
    ok(
        &t,
        &t.admin,
        "wire.create",
        json!({
            "code": "quality.hook",
            "topic": "x_quality.complaint.created",
            "command": "task.create",
            "company_id": a.id,
            "input": { "company_id": a.id, "resource": COMPLAINT },
            "mapping": {
                "record_id": { "from": "payload.id" },
                "title": { "expr": "'https://someone:hunter2@example.com/' + event.payload.number" },
                "assign_to.kind": { "expr": "'user'" },
                "assign_to.user_id": { "from": "user_id" },
            },
            "run_as": admin_id(&t).await,
        }),
    )
    .await;
    let input = json!({
        "name": "hook", "version": "1", "wires": ["quality.hook"], "company_id": a.id,
    });
    let (status, body) = t.command(&t.admin, "bundle.export", input.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "include_literals", "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("wire quality.hook"),
        "{body}"
    );
    let mut allowed = input;
    allowed["include_literals"] = json!(true);
    let bundle = ok(&t, &t.admin, "bundle.export", allowed).await;
    assert_eq!(bundle["wires"].as_array().unwrap().len(), 1);

    // A policy rule whose condition names a record by id.
    let site = common::id(
        &ok(
            &t,
            &t.admin,
            "record.create",
            json!({ "type": "x_quality.site", "company_id": a.id, "custom": { "code": "N" } }),
        )
        .await,
    );
    t.create(
        "policy_rule",
        json!({
            "point": "record.change", "effect": "refuse",
            "condition": format!("facts.type == 'x_quality.complaint' && facts.custom.site == '{site}'"),
        }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "bundle.export",
            json!({ "name": "rules", "version": "1", "policy_points": ["record.change"],
                    "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("by its id"),
        "{body}"
    );

    // A saved view whose filter names a record by id.
    ok(
        &t,
        &t.admin,
        "view.save",
        json!({
            "resource": COMPLAINT, "name": "One site", "view_type": "table",
            "columns": ["number"], "filters": { "custom.site": site },
        }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "bundle.export",
            json!({ "name": "views", "version": "1", "namespaces": ["x_quality"],
                    "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("saved view"),
        "{body}"
    );
    t.stop().await;
}
