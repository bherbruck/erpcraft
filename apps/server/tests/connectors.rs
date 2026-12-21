//! Connectors: connections to other systems, actions defined as data,
//! calls as commands (previewed, audited, sent after commit), retries, the
//! rate limit, health and its events, credentials sealed and redacted, and
//! the egress policy. The other system is a stub served in-process on
//! loopback; nothing reaches a real network.

use crate::common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::IntoResponse;
use common::{TestApp, id};
use erpcraft_connectors::{ConnectorsHandle, ConnectorsModule};
use erpcraft_kernel::Kernel;
use serde_json::{Value, json};

/// A request the stub received.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    uri: String,
    headers: HeaderMap,
    body: Bytes,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// The other system: records every request and answers from a script,
/// then with 200 and `{"id": "X1"}`. `/token` hands out OAuth2 tokens; a
/// path ending in `/slow` is answered after 1.5 seconds.
#[derive(Clone)]
struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    script: Arc<Mutex<VecDeque<(u16, Value)>>>,
}

async fn answer(
    State(stub): State<Stub>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    stub.seen.lock().unwrap().push(Seen {
        method: method.to_string(),
        uri: uri.to_string(),
        headers,
        body,
    });
    if uri.path().ends_with("/slow") {
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
    }
    if uri.path() == "/token" {
        return (
            StatusCode::OK,
            axum::Json(json!({ "access_token": "tok-1", "expires_in": 3600 })),
        );
    }
    let (status, body) = stub
        .script
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or((200, json!({ "id": "X1" })));
    (StatusCode::from_u16(status).unwrap(), axum::Json(body))
}

impl Stub {
    async fn start() -> Stub {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stub = Stub {
            base: format!("http://{}", listener.local_addr().unwrap()),
            seen: Arc::default(),
            script: Arc::default(),
        };
        let app = Router::new().fallback(answer).with_state(stub.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        stub
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn api_requests(&self) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| !s.uri.starts_with("/token"))
            .collect()
    }

    fn answer_with(&self, answers: &[(u16, Value)]) {
        self.script.lock().unwrap().extend(answers.iter().cloned());
    }
}

/// The test app, with the connectors module as the operator would set it
/// up to reach the stub: loopback opened by the operator's allowlist, and
/// nothing else private.
struct Setup {
    t: TestApp,
    connectors: ConnectorsHandle,
    company: String,
    other: String,
    stub: Stub,
}

impl Setup {
    async fn start() -> Setup {
        let mut t = TestApp::start().await;
        let company = t.company("ACME", "USD").await.id;
        let other = t.company("OTHER", "USD").await.id;
        let module = ConnectorsModule::with(
            false,
            erpcraft_kernel::egress::parse_list("127.0.0.1/32").unwrap(),
        );
        let connectors = module.handle();
        // The same database, with a kernel that holds this instance of the
        // module in place of the one the server reads from its
        // environment (which may not reach loopback).
        let kernel = Kernel::builder(t.pool.clone())
            .module(erpcraft_auth::AuthModule)
            .module(module)
            .build()
            .unwrap();
        t.app = erpcraft_server::app(kernel.clone());
        t.kernel = kernel;
        Setup {
            t,
            connectors,
            company,
            other,
            stub: Stub::start().await,
        }
    }

    async fn ok(&self, token: &str, name: &str, input: Value) -> Value {
        let (status, body) = self.t.command(token, name, input).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        body
    }

    async fn admin(&self, name: &str, input: Value) -> Value {
        self.ok(&self.t.admin, name, input).await
    }

    async fn deliver(&self) -> erpcraft_connectors::deliver::Swept {
        self.connectors.deliver_due(&self.t.kernel).await.unwrap()
    }

    /// A connection to the stub, with a bearer token, and its actions.
    async fn connection(&self, code: &str, extra: Value) -> String {
        let mut input = json!({
            "company_id": self.company,
            "code": code,
            "system": "Parcel service",
            "base_url": format!("{}/v1", self.stub.base),
            "auth": { "kind": "bearer" },
        });
        input
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let connection = id(&self.admin("connection.create", input).await);
        self.admin(
            "connection.set_secret",
            json!({ "id": connection, "secret": "tok-secret-123" }),
        )
        .await;
        self.admin(
            "connection.set_action",
            json!({
                "id": connection,
                "name": "create_label",
                "method": "POST",
                "path": "/orders/{order.number}/labels",
                "headers": { "X-Source": "erp {order.number}" },
                "query": { "format": { "from": "input.format" } },
                "body": {
                    "reference": { "from": "order.number" },
                    "parcel.weight": { "from": "weight" },
                    "pieces": { "expr": "input.count * 2" }
                },
                "response": {
                    "tracking": { "from": "response.body.id" },
                    "code": { "from": "response.status" }
                }
            }),
        )
        .await;
        self.admin(
            "connection.set_action",
            json!({
                "id": connection,
                "name": "status",
                "method": "GET",
                "path": "/status/{ref}",
                "max_attempts": 3
            }),
        )
        .await;
        connection
    }

    async fn events(&self, topic: &str) -> Vec<Value> {
        sqlx::query_scalar(
            "SELECT payload FROM outbox_event WHERE topic = $1 ORDER BY created_at, id",
        )
        .bind(topic)
        .fetch_all(&self.t.pool)
        .await
        .unwrap()
    }

    /// Make every waiting retry due now.
    async fn due_now(&self) {
        sqlx::query("UPDATE connector_call SET next_attempt_at = now() WHERE status = 'retrying'")
            .execute(&self.t.pool)
            .await
            .unwrap();
    }
}

fn label_input(connection: &str, number: &str) -> Value {
    json!({
        "id": connection,
        "action": "create_label",
        "input": { "order": { "number": number }, "weight": "2.50", "count": 3, "format": "pdf" }
    })
}

#[tokio::test]
async fn a_call_is_previewed_then_sent_after_commit() {
    let s = Setup::start().await;
    let connection = s.connection("parcels", json!({})).await;

    // The preview shows the exact request, the token redacted, and sends
    // nothing.
    let (status, preview) =
        s.t.post(
            &s.t.admin,
            "/api/commands/connection.call?preview=true",
            label_input(&connection, "A/7"),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    let request = &preview["result"]["request"];
    assert_eq!(request["method"], "POST");
    assert_eq!(
        request["url"],
        format!("{}/v1/orders/A%2F7/labels?format=pdf", s.stub.base)
    );
    assert_eq!(request["headers"]["Authorization"], "Bearer [secret]");
    assert_eq!(request["headers"]["X-Source"], "erp A/7");
    assert_eq!(
        request["body"],
        json!({ "reference": "A/7", "parcel": { "weight": "2.50" }, "pieces": 6 })
    );
    assert_eq!(s.deliver().await.succeeded, 0);
    assert!(s.stub.seen().is_empty());
    assert_eq!(s.t.count("SELECT count(*) FROM connector_call").await, 0);

    // The call is kept, then sent.
    let call = s
        .admin("connection.call", label_input(&connection, "A/7"))
        .await;
    assert_eq!(call["status"], "queued");
    assert_eq!(call["retried"], false);
    assert!(s.stub.seen().is_empty());
    let swept = s.deliver().await;
    assert_eq!(swept.succeeded, 1, "{swept:?}");
    let seen = s.stub.api_requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].uri, "/v1/orders/A%2F7/labels?format=pdf");
    assert_eq!(
        seen[0].header("authorization"),
        Some("Bearer tok-secret-123")
    );
    assert_eq!(seen[0].header("x-source"), Some("erp A/7"));
    assert_eq!(
        seen[0].json(),
        json!({ "reference": "A/7", "parcel": { "weight": "2.50" }, "pieces": 6 })
    );

    let got = s
        .admin("connector_call.get", json!({ "id": call["id"] }))
        .await;
    assert_eq!(got["status"], "succeeded");
    assert_eq!(got["status_code"], 200);
    assert_eq!(got["result"], json!({ "tracking": "X1", "code": 200 }));
    assert_eq!(
        got["request"]["headers"]["Authorization"],
        "Bearer [secret]"
    );

    // One event, tied to the audit entry of the command that made the call.
    let events = s.events("connectors.call_succeeded").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["payload"]["call_id"], call["id"]);
    assert_eq!(events[0]["payload"]["company_id"], json!(s.company));
    assert_eq!(events[0]["payload"]["result"]["tracking"], "X1");
    assert_eq!(
        s.t.count(
            "SELECT count(*) FROM outbox_event e JOIN audit_log a ON a.id = e.audit_id
             WHERE e.topic = 'connectors.call_succeeded' AND a.command = 'connection.call'"
        )
        .await,
        1
    );

    // The same key makes one call.
    let mut keyed = label_input(&connection, "B1");
    keyed["key"] = json!("order-B1");
    let first = s.admin("connection.call", keyed.clone()).await;
    let again = s.admin("connection.call", keyed.clone()).await;
    assert_eq!(first["id"], again["id"]);
    keyed["input"]["count"] = json!(4);
    let (status, body) = s.t.command(&s.t.admin, "connection.call", keyed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    s.deliver().await;
    assert_eq!(s.stub.api_requests().len(), 2);

    // The credential is sealed, and nowhere in the clear.
    for sql in [
        "SELECT count(*) FROM audit_log WHERE input::text LIKE '%tok-secret%'",
        "SELECT count(*) FROM outbox_event WHERE payload::text LIKE '%tok-secret%'",
        "SELECT count(*) FROM connector_secret WHERE sealed LIKE '%tok-secret%'",
        "SELECT count(*) FROM connector_call WHERE headers::text LIKE '%tok-secret%'",
    ] {
        assert_eq!(s.t.count(sql).await, 0, "{sql}");
    }
    let detail = s.admin("connection.get", json!({ "id": connection })).await;
    assert_eq!(detail["has_secret"], true);
    assert!(!detail.to_string().contains("tok-secret"));
    assert_eq!(detail["actions"].as_array().unwrap().len(), 2);
    s.t.stop().await;
}

#[tokio::test]
async fn private_addresses_are_refused_unless_the_operator_opens_them() {
    let t = TestApp::start().await;
    let company = t.company("ACME", "USD").await.id;
    let stub = Stub::start().await;
    // The server's own module, without an allowlist: loopback is closed.
    for url in [
        format!("{}/v1", stub.base),
        "https://10.0.0.5/api".to_owned(),
        "https://169.254.169.254/latest".to_owned(),
        "http://localhost:9/".to_owned(),
    ] {
        let (status, body) = t
            .command(
                &t.admin,
                "connection.create",
                json!({ "company_id": company, "code": "x", "system": "Partner",
                        "base_url": url, "auth": { "kind": "none" } }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}: {body}");
        let message = body["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains("public address"), "{url}: {body}");
        assert!(
            !message.contains("10.0.0") && !message.contains("127."),
            "{body}"
        );
    }
    // Plain http to a public host, and credentials in the URL.
    for (url, says) in [
        ("http://api.example.com/", "https"),
        ("https://user:pw@api.example.com/", "user name or password"),
    ] {
        let (status, body) = t
            .command(
                &t.admin,
                "connection.create",
                json!({ "company_id": company, "code": "y", "system": "Partner",
                        "base_url": url, "auth": { "kind": "none" } }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains(says), "{body}");
    }
    t.stop().await;

    // With the operator's allowlist opening loopback only, other private
    // ranges stay closed.
    let s = Setup::start().await;
    let (status, body) =
        s.t.command(
            &s.t.admin,
            "connection.create",
            json!({ "company_id": s.company, "code": "inside", "system": "Partner",
                    "base_url": "https://10.0.0.5/api", "auth": { "kind": "none" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    s.connection("parcels", json!({})).await;
    s.t.stop().await;
}

#[tokio::test]
async fn retries_health_and_the_rate_limit() {
    let s = Setup::start().await;
    let connection = s
        .connection("parcels", json!({ "failure_threshold": 2 }))
        .await;

    // A GET is retried after a failure that may pass, with a wait.
    s.stub.answer_with(&[
        (503, json!("busy")),
        (503, Value::Null),
        (200, json!({ "state": "in transit" })),
    ]);
    let call = s
        .admin(
            "connection.call",
            json!({ "id": connection, "action": "status", "input": { "ref": "R1" } }),
        )
        .await;
    assert_eq!(call["retried"], true);
    assert_eq!(s.deliver().await.retrying, 1);
    let got = s
        .admin("connector_call.get", json!({ "id": call["id"] }))
        .await;
    assert_eq!(got["status"], "retrying");
    assert!(
        got["error"]
            .as_str()
            .unwrap()
            .contains("problem of its own (HTTP 503): busy")
    );
    assert!(got["next_attempt_at"].is_string());
    // Not due yet: nothing is sent.
    assert_eq!(s.deliver().await, Default::default());
    assert_eq!(s.stub.api_requests().len(), 1);

    s.due_now().await;
    assert_eq!(s.deliver().await.retrying, 1);
    let health = s
        .admin("connection.health", json!({ "id": connection }))
        .await;
    assert_eq!(health["state"], "failing");
    assert_eq!(health["consecutive_failures"], 2);
    assert_eq!(health["waiting"], 1);
    assert!(health["last_error"].as_str().unwrap().contains("HTTP 503"));
    assert_eq!(s.events("connectors.connection_failing").await.len(), 1);

    s.due_now().await;
    assert_eq!(s.deliver().await.succeeded, 1);
    let got = s
        .admin("connector_call.get", json!({ "id": call["id"] }))
        .await;
    assert_eq!(got["attempts"], 3);
    assert_eq!(got["result"], json!({ "state": "in transit" }));
    let health = s
        .admin("connection.health", json!({ "id": connection }))
        .await;
    assert_eq!(health["state"], "ok");
    assert_eq!(health["consecutive_failures"], 0);
    assert!(health["last_success_at"].is_string());
    let recovered = s.events("connectors.connection_recovered").await;
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0]["payload"]["code"], "parcels");

    // A POST is not repeated: it fails at once, and a person retries it.
    s.stub.answer_with(&[(503, Value::Null)]);
    let post = s
        .admin("connection.call", label_input(&connection, "C1"))
        .await;
    assert_eq!(s.deliver().await.failed, 1);
    let failed = s.events("connectors.call_failed").await;
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["payload"]["call_id"], post["id"]);
    let before = s.stub.api_requests().len();
    s.due_now().await;
    assert_eq!(s.deliver().await, Default::default());
    assert_eq!(s.stub.api_requests().len(), before);
    let retried = s
        .admin("connector_call.retry", json!({ "id": post["id"] }))
        .await;
    assert_eq!(retried["status"], "queued");
    assert_eq!(s.deliver().await.succeeded, 1);

    // A request refused as not valid fails, and says nothing of health.
    s.stub
        .answer_with(&[(422, json!({ "error": "weight is required" }))]);
    s.admin("connection.call", label_input(&connection, "D1"))
        .await;
    s.deliver().await;
    let health = s
        .admin("connection.health", json!({ "id": connection }))
        .await;
    assert_eq!(health["state"], "ok");
    assert_eq!(health["consecutive_failures"], 0);

    // At most two requests a minute: the third waits.
    s.admin(
        "connection.update",
        json!({ "id": connection, "rate_limit_per_minute": 2 }),
    )
    .await;
    sqlx::query("UPDATE connector_call SET sent_at = now() - interval '2 minutes'")
        .execute(&s.t.pool)
        .await
        .unwrap();
    for n in 0..3 {
        s.admin(
            "connection.call",
            json!({ "id": connection, "action": "status", "input": { "ref": format!("L{n}") } }),
        )
        .await;
    }
    let swept = s.deliver().await;
    assert_eq!((swept.succeeded, swept.waiting), (2, 1), "{swept:?}");
    let waiting = s
        .admin(
            "connector_call.list",
            json!({ "id": connection, "status": "queued" }),
        )
        .await;
    assert_eq!(waiting["rows"].as_array().unwrap().len(), 1);

    // Turned off, a connection's calls wait.
    s.admin(
        "connection.update",
        json!({ "id": connection, "active": false, "rate_limit_per_minute": 0 }),
    )
    .await;
    s.due_now().await;
    sqlx::query("UPDATE connector_call SET next_attempt_at = now() WHERE status = 'queued'")
        .execute(&s.t.pool)
        .await
        .unwrap();
    let swept = s.deliver().await;
    assert_eq!((swept.succeeded, swept.waiting), (0, 1), "{swept:?}");
    s.t.stop().await;
}

#[tokio::test]
async fn refused_credentials_alert_once_and_nothing_is_lost() {
    let s = Setup::start().await;
    let connection = s.connection("parcels", json!({})).await;
    s.stub
        .answer_with(&[(401, json!("token expired")), (401, Value::Null)]);
    let first = s
        .admin("connection.call", label_input(&connection, "E1"))
        .await;
    let second = s
        .admin("connection.call", label_input(&connection, "E2"))
        .await;
    assert_eq!(s.deliver().await.failed, 2);
    let failing = s.events("connectors.connection_failing").await;
    assert_eq!(failing.len(), 1, "one alert, not one per call");
    let error = failing[0]["payload"]["error"].as_str().unwrap();
    assert!(error.contains("refused the credentials"), "{error}");
    assert!(error.contains("expired"), "{error}");
    let health = s
        .admin("connection.health", json!({ "id": connection }))
        .await;
    assert_eq!(health["state"], "failing");
    assert_eq!(health["failed_last_day"], 2);

    // A new credential sends both again.
    let set = s
        .admin(
            "connection.set_secret",
            json!({ "id": connection, "secret": "tok-new-456" }),
        )
        .await;
    assert_eq!(set["requeued"], 2);
    assert_eq!(s.deliver().await.succeeded, 2);
    for call in [&first, &second] {
        let got = s
            .admin("connector_call.get", json!({ "id": call["id"] }))
            .await;
        assert_eq!(got["status"], "succeeded");
    }
    let last = s.stub.api_requests().pop().unwrap();
    assert_eq!(last.header("authorization"), Some("Bearer tok-new-456"));
    assert_eq!(s.events("connectors.connection_recovered").await.len(), 1);
    assert_eq!(s.events("connectors.connection_failing").await.len(), 1);
    s.t.stop().await;
}

#[tokio::test]
async fn each_connection_can_ask_for_its_own_permission() {
    let s = Setup::start().await;
    let open = s.connection("parcels", json!({})).await;
    let guarded = s
        .connection(
            "payroll",
            json!({ "call_permission": "connector:call_payroll" }),
        )
        .await;
    let (caller, caller_id) =
        s.t.user_with_rules(
            "caller@example.com",
            json!(["connector:call"]),
            Some(&s.company),
        )
        .await;
    let (trusted, _) =
        s.t.user_with_rules(
            "trusted@example.com",
            json!(["connector:call", "connector:call_payroll"]),
            Some(&s.company),
        )
        .await;
    let (outsider, _) =
        s.t.user_with_rules(
            "outsider@example.com",
            json!(["connector:call", "connector:read", "connector:manage"]),
            Some(&s.other),
        )
        .await;

    let mine = s
        .ok(&caller, "connection.call", label_input(&open, "F1"))
        .await;
    assert_eq!(mine["requested_by"], json!(caller_id));
    let (status, body) =
        s.t.command(&caller, "connection.call", label_input(&guarded, "F2"))
            .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    s.ok(&trusted, "connection.call", label_input(&guarded, "F3"))
        .await;

    // A caller sees their own calls; nobody of another company sees the
    // connection or its calls, and is told the same as for none at all.
    s.ok(&caller, "connector_call.get", json!({ "id": mine["id"] }))
        .await;
    for (name, input) in [
        ("connection.get", json!({ "id": open })),
        ("connection.health", json!({ "id": open })),
        ("connector_call.get", json!({ "id": mine["id"] })),
        (
            "connection.set_secret",
            json!({ "id": open, "secret": "x" }),
        ),
        ("connection.call", label_input(&open, "G1")),
    ] {
        let (status, body) = s.t.command(&outsider, name, input.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {body}");
        let mut missing = input;
        missing["id"] = json!(erpcraft_kernel::new_id());
        let (_, nothing) = s.t.command(&outsider, name, missing).await;
        assert_eq!(
            body["error"]["message"], nothing["error"]["message"],
            "{name}"
        );
    }
    // Setting a credential takes connector:manage.
    let (status, body) =
        s.t.command(
            &caller,
            "connection.set_secret",
            json!({ "id": open, "secret": "x" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    s.t.stop().await;
}

#[tokio::test]
async fn oauth2_tokens_are_fetched_once_and_reused() {
    let s = Setup::start().await;
    let connection = s
        .connection(
            "store",
            json!({ "auth": {
                "kind": "oauth2_client_credentials",
                "token_url": format!("{}/token", s.stub.base),
                "client_id": "erp-client",
                "scope": "orders"
            } }),
        )
        .await;
    for n in 0..2 {
        s.admin(
            "connection.call",
            json!({ "id": connection, "action": "status", "input": { "ref": format!("T{n}") } }),
        )
        .await;
    }
    assert_eq!(s.deliver().await.succeeded, 2);
    let seen = s.stub.seen();
    let tokens: Vec<&Seen> = seen.iter().filter(|r| r.uri == "/token").collect();
    assert_eq!(tokens.len(), 1);
    let form = String::from_utf8_lossy(&tokens[0].body).into_owned();
    assert!(form.contains("grant_type=client_credentials"), "{form}");
    assert!(form.contains("scope=orders"), "{form}");
    assert!(
        !form.contains("tok-secret"),
        "the secret goes as basic sign-in"
    );
    assert!(
        tokens[0]
            .header("authorization")
            .unwrap()
            .starts_with("Basic ")
    );
    for request in s.stub.api_requests() {
        assert_eq!(request.header("authorization"), Some("Bearer tok-1"));
    }
    s.t.stop().await;
}

/// A change that would send the stored credential elsewhere, or use it
/// differently, removes it; other changes keep it.
#[tokio::test]
async fn moving_a_connection_removes_its_credential() {
    let s = Setup::start().await;
    let connection = s.connection("parcels", json!({})).await;
    let has_secret = |body: &Value| body["has_secret"].as_bool().unwrap();

    // The same origin, another path; the owner and the rate limit: kept.
    let kept = s
        .admin(
            "connection.update",
            json!({ "id": connection, "base_url": format!("{}/v2", s.stub.base),
                    "rate_limit_per_minute": 100 }),
        )
        .await;
    assert_eq!(kept["secret_removed"], false, "{kept}");
    assert!(has_secret(&kept));

    // Another origin: removed, and calls fail for want of a credential.
    let elsewhere = Stub::start().await;
    let moved = s
        .admin(
            "connection.update",
            json!({ "id": connection, "base_url": format!("{}/v1", elsewhere.base) }),
        )
        .await;
    assert_eq!(moved["secret_removed"], true, "{moved}");
    assert!(!has_secret(&moved));
    assert_eq!(s.t.count("SELECT count(*) FROM connector_secret").await, 0);
    s.admin(
        "connection.call",
        json!({ "id": connection, "action": "status", "input": { "ref": "M1" } }),
    )
    .await;
    s.deliver().await;
    assert!(elsewhere.api_requests().is_empty());
    let again = s
        .admin(
            "connection.update",
            json!({ "id": connection, "base_url": format!("{}/v1", elsewhere.base) }),
        )
        .await;
    assert_eq!(again["secret_removed"], false, "nothing left to remove");

    // Another kind of sign-in, or another place for the key: removed.
    for auth in [
        json!({ "kind": "api_key", "header": "X-Key" }),
        json!({ "kind": "api_key", "query": "key" }),
        json!({ "kind": "basic", "username": "erp" }),
    ] {
        s.admin(
            "connection.set_secret",
            json!({ "id": connection, "secret": "tok-secret-123" }),
        )
        .await;
        let changed = s
            .admin(
                "connection.update",
                json!({ "id": connection, "auth": auth }),
            )
            .await;
        assert_eq!(changed["secret_removed"], true, "{auth}: {changed}");
    }
    // The same sign-in given again: kept.
    s.admin(
        "connection.set_secret",
        json!({ "id": connection, "secret": "tok-secret-123" }),
    )
    .await;
    let same = s
        .admin(
            "connection.update",
            json!({ "id": connection, "auth": { "kind": "basic", "username": "erp" },
                    "system": "Renamed" }),
        )
        .await;
    assert_eq!(same["secret_removed"], false, "{same}");
    s.t.stop().await;
}

/// A key already used shows its call only to whom connector_call.get
/// would; anyone else is told the key is taken, and nothing of the call.
#[tokio::test]
async fn a_replayed_key_shows_the_call_only_to_who_may_see_it() {
    let s = Setup::start().await;
    let connection = s.connection("parcels", json!({})).await;
    let (first, first_id) =
        s.t.user_with_rules(
            "first@example.com",
            json!(["connector:call"]),
            Some(&s.company),
        )
        .await;
    let (second, _) =
        s.t.user_with_rules(
            "second@example.com",
            json!(["connector:call"]),
            Some(&s.company),
        )
        .await;
    let mut keyed = label_input(&connection, "K1");
    keyed["key"] = json!("order-K1");
    let made = s.ok(&first, "connection.call", keyed.clone()).await;
    assert_eq!(made["requested_by"], json!(first_id));
    let again = s.ok(&first, "connection.call", keyed.clone()).await;
    assert_eq!(again["id"], made["id"]);

    let (status, body) = s.t.command(&second, "connection.call", keyed.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let text = body.to_string();
    assert!(!text.contains(made["id"].as_str().unwrap()), "{text}");
    assert!(!text.contains("K1"), "{text}");
    // The same answer as for a different input under the key.
    let mut different = keyed.clone();
    different["input"]["count"] = json!(9);
    let (_, other) = s.t.command(&first, "connection.call", different).await;
    assert_eq!(body["error"]["message"], other["error"]["message"]);
    // One who may read every call of the company gets the call back.
    let read = s.admin("connection.call", keyed).await;
    assert_eq!(read["id"], made["id"]);
    s.t.stop().await;
}

/// A header value a header cannot hold is refused when the call is made;
/// a request the client cannot build is a request error: not retried, and
/// not counted against the connection's health.
#[tokio::test]
async fn bad_header_values_are_refused_and_not_counted_against_health() {
    let s = Setup::start().await;
    let connection = s.connection("parcels", json!({})).await;
    let bad = label_input(&connection, "bell\u{7}");
    for path in [
        "/api/commands/connection.call?preview=true",
        "/api/commands/connection.call",
    ] {
        let (status, body) = s.t.post(&s.t.admin, path, bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {body}");
        assert!(
            body["error"]["message"]
                .as_str()
                .unwrap()
                .contains("X-Source"),
            "{body}"
        );
    }
    // A path value that would be a dot segment is refused too.
    let (status, body) =
        s.t.command(
            &s.t.admin,
            "connection.call",
            label_input(&connection, ".."),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(s.t.count("SELECT count(*) FROM connector_call").await, 0);

    // A call stored before the check, with a header the client refuses.
    let call = s
        .admin(
            "connection.call",
            json!({ "id": connection, "action": "status", "input": { "ref": "H1" } }),
        )
        .await;
    sqlx::query(
        "UPDATE connector_call SET headers = jsonb_build_object('X-Bad', 'a' || chr(1) || 'b')
         WHERE id = $1::uuid",
    )
    .bind(call["id"].as_str().unwrap())
    .execute(&s.t.pool)
    .await
    .unwrap();
    let swept = s.deliver().await;
    assert_eq!((swept.failed, swept.retrying), (1, 0), "{swept:?}");
    assert!(s.stub.api_requests().is_empty());
    let got = s
        .admin("connector_call.get", json!({ "id": call["id"] }))
        .await;
    assert_eq!(got["status"], "failed", "{got}");
    assert_eq!(got["attempts"], 1);
    assert_eq!(
        s.t.count("SELECT count(*) FROM connector_call WHERE error_kind = 'refused'")
            .await,
        1
    );
    let health = s
        .admin("connection.health", json!({ "id": connection }))
        .await;
    assert_eq!(health["consecutive_failures"], 0, "{health}");
    assert!(health["failing_since"].is_null(), "{health}");
    s.t.stop().await;
}

/// An attempt that outlived its claim, while another sender took the call
/// over and finished it, records nothing: the call ends once.
#[tokio::test]
async fn an_attempt_past_its_claim_does_not_finish_the_call_twice() {
    let s = Setup::start().await;
    let connection = s.connection("parcels", json!({})).await;
    s.admin(
        "connection.set_action",
        json!({ "id": connection, "name": "slow", "method": "POST", "path": "/slow" }),
    )
    .await;
    let call = s
        .admin(
            "connection.call",
            json!({ "id": connection, "action": "slow", "input": {} }),
        )
        .await;
    assert_eq!(call["retried"], false);
    let first = s.deliver();
    let second = async {
        while s.stub.api_requests().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // The first sender's claim runs out while it waits for the answer.
        sqlx::query("UPDATE connector_call SET claimed_until = now() - interval '1 second'")
            .execute(&s.t.pool)
            .await
            .unwrap();
        s.deliver().await
    };
    let (first, second) = tokio::join!(first, second);
    // The second sender found it sending past its claim: not retried, so
    // failed as not known to have arrived.
    assert_eq!(second.failed, 1, "{second:?}");
    assert_eq!(first.succeeded, 0, "{first:?}");
    let got = s
        .admin("connector_call.get", json!({ "id": call["id"] }))
        .await;
    assert_eq!(got["status"], "failed", "{got}");
    assert!(s.events("connectors.call_succeeded").await.is_empty());
    assert_eq!(s.events("connectors.call_failed").await.len(), 1);
    s.t.stop().await;
}
