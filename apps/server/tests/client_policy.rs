//! A client policy's limits on how a service principal calls: how often,
//! how many requests at once, and from where. Held over HTTP and MCP
//! alike, before a command runs.

use crate::common;

use std::net::SocketAddr;

use axum::http::StatusCode;
use common::TestApp;
use serde_json::{Value, json};

/// A service principal that may read warehouses, under `policy`, and its
/// token.
async fn client(t: &TestApp, code: &str, policy: Value) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": code, "name": code }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": format!("role {code}"), "permissions": ["warehouse:*"] }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": id, "role_id": role, "company_id": null }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut policy = policy;
    policy["user_id"] = json!(id);
    let (status, body) = t
        .command(&t.admin, "service_principal.set_policy", policy)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": id, "name": "t", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["token"].as_str().unwrap().to_owned()
}

fn at(address: &str) -> Option<SocketAddr> {
    Some(format!("{address}:40000").parse().unwrap())
}

const LIST: &str = "/api/entities/warehouse";

#[tokio::test]
async fn the_rate_is_held_with_a_time_to_retry() {
    let t = TestApp::start().await;
    let token = client(&t, "rate", json!({ "requests_per_minute": 2, "burst": 2 })).await;
    for _ in 0..2 {
        let (status, _, body) = t
            .send_from(None, "GET", LIST, Some(&token), None, &[])
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, headers, body) = t
        .send_from(None, "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    let retry: u64 = headers["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=30).contains(&retry), "{retry}");
    assert_eq!(body["error"]["code"], "too_many_requests");
    // MCP counts against the same rate.
    let (status, headers, body) = t
        .send_from(
            None,
            "POST",
            "/mcp",
            Some(&token),
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(headers.contains_key("retry-after"));
    // Nobody else is held by it.
    let (status, _) = t.get(&t.admin, LIST).await;
    assert_eq!(status, StatusCode::OK);
    t.stop().await;
}

#[tokio::test]
async fn requests_in_flight_are_held() {
    let t = TestApp::start().await;
    let token = client(&t, "busy", json!({ "max_concurrent": 1 })).await;
    let actor = t.kernel.authenticate(&token).await.unwrap();
    // One request in flight, held here as a running request holds it.
    let running = t.kernel.admit(&actor, None, 1).await.unwrap();
    let (status, headers, body) = t
        .send_from(None, "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(headers["retry-after"], "1");
    drop(running);
    let (status, _, body) = t
        .send_from(None, "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // A request that ended gave its place back.
    let (status, _, body) = t
        .send_from(None, "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_client_calls_only_from_its_networks() {
    let t = TestApp::start().await;
    let token = client(
        &t,
        "net",
        json!({ "allowed_cidrs": ["10.0.0.0/8", "2001:db8::/32"] }),
    )
    .await;
    let (status, _, body) = t
        .send_from(at("10.1.2.3"), "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = t
        .send_from(at("[2001:db8::7]"), "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, body) = t
        .send_from(at("192.0.2.1"), "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // A peer the server was not told of is refused: fail closed.
    let (status, _, body) = t
        .send_from(None, "GET", LIST, Some(&token), None, &[])
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Over MCP too.
    let (status, _, body) = t
        .send_from(
            at("192.0.2.1"),
            "POST",
            "/mcp",
            Some(&token),
            Some(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // The header is not believed from a peer that is not a trusted proxy.
    let (status, _, body) = t
        .send_from(
            at("192.0.2.1"),
            "GET",
            LIST,
            Some(&token),
            None,
            &[("x-forwarded-for", "10.1.2.3")],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Refusals are recorded, once a minute per client.
    assert_eq!(
        t.count(
            "SELECT count(*) FROM auth_event WHERE kind = 'client_refused' AND outcome = 'refused'"
        )
        .await,
        1
    );
    let (status, events) = t
        .command(&t.admin, "auth.events", json!({ "kind": "client_refused" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{events}");
    let reason = events["items"][0]["reason"].as_str().unwrap();
    assert!(reason.contains("192.0.2.1"), "{reason}");
    // A person without a policy is held by none of it.
    let (status, _, _) = t
        .send_from(None, "GET", LIST, Some(&t.admin), None, &[])
        .await;
    assert_eq!(status, StatusCode::OK);
    t.stop().await;
}

#[tokio::test]
async fn forwarded_addresses_are_believed_only_from_trusted_proxies() {
    let t = TestApp::start_with(|builder| {
        builder.trusted_proxies(
            erpcraft_kernel::authz::parse_trusted_proxies("127.0.0.1, 172.16.0.0/12").unwrap(),
        )
    })
    .await;
    let token = client(&t, "proxied", json!({ "allowed_cidrs": ["10.0.0.0/8"] })).await;
    let send = |peer: &'static str, forwarded: &'static str| {
        let token = token.clone();
        let t = &t;
        async move {
            let headers: Vec<(&str, &str)> = if forwarded.is_empty() {
                vec![]
            } else {
                vec![("x-forwarded-for", forwarded)]
            };
            t.send_from(at(peer), "GET", LIST, Some(&token), None, &headers)
                .await
                .0
        }
    };
    // Through the proxy, the client's address.
    assert_eq!(send("127.0.0.1", "10.1.2.3").await, StatusCode::OK);
    // The right-most address no trusted proxy added: what a client puts
    // first in the header is not believed.
    assert_eq!(
        send("127.0.0.1", "10.1.2.3, 192.0.2.1").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send("127.0.0.1", "192.0.2.1, 10.1.2.3, 172.16.0.5").await,
        StatusCode::OK
    );
    // The proxy's own address, with no header.
    assert_eq!(send("127.0.0.1", "").await, StatusCode::FORBIDDEN);
    // An unreadable header: the address is not known.
    assert_eq!(
        send("127.0.0.1", "not an address").await,
        StatusCode::FORBIDDEN
    );
    t.stop().await;
}
