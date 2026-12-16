//! Tasks (#13): work for a person. A failure reaches a lead through a
//! wire, escalates while nobody claims it, and is claimed and completed on
//! a shared device with a photo; tasks close themselves when the work
//! happens; checklists, repeats, requirements, one list, and an agent
//! asking a person. Nobody sees a task about a record they may not read.

use crate::common;

use axum::http::StatusCode;
use common::{TestApp, id};
use erpcraft_kernel::outbox;
use serde_json::{Value, json};

const HEADER: &str = "erpcraft-acting-person";

async fn deliver(t: &TestApp) {
    for _ in 0..20 {
        if outbox::deliver_batch(&t.kernel, 100).await.unwrap().total() == 0 {
            return;
        }
    }
}

/// A role with these permissions, held by a new user in the company.
/// Returns the user's token, id and the role.
async fn person(
    t: &TestApp,
    email: &str,
    permissions: Value,
    company: &str,
) -> (String, String, String) {
    let (status, user) = t
        .command(
            &t.admin,
            "user.create",
            json!({ "email": email, "name": "Someone", "password": common::PASSWORD }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{user}");
    let role = t
        .create(
            "role",
            json!({ "name": format!("role of {email}"), "permissions": permissions }),
        )
        .await;
    assign(t, &id(&user), &role, company).await;
    let token = erpcraft_auth::login(&t.kernel, email, common::PASSWORD)
        .await
        .unwrap()
        .token;
    (token, id(&user), role)
}

async fn assign(t: &TestApp, user: &str, role: &str, company: &str) {
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": user, "role_id": role, "company_id": company }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn warehouse(t: &TestApp, company: &str, code: &str) -> String {
    t.create(
        "warehouse",
        json!({ "company_id": company, "code": code, "name": code }),
    )
    .await
}

async fn ok(t: &TestApp, token: &str, command: &str, input: Value) -> Value {
    let (status, body) = t.command(token, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn sql(t: &TestApp, statement: &str) {
    sqlx::query(statement).execute(&t.pool).await.unwrap();
}

/// A service principal with these permissions in the company; its token
/// and id.
async fn service(t: &TestApp, code: &str, permissions: Value, company: &str) -> (String, String) {
    let body = ok(
        t,
        &t.admin,
        "service_principal.create",
        json!({ "code": code, "name": code }),
    )
    .await;
    let user = id(&body);
    let role = t
        .create(
            "role",
            json!({ "name": format!("service {code}"), "permissions": permissions }),
        )
        .await;
    assign(t, &user, &role, company).await;
    let body = ok(
        t,
        &t.admin,
        "service_principal.issue_token",
        json!({ "user_id": user, "name": "key", "expires_in_days": 30 }),
    )
    .await;
    (body["token"].as_str().unwrap().to_owned(), user)
}

#[tokio::test]
async fn a_failure_reaches_the_lead_escalates_and_is_done_on_a_device_with_a_photo() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    // The night lead works on the machines; the manager reads them.
    let (lead, lead_id, night_lead) = person(
        &t,
        "lead@example.com",
        json!(["warehouse:read", "warehouse:update"]),
        &c.id,
    )
    .await;
    let (_boss, boss_id, _) =
        person(&t, "boss@example.com", json!(["warehouse:read"]), &c.id).await;

    // A wire: when a machine reports a failure (here: a record is made),
    // a task goes to whoever holds the night lead role. Neither module
    // names the other.
    let (status, body) = t
        .command(
            &t.admin,
            "wire.create",
            json!({
                "code": "failure.task",
                "topic": "entity.create",
                "condition": "event.input.entity == 'warehouse'",
                "command": "task.create",
                "input": {
                    "resource": "warehouse",
                    "title": "Machine failed",
                    "assign_to": { "kind": "role", "role_id": night_lead },
                    "priority": "urgent",
                    "requires": { "kind": "photo" },
                    "escalate_after_minutes": 15,
                    "lead_id": boss_id,
                },
                "mapping": {
                    "company_id": { "from": "output.company_id" },
                    "record_id": { "from": "output.id" },
                },
                "run_as": admin_id(&t).await,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let machine = warehouse(&t, &c.id, "M1").await;
    deliver(&t).await;

    let mine = ok(&t, &lead, "task.my_list", json!({})).await;
    let items = mine["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{mine}");
    assert_eq!(items[0]["kind"], "task");
    assert_eq!(items[0]["priority"], "urgent");
    assert_eq!(items[0]["record_id"], json!(machine));
    let task = items[0]["id"].as_str().unwrap().to_owned();

    // Nobody claims it for 15 minutes: the manager is told, once.
    let escalate = json!({ "company_id": c.id });
    let ran = ok(&t, &t.admin, "task.escalate_due", escalate.clone()).await;
    assert_eq!(ran["escalated"], 0, "not yet: {ran}");
    sql(
        &t,
        &format!("UPDATE task SET opened_at = now() - interval '16 minutes' WHERE id = '{task}'"),
    )
    .await;
    let ran = ok(&t, &t.admin, "task.escalate_due", escalate.clone()).await;
    assert_eq!(ran["escalated"], 1, "{ran}");
    assert_eq!(ran["events"], 1, "{ran}");
    let told = t
        .count(&format!(
            "SELECT count(*) FROM outbox_event WHERE topic = 'tasks.escalated'
             AND payload->'payload'->>'notify_user_id' = '{boss_id}'
             AND payload->'payload'->>'level' = 'lead'
             AND payload->'payload'->>'task_id' = '{task}'"
        ))
        .await;
    assert_eq!(told, 1);
    let ran = ok(&t, &t.admin, "task.escalate_due", escalate.clone()).await;
    assert_eq!(ran["escalated"], 0, "only once: {ran}");

    // Someone claims it on a shared device, as themselves.
    let (device, _) = service(
        &t,
        "floor.tablet",
        json!(["warehouse:read", "warehouse:update"]),
        &c.id,
    )
    .await;
    let as_lead = [(HEADER, lead.as_str())];
    let (status, claimed) = t
        .send(
            "POST",
            "/api/commands/task.claim",
            Some(&device),
            Some(json!({ "id": task })),
            &as_lead,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    assert_eq!(claimed["state"], "claimed");
    assert_eq!(
        claimed["claimed_by"],
        json!(lead_id),
        "the person claims, not the device"
    );

    // Completing takes the photo.
    let (status, body) = t
        .send(
            "POST",
            "/api/commands/task.complete",
            Some(&device),
            Some(json!({ "id": task })),
            &as_lead,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "attachment_id");
    let (status, photo) = t
        .send(
            "POST",
            "/api/commands/attachment.add",
            Some(&device),
            Some(
                json!({ "resource": "warehouse", "record_id": machine, "name": "spindle.png",
                         "media_type": "image/png", "content_base64": "iVBORw0KGgo=" }),
            ),
            &as_lead,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{photo}");
    let (status, done) = t
        .send(
            "POST",
            "/api/commands/task.complete",
            Some(&device),
            Some(json!({ "id": task, "attachment_id": photo["id"] })),
            &as_lead,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["state"], "done");
    assert_eq!(done["done_by"], json!(lead_id));
    assert_eq!(done["result"]["attachment_id"], photo["id"]);

    // The history names the device and the person.
    let detail = ok(&t, &lead, "task.get", json!({ "id": task })).await;
    let kinds: Vec<&str> = detail["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["created", "escalated", "claimed", "completed"]);
    assert_eq!(detail["events"][2]["acting_user_id"], json!(lead_id));
    let mine = ok(&t, &lead, "task.my_list", json!({})).await;
    assert_eq!(mine["counts"]["tasks"], 0, "{mine}");
    t.stop().await;
}

async fn admin_id(t: &TestApp) -> String {
    sqlx::query_scalar("SELECT id::text FROM app_user WHERE email = $1")
        .bind(common::ADMIN_EMAIL)
        .fetch_one(&t.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_task_closes_itself_when_the_work_happens_whoever_does_it() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (clerk, clerk_id, _) = person(
        &t,
        "clerk@example.com",
        json!(["journal_entry:read", "task:create"]),
        &c.id,
    )
    .await;
    let draft = t.draft(&t.admin, &c, "10.00").await;
    let other = t.draft(&t.admin, &c, "20.00").await;
    let by_command = ok(
        &t,
        &clerk,
        "task.create",
        json!({ "company_id": c.id, "title": "Post the entry", "resource": "journal_entry",
                "record_id": id(&draft), "assign_to": { "kind": "user", "user_id": clerk_id },
                "close_command": "journal_entry.post" }),
    )
    .await;
    let by_state = ok(
        &t,
        &clerk,
        "task.create",
        json!({ "company_id": c.id, "title": "See it posted", "resource": "journal_entry",
                "record_id": id(&draft), "assign_to": { "kind": "user", "user_id": clerk_id },
                "close_state": "posted" }),
    )
    .await;
    // A state the record's type does not have, or a query, is refused.
    let (status, body) = t
        .command(
            &clerk,
            "task.create",
            json!({ "company_id": c.id, "title": "x", "resource": "journal_entry",
                    "record_id": id(&draft), "assign_to": { "kind": "user", "user_id": clerk_id },
                    "close_state": "approved_by_moon" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "close_state");
    let (status, body) = t
        .command(
            &clerk,
            "task.create",
            json!({ "company_id": c.id, "title": "x", "assign_to": { "kind": "user", "user_id": clerk_id },
                    "close_command": "entity.list" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Another record's posting closes nothing.
    ok(
        &t,
        &t.admin,
        "journal_entry.post",
        json!({ "id": id(&other) }),
    )
    .await;
    deliver(&t).await;
    let task = ok(&t, &clerk, "task.get", json!({ "id": id(&by_command) })).await;
    assert_eq!(task["state"], "open");

    // The administrator posts it: both tasks close, done by who did it.
    ok(
        &t,
        &t.admin,
        "journal_entry.post",
        json!({ "id": id(&draft) }),
    )
    .await;
    deliver(&t).await;
    let admin = admin_id(&t).await;
    for task in [&by_command, &by_state] {
        let task = ok(&t, &clerk, "task.get", json!({ "id": id(task) })).await;
        assert_eq!(task["state"], "done", "{task}");
        assert_eq!(task["done_by"], json!(admin));
        assert!(task["satisfied_by_event"].is_string());
    }

    // task.satisfy checks the event itself: one that does not satisfy the
    // task is refused.
    let third = ok(
        &t,
        &clerk,
        "task.create",
        json!({ "company_id": c.id, "title": "Post the other", "resource": "journal_entry",
                "record_id": id(&draft), "assign_to": { "kind": "user", "user_id": clerk_id },
                "close_command": "journal_entry.reverse" }),
    )
    .await;
    let event: String = sqlx::query_scalar(
        "SELECT id::text FROM outbox_event WHERE topic = 'journal_entry.post' LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let (status, body) = t
        .command(
            &clerk,
            "task.satisfy",
            json!({ "id": id(&third), "event_id": event }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "event_id");
    t.stop().await;
}

#[tokio::test]
async fn nobody_sees_or_is_given_a_task_about_a_record_they_cannot_read() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let machine = warehouse(&t, &c.id, "M1").await;
    let (planner, planner_id, _) = person(
        &t,
        "planner@example.com",
        json!(["warehouse:read", "task:create"]),
        &c.id,
    )
    .await;
    let (outsider, outsider_id, _) = person(
        &t,
        "outsider@example.com",
        json!(["item:read", "task:read"]),
        &c.id,
    )
    .await;

    // The outsider cannot read the machine: they cannot be given a task
    // about it.
    let (status, body) = t
        .command(
            &planner,
            "task.create",
            json!({ "company_id": c.id, "title": "Oil it", "resource": "warehouse",
                    "record_id": machine, "assign_to": { "kind": "user", "user_id": outsider_id } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "assign_to");

    // Nor can a task be made about a record its maker cannot read: the
    // same answer as a record that does not exist.
    let made = |record: String| {
        json!({ "company_id": c.id, "title": "Oil it", "resource": "warehouse",
                "record_id": record, "assign_to": { "kind": "user", "user_id": outsider_id } })
    };
    let (hidden, _) = t
        .command(&outsider, "task.create", made(machine.clone()))
        .await;
    let (missing, _) = t
        .command(
            &outsider,
            "task.create",
            made(uuid::Uuid::new_v4().to_string()),
        )
        .await;
    assert_eq!(hidden, missing);

    let task = ok(
        &t,
        &planner,
        "task.create",
        json!({ "company_id": c.id, "title": "Oil it", "resource": "warehouse",
                "record_id": machine, "assign_to": { "kind": "user", "user_id": planner_id } }),
    )
    .await;
    // The outsider reads the company's tasks, but not this one: its
    // record is hidden from them, and the task answers as missing.
    let (status, body) = t
        .command(&outsider, "task.get", json!({ "id": id(&task) }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, missing) = t
        .command(&outsider, "task.get", json!({ "id": uuid::Uuid::new_v4() }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, missing);
    let list = ok(&t, &outsider, "task.list", json!({ "company_id": c.id })).await;
    assert!(list["items"].as_array().unwrap().is_empty(), "{list}");
    let (status, _) = t
        .command(&outsider, "task.claim", json!({ "id": id(&task) }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Its maker sees it.
    let list = ok(
        &t,
        &planner,
        "task.list",
        json!({ "resource": "warehouse", "record_id": machine }),
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    t.stop().await;
}

#[tokio::test]
async fn one_person_claims_and_a_role_shares_the_work() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let machine = warehouse(&t, &c.id, "M1").await;
    let (a, a_id, crew) = person(&t, "a@example.com", json!(["warehouse:read"]), &c.id).await;
    let (b, b_id, _) = person(&t, "b@example.com", json!(["warehouse:read"]), &c.id).await;
    assign(&t, &b_id, &crew, &c.id).await;
    let (other, _, _) = person(&t, "c@example.com", json!(["warehouse:read"]), &c.id).await;

    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Check the guard", "resource": "warehouse",
                "record_id": machine, "assign_to": { "kind": "role", "role_id": crew },
                "remind_after_minutes": 5, "checklist": ["Power off", "Check the guard"] }),
    )
    .await;
    let task_id = id(&task);
    for token in [&a, &b] {
        let mine = ok(&t, token, "task.my_list", json!({})).await;
        assert_eq!(mine["counts"]["tasks"], 1, "{mine}");
    }
    // Not theirs: someone who does not hold the role.
    let (status, _) = t
        .command(&other, "task.claim", json!({ "id": task_id }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    ok(&t, &a, "task.claim", json!({ "id": task_id })).await;
    let (status, body) = t.command(&b, "task.claim", json!({ "id": task_id })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let mine = ok(&t, &b, "task.my_list", json!({})).await;
    assert_eq!(
        mine["counts"]["tasks"], 0,
        "claimed by someone else: {mine}"
    );

    // Claimed: no reminder, however long it waits.
    sql(
        &t,
        &format!("UPDATE task SET opened_at = now() - interval '1 hour' WHERE id = '{task_id}'"),
    )
    .await;
    let ran = ok(
        &t,
        &t.admin,
        "task.escalate_due",
        json!({ "company_id": c.id }),
    )
    .await;
    assert_eq!(ran["reminded"], 0, "{ran}");

    // The checklist comes first.
    let (status, body) = t
        .command(&a, "task.complete", json!({ "id": task_id }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    for position in [1, 2] {
        ok(
            &t,
            &a,
            "task.check_step",
            json!({ "id": task_id, "position": position }),
        )
        .await;
    }
    // Released, it is open again and its reminder clock starts over.
    ok(&t, &a, "task.release", json!({ "id": task_id })).await;
    let ran = ok(
        &t,
        &t.admin,
        "task.escalate_due",
        json!({ "company_id": c.id }),
    )
    .await;
    assert_eq!(ran["reminded"], 0, "{ran}");
    sql(
        &t,
        &format!("UPDATE task SET opened_at = now() - interval '6 minutes' WHERE id = '{task_id}'"),
    )
    .await;
    let ran = ok(
        &t,
        &t.admin,
        "task.escalate_due",
        json!({ "company_id": c.id }),
    )
    .await;
    assert_eq!(ran["reminded"], 1, "{ran}");
    assert_eq!(ran["events"], 2, "both holders of the role: {ran}");

    let done = ok(&t, &b, "task.complete", json!({ "id": task_id })).await;
    assert_eq!(done["state"], "done");
    assert_eq!(done["claimed_by"], json!(b_id));
    let _ = a_id;
    t.stop().await;
}

#[tokio::test]
async fn an_agent_asks_a_person_and_cannot_answer_itself() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (agent, agent_id) = service(&t, "agent.one", json!(["task:create"]), &c.id).await;
    let (human, human_id, desk) =
        person(&t, "human@example.com", json!(["task:create"]), &c.id).await;
    assign(&t, &agent_id, &desk, &c.id).await;

    let task = ok(
        &t,
        &agent,
        "task.create",
        json!({ "company_id": c.id, "title": "Is this vendor real?", "requires_person": true,
                "assign_to": { "kind": "role", "role_id": desk },
                "requires": { "kind": "form", "schema": {
                    "type": "object", "required": ["answer"], "additionalProperties": false,
                    "properties": { "answer": { "enum": ["yes", "no"] } } } } }),
    )
    .await;
    let (status, body) = t
        .command(
            &agent,
            "task.complete",
            json!({ "id": id(&task), "form": { "answer": "yes" } }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // The person answers, with a form that fits.
    let (status, body) = t
        .command(
            &human,
            "task.complete",
            json!({ "id": id(&task), "form": { "answer": "maybe" } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "form");
    let done = ok(
        &t,
        &human,
        "task.complete",
        json!({ "id": id(&task), "form": { "answer": "no" } }),
    )
    .await;
    assert_eq!(done["done_by"], json!(human_id));
    // The agent reads the answer.
    let seen = ok(&t, &agent, "task.get", json!({ "id": id(&task) })).await;
    assert_eq!(seen["result"]["form"]["answer"], "no");

    // A reading within bounds; a schema with what is not checked is refused.
    let reading = ok(
        &t,
        &agent,
        "task.create",
        json!({ "company_id": c.id, "title": "Read the gauge",
                "assign_to": { "kind": "user", "user_id": human_id },
                "requires": { "kind": "reading", "unit": "bar", "min": "0", "max": "10" } }),
    )
    .await;
    let (status, body) = t
        .command(
            &human,
            "task.complete",
            json!({ "id": id(&reading), "reading": "12.5" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let done = ok(
        &t,
        &human,
        "task.complete",
        json!({ "id": id(&reading), "reading": "7.25" }),
    )
    .await;
    assert_eq!(done["result"]["value"], "7.25");
    let (status, body) = t
        .command(
            &agent,
            "task.create",
            json!({ "company_id": c.id, "title": "x", "assign_to": { "kind": "user", "user_id": human_id },
                    "requires": { "kind": "form", "schema": { "type": "string", "pattern": "^a" } } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn a_checklist_starts_in_order_or_at_once_and_repeats() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (_, a_id, _) = person(&t, "a@example.com", json!(["task:read"]), &c.id).await;
    let (_, b_id, _) = person(&t, "b@example.com", json!(["task:read"]), &c.id).await;
    let steps = json!([
        { "title": "Set up the account", "assign_to": { "kind": "user", "user_id": a_id } },
        { "title": "Hand over the keys", "assign_to": { "kind": "user", "user_id": b_id } },
    ]);
    let ordered = ok(
        &t,
        &t.admin,
        "task_template.create",
        json!({ "company_id": c.id, "code": "onboard", "name": "New starter", "ordered": true,
                "steps": steps }),
    )
    .await;
    let run = ok(
        &t,
        &t.admin,
        "task_template.start",
        json!({ "id": id(&ordered) }),
    )
    .await;
    let tasks = run["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[0]["state"], "open");
    assert_eq!(tasks[1]["state"], "blocked");
    assert_eq!(tasks[1]["waiting_on"], tasks[0]["id"]);
    let first = tasks[0]["id"].as_str().unwrap().to_owned();
    let second = tasks[1]["id"].as_str().unwrap().to_owned();
    ok(
        &t,
        &t.admin,
        "task.cancel",
        json!({ "id": second.clone(), "reason": "no" }),
    )
    .await;
    let again = ok(
        &t,
        &t.admin,
        "task_template.start",
        json!({ "id": id(&ordered) }),
    )
    .await;
    let (one, two) = (id(&again["tasks"][0]), id(&again["tasks"][1]));
    let a = erpcraft_auth::login(&t.kernel, "a@example.com", common::PASSWORD)
        .await
        .unwrap()
        .token;
    ok(&t, &a, "task.complete", json!({ "id": one })).await;
    let next = ok(&t, &t.admin, "task.get", json!({ "id": two })).await;
    assert_eq!(next["state"], "open", "the next step opens: {next}");
    let _ = first;

    // All at once.
    let parallel = ok(
        &t,
        &t.admin,
        "task_template.create",
        json!({ "company_id": c.id, "code": "close", "name": "Month end", "steps": steps,
                "cron": "0 6 1 * *", "time_zone": "Europe/Berlin" }),
    )
    .await;
    assert!(parallel["next_run_at"].is_string());
    let run = ok(
        &t,
        &t.admin,
        "task_template.start",
        json!({ "id": id(&parallel) }),
    )
    .await;
    assert!(
        run["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["state"] == "open")
    );

    // Repeats: nothing is due until its time; then one run, and the next
    // time is set.
    let due = ok(
        &t,
        &t.admin,
        "task_template.run_due",
        json!({ "company_id": c.id }),
    )
    .await;
    assert!(due["started"].as_array().unwrap().is_empty(), "{due}");
    sql(
        &t,
        &format!(
            "UPDATE task_template SET next_run_at = now() - interval '1 day' WHERE id = '{}'",
            id(&parallel)
        ),
    )
    .await;
    let due = ok(
        &t,
        &t.admin,
        "task_template.run_due",
        json!({ "company_id": c.id }),
    )
    .await;
    assert_eq!(due["started"].as_array().unwrap().len(), 1, "{due}");
    assert_eq!(due["started"][0]["tasks"], 2);
    let template = ok(
        &t,
        &t.admin,
        "task_template.get",
        json!({ "id": id(&parallel) }),
    )
    .await;
    assert!(template["next_run_at"].as_str().unwrap() > "2026");

    // A bad cron or a step for nobody is refused.
    let (status, body) = t
        .command(
            &t.admin,
            "task_template.create",
            json!({ "company_id": c.id, "code": "bad", "name": "Bad", "steps": steps, "cron": "every day" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "cron");
    let (status, body) = t
        .command(
            &t.admin,
            "task_template.create",
            json!({ "company_id": c.id, "code": "nobody", "name": "Nobody", "steps": [{ "title": "x" }] }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // The module offers its schedules, to be installed with a user.
    let defaults = ok(&t, &t.admin, "schedule.defaults", json!({})).await;
    let text = defaults.to_string();
    assert!(
        text.contains("tasks.escalate") && text.contains("tasks.repeat"),
        "{defaults}"
    );
    t.stop().await;
}

#[tokio::test]
async fn one_list_shows_tasks_beside_approvals() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (approver, approver_id, _) = person(
        &t,
        "approver@example.com",
        json!(["journal_entry:read", "journal_entry:approve"]),
        &c.id,
    )
    .await;
    let (status, rule) = t
        .post(
            &t.admin,
            "/api/entities/policy_rule",
            json!({ "company_id": c.id, "point": "posting.date", "effect": "approve",
                    "condition": null, "approver_permission": "journal_entry:approve",
                    "message": "a second pair of eyes" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{rule}");
    let draft = t.draft(&t.admin, &c, "10.00").await;
    let (status, pending) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "File the receipts", "priority": "low",
                "assign_to": { "kind": "user", "user_id": approver_id } }),
    )
    .await;

    let mine = ok(&t, &approver, "task.my_list", json!({})).await;
    assert_eq!(mine["counts"]["tasks"], 1, "{mine}");
    assert_eq!(mine["counts"]["approvals"], 1, "{mine}");
    let items = mine["items"].as_array().unwrap();
    assert_eq!(
        items[0]["kind"], "approval",
        "the approval comes first: {mine}"
    );
    assert_eq!(items[0]["title"], "a second pair of eyes");
    assert_eq!(items[1]["kind"], "task");
    // The requester decides nothing of their own.
    let theirs = ok(&t, &t.admin, "task.my_list", json!({})).await;
    assert_eq!(theirs["counts"]["approvals"], 0, "{theirs}");
    t.stop().await;
}

#[tokio::test]
async fn tasks_and_comments_are_silo_zone_modules() {
    let t = TestApp::start().await;
    let registry = t.kernel.registry();
    for module in ["tasks", "comments"] {
        assert_eq!(
            registry.zone_of(module),
            Some(erpcraft_kernel::zone::Zone::Silo),
            "{module}"
        );
    }
    // Comments uses tasks only when present, by command name.
    assert!(registry.has_command("task.create"));
    let module = registry.module("comments").unwrap();
    let described = serde_json::to_value(module).unwrap();
    assert!(described.to_string().contains("tasks"), "{described}");
    // The events they publish are listed.
    let events: Vec<String> = registry.event_list().into_iter().map(|e| e.name).collect();
    for name in ["tasks.escalated", "comments.mentioned", "comments.replied"] {
        assert!(events.iter().any(|e| e == name), "{name}");
    }
    t.stop().await;
}

#[tokio::test]
async fn a_role_held_in_another_company_never_reaches_a_task() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("OTHER", "USD").await;
    // The crew role is held in B only.
    let (outsider, _, crew) = person(&t, "crew@example.com", json!(["task:create"]), &b.id).await;

    // A task of A for the role "in B" is refused.
    let (status, body) = t
        .command(
            &t.admin,
            "task.create",
            json!({ "company_id": a.id, "title": "Count the stock",
                    "assign_to": { "kind": "role", "role_id": crew, "company_id": b.id } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "assign_to");

    // For the role in A: its holders in B neither see nor work on it.
    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": a.id, "title": "Count the stock",
                "assign_to": { "kind": "role", "role_id": crew } }),
    )
    .await;
    assert_eq!(task["assignee_role_id"], json!(crew));
    for command in ["task.get", "task.claim", "task.complete"] {
        let (status, body) = t
            .command(&outsider, command, json!({ "id": id(&task) }))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{command}: {body}");
    }
    let mine = ok(&t, &outsider, "task.my_list", json!({})).await;
    assert_eq!(mine["counts"]["tasks"], 0, "{mine}");
    let list = ok(&t, &outsider, "task.list", json!({ "mine": true })).await;
    assert!(list["items"].as_array().unwrap().is_empty(), "{list}");

    // Reassigning to the role "in B" is refused too.
    let (status, body) = t
        .command(
            &t.admin,
            "task.reassign",
            json!({ "id": id(&task),
                    "assign_to": { "kind": "role", "role_id": crew, "company_id": b.id } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // A person given a task while they worked in A sees it no more once
    // they have no standing there.
    let (worker, worker_id, role) =
        person(&t, "worker@example.com", json!(["item:read"]), &a.id).await;
    assign(&t, &worker_id, &role, &b.id).await;
    let theirs = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": a.id, "title": "Sweep",
                "assign_to": { "kind": "user", "user_id": worker_id } }),
    )
    .await;
    ok(&t, &worker, "task.get", json!({ "id": id(&theirs) })).await;
    sql(
        &t,
        &format!(
            "DELETE FROM role_assignment WHERE user_id = '{worker_id}' AND company_id = '{}'",
            a.id
        ),
    )
    .await;
    let worker = erpcraft_auth::login(&t.kernel, "worker@example.com", common::PASSWORD)
        .await
        .unwrap()
        .token;
    for command in ["task.get", "task.claim"] {
        let (status, body) = t
            .command(&worker, command, json!({ "id": id(&theirs) }))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{command}: {body}");
    }
    let list = ok(&t, &worker, "task.list", json!({})).await;
    assert!(list["items"].as_array().unwrap().is_empty(), "{list}");
    t.stop().await;
}

#[tokio::test]
async fn only_new_work_on_the_same_record_in_the_company_closes_a_task() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    let (clerk, clerk_id, _) = person(
        &t,
        "clerk@example.com",
        json!(["journal_entry:read", "warehouse:read", "task:create"]),
        &c.id,
    )
    .await;

    // Work done before the task was made does not close it.
    let draft = t.draft(&t.admin, &c, "10.00").await;
    ok(
        &t,
        &t.admin,
        "journal_entry.post",
        json!({ "id": id(&draft) }),
    )
    .await;
    deliver(&t).await;
    let old: String = sqlx::query_scalar(
        "SELECT id::text FROM outbox_event WHERE topic = 'journal_entry.post' LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let late = ok(
        &t,
        &clerk,
        "task.create",
        json!({ "company_id": c.id, "title": "See it posted", "resource": "journal_entry",
                "record_id": id(&draft), "assign_to": { "kind": "user", "user_id": clerk_id },
                "close_state": "posted" }),
    )
    .await;
    let (status, body) = t
        .command(
            &clerk,
            "task.satisfy",
            json!({ "id": id(&late), "event_id": old }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "event_id");

    // A command on a record of another type with the same id closes
    // nothing; the same command on the task's own record does.
    let machine = warehouse(&t, &c.id, "M1").await;
    let task = ok(
        &t,
        &clerk,
        "task.create",
        json!({ "company_id": c.id, "title": "Rename it", "resource": "warehouse",
                "record_id": machine, "assign_to": { "kind": "user", "user_id": clerk_id },
                "close_command": "entity.update" }),
    )
    .await;
    let admin = admin_id(&t).await;
    let forged = uuid::Uuid::new_v4();
    sql(
        &t,
        &format!(
            "INSERT INTO outbox_event (id, topic, payload, published_at)
             VALUES ('{forged}', 'entity.update', jsonb_build_object(
                 'command', 'entity.update', 'user_id', '{admin}',
                 'input', jsonb_build_object('entity', 'item', 'id', '{machine}'),
                 'output', jsonb_build_object('id', '{machine}')), now())"
        ),
    )
    .await;
    let (status, body) = t
        .command(
            &clerk,
            "task.satisfy",
            json!({ "id": id(&task), "event_id": forged }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    ok(
        &t,
        &t.admin,
        "entity.update",
        json!({ "entity": "warehouse", "id": machine, "data": { "name": "Line 1" } }),
    )
    .await;
    deliver(&t).await;
    let done = ok(&t, &clerk, "task.get", json!({ "id": id(&task) })).await;
    assert_eq!(done["state"], "done", "{done}");

    // A task about no record closes on its command in its own company
    // only.
    let any = ok(
        &t,
        &clerk,
        "task.create",
        json!({ "company_id": c.id, "title": "Add a site",
                "assign_to": { "kind": "user", "user_id": clerk_id },
                "close_command": "entity.create" }),
    )
    .await;
    warehouse(&t, &other.id, "X1").await;
    deliver(&t).await;
    let open = ok(&t, &clerk, "task.get", json!({ "id": id(&any) })).await;
    assert_eq!(open["state"], "open", "another company's work: {open}");
    warehouse(&t, &c.id, "S1").await;
    deliver(&t).await;
    let done = ok(&t, &clerk, "task.get", json!({ "id": id(&any) })).await;
    assert_eq!(done["state"], "done", "{done}");
    t.stop().await;
}

/// Start a run of the template; its tasks' ids, in order.
async fn run(t: &TestApp, template: &Value) -> Vec<String> {
    let run = ok(
        t,
        &t.admin,
        "task_template.start",
        json!({ "id": id(template) }),
    )
    .await;
    run["tasks"].as_array().unwrap().iter().map(id).collect()
}

async fn state(t: &TestApp, task: &str) -> String {
    ok(t, &t.admin, "task.get", json!({ "id": task })).await["state"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn an_ordered_checklist_never_gets_stuck() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (a, a_id, _) = person(&t, "a@example.com", json!(["task:read"]), &c.id).await;
    let (b, b_id, _) = person(&t, "b@example.com", json!(["task:read"]), &c.id).await;
    let (cc, c_id, _) = person(&t, "c@example.com", json!(["task:read"]), &c.id).await;
    let to = |user: &str| json!({ "kind": "user", "user_id": user });
    let template = ok(
        &t,
        &t.admin,
        "task_template.create",
        json!({ "company_id": c.id, "code": "three", "name": "Three steps", "ordered": true,
                "steps": [
                    { "title": "One", "assign_to": to(&a_id) },
                    { "title": "Two", "assign_to": to(&b_id) },
                    { "title": "Three", "assign_to": to(&c_id) },
                ] }),
    )
    .await;
    // Cancelling a step opens the next one.
    let steps = run(&t, &template).await;
    ok(&t, &t.admin, "task.cancel", json!({ "id": steps[0] })).await;
    assert_eq!(state(&t, &steps[1]).await, "open");
    assert_eq!(state(&t, &steps[2]).await, "blocked");

    // A step declined while it waited, then reassigned, waits again for
    // the step before; it opens when that one is done.
    ok(
        &t,
        &cc,
        "task.decline",
        json!({ "id": steps[2], "reason": "away" }),
    )
    .await;
    let back = ok(
        &t,
        &t.admin,
        "task.reassign",
        json!({ "id": steps[2], "assign_to": to(&a_id) }),
    )
    .await;
    assert_eq!(back["state"], "blocked", "{back}");
    assert_eq!(back["waiting_on"], json!(steps[1]));
    ok(&t, &b, "task.complete", json!({ "id": steps[1] })).await;
    assert_eq!(state(&t, &steps[2]).await, "open");

    // A declined step holds the ones after it; reassigned it is still
    // first; cancelled, the next opens.
    let steps = run(&t, &template).await;
    ok(&t, &a, "task.complete", json!({ "id": steps[0] })).await;
    ok(
        &t,
        &b,
        "task.decline",
        json!({ "id": steps[1], "reason": "no" }),
    )
    .await;
    assert_eq!(state(&t, &steps[2]).await, "blocked");
    let again = ok(
        &t,
        &t.admin,
        "task.reassign",
        json!({ "id": steps[1], "assign_to": to(&a_id) }),
    )
    .await;
    assert_eq!(again["state"], "open", "{again}");
    assert_eq!(state(&t, &steps[2]).await, "blocked");
    ok(&t, &t.admin, "task.cancel", json!({ "id": steps[1] })).await;
    assert_eq!(state(&t, &steps[2]).await, "open");

    // A step declined while it waited, whose step before is then done,
    // opens when it is reassigned.
    let steps = run(&t, &template).await;
    ok(&t, &cc, "task.decline", json!({ "id": steps[2] })).await;
    ok(&t, &a, "task.complete", json!({ "id": steps[0] })).await;
    ok(&t, &b, "task.complete", json!({ "id": steps[1] })).await;
    assert_eq!(state(&t, &steps[2]).await, "declined");
    let opened = ok(
        &t,
        &t.admin,
        "task.reassign",
        json!({ "id": steps[2], "assign_to": to(&c_id) }),
    )
    .await;
    assert_eq!(opened["state"], "open", "{opened}");
    assert_eq!(opened["waiting_on"], Value::Null);
    t.stop().await;
}

#[tokio::test]
async fn a_schedule_user_who_manages_tasks_starts_repeats() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    // Manages the company's tasks, but holds no task:create and is no
    // administrator.
    let (_, manager_id, _) = person(&t, "lead@example.com", json!(["task:manage"]), &c.id).await;
    let (_, a_id, _) = person(&t, "a@example.com", json!(["task:read"]), &c.id).await;
    let template = ok(
        &t,
        &t.admin,
        "task_template.create",
        json!({ "company_id": c.id, "code": "daily", "name": "Daily round", "cron": "@daily",
                "steps": [{ "title": "Walk round",
                            "assign_to": { "kind": "user", "user_id": a_id } }] }),
    )
    .await;
    sql(
        &t,
        &format!(
            "UPDATE task_template SET next_run_at = now() - interval '1 minute' WHERE id = '{}'",
            id(&template)
        ),
    )
    .await;
    let schedule = ok(
        &t,
        &t.admin,
        "schedule.install_default",
        json!({ "default": "tasks.repeat", "company_id": c.id, "run_as": manager_id,
                "active": true }),
    )
    .await;
    ok(
        &t,
        &t.admin,
        "schedule.run_now",
        json!({ "id": id(&schedule) }),
    )
    .await;
    assert_eq!(
        erpcraft_kernel::scheduler::run_due(&t.kernel, 10)
            .await
            .unwrap(),
        1
    );
    let (_, list) = t.command(&t.admin, "schedule.list", json!({})).await;
    let ran = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == schedule["id"])
        .unwrap()
        .clone();
    assert_eq!(ran["last_outcome"], "ok", "{ran}");
    let made = t
        .count(&format!(
            "SELECT count(*) FROM task WHERE template_id = '{}' AND created_by = '{manager_id}'",
            id(&template)
        ))
        .await;
    assert_eq!(made, 1);
    t.stop().await;
}

#[tokio::test]
async fn two_templates_with_one_code_at_once_answer_with_a_field() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (_, a_id, _) = person(&t, "a@example.com", json!(["task:read"]), &c.id).await;
    let input = json!({ "company_id": c.id, "code": "same", "name": "Same",
                        "steps": [{ "title": "x", "assign_to": { "kind": "user", "user_id": a_id } }] });
    let (one, two) = tokio::join!(
        t.command(&t.admin, "task_template.create", input.clone()),
        t.command(&t.admin, "task_template.create", input.clone()),
    );
    let mut statuses = [one.0, two.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::UNPROCESSABLE_ENTITY],
        "{} {}",
        one.1,
        two.1
    );
    let refused = if one.0 == StatusCode::OK {
        two.1
    } else {
        one.1
    };
    assert_eq!(refused["error"]["field"], "code", "{refused}");
    t.stop().await;
}

#[tokio::test]
async fn a_narrow_user_finds_their_task_under_many_newer_ones() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (narrow, narrow_id, _) = person(&t, "n@example.com", json!(["item:read"]), &c.id).await;
    let theirs = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": c.id, "title": "Mine",
                "assign_to": { "kind": "user", "user_id": narrow_id } }),
    )
    .await;
    let admin = admin_id(&t).await;
    sql(
        &t,
        &format!(
            "UPDATE task SET created_at = now() - interval '1 day' WHERE id = '{}'",
            id(&theirs)
        ),
    )
    .await;
    // Many newer tasks, none of them theirs.
    sql(
        &t,
        &format!(
            "INSERT INTO task (id, company_id, title, assignee_id, state, created_by)
             SELECT gen_random_uuid(), '{}', 'Not yours ' || n, '{admin}', 'open', '{admin}'
             FROM generate_series(1, 2500) n",
            c.id
        ),
    )
    .await;
    let list = ok(&t, &narrow, "task.list", json!({})).await;
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{list}");
    assert_eq!(items[0]["id"], theirs["id"]);
    let list = ok(
        &t,
        &t.admin,
        "task.list",
        json!({ "company_id": c.id, "limit": 500 }),
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 500);
    t.stop().await;
}

#[tokio::test]
async fn tasks_off_in_one_company_leave_another_companys_tasks_working() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("OTHER", "USD").await;
    for module in ["tasks", "comments"] {
        ok(
            &t,
            &t.admin,
            "module.disable",
            json!({ "module": module, "company_id": b.id }),
        )
        .await;
    }
    let (worker, worker_id, _) =
        person(&t, "w@example.com", json!(["warehouse:read"]), &a.id).await;
    let machine = warehouse(&t, &a.id, "M1").await;
    let task = ok(
        &t,
        &t.admin,
        "task.create",
        json!({ "company_id": a.id, "title": "Oil it", "resource": "warehouse",
                "record_id": machine, "assign_to": { "kind": "user", "user_id": worker_id },
                "checklist": ["Power off"] }),
    )
    .await;
    // Commands that name only the task's id act in its company, A.
    ok(&t, &worker, "task.get", json!({ "id": id(&task) })).await;
    ok(&t, &worker, "task.claim", json!({ "id": id(&task) })).await;
    ok(
        &t,
        &worker,
        "task.check_step",
        json!({ "id": id(&task), "position": 1 }),
    )
    .await;
    let done = ok(&t, &worker, "task.complete", json!({ "id": id(&task) })).await;
    assert_eq!(done["state"], "done");
    let comment = ok(
        &t,
        &t.admin,
        "comment.post",
        json!({ "resource": "warehouse", "record_id": machine, "body": "Oiled" }),
    )
    .await;
    ok(&t, &t.admin, "comment.get", json!({ "id": id(&comment) })).await;

    // In B, where they are off, tasks are refused.
    let (status, body) = t
        .command(
            &t.admin,
            "task.create",
            json!({ "company_id": b.id, "title": "x",
                    "assign_to": { "kind": "user", "user_id": worker_id } }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    t.stop().await;
}
