//! Surfaces: module screens a device opens only where it is allowed;
//! forms that run one command and are refused once that command's input
//! changes under them; home pages per role that leave out what the reader
//! cannot use; and the audit log naming the token (the app or device) a
//! command came in through.

use crate::common;

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::block::Block;
use erpcraft_kernel::command::{self, Options};
use erpcraft_kernel::screen::{OpenTo, ScreenKind, ScreenSpec};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, JsonSchema, Module, Result, async_trait,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const ACTING: &str = "erpcraft-acting-person";

// ------------------------------------------------------------------ module

/// A module with three screens, one per kind of caller, and a command a
/// form runs. `V2` changes the command's input; `redacted` makes it return
/// what is not kept. `desk.export` returns what is not kept.
struct Desk {
    v2: bool,
    redacted: bool,
}

impl Module for Desk {
    fn name(&self) -> &'static str {
        "desk"
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        let export = erpcraft_kernel::command(Export);
        if self.v2 {
            vec![erpcraft_kernel::command(RecordV2), export]
        } else {
            vec![
                erpcraft_kernel::command(Record {
                    redacted: self.redacted,
                }),
                export,
            ]
        }
    }

    fn screens(&self) -> Vec<ScreenSpec> {
        let create = || {
            let mut input = Map::new();
            input.insert("entity".into(), json!("warehouse"));
            Block::Command {
                command: "entity.create".into(),
                label: Some("New place".into()),
                input,
            }
        };
        let list = || Block::List {
            resource: "warehouse".into(),
            filters: Default::default(),
            columns: vec!["code".into(), "name".into()],
            title: None,
            count_only: false,
        };
        vec![
            ScreenSpec::new("station", "Station", ScreenKind::Station)
                .permission("warehouse:read")
                .open_to(OpenTo::DeviceWithPerson)
                .block(Block::Text {
                    text: "Scan to start".into(),
                })
                .block(list())
                .block(create()),
            ScreenSpec::new("board", "Board", ScreenKind::Board)
                .open_to(OpenTo::Devices)
                .block(list()),
            ScreenSpec::new("lobby", "Lobby", ScreenKind::Kiosk)
                .permission("warehouse:read")
                .open_to(OpenTo::People)
                .block(list())
                .block(create()),
        ]
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "erpcraft_kernel::schemars")]
#[serde(deny_unknown_fields)]
struct RecordInput {
    /// How many.
    qty: String,
    /// Why.
    reason: Reason,
    /// Said when the reason is other.
    note: Option<String>,
    /// Where.
    warehouse_id: uuid::Uuid,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[schemars(crate = "erpcraft_kernel::schemars")]
#[serde(rename_all = "snake_case")]
enum Reason {
    Damaged,
    Other,
}

struct Record {
    redacted: bool,
}

#[async_trait]
impl Command for Record {
    type Input = RecordInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        let spec = CommandSpec::action("desk.record", "Record a count, saying why.")
            .permission("warehouse:read")
            .target(false);
        if self.redacted {
            spec.redact_output()
        } else {
            spec
        }
    }

    async fn run(&self, _ctx: &mut Ctx<'_>, input: RecordInput) -> Result<Value> {
        Ok(json!({
            "qty": input.qty,
            "reason": input.reason,
            "note": input.note,
            "warehouse_id": input.warehouse_id,
        }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "erpcraft_kernel::schemars")]
#[serde(deny_unknown_fields)]
struct RecordV2Input {
    /// How many, whole.
    quantity: i64,
    /// Where.
    warehouse_id: uuid::Uuid,
}

struct RecordV2;

#[async_trait]
impl Command for RecordV2 {
    type Input = RecordV2Input;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("desk.record", "Record a count.")
            .permission("warehouse:read")
            .target(false)
    }

    async fn run(&self, _ctx: &mut Ctx<'_>, input: RecordV2Input) -> Result<Value> {
        Ok(json!({ "quantity": input.quantity, "warehouse_id": input.warehouse_id }))
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "erpcraft_kernel::schemars")]
#[serde(deny_unknown_fields)]
struct ExportInput {
    /// Where.
    warehouse_id: uuid::Uuid,
}

struct Export;

#[async_trait]
impl Command for Export {
    type Input = ExportInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("desk.export", "Export a file.")
            .permission("warehouse:read")
            .target(false)
            .redact_output()
    }

    async fn run(&self, _ctx: &mut Ctx<'_>, input: ExportInput) -> Result<Value> {
        Ok(json!({ "file": "secret contents", "warehouse_id": input.warehouse_id }))
    }
}

async fn start() -> TestApp {
    TestApp::start_with(|builder| {
        builder.module(Desk {
            v2: false,
            redacted: false,
        })
    })
    .await
}

/// A device (service principal) with read and create on warehouses, and a
/// token with these scopes. Returns the token.
async fn device(t: &TestApp, company: &str, code: &str, scopes: Option<Value>) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": code, "name": "Shared tablet" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": format!("device {code}"),
                    "permissions": ["warehouse:read", "warehouse:create"] }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": id, "role_id": role, "company_id": company }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": id, "name": "tablet at door 2", "expires_in_days": 30,
                    "scopes": scopes }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().unwrap().to_owned()
}

async fn open(t: &TestApp, token: &str, person: Option<&str>, id: &str) -> (StatusCode, Value) {
    let headers: Vec<(&str, &str)> = person.map(|p| (ACTING, p)).into_iter().collect();
    t.send(
        "POST",
        "/api/commands/screen.open",
        Some(token),
        Some(json!({ "module": "desk", "id": id })),
        &headers,
    )
    .await
}

fn kinds(blocks: &Value) -> Vec<String> {
    blocks
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["kind"].as_str().unwrap().to_owned())
        .collect()
}

async fn described_screens(t: &TestApp, token: &str) -> Vec<String> {
    let (status, body) = t.command(token, "meta.describe", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["screens"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["module"] == "desk")
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .collect()
}

// ----------------------------------------------------------------- screens

#[tokio::test]
async fn a_screen_opens_only_for_the_callers_it_is_for() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    let (person, _) = t
        .user_with_rules("clerk@example.com", json!(["warehouse:read"]), Some(&c.id))
        .await;
    // A device token limited to the board: it opens that and nothing else.
    let board_only = device(
        &t,
        &c.id,
        "desk.board",
        Some(json!(["screen:desk.board", "warehouse:read"])),
    )
    .await;
    let tablet = device(&t, &c.id, "desk.tablet", None).await;

    let (status, body) = open(&t, &board_only, None, "board").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["route"], "/screens/desk/board");
    assert_eq!(body["kind"], "board");
    assert_eq!(kinds(&body["blocks"]), ["list"]);
    let (status, body) = open(&t, &board_only, Some(&person), "station").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.to_string().contains("other screens"), "{body}");
    assert_eq!(described_screens(&t, &board_only).await, ["board"]);

    // A station is for a device with a person at it.
    let (status, body) = open(&t, &tablet, None, "station").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = open(&t, &tablet, Some(&person), "station").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The person may not create, so the button is left out.
    assert_eq!(kinds(&body["blocks"]), ["text", "list"]);
    let (status, body) = open(&t, &tablet, None, "board").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A kiosk for people refuses a device, and shows a person what they
    // may use.
    let (status, _) = open(&t, &tablet, None, "lobby").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = open(&t, &person, None, "lobby").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(kinds(&body["blocks"]), ["list"]);
    let (status, body) = open(&t, &t.admin, None, "lobby").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(kinds(&body["blocks"]), ["list", "command"]);
    assert_eq!(body["blocks"][1]["label"], "New place");
    let (status, _) = open(&t, &t.admin, None, "board").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = open(&t, &t.admin, None, "missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(described_screens(&t, &person).await, ["lobby"]);
    t.stop().await;
}

// ------------------------------------------------------------------- forms

fn form(fields: Value) -> Value {
    json!({
        "name": "desk.count",
        "title": "Count",
        "command": "desk.record",
        "fields": fields,
    })
}

fn fields() -> Value {
    json!([
        { "name": "warehouse_id", "label": "Place", "kind": "scan", "required": true,
          "lookup": { "entity": "warehouse", "field": "code" } },
        { "name": "qty", "label": "How many", "kind": "number", "required": true,
          "default": "1" },
        { "name": "reason", "label": "Why", "kind": "choice",
          "options": ["damaged", "other"], "default": "damaged" },
        { "name": "note", "label": "Say why", "kind": "text",
          "visible_when": "values.reason == 'other'" },
    ])
}

#[tokio::test]
async fn a_form_runs_its_command_and_is_refused_once_the_input_changes() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    let place = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "W1", "name": "One" }),
        )
        .await;
    let (clerk, clerk_id) = t
        .user_with_rules("clerk@example.com", json!(["warehouse:read"]), Some(&c.id))
        .await;

    // Fields that do not fit the command's input are refused on save.
    let mut bad = fields();
    bad[1]["name"] = json!("quantity");
    let (status, body) = t.command(&t.admin, "form.save", form(bad)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("has no 'quantity'"), "{body}");
    let mut bad = fields();
    bad[2]["options"] = json!(["damaged", "stolen"]);
    let (status, body) = t.command(&t.admin, "form.save", form(bad)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let mut bad = fields();
    bad.as_array_mut().unwrap().remove(0);
    let (status, body) = t.command(&t.admin, "form.save", form(bad)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.to_string().contains("requires 'warehouse_id'"),
        "{body}"
    );
    // Saving takes form:manage.
    let (status, _) = t.command(&clerk, "form.save", form(fields())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = t.command(&t.admin, "form.save", form(fields())).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A clerk opens it, with the note hidden until the reason is other.
    let (status, body) = t
        .command(&clerk, "form.get", json!({ "name": "desk.count" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["submit_label"], "Record");
    assert_eq!(body["opening"][3]["visible"], false);
    assert_eq!(body["opening"][1]["value"], "1");

    // Sent: the scanned code is looked up, the hidden note left out, the
    // number sent as the text the input takes; it runs as the clerk.
    let submit = |values: Value, preview: bool| json!({ "name": "desk.count", "values": values, "preview": preview });
    let (status, body) = t
        .command(
            &clerk,
            "form.submit",
            submit(
                json!({ "warehouse_id": "W1", "qty": 4, "note": "ignored" }),
                false,
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["output"]["warehouse_id"], place);
    assert_eq!(body["output"]["qty"], "4");
    assert_eq!(body["output"]["note"], Value::Null);
    assert_eq!(body["output"]["reason"], "damaged");
    let (status, body) = t
        .command(
            &clerk,
            "form.submit",
            submit(
                json!({ "warehouse_id": "W1", "reason": "other", "note": "torn" }),
                true,
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["preview"], true);
    assert_eq!(body["output"]["note"], "torn");
    let (status, body) = t
        .command(
            &clerk,
            "form.submit",
            submit(json!({ "warehouse_id": "W9" }), false),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let ran = t
        .count(&format!(
            "SELECT count(*) FROM audit_log WHERE command = 'desk.record' AND outcome = 'ok'
             AND user_id = '{clerk_id}'"
        ))
        .await;
    assert_eq!(ran, 1, "the command is on record as the clerk's, once");

    // The same database under a build whose command takes other input:
    // the form no longer fits, and is refused rather than sent.
    let changed = erpcraft_server::modules(t.pool.clone())
        .module(Desk {
            v2: true,
            redacted: false,
        })
        .build()
        .unwrap();
    let actor = changed.authenticate(&clerk).await.unwrap();
    let error = command::execute(
        &changed,
        &actor,
        "form.get",
        json!({ "name": "desk.count" }),
        Options::default(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("no longer fits"), "{error}");
    let error = command::execute(
        &changed,
        &actor,
        "form.submit",
        json!({ "name": "desk.count", "values": { "warehouse_id": "W1" } }),
        Options::default(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("no longer fits"), "{error}");
    let admin = changed.authenticate(&t.admin).await.unwrap();
    let listed = command::execute(&changed, &admin, "form.list", json!({}), Options::default())
        .await
        .unwrap();
    assert!(
        listed["items"][0]["broken"]
            .as_str()
            .unwrap()
            .contains("qty")
    );
    t.stop().await;
}

#[tokio::test]
async fn a_form_never_sends_a_command_whose_output_is_not_kept() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    t.create(
        "warehouse",
        json!({ "company_id": c.id, "code": "W1", "name": "One" }),
    )
    .await;

    // A command that returns what is not kept, such as a file, cannot be
    // put on a form: its output would be shown and kept with the key.
    let (status, body) = t
        .command(
            &t.admin,
            "form.save",
            json!({
                "name": "desk.export",
                "title": "Export",
                "command": "desk.export",
                "fields": [{ "name": "warehouse_id", "label": "Place", "kind": "scan",
                             "required": true,
                             "lookup": { "entity": "warehouse", "field": "code" } }],
            }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("not a file"), "{body}");

    // A form sent with a key: the key is its command's, and the form
    // itself keeps no output under any key.
    let (status, body) = t.command(&t.admin, "form.save", form(fields())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = json!({ "name": "desk.count", "values": { "warehouse_id": "W1" },
                       "idempotency_key": "k1" });
    let (status, body) = t.command(&t.admin, "form.submit", sent.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["replayed"], false);
    let (status, body) = t.command(&t.admin, "form.submit", sent).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["replayed"], true, "{body}");
    assert_eq!(
        t.count("SELECT count(*) FROM idempotency_key WHERE command = 'form.submit'")
            .await,
        0
    );
    assert_eq!(
        t.count("SELECT count(*) FROM idempotency_key WHERE key = 'form:desk.count:k1'")
            .await,
        1
    );

    // The command came to return what is not kept after the form was
    // saved: the form is refused rather than sent.
    let changed = erpcraft_server::modules(t.pool.clone())
        .module(Desk {
            v2: false,
            redacted: true,
        })
        .build()
        .unwrap();
    let admin = changed.authenticate(&t.admin).await.unwrap();
    let kept = "SELECT count(*) FROM idempotency_key WHERE output IS NOT NULL";
    let before = t.count(kept).await;
    let error = command::execute(
        &changed,
        &admin,
        "form.submit",
        json!({ "name": "desk.count", "values": { "warehouse_id": "W1" },
                "idempotency_key": "k2" }),
        Options {
            idempotency_key: Some("k3".into()),
            ..Options::default()
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("not kept"), "{error}");
    assert_eq!(t.count(kept).await, before);
    let listed = command::execute(&changed, &admin, "form.list", json!({}), Options::default())
        .await
        .unwrap();
    assert!(
        listed["items"][0]["broken"]
            .as_str()
            .unwrap()
            .contains("not kept")
    );
    t.stop().await;
}

/// A form read and filled in on one connection, its command run on
/// another: with one connection in the pool, holding the first while
/// asking for the second would wait until the pool gives up.
#[tokio::test]
async fn a_form_is_sent_on_a_pool_of_one_connection() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    let place = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "W1", "name": "One" }),
        )
        .await;
    let (status, body) = t.command(&t.admin, "form.save", form(fields())).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect_with((*t.pool.connect_options()).clone())
        .await
        .unwrap();
    let small = erpcraft_server::modules(pool.clone())
        .module(Desk {
            v2: false,
            redacted: false,
        })
        .build()
        .unwrap();
    let admin = small.authenticate(&t.admin).await.unwrap();
    let sent = command::execute(
        &small,
        &admin,
        "form.submit",
        json!({ "name": "desk.count", "values": { "warehouse_id": "W1", "qty": "2" } }),
        Options::default(),
    )
    .await
    .unwrap();
    assert_eq!(sent["output"]["warehouse_id"], place);
    // Refused before its command runs: on record as a failed send.
    let error = command::execute(
        &small,
        &admin,
        "form.submit",
        json!({ "name": "desk.count", "values": { "warehouse_id": "W9" } }),
        Options::default(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("W9"), "{error}");
    pool.close().await;
    assert_eq!(
        t.count(
            "SELECT count(*) FROM audit_log WHERE command = 'form.submit' AND outcome = 'error'"
        )
        .await,
        1
    );
    t.stop().await;
}

// -------------------------------------------------------------- home pages

#[tokio::test]
async fn a_home_page_leaves_out_what_the_reader_cannot_use() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    let (clerk, _) = t
        .user_with_rules("clerk@example.com", json!(["warehouse:read"]), Some(&c.id))
        .await;
    let role: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM role WHERE name = 'role for clerk@example.com'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    let view = |resource: &str, name: &str| json!({ "resource": resource, "name": name, "shared_with_roles": [role] });
    let (status, places) = t
        .command(&t.admin, "view.save", view("warehouse", "Places"))
        .await;
    assert_eq!(status, StatusCode::OK, "{places}");
    let (status, accounts) = t
        .command(&t.admin, "view.save", view("account", "Accounts"))
        .await;
    assert_eq!(status, StatusCode::OK, "{accounts}");
    let (status, body) = t.command(&t.admin, "form.save", form(fields())).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let blocks = json!([
        { "kind": "text", "text": "Good morning" },
        { "kind": "view", "view_id": places["id"] },
        { "kind": "count", "view_id": places["id"], "title": "Places" },
        { "kind": "view", "view_id": accounts["id"] },
        { "kind": "form", "form": "desk.count" },
        { "kind": "command", "command": "entity.create", "input": { "entity": "warehouse" } },
        { "kind": "command", "command": "role.create_nothing" },
    ]);
    // Everything a block names must exist.
    let (status, body) = t
        .command(
            &t.admin,
            "home.save",
            json!({ "role_id": role, "title": "Clerk", "blocks": blocks }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let mut blocks = blocks;
    blocks.as_array_mut().unwrap().pop();
    let (status, body) = t
        .command(
            &clerk,
            "home.save",
            json!({ "role_id": role, "title": "Clerk", "blocks": blocks }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "home.save",
            json!({ "role_id": role, "title": "Clerk", "blocks": blocks }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // The clerk sees the text, the view and count they may read and the
    // form they may send; not the accounts nor the button to create.
    let (status, body) = t.command(&clerk, "home.get", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let page = &body["pages"][0];
    assert_eq!(page["title"], "Clerk");
    assert_eq!(kinds(&page["blocks"]), ["text", "view", "count", "form"]);
    assert_eq!(page["blocks"][1]["resolved"]["resource"], "warehouse");
    assert_eq!(page["blocks"][3]["resolved"]["command"], "desk.record");
    // The administrator holds no role with a page.
    let (status, body) = t.command(&t.admin, "home.get", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["pages"], json!([]));
    t.stop().await;
}

// ------------------------------------------------------------------- audit

#[tokio::test]
async fn the_audit_log_names_the_token_and_the_app_behind_it() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    let (clerk, clerk_id) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["warehouse:read", "warehouse:create"]),
            Some(&c.id),
        )
        .await;
    let tablet = device(&t, &c.id, "desk.tablet", None).await;
    let token_id = |name: &'static str| {
        let pool = t.pool.clone();
        async move {
            let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM api_token WHERE name = $1")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap();
            json!(id)
        }
    };
    // The clerk links an app: a token of their own, named for it, and a
    // badge for the shared device.
    let (status, app) = t
        .command(
            &clerk,
            "auth.create_token",
            json!({ "name": "route planner app", "scopes": ["warehouse:*"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{app}");
    let app_token = app["token"].as_str().unwrap();
    let (status, badge) = t
        .command(&clerk, "auth.create_token", json!({ "name": "badge 17" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{badge}");

    let place = |code: &str| json!({ "entity": "warehouse", "data": { "company_id": c.id, "code": code, "name": code } });
    let (status, body) = t.command(app_token, "entity.create", place("A1")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .send(
            "POST",
            "/api/commands/entity.create",
            Some(&tablet),
            Some(place("A2")),
            &[(ACTING, badge["token"].as_str().unwrap())],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A refusal names the token too.
    let (status, _) = t
        .command(
            app_token,
            "entity.create",
            json!({ "entity": "role", "data": { "name": "x" } }),
        )
        .await;
    assert_ne!(status, StatusCode::OK);

    let (status, log) = t
        .command(
            &t.admin,
            "audit.list",
            json!({ "command": "entity.create", "limit": 3 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    let items = log["items"].as_array().unwrap();
    let refused = &items[0];
    assert_eq!(refused["outcome"], "error");
    assert_eq!(refused["token_name"], "route planner app");
    let at_device = &items[1];
    assert_eq!(at_device["token_name"], "tablet at door 2");
    assert_eq!(at_device["service_code"], "desk.tablet");
    assert_eq!(at_device["acting_user_id"], clerk_id);
    assert_eq!(at_device["acting_token_name"], "badge 17");
    assert_eq!(at_device["acting_token_id"], token_id("badge 17").await);
    let by_app = &items[2];
    assert_eq!(by_app["user_id"], clerk_id);
    assert_eq!(by_app["token_name"], "route planner app");
    assert_eq!(by_app["token_id"], token_id("route planner app").await);
    assert_eq!(by_app["service_code"], Value::Null);
    assert_eq!(by_app["acting_token_name"], Value::Null);
    // The administrator's own sign-in is a token too.
    let (status, _) = t.command(&t.admin, "entity.create", place("A3")).await;
    assert_eq!(status, StatusCode::OK);
    let (_, log) = t
        .command(
            &t.admin,
            "audit.list",
            json!({ "command": "entity.create", "limit": 1 }),
        )
        .await;
    assert_eq!(log["items"][0]["token_name"], "login");
    t.stop().await;
}
