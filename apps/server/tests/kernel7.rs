//! Kernel leftovers of batch 7: previews a handler can tell, link names in
//! `*.get`, undo across keys of several columns, a wipe never without its
//! audit entry, bundles that match rules by code, views by list and name,
//! and carry forms and home pages; and change events with each changed
//! field's value before and after, kept from readers who may not read it.

use crate::common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::JsonSchema;
use erpcraft_kernel::outbox;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, EntityMeta, Error, FieldMeta, FieldType, Migration,
    Module, Result, Uuid, async_trait, command,
};
use serde::Deserialize;
use serde_json::{Value, json};

// ------------------------------------------------------------ test module

/// Orders with a requested date and a price, and marks a wire writes.
struct Chg;

impl Module for Chg {
    fn name(&self) -> &'static str {
        "chg"
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![Migration {
            version: 1,
            name: "chg",
            sql: "CREATE TABLE chg_order (
                      id uuid PRIMARY KEY,
                      company_id uuid NOT NULL REFERENCES company (id),
                      code text NOT NULL,
                      requested_date date,
                      price numeric
                  );
                  CREATE TABLE chg_mark (
                      id uuid PRIMARY KEY,
                      company_id uuid NOT NULL,
                      text text NOT NULL
                  );",
        }]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        vec![
            EntityMeta::new("chg_order", "Change order")
                .field(
                    FieldMeta::new("company_id", "Company", FieldType::link("company"))
                        .required()
                        .immutable(),
                )
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new(
                    "requested_date",
                    "Requested date",
                    FieldType::Date,
                ))
                .field(FieldMeta::new("price", "Price", FieldType::Decimal))
                .company_field("company_id"),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(Mark), command(Peek), command(Reprice), command(Tag)]
    }

    fn policies(&self) -> Vec<erpcraft_kernel::PolicyPoint> {
        vec![erpcraft_kernel::PolicyPoint::new(
            PEEK_POINT,
            "Asked when a peek names a company.",
        )]
    }

    fn scan_actions(&self) -> Vec<erpcraft_kernel::scan::ScanAction> {
        vec![erpcraft_kernel::scan::ScanAction::new(
            "item", "chg.tag", "Tag",
        )]
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "erpcraft_kernel::schemars")]
#[serde(deny_unknown_fields)]
struct RepriceInput {
    /// The company the command acts in.
    company_id: Uuid,
    /// The orders to reprice; the first is the command's subject.
    ids: Vec<Uuid>,
    /// The new price.
    price: String,
}

/// Reprice orders, noting each change.
struct Reprice;

#[async_trait]
impl Command for Reprice {
    type Input = RepriceInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("chg.reprice", "Reprice orders.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RepriceInput) -> Result<Value> {
        for (n, id) in input.ids.iter().enumerate() {
            let before: Value = sqlx::query_scalar(
                "SELECT jsonb_build_object('price', price::text) FROM chg_order WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&mut *ctx.conn)
            .await?;
            sqlx::query("UPDATE chg_order SET price = $2::numeric WHERE id = $1")
                .bind(id)
                .bind(&input.price)
                .execute(&mut *ctx.conn)
                .await?;
            ctx.note_change("chg_order", *id, &before, &json!({ "price": input.price }));
            if n == 0 {
                ctx.touch("chg_order", *id);
            }
        }
        Ok(json!({ "company_id": input.company_id }))
    }
}

/// Tag a record: a scan action on records of no company.
struct Tag;

#[async_trait]
impl Command for Tag {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("chg.tag", "Tag a record.").permission("chg:tag")
    }

    async fn run(&self, _ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        Ok(input)
    }
}

#[derive(Deserialize, JsonSchema)]
#[schemars(crate = "erpcraft_kernel::schemars")]
#[serde(deny_unknown_fields)]
struct MarkInput {
    /// The company.
    company_id: Uuid,
    /// What to write.
    text: String,
}

/// Write a mark.
struct Mark;

#[async_trait]
impl Command for Mark {
    type Input = MarkInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("chg.mark", "Write a mark.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: MarkInput) -> Result<Value> {
        if input.text.is_empty() {
            return Err(Error::field("text", "is required"));
        }
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO chg_mark (id, company_id, text) VALUES ($1, $2, $3)")
            .bind(id)
            .bind(input.company_id)
            .bind(&input.text)
            .execute(&mut *ctx.conn)
            .await?;
        Ok(json!({ "id": id, "company_id": input.company_id, "text": input.text }))
    }
}

/// The policy point a peek with a company asks.
const PEEK_POINT: &str = "chg.peek_asked";

/// What each peek's `is_trial` said, in order.
fn trials() -> &'static std::sync::Mutex<Vec<bool>> {
    static TRIALS: std::sync::OnceLock<std::sync::Mutex<Vec<bool>>> = std::sync::OnceLock::new();
    TRIALS.get_or_init(Default::default)
}

/// Say whether the run is a preview, or a trial.
struct Peek;

#[async_trait]
impl Command for Peek {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("chg.peek", "Say whether this run is a preview.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        // With a company, a policy point is asked first.
        if let Some(company) = input["company_id"].as_str().and_then(|c| c.parse().ok()) {
            ctx.decide(PEEK_POINT, company, json!({})).await?;
        }
        trials().lock().unwrap().push(ctx.is_trial());
        Ok(json!({ "preview": ctx.is_preview(), "trial": ctx.is_trial() }))
    }
}

// ---------------------------------------------------------------- helpers

async fn start() -> TestApp {
    TestApp::start_with(|builder| builder.module(Chg)).await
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

async fn admin_id(t: &TestApp) -> Uuid {
    sqlx::query_scalar("SELECT id FROM app_user WHERE is_admin ORDER BY created_at LIMIT 1")
        .fetch_one(&t.pool)
        .await
        .unwrap()
}

/// A service principal granted `permissions` for all companies.
async fn principal(t: &TestApp, code: &str, permissions: Value) -> String {
    principal_in(t, code, permissions, Value::Null).await
}

/// A service principal granted `permissions` in `company` (null: all).
async fn principal_in(t: &TestApp, code: &str, permissions: Value, company: Value) -> String {
    let body = ok(
        t,
        &t.admin,
        "service_principal.create",
        json!({ "code": code, "name": code }),
    )
    .await;
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": format!("role {code}"), "permissions": permissions }),
        )
        .await;
    ok(
        t,
        &t.admin,
        "user.assign_role",
        json!({ "user_id": id, "role_id": role, "company_id": company }),
    )
    .await;
    id
}

async fn marks(t: &TestApp) -> Vec<String> {
    sqlx::query_scalar("SELECT text FROM chg_mark ORDER BY text")
        .fetch_all(&t.pool)
        .await
        .unwrap()
}

// ------------------------------------------------------------------ tests

#[tokio::test]
async fn a_handler_tells_a_preview() {
    let t = start().await;
    let actor = erpcraft_kernel::authz::load_actor(&t.pool, admin_id(&t).await, None)
        .await
        .unwrap();
    let run = |preview: bool| {
        let (kernel, actor) = (t.kernel.clone(), actor.clone());
        async move {
            erpcraft_kernel::command::execute_with(
                &kernel,
                &actor,
                "chg.peek",
                json!({}),
                erpcraft_kernel::command::Options {
                    preview,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .output
        }
    };
    assert_eq!(run(true).await["preview"], true);
    assert_eq!(run(false).await["preview"], false);
    t.stop().await;
}

#[tokio::test]
async fn change_events_carry_before_and_after_to_those_who_may_read_them() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    // Price is a field some readers may not read.
    let open = principal(
        &t,
        "open_reader",
        json!(["chg_order:read", "chg:*", "chg_mark:*"]),
    )
    .await;
    let blind = principal(
        &t,
        "blind_reader",
        json!(["chg_order:read", "chg:*",
               { "deny": "chg_order:read", "fields": ["price"] }]),
    )
    .await;
    let wire = |code: &str, condition: &str, text: &str, run_as: &str| {
        json!({
            "code": code,
            "topic": "entity.update",
            "condition": condition,
            "command": "chg.mark",
            "mapping": {
                "company_id": { "from": "input.data.company_id" },
                "text": { "expr": text },
            },
            "input": { "company_id": c.id },
            "run_as": run_as,
        })
    };
    for input in [
        wire(
            "moved",
            "has(event.changes.requested_date) && \
             event.changes.requested_date.before != event.changes.requested_date.after",
            "'moved to ' + event.changes.requested_date.after",
            &open,
        ),
        wire(
            "priced.open",
            "has(event.changes.price)",
            "'open saw ' + event.changes.price.after",
            &open,
        ),
        wire(
            "priced.blind",
            "has(event.changes.price)",
            "'blind saw ' + event.changes.price.after",
            &blind,
        ),
    ] {
        let mut input = input;
        if let Some(map) = input["mapping"].as_object_mut() {
            map.remove("company_id");
        }
        ok(&t, &t.admin, "wire.create", input).await;
    }
    let order = ok(
        &t,
        &t.admin,
        "entity.create",
        json!({ "entity": "chg_order", "data": { "company_id": c.id, "code": "O1",
                "requested_date": "2027-01-05", "price": "10" } }),
    )
    .await;
    deliver(&t).await;

    // A change of price alone: the date wire does not fire.
    ok(
        &t,
        &t.admin,
        "entity.update",
        json!({ "entity": "chg_order", "id": order["id"], "data": { "price": "12" } }),
    )
    .await;
    deliver(&t).await;
    // Only the reader who may read the price saw it.
    assert_eq!(marks(&t).await, vec!["open saw 12"]);
    // The payload, as webhooks send it, does not carry the price.
    let (payload, restricted): (Value, Option<Value>) = sqlx::query_as(
        "SELECT payload, restricted_changes FROM outbox_event WHERE topic = 'entity.update'
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(payload["changes"], json!({}), "{payload}");
    assert_eq!(payload["changes_of"]["resource"], "chg_order");
    let restricted = restricted.expect("the price is kept beside the event");
    assert_eq!(
        restricted[0]["changes"]["price"]["after"], "12",
        "{restricted}"
    );
    assert!(
        !payload.to_string().contains("\"before\""),
        "no value before reaches the payload: {payload}"
    );

    // A change of the requested date: the date wire fires, once.
    ok(
        &t,
        &t.admin,
        "entity.update",
        json!({ "entity": "chg_order", "id": order["id"],
                "data": { "requested_date": "2027-02-01" } }),
    )
    .await;
    deliver(&t).await;
    assert_eq!(marks(&t).await, vec!["moved to 2027-02-01", "open saw 12"]);
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM outbox_event WHERE topic = 'entity.update' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        payload["changes"]["requested_date"],
        json!({ "before": "2027-01-05", "after": "2027-02-01" }),
        "{payload}"
    );

    // The audit entry keeps every change, for holders of audit:read.
    let log = ok(
        &t,
        &t.admin,
        "audit.list",
        json!({ "command": "entity.update", "limit": 5 }),
    )
    .await;
    let price = log["items"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|e| e["changes"][0]["changes"].get("price").cloned())
        .expect("the price change is in the log");
    assert_eq!(price, json!({ "before": "10", "after": "12" }));
    // A reader without audit:read sees no changes in a record's history.
    let (reader, _) = t
        .user_with_rules("reader@example.com", json!(["chg_order:read"]), None)
        .await;
    let history = ok(
        &t,
        &reader,
        "audit.history",
        json!({ "resource": "chg_order", "id": order["id"] }),
    )
    .await;
    assert!(
        history["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["changes"].is_null()),
        "{history}"
    );
    // meta.describe documents the member.
    let described = ok(&t, &t.admin, "meta.describe", json!({})).await;
    assert!(
        described.to_string().contains("changes_of"),
        "the event envelope names its changes"
    );
    t.stop().await;
}

#[tokio::test]
async fn document_get_names_its_links() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    let draft = t.draft(&t.admin, &c, "25.00").await;
    let doc_type = draft["doc_type"].as_str().unwrap().to_owned();
    let got = ok(
        &t,
        &t.admin,
        "document.get",
        json!({ "doc_type": doc_type, "id": draft["id"] }),
    )
    .await;
    let cash = &got["link_names"][&c.cash];
    assert_eq!(cash["available"], true, "{got}");
    assert!(cash["label"].as_str().unwrap() != "not available", "{cash}");

    // A reader of the document who may not read accounts.
    let (reader, _) = t
        .user_with_rules(
            "docs@example.com",
            json!([format!("{doc_type}:read")]),
            Some(&c.id),
        )
        .await;
    let got = ok(
        &t,
        &reader,
        "document.get",
        json!({ "doc_type": doc_type, "id": draft["id"] }),
    )
    .await;
    assert_eq!(
        got["link_names"][&c.cash]["label"], "not available",
        "{got}"
    );
    assert_eq!(got["link_names"][&c.cash]["available"], false);

    // entity.get and record.get name theirs too.
    let account = ok(
        &t,
        &t.admin,
        "entity.get",
        json!({ "entity": "account", "id": c.cash }),
    )
    .await;
    assert_eq!(
        account["_link_names"][&c.id]["available"], true,
        "{account}"
    );
    t.stop().await;
}

fn maintenance() {
    erpcraft_kernel::import::set_maintenance_url(
        std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://erpcraft:erpcraft@127.0.0.1:54320/erpcraft".into()),
    );
}

#[tokio::test]
async fn a_wipe_never_commits_without_its_audit_entry() {
    maintenance();
    let t = start().await;
    let practice = ok(
        &t,
        &t.admin,
        "entity.create",
        json!({ "entity": "company", "data": { "code": "PRAC", "name": "Rehearsal",
                "base_currency": "USD", "practice": true } }),
    )
    .await;
    // The audit entry of the wipe cannot be written.
    sqlx::raw_sql(
        "CREATE FUNCTION chg_no_wipe_audit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             IF NEW.command = 'import.practice_wipe' THEN
                 RAISE EXCEPTION 'no audit today';
             END IF;
             RETURN NEW;
         END $$;
         CREATE TRIGGER chg_no_wipe_audit BEFORE INSERT ON audit_log
             FOR EACH ROW EXECUTE FUNCTION chg_no_wipe_audit();",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    let (status, body) = t
        .command(
            &t.admin,
            "import.practice_wipe",
            json!({ "company_id": practice["id"], "confirm": "PRAC" }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(
        t.count("SELECT count(*) FROM company WHERE code = 'PRAC'")
            .await,
        1,
        "a wipe that could not be audited did not happen"
    );

    sqlx::raw_sql("DROP TRIGGER chg_no_wipe_audit ON audit_log")
        .execute(&t.pool)
        .await
        .unwrap();
    ok(
        &t,
        &t.admin,
        "import.practice_wipe",
        json!({ "company_id": practice["id"], "confirm": "PRAC" }),
    )
    .await;
    assert_eq!(
        t.count("SELECT count(*) FROM company WHERE code = 'PRAC'")
            .await,
        0
    );
    assert_eq!(
        t.count(
            "SELECT count(*) FROM audit_log WHERE command = 'import.practice_wipe'
             AND input->>'stage' = 'wiped'"
        )
        .await,
        1
    );
    t.stop().await;
}

#[tokio::test]
async fn a_key_of_two_columns_blocks_undo() {
    let t = start().await;
    t.create(
        "external_system",
        json!({ "code": "old", "name": "The system before" }),
    )
    .await;
    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": "No,Name\nC1,First\n", "filename": "file.csv",
                "mapping": {
                    "command": "entity.create",
                    "key": { "system": "old", "column": "No" },
                    "fields": [
                        { "path": "entity", "value": "customer" },
                        { "path": "data.code", "column": "No" },
                        { "path": "data.name", "column": "Name" },
                    ],
                } }),
    )
    .await;
    ok(&t, &t.admin, "import.run", json!({ "id": import["id"] })).await;
    erpcraft_kernel::import::work(&t.kernel, None)
        .await
        .unwrap();
    let ready = ok(
        &t,
        &t.admin,
        "import.undo_check",
        json!({ "id": import["id"] }),
    )
    .await;
    assert_eq!(ready["ready"], true, "{ready}");

    // Another table refers to the customer by a key of two columns.
    sqlx::raw_sql(
        "ALTER TABLE customer ADD CONSTRAINT customer_id_code UNIQUE (id, code);
         CREATE TABLE chg_pair (
             id uuid PRIMARY KEY,
             customer_id uuid NOT NULL,
             customer_code text NOT NULL,
             FOREIGN KEY (customer_id, customer_code) REFERENCES customer (id, code)
         );
         INSERT INTO chg_pair (id, customer_id, customer_code)
         SELECT gen_random_uuid(), id, code FROM customer WHERE code = 'C1';",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    let check = ok(
        &t,
        &t.admin,
        "import.undo_check",
        json!({ "id": import["id"] }),
    )
    .await;
    assert_eq!(check["ready"], false, "{check}");
    let blocker = &check["rows"][0]["blockers"][0];
    assert_eq!(blocker["kind"], "referenced", "{check}");
    assert!(
        blocker["message"]
            .as_str()
            .unwrap_or_default()
            .contains("customer_id, customer_code")
            || blocker.to_string().contains("customer_id, customer_code"),
        "{blocker}"
    );
    let (status, body) = t
        .command(&t.admin, "import.undo", json!({ "id": import["id"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(t.count("SELECT count(*) FROM customer").await, 1);
    t.stop().await;
}

// ---------------------------------------------------------------- bundles

async fn apply(t: &TestApp, token: &str, bundle: &Value) -> Value {
    let plan = ok(t, token, "bundle.preview", json!({ "bundle": bundle })).await;
    ok(
        t,
        token,
        "bundle.apply",
        json!({ "bundle": bundle, "digest": plan["digest"] }),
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

fn rules_bundle(version: &str, condition: &str) -> Value {
    json!({
        "format": "erpcraft.bundle", "format_version": 1, "name": "guard",
        "version": version,
        "policy_rules": [{
            "code": "big_bundles", "point": "bundle.apply", "effect": "refuse",
            "condition": condition, "message": "too big",
        }],
    })
}

#[tokio::test]
async fn a_rule_whose_condition_changed_updates_in_place() {
    let t = start().await;
    apply(&t, &t.admin, &rules_bundle("1", "facts.adds > 100")).await;
    let applied = apply(&t, &t.admin, &rules_bundle("2", "facts.adds > 200")).await;
    assert_eq!(
        item(&applied, "policy_rule")["action"],
        "change",
        "{applied}"
    );
    assert_eq!(
        t.count("SELECT count(*) FROM policy_rule WHERE point = 'bundle.apply'")
            .await,
        1
    );
    let condition: String =
        sqlx::query_scalar("SELECT condition FROM policy_rule WHERE code = 'big_bundles'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(condition, "facts.adds > 200");
    t.stop().await;
}

fn view_bundle(version: &str, columns: Value) -> Value {
    json!({
        "format": "erpcraft.bundle", "format_version": 1, "name": "views",
        "version": version,
        "saved_views": [{
            "resource": "item", "name": "Stocked items", "view_type": "table",
            "definition": { "columns": columns },
        }],
    })
}

#[tokio::test]
async fn another_admin_updates_a_view_one_admin_installed() {
    let t = start().await;
    apply(&t, &t.admin, &view_bundle("1", json!(["code"]))).await;
    let (other, _) = t
        .user_with_rules("second-admin@example.com", json!(["*"]), None)
        .await;
    let applied = apply(&t, &other, &view_bundle("2", json!(["code", "name"]))).await;
    assert_eq!(
        item(&applied, "saved_view")["action"],
        "change",
        "{applied}"
    );
    assert_eq!(
        t.count("SELECT count(*) FROM saved_view WHERE name = 'Stocked items'")
            .await,
        1
    );
    let columns: Value = sqlx::query_scalar(
        "SELECT definition->'columns' FROM saved_view WHERE name = 'Stocked items'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(columns, json!(["code", "name"]));
    t.stop().await;
}

fn desk_bundle(version: &str, form_title: &str) -> Value {
    json!({
        "format": "erpcraft.bundle", "format_version": 1, "name": "desk",
        "version": version,
        "saved_views": [{
            "resource": "item", "name": "Desk items", "view_type": "table",
            "definition": { "columns": ["code"] }, "shared_with_roles": ["Desk clerks"],
        }],
        "forms": [{
            "name": "desk.mark", "title": form_title, "command": "chg.mark",
            "fields": [
                { "name": "company_id", "label": "Company", "kind": "text", "required": true },
                { "name": "text", "label": "Text", "kind": "text", "required": true },
            ],
            "shared_with_roles": ["Desk clerks"],
        }],
        "home_pages": [{
            "role": "Desk clerks", "title": "Desk",
            "blocks": [
                { "kind": "view", "view": "item/Desk items" },
                { "kind": "form", "form": "desk.mark" },
            ],
        }],
    })
}

#[tokio::test]
async fn forms_and_home_pages_travel_in_bundles() {
    let t = start().await;
    t.create(
        "role",
        json!({ "name": "Desk clerks", "permissions": ["item:read"] }),
    )
    .await;
    let applied = apply(&t, &t.admin, &desk_bundle("1", "Mark")).await;
    assert_eq!(applied["adds"], 3, "{applied}");
    assert_eq!(t.count("SELECT count(*) FROM form_def").await, 1);
    assert_eq!(t.count("SELECT count(*) FROM home_page").await, 1);

    // Exported, the page names its view by list and name, and carries it.
    let exported = ok(
        &t,
        &t.admin,
        "bundle.export",
        json!({ "name": "desk", "version": "1", "forms": ["desk.mark"],
                "home_pages": ["Desk clerks"], "saved_views": false }),
    )
    .await;
    assert_eq!(exported["forms"][0]["title"], "Mark", "{exported}");
    assert_eq!(
        exported["home_pages"][0]["blocks"][0]["view"], "item/Desk items",
        "{exported}"
    );
    assert_eq!(exported["saved_views"][0]["name"], "Desk items");
    // Applied again, it changes nothing.
    let again = ok(
        &t,
        &t.admin,
        "bundle.preview",
        json!({ "bundle": exported }),
    )
    .await;
    assert_eq!(again["adds"], 0, "{again}");
    assert_eq!(again["changes"], 0, "{again}");

    // A new version changes the form in place.
    let applied = apply(&t, &t.admin, &desk_bundle("2", "Mark it")).await;
    assert_eq!(item(&applied, "form")["action"], "change", "{applied}");
    let title: String = sqlx::query_scalar("SELECT title FROM form_def WHERE name = 'desk.mark'")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(title, "Mark it");

    // Removed, the page, the form and the view go.
    let plan = ok(
        &t,
        &t.admin,
        "bundle.preview_remove",
        json!({ "name": "desk" }),
    )
    .await;
    ok(
        &t,
        &t.admin,
        "bundle.remove",
        json!({ "name": "desk", "digest": plan["digest"] }),
    )
    .await;
    assert_eq!(t.count("SELECT count(*) FROM form_def").await, 0);
    assert_eq!(t.count("SELECT count(*) FROM home_page").await, 0);
    assert_eq!(
        t.count("SELECT count(*) FROM saved_view WHERE name = 'Desk items'")
            .await,
        0
    );
    t.stop().await;
}

// --------------------------------------------------------- review fixes

#[tokio::test]
async fn another_companys_changes_reach_only_readers_of_that_record() {
    let t = start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    let perms = json!(["chg_order:read", "chg:*", "chg_mark:*"]);
    let everywhere = principal(&t, "everywhere", perms.clone()).await;
    let only_a = principal_in(&t, "only_a", perms, json!(a.id)).await;
    for (code, text, run_as) in [
        ("more.all", "'more for all'", &everywhere),
        ("more.a", "'more for a'", &only_a),
    ] {
        ok(
            &t,
            &t.admin,
            "wire.create",
            json!({
                "code": code, "topic": "chg.reprice",
                "condition": "has(event.more_changes)",
                "command": "chg.mark",
                "mapping": { "text": { "expr": text } },
                "input": { "company_id": a.id },
                "run_as": run_as,
            }),
        )
        .await;
    }
    let order = |company: &str, code: &str| {
        json!({ "entity": "chg_order", "data": { "company_id": company, "code": code,
                "price": "10" } })
    };
    let mine = ok(&t, &t.admin, "entity.create", order(&a.id, "A1")).await;
    let theirs = ok(&t, &t.admin, "entity.create", order(&b.id, "B1")).await;
    deliver(&t).await;

    ok(
        &t,
        &t.admin,
        "chg.reprice",
        json!({ "company_id": a.id, "ids": [mine["id"], theirs["id"]], "price": "11" }),
    )
    .await;
    deliver(&t).await;
    // Only the wire whose user may read the other company's order saw it.
    assert_eq!(marks(&t).await, vec!["more for all"]);
    // A webhook of the event's company is not sent the other company's
    // values: they are kept beside the event.
    let (payload, restricted): (Value, Option<Value>) = sqlx::query_as(
        "SELECT payload, restricted_changes FROM outbox_event WHERE topic = 'chg.reprice'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(payload["changes"]["price"]["after"], "11", "{payload}");
    assert!(payload.get("more_changes").is_none(), "{payload}");
    let restricted = restricted.expect("the other company's change is kept beside");
    assert_eq!(restricted[0]["id"], theirs["id"], "{restricted}");
    t.stop().await;
}

fn shared_view_bundle() -> Value {
    json!({
        "format": "erpcraft.bundle", "format_version": 1, "name": "shared",
        "version": "1",
        "saved_views": [
            { "resource": "item", "name": "Team items", "view_type": "table",
              "definition": { "columns": ["code"] } },
            { "resource": "item", "name": "My items", "view_type": "table",
              "definition": { "columns": ["code"] } },
        ],
    })
}

#[tokio::test]
async fn a_bundle_never_takes_over_or_removes_another_persons_view() {
    let t = start().await;
    let role = t
        .create(
            "role",
            json!({ "name": "Clerks", "permissions": ["item:read"] }),
        )
        .await;
    let (other, _) = t
        .user_with_rules("view-owner@example.com", json!(["*"]), None)
        .await;
    // Another person's view, shared with a role, of the same list and name.
    let theirs = ok(
        &t,
        &other,
        "view.save",
        json!({ "resource": "item", "name": "Team items", "view_type": "table",
                "columns": ["code", "name"], "shared_with_roles": [role] }),
    )
    .await;
    // The caller's own view, which the bundle takes over.
    let own = ok(
        &t,
        &t.admin,
        "view.save",
        json!({ "resource": "item", "name": "My items", "view_type": "table",
                "columns": ["name"] }),
    )
    .await;
    let applied = apply(&t, &t.admin, &shared_view_bundle()).await;
    let team = applied["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["key"] == "item/Team items")
        .unwrap();
    assert_eq!(team["action"], "add", "{applied}");
    assert_eq!(
        t.count("SELECT count(*) FROM saved_view WHERE name = 'Team items'")
            .await,
        2
    );
    let columns: Value =
        sqlx::query_scalar("SELECT definition->'columns' FROM saved_view WHERE id = $1::uuid")
            .bind(theirs["id"].as_str().unwrap())
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(columns, json!(["code", "name"]), "their view is untouched");

    // Removed: the view the bundle made goes; theirs, and the caller's
    // own that the bundle took over, stay.
    let plan = ok(
        &t,
        &t.admin,
        "bundle.preview_remove",
        json!({ "name": "shared" }),
    )
    .await;
    ok(
        &t,
        &t.admin,
        "bundle.remove",
        json!({ "name": "shared", "digest": plan["digest"] }),
    )
    .await;
    let left: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM saved_view WHERE resource = 'item' ORDER BY id")
            .fetch_all(&t.pool)
            .await
            .unwrap();
    let mut want: Vec<Uuid> = [&theirs["id"], &own["id"]]
        .iter()
        .map(|v| v.as_str().unwrap().parse().unwrap())
        .collect();
    want.sort();
    assert_eq!(left, want);
    t.stop().await;
}

#[tokio::test]
async fn a_run_waiting_for_approval_is_a_trial() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    // A real run is no trial.
    ok(&t, &t.admin, "chg.peek", json!({ "company_id": c.id })).await;
    assert_eq!(trials().lock().unwrap().pop(), Some(false));
    // Every peek with a company now waits for approval: its run is rolled
    // back, so the handler is told it is a trial.
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": c.id, "point": PEEK_POINT, "effect": "approve",
                    "priority": 1, "condition": null, "approver_permission": "chg:approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (_, waiting) = t
        .command(&t.admin, "chg.peek", json!({ "company_id": c.id }))
        .await;
    assert_eq!(waiting["status"], "pending_approval", "{waiting}");
    assert_eq!(trials().lock().unwrap().pop(), Some(true));
    t.stop().await;
}

async fn scan(t: &TestApp, token: &str, raw: &str) -> Value {
    ok(t, token, "scan.resolve", json!({ "raw": raw })).await
}

#[tokio::test]
async fn scan_actions_on_shared_records_need_a_grant_for_all_companies() {
    let t = start().await;
    let c = t.company("ACME", "USD").await;
    t.create("item", json!({ "code": "TAGME", "name": "Tag me" }))
        .await;
    let (scoped, _) = t
        .user_with_rules(
            "scoped@example.com",
            json!(["item:read", "chg:tag"]),
            Some(&c.id),
        )
        .await;
    let (global, _) = t
        .user_with_rules("global@example.com", json!(["item:read", "chg:tag"]), None)
        .await;
    let found = scan(&t, &scoped, "TAGME").await;
    assert_eq!(found["outcome"], "found", "{found}");
    assert_eq!(found["matches"][0]["actions"], json!([]), "{found}");
    let found = scan(&t, &global, "TAGME").await;
    assert_eq!(
        found["matches"][0]["actions"][0]["command"], "chg.tag",
        "{found}"
    );
    t.stop().await;
}

#[tokio::test]
async fn other_companies_codes_do_not_crowd_out_a_scan() {
    let t = start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    let main = t
        .create(
            "warehouse",
            json!({ "company_id": a.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    ok(
        &t,
        &t.admin,
        "code.link",
        json!({ "value": "BIN-7", "symbology": "code128", "resource": "warehouse",
                "record_id": main }),
    )
    .await;
    // Older rows of the same text, in another company.
    sqlx::query(
        "INSERT INTO code (id, value, symbology, resource, record_id, company_id, created_by,
             created_at)
         SELECT gen_random_uuid(), 'BIN-7', 'code128', 'warehouse', gen_random_uuid(),
             $1::uuid, $2, now() - interval '1 day'
         FROM generate_series(1, 250)",
    )
    .bind(&b.id)
    .bind(admin_id(&t).await)
    .execute(&t.pool)
    .await
    .unwrap();
    let (reader, _) = t
        .user_with_rules("bins@example.com", json!(["warehouse:read"]), Some(&a.id))
        .await;
    let found = scan(&t, &reader, "BIN-7").await;
    assert_eq!(found["outcome"], "found", "{found}");
    assert_eq!(found["matches"][0]["id"], main.as_str());
    t.stop().await;
}
