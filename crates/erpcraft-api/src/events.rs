//! Live updates: `GET /api/events/stream`, server-sent events of the
//! changes the caller may read (see [`erpcraft_kernel::live`]).
//!
//! Each event is `event: change`, its id the outbox event's, its data
//! `{id, created_at, topic, subjects: [{resource, record_id}]}`: which
//! records changed, never what changed. A screen reads them again. Query
//! parameters narrow the stream, each a comma-separated list or repeated:
//! `resource` (entities or document types), `record_id`, `topic` (command
//! names or patterns such as `sales_order.*`). A client that reconnects
//! sends `Last-Event-ID` (or `?last_event_id=`) and gets what came after,
//! from at most a day back ([`live::MAX_RESUME`]).
//!
//! The stream is let in through the client policy's gate like any request,
//! and holds its place among the caller's requests in flight until it
//! closes. The caller's credential and rights are read again before any
//! event is sent and at least every ten seconds: a revoked token, a
//! deactivated user, a removed role end or narrow the stream at once.

use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{LazyLock, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use erpcraft_kernel::{Error, Kernel, Uuid, live};
use serde_json::json;
use tokio::sync::mpsc;

use super::{Address, ApiError, Signed, admit};

/// How often an open stream looks for new events.
const POLL: Duration = Duration::from_millis(500);
/// How long a stream that is behind waits between two batches.
const CATCH_UP: Duration = Duration::from_millis(50);
/// How often an open stream reads the caller's credential and rights again
/// when nothing happens.
const RECHECK: Duration = Duration::from_secs(10);
/// The most streams one user holds open on one server process.
pub const MAX_STREAMS_PER_USER: u32 = 8;
/// The most values one filter takes.
const MAX_FILTER_VALUES: usize = 100;

/// Streams open, per user, on this process.
static OPEN: LazyLock<Mutex<HashMap<Uuid, u32>>> = LazyLock::new(Default::default);

/// One open stream of a user, counted until dropped.
struct Slot(Uuid);

impl Slot {
    fn take(user: Uuid) -> Option<Slot> {
        let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
        let count = open.entry(user).or_default();
        if *count >= MAX_STREAMS_PER_USER {
            return None;
        }
        *count += 1;
        Some(Slot(user))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(count) = open.get_mut(&self.0) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                open.remove(&self.0);
            }
        }
    }
}

/// The events a stream's task sends, as a stream for [`Sse`].
struct Outgoing(mpsc::Receiver<Result<Event, Infallible>>);

impl futures_core::Stream for Outgoing {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

/// Read a stream's filter and resume point from its query and headers.
fn parse(
    kernel: &Kernel,
    query: Vec<(String, String)>,
    headers: &HeaderMap,
) -> Result<(live::Filter, Option<Uuid>), Error> {
    let mut filter = live::Filter::default();
    let mut resume = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(|v| {
            Uuid::parse_str(v)
                .map_err(|_| Error::validation("Last-Event-ID must be an event id the stream sent"))
        })
        .transpose()?;
    for (key, value) in query {
        let values = value.split(',').map(str::trim).filter(|v| !v.is_empty());
        match key.as_str() {
            "resource" => {
                for resource in values {
                    let registry = kernel.registry();
                    if registry.entity(resource).is_err() && registry.doc_type(resource).is_err() {
                        return Err(Error::field(
                            "resource",
                            format!("'{resource}' is not an entity or a document type"),
                        ));
                    }
                    filter.resources.push(resource.to_owned());
                }
            }
            "record_id" => {
                for id in values {
                    filter.record_ids.push(
                        Uuid::parse_str(id).map_err(|_| {
                            Error::field("record_id", format!("'{id}' is not an id"))
                        })?,
                    );
                }
            }
            "topic" => {
                for topic in values {
                    erpcraft_kernel::authz::check_command_pattern(topic)
                        .map_err(|why| Error::field("topic", why))?;
                    filter.topics.push(topic.to_owned());
                }
            }
            "last_event_id" => {
                resume = Some(Uuid::parse_str(value.trim()).map_err(|_| {
                    Error::field("last_event_id", "must be an event id the stream sent")
                })?);
            }
            // The language of error messages, as for every route.
            "locale" => {}
            other => {
                return Err(Error::validation(format!(
                    "'{other}' is not a filter of the event stream: resource, record_id, topic \
                     or last_event_id"
                )));
            }
        }
    }
    if [
        filter.resources.len(),
        filter.record_ids.len(),
        filter.topics.len(),
    ]
    .iter()
    .any(|n| *n > MAX_FILTER_VALUES)
    {
        return Err(Error::validation(format!(
            "a filter of the event stream takes at most {MAX_FILTER_VALUES} values"
        )));
    }
    Ok((filter, resume))
}

/// `GET /api/events/stream`.
pub(crate) async fn stream(
    State(kernel): State<Kernel>,
    Signed(actor): Signed,
    Address(address): Address,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let refuse = |error: Error| ApiError(error).into_response();
    actor.require_command(live::STREAM).map_err(refuse)?;
    let (filter, resume) = parse(&kernel, query, &headers).map_err(refuse)?;
    let permit = admit(&kernel, &actor, address, 1).await?;
    let Some(slot) = Slot::take(actor.user_id) else {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": {
                "code": "too_many_requests",
                "message": format!(
                    "a user holds at most {MAX_STREAMS_PER_USER} event streams open at once"
                ),
            }})),
        )
            .into_response());
    };

    let (sender, receiver) = mpsc::channel(64);
    tokio::spawn(async move {
        // Held while the stream is open.
        let _permit = permit;
        let _slot = slot;
        run(kernel, actor, headers, filter, resume, sender).await;
    });
    Ok(Sse::new(Outgoing(receiver))
        .keep_alive(KeepAlive::default())
        .into_response())
}

/// Look for events and send those the caller may see, until the caller
/// goes or may no longer.
async fn run(
    kernel: Kernel,
    mut actor: erpcraft_kernel::Actor,
    headers: HeaderMap,
    filter: live::Filter,
    resume: Option<Uuid>,
    sender: mpsc::Sender<Result<Event, Infallible>>,
) {
    let mut cursor = live::Cursor::new(resume);
    let mut checked = Instant::now();
    loop {
        if sender.is_closed() {
            return;
        }
        let polled = match live::poll(&kernel, &filter, cursor.after()).await {
            Ok(polled) => polled,
            Err(error) => {
                tracing::warn!(%error, "an event stream could not read the outbox");
                tokio::time::sleep(POLL * 4).await;
                continue;
            }
        };
        let behind = polled.full;
        let fresh = cursor.take(polled);
        // The credential and the rights as they are now: nothing is sent on
        // a revoked token or with rights taken away.
        if !fresh.is_empty() || checked.elapsed() >= RECHECK {
            match super::authenticate(&kernel, &headers).await {
                Ok(now) if now.user_id == actor.user_id && now.may_run(live::STREAM) => {
                    actor = now;
                    checked = Instant::now();
                }
                _ => {
                    let _ = sender
                        .send(Ok(Event::default()
                            .event("closed")
                            .data("the credential no longer lets this stream through")))
                        .await;
                    return;
                }
            }
        }
        if !fresh.is_empty() {
            match live::visible(&kernel, &actor, &filter, fresh).await {
                Ok(events) => {
                    for event in events {
                        let sse = Event::default()
                            .id(event.id.to_string())
                            .event("change")
                            .json_data(&event);
                        let Ok(sse) = sse else { continue };
                        if sender.send(Ok(sse)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "an event stream could not check what its caller may read");
                }
            }
        }
        // Behind, it reads on at once, but still yields between batches,
        // so that a stream catching up does not hold a connection in a
        // tight loop.
        tokio::time::sleep(if behind { CATCH_UP } else { POLL }).await;
    }
}
