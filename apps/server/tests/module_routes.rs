//! Module HTTP routes under `/ext/<module>`: a bearer route through the
//! gate, a signed callback that runs as a bound service principal, a
//! public route held to a rate, body limits, and a module turned off for
//! a company. A timestamped signature is refused stale or replayed; a
//! secret is one binding's; a request may name its binding; a binding of
//! one who may no longer manage it verifies nothing; signature routes are
//! held to a rate per address; overlapping paths are refused.

use crate::common;

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::async_trait;
use erpcraft_kernel::route::{
    self, HmacSha256, Method, RouteCall, RouteHandler, RouteResponse, RouteSpec, hmac_sha256,
    to_hex,
};
use erpcraft_kernel::{Module, Result};
use serde_json::{Value, json};

/// A silo-zone module with one route of each kind.
struct Probe;

impl Module for Probe {
    fn name(&self) -> &'static str {
        "probe"
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    fn routes(&self) -> Vec<RouteSpec> {
        vec![
            RouteSpec::new(
                "whoami",
                Method::Get,
                "/whoami",
                "Who the caller is.",
                WhoAmI,
            ),
            RouteSpec::new(
                "paid",
                Method::Post,
                "/paid/{reference}",
                "A provider's signed callback: makes the currency it names.",
                Paid,
            )
            .signed(HmacSha256::new("X-Signature").prefixed("sha256=")),
            RouteSpec::new(
                "stamped",
                Method::Post,
                "/stamped/{reference}",
                "A provider's callback signed with the time: makes the currency it names.",
                Paid,
            )
            .signed(
                HmacSha256::new("X-Signature")
                    .prefixed("sha256=")
                    .timestamped("X-Timestamp", std::time::Duration::from_secs(300)),
            ),
            RouteSpec::new("ping", Method::Get, "/ping", "Whether it is up.", Ping).public(2),
            RouteSpec::new("small", Method::Post, "/small", "Takes little.", Ping).max_body(16),
        ]
    }
}

struct WhoAmI;

#[async_trait]
impl RouteHandler for WhoAmI {
    async fn handle(&self, call: RouteCall) -> Result<RouteResponse> {
        Ok(RouteResponse::json(
            &json!({ "email": call.actor()?.email }),
        ))
    }
}

struct Paid;

#[async_trait]
impl RouteHandler for Paid {
    async fn handle(&self, call: RouteCall) -> Result<RouteResponse> {
        let body = call.request.json()?;
        let outcome = call
            .run(
                "entity.create",
                json!({ "entity": "currency", "data": {
                    "code": body["code"], "name": call.request.params["reference"], "decimals": 2,
                }}),
            )
            .await?;
        Ok(RouteResponse::json(&json!({
            "created": outcome.output["code"],
            "company_id": call.company_id(),
        })))
    }
}

struct Ping;

#[async_trait]
impl RouteHandler for Ping {
    async fn handle(&self, call: RouteCall) -> Result<RouteResponse> {
        // A public route has no one to run a command as.
        assert!(call.actor().is_err() || call.request.path == "/small");
        Ok(RouteResponse::text(200, "pong"))
    }
}

/// A service principal that may create currencies, and its id.
async fn principal(t: &TestApp) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": "provider", "name": "Provider" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": "callbacks", "permissions": ["currency:create", "currency:read"] }),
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
    id
}

async fn signed(t: &TestApp, secret: &str, path: &str, body: &Value) -> (StatusCode, Value) {
    let signature = format!(
        "sha256={}",
        to_hex(&hmac_sha256(secret.as_bytes(), body.to_string().as_bytes()))
    );
    t.send(
        "POST",
        path,
        None,
        Some(body.clone()),
        &[("x-signature", &signature)],
    )
    .await
}

#[tokio::test]
async fn routes_are_described_and_answer_by_their_auth() {
    let t = TestApp::start_with(|b| b.module(Probe)).await;
    let (status, meta) = t.get(&t.admin, "/api/meta?module=probe").await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    let routes = meta["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 5);
    let paid = routes.iter().find(|r| r["name"] == "paid").unwrap();
    assert_eq!(paid["path"], "/ext/probe/paid/{reference}");
    assert_eq!(paid["method"], "POST");
    assert_eq!(paid["auth"], "signature");
    assert!(paid["signature"].as_str().unwrap().contains("x-signature"));
    let ping = routes.iter().find(|r| r["name"] == "ping").unwrap();
    assert_eq!(ping["auth"], "public");
    assert_eq!(ping["per_minute"], 2);

    // Bearer: a token, or nothing.
    let (status, _) = t.send("GET", "/ext/probe/whoami", None, None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = t.get(&t.admin, "/ext/probe/whoami").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["email"].as_str().unwrap().contains('@'));

    // Public: held to its rate per address.
    for _ in 0..2 {
        let (status, body) = t.send("GET", "/ext/probe/ping", None, None, &[]).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, "pong");
    }
    let (status, _) = t.send("GET", "/ext/probe/ping", None, None, &[]).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // Unknown routes and methods.
    let (status, _) = t.get(&t.admin, "/ext/probe/nothing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t.get(&t.admin, "/ext/nomodule/whoami").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t.post(&t.admin, "/ext/probe/whoami", json!({})).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    // A body over the route's limit is refused before the handler.
    let (status, _) = t
        .post(
            &t.admin,
            "/ext/probe/small",
            json!({ "a": "more than sixteen bytes" }),
        )
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = t.post(&t.admin, "/ext/probe/small", json!({})).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_signed_callback_runs_as_the_bound_principal_through_the_executor() {
    let t = TestApp::start_with(|b| b.module(Probe)).await;
    let c = t.company("ACME", "USD").await;
    let run_as = principal(&t).await;
    let body = json!({ "code": "XAA" });

    // Nothing bound: nothing verifies.
    let (status, _) = signed(&t, "x".repeat(32).as_str(), "/ext/probe/paid/r1", &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Only signature routes are bound, to a service principal.
    let (status, error) = t
        .command(
            &t.admin,
            "module_route.bind",
            json!({ "module": "probe", "route": "whoami", "company_id": c.id, "run_as": run_as }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    let admin_id = t.kernel.authenticate(&t.admin).await.unwrap().user_id;
    let (status, error) = t
        .command(
            &t.admin,
            "module_route.bind",
            json!({ "module": "probe", "route": "paid", "company_id": c.id, "run_as": admin_id }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    let (status, bound) = t
        .command(
            &t.admin,
            "module_route.bind",
            json!({ "module": "probe", "route": "paid", "company_id": c.id, "run_as": run_as }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    let secret = bound["secret"].as_str().unwrap().to_owned();
    assert!(secret.len() >= 24);
    // The secret is never shown again, nor kept in the audit log.
    let (_, listed) = t.command(&t.admin, "module_route.list", json!({})).await;
    assert_eq!(listed["bindings"].as_array().unwrap().len(), 1);
    assert!(!listed.to_string().contains(&secret));
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM audit_log WHERE input::text LIKE '%{secret}%'"
        ))
        .await,
        0
    );

    // Signed with the secret: runs as the principal, origin ext:probe.
    let (status, answer) = signed(&t, &secret, "/ext/probe/paid/r1", &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["created"], "XAA");
    assert_eq!(answer["company_id"], json!(c.id));
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM audit_log WHERE origin = 'ext:probe' AND user_id = '{run_as}'"
        ))
        .await,
        1
    );
    // Another secret, or a changed body, does not verify.
    let (status, _) = signed(&t, &"y".repeat(32), "/ext/probe/paid/r2", &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = t
        .send(
            "POST",
            "/ext/probe/paid/r2",
            None,
            Some(json!({ "code": "XAB" })),
            &[("x-signature", "sha256=00")],
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // The module turned off for the binding's company: no such route.
    let (status, body) = t
        .command(
            &t.admin,
            "module.disable",
            json!({ "module": "probe", "company_id": c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = signed(&t, &secret, "/ext/probe/paid/r3", &json!({ "code": "XAC" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t
        .get(&t.admin, &format!("/ext/probe/whoami?company_id={}", c.id))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    t.command(
        &t.admin,
        "module.enable",
        json!({ "module": "probe", "company_id": c.id }),
    )
    .await;

    // Unbound, the secret verifies nothing.
    let (status, body) = t
        .command(
            &t.admin,
            "module_route.unbind",
            json!({ "id": bound["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = signed(&t, &secret, "/ext/probe/paid/r4", &json!({ "code": "XAD" })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

/// Bind a route of the probe for a company, and the secret.
async fn bind(t: &TestApp, route: &str, company: &str, run_as: &str) -> (String, String) {
    let (status, bound) = t
        .command(
            &t.admin,
            "module_route.bind",
            json!({ "module": "probe", "route": route, "company_id": company, "run_as": run_as }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    (
        bound["id"].as_str().unwrap().to_owned(),
        bound["secret"].as_str().unwrap().to_owned(),
    )
}

/// A request to a timestamped route, signed at `at` seconds since 1970.
async fn stamped(
    t: &TestApp,
    secret: &str,
    at: i64,
    uri: &str,
    signed_uri: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let message = format!("{at}.POST.{signed_uri}.{body}");
    let signature = format!(
        "sha256={}",
        to_hex(&hmac_sha256(secret.as_bytes(), message.as_bytes()))
    );
    t.send(
        "POST",
        uri,
        None,
        Some(body.clone()),
        &[
            ("x-signature", &signature),
            ("x-timestamp", &at.to_string()),
        ],
    )
    .await
}

#[tokio::test]
async fn a_timestamped_request_is_refused_stale_or_a_second_time() {
    let t = TestApp::start_with(|b| b.module(Probe)).await;
    let c = t.company("ACME", "USD").await;
    let run_as = principal(&t).await;
    let (binding, secret) = bind(&t, "stamped", &c.id, &run_as).await;
    let (_, meta) = t.get(&t.admin, "/api/meta?module=probe").await;
    let described = meta["routes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "stamped")
        .unwrap()["signature"]
        .to_string();
    assert!(described.contains("x-timestamp"), "{described}");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let uri = "/ext/probe/stamped/r1?note=a";
    let body = json!({ "code": "XTA" });
    let (status, answer) = stamped(&t, &secret, now, uri, uri, &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["created"], "XTA");

    // The same request again is a replay.
    let (status, answer) = stamped(&t, &secret, now, uri, uri, &body).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    // The signature covers the path's parameters and the query.
    let (status, _) = stamped(&t, &secret, now, "/ext/probe/stamped/r2?note=a", uri, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = stamped(&t, &secret, now, "/ext/probe/stamped/r1?note=b", uri, &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Older, or later, than the tolerance (300 s), with margin for a slow run.
    for at in [now - 400, now + 400] {
        let (status, _) = stamped(&t, &secret, at, uri, uri, &json!({ "code": "XTB" })).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    // The body alone does not verify on this route.
    let (status, _) = signed(
        &t,
        &secret,
        "/ext/probe/stamped/r3",
        &json!({ "code": "XTC" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Signed afresh, a new request is taken.
    let (status, answer) = stamped(&t, &secret, now + 1, uri, uri, &json!({ "code": "XTD" })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    // The nonces are kept for twice the tolerance, then forgotten.
    let kept = format!("SELECT count(*) FROM module_route_nonce WHERE binding_id = '{binding}'");
    assert_eq!(t.count(&kept).await, 2);
    assert_eq!(route::purge_nonces(&t.kernel).await.unwrap(), 0);
    sqlx::query(
        "UPDATE module_route_nonce SET seen_at = now() - interval '11 minutes'
         WHERE binding_id = $1::uuid",
    )
    .bind(&binding)
    .execute(&t.pool)
    .await
    .unwrap();
    assert_eq!(route::purge_nonces(&t.kernel).await.unwrap(), 2);
    assert_eq!(t.count(&kept).await, 0);
}

#[tokio::test]
async fn a_secret_is_one_bindings_and_a_request_may_name_its_binding() {
    let t = TestApp::start_with(|b| b.module(Probe)).await;
    let c = t.company("ACME", "USD").await;
    let d = t.company("OTHER", "USD").await;
    let run_as = principal(&t).await;
    let (in_c, secret) = bind(&t, "paid", &c.id, &run_as).await;

    // Another binding of the route may not take the same secret.
    let (status, error) = t
        .command(
            &t.admin,
            "module_route.bind",
            json!({ "module": "probe", "route": "paid", "company_id": d.id, "run_as": run_as,
                    "secret": secret }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
    assert_eq!(error["error"]["field"], "secret");
    let (_, other) = bind(&t, "paid", &d.id, &run_as).await;

    // Named by company: only that company's binding is tried.
    let body = json!({ "code": "XNA" });
    let (status, _) = signed(
        &t,
        &other,
        &format!("/ext/probe/paid/r1?company_id={}", c.id),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, answer) = signed(
        &t,
        &other,
        &format!("/ext/probe/paid/r1?company_id={}", d.id),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["company_id"], json!(d.id));
    // Named by binding.
    let body = json!({ "code": "XNB" });
    let (status, _) = signed(
        &t,
        &other,
        &format!("/ext/probe/paid/r2?binding_id={in_c}"),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, answer) = signed(
        &t,
        &secret,
        &format!("/ext/probe/paid/r2?binding_id={in_c}"),
        &body,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["company_id"], json!(c.id));
    // Something that is not an id names nothing.
    let (status, _) = signed(&t, &secret, "/ext/probe/paid/r3?binding_id=x", &body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_binding_verifies_only_while_its_maker_may_manage_it() {
    let t = TestApp::start_with(|b| b.module(Probe)).await;
    let c = t.company("ACME", "USD").await;
    let run_as = principal(&t).await;
    let (binding, secret) = bind(&t, "paid", &c.id, &run_as).await;
    let (status, answer) =
        signed(&t, &secret, "/ext/probe/paid/r1", &json!({ "code": "XMA" })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");

    // Made, as it were, by someone without module_route:manage.
    let (_, clerk) = t
        .user_with_rules("clerk@example.com", json!(["currency:read"]), Some(&c.id))
        .await;
    sqlx::query("UPDATE module_route_binding SET created_by = $1::uuid WHERE id = $2::uuid")
        .bind(&clerk)
        .bind(&binding)
        .execute(&t.pool)
        .await
        .unwrap();
    let (status, _) = signed(&t, &secret, "/ext/probe/paid/r2", &json!({ "code": "XMB" })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Made by a manager who is no longer active.
    let (_, manager) = t
        .user_with_rules(
            "manager@example.com",
            json!(["module_route:manage"]),
            Some(&c.id),
        )
        .await;
    sqlx::query("UPDATE module_route_binding SET created_by = $1::uuid WHERE id = $2::uuid")
        .bind(&manager)
        .bind(&binding)
        .execute(&t.pool)
        .await
        .unwrap();
    let (status, answer) =
        signed(&t, &secret, "/ext/probe/paid/r3", &json!({ "code": "XMC" })).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    sqlx::query("UPDATE app_user SET active = false WHERE id = $1::uuid")
        .bind(&manager)
        .execute(&t.pool)
        .await
        .unwrap();
    let (status, _) = signed(&t, &secret, "/ext/probe/paid/r4", &json!({ "code": "XMD" })).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_signature_route_is_held_to_a_rate_per_address_before_verifying() {
    let t = TestApp::start_with(|b| b.module(Probe)).await;
    let body = json!({ "code": "XRA" });
    // The bucket refills as the test runs, so the refusal comes at the
    // capacity or a little after it.
    let mut limited = None;
    for n in 0..2 * route::SIGNED_PER_MINUTE {
        let (status, _) = signed(&t, &"z".repeat(32), "/ext/probe/paid/r1", &body).await;
        if status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(n);
            break;
        }
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let limited = limited.expect("no request was held to the rate");
    assert!(limited >= route::SIGNED_PER_MINUTE, "{limited}");
}

#[tokio::test]
async fn routes_one_request_could_match_are_refused() {
    struct Overlapping(&'static str);

    impl Module for Overlapping {
        fn name(&self) -> &'static str {
            "overlapping"
        }

        fn routes(&self) -> Vec<RouteSpec> {
            vec![
                RouteSpec::new("by_id", Method::Post, "/a/{x}", "One.", Ping),
                RouteSpec::new("other", Method::Post, self.0, "Two.", Ping),
            ]
        }
    }

    for path in ["/a/{y}", "/a/fixed"] {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let error = erpcraft_server::modules(pool)
            .module(Overlapping(path))
            .build()
            .err()
            .expect("the registry took two routes one request could match");
        assert!(error.to_string().contains("also matches"), "{error}");
    }
}
