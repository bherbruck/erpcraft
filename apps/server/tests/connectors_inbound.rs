//! Connectors, batch 7: inline reads answered in the command, events sent
//! in by another system (checked, kept, run once per event id), and
//! manifests with their test doubles. The other system is a stub served
//! in-process on loopback; nothing reaches a real network.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{StatusCode, Uri};
use axum::response::IntoResponse;
use common::{TestApp, id};
use erpcraft_connectors::inbound::{sign, sign_timestamped};
use erpcraft_connectors::{ConnectorsHandle, ConnectorsModule};
use erpcraft_kernel::Kernel;
use serde_json::{Value, json};

/// The other system: counts requests and answers `{"state": "moving",
/// "path": <path>}`.
#[derive(Clone, Default)]
struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    async fn start() -> Stub {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stub = Stub {
            base: format!("http://{}", listener.local_addr().unwrap()),
            seen: Arc::default(),
        };
        let seen = stub.seen.clone();
        let app = Router::new().fallback(move |uri: Uri| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(uri.to_string());
                axum::Json(json!({ "state": "moving", "path": uri.path() })).into_response()
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        stub
    }

    fn seen(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

struct Setup {
    t: TestApp,
    company: String,
    stub: Stub,
    connectors: ConnectorsHandle,
}

impl Setup {
    async fn start() -> Setup {
        let mut t = TestApp::start().await;
        let company = t.company("ACME", "USD").await.id;
        let module = ConnectorsModule::with(
            false,
            erpcraft_kernel::egress::parse_list("127.0.0.1/32").unwrap(),
        );
        let connectors = module.handle();
        let kernel = Kernel::builder(t.pool.clone())
            .module(erpcraft_auth::AuthModule)
            .module(module)
            .build()
            .unwrap();
        t.app = erpcraft_server::app(kernel.clone());
        t.kernel = kernel;
        Setup {
            t,
            company,
            stub: Stub::start().await,
            connectors,
        }
    }

    async fn ok(&self, name: &str, input: Value) -> Value {
        let (status, body) = self.t.command(&self.t.admin, name, input).await;
        assert_eq!(status, StatusCode::OK, "{name}: {body}");
        body
    }

    /// A service principal that may create and read currencies.
    async fn principal(&self, code: &str) -> String {
        let principal = self
            .ok(
                "service_principal.create",
                json!({ "code": code, "name": "Sender" }),
            )
            .await;
        let principal = id(&principal);
        let role = self
            .t
            .create(
                "role",
                json!({ "name": format!("inbound {code}"),
                        "permissions": ["currency:create", "currency:read"] }),
            )
            .await;
        self.ok(
            "user.assign_role",
            json!({ "user_id": principal, "role_id": role, "company_id": null }),
        )
        .await;
        principal
    }

    async fn events(&self, connection: &str) -> Vec<Value> {
        let listed = self
            .ok("connector_event.list", json!({ "id": connection }))
            .await;
        listed["rows"].as_array().unwrap().clone()
    }
}

#[tokio::test]
async fn an_inline_read_returns_the_remote_answer_and_a_preview_sends_nothing() {
    let s = Setup::start().await;
    let connection = id(&s
        .ok(
            "connection.create",
            json!({ "company_id": s.company, "code": "tracking", "system": "Tracking",
                    "base_url": format!("{}/v1", s.stub.base), "auth": { "kind": "none" } }),
        )
        .await);
    // Inline is for reads only.
    let (status, body) =
        s.t.command(
            &s.t.admin,
            "connection.set_action",
            json!({ "id": connection, "name": "post", "method": "POST", "path": "/x",
                    "inline": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "inline");
    s.ok(
        "connection.set_action",
        json!({ "id": connection, "name": "status", "method": "GET", "path": "/status/{ref}",
                "inline": true, "response": { "state": { "from": "response.body.state" } } }),
    )
    .await;
    let call = json!({ "id": connection, "action": "status", "input": { "ref": "R1" } });

    // A preview shows the request and sends nothing.
    let (status, preview) =
        s.t.post(
            &s.t.admin,
            "/api/commands/connection.call?preview=true",
            call.clone(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["result"]["status"], "queued");
    assert_eq!(s.stub.seen(), 0);

    // The real call is answered in the command.
    let answered = s.ok("connection.call", call).await;
    assert_eq!(answered["status"], "succeeded", "{answered}");
    assert_eq!(answered["inline"], true);
    assert_eq!(answered["result"], json!({ "state": "moving" }));
    assert_eq!(s.stub.seen(), 1);
    // Its event went out with the command's.
    assert_eq!(
        s.t.count("SELECT count(*) FROM outbox_event WHERE topic = 'connectors.call_succeeded'")
            .await,
        1
    );
    // A connection turned off queues it, as any other call.
    s.ok(
        "connection.update",
        json!({ "id": connection, "active": false }),
    )
    .await;
    let queued = s
        .ok(
            "connection.call",
            json!({ "id": connection, "action": "status", "input": { "ref": "R2" } }),
        )
        .await;
    assert_eq!(queued["status"], "queued");
    assert_eq!(s.stub.seen(), 1);
    s.t.stop().await;
}

/// A connection taking events at its own URL, running currency creation.
async fn inbound(s: &Setup, extra: Value) -> (String, String) {
    let run_as = s.principal("sender").await;
    let connection = id(&s
        .ok(
            "connection.create",
            json!({ "company_id": s.company, "code": "events", "system": "Events",
                    "base_url": "https://events.example.com", "auth": { "kind": "none" },
                    "test_double": true }),
        )
        .await);
    let mut input = json!({
        "id": connection,
        "verify": "hmac_sha256",
        "signature_header": "X-Signature",
        "signature_prefix": "sha256=",
        "event_id_from": "body.event_id",
        "command": "entity.create",
        "input": { "entity": "currency", "data": { "decimals": 2 } },
        "mapping": {
            "data.code": { "from": "event.body.code" },
            "data.name": { "from": "event.body.name" }
        },
        "run_as": run_as,
    });
    for (k, v) in extra.as_object().unwrap() {
        input[k] = v.clone();
    }
    let set = s.ok("connection.set_inbound", input).await;
    assert_eq!(set["path"], format!("/ext/connectors/{connection}"));
    let secret = set["secret"].as_str().expect("a secret is made").to_owned();
    // Never shown again, nor kept in the audit log.
    let again = s.ok("connection.export", json!({ "id": connection })).await;
    assert!(!again.to_string().contains(&secret));
    assert_eq!(
        s.t.count(&format!(
            "SELECT count(*) FROM audit_log a WHERE a::text LIKE '%{secret}%'"
        ))
        .await,
        0
    );
    (connection, secret)
}

#[tokio::test]
async fn an_event_sent_twice_runs_its_command_once_and_a_bad_signature_is_kept() {
    let s = Setup::start().await;
    let (connection, secret) = inbound(&s, json!({})).await;
    let path = format!("/ext/connectors/{connection}");
    let body = json!({ "event_id": "E-1", "code": "XIA", "name": "Inbound" });
    let signature = format!("sha256={}", sign(&secret, body.to_string().as_bytes()));
    let send = |body: Value, signature: String| {
        let path = path.clone();
        let t = &s.t;
        async move {
            t.send(
                "POST",
                &path,
                None,
                Some(body),
                &[("x-signature", &signature)],
            )
            .await
        }
    };

    let (status, first) = send(body.clone(), signature.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["status"], "done");
    let (status, second) = send(body.clone(), signature.clone()).await;
    assert_eq!(status, StatusCode::OK, "{second}");
    assert_eq!(second["duplicate"], true);
    assert_eq!(second["id"], first["id"]);
    assert_eq!(
        s.t.count("SELECT count(*) FROM currency WHERE code = 'XIA'")
            .await,
        1
    );
    assert_eq!(
        s.t.count("SELECT count(*) FROM audit_log WHERE origin = 'ext:connectors'")
            .await,
        1
    );

    // A bad signature is refused, and kept with the reason.
    let forged = json!({ "event_id": "E-2", "code": "XIB", "name": "Forged" });
    let (status, _) = send(forged.clone(), "sha256=00".into()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(forged, signature.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        s.t.count("SELECT count(*) FROM currency WHERE code = 'XIB'")
            .await,
        0
    );
    let events = s.events(&connection).await;
    let refused: Vec<&Value> = events.iter().filter(|e| e["status"] == "refused").collect();
    assert_eq!(refused.len(), 2, "{events:?}");
    assert!(refused[0]["body"].as_str().unwrap().contains("XIB"));
    assert!(
        refused[0]["error"]
            .as_str()
            .unwrap()
            .contains("did not verify")
    );
    // The signature is not kept with it.
    assert!(refused[0]["headers"].get("x-signature").is_none());
    let done: Vec<&Value> = events.iter().filter(|e| e["status"] == "done").collect();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["event_id"], "E-1");
    assert_eq!(done[0]["input"]["data"]["code"], "XIA");
    assert_eq!(
        events.iter().filter(|e| e["status"] == "duplicate").count(),
        1
    );

    // An event whose command failed runs again when sent again.
    // No name: the mapping cannot make the command's input.
    let bad = json!({ "event_id": "E-3", "code": "XIC" });
    let bad_signature = format!("sha256={}", sign(&secret, bad.to_string().as_bytes()));
    let (status, failed) = send(bad.clone(), bad_signature.clone()).await;
    assert_ne!(status, StatusCode::OK, "{failed}");
    assert_eq!(failed["status"], "failed");
    let (_, again) = send(bad, bad_signature).await;
    assert_eq!(again["id"], failed["id"], "{again}");
    let attempts: i32 = sqlx::query_scalar(
        "SELECT attempts FROM connector_event WHERE event_id = 'E-3' AND status = 'failed'",
    )
    .fetch_one(&s.t.pool)
    .await
    .unwrap();
    assert_eq!(attempts, 2);

    // An unknown connection is no route, and nothing is kept for it.
    let (status, _) =
        s.t.send(
            "POST",
            &format!("/ext/connectors/{}", uuid::Uuid::new_v4()),
            None,
            Some(json!({})),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    s.t.stop().await;
}

#[tokio::test]
async fn a_timestamped_event_is_refused_stale_or_replayed() {
    let s = Setup::start().await;
    let (connection, secret) = inbound(
        &s,
        json!({ "verify": "hmac_sha256_timestamped", "timestamp_header": "X-Timestamp",
                "signature_prefix": "", "event_id_from": null }),
    )
    .await;
    let path = format!("/ext/connectors/{connection}");
    let post = |at: i64, body: Value| {
        let signature = sign_timestamped(&secret, at, &path, body.to_string().as_bytes());
        let path = path.clone();
        let t = &s.t;
        async move {
            t.send(
                "POST",
                &path,
                None,
                Some(body),
                &[
                    ("x-signature", &signature),
                    ("x-timestamp", &at.to_string()),
                ],
            )
            .await
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let body = json!({ "code": "XTA", "name": "Stamped" });
    let (status, answer) = post(now, body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let (status, _) = post(now, body.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = post(now - 3600, json!({ "code": "XTB", "name": "Old" })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let events = s.events(&connection).await;
    assert_eq!(
        events.iter().filter(|e| e["status"] == "refused").count(),
        2,
        "{events:?}"
    );
    s.t.stop().await;
}

#[tokio::test]
async fn a_manifest_round_trips_and_its_test_double_answers() {
    let s = Setup::start().await;
    let (connection, _) = inbound(&s, json!({})).await;
    s.ok(
        "connection.set_action",
        json!({ "id": connection, "name": "rate", "method": "GET", "path": "/rates/{lane}",
                "inline": true, "timeout_seconds": 10,
                "response": { "amount": { "from": "response.body.amount" } },
                "example": { "status": 200, "body": { "amount": "12.50" } } }),
    )
    .await;
    s.ok(
        "connection.set_action",
        json!({ "id": connection, "name": "book", "method": "POST", "path": "/bookings",
                "body": { "lane": { "from": "lane" } }, "idempotency_header": "Idempotency-Key",
                "example": { "status": 201, "body": { "id": "B-1" } } }),
    )
    .await;
    let manifest = s.ok("connection.export", json!({ "id": connection })).await;
    assert_eq!(manifest["manifest"], 1);
    assert_eq!(manifest["actions"].as_array().unwrap().len(), 2);
    assert_eq!(manifest["inbound"]["command"], "entity.create");
    assert!(manifest["inbound"].get("run_as").is_none());

    // Imported again elsewhere, as a test double: the same manifest comes
    // out.
    let run_as = s.principal("sender2").await;
    let imported = s
        .ok(
            "connection.import",
            json!({ "company_id": s.company, "manifest": manifest, "code": "events2",
                    "test_double": true, "run_as": run_as }),
        )
        .await;
    assert_eq!(imported["test_double"], true);
    assert!(imported["inbound"]["secret"].is_string());
    let copy = id(&imported);
    let mut again = s.ok("connection.export", json!({ "id": copy })).await;
    assert_eq!(again["code"], "events2");
    again["code"] = manifest["code"].clone();
    assert_eq!(again, manifest);

    // The double answers from the examples, sending nothing.
    let rate = s
        .ok(
            "connection.call",
            json!({ "id": copy, "action": "rate", "input": { "lane": "A-B" } }),
        )
        .await;
    assert_eq!(rate["status"], "succeeded", "{rate}");
    assert_eq!(rate["result"], json!({ "amount": "12.50" }));
    let booked = s
        .ok(
            "connection.call",
            json!({ "id": copy, "action": "book", "input": { "lane": "A-B" } }),
        )
        .await;
    assert_eq!(booked["status"], "queued");
    let swept = s.connectors.deliver_due(&s.t.kernel).await.unwrap();
    assert_eq!(swept.succeeded, 1, "{swept:?}");
    let booked = s
        .ok("connector_call.get", json!({ "id": booked["id"] }))
        .await;
    assert_eq!(booked["status_code"], 201);
    assert_eq!(booked["result"], json!({ "id": "B-1" }));
    assert_eq!(s.stub.seen(), 0);
    // A manifest that takes events needs a principal to run them as.
    let (status, body) =
        s.t.command(
            &s.t.admin,
            "connection.import",
            json!({ "company_id": s.company, "manifest": manifest, "code": "events3" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "run_as");
    s.t.stop().await;
}

#[tokio::test]
async fn an_event_id_comes_only_from_what_the_check_signs() {
    let s = Setup::start().await;
    let (connection, _) = inbound(&s, json!({})).await;
    // A header or the query is not signed by an HMAC of the body, nor by a
    // token: a captured request could be sent again with a new id.
    for (verify, place) in [
        ("hmac_sha256", "headers.x-event-id"),
        ("hmac_sha256", "query.event"),
        ("token", "headers.x-event-id"),
    ] {
        let (status, body) =
            s.t.command(
                &s.t.admin,
                "connection.set_inbound",
                json!({ "id": connection, "verify": verify, "signature_header": "X-Signature",
                        "event_id_from": place, "command": "entity.create",
                        "run_as": s.principal(&format!("p{}", place.len() + verify.len())).await }),
            )
            .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{verify} {place}: {body}"
        );
        assert_eq!(body["error"]["field"], "event_id_from");
    }
    // The timestamped check signs the path and query and takes a signature
    // once, so the query may name the event there.
    let run_as = s.principal("stamped").await;
    s.ok(
        "connection.set_inbound",
        json!({ "id": connection, "verify": "hmac_sha256_timestamped",
                "signature_header": "X-Signature", "timestamp_header": "X-Timestamp",
                "event_id_from": "query.event", "command": "entity.create",
                "run_as": run_as }),
    )
    .await;
    s.t.stop().await;
}

#[tokio::test]
async fn refused_requests_are_kept_small_and_capped() {
    let s = Setup::start().await;
    let (connection, _) = inbound(&s, json!({})).await;
    let path = format!("/ext/connectors/{connection}");
    let big = json!({ "code": "XRA", "pad": "x".repeat(64 * 1024) });
    let (status, _) =
        s.t.send(
            "POST",
            &path,
            None,
            Some(big),
            &[("x-signature", "sha256=00")],
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let events = s.events(&connection).await;
    assert_eq!(events.len(), 1);
    let body = events[0]["body"].as_str().unwrap();
    assert!(
        body.len() <= erpcraft_connectors::inbound::REFUSED_BODY,
        "{}",
        body.len()
    );
    assert!(body.contains("XRA"));
    assert!(events[0]["headers"].get("x-signature").is_none());

    // Past the hourly cap, refused requests are counted, not kept.
    let cap = erpcraft_connectors::inbound::REFUSED_PER_HOUR;
    for _ in 0..cap + 4 {
        let (status, _) =
            s.t.send(
                "POST",
                &path,
                None,
                Some(json!({ "code": "XRB" })),
                &[("x-signature", "sha256=00")],
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let kept =
        s.t.count(&format!(
            "SELECT count(*) FROM connector_event WHERE connection_id = '{connection}'
             AND status = 'refused'"
        ))
        .await;
    assert_eq!(kept, cap);
    let more: i64 = sqlx::query_scalar(
        "SELECT sum(more_refused)::bigint FROM connector_event WHERE connection_id = $1::uuid",
    )
    .bind(&connection)
    .fetch_one(&s.t.pool)
    .await
    .unwrap();
    assert_eq!(more, 5);

    // Refused requests are forgotten after a week; a verified one is kept.
    sqlx::query(
        "UPDATE connector_event SET received_at = now() - interval '8 days'
         WHERE connection_id = $1::uuid",
    )
    .bind(&connection)
    .execute(&s.t.pool)
    .await
    .unwrap();
    erpcraft_connectors::inbound::purge(&s.t.kernel)
        .await
        .unwrap();
    assert!(s.events(&connection).await.is_empty());
    s.t.stop().await;
}
