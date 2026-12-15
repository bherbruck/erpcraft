//! Schedules: a command run on a calendar as a named user, through the
//! same executor as any command. One run per due time whatever the number
//! of servers, missed due times folded into one run, a user who may no
//! longer act skipped, and only someone who could act as that user names
//! them.

use crate::common;

use axum::http::StatusCode;
use common::TestApp;
use erpcraft_kernel::command::{self, Options, Origin};
use erpcraft_kernel::{Kernel, authz, scheduler};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

/// A service principal owned by `owner` (the administrator when `None`),
/// created by the administrator and granted `permissions` for all
/// companies. Returns its id.
async fn principal(t: &TestApp, code: &str, owner: Option<&str>, permissions: Value) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": code, "name": code, "owner_id": owner }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": format!("role for {code}"), "permissions": permissions }),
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

/// The input of a command that makes the warehouse `code`.
fn make_warehouse(company: &str, code: &str) -> Value {
    json!({ "entity": "warehouse", "data": { "company_id": company, "code": code, "name": code } })
}

/// Schedule the warehouse `code` to be made hourly as `run_as`, active.
/// Returns the schedule's id.
async fn hourly(t: &TestApp, company: &str, code: &str, run_as: &str) -> String {
    let (status, body) = t
        .command(
            &t.admin,
            "schedule.create",
            json!({ "code": format!("make.{}", code.to_lowercase()), "command": "entity.create",
                    "input": make_warehouse(company, code), "cron": "0 * * * *",
                    "run_as": run_as, "active": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["active"], true);
    assert!(body["next_run_at"].is_string(), "{body}");
    body["id"].as_str().unwrap().to_owned()
}

/// Make a schedule due `hours_ago` whole hours before this hour began.
async fn due(t: &TestApp, id: &str, hours_ago: i32) {
    sqlx::query(
        "UPDATE scheduled_command
         SET next_run_at = date_trunc('hour', now()) - make_interval(hours => $2)
         WHERE id = $1",
    )
    .bind(Uuid::parse_str(id).unwrap())
    .bind(hours_ago)
    .execute(&t.pool)
    .await
    .unwrap();
}

async fn runs(t: &TestApp, id: &str) -> Vec<Value> {
    let (status, body) = t
        .command(&t.admin, "schedule.runs", json!({ "schedule_id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["items"].as_array().unwrap().clone()
}

async fn warehouses(t: &TestApp, code: &str) -> i64 {
    t.count(&format!(
        "SELECT count(*) FROM warehouse WHERE code = '{code}'"
    ))
    .await
}

#[tokio::test]
async fn a_due_schedule_runs_as_its_user_with_the_schedule_as_origin() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let clock = principal(&t, "clock", None, json!(["warehouse:*"])).await;
    let id = hourly(&t, &c.id, "W1", &clock).await;

    // Not due yet.
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 0);
    assert_eq!(warehouses(&t, "W1").await, 0);

    due(&t, &id, 0).await;
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
    assert_eq!(warehouses(&t, "W1").await, 1);
    let (user, origin): (Uuid, String) = sqlx::query_as(
        "SELECT user_id, origin FROM audit_log WHERE command = 'entity.create'
         ORDER BY at DESC LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(user.to_string(), clock);
    assert_eq!(origin, format!("schedule:{id}"));

    let runs = runs(&t, &id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["outcome"], "ok", "{runs:?}");
    assert_eq!(runs[0]["missed"], 0);
    assert_eq!(runs[0]["code"], "make.w1");
    let (status, list) = t
        .command(&t.admin, "schedule.list", json!({ "q": "make" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 1);
    let schedule = &list["items"][0];
    assert_eq!(schedule["last_outcome"], "ok");
    assert_eq!(schedule["run_as_name"], "clock");
    // On to the next hour, and nothing more is due now.
    let ahead: bool =
        sqlx::query_scalar("SELECT next_run_at > now() FROM scheduled_command WHERE id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert!(ahead);
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 0);

    // run_now makes it due at once; the second run fails (the code is
    // taken) and says so.
    let (status, body) = t
        .command(&t.admin, "schedule.run_now", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
    let (_, list) = t.command(&t.admin, "schedule.list", json!({})).await;
    assert_eq!(list["items"][0]["last_outcome"], "error", "{list}");
    assert!(list["items"][0]["last_error"].is_string());
    t.stop().await;
}

#[tokio::test]
async fn two_servers_run_a_due_schedule_once() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let clock = principal(&t, "clock", None, json!(["warehouse:*"])).await;
    let id = hourly(&t, &c.id, "W1", &clock).await;
    due(&t, &id, 0).await;

    // A second server: its own pool on the same database.
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with((*t.pool.connect_options()).clone())
        .await
        .unwrap();
    let other: Kernel = erpcraft_server::modules(pool.clone()).build().unwrap();
    let (a, b) = tokio::join!(
        scheduler::run_due(&t.kernel, 10),
        scheduler::run_due(&other, 10)
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    assert_eq!(warehouses(&t, "W1").await, 1);
    assert_eq!(runs(&t, &id).await.len(), 1);
    pool.close().await;
    t.stop().await;
}

#[tokio::test]
async fn missed_due_times_make_one_run_that_counts_them() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let clock = principal(&t, "clock", None, json!(["warehouse:*"])).await;
    let id = hourly(&t, &c.id, "W1", &clock).await;
    // Down for three due times: two hours ago, one hour ago, this hour.
    due(&t, &id, 2).await;
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 0);
    assert_eq!(warehouses(&t, "W1").await, 1);
    let runs = runs(&t, &id).await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["outcome"], "ok", "{runs:?}");
    assert_eq!(runs[0]["missed"], 2);
    t.stop().await;
}

#[tokio::test]
async fn a_user_who_may_no_longer_act_is_skipped() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (_, owner) = t
        .user_with_rules("owner@example.com", json!(["warehouse:read"]), None)
        .await;
    let clock = principal(&t, "clock", Some(&owner), json!(["warehouse:*"])).await;
    let id = hourly(&t, &c.id, "W1", &clock).await;
    let set_active = |user: String, active: bool| {
        let pool = t.pool.clone();
        async move {
            sqlx::query("UPDATE app_user SET active = $2 WHERE id = $1")
                .bind(Uuid::parse_str(&user).unwrap())
                .bind(active)
                .execute(&pool)
                .await
                .unwrap();
        }
    };

    // The principal is inactive.
    set_active(clock.clone(), false).await;
    due(&t, &id, 1).await;
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
    // Active again, but its owner is not.
    set_active(clock.clone(), true).await;
    set_active(owner.clone(), false).await;
    due(&t, &id, 0).await;
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);

    assert_eq!(warehouses(&t, "W1").await, 0);
    let runs = runs(&t, &id).await;
    assert_eq!(runs.len(), 2);
    for run in &runs {
        assert_eq!(run["outcome"], "skipped", "{run}");
        assert!(run["error"].as_str().unwrap().contains("inactive"), "{run}");
    }
    // Skipped, still active: it runs once its user may act again.
    set_active(owner, true).await;
    due(&t, &id, 0).await;
    sqlx::query("DELETE FROM schedule_run")
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
    assert_eq!(warehouses(&t, "W1").await, 1);
    t.stop().await;
}

#[tokio::test]
async fn a_schedule_runs_only_as_someone_its_maker_could_act_as() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (manager, manager_id) = t
        .user_with_rules(
            "manager@example.com",
            json!(["schedule:manage", "warehouse:*"]),
            None,
        )
        .await;
    let admin_id: Uuid = sqlx::query_scalar("SELECT id FROM app_user WHERE email = $1")
        .bind(common::ADMIN_EMAIL)
        .fetch_one(&t.pool)
        .await
        .unwrap();
    let theirs = principal(&t, "theirs", None, json!(["warehouse:*"])).await;
    let mine = principal(&t, "mine", Some(&manager_id), json!(["warehouse:*"])).await;
    let create = |code: &str, run_as: &str| {
        json!({ "code": code, "command": "entity.create",
                "input": make_warehouse(&c.id, "W1"), "cron": "@daily",
                "time_zone": "Europe/Berlin", "run_as": run_as, "active": true })
    };

    // As the administrator, or a principal someone else owns: no.
    for run_as in [admin_id.to_string(), theirs.clone()] {
        let (status, body) = t
            .command(&manager, "schedule.create", create("as.other", &run_as))
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    // As themselves, or a principal they own: yes.
    for (code, run_as) in [("as.self", &manager_id), ("as.mine", &mine)] {
        let (status, body) = t
            .command(&manager, "schedule.create", create(code, run_as))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // An administrator names anyone; the manager may then switch it off
    // but not change what it does or when.
    let (status, body) = t
        .command(&t.admin, "schedule.create", create("as.theirs", &theirs))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let (status, body) = t
        .command(
            &manager,
            "schedule.update",
            json!({ "id": id, "cron": "*/5 * * * *" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(&manager, "schedule.run_now", json!({ "id": id }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &manager,
            "schedule.update",
            json!({ "id": id, "active": false, "description": "paused" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["active"], false);
    assert_eq!(body["next_run_at"], Value::Null);

    // What cannot be scheduled at all.
    for (command, why) in [
        ("service_principal.issue_token", "handles secrets"),
        ("schedule.delete", "schedule commands"),
        ("no.such_command", "must be a command"),
    ] {
        let mut input = create("bad", &manager_id);
        input["command"] = json!(command);
        let (status, body) = t.command(&manager, "schedule.create", input).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains(why), "{command}: {body}");
    }
    for (field, value) in [
        ("cron", json!("every day")),
        ("time_zone", json!("Mars/Olympus")),
        ("code", json!("Bad Code")),
    ] {
        let mut input = create("bad", &manager_id);
        input[field] = value;
        let (status, body) = t.command(&manager, "schedule.create", input).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {body}");
    }
    // Active needs a user to run as.
    let mut input = create("no.user", &manager_id);
    input["run_as"] = Value::Null;
    let (status, body) = t.command(&manager, "schedule.create", input).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Without schedule:manage, nothing.
    let other = t
        .user_with_role("other@example.com", &["warehouse:*"], &c.id)
        .await;
    let (status, body) = t.command(&other, "schedule.list", json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_run_a_policy_sends_to_approval_is_recorded_as_waiting() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let clock = principal(&t, "clock", None, json!(["warehouse:*"])).await;
    let (status, body) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": null, "point": "service.command", "effect": "approve",
                    "priority": 1,
                    "condition": "actor.code == 'clock' && facts.action == 'create'",
                    "approver_permission": "warehouse:approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = hourly(&t, &c.id, "W1", &clock).await;
    due(&t, &id, 0).await;
    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
    assert_eq!(warehouses(&t, "W1").await, 0);
    let runs = runs(&t, &id).await;
    assert_eq!(runs[0]["outcome"], "approval", "{runs:?}");
    let request = runs[0]["audit_note"]["approval_request_id"]
        .as_str()
        .expect("the run names the approval request");
    let (command, status): (String, String) =
        sqlx::query_as("SELECT command, status FROM approval_request WHERE id = $1")
            .bind(Uuid::parse_str(request).unwrap())
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(
        (command.as_str(), status.as_str()),
        ("entity.create", "pending")
    );
    t.stop().await;
}

#[tokio::test]
async fn a_run_whose_command_committed_before_a_crash_is_replayed_not_repeated() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let clock = principal(&t, "clock", None, json!(["warehouse:*"])).await;
    let id = hourly(&t, &c.id, "W1", &clock).await;
    due(&t, &id, 0).await;
    let (schedule_id, due_at): (Uuid, erpcraft_kernel::DateTime<erpcraft_kernel::Utc>) =
        sqlx::query_as("SELECT id, next_run_at FROM scheduled_command WHERE id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&t.pool)
            .await
            .unwrap();

    // The command ran and committed under the run's key; the server died
    // before the schedule recorded the run.
    let actor = authz::load_actor(&t.pool, Uuid::parse_str(&clock).unwrap(), None)
        .await
        .unwrap();
    command::execute_with(
        &t.kernel,
        &actor,
        "entity.create",
        make_warehouse(&c.id, "W1"),
        Options {
            idempotency_key: Some(scheduler::idempotency_key(schedule_id, due_at)),
            origin: Origin::Schedule { id: schedule_id },
            ..Options::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(warehouses(&t, "W1").await, 1);

    assert_eq!(scheduler::run_due(&t.kernel, 10).await.unwrap(), 1);
    assert_eq!(warehouses(&t, "W1").await, 1);
    let runs = runs(&t, &id).await;
    assert_eq!(runs[0]["outcome"], "ok", "{runs:?}");
    assert_eq!(runs[0]["audit_note"]["replayed"], true);
    t.stop().await;
}

#[tokio::test]
async fn module_defaults_are_installed_inactive_until_a_person_picks_a_user() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (status, defaults) = t.command(&t.admin, "schedule.defaults", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{defaults}");
    let codes: Vec<&str> = defaults
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["code"].as_str().unwrap())
        .collect();
    assert!(codes.contains(&"recurring_invoice.daily"), "{defaults}");
    assert!(codes.contains(&"planning.nightly"), "{defaults}");
    // Both are per company: nothing is installed for the installation.
    assert_eq!(
        scheduler::install_module_defaults(&t.kernel).await.unwrap(),
        0
    );

    let (status, body) = t
        .command(
            &t.admin,
            "schedule.install_default",
            json!({ "default": "recurring_invoice.daily" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "schedule.install_default",
            json!({ "default": "recurring_invoice.daily", "company_id": c.id, "active": true }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "schedule.install_default",
            json!({ "default": "recurring_invoice.daily", "company_id": c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["code"], "recurring_invoice.daily.acme");
    assert_eq!(body["module"], "recurring");
    assert_eq!(body["active"], false);
    assert_eq!(body["run_as"], Value::Null);
    assert_eq!(body["input"]["company_id"], json!(c.id));
    let (_, defaults) = t
        .command(
            &t.admin,
            "schedule.defaults",
            json!({ "module": "recurring" }),
        )
        .await;
    assert_eq!(
        defaults[0]["installed"],
        json!(["recurring_invoice.daily.acme"])
    );

    // A run older than the retention is cleaned up.
    let id = Uuid::parse_str(body["id"].as_str().unwrap()).unwrap();
    sqlx::query(
        "INSERT INTO schedule_run (id, schedule_id, scheduled_for, started_at, outcome)
         VALUES (gen_random_uuid(), $1, now() - interval '100 days',
                 now() - interval '100 days', 'ok')",
    )
    .bind(id)
    .execute(&t.pool)
    .await
    .unwrap();
    let cleaned = erpcraft_kernel::maintenance::clean(
        &t.kernel,
        erpcraft_kernel::maintenance::Retention::default(),
    )
    .await
    .unwrap();
    assert_eq!(cleaned.schedule_runs, 1);
    t.stop().await;
}
