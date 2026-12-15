//! Every command is on record with where it came from: the HTTP API, MCP,
//! or an approval that ran it later. An approved run goes through the same
//! handler path as any command, so its handler sees where it came from.

use crate::common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, Error, Module, PolicyPoint, Result, async_trait, command,
};
use serde_json::{Value, json};
use uuid::Uuid;

const POINT: &str = "probe.run";

struct Probe;

impl Module for Probe {
    fn name(&self) -> &'static str {
        "probe"
    }

    fn policies(&self) -> Vec<PolicyPoint> {
        vec![PolicyPoint::new(POINT, "Asked when the probe runs.")]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(Run)]
    }
}

struct Run;

#[async_trait]
impl Command for Run {
    /// `{"company_id": ..., "fail": bool}`.
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("probe.run", "Say where the command came from.")
    }

    /// Returns the origin the handler was given.
    async fn run(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        if input["fail"] == true {
            return Err(Error::validation("asked to fail"));
        }
        let company: Uuid = input["company_id"]
            .as_str()
            .unwrap_or_default()
            .parse()
            .unwrap();
        ctx.decide(POINT, company, json!({})).await?;
        Ok(json!({ "origin": ctx.origin().to_string() }))
    }
}

/// The origins of `probe.run` in the audit log, oldest first, with their
/// outcome and error code.
async fn audited(t: &TestApp) -> Vec<(Option<String>, String, Option<String>)> {
    sqlx::query_as(
        "SELECT origin, outcome, error_code FROM audit_log WHERE command = 'probe.run'
         ORDER BY id",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap()
}

fn row(
    origin: &str,
    outcome: &str,
    code: Option<&str>,
) -> (Option<String>, String, Option<String>) {
    (Some(origin.into()), outcome.into(), code.map(Into::into))
}

#[tokio::test]
async fn the_audit_log_says_where_each_command_came_from() {
    let t = TestApp::start_with(|builder| builder.module(Probe)).await;
    let c = t.company("ACME", "USD").await;

    // Over HTTP.
    let (status, body) = t
        .command(&t.admin, "probe.run", json!({ "company_id": c.id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["origin"], "api");

    // Over MCP.
    let called = t
        .tool(&t.admin, "probe_run", json!({ "company_id": c.id }))
        .await;
    assert_eq!(called["isError"], false, "{called}");
    assert_eq!(called["structuredContent"]["origin"], "mcp", "{called}");

    // A failure, over each.
    let (status, body) = t
        .command(
            &t.admin,
            "probe.run",
            json!({ "company_id": c.id, "fail": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let called = t
        .tool(
            &t.admin,
            "probe_run",
            json!({ "company_id": c.id, "fail": true }),
        )
        .await;
    assert_eq!(called["isError"], true, "{called}");

    assert_eq!(
        audited(&t).await,
        vec![
            row("api", "ok", None),
            row("mcp", "ok", None),
            row("api", "error", Some("validation")),
            row("mcp", "error", Some("validation")),
        ]
    );
    t.stop().await;
}

#[tokio::test]
async fn an_approved_run_is_on_record_as_an_approval_and_its_handler_knows() {
    let t = TestApp::start_with(|builder| builder.module(Probe)).await;
    let c = t.company("ACME", "USD").await;
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": c.id, "point": POINT, "effect": "approve", "priority": 1,
                    "condition": null, "approver_permission": "probe:approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let approver = t
        .user_with_role("approver@example.com", &["probe:approve"], &c.id)
        .await;

    // Asked over MCP: kept for approval, on record as from MCP.
    let called = t
        .tool(&t.admin, "probe_run", json!({ "company_id": c.id }))
        .await;
    let pending = &called["structuredContent"];
    assert_eq!(pending["status"], "pending_approval", "{called}");
    let request_id = pending["approval_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let (status, done) = t
        .command(&approver, "approval.approve", json!({ "id": request_id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["status"], "executed", "{done}");
    // The handler ran through the one handler path, which gave it the
    // approval's origin.
    assert_eq!(done["result"]["origin"], "approval", "{done}");

    assert_eq!(
        audited(&t).await,
        vec![
            row("mcp", "error", Some("pending_approval")),
            row("approval", "ok", None),
        ]
    );
    // The approval itself was asked for over HTTP.
    let approved: Option<String> =
        sqlx::query_scalar("SELECT origin FROM audit_log WHERE command = 'approval.approve'")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(approved.as_deref(), Some("api"));
    t.stop().await;
}

#[tokio::test]
async fn audit_rows_from_before_the_origin_keep_none() {
    let u = common::upgrade::Upgrade::at(&[("kernel", 14)]).await;
    u.sql(
        "INSERT INTO app_user (id, email, name)
             VALUES ('00000000-0000-0000-0000-0000000000e1', 'old@example.com', 'Old');
         INSERT INTO audit_log (id, user_id, command, input)
             VALUES ('00000000-0000-0000-0000-0000000000f1',
                     '00000000-0000-0000-0000-0000000000e1', 'old.command', '{}');",
    )
    .await;
    u.upgrade().await.unwrap();
    assert_eq!(
        u.count("SELECT count(*) FROM audit_log WHERE origin IS NULL")
            .await,
        1
    );
    assert_eq!(
        u.count("SELECT count(*) FROM audit_log WHERE origin IS NOT NULL")
            .await,
        0
    );
    u.stop().await;
}
