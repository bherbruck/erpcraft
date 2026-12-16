//! Record types defined at runtime: their records over the API and MCP,
//! permissions and company isolation, the zone switch, links, wires and
//! the rules for changing a definition.

use axum::http::StatusCode;
use erpcraft_kernel::outbox;
use serde_json::{Value, json};

use crate::common::{self, TestApp};

const COMPLAINT: &str = "x_quality.complaint";
const SITE: &str = "x_quality.site";

/// A shared list of places (global), and a complaint per company with a
/// number series, a lifecycle and a link to a place.
async fn define(t: &TestApp) {
    let (status, body) = t
        .command(
            &t.admin,
            "record_type.define",
            json!({
                "name": SITE,
                "label": "Site",
                "scope": "company",
                "fields": [
                    { "name": "code", "label": "Code", "kind": "text", "required": true },
                ],
                "display_fields": ["code"],
                "search_fields": ["code"],
                "unique": [["code"]],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "record_type.define",
            json!({
                "name": COMPLAINT,
                "label": "Customer complaint",
                "description": "Something a customer was unhappy about, and what was done.",
                "fields": [
                    { "name": "title", "label": "Title", "kind": "text", "required": true },
                    { "name": "severity", "label": "Severity", "kind": "choice",
                      "settings": { "options": [{ "value": "low" }, { "value": "high" }] },
                      "default": "low", "indexed": true },
                    { "name": "site", "label": "Site", "kind": "link",
                      "settings": { "target": SITE } },
                    { "name": "note", "label": "Note", "kind": "text" },
                ],
                "display_fields": ["number", "title"],
                "search_fields": ["title", "number"],
                "states": [
                    { "name": "open" },
                    { "name": "investigating" },
                    { "name": "closed", "editable": false },
                ],
                "transitions": [
                    { "from": ["open"], "to": "investigating", "label": "Investigate" },
                    { "from": ["open", "investigating"], "to": "closed", "label": "Close" },
                ],
                "unique": [["title"]],
                "number_prefix": "QC",
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["permissions"],
        json!([
            "x_quality.complaint:read",
            "x_quality.complaint:create",
            "x_quality.complaint:update",
            "x_quality.complaint:delete",
            "x_quality.complaint:transition"
        ])
    );
    assert_eq!(body["fields"].as_array().unwrap().len(), 4);
    assert_eq!(body["initial_state"], "open");
}

async fn create(t: &TestApp, token: &str, company: &str, custom: Value) -> (StatusCode, Value) {
    t.command(
        token,
        "record.create",
        json!({ "type": COMPLAINT, "company_id": company, "custom": custom }),
    )
    .await
}

async fn ok(t: &TestApp, token: &str, name: &str, input: Value) -> Value {
    let (status, body) = t.command(token, name, input).await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

async fn deliver(t: &TestApp) {
    for _ in 0..10 {
        if outbox::deliver_batch(&t.kernel, 100).await.unwrap().total() == 0 {
            return;
        }
    }
    panic!("the outbox does not settle");
}

#[tokio::test]
async fn a_type_defined_at_runtime_is_used_over_the_api_and_mcp() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    define(&t).await;

    let (status, first) = create(
        &t,
        &t.admin,
        &c.id,
        json!({ "title": "Late delivery", "severity": "high" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["type"], COMPLAINT);
    assert_eq!(first["state"], "open");
    assert!(
        first["number"].as_str().unwrap().starts_with("QC-"),
        "{first}"
    );
    assert!(
        first["number"].as_str().unwrap().ends_with("-00001"),
        "{first}"
    );
    assert_eq!(first["custom"]["severity"], "high");
    assert_eq!(first["custom"]["note"], Value::Null);
    assert_eq!(first["version"], 1);
    let id = common::id(&first);

    // Required, choice and unique rules hold.
    let (status, body) = create(&t, &t.admin, &c.id, json!({ "severity": "low" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "custom.title", "{body}");
    let (status, body) = create(
        &t,
        &t.admin,
        &c.id,
        json!({ "title": "x", "severity": "mid" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = create(&t, &t.admin, &c.id, json!({ "title": "Late delivery" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = create(
        &t,
        &t.admin,
        &c.id,
        json!({ "title": "x", "colour": "red" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // The default applies, and the series counts on.
    let (status, second) = create(&t, &t.admin, &c.id, json!({ "title": "Wrong colour" })).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["custom"]["severity"], "low");
    assert!(second["number"].as_str().unwrap().ends_with("-00002"));

    // Lists filter, search, condition and sort by the fields.
    let page = ok(
        &t,
        &t.admin,
        "record.list",
        json!({ "type": COMPLAINT, "filters": { "severity": "high" } }),
    )
    .await;
    assert_eq!(page["total"], 1);
    assert_eq!(
        page["items"][0]["display"],
        format!("{} Late delivery", first["number"].as_str().unwrap())
    );
    let page = ok(
        &t,
        &t.admin,
        "record.list",
        json!({ "type": COMPLAINT, "q": "colour" }),
    )
    .await;
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["custom"]["title"], "Wrong colour");
    let page = ok(&t, &t.admin, "record.list", json!({
        "type": COMPLAINT, "where": "record.custom.severity == 'low' || record.state == 'closed'",
    })).await;
    assert_eq!(page["total"], 1);
    let page = ok(
        &t,
        &t.admin,
        "record.list",
        json!({ "type": COMPLAINT, "sort": ["custom.severity", "custom.title"] }),
    )
    .await;
    let titles: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["custom"]["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        ["Wrong colour", "Late delivery"],
        "choices sort in their order"
    );

    // Update: only what is sent changes; a stale version is refused.
    let updated = ok(
        &t,
        &t.admin,
        "record.update",
        json!({ "type": COMPLAINT, "id": id, "custom": { "note": "called back" }, "version": 1 }),
    )
    .await;
    assert_eq!(updated["custom"]["note"], "called back");
    assert_eq!(updated["custom"]["title"], "Late delivery");
    assert_eq!(updated["version"], 2);
    let (status, body) = t
        .command(
            &t.admin,
            "record.update",
            json!({ "type": COMPLAINT, "id": id, "custom": { "note": "again" }, "version": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The lifecycle: only the transitions defined, and no edits once closed.
    let (status, body) = t
        .command(
            &t.admin,
            "record.transition",
            json!({ "type": COMPLAINT, "id": id, "to": "nowhere" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let moved = ok(
        &t,
        &t.admin,
        "record.transition",
        json!({ "type": COMPLAINT, "id": id, "to": "investigating" }),
    )
    .await;
    assert_eq!(moved["state"], "investigating");
    ok(
        &t,
        &t.admin,
        "record.transition",
        json!({ "type": COMPLAINT, "id": id, "to": "closed" }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "record.update",
            json!({ "type": COMPLAINT, "id": id, "custom": { "note": "late" } }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "record.transition",
            json!({ "type": COMPLAINT, "id": id, "to": "open" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Every change is in the record's history.
    let history = ok(
        &t,
        &t.admin,
        "audit.history",
        json!({ "resource": COMPLAINT, "id": id }),
    )
    .await;
    assert_eq!(history["total"], 4, "{history}");

    // Over MCP: one family of tools, whatever the number of types.
    let tools = t.all_tools(&t.admin).await;
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    for tool in [
        "record_create",
        "record_list",
        "record_get",
        "record_update",
        "record_transition",
        "record_delete",
        "record_type_define",
    ] {
        assert!(names.contains(&tool), "{tool} is not listed");
    }
    assert!(
        !names.iter().any(|n| n.contains("complaint")),
        "no tool per type"
    );
    let made = t
        .tool(
            &t.admin,
            "record_create",
            json!({
                "type": COMPLAINT, "company_id": c.id, "custom": { "title": "Over MCP" },
            }),
        )
        .await;
    assert_eq!(made["isError"], false, "{made}");
    assert_eq!(made["structuredContent"]["custom"]["title"], "Over MCP");
    let listed = t
        .tool(
            &t.admin,
            "record_list",
            json!({ "type": COMPLAINT, "q": "MCP" }),
        )
        .await;
    assert_eq!(listed["structuredContent"]["total"], 1, "{listed}");
    let origin: String = sqlx::query_scalar(
        "SELECT origin FROM audit_log WHERE command = 'record.create' ORDER BY at DESC LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(origin, "mcp");

    // The type's fields are custom fields, listed as such.
    let described = ok(
        &t,
        &t.admin,
        "custom_field.list",
        json!({ "resource": COMPLAINT }),
    )
    .await;
    assert_eq!(described["items"].as_array().unwrap().len(), 4);

    // Comments and attachments work by the type's name.
    let comment = ok(
        &t,
        &t.admin,
        "comment.post",
        json!({ "resource": COMPLAINT, "record_id": id, "body": "Customer called" }),
    )
    .await;
    assert_eq!(comment["resource"], COMPLAINT);

    // A policy reads the record's fields as facts.
    t.create("policy_rule", json!({
        "point": "record.change", "effect": "refuse",
        "condition": "facts.type == 'x_quality.complaint' && facts.custom.severity == 'high' && facts.action == 'create'",
        "message": "high severity complaints are opened by the quality lead",
    })).await;
    let (status, body) = create(
        &t,
        &t.admin,
        &c.id,
        json!({ "title": "Broken", "severity": "high" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("quality lead"),
        "{body}"
    );
    let (status, body) = create(&t, &t.admin, &c.id, json!({ "title": "Broken" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Delete.
    let gone = ok(
        &t,
        &t.admin,
        "record.delete",
        json!({ "type": COMPLAINT, "id": common::id(&second) }),
    )
    .await;
    assert_eq!(gone["deleted"], true);
    let (status, _) = t
        .command(
            &t.admin,
            "record.get",
            json!({ "type": COMPLAINT, "id": common::id(&second) }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Names keep apart from built-in ones and are checked.
    for name in [
        "complaint",
        "x_quality.Complaint",
        "quality.complaint",
        "x_q.c'--",
    ] {
        let (status, body) = t
            .command(
                &t.admin,
                "record_type.define",
                json!({ "name": name, "label": "Bad" }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{name}: {body}");
    }
    let (status, body) = t
        .command(
            &t.admin,
            "record_type.define",
            json!({ "name": COMPLAINT, "label": "Again" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    t.stop().await;
}

#[tokio::test]
async fn rights_follow_the_type_the_company_and_the_rows() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    define(&t).await;

    let clerk = t
        .user_with_role(
            "clerk@example.com",
            &[
                "x_quality.complaint:read",
                "x_quality.complaint:create",
                "x_quality.complaint:update",
            ],
            &a.id,
        )
        .await;
    let (status, mine) = create(&t, &clerk, &a.id, json!({ "title": "In A" })).await;
    assert_eq!(status, StatusCode::OK, "{mine}");
    // Not in another company.
    let (status, body) = create(&t, &clerk, &b.id, json!({ "title": "In B" })).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, theirs) = create(&t, &t.admin, &b.id, json!({ "title": "In B" })).await;
    assert_eq!(status, StatusCode::OK, "{theirs}");
    // Lists and reads show A's only; B's is not found, as a missing one.
    let page = ok(&t, &clerk, "record.list", json!({ "type": COMPLAINT })).await;
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["items"][0]["custom"]["title"], "In A");
    let (status, _) = t
        .command(
            &clerk,
            "record.get",
            json!({ "type": COMPLAINT, "id": theirs["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t
        .command(
            &clerk,
            "record.update",
            json!({ "type": COMPLAINT, "id": theirs["id"], "custom": { "note": "x" } }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Unique is per company: B's title is free in A.
    let (status, body) = create(&t, &clerk, &a.id, json!({ "title": "In B" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // An action without its permission.
    let (status, body) = t
        .command(
            &clerk,
            "record.transition",
            json!({ "type": COMPLAINT, "id": mine["id"], "to": "closed" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, _) = t
        .command(
            &clerk,
            "record.delete",
            json!({ "type": COMPLAINT, "id": mine["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Another type is not theirs at all.
    let (status, _) = t
        .command(&clerk, "record.list", json!({ "type": SITE }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // They see the definition of the type they hold rights on only.
    let types = ok(&t, &clerk, "record_type.list", json!({})).await;
    let names: Vec<&str> = types["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, [COMPLAINT]);
    let (status, _) = t
        .command(
            &clerk,
            "record_type.define",
            json!({ "name": "x_q.t", "label": "T" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Row rules over the fields.
    let (lead, _) = t
        .user_with_rules(
            "lead@example.com",
            json!([{ "allow": "x_quality.complaint:read", "where": "record.custom.severity == 'high'" }]),
            Some(&a.id),
        )
        .await;
    create(
        &t,
        &t.admin,
        &a.id,
        json!({ "title": "Urgent", "severity": "high" }),
    )
    .await;
    let page = ok(&t, &lead, "record.list", json!({ "type": COMPLAINT })).await;
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["items"][0]["custom"]["title"], "Urgent");

    // Someone without any right on a record type is not offered the tools.
    let other = t
        .user_with_role("other@example.com", &["journal_entry:read"], &a.id)
        .await;
    let tools = t.all_tools(&other).await;
    assert!(
        !tools
            .iter()
            .any(|t| t["name"].as_str().unwrap().starts_with("record"))
    );
    let (status, _) = t
        .command(&other, "record.list", json!({ "type": COMPLAINT }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    t.stop().await;
}

#[tokio::test]
async fn a_namespace_turns_off_per_company_and_stays_readable() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    define(&t).await;
    let (_, rec) = create(&t, &t.admin, &a.id, json!({ "title": "Before" })).await;

    ok(
        &t,
        &t.admin,
        "module.disable",
        json!({ "module": "x_quality", "company_id": a.id }),
    )
    .await;
    let status_a = ok(&t, &t.admin, "module.status", json!({ "company_id": a.id })).await;
    let ns = status_a
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["module"] == "x_quality")
        .unwrap();
    assert_eq!(ns["enabled"], false);
    assert_eq!(ns["zone"], "silo");

    let (status, body) = create(&t, &t.admin, &a.id, json!({ "title": "While off" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "record.update",
            json!({ "type": COMPLAINT, "id": rec["id"], "custom": { "note": "x" } }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // Still readable, and on in another company.
    ok(
        &t,
        &t.admin,
        "record.get",
        json!({ "type": COMPLAINT, "id": rec["id"] }),
    )
    .await;
    let (status, body) = create(&t, &t.admin, &b.id, json!({ "title": "In B" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A namespace with no types is not a module.
    let (status, _) = t
        .command(
            &t.admin,
            "module.disable",
            json!({ "module": "x_nothing", "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    ok(
        &t,
        &t.admin,
        "module.enable",
        json!({ "module": "x_quality", "company_id": a.id }),
    )
    .await;
    let (status, body) = create(&t, &t.admin, &a.id, json!({ "title": "After" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_link_shows_only_what_its_reader_may_read() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    define(&t).await;
    let site = ok(
        &t,
        &t.admin,
        "record.create",
        json!({ "type": SITE, "company_id": a.id, "custom": { "code": "NORTH" } }),
    )
    .await;
    let (status, rec) = create(
        &t,
        &t.admin,
        &a.id,
        json!({ "title": "Dented", "site": site["id"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rec}");
    assert_eq!(rec["custom"]["site"], site["id"]);

    let reader = t
        .user_with_role(
            "reader@example.com",
            &["x_quality.complaint:read", "x_quality.complaint:create"],
            &a.id,
        )
        .await;
    let seen = ok(
        &t,
        &reader,
        "record.get",
        json!({ "type": COMPLAINT, "id": rec["id"] }),
    )
    .await;
    assert_eq!(
        seen["custom"]["site"],
        Value::Null,
        "the site is not theirs to read"
    );
    // Nor can they point at it, or filter by it.
    let (status, body) = create(
        &t,
        &reader,
        &a.id,
        json!({ "title": "Scratched", "site": site["id"] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let page = ok(
        &t,
        &reader,
        "record.list",
        json!({ "type": COMPLAINT, "filters": { "site": site["id"] } }),
    )
    .await;
    assert_eq!(page["total"], 0);

    let both = t
        .user_with_role(
            "both@example.com",
            &["x_quality.complaint:read", "x_quality.site:read"],
            &a.id,
        )
        .await;
    let seen = ok(
        &t,
        &both,
        "record.get",
        json!({ "type": COMPLAINT, "id": rec["id"] }),
    )
    .await;
    assert_eq!(seen["custom"]["site"], site["id"]);
    let page = ok(
        &t,
        &both,
        "record.list",
        json!({ "type": COMPLAINT, "filters": { "site": site["id"] } }),
    )
    .await;
    assert_eq!(page["total"], 1);

    // A link to a record of another type is refused by the field's target.
    let other = ok(
        &t,
        &t.admin,
        "record.create",
        json!({ "type": SITE, "company_id": a.id, "custom": { "code": "SOUTH" } }),
    )
    .await;
    let (status, body) = create(
        &t,
        &t.admin,
        &a.id,
        json!({ "title": "Wrong", "site": rec["id"] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = create(
        &t,
        &t.admin,
        &a.id,
        json!({ "title": "Right", "site": other["id"] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Saved views work by the type's name.
    let view = ok(
        &t,
        &t.admin,
        "view.save",
        json!({
            "resource": COMPLAINT, "name": "Open board", "view_type": "board",
            "columns": ["number", "custom.title", "custom.severity"],
        }),
    )
    .await;
    assert_eq!(view["group_by"], "state");
    t.stop().await;
}

#[tokio::test]
async fn a_wire_on_a_record_event_opens_a_task_about_the_record() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    define(&t).await;
    let wire = ok(
        &t,
        &t.admin,
        "wire.create",
        json!({
            "code": "quality.complaint_task",
            "topic": "x_quality.complaint.created",
            "condition": "event.payload.state == 'open'",
            "command": "task.create",
            "input": { "resource": COMPLAINT },
            "mapping": {
                "company_id": { "from": "payload.company_id" },
                "record_id": { "from": "payload.id" },
                "title": { "expr": "'Look into ' + event.payload.number" },
                "assign_to.kind": { "expr": "'user'" },
                "assign_to.user_id": { "from": "user_id" },
            },
            "run_as": admin_id(&t).await,
        }),
    )
    .await;
    assert_eq!(wire["active"], true);
    // Only a record type's events are topics, not made-up ones.
    let (status, body) = t
        .command(
            &t.admin,
            "wire.create",
            json!({
                "code": "quality.nothing", "topic": "x_quality.complaint.exploded",
                "command": "task.create", "run_as": admin_id(&t).await,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (_, rec) = create(&t, &t.admin, &a.id, json!({ "title": "Leaking" })).await;
    deliver(&t).await;
    let tasks: Vec<(String, String, uuid::Uuid)> =
        sqlx::query_as("SELECT title, resource, record_id FROM task")
            .fetch_all(&t.pool)
            .await
            .unwrap();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert_eq!(
        tasks[0].0,
        format!("Look into {}", rec["number"].as_str().unwrap())
    );
    assert_eq!(tasks[0].1, COMPLAINT);
    assert_eq!(tasks[0].2.to_string(), rec["id"].as_str().unwrap());
    let runs = ok(&t, &t.admin, "wire.runs", json!({ "wire_id": wire["id"] })).await;
    assert_eq!(runs["items"][0]["status"], "ok", "{runs}");

    // A wire whose user may not read the record does not see its event.
    let (_, outsider) = t
        .user_with_rules("outsider@example.com", json!(["task:create"]), Some(&a.id))
        .await;
    ok(
        &t,
        &t.admin,
        "wire.update",
        json!({ "id": wire["id"], "run_as": outsider }),
    )
    .await;
    create(&t, &t.admin, &a.id, json!({ "title": "Second" })).await;
    deliver(&t).await;
    assert_eq!(t.count("SELECT count(*) FROM task").await, 1);
    t.stop().await;
}

async fn admin_id(t: &TestApp) -> String {
    sqlx::query_scalar("SELECT id::text FROM app_user WHERE email = $1")
        .bind(common::ADMIN_EMAIL)
        .fetch_one(&t.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_definition_grows_hides_and_converts_only_what_converts() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    define(&t).await;
    let (_, rec) = create(
        &t,
        &t.admin,
        &a.id,
        json!({ "title": "Bent", "note": "12" }),
    )
    .await;

    // Adding a field.
    let ty = ok(
        &t,
        &t.admin,
        "record_type.update",
        json!({
            "name": COMPLAINT,
            "fields": [{ "name": "cost", "label": "Cost", "kind": "money" }],
        }),
    )
    .await;
    assert_eq!(ty["fields"].as_array().unwrap().len(), 5);
    let changed = ok(
        &t,
        &t.admin,
        "record.update",
        json!({ "type": COMPLAINT, "id": rec["id"], "custom": { "cost": "10.5" } }),
    )
    .await;
    assert_eq!(changed["custom"]["cost"], "10.5");

    // Removing hides it, and its values stay.
    let ty = ok(
        &t,
        &t.admin,
        "record_type.update",
        json!({ "name": COMPLAINT, "remove_fields": ["cost"] }),
    )
    .await;
    assert_eq!(ty["fields"].as_array().unwrap().len(), 4);
    let seen = ok(
        &t,
        &t.admin,
        "record.get",
        json!({ "type": COMPLAINT, "id": rec["id"] }),
    )
    .await;
    assert!(seen["custom"].get("cost").is_none(), "{seen}");
    let kept: String =
        sqlx::query_scalar("SELECT custom->>'cost' FROM custom_record WHERE id = $1::uuid")
            .bind(rec["id"].as_str().unwrap())
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(kept, "10.5");
    let (status, _) = t
        .command(
            &t.admin,
            "record.update",
            json!({ "type": COMPLAINT, "id": rec["id"], "custom": { "cost": "1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Naming it again shows it with its values.
    ok(
        &t,
        &t.admin,
        "record_type.update",
        json!({
            "name": COMPLAINT, "fields": [{ "name": "cost", "label": "Cost", "kind": "money" }],
        }),
    )
    .await;
    let seen = ok(
        &t,
        &t.admin,
        "record.get",
        json!({ "type": COMPLAINT, "id": rec["id"] }),
    )
    .await;
    assert_eq!(seen["custom"]["cost"], "10.5");

    // A kind changes only when every value converts.
    let (_, odd) = create(
        &t,
        &t.admin,
        &a.id,
        json!({ "title": "Odd", "note": "a dozen" }),
    )
    .await;
    let (status, body) = t.command(&t.admin, "record_type.update", json!({
        "name": COMPLAINT, "fields": [{ "name": "note", "label": "Note", "kind": "number" }],
    })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("do not convert"),
        "{body}"
    );
    ok(
        &t,
        &t.admin,
        "record.update",
        json!({ "type": COMPLAINT, "id": odd["id"], "custom": { "note": "13" } }),
    )
    .await;
    let ty = ok(
        &t,
        &t.admin,
        "record_type.update",
        json!({
            "name": COMPLAINT, "fields": [{ "name": "note", "label": "Note", "kind": "number" }],
        }),
    )
    .await;
    let note = ty["fields"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "note")
        .unwrap();
    assert_eq!(note["kind"], "number");
    let page = ok(
        &t,
        &t.admin,
        "record.list",
        json!({ "type": COMPLAINT, "where": "record.custom.note > 12.5" }),
    )
    .await;
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["items"][0]["custom"]["note"], "13");
    // And back to text, which every value converts to.
    ok(
        &t,
        &t.admin,
        "record_type.update",
        json!({
            "name": COMPLAINT, "fields": [{ "name": "note", "label": "Note", "kind": "text" }],
        }),
    )
    .await;

    // A state that records are in cannot be taken away.
    let (status, body) = t
        .command(
            &t.admin,
            "record_type.update",
            json!({
                "name": COMPLAINT, "states": [{ "name": "new" }], "transitions": [],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // The scope never changes.
    let (status, _) = t
        .command(
            &t.admin,
            "record_type.update",
            json!({
                "name": COMPLAINT, "fields": [], "remove_fields": ["nothing"],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    t.stop().await;
}

/// A field rule on a record type names custom fields only: the record's
/// own columns (number, state, company, who made it) are shown, filtered
/// and sorted on for every reader, so a rule over them would promise what
/// is never kept.
#[tokio::test]
async fn field_rules_on_a_type_name_its_custom_fields_only() {
    let t = TestApp::start().await;
    define(&t).await;
    for field in ["state", "number", "company_id", "created_by", "nothing"] {
        let (status, body) = t
            .post(
                &t.admin,
                "/api/entities/role",
                json!({ "name": format!("withholds {field}"), "permissions": [
                    { "allow": "x_quality.complaint:read", "fields": [field] },
                ] }),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{field}: {body}"
        );
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("custom.<name>"),
            "{body}"
        );
    }
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/role",
            json!({ "name": "custom only", "permissions": [
                { "allow": "x_quality.complaint:read", "fields": ["custom.title", "custom.severity"] },
            ] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    t.stop().await;
}

/// Approvals are asked in a company. A change to a record of a global type
/// that a rule sends for approval is refused with a reason, not left to
/// fail on a request without a company.
#[tokio::test]
async fn an_approval_rule_on_a_global_type_is_refused_with_a_reason() {
    let t = TestApp::start().await;
    ok(
        &t,
        &t.admin,
        "record_type.define",
        json!({
            "name": "x_quality.place",
            "label": "Place",
            "scope": "global",
            "fields": [{ "name": "code", "label": "Code", "kind": "text", "required": true }],
        }),
    )
    .await;
    t.create(
        "policy_rule",
        json!({
            "point": "record.change", "effect": "approve",
            "condition": "facts.type == 'x_quality.place'",
            "approver_permission": "x_quality.place:update",
        }),
    )
    .await;
    let (status, body) = t
        .command(
            &t.admin,
            "record.create",
            json!({ "type": "x_quality.place", "custom": { "code": "N1" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("approvals are asked in a company"),
        "{body}"
    );
    assert_eq!(
        t.count("SELECT count(*) FROM approval_request").await,
        0
    );
    assert_eq!(
        t.count("SELECT count(*) FROM custom_record WHERE type = 'x_quality.place'")
            .await,
        0
    );
    t.stop().await;
}
