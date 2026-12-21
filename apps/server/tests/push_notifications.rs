//! Push notifications: devices registered by their owners, messages sent
//! through an HTTP push gateway (a stub on loopback here), only to people
//! whose preferences include push, and devices the gateway calls gone
//! turned off.

use crate::common;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use common::{TestApp, id};
use erpcraft_kernel::Kernel;
use erpcraft_notifications::NotificationsModule;
use erpcraft_notifications::channels::PushGateway;
use serde_json::{Value, json};

/// What the gateway was sent: the authorization header, and the body.
type Seen = Arc<Mutex<Vec<(Option<String>, Value)>>>;

/// The push gateway: keeps every body; a token starting `gone` is answered
/// 410.
#[derive(Clone, Default)]
struct Gateway {
    url: String,
    seen: Seen,
}

impl Gateway {
    async fn start() -> Gateway {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gateway = Gateway {
            url: format!("http://{}/push", listener.local_addr().unwrap()),
            seen: Arc::default(),
        };
        let seen = gateway.seen.clone();
        let app = Router::new().fallback(move |headers: HeaderMap, body: axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                let gone = body.0["to"].as_str().unwrap_or("").starts_with("gone");
                seen.lock().unwrap().push((auth, body.0));
                if gone {
                    StatusCode::GONE.into_response()
                } else {
                    StatusCode::OK.into_response()
                }
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        gateway
    }

    fn seen(&self) -> Vec<(Option<String>, Value)> {
        self.seen.lock().unwrap().clone()
    }
}

async fn ok(t: &TestApp, token: &str, name: &str, input: Value) -> Value {
    let (status, body) = t.command(token, name, input).await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

/// A person and their token.
async fn person(t: &TestApp, email: &str) -> (String, String) {
    let user = ok(
        t,
        &t.admin,
        "user.create",
        json!({ "email": email, "name": "Someone", "password": common::PASSWORD }),
    )
    .await;
    let token = erpcraft_auth::login(&t.kernel, email, common::PASSWORD)
        .await
        .unwrap()
        .token;
    (id(&user), token)
}

/// Hand every waiting outbox event to the subscribers.
async fn pump(t: &TestApp) {
    for _ in 0..10 {
        let done = erpcraft_kernel::outbox::deliver_batch(&t.kernel, 200)
            .await
            .unwrap();
        if done.total() == 0 {
            return;
        }
    }
}

#[tokio::test]
async fn a_push_reaches_the_gateway_only_for_who_chose_push() {
    let mut t = TestApp::start().await;
    let gateway = Gateway::start().await;
    let module = NotificationsModule::with_push(
        true,
        None,
        Some(PushGateway::new(
            gateway.url.clone(),
            Some("Bearer gateway-key".into()),
        )),
        None,
    );
    let kernel = Kernel::builder(t.pool.clone())
        .module(erpcraft_auth::AuthModule)
        .module(module)
        .build()
        .unwrap();
    t.app = erpcraft_server::app(kernel.clone());
    t.kernel = kernel;

    let (wants_id, wants) = person(&t, "wants@example.com").await;
    let (declines_id, declines) = person(&t, "declines@example.com").await;
    for (token, device) in [
        (&wants, "device-token-0001"),
        (&declines, "device-token-0002"),
    ] {
        let registered = ok(
            &t,
            token,
            "push_device.register",
            json!({ "token": device, "platform": "android", "label": "Phone" }),
        )
        .await;
        assert_eq!(
            registered["hint"],
            format!("…{}", &device[device.len() - 4..])
        );
        assert!(!registered.to_string().contains(device));
    }
    // A second device of the first person, that the gateway has forgotten.
    ok(
        &t,
        &wants,
        "push_device.register",
        json!({ "token": "gone-token-0003", "platform": "ios" }),
    )
    .await;
    // Registering a token again is the same device.
    ok(
        &t,
        &wants,
        "push_device.register",
        json!({ "token": "device-token-0001", "platform": "android", "label": "Renamed" }),
    )
    .await;
    let devices = ok(&t, &wants, "push_device.list", json!({})).await;
    assert_eq!(devices["items"].as_array().unwrap().len(), 2, "{devices}");
    // Push has no address to bind.
    let (status, _) = t
        .command(
            &wants,
            "channel_binding.set",
            json!({ "channel": "push", "address": "x" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Nobody removes another's device.
    let other = ok(&t, &declines, "push_device.list", json!({})).await;
    let (status, _) = t
        .command(
            &wants,
            "push_device.remove",
            json!({ "id": other["items"][0]["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    ok(
        &t,
        &wants,
        "notification_preference.set",
        json!({ "channels": { "push": { "min_priority": "low" } } }),
    )
    .await;
    // The other opted out: in the app only.
    ok(
        &t,
        &declines,
        "notification_preference.set",
        json!({ "channels": {} }),
    )
    .await;
    pump(&t).await;
    ok(
        &t,
        &t.admin,
        "notification.send",
        json!({ "user_ids": [wants_id, declines_id], "title": "Dock 4 is free",
                "body": "The truck left", "priority": "high" }),
    )
    .await;
    pump(&t).await;
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();

    let seen = gateway.seen();
    let to: Vec<&str> = seen.iter().filter_map(|(_, b)| b["to"].as_str()).collect();
    assert!(to.contains(&"device-token-0001"), "{seen:?}");
    assert!(!to.contains(&"device-token-0002"), "{seen:?}");
    let sent = seen
        .iter()
        .find(|(_, b)| b["to"] == "device-token-0001")
        .unwrap();
    assert_eq!(sent.0.as_deref(), Some("Bearer gateway-key"));
    assert_eq!(sent.1["title"], "Dock 4 is free");
    assert_eq!(sent.1["platform"], "android");
    assert_eq!(sent.1["priority"], "high");
    let delivered: Vec<(String, String)> = sqlx::query_as(
        "SELECT user_id::text, status FROM notification_delivery WHERE channel = 'push'",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(delivered, vec![(wants_id.clone(), "sent".to_owned())]);

    // The device the gateway called gone is turned off.
    let devices = ok(&t, &wants, "push_device.list", json!({})).await;
    let gone = devices["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["platform"] == "ios")
        .unwrap()
        .clone();
    assert!(gone["disabled_at"].is_string(), "{devices}");
    // The token is sealed in the database.
    assert_eq!(
        t.count(
            "SELECT count(*) FROM notification_push_device WHERE token_sealed LIKE '%device-token%'"
        )
        .await,
        0
    );
    t.stop().await;
}

#[tokio::test]
async fn a_person_has_at_most_twenty_devices_and_digests_are_keyed() {
    let t = TestApp::start().await;
    let (user, token) = person(&t, "many@example.com").await;
    let max = erpcraft_notifications::push::MAX_DEVICES;
    let mut first = None;
    for n in 0..max + 2 {
        let device = ok(
            &t,
            &token,
            "push_device.register",
            json!({ "token": format!("device-token-{n:04}"), "platform": "web" }),
        )
        .await;
        first.get_or_insert(device["id"].clone());
    }
    let devices = ok(&t, &token, "push_device.list", json!({})).await;
    let items = devices["items"].as_array().unwrap();
    assert_eq!(items.len() as i64, max);
    // The oldest made way; the newest is there.
    assert!(!items.iter().any(|d| d["id"] == first.clone().unwrap()));
    assert!(items.iter().any(|d| d["hint"] == "…0021"));

    // The digest is under the installation's own sealed key, not a fixed
    // one: the fixed-key digest of a token is not what is stored.
    let fixed = erpcraft_kernel::route::to_hex(&erpcraft_kernel::route::hmac_sha256(
        b"notification_push_device",
        b"device-token-0021",
    ));
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM notification_push_device
             WHERE user_id = '{user}' AND token_digest = '{fixed}'"
        ))
        .await,
        0
    );
    assert_eq!(
        t.count("SELECT count(*) FROM notification_push_key").await,
        1
    );
    t.stop().await;
}
