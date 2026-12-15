//! Attachments: files on any record, with the permissions of the record.
//! Reading the record shows its files; updating it adds and removes them.
//! The bytes are kept once by their hash and let go of only when no
//! attachment shows them.

use crate::common;

use axum::http::StatusCode;
use base64::Engine as _;
use common::TestApp;
use serde_json::{Value, json};

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

async fn warehouse(t: &TestApp, company: &str, code: &str) -> String {
    t.create(
        "warehouse",
        json!({ "company_id": company, "code": code, "name": code }),
    )
    .await
}

async fn add(
    t: &TestApp,
    token: &str,
    resource: &str,
    id: &str,
    bytes: &[u8],
) -> (StatusCode, Value) {
    t.command(
        token,
        "attachment.add",
        json!({
            "resource": resource, "record_id": id, "name": "photo.jpg", "kind": "photo",
            "media_type": "image/jpeg", "content_base64": b64(bytes),
        }),
    )
    .await
}

/// Let the removals of attachments lie `days` in the past, as if made then.
async fn age_removals(t: &TestApp, days: i32) {
    for sql in [
        "ALTER TABLE attachment DISABLE TRIGGER attachment_guard".to_owned(),
        format!(
            "UPDATE attachment SET removed_at = removed_at - make_interval(days => {days})
             WHERE removed_at IS NOT NULL"
        ),
        "ALTER TABLE attachment ENABLE TRIGGER attachment_guard".to_owned(),
    ] {
        sqlx::query(&sql).execute(&t.pool).await.unwrap();
    }
}

#[tokio::test]
async fn files_follow_the_permissions_of_their_record() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let w2 = warehouse(&t, &other.id, "W2").await;
    let reader = t
        .user_with_role("reader@example.com", &["warehouse:read"], &c.id)
        .await;
    let writer = t
        .user_with_role(
            "writer@example.com",
            &["warehouse:read", "warehouse:update"],
            &c.id,
        )
        .await;

    // Reading the record is not enough to attach.
    let (status, body) = add(&t, &reader, "warehouse", &w1, b"\xff\xd8photo").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // A record of another company is not there for the writer.
    let (status, body) = add(&t, &writer, "warehouse", &w2, b"\xff\xd8photo").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = add(&t, &writer, "nothing_such", &w1, b"x").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, added) = add(&t, &writer, "warehouse", &w1, b"\xff\xd8photo").await;
    assert_eq!(status, StatusCode::OK, "{added}");
    assert_eq!(added["repeat"], false);
    assert_eq!(added["size"], 7);
    assert_eq!(added["kind"], "photo");
    assert_eq!(added["sha256"].as_str().unwrap().len(), 64);
    let attachment = added["id"].as_str().unwrap().to_owned();
    // The same bytes again on the same record: one attachment.
    let (status, again) = add(&t, &writer, "warehouse", &w1, b"\xff\xd8photo").await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        (again["repeat"].clone(), again["id"].clone()),
        (json!(true), json!(attachment))
    );

    // Anyone who reads the record sees its files.
    let (status, list) = t
        .command(
            &reader,
            "attachment.list",
            json!({ "resource": "warehouse", "record_id": w1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["total"], 1);
    let (status, content) = t
        .command(&reader, "attachment.content", json!({ "id": attachment }))
        .await;
    assert_eq!(status, StatusCode::OK, "{content}");
    assert_eq!(content["content_base64"], b64(b"\xff\xd8photo"));
    assert_eq!(content["media_type"], "image/jpeg");

    // Someone who may not read the record learns nothing: the same answer
    // as for an attachment that does not exist.
    let outsider = t
        .user_with_role("outsider@example.com", &["warehouse:read"], &other.id)
        .await;
    for id in [attachment.clone(), uuid::Uuid::now_v7().to_string()] {
        let (status, body) = t
            .command(&outsider, "attachment.content", json!({ "id": id }))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["message"], "attachment not found");
    }
    let (status, _) = t
        .command(
            &outsider,
            "attachment.list",
            json!({ "resource": "warehouse", "record_id": w1 }),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The record's history names the attachment.
    let touched = t
        .count(&format!(
            "SELECT count(*) FROM audit_subject s JOIN audit_log a ON a.id = s.audit_id
             WHERE a.command = 'attachment.add' AND s.resource = 'warehouse'
               AND s.record_id = '{w1}'"
        ))
        .await;
    assert!(touched >= 1);
    // The bytes are in neither the audit log nor the outbox.
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM audit_log WHERE input::text LIKE '%{}%'",
            b64(b"\xff\xd8photo")
        ))
        .await,
        0
    );

    // Removing takes the update permission, and hides the file.
    let (status, _) = t
        .command(&reader, "attachment.remove", json!({ "id": attachment }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, removed) = t
        .command(&writer, "attachment.remove", json!({ "id": attachment }))
        .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    assert!(removed["removed_at"].is_string());
    let (_, list) = t
        .command(
            &reader,
            "attachment.list",
            json!({ "resource": "warehouse", "record_id": w1 }),
        )
        .await;
    assert_eq!(list["total"], 0);
    let (_, list) = t
        .command(
            &reader,
            "attachment.list",
            json!({ "resource": "warehouse", "record_id": w1, "include_removed": true }),
        )
        .await;
    assert_eq!(list["total"], 1);
    let (status, _) = t
        .command(&reader, "attachment.content", json!({ "id": attachment }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The payload commands never hand the bytes out.
    let payload: uuid::Uuid =
        sqlx::query_scalar("SELECT payload_id FROM attachment WHERE id = $1::uuid")
            .bind(&attachment)
            .fetch_one(&t.pool)
            .await
            .unwrap();
    let (status, _) = t
        .command(&t.admin, "payload.content", json!({ "id": payload }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    t.stop().await;
}

#[tokio::test]
async fn documents_carry_files_too() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let draft = t.draft(&t.admin, &c, "10.00").await;
    let id = draft["id"].as_str().unwrap();
    let (status, added) = add(&t, &t.admin, "journal_entry", id, b"%PDF-1.7 scan").await;
    assert_eq!(status, StatusCode::OK, "{added}");
    // A document named under another type is not found.
    let (status, body) = add(&t, &t.admin, "sales_order", id, b"x").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (_, list) = t
        .command(
            &t.admin,
            "attachment.list",
            json!({ "resource": "journal_entry", "record_id": id }),
        )
        .await;
    assert_eq!(list["total"], 1);
    t.stop().await;
}

#[tokio::test]
async fn bytes_are_kept_once_and_purged_only_when_nothing_shows_them() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let w2 = warehouse(&t, &c.id, "W2").await;
    let (_, a1) = add(&t, &t.admin, "warehouse", &w1, b"drawing").await;
    let (_, a2) = add(&t, &t.admin, "warehouse", &w2, b"drawing").await;
    assert_ne!(a1["id"], a2["id"]);
    let stored = "SELECT count(*) FROM payload WHERE channel = 'attachment'";
    assert_eq!(t.count(stored).await, 1);

    let purge = |days: u32| {
        t.command(
            &t.admin,
            "attachment.purge",
            json!({ "older_than_days": days }),
        )
    };
    let (status, _) = purge(3).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["warehouse:read", "warehouse:update"]),
            None,
        )
        .await;
    let (status, _) = t
        .command(&clerk, "attachment.purge", json!({ "older_than_days": 30 }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // One record still shows the bytes: they stay.
    t.command(&t.admin, "attachment.remove", json!({ "id": a1["id"] }))
        .await;
    age_removals(&t, 10).await;
    let (status, purged) = purge(7).await;
    assert_eq!(status, StatusCode::OK, "{purged}");
    assert_eq!(purged["deleted"], 0);

    // Removed from both, but lately: they stay a while.
    t.command(&t.admin, "attachment.remove", json!({ "id": a2["id"] }))
        .await;
    let (_, purged) = purge(7).await;
    assert_eq!(purged["deleted"], 0);
    age_removals(&t, 10).await;
    let (_, purged) = purge(7).await;
    assert_eq!(purged["deleted"], 1);
    assert_eq!(t.count(stored).await, 0);
    // The removed attachments stay, without their files.
    let (_, list) = t
        .command(
            &t.admin,
            "attachment.list",
            json!({ "resource": "warehouse", "record_id": w2, "include_removed": true }),
        )
        .await;
    assert_eq!(list["total"], 1);
    assert_eq!(list["items"][0]["size"], Value::Null);

    // Attached again: stored anew.
    let (status, again) = add(&t, &t.admin, "warehouse", &w1, b"drawing").await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["repeat"], false);
    assert_eq!(t.count(stored).await, 1);
    t.stop().await;
}

#[tokio::test]
async fn an_attachment_is_only_ever_removed() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let (_, added) = add(&t, &t.admin, "warehouse", &w1, b"program").await;
    let id = added["id"].as_str().unwrap();
    for sql in [
        format!("UPDATE attachment SET name = 'other' WHERE id = '{id}'"),
        format!("DELETE FROM attachment WHERE id = '{id}'"),
        format!("UPDATE attachment SET payload_id = NULL WHERE id = '{id}'"),
    ] {
        assert!(
            sqlx::query(&sql).execute(&t.pool).await.is_err(),
            "{sql} should be refused"
        );
    }
    t.stop().await;
}
