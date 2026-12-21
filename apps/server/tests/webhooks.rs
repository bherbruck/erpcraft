//! Webhooks: committed changes sent, signed, to HTTP endpoints outside.

mod common;

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use common::{TestApp, id};
use erpcraft_kernel::outbox::{self, Delivered};
use serde_json::{Value, json};

/// The setting is read from the environment when a server starts, and the
/// environment belongs to the whole test process: one start at a time.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A server that lets webhooks point at this machine, or does not.
async fn start(allow_private: bool) -> TestApp {
    start_with(&[(
        erpcraft_webhooks::ALLOW_PRIVATE,
        allow_private.then_some("1"),
    )])
    .await
}

/// The variables of the environment the modules read when a server starts.
const SETTINGS: [&str; 4] = [
    erpcraft_webhooks::ALLOW_PRIVATE,
    erpcraft_kernel::egress::ALLOW_ENV,
    erpcraft_mail::ALLOW_PRIVATE,
    erpcraft_notifications::channels::ALLOW_PRIVATE,
];

/// A server started with these of [`SETTINGS`] set, and the rest not.
async fn start_with(set: &[(&str, Option<&str>)]) -> TestApp {
    let _one_at_a_time = STARTING.lock().await;
    // SAFETY: every test of this file starts its server here, under the
    // lock, and nothing else in the process reads these variables.
    unsafe {
        for name in SETTINGS {
            match set.iter().find(|(n, _)| *n == name).and_then(|(_, v)| *v) {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
    TestApp::start().await
}

/// An endpoint in this process that remembers what it was sent.
#[derive(Clone)]
struct Receiver {
    url: String,
    requests: Arc<Mutex<Vec<(HeaderMap, Bytes)>>>,
    /// What it answers.
    status: Arc<AtomicU16>,
}

async fn receive(State(r): State<Receiver>, headers: HeaderMap, body: Bytes) -> StatusCode {
    r.requests.lock().unwrap().push((headers, body));
    StatusCode::from_u16(r.status.load(Ordering::SeqCst)).unwrap()
}

impl Receiver {
    async fn start() -> Receiver {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let receiver = Receiver {
            url: format!("http://{}/hook", listener.local_addr().unwrap()),
            requests: Arc::default(),
            status: Arc::new(AtomicU16::new(200)),
        };
        let app = Router::new()
            .route("/hook", post(receive))
            .with_state(receiver.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        receiver
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// The bodies received so far, parsed.
    fn bodies(&self) -> Vec<Value> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, body)| serde_json::from_slice(body).unwrap())
            .collect()
    }

    fn topics(&self) -> Vec<String> {
        self.bodies()
            .iter()
            .map(|b| b["topic"].as_str().unwrap().to_owned())
            .collect()
    }

    fn forget(&self) {
        self.requests.lock().unwrap().clear();
    }
}

fn message(body: &Value) -> &str {
    body["error"]["message"].as_str().unwrap_or_default()
}

async fn webhook(t: &TestApp, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, "webhook.create", input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn deliver(t: &TestApp) -> Delivered {
    outbox::deliver_batch(&t.kernel, 100).await.unwrap()
}

/// Make every waiting event due now.
async fn due(t: &TestApp) {
    sqlx::query("UPDATE outbox_event SET next_attempt_at = now() WHERE published_at IS NULL")
        .execute(&t.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_event_is_posted_signed_to_the_webhooks_that_want_it() {
    let t = start(true).await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    let (all, journals, closes, acme, off) = (
        Receiver::start().await,
        Receiver::start().await,
        Receiver::start().await,
        Receiver::start().await,
        Receiver::start().await,
    );

    // No topics: every event. A secret is generated when none is given,
    // and returned this once.
    let created = webhook(&t, json!({ "name": "everything", "url": all.url })).await;
    let secret = created["secret"].as_str().unwrap().to_owned();
    assert!(
        secret.starts_with("whsec_") && secret.len() > 60,
        "{secret}"
    );
    assert_eq!(created["active"], true);
    assert_eq!(created["topics"], json!([]));
    webhook(
        &t,
        json!({ "name": "journals", "url": journals.url, "topics": ["journal_entry.*"],
                "secret": "agreed-between-us-0001" }),
    )
    .await;
    webhook(
        &t,
        json!({ "name": "closes", "url": closes.url, "topics": ["fiscal_period.close", "fiscal_period.close"] }),
    )
    .await;
    webhook(
        &t,
        json!({ "name": "acme only", "url": acme.url, "company_id": c.id }),
    )
    .await;
    webhook(
        &t,
        json!({ "name": "switched off", "url": off.url, "active": false }),
    )
    .await;

    // What has happened so far goes out. The events of the commands that
    // handle secrets say only that they ran, and by whom.
    let delivered = deliver(&t).await;
    assert_eq!(delivered.failed, 0);
    let about_webhooks: Vec<Value> = all
        .bodies()
        .into_iter()
        .filter(|b| b["topic"] == "webhook.create")
        .collect();
    assert_eq!(about_webhooks.len(), 5);
    for body in &about_webhooks {
        let payload = body["payload"].as_object().unwrap();
        assert_eq!(
            payload.keys().collect::<Vec<_>>(),
            ["command", "user_id"],
            "{body}"
        );
    }
    for receiver in [&all, &journals, &closes, &acme, &off] {
        receiver.forget();
    }

    // A journal entry is drafted and posted in one company, and a record
    // is created in each company and in none.
    let draft = t.draft(&t.admin, &c, "10.00").await;
    let (status, posted) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    t.create(
        "account",
        json!({ "company_id": other.id, "code": "1100", "name": "Till", "account_type": "asset" }),
    )
    .await;
    t.create("item", json!({ "code": "WIDGET", "name": "Widget" }))
        .await;
    assert_eq!(
        deliver(&t).await,
        Delivered {
            published: 4,
            failed: 0
        }
    );

    assert_eq!(
        all.topics(),
        [
            "document.create",
            "journal_entry.post",
            "entity.create",
            "entity.create"
        ]
    );
    assert_eq!(journals.topics(), ["journal_entry.post"], "a prefix with *");
    assert_eq!(closes.count(), 0, "an exact topic that did not occur");
    assert_eq!(
        acme.topics(),
        ["document.create", "journal_entry.post"],
        "only events that name its company"
    );
    assert_eq!(off.count(), 0, "an inactive webhook gets nothing");

    // The request: the event as the outbox holds it, and three headers.
    let (headers, raw) = journals.requests.lock().unwrap()[0].clone();
    let body: Value = serde_json::from_slice(&raw).unwrap();
    let event: (uuid::Uuid, Value) =
        sqlx::query_as("SELECT id, payload FROM outbox_event WHERE topic = 'journal_entry.post'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    // JSON objects keep their keys in the order written; which keys is
    // what counts.
    let mut keys: Vec<&String> = body.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["created_at", "id", "payload", "topic"]);
    assert_eq!(body["id"], json!(event.0));
    assert_eq!(body["topic"], "journal_entry.post");
    assert_eq!(body["payload"], event.1);
    assert_eq!(body["payload"]["command"], "journal_entry.post");
    assert_eq!(body["payload"]["output"]["status"], "posted");
    assert!(body["created_at"].as_str().unwrap().starts_with("20"));
    let header = |name: &str| headers[name].to_str().unwrap().to_owned();
    assert_eq!(header("content-type"), "application/json");
    assert_eq!(header("x-erpcraft-event"), "journal_entry.post");
    assert_eq!(header("x-erpcraft-delivery"), event.0.to_string());
    // The signature is over the bytes as sent, under that webhook's secret.
    assert_eq!(
        header("x-erpcraft-signature"),
        erpcraft_webhooks::signature("agreed-between-us-0001", &raw)
    );
    let (headers, raw) = all.requests.lock().unwrap()[1].clone();
    assert_eq!(
        headers["x-erpcraft-signature"].to_str().unwrap(),
        erpcraft_webhooks::signature(&secret, &raw)
    );
    assert_ne!(
        headers["x-erpcraft-signature"].to_str().unwrap(),
        erpcraft_webhooks::signature("agreed-between-us-0001", &raw)
    );

    // Delivered once: another pass sends nothing.
    assert_eq!(deliver(&t).await, Delivered::default());
    assert_eq!(all.count(), 4);

    // What a webhook listens to can be changed; a topic no command has is
    // refused, because nothing would ever match it.
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.update",
            json!({ "id": created["id"], "topics": ["entity.*"], "company_id": null, "name": "records" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["topics"], json!(["entity.*"]));
    assert_eq!(body["name"], "records");
    assert_eq!(body["url"], created["url"], "what was left out stays");
    for bad in ["journal_entry.psot", "Journal Entry", ""] {
        let (status, body) = t
            .command(
                &t.admin,
                "webhook.update",
                json!({ "id": created["id"], "topics": [bad] }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.create",
            json!({ "name": "records", "url": all.url }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(message(&body), "a webhook with this name already exists");

    // A deleted webhook is gone with what was noted about it.
    let (status, body) = t
        .command(&t.admin, "webhook.delete", json!({ "id": created["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        t.count(&format!(
            "SELECT (SELECT count(*) FROM webhook_secret WHERE webhook_id = '{0}')
                  + (SELECT count(*) FROM webhook_delivery WHERE webhook_id = '{0}')",
            created["id"].as_str().unwrap()
        ))
        .await,
        0
    );

    t.stop().await;
}

#[tokio::test]
async fn a_failing_webhook_is_retried_without_sending_again_to_the_others() {
    let t = start(true).await;
    let (healthy, broken) = (Receiver::start().await, Receiver::start().await);
    // An address where nothing listens any more.
    let nobody = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}/hook", listener.local_addr().unwrap())
    };
    let topics = json!(["entity.create"]);
    webhook(
        &t,
        json!({ "name": "healthy", "url": healthy.url, "topics": topics }),
    )
    .await;
    let failing = webhook(
        &t,
        json!({ "name": "broken", "url": broken.url, "topics": topics }),
    )
    .await;
    let dead = webhook(
        &t,
        json!({ "name": "dead", "url": nobody, "topics": topics }),
    )
    .await;
    assert_eq!(deliver(&t).await.failed, 0);
    broken.status.store(500, Ordering::SeqCst);

    t.create("item", json!({ "code": "WIDGET", "name": "Widget" }))
        .await;
    assert_eq!(
        deliver(&t).await,
        Delivered {
            published: 0,
            failed: 1
        }
    );
    // Every webhook was tried, whatever the others did.
    assert_eq!((healthy.count(), broken.count()), (1, 1));

    // The outbox says which webhooks failed and why, by name.
    let (status, waiting) = t.command(&t.admin, "outbox.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{waiting}");
    assert_eq!(waiting["total"], 1);
    let why = waiting["items"][0]["last_error"].as_str().unwrap();
    assert!(
        why.starts_with("webhooks: internal error: 2 of 3 webhooks failed: "),
        "{why}"
    );
    assert!(
        why.contains("broken: the endpoint answered 500 Internal Server Error"),
        "{why}"
    );
    assert!(why.contains("dead: "), "{why}");
    assert!(!why.contains("127.0.0.1"), "no URL in an error: {why}");

    // So does the webhook itself, and the record of its deliveries.
    let read = |webhook: &Value| {
        let (t, path) = (&t, format!("/api/entities/webhook/{}", id(webhook)));
        async move { t.get(&t.admin, &path).await.1 }
    };
    let seen = read(&failing).await;
    assert_eq!(seen["last_status"], 500);
    assert_eq!(
        seen["last_error"],
        "the endpoint answered 500 Internal Server Error"
    );
    assert!(seen["failed_at"].is_string());
    let seen = read(&dead).await;
    assert_eq!(seen["last_status"], Value::Null, "it never answered");
    assert!(seen["last_error"].is_string());
    let deliveries = |webhook: &Value, outcome: &'static str| {
        let (t, webhook_id) = (&t, webhook["id"].clone());
        async move {
            let (status, page) = t
                .command(
                    &t.admin,
                    "webhook.deliveries",
                    json!({ "webhook_id": webhook_id, "outcome": outcome }),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            page
        }
    };

    // Due again, it fails again: only the two that failed are sent it.
    due(&t).await;
    assert_eq!(deliver(&t).await.failed, 1);
    assert_eq!((healthy.count(), broken.count()), (1, 2));
    let failed = deliveries(&failing, "failed").await;
    assert_eq!(failed["total"], 1);
    assert_eq!(failed["items"][0]["topic"], "entity.create");
    assert_eq!(failed["items"][0]["attempts"], 2);
    assert_eq!(failed["items"][0]["status_code"], 500);
    assert_eq!(failed["items"][0]["delivered_at"], Value::Null);
    assert_eq!(deliveries(&failing, "delivered").await["total"], 0);

    // The endpoint recovers. The one nobody answers is switched off, which
    // stops the attempts: an inactive webhook is not waited for.
    broken.status.store(204, Ordering::SeqCst);
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.update",
            json!({ "id": dead["id"], "active": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    due(&t).await;
    let delivered = deliver(&t).await;
    assert_eq!(
        (delivered.failed, healthy.count(), broken.count()),
        (0, 1, 3)
    );
    let seen = read(&failing).await;
    assert_eq!(seen["last_error"], Value::Null, "{seen}");
    assert_eq!(seen["last_status"], Value::Null);
    let arrived = deliveries(&failing, "all").await;
    assert_eq!(arrived["items"][0]["attempts"], 3);
    assert_eq!(arrived["items"][0]["status_code"], 204);
    assert!(arrived["items"][0]["delivered_at"].is_string());
    assert_eq!(arrived["items"][0]["error"], Value::Null);
    assert_eq!(deliver(&t).await, Delivered::default());

    t.stop().await;
}

#[tokio::test]
async fn the_secret_is_shown_once_and_recorded_nowhere() {
    let t = start(true).await;
    let receiver = Receiver::start().await;
    let (given, replaced) = ("first-secret-of-the-hook", "second-secret-of-the-hook");

    // Created with a secret and an idempotency key, then given another
    // secret, then a generated one.
    let (status, created) = t
        .send(
            "POST",
            "/api/commands/webhook.create",
            Some(&t.admin),
            Some(json!({ "name": "hook", "url": receiver.url, "secret": given })),
            &[("idempotency-key", "hook-1")],
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["secret"], given);
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.set_secret",
            json!({ "id": created["id"], "secret": replaced }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["secret"],
        Value::Null,
        "a secret sent in is not sent back"
    );
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.set_secret",
            json!({ "id": created["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let generated = body["secret"].as_str().unwrap().to_owned();
    // A refused command is recorded too, and must not carry its input.
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.set_secret",
            json!({ "id": created["id"], "secret": "short" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("at least 16 characters"), "{body}");

    // Requests are signed with the secret in force when they are sent.
    t.create("item", json!({ "code": "WIDGET", "name": "Widget" }))
        .await;
    assert_eq!(deliver(&t).await.failed, 0);
    let sent = receiver.requests.lock().unwrap().clone();
    assert!(!sent.is_empty());
    for (headers, raw) in &sent {
        assert_eq!(
            headers["x-erpcraft-signature"].to_str().unwrap(),
            erpcraft_webhooks::signature(&generated, raw)
        );
    }

    // No reader is shown a secret, and the entity cannot be written around
    // the commands.
    let path = format!("/api/entities/webhook/{}", id(&created));
    let (status, one) = t.get(&t.admin, &path).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["name"], "hook");
    let (_, list) = t.get(&t.admin, "/api/entities/webhook").await;
    let (_, deliveries) = t
        .command(
            &t.admin,
            "webhook.deliveries",
            json!({ "webhook_id": created["id"] }),
        )
        .await;
    assert!(deliveries["total"].as_i64().unwrap() > 0);
    let (_, history) = t
        .command(
            &t.admin,
            "audit.history",
            json!({ "resource": "webhook", "id": created["id"] }),
        )
        .await;
    let mut shown = format!("{one}{list}{deliveries}{history}");
    for (_, raw) in &sent {
        shown.push_str(&String::from_utf8_lossy(raw));
    }
    for (status, body) in [
        t.post(
            &t.admin,
            "/api/entities/webhook",
            json!({ "name": "x", "url": receiver.url }),
        )
        .await,
        t.patch(&t.admin, &path, json!({ "active": false })).await,
        t.patch(&t.admin, &path, json!({ "url": "https://example.com/" }))
            .await,
    ] {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(message(&body), "webhook records cannot be written directly");
    }

    // Nor is one written down anywhere but where it is kept.
    let recorded: String = sqlx::query_scalar(
        "SELECT concat(
            (SELECT string_agg(a::text, ' ') FROM audit_log a),
            (SELECT string_agg(o::text, ' ') FROM outbox_event o),
            (SELECT string_agg(k::text, ' ') FROM idempotency_key k),
            (SELECT string_agg(w::text, ' ') FROM webhook w),
            (SELECT string_agg(d::text, ' ') FROM webhook_delivery d))",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(recorded.contains("webhook.set_secret"), "it was audited");
    for secret in [given, replaced, generated.as_str(), "short"] {
        assert!(!shown.contains(secret), "{secret} was shown");
        assert!(!recorded.contains(secret), "{secret} was recorded");
    }
    assert!(!shown.contains("\"secret\""), "no such field: {shown}");
    // Kept sealed, and opens to the generated one.
    let (webhook_id, sealed): (uuid::Uuid, String) =
        sqlx::query_as("SELECT webhook_id, secret_sealed FROM webhook_secret")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert!(!sealed.contains(generated.as_str()));
    let context = erpcraft_kernel::secret::SecretContext::new(
        None,
        "webhook_secret",
        "secret_sealed",
        webhook_id,
    );
    let opened = t.kernel.secrets().open(&context, &sealed).await.unwrap();
    assert_eq!(opened.expose(), generated);
    // The same idempotency key does not replay a command that handles
    // secrets: nothing of it was stored to replay.
    assert_eq!(
        t.count("SELECT count(*) FROM idempotency_key WHERE key = 'hook-1'")
            .await,
        0
    );

    // Webhooks are shared by all companies: a grant for one is not enough
    // to manage them.
    let c = t.company("ACME", "USD").await;
    let local = t
        .user_with_role("local@example.com", &["webhook:*"], &c.id)
        .await;
    for (command, input) in [
        (
            "webhook.create",
            json!({ "name": "mine", "url": receiver.url }),
        ),
        ("webhook.set_secret", json!({ "id": created["id"] })),
        (
            "webhook.update",
            json!({ "id": created["id"], "active": false }),
        ),
        ("webhook.delete", json!({ "id": created["id"] })),
        ("webhook.deliveries", json!({ "webhook_id": created["id"] })),
    ] {
        let (status, body) = t.command(&local, command, input).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{command}: {body}");
    }

    t.stop().await;
}

#[tokio::test]
async fn a_webhook_cannot_point_into_the_private_network() {
    /// The one refusal for every address that is not public, and for a
    /// name that leads to one or to nothing.
    const INWARD: &str = "the URL does not lead to a public address";
    // A server as in production: the environment does not allow it.
    let t = start(false).await;
    let receiver = Receiver::start().await;

    for (url, why) in [
        (receiver.url.as_str(), INWARD),
        ("http://localhost:8080/hook", INWARD),
        ("https://localhost/hook", INWARD),
        ("https://10.0.0.8/hook", INWARD),
        ("https://192.168.1.20:8443/hook", INWARD),
        ("https://169.254.169.254/latest/meta-data", INWARD),
        ("https://[::1]/hook", INWARD),
        ("https://[fd00::1]/hook", INWARD),
        ("https://[::ffff:127.0.0.1]/hook", INWARD),
        ("https://[::ffff:a9fe:a9fe]/latest", INWARD),
        ("https://[64:ff9b::10.0.0.8]/hook", INWARD),
        ("https://[2002:a00:8::1]/hook", INWARD),
        (
            "https://[2001:0:4136:e378:8000:63bf:3fff:fdd2]/hook",
            INWARD,
        ),
        ("https://no-such-host.invalid/hook", INWARD),
        ("http://example.com/hook", "must use https"),
        (
            "https://user:password@example.com/hook",
            "user name or password",
        ),
        ("file:///etc/passwd", "needs a host"),
        ("not a url", "not valid"),
    ] {
        let (status, body) = t
            .command(
                &t.admin,
                "webhook.create",
                json!({ "name": "inward", "url": url }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}: {body}");
        assert!(message(&body).contains(why), "{url}: {body}");
    }
    assert_eq!(t.count("SELECT count(*) FROM webhook").await, 0);

    // A name that leads inward and a name that leads nowhere get the same
    // words, which name no address: whoever may save a webhook learns
    // nothing about the names inside the network.
    let mut said = Vec::new();
    for url in [
        "https://localhost/hook",
        "https://no-such-host.invalid/hook",
        "https://127.0.0.1/hook",
    ] {
        let (_, body) = t
            .command(
                &t.admin,
                "webhook.create",
                json!({ "name": "inward", "url": url }),
            )
            .await;
        let message = message(&body).to_owned();
        for detail in ["127.", "::1", "found", "resolve", "localhost", ".invalid"] {
            assert!(!message.contains(detail), "{url}: {message}");
        }
        said.push(message);
    }
    assert!(said.iter().all(|m| m == &said[0]), "{said:?}");

    // The address is checked again when an event is sent: a webhook that
    // got into the table some other way is not called either.
    let webhook_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO webhook (id, name, url) VALUES ($1, 'inward', $2)")
        .bind(webhook_id)
        .bind(&receiver.url)
        .execute(&t.pool)
        .await
        .unwrap();
    let sealed = t
        .kernel
        .secrets()
        .seal(
            &erpcraft_kernel::secret::SecretContext::new(
                None,
                "webhook_secret",
                "secret_sealed",
                webhook_id,
            ),
            &erpcraft_kernel::secret::Secret::new("a-secret-put-there-by-hand"),
        )
        .await
        .unwrap();
    sqlx::query("INSERT INTO webhook_secret (webhook_id, secret_sealed) VALUES ($1, $2)")
        .bind(webhook_id)
        .bind(sealed)
        .execute(&t.pool)
        .await
        .unwrap();
    t.create("item", json!({ "code": "WIDGET", "name": "Widget" }))
        .await;
    assert_eq!(
        deliver(&t).await,
        Delivered {
            published: 0,
            failed: 1
        }
    );
    assert_eq!(receiver.count(), 0, "nothing was sent");
    let (_, seen) = t
        .get(&t.admin, &format!("/api/entities/webhook/{webhook_id}"))
        .await;
    assert!(
        seen["last_error"].as_str().unwrap().contains(INWARD),
        "{seen}"
    );
    // The same for a name that leads there.
    sqlx::query("UPDATE webhook SET url = $2 WHERE id = $1")
        .bind(webhook_id)
        .bind(receiver.url.replace("127.0.0.1", "localhost"))
        .execute(&t.pool)
        .await
        .unwrap();
    due(&t).await;
    assert_eq!(deliver(&t).await.failed, 1);
    assert_eq!(receiver.count(), 0, "nothing was sent");

    t.stop().await;
}

// ------------------------------------------------------- egress allowlist

#[tokio::test]
async fn an_egress_allowlist_limits_where_webhooks_go() {
    // The operator's list opens this machine, and limits webhooks to it.
    let t = start_with(&[(erpcraft_kernel::egress::ALLOW_ENV, Some("127.0.0.0/8"))]).await;
    let receiver = Receiver::start().await;
    webhook(&t, json!({ "name": "local", "url": receiver.url })).await;
    // A public address not on the list is refused, with the one answer.
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.create",
            json!({ "name": "public", "url": "https://93.184.216.34/hook" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("allowlist"), "{body}");

    // An entry kept in the database adds to the list.
    let (status, added) = t
        .command(
            &t.admin,
            "egress.allow",
            json!({ "entry": "93.184.216.0/24", "note": "the partner's endpoint" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    assert_eq!(added["entry"], "93.184.216.0/24");
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.create",
            json!({ "name": "public", "url": "https://93.184.216.34/hook" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, listed) = t.command(&t.admin, "egress.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["restricted"], true);
    assert_eq!(listed["entries"][0]["note"], "the partner's endpoint");
    // A malformed entry is refused; managing the list takes its right.
    let (status, _) = t
        .command(&t.admin, "egress.allow", json!({ "entry": "not a host" }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let c = t.company("ACME", "USD").await;
    let clerk = t
        .user_with_role("clerk@example.com", &["webhook:read"], &c.id)
        .await;
    let (status, _) = t.command(&clerk, "egress.list", json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    t.stop().await;

    // Without the operator, a private range kept in the database opens
    // nothing: a person with an account does not open the network.
    let t = start(false).await;
    let (status, added) = t
        .command(&t.admin, "egress.allow", json!({ "entry": "127.0.0.0/8" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{added}");
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.create",
            json!({ "name": "local", "url": receiver.url }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, removed) = t
        .command(&t.admin, "egress.remove", json!({ "entry": "127.0.0.0/8" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let (status, _) = t
        .command(&t.admin, "egress.remove", json!({ "entry": "127.0.0.0/8" }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    t.stop().await;
}

// -------------------------------------------------------------- redelivery

#[tokio::test]
async fn a_past_delivery_is_sent_again_on_request_and_every_attempt_is_logged() {
    let t = start(true).await;
    let (one, two) = (Receiver::start().await, Receiver::start().await);
    let first = webhook(
        &t,
        json!({ "name": "one", "url": one.url, "topics": ["entity.create"] }),
    )
    .await;
    webhook(
        &t,
        json!({ "name": "two", "url": two.url, "topics": ["entity.create"] }),
    )
    .await;
    t.create("item", json!({ "code": "WIDGET", "name": "Widget" }))
        .await;
    deliver(&t).await;
    assert_eq!((one.count(), two.count()), (1, 1));

    // The log has the answer and how long it took.
    let (status, log) = t
        .command(
            &t.admin,
            "webhook.deliveries",
            json!({ "webhook_id": first["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    let delivery = &log["items"][0];
    assert_eq!(delivery["status_code"], 200);
    assert!(delivery["duration_ms"].as_i64().unwrap() >= 0, "{delivery}");
    let event = delivery["event_id"].clone();

    // A subscriber that never had the event (as one installed since would
    // not have): a redelivery must not hand it over.
    let others: Vec<String> = t
        .kernel
        .registry()
        .subscribers()
        .iter()
        .filter(|s| s.name() != "webhooks" && s.wants("entity.create"))
        .map(|s| s.name().to_owned())
        .collect();
    assert!(!others.is_empty());
    sqlx::query("DELETE FROM outbox_delivery WHERE event_id = $1::uuid AND subscriber = $2")
        .bind(event.as_str().unwrap())
        .bind(&others[0])
        .execute(&t.pool)
        .await
        .unwrap();

    // Sent again on request: to this webhook only, as it was.
    let (status, again) = t
        .command(
            &t.admin,
            "webhook_delivery.redeliver",
            json!({ "webhook_id": first["id"], "event_id": event }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{again}");
    // Queued again for the webhooks only: every other subscriber is noted
    // as having had it before the outbox takes it up.
    let noted: Vec<String> =
        sqlx::query_scalar("SELECT subscriber FROM outbox_delivery WHERE event_id = $1::uuid")
            .bind(event.as_str().unwrap())
            .fetch_all(&t.pool)
            .await
            .unwrap();
    assert!(!noted.iter().any(|s| s == "webhooks"), "{noted:?}");
    for other in &others {
        assert!(noted.contains(other), "{other} is not noted: {noted:?}");
    }
    deliver(&t).await;
    assert_eq!(
        (one.count(), two.count()),
        (2, 1),
        "the other is not sent it again"
    );
    let bodies = one.bodies();
    assert_eq!(bodies[0], bodies[1], "the same body");
    let ids: Vec<String> = one
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|(h, _)| h["x-erpcraft-delivery"].to_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids[0], ids[1], "the same delivery id");

    let (status, attempts) = t
        .command(
            &t.admin,
            "webhook_delivery.attempts",
            json!({ "webhook_id": first["id"], "event_id": event }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{attempts}");
    let items = attempts["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["manual"], false);
    assert_eq!(items[1]["manual"], true);
    assert_eq!(items[1]["status_code"], 200);

    // A delivery that does not exist, or a webhook switched off.
    let (status, _) = t
        .command(
            &t.admin,
            "webhook_delivery.redeliver",
            json!({ "webhook_id": first["id"], "event_id": uuid::Uuid::new_v4() }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t
        .command(
            &t.admin,
            "webhook.update",
            json!({ "id": first["id"], "active": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = t
        .command(
            &t.admin,
            "webhook_delivery.redeliver",
            json!({ "webhook_id": first["id"], "event_id": event }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    t.stop().await;
}

// ------------------------------------------------- notifications outbound

/// Make every waiting event due, and hand them all over.
async fn pump(t: &TestApp) {
    for _ in 0..10 {
        due(t).await;
        if deliver(t).await.total() == 0 {
            return;
        }
    }
}

/// Hand every event over, then run the notifications' release job, which
/// sends what the subscriber queued.
async fn pump_and_release(t: &TestApp) {
    pump(t).await;
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_person_is_notified_on_teams_and_by_webhook() {
    // The operator's allowlist opens this machine for the HTTP channels.
    let t = start_with(&[(erpcraft_kernel::egress::ALLOW_ENV, Some("127.0.0.0/8"))]).await;
    let c = t.company("ACME", "USD").await;
    let (reader, reader_id) = t
        .user_with_rules(
            "reader@example.com",
            json!(["journal_entry:read"]),
            Some(&c.id),
        )
        .await;
    let (teams, hook) = (Receiver::start().await, Receiver::start().await);
    for (channel, url) in [("teams", &teams.url), ("webhook", &hook.url)] {
        let (status, bound) = t
            .command(
                &reader,
                "channel_binding.set",
                json!({ "channel": channel, "address": url }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{bound}");
        assert!(!bound.to_string().contains("/hook"), "never returned whole");
    }
    let (status, body) = t
        .command(
            &reader,
            "notification_preference.set",
            json!({ "channels": { "teams": { "min_priority": "low" },
                                  "webhook": { "min_priority": "high" } } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // What setting up queued (the reader's new role) goes out, and is
    // forgotten.
    pump_and_release(&t).await;
    teams.forget();
    hook.forget();

    let (status, body) = t
        .command(
            &t.admin,
            "notification.send",
            json!({ "user_ids": [reader_id], "company_id": c.id, "title": "Line 3 stopped",
                    "body": "Waiting for a technician", "priority": "high" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The outbox subscriber sends nothing itself: it queues.
    pump(&t).await;
    assert_eq!(teams.count() + hook.count(), 0);
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
    let card = &teams.bodies()[0];
    assert_eq!(card["@type"], "MessageCard");
    assert_eq!(card["title"], "Line 3 stopped");
    assert_eq!(card["text"], "Waiting for a technician");
    let posted = &hook.bodies()[0];
    assert_eq!(posted["title"], "Line 3 stopped");
    assert_eq!(posted["priority"], "high");

    // Teams fails: the log says so, and it is tried again later.
    teams.status.store(500, Ordering::SeqCst);
    let (status, _) = t
        .command(
            &t.admin,
            "notification.send",
            json!({ "user_ids": [reader_id], "company_id": c.id, "title": "Line 4 stopped" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    pump_and_release(&t).await;
    let failed: (String, Option<i32>) = sqlx::query_as(
        "SELECT d.status, d.status_code FROM notification_delivery d
         JOIN notification n ON n.id = d.notification_id
         WHERE d.channel = 'teams' AND n.title = 'Line 4 stopped'",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(failed, ("failed".into(), Some(500)));
    assert_eq!(hook.count(), 1, "normal is below the webhook's high");
    teams.status.store(200, Ordering::SeqCst);
    sqlx::query("UPDATE notification_delivery SET release_at = now() WHERE status = 'failed'")
        .execute(&t.pool)
        .await
        .unwrap();
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
    let (status, log) = t
        .command(&reader, "notification.deliveries", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    let teams_rows: Vec<&Value> = log["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["channel"] == "teams")
        .collect();
    assert!(
        teams_rows
            .iter()
            .all(|d| d["status"] == "sent" && d["status_code"] == 200),
        "{log}"
    );
    t.stop().await;
}

/// A tiny SMTP server that takes every message and keeps it.
async fn smtp_server() -> (u16, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let kept = Arc::new(Mutex::new(Vec::new()));
    let store = kept.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let store = store.clone();
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read);
                write.write_all(b"220 test ESMTP\r\n").await.unwrap();
                let mut line = String::new();
                loop {
                    line.clear();
                    if lines.read_line(&mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let command = line.trim_end().to_ascii_uppercase();
                    if command.starts_with("EHLO") {
                        write.write_all(b"250-test\r\n250 OK\r\n").await.unwrap();
                    } else if command.starts_with("DATA") {
                        write.write_all(b"354 go on\r\n").await.unwrap();
                        let mut data = String::new();
                        loop {
                            line.clear();
                            lines.read_line(&mut line).await.unwrap();
                            if line == ".\r\n" {
                                break;
                            }
                            data.push_str(&line);
                        }
                        store.lock().unwrap().push(data);
                        write.write_all(b"250 queued\r\n").await.unwrap();
                    } else if command.starts_with("QUIT") {
                        write.write_all(b"221 bye\r\n").await.unwrap();
                        return;
                    } else {
                        write.write_all(b"250 OK\r\n").await.unwrap();
                    }
                }
            });
        }
    });
    (port, kept)
}

#[tokio::test]
async fn an_email_notification_leaves_as_a_plain_notice_to_the_account() {
    let t = start_with(&[(erpcraft_mail::ALLOW_PRIVATE, Some("1"))]).await;
    let c = t.company("ACME", "USD").await;
    let (reader, reader_id) = t
        .user_with_rules(
            "reader@example.com",
            json!(["journal_entry:read"]),
            Some(&c.id),
        )
        .await;
    let (port, kept) = smtp_server().await;
    let (status, body) = t
        .command(
            &t.admin,
            "smtp_settings.set",
            json!({ "company_id": c.id, "host": "127.0.0.1", "port": port,
                    "security": "none", "from_address": "erp@example.com" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &reader,
            "notification_preference.set",
            json!({ "channels": { "email": { "min_priority": "normal" } } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pump(&t).await;
    kept.lock().unwrap().clear();

    let (status, body) = t
        .command(
            &t.admin,
            "notification.send",
            json!({ "user_ids": [reader_id], "company_id": c.id, "title": "Count due today",
                    "body": "Aisle 4" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pump(&t).await;
    let messages = kept.lock().unwrap().clone();
    assert_eq!(messages.len(), 1, "{messages:?}");
    let message = &messages[0];
    assert!(message.contains("To: reader@example.com"), "{message}");
    assert!(message.contains("Subject: Count due today"), "{message}");
    assert!(message.contains("Aisle 4"), "{message}");
    assert!(message.contains("text/plain"), "{message}");
    assert!(!message.to_ascii_lowercase().contains("bcc"), "{message}");
    let status: String = sqlx::query_scalar("SELECT status FROM mail_notice")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(status, "sent");
    t.stop().await;
}

/// The reader's deliveries on Teams, by title: (status, reason, attempts).
async fn on_teams(t: &TestApp, title: &str) -> (String, Option<String>, i32) {
    sqlx::query_as(
        "SELECT d.status, d.reason, d.attempts FROM notification_delivery d
         JOIN notification n ON n.id = d.notification_id
         WHERE d.channel = 'teams' AND n.title = $1",
    )
    .bind(title)
    .fetch_one(&t.pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_failing_address_counts_toward_the_cap_and_is_suspended_with_its_owner_told() {
    let t = start_with(&[(erpcraft_kernel::egress::ALLOW_ENV, Some("127.0.0.0/8"))]).await;
    let c = t.company("ACME", "USD").await;
    let (reader, reader_id) = t
        .user_with_rules(
            "reader@example.com",
            json!(["journal_entry:read"]),
            Some(&c.id),
        )
        .await;
    let teams = Receiver::start().await;
    teams.status.store(500, Ordering::SeqCst);
    let (status, body) = t
        .command(
            &reader,
            "channel_binding.set",
            json!({ "channel": "teams", "address": teams.url }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &reader,
            "notification_preference.set",
            json!({ "channels": { "teams": { "min_priority": "low" } }, "hourly_cap": 2 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pump(&t).await;
    sqlx::query("DELETE FROM notification")
        .execute(&t.pool)
        .await
        .unwrap();
    let notify = |title: &str, priority: &str| {
        json!({ "user_ids": [reader_id], "company_id": c.id, "title": title,
                "priority": priority })
    };

    // Two that fail: failures count toward the hourly cap, so the third
    // waits.
    for title in ["A", "B"] {
        let (status, body) = t
            .command(&t.admin, "notification.send", notify(title, "normal"))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        pump(&t).await;
        assert_eq!(on_teams(&t, title).await.0, "queued");
        erpcraft_notifications::run_due_now(&t.kernel)
            .await
            .unwrap();
        assert_eq!(on_teams(&t, title).await.0, "failed");
    }
    let (status, _) = t
        .command(&t.admin, "notification.send", notify("C", "normal"))
        .await;
    assert_eq!(status, StatusCode::OK);
    pump(&t).await;
    assert_eq!(
        on_teams(&t, "C").await,
        ("held".into(), Some("cap".into()), 0)
    );

    // A held message tried for the last time is given up, its reason
    // replaced by the last failure's.
    sqlx::query(
        "UPDATE notification_delivery SET attempts = 5, release_at = now() - interval '1 second'
         WHERE status = 'held'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
    let (status, reason, attempts) = on_teams(&t, "C").await;
    assert_eq!((status.as_str(), attempts), ("failed", 6));
    assert_eq!(
        reason.as_deref(),
        Some("the receiver answered 500 Internal Server Error")
    );
    assert_eq!(teams.count(), 3);

    // Two more rounds of retries: the fifth failure in a row suspends the
    // address, and its owner is told in the app.
    for _ in 0..2 {
        sqlx::query(
            "UPDATE notification_delivery SET release_at = now() WHERE status = 'failed'
               AND release_at IS NOT NULL",
        )
        .execute(&t.pool)
        .await
        .unwrap();
        erpcraft_notifications::run_due_now(&t.kernel)
            .await
            .unwrap();
    }
    assert_eq!(teams.count(), 5);
    let (_, list) = t.command(&reader, "channel_binding.list", json!({})).await;
    assert!(list["items"][0]["suspended_at"].is_string(), "{list}");
    let (_, inbox) = t.command(&reader, "notification.list", json!({})).await;
    let told: Vec<&Value> = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["topic"] == "notification.binding_suspended")
        .collect();
    assert_eq!(told.len(), 1, "{inbox}");
    assert_eq!(
        told[0]["title"],
        "Notifications to your Teams address are paused"
    );

    // Nothing more is sent to it, not even urgent messages.
    let (status, _) = t
        .command(&t.admin, "notification.send", notify("D", "urgent"))
        .await;
    assert_eq!(status, StatusCode::OK);
    pump_and_release(&t).await;
    let (status, reason, _) = on_teams(&t, "D").await;
    assert_eq!(status, "skipped");
    assert!(reason.unwrap().contains("suspended"));
    assert_eq!(teams.count(), 5);

    // Set again, it is used again.
    teams.status.store(200, Ordering::SeqCst);
    let (status, bound) = t
        .command(
            &reader,
            "channel_binding.set",
            json!({ "channel": "teams", "address": teams.url }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    assert!(bound["suspended_at"].is_null(), "{bound}");
    let (status, _) = t
        .command(&t.admin, "notification.send", notify("E", "urgent"))
        .await;
    assert_eq!(status, StatusCode::OK);
    pump_and_release(&t).await;
    assert_eq!(on_teams(&t, "E").await.0, "sent");
    t.stop().await;
}
