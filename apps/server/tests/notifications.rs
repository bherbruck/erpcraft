//! Notifications: who is told what, on which channel, when; and that
//! nobody is told what they may not see.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, id};
use serde_json::{Value, json};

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

/// Deliver what is waiting, then forget every notification so far: the
/// messages about the new users' roles, made while setting up.
async fn settle(t: &TestApp) {
    pump(t).await;
    sqlx::query("DELETE FROM notification_delivery")
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM notification")
        .execute(&t.pool)
        .await
        .unwrap();
}

/// Email settings for the company, written as the mail module keeps them:
/// a notice is queued for this server, never reached in these tests.
async fn email_settings(t: &TestApp, company: &str) {
    sqlx::query(
        "INSERT INTO smtp_settings (company_id, host, port, from_address)
         VALUES ($1::uuid, 'smtp.example.invalid', 587, 'erp@example.com')",
    )
    .bind(company)
    .execute(&t.pool)
    .await
    .unwrap();
}

async fn inbox(t: &TestApp, token: &str) -> Value {
    let (status, body) = t.command(token, "notification.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn send(t: &TestApp, input: Value) {
    let (status, body) = t.command(&t.admin, "notification.send", input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn prefer(t: &TestApp, token: &str, input: Value) -> Value {
    let (status, body) = t.command(token, "notification_preference.set", input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The person's deliveries on one channel, oldest first: (status, reason).
async fn deliveries(t: &TestApp, user: &str, channel: &str) -> Vec<(String, Option<String>)> {
    sqlx::query_as(
        "SELECT status, reason FROM notification_delivery
         WHERE user_id = $1::uuid AND channel = $2 AND NOT is_summary
         ORDER BY created_at, id",
    )
    .bind(user)
    .bind(channel)
    .fetch_all(&t.pool)
    .await
    .unwrap()
}

/// Quiet hours around now, in UTC.
async fn quiet_now(t: &TestApp) -> Value {
    let (start, end): (String, String) = sqlx::query_as(
        "SELECT to_char(now() AT TIME ZONE 'UTC' - interval '1 hour', 'HH24:MI'),
                to_char(now() AT TIME ZONE 'UTC' + interval '1 hour', 'HH24:MI')",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    json!({ "start": start, "end": end })
}

struct People {
    c: Company,
    reader: String,
    reader_id: String,
    outsider: String,
    outsider_id: String,
}

async fn people(t: &TestApp) -> People {
    let c = t.company("ACME", "USD").await;
    let (reader, reader_id) = t
        .user_with_rules(
            "reader@example.com",
            json!(["journal_entry:read"]),
            Some(&c.id),
        )
        .await;
    let other = t.company("OTHER", "USD").await;
    let (outsider, outsider_id) = t
        .user_with_rules(
            "outsider@example.com",
            json!(["journal_entry:read"]),
            Some(&other.id),
        )
        .await;
    settle(t).await;
    People {
        c,
        reader,
        reader_id,
        outsider,
        outsider_id,
    }
}

#[tokio::test]
async fn an_approval_request_notifies_its_approver_who_approves_with_the_button() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (approver, _) = t
        .user_with_rules(
            "approver@example.com",
            json!(["journal_entry:read", "journal_entry:approve"]),
            Some(&c.id),
        )
        .await;
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["journal_entry:read"]),
            Some(&c.id),
        )
        .await;
    t.create(
        "policy_rule",
        json!({ "company_id": c.id, "point": "posting.date", "effect": "approve",
                "condition": null, "approver_permission": "journal_entry:approve",
                "message": "every posting needs a second pair of eyes" }),
    )
    .await;
    let draft = t.draft(&t.admin, &c, "10.00").await;
    settle(&t).await;
    let (status, pending) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    let request = pending["approval_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    pump(&t).await;

    // The approver is told, with a button; nobody else is.
    let told = inbox(&t, &approver).await;
    assert_eq!(told["unread"], 1, "{told}");
    let n = &told["items"][0];
    assert_eq!(n["priority"], "high");
    assert!(
        n["title"].as_str().unwrap().starts_with("Approval needed"),
        "{n}"
    );
    assert_eq!(n["body"], "every posting needs a second pair of eyes");
    assert_eq!(n["link"], json!(format!("/c/{}/approvals/{request}", c.id)));
    assert_eq!(n["actions"][0]["key"], "approve");
    assert_eq!(n["actions"][0]["command"], "approval.approve");
    assert_eq!(inbox(&t, &clerk).await["total"], 0);
    assert_eq!(
        inbox(&t, &t.admin).await["total"],
        0,
        "not the one who asked"
    );

    // Someone else cannot press it: it is not theirs.
    let (status, body) = t
        .command(
            &clerk,
            "notification.act",
            json!({ "id": n["id"], "action": "approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // The approver presses it: the request is approved and runs.
    let (status, acted) = t
        .command(
            &approver,
            "notification.act",
            json!({ "id": n["id"], "action": "approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{acted}");
    assert_eq!(acted["command"], "approval.approve");
    assert_eq!(acted["output"]["status"], "executed", "{acted}");
    // Once only, and the button is gone from the list.
    let (status, again) = t
        .command(
            &approver,
            "notification.act",
            json!({ "id": n["id"], "action": "approve" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    let after = inbox(&t, &approver).await;
    assert_eq!(after["items"][0]["actions"], json!([]));
    assert_eq!(after["unread"], 0, "pressing a button reads it");

    // The person who asked hears that it ran.
    pump(&t).await;
    let asked = inbox(&t, &t.admin).await;
    assert_eq!(asked["total"], 1, "{asked}");
    assert!(
        asked["items"][0]["title"]
            .as_str()
            .unwrap()
            .starts_with("Approved and done"),
        "{asked}"
    );
    t.stop().await;
}

#[tokio::test]
async fn the_inbox_has_a_read_state() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    for title in ["First", "Second", "Third"] {
        send(
            &t,
            json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": title }),
        )
        .await;
    }
    pump(&t).await;
    let all = inbox(&t, &p.reader).await;
    assert_eq!(all["total"], 3);
    assert_eq!(all["unread"], 3);
    assert_eq!(all["items"][0]["title"], "Third", "latest first");

    let (status, read) = t
        .command(
            &p.reader,
            "notification.read",
            json!({ "id": all["items"][0]["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert!(read["read_at"].is_string());
    let (_, unread) = t
        .command(
            &p.reader,
            "notification.list",
            json!({ "unread_only": true }),
        )
        .await;
    assert_eq!(unread["total"], 2);
    assert_eq!(unread["unread"], 2);

    // Another person's notification is not found.
    let (status, _) = t
        .command(
            &p.outsider,
            "notification.read",
            json!({ "id": all["items"][1]["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, all_read) = t
        .command(&p.reader, "notification.read_all", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{all_read}");
    assert_eq!(all_read["marked"], 2);
    assert_eq!(inbox(&t, &p.reader).await["unread"], 0);
    t.stop().await;
}

#[tokio::test]
async fn preferences_choose_channels_and_quiet_hours_hold_all_but_urgent() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    email_settings(&t, &p.c.id).await;

    // Nobody chose: the default for nobody, high priority by email.
    let (_, default) = t
        .command(&p.reader, "notification_preference.get", json!({}))
        .await;
    assert_eq!(default["source"], "default");
    assert_eq!(default["channels"]["email"]["min_priority"], "high");

    // A time zone that does not exist is refused.
    let (status, body) = t
        .command(
            &p.reader,
            "notification_preference.set",
            json!({ "channels": {}, "time_zone": "Mars/Olympus" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let set = prefer(
        &t,
        &p.reader,
        json!({ "channels": { "email": { "min_priority": "normal" } },
                "quiet_hours": quiet_now(&t).await, "time_zone": "UTC" }),
    )
    .await;
    assert_eq!(set["source"], "own");
    assert_eq!(set["channels"]["in_app"]["min_priority"], "low");

    // Low: in the app only. Normal, in quiet hours: held. Urgent: sent.
    for (title, priority) in [("Low", "low"), ("Normal", "normal"), ("Urgent", "urgent")] {
        send(
            &t,
            json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": title,
                    "priority": priority }),
        )
        .await;
    }
    pump(&t).await;
    assert_eq!(inbox(&t, &p.reader).await["total"], 3, "all in the app");
    let email = deliveries(&t, &p.reader_id, "email").await;
    assert_eq!(
        email,
        vec![("held".into(), Some("quiet".into())), ("sent".into(), None),],
        "low is not for email; normal waits; urgent breaks through"
    );
    assert_eq!(
        t.count("SELECT count(*) FROM mail_notice").await,
        1,
        "the urgent one was handed to mail, to the person's own address"
    );
    let to: String = sqlx::query_scalar("SELECT to_address FROM mail_notice")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(to, "reader@example.com");

    // Messages about the person's own account are never held.
    let (status, role) = t
        .post(
            &t.admin,
            "/api/entities/role",
            json!({ "name": "extra", "permissions": ["journal_entry:read"] }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{role}");
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": p.reader_id, "role_id": role["id"], "company_id": p.c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    pump(&t).await;
    let security: Vec<(String, String)> = sqlx::query_as(
        "SELECT n.kind, d.status FROM notification n
         JOIN notification_delivery d ON d.notification_id = n.id AND d.channel = 'email'
         WHERE n.user_id = $1::uuid AND n.kind = 'security'",
    )
    .bind(&p.reader_id)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(security, vec![("security".into(), "sent".into())]);

    // The quiet hours end: the held one goes out on its own.
    prefer(
        &t,
        &p.reader,
        json!({ "channels": { "email": { "min_priority": "normal" } } }),
    )
    .await;
    sqlx::query(
        "UPDATE notification_delivery SET release_at = now() - interval '1 second'
                 WHERE status = 'held'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
    let email = deliveries(&t, &p.reader_id, "email").await;
    assert!(
        email.iter().all(|(status, _)| status == "sent"),
        "{email:?}"
    );
    t.stop().await;
}

#[tokio::test]
async fn over_the_hourly_cap_messages_wait_for_one_summary_and_none_is_dropped() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    email_settings(&t, &p.c.id).await;
    prefer(
        &t,
        &p.reader,
        json!({ "channels": { "email": { "min_priority": "low" } }, "hourly_cap": 2 }),
    )
    .await;
    for n in 1..=5 {
        send(
            &t,
            json!({ "user_ids": [p.reader_id], "company_id": p.c.id,
                    "title": format!("Import row {n} failed") }),
        )
        .await;
    }
    pump(&t).await;
    let email = deliveries(&t, &p.reader_id, "email").await;
    let sent = email.iter().filter(|(s, _)| s == "sent").count();
    let held: Vec<_> = email.iter().filter(|(s, _)| s == "held").collect();
    assert_eq!(sent, 2, "{email:?}");
    assert_eq!(held.len(), 3, "{email:?}");
    assert!(
        held.iter()
            .all(|(_, reason)| reason.as_deref() == Some("cap"))
    );
    assert_eq!(t.count("SELECT count(*) FROM mail_notice").await, 2);

    // Nothing is due yet: the hour has not passed.
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
    assert_eq!(t.count("SELECT count(*) FROM mail_notice").await, 2);

    // The hour passes: one summary carries all three.
    sqlx::query(
        "UPDATE notification_delivery SET release_at = now() - interval '1 second'
                 WHERE status = 'held'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
    assert_eq!(t.count("SELECT count(*) FROM mail_notice").await, 3);
    let subject: String =
        sqlx::query_scalar("SELECT subject FROM mail_notice ORDER BY created_at DESC LIMIT 1")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(subject, "3 notifications while you were away");
    let summarized = t
        .count(
            "SELECT count(*) FROM notification_delivery
             WHERE status = 'summarized' AND summary_id IS NOT NULL",
        )
        .await;
    assert_eq!(summarized, 3);

    // The log says so: told, and how.
    let (status, log) = t
        .command(&p.reader, "notification.deliveries", json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    assert_eq!(log["told"], true);
    let summary = log["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["is_summary"] == true)
        .unwrap();
    assert_eq!(summary["channel"], "email");
    assert_eq!(summary["status"], "sent");
    t.stop().await;
}

#[tokio::test]
async fn a_notification_never_shows_what_its_reader_may_not_see() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    // A member of ACME who may not read journal entries.
    let (member, member_id) = t
        .user_with_rules("member@example.com", json!(["account:read"]), Some(&p.c.id))
        .await;
    let draft = t.draft(&t.admin, &p.c, "10.00").await;
    settle(&t).await;

    // Sent about a record: the reader of ACME sees it; the member, who may
    // not read it, gets a generic line; the outsider, who holds no role in
    // ACME, is told nothing at all.
    let (status, queued) = t
        .command(
            &t.admin,
            "notification.send",
            json!({ "user_ids": [p.reader_id, member_id, p.outsider_id], "company_id": p.c.id,
                    "title": "Entry for the big customer needs a look",
                    "body": "Amount 10.00", "resource": "journal_entry", "record_id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert_eq!(queued["recipients"], 2, "only people of the company");
    pump(&t).await;
    let seen = inbox(&t, &p.reader).await;
    assert_eq!(
        seen["items"][0]["title"],
        "Entry for the big customer needs a look"
    );
    assert_eq!(seen["items"][0]["record_id"], json!(id(&draft)));
    assert_eq!(
        seen["items"][0]["link"],
        json!(format!("/c/{}/d/journal_entry/{}", p.c.id, id(&draft)))
    );
    let hidden = inbox(&t, &member).await;
    let n = &hidden["items"][0];
    assert_eq!(n["title"], "Something you follow changed", "{n}");
    assert_eq!(n["body"], "");
    assert!(n["record_id"].is_null() && n["link"].is_null(), "{n}");
    assert_eq!(inbox(&t, &p.outsider).await["total"], 0);

    // Subscribed to postings of ACME by someone who may: the same rule. The
    // outsider's subscription tells them nothing of a company they have no
    // role in.
    for user in [&p.reader_id, &member_id, &p.outsider_id] {
        let (status, body) = t
            .command(
                &t.admin,
                "subscription.create",
                json!({ "company_id": p.c.id, "topic": "journal_entry.post", "user_id": user }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    // A person may not subscribe someone else.
    let (status, body) = t
        .command(
            &p.reader,
            "subscription.create",
            json!({ "company_id": p.c.id, "topic": "journal_entry.post",
                    "user_id": p.outsider_id }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Nor follow a record they cannot read.
    let (status, body) = t
        .command(
            &p.outsider,
            "subscription.create",
            json!({ "resource": "journal_entry", "record_id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, posted) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    pump(&t).await;
    let seen = inbox(&t, &p.reader).await;
    assert_eq!(seen["total"], 2, "{seen}");
    assert_eq!(seen["items"][0]["resource"], "journal_entry", "{seen}");
    assert!(seen["items"][0]["link"].is_string());
    let hidden = inbox(&t, &member).await;
    assert_eq!(hidden["total"], 2);
    assert_eq!(hidden["items"][0]["title"], "Something you follow changed");
    assert!(hidden["items"][0]["record_id"].is_null());
    assert_eq!(inbox(&t, &p.outsider).await["total"], 0, "no role in ACME");

    // Another person's delivery log takes the right to manage.
    let (status, _) = t
        .command(
            &p.reader,
            "notification.deliveries",
            json!({ "user_id": member_id }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, log) = t
        .command(
            &t.admin,
            "notification.deliveries",
            json!({ "user_id": member_id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{log}");
    assert_eq!(log["told"], true, "in the app, generically");
    t.stop().await;
}

#[tokio::test]
async fn a_person_follows_a_record_and_hears_about_it() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    let draft = t.draft(&t.admin, &p.c, "10.00").await;
    pump(&t).await;
    let (status, followed) = t
        .command(
            &p.reader,
            "subscription.create",
            json!({ "resource": "journal_entry", "record_id": id(&draft), "priority": "high" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{followed}");
    let (_, mine) = t.command(&p.reader, "subscription.list", json!({})).await;
    assert_eq!(mine["items"].as_array().unwrap().len(), 1);

    let (status, _) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::OK);
    pump(&t).await;
    let told = inbox(&t, &p.reader).await;
    assert_eq!(told["total"], 1, "{told}");
    assert_eq!(told["items"][0]["priority"], "high");
    // The person who made the change is not told about it.
    assert_eq!(inbox(&t, &t.admin).await["total"], 0);

    let (status, _) = t
        .command(
            &p.outsider,
            "subscription.delete",
            json!({ "id": followed["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "not theirs to remove");
    let (status, _) = t
        .command(
            &p.reader,
            "subscription.delete",
            json!({ "id": followed["id"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    t.stop().await;
}

#[tokio::test]
async fn channel_addresses_are_checked_and_never_returned_whole() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    // Private and local addresses are refused, as for webhooks.
    for url in [
        "http://hooks.example.com/x",
        "https://10.0.0.5/hook",
        "https://169.254.169.254/latest",
        "https://user:pw@hooks.example.com/x",
    ] {
        let (status, body) = t
            .command(
                &p.reader,
                "channel_binding.set",
                json!({ "channel": "teams", "address": url }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}: {body}");
    }
    let (status, bound) = t
        .command(
            &p.reader,
            "channel_binding.set",
            json!({ "channel": "sms", "address": "+1 555 0100" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{bound}");
    assert_eq!(bound["hint"], "…00");
    let (_, list) = t
        .command(&p.reader, "channel_binding.list", json!({}))
        .await;
    assert!(!list.to_string().contains("5550100"), "{list}");

    // Without an SMS provider on the server, the channel is skipped, said
    // in the log.
    prefer(
        &t,
        &p.reader,
        json!({ "channels": { "sms": { "min_priority": "low" } } }),
    )
    .await;
    send(
        &t,
        json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": "Hello" }),
    )
    .await;
    pump(&t).await;
    let sms = deliveries(&t, &p.reader_id, "sms").await;
    assert_eq!(sms.len(), 1);
    assert_eq!(sms[0].0, "skipped");
    assert!(sms[0].1.as_deref().unwrap().contains("no SMS provider"));
    t.stop().await;
}

#[tokio::test]
async fn sending_takes_the_right_and_a_mail_notice_goes_only_to_an_account() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    let (status, body) = t
        .command(
            &p.reader,
            "notification.send",
            json!({ "user_ids": [p.outsider_id], "company_id": p.c.id, "title": "Hi" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "notification.send",
            json!({ "user_ids": [p.reader_id], "title": "Line\r\nBcc: x" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "notification.send",
            json!({ "user_ids": [p.reader_id], "title": "Hi", "link": "https://elsewhere.example" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // mail.send_notice: to oneself, freely; to someone else, with the right;
    // one line of subject; the text kept out of the audit log.
    email_settings(&t, &p.c.id).await;
    let (status, own) = t
        .command(
            &p.reader,
            "mail.send_notice",
            json!({ "user_id": p.reader_id, "company_id": p.c.id, "subject": "Note to self",
                    "text": "Remember the count" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{own}");
    assert_eq!(own["status"], "queued");
    let (status, body) = t
        .command(
            &p.reader,
            "mail.send_notice",
            json!({ "user_id": p.outsider_id, "company_id": p.c.id, "subject": "Hi",
                    "text": "Hello" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "mail.send_notice",
            json!({ "user_id": p.reader_id, "company_id": p.c.id,
                    "subject": "Hi\nBcc: someone@example.com", "text": "Hello" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let audited: Value = sqlx::query_scalar(
        "SELECT input FROM audit_log WHERE command = 'mail.send_notice' LIMIT 1",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(
        !audited.to_string().contains("Remember the count"),
        "{audited}"
    );
    assert!(audited["text"]["sha256"].is_string(), "{audited}");
    t.stop().await;
}

#[tokio::test]
async fn a_new_task_notifies_its_assignee_who_claims_it_with_the_button() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    let draft = t.draft(&t.admin, &p.c, "10.00").await;
    pump(&t).await;
    let (status, task) = t
        .command(
            &t.admin,
            "task.create",
            json!({ "company_id": p.c.id, "title": "Check the entry", "priority": "high",
                    "resource": "journal_entry", "record_id": id(&draft),
                    "assign_to": { "kind": "user", "user_id": p.reader_id } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{task}");
    pump(&t).await;
    let told = inbox(&t, &p.reader).await;
    assert_eq!(told["total"], 1, "{told}");
    let n = &told["items"][0];
    assert_eq!(n["title"], "New task: Check the entry");
    assert_eq!(n["priority"], "high");
    assert_eq!(n["actions"][0]["command"], "task.claim");
    let (status, claimed) = t
        .command(
            &p.reader,
            "notification.act",
            json!({ "id": n["id"], "action": "claim" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{claimed}");
    assert_eq!(claimed["output"]["state"], "claimed", "{claimed}");
    t.stop().await;
}

/// Notices recorded as sent, made directly: `n` of them in `company`, to
/// `user`, by `by`.
async fn notices(t: &TestApp, company: &str, user: &str, by: &str, n: i32) {
    sqlx::query(
        "INSERT INTO mail_notice (id, company_id, user_id, to_address, subject, body_sha256,
             message_id, sent_by, status)
         SELECT gen_random_uuid(), $1::uuid, $2::uuid, 'someone@example.com', 'Earlier', 'x',
                gen_random_uuid()::text, $3::uuid, 'sent'
         FROM generate_series(1, $4)",
    )
    .bind(company)
    .bind(user)
    .bind(by)
    .bind(n)
    .execute(&t.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn mail_notices_go_only_to_people_of_the_company_and_are_limited_per_sender() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    let other: String = sqlx::query_scalar("SELECT id::text FROM company WHERE code = 'OTHER'")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    email_settings(&t, &p.c.id).await;
    email_settings(&t, &other).await;
    let notice = |user: &str, company: Option<&str>| {
        let mut input = json!({ "user_id": user, "subject": "Note", "text": "Hello" });
        if let Some(company) = company {
            input["company_id"] = json!(company);
        }
        input
    };

    // Oneself, through a company one holds no role in: refused.
    let (status, body) = t
        .command(
            &p.outsider,
            "mail.send_notice",
            notice(&p.outsider_id, Some(&p.c.id)),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Without a company: one the person holds a role in.
    let (status, body) = t
        .command(
            &p.outsider,
            "mail.send_notice",
            notice(&p.outsider_id, None),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["company_id"], json!(other));

    // With mail_notice:send in ACME, still only to people of ACME: someone
    // else is answered as no one.
    let (sender, _) = t
        .user_with_rules(
            "sender@example.com",
            json!(["mail_notice:send"]),
            Some(&p.c.id),
        )
        .await;
    let (status, body) = t
        .command(
            &sender,
            "mail.send_notice",
            notice(&p.outsider_id, Some(&p.c.id)),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = t
        .command(
            &sender,
            "mail.send_notice",
            notice(&p.reader_id, Some(&p.c.id)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A credential's scopes apply to a notice to oneself.
    let (status, token) = t
        .command(
            &p.reader,
            "auth.create_token",
            json!({ "name": "reports", "scopes": ["journal_entry:read"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{token}");
    let scoped = token["token"].as_str().unwrap().to_owned();
    let (status, body) = t
        .command(
            &scoped,
            "mail.send_notice",
            notice(&p.reader_id, Some(&p.c.id)),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Notices to oneself do not use up the company's hour: a person who
    // sends themselves many blocks nobody else's.
    notices(&t, &p.c.id, &p.reader_id, &p.reader_id, 300).await;
    let (status, body) = t
        .command(
            &sender,
            "mail.send_notice",
            notice(&p.reader_id, Some(&p.c.id)),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // But they hit their own limit.
    let (status, body) = t
        .command(
            &p.reader,
            "mail.send_notice",
            notice(&p.reader_id, Some(&p.c.id)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("you have sent"), "{body}");
    // Notices to others still count toward the company's hour.
    notices(&t, &p.c.id, &p.reader_id, &p.outsider_id, 300).await;
    let (status, body) = t
        .command(
            &sender,
            "mail.send_notice",
            notice(&p.reader_id, Some(&p.c.id)),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("this company"), "{body}");
    t.stop().await;
}

#[tokio::test]
async fn subscriptions_tell_only_of_companies_one_has_a_role_in() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    // Following the events of a company one holds no role in: refused.
    let (status, body) = t
        .command(
            &p.outsider,
            "subscription.create",
            json!({ "company_id": p.c.id, "topic": "journal_entry.*" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Without a company: allowed, and it tells only of one's own companies.
    for token in [&p.outsider, &p.reader] {
        let (status, body) = t
            .command(
                token,
                "subscription.create",
                json!({ "topic": "journal_entry.*" }),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let draft = t.draft(&t.admin, &p.c, "10.00").await;
    let (status, posted) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
    pump(&t).await;
    assert!(inbox(&t, &p.reader).await["total"].as_i64().unwrap() >= 1);
    assert_eq!(
        inbox(&t, &p.outsider).await["total"],
        0,
        "nothing of a company the outsider has no role in"
    );
    t.stop().await;
}

#[tokio::test]
async fn sending_is_limited_per_sender_and_security_takes_its_own_right() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    let (sender, sender_id) = t
        .user_with_rules("sender@example.com", json!(["notification:send"]), None)
        .await;
    // A security message takes its own right.
    let (status, body) = t
        .command(
            &sender,
            "notification.send",
            json!({ "user_ids": [p.reader_id], "title": "Your password", "security": true }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "notification.send",
            json!({ "user_ids": [p.reader_id], "title": "Your password", "security": true }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Ordinary sends are fine, up to the limit per sender.
    let (status, body) = t
        .command(
            &sender,
            "notification.send",
            json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": "Hello" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query(
        "INSERT INTO notification_send (id, sent_by, recipients)
         SELECT gen_random_uuid(), $1::uuid, 1 FROM generate_series(1, 120)",
    )
    .bind(&sender_id)
    .execute(&t.pool)
    .await
    .unwrap();
    let (status, body) = t
        .command(
            &sender,
            "notification.send",
            json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": "Hello" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    t.stop().await;
}

/// The reader's email notifications, normal and up, held by quiet hours.
async fn quiet_email(t: &TestApp, p: &People) {
    email_settings(t, &p.c.id).await;
    prefer(
        t,
        &p.reader,
        json!({ "channels": { "email": { "min_priority": "normal" } },
                "quiet_hours": quiet_now(t).await, "time_zone": "UTC" }),
    )
    .await;
}

/// The quiet hours are over: what was held is due, and the job runs.
async fn quiet_over(t: &TestApp, p: &People) {
    prefer(
        t,
        &p.reader,
        json!({ "channels": { "email": { "min_priority": "normal" } } }),
    )
    .await;
    sqlx::query(
        "UPDATE notification_delivery SET release_at = now() - interval '1 second'
         WHERE status = 'held'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_held_message_is_checked_again_before_it_goes_out() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    let draft = t.draft(&t.admin, &p.c, "10.00").await;
    quiet_email(&t, &p).await;
    send(
        &t,
        json!({ "user_ids": [p.reader_id], "company_id": p.c.id,
                "title": "Entry for the big customer needs a look",
                "resource": "journal_entry", "record_id": id(&draft) }),
    )
    .await;
    pump(&t).await;
    assert_eq!(
        deliveries(&t, &p.reader_id, "email").await,
        vec![("held".into(), Some("quiet".into()))]
    );
    // Meanwhile the reader may no longer read journal entries.
    sqlx::query(
        "UPDATE role SET permissions = '[\"account:read\"]'
         WHERE id IN (SELECT role_id FROM role_assignment WHERE user_id = $1::uuid)",
    )
    .bind(&p.reader_id)
    .execute(&t.pool)
    .await
    .unwrap();
    quiet_over(&t, &p).await;
    let (subject, body): (String, String) = sqlx::query_as("SELECT subject, body FROM mail_notice")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(subject, "Something you follow changed");
    assert!(!body.contains("big customer"), "{body}");
    t.stop().await;
}

#[tokio::test]
async fn nothing_held_goes_out_for_a_company_that_turned_notifications_off() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    quiet_email(&t, &p).await;
    send(
        &t,
        json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": "Later" }),
    )
    .await;
    pump(&t).await;
    let (status, body) = t
        .command(
            &t.admin,
            "module.disable",
            json!({ "module": "notifications", "company_id": p.c.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    quiet_over(&t, &p).await;
    let email = deliveries(&t, &p.reader_id, "email").await;
    assert_eq!(email.len(), 1);
    assert_eq!(email[0].0, "skipped");
    assert!(
        email[0].1.as_deref().unwrap().contains("turned off"),
        "{email:?}"
    );
    assert_eq!(t.count("SELECT count(*) FROM mail_notice").await, 0);
    t.stop().await;
}

#[tokio::test]
async fn a_notification_whose_delivery_was_lost_is_delivered_when_its_event_comes_again() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    send(
        &t,
        json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": "Once" }),
    )
    .await;
    pump(&t).await;
    // The server stopped after storing it, before logging its delivery: the
    // event is handed over again.
    sqlx::query("DELETE FROM notification_delivery")
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM outbox_delivery WHERE subscriber = 'notifications'")
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE outbox_event SET published_at = NULL, next_attempt_at = now()
         WHERE topic = 'notification.send'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    pump(&t).await;
    assert_eq!(inbox(&t, &p.reader).await["total"], 1, "told once");
    assert_eq!(
        deliveries(&t, &p.reader_id, "in_app").await,
        vec![("sent".into(), None)],
        "and its delivery logged"
    );
    t.stop().await;
}

#[tokio::test]
async fn held_messages_of_a_person_who_left_are_skipped() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    quiet_email(&t, &p).await;
    send(
        &t,
        json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": "Later" }),
    )
    .await;
    pump(&t).await;
    sqlx::query("UPDATE app_user SET active = false WHERE id = $1::uuid")
        .bind(&p.reader_id)
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE notification_delivery SET release_at = now() - interval '1 second'
         WHERE status = 'held'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    erpcraft_notifications::run_due_now(&t.kernel)
        .await
        .unwrap();
    assert_eq!(
        deliveries(&t, &p.reader_id, "email").await,
        vec![(
            "skipped".into(),
            Some("the person can no longer sign in".into())
        )]
    );
    t.stop().await;
}

#[tokio::test]
async fn old_notifications_are_removed() {
    let t = TestApp::start().await;
    let p = people(&t).await;
    for title in ["Old", "New"] {
        send(
            &t,
            json!({ "user_ids": [p.reader_id], "company_id": p.c.id, "title": title }),
        )
        .await;
    }
    pump(&t).await;
    sqlx::query(
        "UPDATE notification SET created_at = now() - interval '100 days' WHERE title = 'Old'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE notification_delivery d SET created_at = now() - interval '100 days'
         FROM notification n WHERE n.id = d.notification_id AND n.title = 'Old'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    let (notes, rows) = erpcraft_notifications::dispatch::purge(&t.kernel, 90)
        .await
        .unwrap();
    assert_eq!((notes, rows), (1, 1));
    let left = inbox(&t, &p.reader).await;
    assert_eq!(left["total"], 1);
    assert_eq!(left["items"][0]["title"], "New");
    t.stop().await;
}
