//! Queues: items a module opens for a person to look at. Opening the same
//! key again reopens the item with fresh findings; people see only the
//! queues they may read, for their companies.

use crate::common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::queue::{self, Closed, Finding, NewItem, QueueMeta, Severity, Suggestion};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, Module, Result, async_trait, command,
};
use serde_json::{Value, json};
use uuid::Uuid;

struct Desk;

impl Module for Desk {
    fn name(&self) -> &'static str {
        "desk"
    }

    fn queues(&self) -> Vec<QueueMeta> {
        vec![
            QueueMeta::new(
                "desk.review",
                "To review",
                "Rows that could not be read.",
                "desk_review:read",
                "desk_review:close",
            ),
            QueueMeta::new(
                "desk.other",
                "Other",
                "Something else.",
                "desk_other:read",
                "desk_other:close",
            ),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(Flag), command(Settle)]
    }
}

/// `{"queue", "key", "company_id", "code"}`: open (or reopen) an item.
struct Flag;

#[async_trait]
impl Command for Flag {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("desk.flag", "Open a queue item.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        let company = input["company_id"]
            .as_str()
            .map(|id| Uuid::parse_str(id).unwrap());
        let id = queue::open(
            ctx,
            NewItem {
                queue: input["queue"].as_str().unwrap_or("desk.review").into(),
                key: input["key"].as_str().unwrap().into(),
                company_id: company,
                severity: Severity::Warning,
                title: "A row cannot be read".into(),
                findings: vec![Finding {
                    severity: Severity::Error,
                    code: input["code"].as_str().unwrap_or("unknown_item").into(),
                    line: Some(3),
                    message: "No item has this code.".into(),
                }],
                resolve: vec![Suggestion {
                    command: "entity.create".into(),
                    why: "Create the item.".into(),
                    input: Some(json!({ "entity": "item" })),
                }],
                subject: None,
                payload_id: None,
            },
        )
        .await?;
        Ok(json!({ "id": id }))
    }
}

/// `{"key"}`: resolve the item with this key.
struct Settle;

#[async_trait]
impl Command for Settle {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("desk.settle", "Resolve a queue item.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        let closed = queue::close(
            ctx,
            "desk.review",
            input["key"].as_str().unwrap(),
            Closed::Resolved,
            Some("fixed"),
        )
        .await?;
        Ok(json!({ "closed": closed }))
    }
}

async fn flag(t: &TestApp, input: Value) -> String {
    let (status, body) = t.command(&t.admin, "desk.flag", input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["id"].as_str().unwrap().to_owned()
}

async fn get(t: &TestApp, token: &str, id: &str) -> (StatusCode, Value) {
    t.command(token, "queue.get", json!({ "id": id })).await
}

#[tokio::test]
async fn an_item_opens_reopens_with_fresh_findings_and_closes() {
    let t = TestApp::start_with(|b| b.module(Desk)).await;
    let a = t.company("ACME", "USD").await;
    let id = flag(&t, json!({ "key": "file1#3", "company_id": a.id })).await;
    let (status, item) = get(&t, &t.admin, &id).await;
    assert_eq!(status, StatusCode::OK, "{item}");
    assert_eq!(item["state"], "open");
    assert_eq!(item["severity"], "warning");
    assert_eq!(item["findings"][0]["code"], "unknown_item");
    assert_eq!(item["findings"][0]["line"], 3);
    assert_eq!(item["resolve"][0]["command"], "entity.create");

    // Dismissed by a person, then the module finds it again: the same
    // item, open, with what was found this time.
    let (status, body) = t
        .command(
            &t.admin,
            "queue.dismiss",
            json!({ "id": id, "reason": " " }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "queue.dismiss",
            json!({ "id": id, "reason": "sent again" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["state"], "dismissed");
    assert_eq!(body["reason"], "sent again");
    let (status, body) = t
        .command(
            &t.admin,
            "queue.dismiss",
            json!({ "id": id, "reason": "again" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let again = flag(
        &t,
        json!({ "key": "file1#3", "company_id": a.id, "code": "bad_quantity" }),
    )
    .await;
    assert_eq!(again, id);
    let (_, item) = get(&t, &t.admin, &id).await;
    assert_eq!(item["state"], "open");
    assert_eq!(item["reason"], Value::Null);
    assert_eq!(item["findings"][0]["code"], "bad_quantity");
    assert_eq!(
        t.count("SELECT count(*) FROM queue_item").await,
        1,
        "one item per key"
    );

    // The module settles it.
    let (status, body) = t
        .command(&t.admin, "desk.settle", json!({ "key": "file1#3" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["closed"], true);
    let (_, item) = get(&t, &t.admin, &id).await;
    assert_eq!(item["state"], "resolved");
    let (_, open) = t.command(&t.admin, "queue.list", json!({})).await;
    assert_eq!(open["total"], 0);
    let (_, resolved) = t
        .command(&t.admin, "queue.list", json!({ "state": "resolved" }))
        .await;
    assert_eq!(resolved["total"], 1);
    t.stop().await;
}

#[tokio::test]
async fn people_see_the_queues_they_may_read_for_their_companies() {
    let t = TestApp::start_with(|b| b.module(Desk)).await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    let in_a = flag(&t, json!({ "key": "a", "company_id": a.id })).await;
    let in_b = flag(&t, json!({ "key": "b", "company_id": b.id })).await;
    let loose = flag(&t, json!({ "key": "none" })).await;
    let other = flag(
        &t,
        json!({ "queue": "desk.other", "key": "o", "company_id": a.id }),
    )
    .await;

    let ids = |list: &Value| -> Vec<String> {
        list["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap().to_owned())
            .collect()
    };
    // The administrator sees everything.
    let (_, all) = t.command(&t.admin, "queue.list", json!({})).await;
    assert_eq!(all["total"], 4);

    // A reader for company A: A's items of the queue they may read.
    let reader = t
        .user_with_role("reader@example.com", &["desk_review:read"], &a.id)
        .await;
    let (status, list) = t.command(&reader, "queue.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(ids(&list), vec![in_a.clone()]);
    assert_eq!(list["total"], 1);
    assert_eq!(get(&t, &reader, &in_a).await.0, StatusCode::OK);
    for id in [&in_b, &loose, &other] {
        assert_eq!(get(&t, &reader, id).await.0, StatusCode::NOT_FOUND);
    }
    // Reading is not closing.
    let (status, body) = t
        .command(
            &reader,
            "queue.dismiss",
            json!({ "id": in_a, "reason": "no" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // For all companies: the items of no company too.
    let (global, global_id) = t
        .user_with_rules(
            "global@example.com",
            json!(["desk_review:read", "desk_review:close"]),
            None,
        )
        .await;
    let (_, list) = t.command(&global, "queue.list", json!({})).await;
    assert_eq!(list["total"], 3);
    let (_, list) = t
        .command(&global, "queue.list", json!({ "company_id": b.id }))
        .await;
    assert_eq!(ids(&list), vec![in_b.clone()]);
    let (status, body) = t
        .command(
            &global,
            "queue.assign",
            json!({ "id": loose, "assigned_to": global_id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["assigned_to"], json!(global_id));
    let (_, list) = t
        .command(&global, "queue.list", json!({ "assigned_to": global_id }))
        .await;
    assert_eq!(ids(&list), vec![loose.clone()]);

    // Nobody else sees anything.
    let nobody = t
        .user_with_role("nobody@example.com", &["warehouse:read"], &a.id)
        .await;
    let (status, list) = t.command(&nobody, "queue.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 0);
    t.stop().await;
}

#[tokio::test]
async fn the_description_lists_queues_and_payload_channels() {
    let t = TestApp::start_with(|b| b.module(Desk)).await;
    let (status, meta) = t
        .command(&t.admin, "meta.describe", json!({ "module": "desk" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    let queues = meta["queues"].as_array().unwrap();
    assert_eq!(queues.len(), 2, "{meta}");
    let review = queues.iter().find(|q| q["name"] == "desk.review").unwrap();
    assert_eq!(review["module"], "desk");
    assert_eq!(review["read_permission"], "desk_review:read");
    assert_eq!(review["close_permission"], "desk_review:close");
    assert_eq!(meta["payload_channels"], json!([]));
    t.stop().await;
}

/// The queue and payload commands are offered only to someone who could
/// use them: in `/api/meta`'s `access.commands` and as MCP tools.
#[tokio::test]
async fn queue_commands_are_offered_only_to_who_can_read_a_queue() {
    let offered = |meta: &Value| -> Vec<String> {
        meta["access"]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap().to_owned())
            .collect()
    };
    // No module declares a channel: nobody is offered the payload
    // commands. The kernel's one queue (failed wires) is read with
    // wire:read, which the administrator holds.
    let plain = TestApp::start().await;
    let (_, meta) = plain.get(&plain.admin, "/api/meta").await;
    let commands = offered(&meta);
    assert!(commands.iter().all(|c| !c.starts_with("payload.")));
    assert!(commands.iter().any(|c| c == "queue.list"));
    assert!(commands.iter().any(|c| c == "entity.create"));
    plain.stop().await;

    let t = TestApp::start_with(|b| b.module(Desk)).await;
    let a = t.company("ACME", "USD").await;
    let reader = t
        .user_with_role("reader@example.com", &["desk_review:read"], &a.id)
        .await;
    let other = t
        .user_with_role("other@example.com", &["warehouse:read"], &a.id)
        .await;
    let (_, meta) = t.get(&t.admin, "/api/meta").await;
    assert!(offered(&meta).iter().any(|c| c == "queue.list"));
    let (_, meta) = t.get(&reader, "/api/meta").await;
    assert!(offered(&meta).iter().any(|c| c == "queue.list"));
    let tools: Vec<String> = t
        .all_tools(&reader)
        .await
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(tools.iter().any(|name| name == "queue_list"), "{tools:?}");
    let (_, meta) = t.get(&other, "/api/meta").await;
    assert!(!offered(&meta).iter().any(|c| c.starts_with("queue.")));
    let tools = t.all_tools(&other).await;
    assert!(
        tools
            .iter()
            .all(|tool| !tool["name"].as_str().unwrap().starts_with("queue_"))
    );
    // Not offered is not a way around the check: running it still says why.
    let (status, _) = t.command(&other, "queue.list", json!({})).await;
    assert!(status.is_success() || status == StatusCode::FORBIDDEN);
    t.stop().await;
}
