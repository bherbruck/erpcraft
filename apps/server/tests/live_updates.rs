//! Live updates: `GET /api/events/stream`, server-sent events from the
//! outbox, each shown only to a reader who may read a record it touched.

use std::time::{Duration, Instant};

use crate::common;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::TestApp;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

/// One server-sent event.
#[derive(Debug)]
struct Sse {
    id: Option<String>,
    event: String,
    data: String,
}

impl Sse {
    fn json(&self) -> Value {
        serde_json::from_str(&self.data).unwrap()
    }

    /// The ids of the records it names.
    fn records(&self) -> Vec<String> {
        self.json()["subjects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["record_id"].as_str().unwrap().to_owned())
            .collect()
    }
}

/// An open stream, read as it comes.
struct Stream {
    body: Body,
    buffer: String,
}

impl Stream {
    async fn open(
        t: &TestApp,
        token: &str,
        query: &str,
        headers: &[(&str, &str)],
    ) -> Result<Stream, (StatusCode, Value)> {
        let mut request = Request::builder()
            .method("GET")
            .uri(format!("/api/events/stream{query}"))
            .header("authorization", format!("Bearer {token}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = t
            .app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        if status != StatusCode::OK {
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            return Err((
                status,
                serde_json::from_slice(&bytes).unwrap_or(Value::Null),
            ));
        }
        assert_eq!(
            response.headers()["content-type"].to_str().unwrap(),
            "text/event-stream"
        );
        Ok(Stream {
            body: response.into_body(),
            buffer: String::new(),
        })
    }

    /// The next event with a name, within `within`; `None` when none came
    /// or the stream ended.
    async fn next(&mut self, within: Duration) -> Option<Sse> {
        let until = Instant::now() + within;
        loop {
            if let Some(end) = self.buffer.find("\n\n") {
                let block: String = self.buffer.drain(..end + 2).collect();
                let (mut id, mut event, mut data) = (None, None, String::new());
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("id:") {
                        id = Some(v.trim().to_owned());
                    } else if let Some(v) = line.strip_prefix("event:") {
                        event = Some(v.trim().to_owned());
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push_str(v.trim_start());
                    }
                }
                // A comment that keeps the connection alive.
                let Some(event) = event else { continue };
                return Some(Sse { id, event, data });
            }
            let left = until.saturating_duration_since(Instant::now());
            match tokio::time::timeout(left, self.body.frame()).await {
                Ok(Some(Ok(frame))) => {
                    if let Some(bytes) = frame.data_ref() {
                        self.buffer.push_str(&String::from_utf8_lossy(bytes));
                    }
                }
                _ => return None,
            }
        }
    }

    /// The next change event.
    async fn change(&mut self) -> Sse {
        let event = self
            .next(Duration::from_secs(15))
            .await
            .expect("a change event");
        assert_eq!(event.event, "change", "{event:?}");
        event
    }
}

async fn warehouse(t: &TestApp, company: &str, code: &str) -> String {
    t.create(
        "warehouse",
        json!({ "company_id": company, "code": code, "name": code }),
    )
    .await
}

async fn rename(t: &TestApp, id: &str, name: &str) {
    let (status, body) = t
        .patch(
            &t.admin,
            &format!("/api/entities/warehouse/{id}"),
            json!({ "name": name }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

/// A device that reads every warehouse of `company`; its token and the
/// token's id.
async fn device(t: &TestApp, company: &str) -> (String, String, String) {
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.create",
            json!({ "code": "floor.screen", "name": "Floor screen" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    let role = t
        .create(
            "role",
            json!({ "name": "screen", "permissions": ["warehouse:read"] }),
        )
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "user.assign_role",
            json!({ "user_id": id, "role_id": role, "company_id": company }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.issue_token",
            json!({ "user_id": id, "name": "screen", "expires_in_days": 30 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (
        body["token"].as_str().unwrap().to_owned(),
        body["id"].as_str().unwrap().to_owned(),
        id,
    )
}

#[tokio::test]
async fn a_reader_sees_only_changes_to_what_they_may_read() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    let mine = warehouse(&t, &c.id, "W1").await;
    let theirs = warehouse(&t, &other.id, "W2").await;
    let reader = t
        .user_with_role("reader@example.com", &["warehouse:read"], &c.id)
        .await;

    let (status, _) = t.send("GET", "/api/events/stream", None, None, &[]).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let error = Stream::open(&t, &reader, "?resource=nothing_such", &[])
        .await
        .err()
        .unwrap();
    assert_eq!(error.0, StatusCode::UNPROCESSABLE_ENTITY, "{}", error.1);

    let mut stream = Stream::open(&t, &reader, "", &[]).await.ok().unwrap();
    // Another company's record first: never shown.
    rename(&t, &theirs, "Theirs").await;
    rename(&t, &mine, "Mine").await;
    let event = stream.change().await;
    assert_eq!(event.records(), std::slice::from_ref(&mine));
    let data = event.json();
    assert_eq!(data["topic"], "entity.update");
    assert_eq!(data["subjects"][0]["resource"], "warehouse");
    // Which record changed, never what changed.
    assert!(data.get("payload").is_none() && !event.data.contains("Mine"));
    assert_eq!(event.id.as_deref(), data["id"].as_str());
    assert!(
        stream.next(Duration::from_millis(1500)).await.is_none(),
        "nothing else is shown"
    );
    t.stop().await;
}

#[tokio::test]
async fn streams_filter_and_resume_after_the_last_event() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let w2 = warehouse(&t, &c.id, "W2").await;

    let mut all = Stream::open(&t, &t.admin, "", &[]).await.ok().unwrap();
    let mut second = Stream::open(&t, &t.admin, &format!("?record_id={w2}"), &[])
        .await
        .ok()
        .unwrap();
    let mut files = Stream::open(&t, &t.admin, "?topic=attachment.*&resource=warehouse", &[])
        .await
        .ok()
        .unwrap();
    rename(&t, &w1, "One").await;
    rename(&t, &w2, "Two").await;
    let first = all.change().await;
    assert_eq!(first.records(), std::slice::from_ref(&w1));
    let then = all.change().await;
    assert_eq!(then.records(), std::slice::from_ref(&w2));
    assert_eq!(second.change().await.records(), std::slice::from_ref(&w2));
    drop(all);

    // An attachment touches its record: a screen on the record learns of it.
    let (status, body) = t
        .command(
            &t.admin,
            "attachment.add",
            json!({ "resource": "warehouse", "record_id": w1, "name": "photo.jpg",
                    "content": "bytes" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let file = files.change().await;
    assert_eq!(file.json()["topic"], "attachment.add");
    assert_eq!(
        file.records(),
        std::slice::from_ref(&w1),
        "an attachment is not itself shown"
    );

    // Reconnected after the second change: what came since.
    let last = then.id.unwrap();
    let mut resumed = Stream::open(&t, &t.admin, "", &[("last-event-id", &last)])
        .await
        .ok()
        .unwrap();
    assert_eq!(resumed.change().await.json()["topic"], "attachment.add");
    let mut resumed = Stream::open(
        &t,
        &t.admin,
        &format!("?last_event_id={}", first.id.unwrap()),
        &[],
    )
    .await
    .ok()
    .unwrap();
    assert_eq!(resumed.change().await.records(), std::slice::from_ref(&w2));
    t.stop().await;
}

#[tokio::test]
async fn a_revoked_token_ends_its_stream_at_once() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let w1 = warehouse(&t, &c.id, "W1").await;
    let (screen, token_id, _) = device(&t, &c.id).await;

    let mut stream = Stream::open(&t, &screen, "", &[]).await.ok().unwrap();
    rename(&t, &w1, "One").await;
    assert_eq!(stream.change().await.records(), std::slice::from_ref(&w1));

    let (status, body) = t
        .command(
            &t.admin,
            "auth.revoke_token",
            json!({ "token_id": token_id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    rename(&t, &w1, "Two").await;
    // No change is shown on the revoked token: the stream closes.
    match stream.next(Duration::from_secs(15)).await {
        None => {}
        Some(event) => assert_eq!(event.event, "closed", "{event:?}"),
    }
    assert!(stream.next(Duration::from_secs(2)).await.is_none());
    t.stop().await;
}

#[tokio::test]
async fn an_open_stream_holds_a_place_among_requests_in_flight() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let (screen, _, screen_id) = device(&t, &c.id).await;
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": screen_id, "max_concurrent": 1 }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let stream = Stream::open(&t, &screen, "", &[]).await.ok().unwrap();
    let (status, _) = t.get(&screen, "/api/meta").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    // Closed: the place is free again once the server notices.
    drop(stream);
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let (status, _) = t.get(&screen, "/api/meta").await;
        if status == StatusCode::OK {
            break;
        }
        assert!(
            Instant::now() < until,
            "the stream's place was not given back"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // A client policy that names its commands names the stream too.
    let (status, body) = t
        .command(
            &t.admin,
            "service_principal.set_policy",
            json!({ "user_id": screen_id, "allowed_commands": ["entity.*"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let error = Stream::open(&t, &screen, "", &[]).await.err().unwrap();
    assert_eq!(error.0, StatusCode::FORBIDDEN, "{}", error.1);
    t.stop().await;
}

#[tokio::test]
async fn an_event_names_only_the_records_its_reader_may_read() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let other = t.company("OTHER", "USD").await;
    let mine = warehouse(&t, &c.id, "W1").await;
    let theirs = warehouse(&t, &other.id, "W2").await;
    let reader = t
        .user_with_role("reader@example.com", &["warehouse:read"], &c.id)
        .await;
    let mut stream = Stream::open(&t, &t.admin, "", &[]).await.ok().unwrap();
    let mut mine_only = Stream::open(&t, &reader, "", &[]).await.ok().unwrap();

    // One change that touched a record of each company.
    let mut tx = t.pool.begin().await.unwrap();
    let audit = uuid::Uuid::now_v7();
    sqlx::query(
        "INSERT INTO audit_log (id, user_id, command, input)
         VALUES ($1, (SELECT id FROM app_user LIMIT 1), 'probe.both', '{}')",
    )
    .bind(audit)
    .execute(&mut *tx)
    .await
    .unwrap();
    for record in [&mine, &theirs] {
        sqlx::query(
            "INSERT INTO audit_subject (audit_id, resource, record_id)
             VALUES ($1, 'warehouse', $2::uuid)",
        )
        .bind(audit)
        .bind(record)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO outbox_event (id, topic, payload, audit_id)
         VALUES ($1, 'probe.both', '{}', $2)",
    )
    .bind(uuid::Uuid::now_v7())
    .bind(audit)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut both = stream.change().await.records();
    both.sort();
    let mut expected = vec![mine.clone(), theirs.clone()];
    expected.sort();
    assert_eq!(both, expected);
    // The reader learns of the change to their record, and of nothing else.
    let event = mine_only.change().await;
    assert_eq!(event.records(), std::slice::from_ref(&mine));
    assert!(!event.data.contains(&theirs), "{}", event.data);
    t.stop().await;
}
