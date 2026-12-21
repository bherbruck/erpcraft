//! Wires and zones: an event runs a wired command as the wire's user,
//! once, after commit; a condition filters and a mapping shapes the input;
//! a failed run waits to be retried; a wire never sets itself off again; a
//! silo-zone module turned off for a company refuses changes, keeps its
//! records readable and has its wires and subscribers pass the company by;
//! `meta.describe` lists the published events; and a silo-zone module
//! reaches no other module's code or tables.

use crate::common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::events::EventSpec;
use erpcraft_kernel::outbox;
use erpcraft_kernel::zone::Zone;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, EntityMeta, Error, Event, FieldMeta, FieldType, Kernel,
    Migration, Module, Result, Subscriber, Uuid, async_trait, command, wire,
};
use serde_json::{Value, json};

// ------------------------------------------------------- a silo-zone module

/// A small module of the silo zone: it writes notes, and knows no other
/// module.
#[derive(Default)]
struct Probe {
    /// Also run wires from a subscriber of its own, as a second worker
    /// would.
    second_runner: bool,
    /// How many `entity.create` events its own subscriber was handed.
    seen: Arc<AtomicUsize>,
    /// Also run `probe.relay` for every `probe.note` event, from a
    /// subscriber of its own, as the event's user.
    relayer: bool,
}

impl Module for Probe {
    fn name(&self) -> &'static str {
        "probe"
    }

    fn zone(&self) -> Zone {
        Zone::Silo
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![Migration {
            version: 1,
            name: "probe",
            sql: "CREATE TABLE probe_note (
                      id uuid PRIMARY KEY,
                      company_id uuid NOT NULL REFERENCES company (id),
                      text text NOT NULL,
                      created_by uuid NOT NULL
                  );
                  CREATE TABLE probe_tag (
                      id uuid PRIMARY KEY,
                      company_id uuid NOT NULL REFERENCES company (id),
                      code text NOT NULL,
                      name text NOT NULL
                  );",
        }]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        vec![
            EntityMeta::new("probe_tag", "Probe tag")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .company_field("company_id"),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(Note), command(Notes), command(Relay)]
    }

    fn subscribers(&self) -> Vec<Arc<dyn Subscriber>> {
        let mut subscribers: Vec<Arc<dyn Subscriber>> = vec![Arc::new(Counter(self.seen.clone()))];
        if self.second_runner {
            subscribers.push(Arc::new(SecondRunner));
        }
        if self.relayer {
            subscribers.push(Arc::new(Relayer));
        }
        subscribers
    }

    fn events(&self) -> Vec<EventSpec> {
        vec![EventSpec {
            payload_schema: json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
            ..EventSpec::new("probe.noted", "A note was written.").emitted_by(&["probe.note"])
        }]
    }
}

/// `{"company_id", "text"}`: write a note. Refuses the text `boom`.
struct Note;

#[async_trait]
impl Command for Note {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("probe.note", "Write a note.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        let company = input["company_id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .ok_or_else(|| Error::field("company_id", "is required"))?;
        ctx.require("probe:write", company)?;
        let text = input["text"].as_str().unwrap_or_default().to_owned();
        if text == "boom" {
            return Err(Error::field("text", "cannot be boom"));
        }
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO probe_note (id, company_id, text, created_by) VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(company)
        .bind(&text)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        ctx.publish("probe.noted", json!({ "text": text })).await?;
        Ok(json!({ "id": id, "company_id": company, "text": text }))
    }
}

/// `{"company_id", "text"}`: changes nothing of its own, but publishes
/// its event, as any command that changes something does.
struct Relay;

#[async_trait]
impl Command for Relay {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("probe.relay", "Pass a note on.")
    }

    async fn run(&self, _ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        Ok(input)
    }
}

/// `{"company_id"}`: the notes of a company.
struct Notes;

#[async_trait]
impl Command for Notes {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query("probe.notes", "The notes of a company.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        let company = Uuid::parse_str(input["company_id"].as_str().unwrap_or_default())
            .map_err(|_| Error::field("company_id", "is required"))?;
        ctx.require("probe:read", company)?;
        let texts: Vec<String> =
            sqlx::query_scalar("SELECT text FROM probe_note WHERE company_id = $1 ORDER BY text")
                .bind(company)
                .fetch_all(&mut *ctx.conn)
                .await?;
        Ok(json!(texts))
    }
}

/// Counts the `entity.create` events it is handed.
struct Counter(Arc<AtomicUsize>);

#[async_trait]
impl Subscriber for Counter {
    fn name(&self) -> &'static str {
        "probe_counter"
    }

    fn wants(&self, topic: &str) -> bool {
        topic == "entity.create"
    }

    async fn handle(&self, _kernel: &Kernel, _event: &Event) -> Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Runs wires too, as a second server's worker would.
struct SecondRunner;

#[async_trait]
impl Subscriber for SecondRunner {
    fn name(&self) -> &'static str {
        "probe_second_runner"
    }

    fn wants(&self, _topic: &str) -> bool {
        true
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        wire::handle_event(kernel, event).await
    }
}

/// Runs `probe.relay` for every `probe.note` event, as the event's user:
/// a subscriber between two wires.
struct Relayer;

#[async_trait]
impl Subscriber for Relayer {
    fn name(&self) -> &'static str {
        "probe_relayer"
    }

    fn wants(&self, topic: &str) -> bool {
        topic == "probe.note"
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        let user = Uuid::parse_str(event.payload["user_id"].as_str().unwrap_or_default())
            .map_err(Error::internal)?;
        let actor = erpcraft_kernel::authz::load_actor(kernel.pool(), user, None).await?;
        let options = erpcraft_kernel::command::Options {
            origin: erpcraft_kernel::command::Origin::Subscriber,
            ..Default::default()
        };
        let input = json!({ "company_id": event.payload["input"]["company_id"],
                            "text": event.payload["input"]["text"] });
        erpcraft_kernel::command::execute_with(kernel, &actor, "probe.relay", input, options)
            .await?;
        Ok(())
    }
}

// ------------------------------------------------------------------ helpers

async fn start(probe: Probe) -> TestApp {
    TestApp::start_with(|builder| builder.module(probe)).await
}

/// A service principal owned by the administrator, granted `permissions`
/// for all companies. Returns its id.
async fn principal(t: &TestApp, code: &str, permissions: Value) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": code, "name": code }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    grant(t, &id, permissions).await;
    id
}

async fn grant(t: &TestApp, user: &str, permissions: Value) {
    let role = t
        .create(
            "role",
            json!({ "name": format!("role {}", Uuid::new_v4()), "permissions": permissions }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": user, "role_id": role, "company_id": null }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A wire that writes a note for every warehouse made.
async fn warehouse_wire(t: &TestApp, run_as: &str) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "wire.create",
            json!({
                "code": "note.warehouses",
                "topic": "entity.create",
                "condition": "event.input.entity == 'warehouse'",
                "command": "probe.note",
                "mapping": {
                    "company_id": { "from": "output.company_id" },
                    "text": { "expr": "'made ' + event.output.code" },
                },
                "run_as": run_as,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["active"], true);
    body["id"].as_str().unwrap().to_owned()
}

async fn warehouse(t: &TestApp, company: &str, code: &str) {
    t.create(
        "warehouse",
        json!({ "company_id": company, "code": code, "name": code }),
    )
    .await;
}

/// Deliver until the outbox has nothing due.
async fn deliver(t: &TestApp) {
    for _ in 0..10 {
        if outbox::deliver_batch(&t.kernel, 100).await.unwrap().total() == 0 {
            return;
        }
    }
    panic!("the outbox does not settle");
}

async fn notes(t: &TestApp) -> Vec<String> {
    sqlx::query_scalar("SELECT text FROM probe_note ORDER BY text")
        .fetch_all(&t.pool)
        .await
        .unwrap()
}

async fn runs(t: &TestApp, input: Value) -> Vec<Value> {
    let (status, body) = t.command(&t.admin, "wire.runs", input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["items"].as_array().unwrap().clone()
}

// -------------------------------------------------------------------- tests

#[tokio::test]
async fn an_event_runs_the_wired_command_as_the_wires_user() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*", "warehouse:read"])).await;
    let id = warehouse_wire(&t, &relay).await;

    // The company and its accounts were made before the wire: nothing.
    deliver(&t).await;
    assert!(notes(&t).await.is_empty());

    warehouse(&t, &c.id, "W1").await;
    // Not before the outbox hands the event over: after commit.
    assert!(notes(&t).await.is_empty());
    deliver(&t).await;
    assert_eq!(notes(&t).await, vec!["made W1"]);

    // As the wire's user, with the wire as origin.
    let (user, origin): (Uuid, String) =
        sqlx::query_as("SELECT user_id, origin FROM audit_log WHERE command = 'probe.note'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(user.to_string(), relay);
    assert_eq!(origin, format!("wire:{id}"));

    // The run is logged with the input the mapping made.
    let log = runs(&t, json!({ "wire_id": id })).await;
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["status"], "ok");
    assert_eq!(log[0]["code"], "note.warehouses");
    assert_eq!(
        log[0]["input"],
        json!({ "company_id": c.id, "text": "made W1" })
    );
    assert_eq!(
        log[0]["event"],
        Value::Null,
        "an event is kept only to retry"
    );

    // The condition filters: an account made now sets nothing off.
    t.create(
        "account",
        json!({ "company_id": c.id, "code": "5000", "name": "Other", "account_type": "expense" }),
    )
    .await;
    deliver(&t).await;
    assert_eq!(notes(&t).await, vec!["made W1"]);
    assert_eq!(runs(&t, json!({ "wire_id": id })).await.len(), 1);

    // What ran because of the event can be asked by the event.
    let event: Uuid = sqlx::query_scalar(
        "SELECT id FROM outbox_event WHERE topic = 'entity.create'
         AND payload->'input'->>'entity' = 'warehouse'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(runs(&t, json!({ "event_id": event })).await.len(), 1);
    // The command it ran carries the cause on in its own event.
    let cause: Value =
        sqlx::query_scalar("SELECT payload->'cause' FROM outbox_event WHERE topic = 'probe.note'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(cause["wire_id"], json!(id));
    assert_eq!(cause["event_id"], json!(event));
    assert_eq!(cause["chain"], json!([id]));

    // An inactive wire runs no more.
    let (status, body) = t
        .command(
            &t.admin,
            "wire.update",
            json!({ "id": id, "active": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    warehouse(&t, &c.id, "W2").await;
    deliver(&t).await;
    assert_eq!(notes(&t).await, vec!["made W1"]);

    t.stop().await;
}

#[tokio::test]
async fn a_failed_run_waits_in_the_retry_list_until_it_is_retried() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    // Not allowed to write notes yet.
    let relay = principal(&t, "relay", json!(["warehouse:read"])).await;
    let id = warehouse_wire(&t, &relay).await;

    warehouse(&t, &c.id, "W1").await;
    deliver(&t).await;
    assert!(notes(&t).await.is_empty());

    // Failed for good: listed, with the event kept and a queue item open.
    let failed = runs(&t, json!({ "status": "failed" })).await;
    assert_eq!(failed.len(), 1, "{failed:?}");
    let run = &failed[0];
    assert_eq!(run["wire_id"], json!(id));
    assert_eq!(run["attempts"], 1);
    assert!(
        run["error"].as_str().unwrap().contains("probe:write"),
        "{run}"
    );
    assert_eq!(run["event"]["input"]["entity"], "warehouse");
    assert!(run["queue_item_id"].is_string(), "{run}");
    let (status, items) = t
        .command(&t.admin, "queue.list", json!({ "queue": wire::QUEUE }))
        .await;
    assert_eq!(status, StatusCode::OK, "{items}");
    assert_eq!(items["total"], 1, "{items}");
    assert_eq!(items["items"][0]["resolve"][0]["command"], "wire.retry");
    // The outbox is not held up by it.
    assert_eq!(
        t.count("SELECT count(*) FROM outbox_event WHERE published_at IS NULL")
            .await,
        0
    );

    // Retrying before the cause is put right fails again, and stays listed.
    let run_id = run["id"].as_str().unwrap().to_owned();
    let (status, again) = t
        .command(&t.admin, "wire.retry", json!({ "run_id": run_id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["status"], "failed");
    assert_eq!(again["attempts"], 2);

    // Put right, then retried: it runs, and the item is closed.
    grant(&t, &relay, json!(["probe:*"])).await;
    let (status, done) = t
        .command(&t.admin, "wire.retry", json!({ "run_id": run_id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["status"], "ok", "{done}");
    assert_eq!(done["event"], Value::Null);
    assert_eq!(notes(&t).await, vec!["made W1"]);
    let (_, items) = t
        .command(&t.admin, "queue.list", json!({ "queue": wire::QUEUE }))
        .await;
    assert_eq!(items["total"], 0, "{items}");
    assert!(runs(&t, json!({ "status": "failed" })).await.is_empty());

    // A run that went through is not retried.
    let (status, body) = t
        .command(&t.admin, "wire.retry", json!({ "run_id": run_id }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Nor by someone without the right to manage wires.
    let reader = t
        .user_with_role("reader@example.com", &["wire:read"], &c.id)
        .await;
    let (status, _) = t
        .command(&reader, "wire.retry", json!({ "run_id": run_id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    t.stop().await;
}

#[tokio::test]
async fn a_wire_does_not_set_itself_off_again() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*"])).await;
    // Every note makes another note: a loop, but for the chain.
    let (status, body) = t
        .command(
            &t.admin,
            "wire.create",
            json!({
                "code": "echo",
                "topic": "probe.note",
                "command": "probe.note",
                "mapping": {
                    "company_id": { "from": "input.company_id" },
                    "text": { "expr": "event.input.text + '!'" },
                },
                "run_as": relay,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();

    let (status, body) = t
        .command(
            &t.admin,
            "probe.note",
            json!({ "company_id": c.id, "text": "hello" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deliver(&t).await;
    deliver(&t).await;
    assert_eq!(notes(&t).await, vec!["hello", "hello!"]);

    let log = runs(&t, json!({ "wire_id": id })).await;
    let statuses: BTreeSet<&str> = log.iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, BTreeSet::from(["ok", "refused"]), "{log:?}");
    let refused = log.iter().find(|r| r["status"] == "refused").unwrap();
    assert_eq!(refused["chain"], json!([id]));
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("set itself off"),
        "{refused}"
    );

    t.stop().await;
}

#[tokio::test]
async fn a_wire_runs_once_per_event_however_many_deliver_it() {
    let t = start(Probe {
        second_runner: true,
        ..Probe::default()
    })
    .await;
    let c = t.company("ACME", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*", "warehouse:read"])).await;
    warehouse_wire(&t, &relay).await;
    deliver(&t).await;

    warehouse(&t, &c.id, "W1").await;
    let event: Event = sqlx::query_as(
        "SELECT id, created_at, topic, payload FROM outbox_event
         WHERE topic = 'entity.create' AND published_at IS NULL",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    // Two workers at once, then the outbox with its two subscribers that
    // run wires.
    let (a, b) = tokio::join!(
        wire::handle_event(&t.kernel, &event),
        wire::handle_event(&t.kernel, &event)
    );
    a.unwrap();
    b.unwrap();
    deliver(&t).await;

    assert_eq!(notes(&t).await, vec!["made W1"]);
    assert_eq!(runs(&t, json!({})).await.len(), 1);
    assert_eq!(
        t.count("SELECT count(*) FROM audit_log WHERE command = 'probe.note'")
            .await,
        1
    );

    t.stop().await;
}

#[tokio::test]
async fn a_module_turned_off_refuses_changes_and_its_wires_pass_by() {
    let seen = Arc::new(AtomicUsize::new(0));
    let t = start(Probe {
        seen: seen.clone(),
        ..Probe::default()
    })
    .await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*", "warehouse:read"])).await;
    let id = warehouse_wire(&t, &relay).await;
    let note = |company: &str, text: &str| json!({ "company_id": company, "text": text });
    let (status, body) = t
        .command(&t.admin, "probe.note", note(&c.id, "before"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    deliver(&t).await;
    let seen_before = seen.load(Ordering::SeqCst);

    // A ledger-zone module cannot be turned off.
    let (status, body) = t
        .command(
            &t.admin,
            "module.disable",
            json!({ "module": "gl", "company_id": c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = t
        .command(
            &t.admin,
            "module.disable",
            json!({ "module": "probe", "company_id": c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], false);
    assert_eq!(body["zone"], "silo");
    let (status, modules) = t
        .command(&t.admin, "module.status", json!({ "company_id": c.id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{modules}");
    let probe = modules
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["module"] == "probe")
        .unwrap();
    assert_eq!(probe["enabled"], false);

    // Its changes are refused for the company, not for the other one.
    let (status, body) = t
        .command(&t.admin, "probe.note", note(&c.id, "during"))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("turned off"), "{body}");
    let (status, body) = t
        .command(&t.admin, "probe.note", note(&other.id, "elsewhere"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Its records stay readable.
    let (status, body) = t
        .command(&t.admin, "probe.notes", json!({ "company_id": c.id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!(["before"]));

    // Its wire passes the company by, and so does its subscriber.
    warehouse(&t, &c.id, "W1").await;
    deliver(&t).await;
    assert!(!notes(&t).await.contains(&"made W1".to_owned()));
    let log = runs(&t, json!({ "wire_id": id })).await;
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["status"], "skipped");
    assert!(log[0]["error"].as_str().unwrap().contains("turned off"));
    assert_eq!(seen.load(Ordering::SeqCst), seen_before);
    // Not the other company.
    warehouse(&t, &other.id, "W2").await;
    deliver(&t).await;
    assert!(notes(&t).await.contains(&"made W2".to_owned()));
    assert_eq!(seen.load(Ordering::SeqCst), seen_before + 1);

    // Back on.
    let (status, body) = t
        .command(
            &t.admin,
            "module.enable",
            json!({ "module": "probe", "company_id": c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(&t.admin, "probe.note", note(&c.id, "after"))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    t.stop().await;
}

#[tokio::test]
async fn meta_describe_lists_the_published_events() {
    let t = start(Probe::default()).await;
    let (status, meta) = t.command(&t.admin, "meta.describe", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    let events = meta["events"].as_array().unwrap();
    let event = |name: &str| {
        events
            .iter()
            .find(|e| e["name"] == name)
            .unwrap_or_else(|| panic!("{name} is not listed"))
    };
    let created = event("entity.create");
    assert_eq!(created["kind"], "command");
    assert_eq!(created["module"], "kernel");
    assert_eq!(created["emitted_by"], json!(["entity.create"]));
    assert_eq!(created["stability"], "stable");
    assert_eq!(created["carries_input"], true);
    let noted = event("probe.noted");
    assert_eq!(noted["kind"], "module");
    assert_eq!(noted["emitted_by"], json!(["probe.note"]));
    assert_eq!(
        noted["payload_schema"]["properties"]["text"]["type"],
        "string"
    );
    // Queries publish nothing.
    assert!(!events.iter().any(|e| e["name"] == "meta.describe"));
    assert!(meta["event_promise"].as_str().unwrap().contains("removed"));
    assert!(meta["event_envelope"]["properties"]["cause"].is_object());
    // Each module says its zone.
    let probe = meta["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "probe")
        .unwrap();
    assert_eq!(probe["zone"], "silo");

    // A module can ask what is installed and do without the rest.
    let registry = t.kernel.registry();
    assert!(registry.has_command("probe.note"));
    assert!(!registry.has_command("absent.command"));
    assert!(registry.has_module("probe"));

    t.stop().await;
}

#[tokio::test]
async fn a_wire_is_checked_when_saved_and_can_be_tried_on_a_sample() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*"])).await;
    let wire = |topic: &str, command: &str| json!({ "code": "probe.w", "topic": topic, "command": command, "run_as": relay });
    for (input, field) in [
        (wire("nothing.happened", "probe.note"), "topic"),
        (wire("entity.create", "probe.notes"), "command"),
        (wire("entity.create", "wire.delete"), "command"),
        (
            {
                let mut w = wire("entity.create", "probe.note");
                w["condition"] = json!("other.x == 1");
                w
            },
            "condition",
        ),
        (
            {
                let mut w = wire("entity.create", "probe.note");
                w["mapping"] = json!({ "text": { "from": "a", "expr": "'b'" } });
                w
            },
            "mapping",
        ),
    ] {
        let (status, body) = t.command(&t.admin, "wire.create", input).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["field"], field, "{body}");
    }

    // Someone who may manage wires runs them only as themselves or as a
    // service principal they own.
    let (manager, _) = t
        .user_with_rules("manager@example.com", json!(["wire:*"]), None)
        .await;
    let (status, body) = t
        .command(&manager, "wire.create", wire("entity.create", "probe.note"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let id = warehouse_wire(&t, &relay).await;
    let sample = json!({
        "command": "entity.create",
        "input": { "entity": "warehouse", "data": { "company_id": c.id, "code": "S1" } },
        "output": { "company_id": c.id, "code": "S1" },
    });
    let (status, tried) = t
        .command(&t.admin, "wire.test", json!({ "id": id, "event": sample }))
        .await;
    assert_eq!(status, StatusCode::OK, "{tried}");
    assert_eq!(tried["matches"], true);
    assert_eq!(
        tried["input"],
        json!({ "company_id": c.id, "text": "made S1" })
    );
    assert_eq!(tried["preview"]["text"], "made S1", "{tried}");
    assert!(notes(&t).await.is_empty(), "a test saves nothing");

    // Another sample the condition turns away.
    let (status, tried) = t
        .command(
            &t.admin,
            "wire.test",
            json!({ "id": id, "try_command": false,
                    "event": { "input": { "entity": "item" }, "output": { "code": "I", "company_id": c.id } } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tried}");
    assert_eq!(tried["matches"], false);

    // A mapping that does not fit the sample says why.
    let (status, tried) = t
        .command(
            &t.admin,
            "wire.test",
            json!({ "id": id, "mapping": { "text": { "from": "output.missing" } },
                    "event": sample }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{tried}");
    assert!(
        tried["mapping_error"]
            .as_str()
            .unwrap()
            .contains("output.missing"),
        "{tried}"
    );

    let (status, list) = t
        .command(&t.admin, "wire.list", json!({ "q": "note" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 1);
    let (status, body) = t
        .command(&t.admin, "wire.delete", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = t.command(&t.admin, "wire.get", json!({ "id": id })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    t.stop().await;
}

// ----------------------------------------------------------- review fixes

const ACTING: &str = "erpcraft-acting-person";

/// Assign a role with `permissions` to `user` in one company.
async fn grant_in(t: &TestApp, user: &str, permissions: Value, company: &str) {
    let role = t
        .create(
            "role",
            json!({ "name": format!("role {}", Uuid::new_v4()), "permissions": permissions }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": user, "role_id": role, "company_id": company }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_device_acting_for_a_person_sets_up_no_wire_or_schedule() {
    let t = start(Probe::default()).await;
    let rights = json!(["wire:*", "schedule:*", "probe:*", "warehouse:read"]);
    let device = principal(&t, "floor.device", rights.clone()).await;
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": device, "name": "device", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let token = body["token"].as_str().unwrap().to_owned();
    let (person, _) = t.user_with_rules("person@example.com", rights, None).await;
    let as_pair = |name: &'static str, input: Value| {
        let (t, token, person) = (&t, token.clone(), person.clone());
        async move {
            t.send(
                "POST",
                &format!("/api/commands/{name}"),
                Some(&token),
                Some(input),
                &[(ACTING, &person)],
            )
            .await
        }
    };
    let wire = json!({ "code": "w.pair", "topic": "entity.create", "command": "probe.note",
                       "run_as": device });
    let any = Uuid::new_v4();
    for (name, input) in [
        ("wire.create", wire.clone()),
        ("wire.update", json!({ "id": any, "description": "x" })),
        ("wire.retry", json!({ "run_id": any })),
        (
            "wire.test",
            json!({ "command": "probe.note", "run_as": device, "event": {} }),
        ),
        (
            "schedule.create",
            json!({ "code": "s.pair", "command": "probe.note", "cron": "0 0 * * * *" }),
        ),
        ("schedule.update", json!({ "id": any, "description": "x" })),
        ("schedule.run_now", json!({ "id": any })),
        ("schedule.install_default", json!({ "default": "nothing" })),
    ] {
        let (status, body) = as_pair(name, input).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{name}: {body}");
        assert!(
            body.to_string().contains("acting for a person"),
            "{name}: {body}"
        );
    }
    // The device alone may: it runs as itself.
    let (status, body) = t
        .send(
            "POST",
            "/api/commands/wire.create",
            Some(&token),
            Some(wire),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_wire_runs_only_on_events_its_user_may_see_and_its_runs_show_them_likewise() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    // Writes notes anywhere, reads warehouses of ACME only.
    let relay = principal(&t, "relay", json!(["probe:*"])).await;
    grant_in(&t, &relay, json!(["warehouse:read"]), &c.id).await;
    let id = warehouse_wire(&t, &relay).await;

    warehouse(&t, &c.id, "W1").await;
    warehouse(&t, &other.id, "W2").await;
    deliver(&t).await;
    // OTHER's warehouse is not the wire's user's to see: no run, no trace.
    assert_eq!(notes(&t).await, vec!["made W1"]);
    let all = runs(&t, json!({ "wire_id": id })).await;
    assert_eq!(all.len(), 1, "{all:?}");
    assert_eq!(all[0]["company_id"], json!(c.id));
    assert_eq!(all[0]["withheld"], false);
    let run_id = all[0]["id"].as_str().unwrap().to_owned();

    // A reader of wires who may read OTHER's warehouses only sees that the
    // run happened, not what it ran with.
    let (outsider, outsider_id) = t
        .user_with_rules("outsider@example.com", json!(["wire:read"]), None)
        .await;
    grant_in(&t, &outsider_id, json!(["warehouse:read"]), &other.id).await;
    let (status, body) = t
        .command(&outsider, "wire.runs", json!({ "wire_id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let run = &body["items"][0];
    assert_eq!(run["id"], json!(run_id));
    assert_eq!(run["withheld"], true, "{run}");
    assert_eq!(run["input"], Value::Null);
    assert_eq!(run["error"], Value::Null);
    assert!(!body.to_string().contains("made W1"), "{body}");

    // One who may read ACME's warehouses sees it whole.
    let (insider, insider_id) = t
        .user_with_rules("insider@example.com", json!(["wire:read"]), None)
        .await;
    grant_in(&t, &insider_id, json!(["warehouse:read"]), &c.id).await;
    let (status, body) = t
        .command(&insider, "wire.runs", json!({ "wire_id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"][0]["withheld"], false);
    assert_eq!(
        body["items"][0]["input"],
        json!({ "company_id": c.id, "text": "made W1" })
    );
    t.stop().await;
}

#[tokio::test]
async fn a_chain_of_wires_holds_through_subscribers_and_is_capped() {
    let t = start(Probe {
        relayer: true,
        ..Probe::default()
    })
    .await;
    let c = t.company("ACME", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*"])).await;
    // probe.note -> (subscriber) probe.relay -> (wire) probe.note -> ...
    let (status, body) = t
        .command(
            &t.admin,
            "wire.create",
            json!({
                "code": "relay.back",
                "topic": "probe.relay",
                "command": "probe.note",
                "mapping": {
                    "company_id": { "from": "input.company_id" },
                    "text": { "expr": "event.input.text + '!'" },
                },
                "run_as": relay,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let (status, body) = t
        .command(
            &t.admin,
            "probe.note",
            json!({ "company_id": c.id, "text": "hello" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for _ in 0..4 {
        deliver(&t).await;
    }
    assert_eq!(notes(&t).await, vec!["hello", "hello!"]);
    let log = runs(&t, json!({ "wire_id": id })).await;
    let statuses: BTreeSet<&str> = log.iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(statuses, BTreeSet::from(["ok", "refused"]), "{log:?}");
    // The subscriber's command carried the cause on.
    let first: Uuid = sqlx::query_scalar(
        "SELECT id FROM outbox_event WHERE topic = 'probe.note' AND payload->'cause' IS NULL",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let causes: Vec<Value> = sqlx::query_scalar(
        "SELECT payload->'cause' FROM outbox_event WHERE topic = 'probe.relay' ORDER BY id",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(causes.len(), 2, "{causes:?}");
    assert_eq!(causes[0]["chain"], json!([]));
    assert_eq!(causes[1]["chain"], json!([id]));
    for cause in &causes {
        assert_eq!(cause["root_event_id"], json!(first), "{cause}");
    }

    // Wires do not run wire or schedule commands.
    let (status, body) = t
        .command(
            &t.admin,
            "wire.create",
            json!({ "code": "kick", "topic": "probe.note", "command": "schedule.run_now",
                    "run_as": relay }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn one_change_sets_off_a_bounded_number_of_wire_runs() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*", "warehouse:read"])).await;
    let fan = wire::MAX_FANOUT + 1;
    // More wires on a warehouse than one event sets off, each writing a
    // note; and as many on every note, each passing it on.
    for n in 0..fan {
        for (code, topic, command, mapping) in [
            (
                format!("a{n:02}"),
                "entity.create",
                "probe.note",
                json!({ "company_id": { "from": "output.company_id" },
                        "text": { "expr": format!("'a{n:02}'") } }),
            ),
            (
                format!("b{n:02}"),
                "probe.note",
                "probe.relay",
                json!({ "company_id": { "from": "input.company_id" } }),
            ),
        ] {
            let (status, body) = t
                .command(
                    &t.admin,
                    "wire.create",
                    json!({ "code": code, "topic": topic, "command": command,
                            "mapping": mapping, "run_as": relay }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
    }
    deliver(&t).await;
    warehouse(&t, &c.id, "W1").await;
    let root: Uuid = sqlx::query_scalar(
        "SELECT id FROM outbox_event WHERE topic = 'entity.create'
         AND payload->'input'->>'entity' = 'warehouse'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    for _ in 0..4 {
        deliver(&t).await;
    }
    // The 21st wire on the warehouse is refused.
    let fanned = t
        .count(&format!(
            "SELECT count(*) FROM wire_run WHERE event_id = '{root}' AND status = 'refused'
             AND error LIKE '%at most {}%'",
            wire::MAX_FANOUT
        ))
        .await;
    assert_eq!(fanned, 1);
    // 20 notes, then 20 x 20 relays wanted: the change stops at the cap.
    let ran = t
        .count(&format!(
            "SELECT count(*) FROM wire_run WHERE root_event_id = '{root}'
             AND status NOT IN ('refused', 'skipped')"
        ))
        .await;
    assert_eq!(ran as usize, wire::MAX_RUNS_PER_ROOT);
    let capped = t
        .count(&format!(
            "SELECT count(*) FROM wire_run WHERE root_event_id = '{root}'
             AND status = 'refused' AND error LIKE '%the most one change sets off%'"
        ))
        .await;
    assert!(capped > 0);
    t.stop().await;
}

#[tokio::test]
async fn a_module_turned_off_is_found_by_the_record_and_fails_closed() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    let tag = t
        .create(
            "probe_tag",
            json!({ "company_id": c.id, "code": "T1", "name": "One" }),
        )
        .await;
    let theirs = t
        .create(
            "probe_tag",
            json!({ "company_id": other.id, "code": "T2", "name": "Two" }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "module.disable",
            json!({ "module": "probe", "company_id": c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let turned_off = |status: StatusCode, body: &Value| {
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body.to_string().contains("turned off"), "{body}");
    };

    // The record's company counts, not the one the input names.
    let (status, body) = t
        .command(
            &t.admin,
            "entity.update",
            json!({ "entity": "probe_tag", "id": tag,
                    "data": { "name": "Moved", "company_id": other.id } }),
        )
        .await;
    turned_off(status, &body);
    // A file or an external key on its record is a change of the module.
    let (status, body) = t
        .command(
            &t.admin,
            "attachment.add",
            json!({ "resource": "probe_tag", "record_id": tag, "name": "a.txt",
                    "content": "x" }),
        )
        .await;
    turned_off(status, &body);
    let (status, body) = t
        .command(
            &t.admin,
            "attachment.add",
            json!({ "resource": "probe_tag", "record_id": theirs, "name": "a.txt",
                    "content": "x" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // No company to tell: refused while any company has it off.
    let (status, body) = t
        .command(&t.admin, "probe.note", json!({ "text": "nowhere" }))
        .await;
    turned_off(status, &body);
    t.stop().await;
}

#[tokio::test]
async fn runs_fail_closed_and_are_cleaned_up() {
    let t = start(Probe::default()).await;
    let c = t.company("ACME", "USD").await;
    let relay = principal(&t, "relay", json!(["probe:*", "warehouse:read"])).await;
    let id = warehouse_wire(&t, &relay).await;
    deliver(&t).await;

    // Scopes it keeps that cannot be read: no run without a cap.
    sqlx::query("UPDATE wire SET scopes = '\"everything\"' WHERE id = $1::uuid")
        .bind(&id)
        .execute(&t.pool)
        .await
        .unwrap();
    warehouse(&t, &c.id, "W1").await;
    deliver(&t).await;
    assert!(notes(&t).await.is_empty());
    let log = runs(&t, json!({ "wire_id": id })).await;
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["status"], "skipped");
    assert!(
        log[0]["error"].as_str().unwrap().contains("scopes"),
        "{log:?}"
    );
    sqlx::query("UPDATE wire SET scopes = NULL WHERE id = $1::uuid")
        .bind(&id)
        .execute(&t.pool)
        .await
        .unwrap();

    // A run is claimed while it runs, and the claim is let go after.
    warehouse(&t, &c.id, "W2").await;
    deliver(&t).await;
    assert_eq!(notes(&t).await, vec!["made W2"]);
    assert_eq!(
        t.count("SELECT count(*) FROM wire_run WHERE claim IS NOT NULL OR status = 'running'")
            .await,
        0
    );

    // A run waiting to be tried again is not, once its wire is off.
    let event: Event = sqlx::query_as(
        "SELECT id, created_at, topic, payload FROM outbox_event
         WHERE topic = 'entity.create' AND payload->'input'->'data'->>'code' = 'W2'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let retrying = "UPDATE wire_run SET status = 'retrying', event = '{}' WHERE event_id = $1";
    sqlx::query(retrying)
        .bind(event.id)
        .execute(&t.pool)
        .await
        .unwrap();
    let (status, body) = t
        .command(
            &t.admin,
            "wire.update",
            json!({ "id": id, "active": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status_of = || async {
        sqlx::query_scalar::<_, String>("SELECT status FROM wire_run WHERE event_id = $1")
            .bind(event.id)
            .fetch_one(&t.pool)
            .await
            .unwrap()
    };
    assert_eq!(status_of().await, "skipped");
    // And when the outbox hands its event over again.
    sqlx::query(retrying)
        .bind(event.id)
        .execute(&t.pool)
        .await
        .unwrap();
    wire::handle_event(&t.kernel, &event).await.unwrap();
    assert_eq!(status_of().await, "skipped");

    // Done runs are cleaned up after a while; a failed one is kept.
    sqlx::query("UPDATE wire_run SET started_at = now() - interval '200 days'")
        .execute(&t.pool)
        .await
        .unwrap();
    let cleaned = erpcraft_kernel::maintenance::clean(
        &t.kernel,
        erpcraft_kernel::maintenance::Retention::default(),
    )
    .await
    .unwrap();
    assert_eq!(cleaned.wire_runs, 2);
    assert_eq!(t.count("SELECT count(*) FROM wire_run").await, 0);
    t.stop().await;
}

// ------------------------------------------------------------ the silo check

/// Crates every module may use: the platform, not another module.
const PLATFORM_CRATES: [&str; 4] = [
    "erpcraft-core",
    "erpcraft-db",
    "erpcraft-rules",
    "erpcraft-kernel",
];
/// Modules whose tables every module may read: the kernel's and the
/// sign-in's, the platform.
const PLATFORM_MODULES: [&str; 2] = ["kernel", "auth"];

/// A workspace crate, and the module it registers if it has one.
struct Package {
    name: String,
    dir: std::path::PathBuf,
    /// Workspace crates it depends on, development ones left out.
    uses: Vec<String>,
    module: Option<String>,
}

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn packages() -> Vec<Package> {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let out = std::process::Command::new(cargo)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
        ])
        .current_dir(workspace_root())
        .output()
        .expect("cargo metadata runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let metadata: Value = serde_json::from_slice(&out.stdout).unwrap();
    let names: BTreeSet<String> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_owned())
        .collect();
    metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let manifest = std::path::PathBuf::from(p["manifest_path"].as_str().unwrap());
            let dir = manifest.parent().unwrap().to_path_buf();
            let uses = p["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["kind"].is_null())
                .map(|d| d["name"].as_str().unwrap().to_owned())
                .filter(|d| names.contains(d))
                .collect();
            let module = std::fs::read_to_string(dir.join("src/lib.rs"))
                .ok()
                .and_then(|lib| module_name(&lib, &dir));
            Package {
                name: p["name"].as_str().unwrap().to_owned(),
                dir,
                uses,
                module,
            }
        })
        .collect()
}

/// Whether a crate's lib.rs implements `Module`.
fn implements_module(source: &str) -> bool {
    source.contains("impl Module for") || source.contains("impl erpcraft_kernel::Module for")
}

/// The name the first `impl Module for`'s `fn name` returns: a literal, or
/// a `const` of the crate (such as `MODULE`) resolved to its literal.
/// `None` when the crate has no `impl Module`, or its name cannot be read
/// (which `silo_zone_modules_reach_no_other_module` refuses).
fn module_name(source: &str, dir: &std::path::Path) -> Option<String> {
    let at = source
        .find("impl Module for")
        .or_else(|| source.find("impl erpcraft_kernel::Module for"))?;
    let rest = &source[at..];
    let rest = &rest[rest.find("fn name(&self)")?..];
    let rest = &rest[rest.find('{')? + 1..];
    let body = rest[..rest.find('}')?].trim();
    if let Some(literal) = body.strip_prefix('"') {
        return Some(literal[..literal.find('"')?].to_owned());
    }
    // A constant: its last path segment, looked up in the crate's sources.
    let ident = body.rsplit("::").next()?.trim();
    let mut files = vec![];
    sources(&dir.join("src"), &mut files);
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        for declared in [
            format!("const {ident}: &str = \""),
            format!("const {ident}: &'static str = \""),
        ] {
            if let Some(at) = text.find(&declared) {
                let rest = &text[at + declared.len()..];
                return Some(rest[..rest.find('"')?].to_owned());
            }
        }
    }
    None
}

/// Every table a module's migrations create, with the module.
fn tables(kernel: &Kernel) -> BTreeMap<String, String> {
    let mut tables = BTreeMap::new();
    for set in kernel.registry().migration_sets() {
        for migration in &set.migrations {
            let sql = migration.sql.to_lowercase();
            for (at, _) in sql.match_indices("create table ") {
                let rest = sql[at + "create table ".len()..].trim_start();
                let rest = rest.strip_prefix("if not exists ").unwrap_or(rest);
                let name: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    tables.insert(name, set.module.clone());
                }
            }
        }
    }
    tables
}

/// The source files of a crate: Rust and SQL.
fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path
                .file_name()
                .is_some_and(|n| n != "target" && n != "tests")
            {
                sources(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs" || e == "sql") {
            out.push(path);
        }
    }
}

/// How a package reaches past the platform into other modules: crates it
/// uses, and other modules' tables its SQL names.
fn violations(package: &Package, tables: &BTreeMap<String, String>) -> Vec<String> {
    let own = package.module.as_deref().unwrap_or_default();
    let mut found: Vec<String> = package
        .uses
        .iter()
        .filter(|d| !PLATFORM_CRATES.contains(&d.as_str()))
        .map(|d| format!("{} uses the crate {d}", package.name))
        .collect();
    let mut files = vec![];
    sources(&package.dir, &mut files);
    for file in files {
        let text = std::fs::read_to_string(&file)
            .unwrap_or_default()
            .to_lowercase();
        for keyword in [
            "from ",
            "join ",
            "into ",
            "update ",
            "references ",
            "table ",
        ] {
            for (at, _) in text.match_indices(keyword) {
                let name: String = text[at + keyword.len()..]
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if let Some(module) = tables.get(&name)
                    && module != own
                    && !PLATFORM_MODULES.contains(&module.as_str())
                {
                    found.push(format!(
                        "{} names the table {name} of {module} in {}",
                        package.name,
                        file.display()
                    ));
                }
            }
        }
    }
    found.sort();
    found.dedup();
    found
}

#[tokio::test]
async fn silo_zone_modules_reach_no_other_module() {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://erpcraft:erpcraft@127.0.0.1:54320/erpcraft".into());
    let pool = sqlx::PgPool::connect_lazy(&url).unwrap();
    let kernel = erpcraft_server::kernel(pool).unwrap();
    let tables = tables(&kernel);
    let packages = packages();
    let registry = kernel.registry();

    // Every crate that implements Module resolves to a module the
    // registry holds, so none is skipped by a name read wrong.
    let unresolved: Vec<String> = packages
        .iter()
        .filter(|p| {
            std::fs::read_to_string(p.dir.join("src/lib.rs"))
                .is_ok_and(|lib| implements_module(&lib))
        })
        .filter(|p| {
            p.module
                .as_deref()
                .is_none_or(|module| !registry.has_module(module))
        })
        .map(|p| format!("{} (read as {:?})", p.name, p.module))
        .collect();
    assert!(
        unresolved.is_empty(),
        "crates implementing Module whose name is not a registered module:\n{}",
        unresolved.join("\n")
    );

    let mut checked = 0;
    let mut found = vec![];
    for package in &packages {
        let Some(module) = &package.module else {
            continue;
        };
        if registry.zone_of(module) == Some(Zone::Silo) {
            checked += 1;
            found.extend(violations(package, &tables));
        }
    }
    assert!(
        found.is_empty(),
        "silo-zone modules reach into other modules:\n{}",
        found.join("\n")
    );
    eprintln!("{checked} silo-zone module crates checked");

    // The check bites: planning, a ledger-zone module, imports other
    // modules and reads their tables, and would fail it.
    let planning = packages
        .iter()
        .find(|p| p.module.as_deref() == Some("planning"))
        .expect("the planning crate is found");
    let reached = violations(planning, &tables);
    assert!(
        reached.iter().any(|v| v.contains("uses the crate")),
        "{reached:?}"
    );
    assert!(
        reached.iter().any(|v| v.contains("names the table")),
        "{reached:?}"
    );
    // And the kernel, the platform itself, is found as a module.
    assert!(packages.iter().any(|p| p.module.as_deref() == Some("gl")));
    // Modules whose name is a constant are read too (they were skipped).
    for name in ["connectors", "notifications"] {
        assert!(
            packages.iter().any(|p| p.module.as_deref() == Some(name)),
            "{name}"
        );
    }
}
