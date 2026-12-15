//! Payloads: files stored as they came on channels modules declare. The
//! same bytes are one payload per channel and company (or sender), the
//! bytes never change and never reach the audit log or the events, and a
//! module learns of a new file from the `payload.store` event.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use base64::Engine as _;
use common::TestApp;
use erpcraft_kernel::payload::{self, PayloadChannel};
use erpcraft_kernel::queue::{self, NewItem, QueueMeta, Severity};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, Event, Kernel, Module, Result, Subscriber, async_trait,
    command, outbox,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// What the test module's subscriber saw of its channel: names and bytes.
#[derive(Default)]
struct Listener {
    seen: Mutex<Vec<(String, Vec<u8>)>>,
}

#[async_trait]
impl Subscriber for Listener {
    fn name(&self) -> &'static str {
        "feed_listener"
    }

    fn wants(&self, topic: &str) -> bool {
        topic == payload::TOPIC
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        // Its own channel only.
        if event.payload["output"]["channel"] != "feed.rows" {
            return Ok(());
        }
        let (info, bytes) = payload::of_event(kernel, event).await?;
        self.seen
            .lock()
            .unwrap()
            .push((info.filename.unwrap_or_default(), bytes));
        Ok(())
    }
}

/// A module with two channels, a queue, and a command that opens an item
/// in it about a payload.
struct Feed {
    listener: Arc<Listener>,
}

impl Module for Feed {
    fn name(&self) -> &'static str {
        "feed"
    }

    fn payload_channels(&self) -> Vec<PayloadChannel> {
        vec![
            PayloadChannel::new("feed.rows", "Rows", "feed_rows:store")
                .max_bytes(64)
                .media_types(&["text/csv"]),
            PayloadChannel::new("feed.raw", "Raw", "feed_raw:store"),
        ]
    }

    fn queues(&self) -> Vec<QueueMeta> {
        vec![QueueMeta::new(
            "feed.review",
            "Rows to review",
            "Rows that could not be read.",
            "feed_review:read",
            "feed_review:close",
        )]
    }

    fn subscribers(&self) -> Vec<Arc<dyn Subscriber>> {
        vec![self.listener.clone()]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(Flag)]
    }
}

struct Flag;

#[async_trait]
impl Command for Flag {
    /// `{"payload_id": ...}`.
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("feed.flag", "Open a review item about a payload.")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        let payload_id = Uuid::parse_str(input["payload_id"].as_str().unwrap()).unwrap();
        let id = queue::open(
            ctx,
            NewItem {
                queue: "feed.review".into(),
                key: format!("{payload_id}#1"),
                company_id: None,
                severity: Severity::Error,
                title: "Row 1 cannot be read".into(),
                findings: vec![],
                resolve: vec![],
                subject: None,
                payload_id: Some(payload_id),
            },
        )
        .await?;
        Ok(json!({ "id": id }))
    }
}

async fn start() -> (TestApp, Arc<Listener>) {
    let listener = Arc::new(Listener::default());
    let feed = Feed {
        listener: listener.clone(),
    };
    (TestApp::start_with(|b| b.module(feed)).await, listener)
}

fn file(channel: &str, company: Option<&str>, content: &str) -> Value {
    json!({ "channel": channel, "company_id": company, "content": content,
            "filename": "rows.csv", "media_type": "text/csv" })
}

async fn store(t: &TestApp, token: &str, input: Value) -> Value {
    let (status, body) = t.command(token, "payload.store", input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn the_same_bytes_are_one_payload_per_company_or_per_sender() {
    let (t, _) = start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;

    let first = store(&t, &t.admin, file("feed.rows", Some(&a.id), "a,b\n")).await;
    assert_eq!(first["repeat"], false);
    assert_eq!(first["size"], 4);
    assert_eq!(first["channel"], "feed.rows");
    let again = store(&t, &t.admin, file("feed.rows", Some(&a.id), "a,b\n")).await;
    assert_eq!(again["repeat"], true);
    assert_eq!(again["id"], first["id"]);
    // Another company, another channel: other payloads.
    let other = store(&t, &t.admin, file("feed.rows", Some(&b.id), "a,b\n")).await;
    assert_eq!(other["repeat"], false);
    assert_ne!(other["id"], first["id"]);
    let raw = store(&t, &t.admin, file("feed.raw", Some(&a.id), "a,b\n")).await;
    assert_eq!(raw["repeat"], false);

    // No company: one payload per sender, so that a repeat says nothing
    // about anyone else's files.
    let (one, _) = t
        .user_with_rules("one@example.com", json!(["feed_rows:store"]), None)
        .await;
    let (two, _) = t
        .user_with_rules("two@example.com", json!(["feed_rows:store"]), None)
        .await;
    let mine = store(&t, &one, file("feed.rows", None, "x\n")).await;
    assert_eq!(mine["repeat"], false);
    assert_eq!(
        store(&t, &one, file("feed.rows", None, "x\n")).await["id"],
        mine["id"]
    );
    let theirs = store(&t, &two, file("feed.rows", None, "x\n")).await;
    assert_eq!(theirs["repeat"], false);
    assert_ne!(theirs["id"], mine["id"]);
    assert_eq!(t.count("SELECT count(*) FROM payload").await, 5);

    // Base64 is the same file as the text.
    let encoded = base64::engine::general_purpose::STANDARD.encode("a,b\n");
    let (status, body) = t
        .command(
            &t.admin,
            "payload.store",
            json!({ "channel": "feed.rows", "company_id": a.id, "content_base64": encoded }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], first["id"]);
    t.stop().await;
}

#[tokio::test]
async fn a_payload_never_changes_and_its_bytes_stay_out_of_the_record() {
    let (t, _) = start().await;
    let a = t.company("ACME", "USD").await;
    let secret = "id,amount\n1,99.95\n";
    let stored = store(&t, &t.admin, file("feed.rows", Some(&a.id), secret)).await;
    let id = Uuid::parse_str(stored["id"].as_str().unwrap()).unwrap();

    for sql in [
        "UPDATE payload SET filename = 'other.csv' WHERE id = $1",
        "UPDATE payload SET content = 'x', size = 1 WHERE id = $1",
        "DELETE FROM payload WHERE id = $1",
    ] {
        let error = sqlx::query(sql)
            .bind(id)
            .execute(&t.pool)
            .await
            .expect_err(sql);
        assert!(
            error.to_string().contains("never changes"),
            "{sql}: {error}"
        );
    }
    let error = sqlx::query("TRUNCATE payload CASCADE")
        .execute(&t.pool)
        .await
        .expect_err("truncate");
    assert!(error.to_string().contains("immutable"), "{error}");

    // The audit log and the event keep a hash, not the bytes.
    let input: Value = sqlx::query_scalar(
        "SELECT input FROM audit_log WHERE command = 'payload.store' ORDER BY at LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(input["content"]["bytes"], secret.len());
    assert!(input["content"]["sha256"].is_string());
    assert_eq!(input["channel"], "feed.rows");
    let event: Value = sqlx::query_scalar(
        "SELECT payload FROM outbox_event WHERE topic = 'payload.store' LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(!event.to_string().contains("99.95"), "{event}");
    assert_eq!(event["output"]["channel"], "feed.rows");
    assert_eq!(event["output"]["sha256"], stored["sha256"]);

    // payload.content gives the bytes back, exactly.
    let (status, body) = t
        .command(&t.admin, "payload.content", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body["content_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(bytes, secret.as_bytes());
    t.stop().await;
}

#[tokio::test]
async fn only_declared_channels_take_files_within_their_limits() {
    let (t, _) = start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    for (input, field) in [
        (file("feed.nothing", Some(&a.id), "x"), "channel"),
        (file("other.rows", Some(&a.id), "x"), "channel"),
        (file("feed.rows", Some(&a.id), &"x".repeat(65)), "content"),
        (
            json!({ "channel": "feed.rows", "company_id": a.id, "content": "x",
                    "media_type": "application/pdf" }),
            "media_type",
        ),
    ] {
        let (status, body) = t.command(&t.admin, "payload.store", input).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains(field), "{field}: {body}");
    }
    // The channel's permission, for the company.
    let only_a = t
        .user_with_role("a@example.com", &["feed_rows:store"], &a.id)
        .await;
    store(&t, &only_a, file("feed.rows", Some(&a.id), "x")).await;
    let (status, body) = t
        .command(
            &only_a,
            "payload.store",
            file("feed.rows", Some(&b.id), "x"),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(&only_a, "payload.store", file("feed.raw", Some(&a.id), "x"))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_payload_is_read_with_its_channels_permission() {
    let (t, _) = start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    let in_b = store(&t, &t.admin, file("feed.rows", Some(&b.id), "b")).await;
    let only_a = t
        .user_with_role("a@example.com", &["feed_rows:store"], &a.id)
        .await;
    let in_a = store(&t, &only_a, file("feed.rows", Some(&a.id), "a")).await;
    // Its sender holds the channel's permission for one company only.
    let sender = t
        .user_with_role("sender@example.com", &["feed_rows:store"], &b.id)
        .await;
    let loose = store(&t, &sender, file("feed.rows", None, "loose")).await;

    let get = |token: String, id: Value| {
        let t = &t;
        async move {
            t.command(&token, "payload.get", json!({ "id": id }))
                .await
                .0
        }
    };
    assert_eq!(
        get(only_a.clone(), in_a["id"].clone()).await,
        StatusCode::OK
    );
    assert_eq!(
        get(only_a.clone(), in_b["id"].clone()).await,
        StatusCode::NOT_FOUND
    );
    // A file of no company: its sender, or the permission for all
    // companies.
    assert_eq!(
        get(sender.clone(), loose["id"].clone()).await,
        StatusCode::OK
    );
    assert_eq!(
        get(only_a.clone(), loose["id"].clone()).await,
        StatusCode::NOT_FOUND
    );
    let (status, body) = t
        .command(&only_a, "payload.content", json!({ "id": loose["id"] }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, list) = t
        .command(&only_a, "payload.list", json!({ "channel": "feed.rows" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 1);
    assert_eq!(list["items"][0]["id"], in_a["id"]);
    t.stop().await;
}

/// Make a payload look as if it came `days` days ago.
async fn age(t: &TestApp, id: &Value, days: i32) {
    let mut tx = t.pool.begin().await.unwrap();
    for sql in [
        "ALTER TABLE payload DISABLE TRIGGER payload_guard",
        "UPDATE payload SET received_at = now() - make_interval(days => $2) WHERE id = $1",
        "ALTER TABLE payload ENABLE TRIGGER payload_guard",
    ] {
        sqlx::query(sql)
            .bind(Uuid::parse_str(id.as_str().unwrap()).unwrap())
            .bind(days)
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn purge_deletes_only_old_files_of_no_company_that_nothing_points_to() {
    let (t, _) = start().await;
    let a = t.company("ACME", "USD").await;
    let old_loose = store(&t, &t.admin, file("feed.rows", None, "1")).await;
    let old_flagged = store(&t, &t.admin, file("feed.rows", None, "2")).await;
    let old_company = store(&t, &t.admin, file("feed.rows", Some(&a.id), "3")).await;
    let recent = store(&t, &t.admin, file("feed.rows", None, "4")).await;
    let other_channel = store(&t, &t.admin, file("feed.raw", None, "5")).await;
    for id in [&old_loose, &old_flagged, &old_company, &other_channel] {
        age(&t, &id["id"], 60).await;
    }
    let (status, body) = t
        .command(
            &t.admin,
            "feed.flag",
            json!({ "payload_id": old_flagged["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = t
        .command(
            &t.admin,
            "payload.purge",
            json!({ "channel": "feed.rows", "older_than_days": 29 }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "payload.purge",
            json!({ "channel": "feed.rows", "older_than_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], 1);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM payload")
        .fetch_all(&t.pool)
        .await
        .unwrap();
    assert_eq!(left.len(), 4);
    assert!(!left.iter().any(|id| json!(id) == old_loose["id"]));
    assert!(left.iter().any(|id| json!(id) == recent["id"]));

    // Only with payload:purge.
    let (someone, _) = t
        .user_with_rules("p@example.com", json!(["feed_rows:store"]), None)
        .await;
    let (status, body) = t
        .command(
            &someone,
            "payload.purge",
            json!({ "channel": "feed.rows", "older_than_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_module_learns_of_new_files_on_its_channel_from_the_event() {
    let (t, listener) = start().await;
    let a = t.company("ACME", "USD").await;
    store(&t, &t.admin, file("feed.rows", Some(&a.id), "a,b\n")).await;
    store(&t, &t.admin, file("feed.raw", Some(&a.id), "other")).await;
    // A repeat is not news.
    store(&t, &t.admin, file("feed.rows", Some(&a.id), "a,b\n")).await;
    assert_eq!(
        t.count("SELECT count(*) FROM outbox_event WHERE topic = 'payload.store'")
            .await,
        2
    );
    outbox::deliver_batch(&t.kernel, 100).await.unwrap();
    let seen = listener.seen.lock().unwrap().clone();
    assert_eq!(seen, vec![("rows.csv".to_owned(), b"a,b\n".to_vec())]);
    t.stop().await;
}
