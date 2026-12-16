//! Live updates: the outbox, as a reader may see it.
//!
//! A screen that shows records (a floor screen, a list someone keeps open)
//! learns of changes without asking again and again. The HTTP layer streams
//! them as server-sent events (`GET /api/events/stream`); this module says
//! what each subscriber may see.
//!
//! - **From the outbox.** Every committed change writes an event, and
//!   the event is linked to the audit record of its command, and through
//!   it to the records the command touched (`audit_subject`).
//! - **Only what the reader may read.** An event is shown only when the
//!   reader may read at least one record it touched, by the same rules as
//!   reading that record (its company, its row rules, a device's and its
//!   person's both). It names only the records the reader may read, and
//!   carries nothing else of the change: no input, no output. A screen
//!   reads the record again, through the API, which withholds what the
//!   reader may not see. An event that touched no record of an entity or a
//!   document is shown to nobody.
//! - **Checked in batches.** The events of one poll are checked together:
//!   one query per resource for all the records they touched, whatever the
//!   number of events.
//! - **In id order, with a margin.** Event ids are time-ordered, made just
//!   before commit. A transaction that commits late can commit an event
//!   with an id below one already shown; a stream therefore looks back a
//!   margin ([`LAG`]) behind the newest id it showed, and remembers which
//!   ids in that margin it showed. A stream resumed after an id
//!   (`Last-Event-ID`) starts strictly after it, and at most
//!   [`MAX_RESUME`] back: a client away longer reads its screen again.
//! - **The margin is a margin.** An event whose transaction commits more
//!   than [`LAG`] after its id was made (a command that ran that long
//!   after writing its event, a server paused) can be missed by a stream
//!   that was open then. Commands write their event last, just before
//!   commit, so this takes a stall of the server or the database; a screen
//!   that must not miss a change reads again now and then, or on
//!   reconnecting. Ordering by commit (a sequence assigned at commit)
//!   would close the gap, at the cost of a lock every command takes.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use erpcraft_core::Result;
use schemars::JsonSchema;
use serde::Serialize;
use uuid::Uuid;

use crate::command::Ctx;
use crate::{Actor, Kernel};

/// How far behind the newest event a stream looks again for events that
/// committed late.
pub const LAG: std::time::Duration = std::time::Duration::from_secs(30);
/// How far back a stream resumed after an id (`Last-Event-ID`) looks, at
/// most: an older id resumes from this far back.
pub const MAX_RESUME: std::time::Duration = std::time::Duration::from_secs(24 * 3600);
/// The most events one poll reads.
pub const BATCH: i64 = 500;
/// The name a client policy's `allowed_commands` must allow for the client
/// to open a stream, as if it were a command.
pub const STREAM: &str = "events.stream";

/// What a stream is limited to. Empty: no limit of that kind.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Only events that touched a record of these entities or document
    /// types.
    pub resources: Vec<String>,
    /// Only events that touched one of these records.
    pub record_ids: Vec<Uuid>,
    /// Only events of these topics: names, or patterns as a client policy
    /// takes them (`sales_order.*`, `*.update`).
    pub topics: Vec<String>,
}

/// A record an event touched.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, JsonSchema)]
pub struct Subject {
    pub resource: String,
    pub record_id: Uuid,
}

/// An event as a stream shows it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LiveEvent {
    pub id: Uuid,
    pub created_at: DateTime<Utc>,
    /// The command that made the change, or the module's event.
    pub topic: String,
    /// The records it touched that the reader may read.
    pub subjects: Vec<Subject>,
}

/// An event as read, before it is checked.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Raw {
    pub id: Uuid,
    pub created_at: DateTime<Utc>,
    pub topic: String,
    #[sqlx(json)]
    pub subjects: Vec<(String, Uuid)>,
}

/// The lowest id an event made `margin` before the event `id` can have:
/// ids are UUIDv7, whose first 48 bits are milliseconds since 1970.
pub fn floor(id: Uuid, margin: std::time::Duration) -> Uuid {
    let bytes = id.as_bytes();
    let mut millis = [0u8; 8];
    millis[2..].copy_from_slice(&bytes[..6]);
    let at = u64::from_be_bytes(millis).saturating_sub(margin.as_millis() as u64);
    floor_at(at)
}

/// The lowest UUIDv7 of the millisecond `millis`.
fn floor_at(millis: u64) -> Uuid {
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    bytes[6] = 0x70;
    bytes[8] = 0x80;
    Uuid::from_bytes(bytes)
}

/// What one poll read.
#[derive(Debug, Default)]
pub struct Polled {
    /// The events that match the filter, oldest first.
    pub events: Vec<Raw>,
    /// The highest id read, matching or not.
    pub last: Option<Uuid>,
    /// The poll read as many events as it reads at once: there are more.
    pub full: bool,
}

/// Events after `after`, oldest first, that match `filter`, with the
/// records each touched. Not yet checked for the reader: see [`visible`].
pub async fn poll(kernel: &Kernel, filter: &Filter, after: Uuid) -> Result<Polled> {
    let resources = (!filter.resources.is_empty()).then_some(&filter.resources);
    let records = (!filter.record_ids.is_empty()).then_some(&filter.record_ids);
    let rows: Vec<Raw> = sqlx::query_as(
        "SELECT e.id, e.created_at, e.topic,
                COALESCE((SELECT jsonb_agg(jsonb_build_array(s.resource, s.record_id))
                          FROM audit_subject s WHERE s.audit_id = e.audit_id), '[]') AS subjects
         FROM outbox_event e
         WHERE e.id > $1 AND e.audit_id IS NOT NULL
           AND (($2::text[] IS NULL AND $3::uuid[] IS NULL) OR EXISTS (
                SELECT 1 FROM audit_subject s WHERE s.audit_id = e.audit_id
                  AND ($2::text[] IS NULL OR s.resource = ANY($2))
                  AND ($3::uuid[] IS NULL OR s.record_id = ANY($3))))
         ORDER BY e.id LIMIT $4",
    )
    .bind(after)
    .bind(resources)
    .bind(records)
    .bind(BATCH)
    .fetch_all(kernel.pool())
    .await?;
    let full = rows.len() as i64 >= BATCH;
    let last = rows.last().map(|raw| raw.id);
    let events = rows
        .into_iter()
        .filter(|raw| {
            filter.topics.is_empty()
                || filter
                    .topics
                    .iter()
                    .any(|p| crate::authz::command_matches(p, &raw.topic))
        })
        .collect();
    Ok(Polled { events, last, full })
}

/// Where a stream stands: what to read next, and which events of the
/// margin it already showed.
#[derive(Debug, Clone)]
pub struct Cursor {
    /// Read events above this id.
    after: Uuid,
    /// Show no event at or below this id: where a resumed stream left off,
    /// or the moment a new one opened.
    start: Uuid,
    /// The ids shown that are still within the margin.
    shown: BTreeSet<Uuid>,
}

impl Cursor {
    /// A stream that resumes after the event `resume` (at most
    /// [`MAX_RESUME`] back), or, without one, starts with the events
    /// committed from now on.
    pub fn new(resume: Option<Uuid>) -> Cursor {
        let now = Utc::now().timestamp_millis().max(0) as u64;
        let oldest = floor_at(now.saturating_sub(MAX_RESUME.as_millis() as u64));
        let start = resume.map_or_else(|| floor_at(now), |resume| resume.max(oldest));
        Cursor {
            after: floor(start, LAG),
            start,
            shown: BTreeSet::new(),
        }
    }

    /// The id to read after.
    pub fn after(&self) -> Uuid {
        self.after
    }

    /// Of what a poll read, the events this stream has not taken yet;
    /// and move on.
    pub fn take(&mut self, polled: Polled) -> Vec<Raw> {
        let fresh: Vec<Raw> = polled
            .events
            .into_iter()
            .filter(|raw| raw.id > self.start && !self.shown.contains(&raw.id))
            .collect();
        if let Some(last) = polled.last {
            // Behind by a full batch: on to the next batch, without the
            // margin, or the same batch would be read again and again.
            let next = if polled.full { last } else { floor(last, LAG) };
            self.after = self.after.max(next);
        }
        for raw in &fresh {
            self.shown.insert(raw.id);
        }
        let after = self.after;
        self.shown.retain(|id| *id > after);
        fresh
    }
}

/// Of `events`, those `actor` may see, each naming only the records the
/// actor may read (and, with a filter by resource or record, only those it
/// asked for). The records are checked once per resource for all events.
pub async fn visible(
    kernel: &Kernel,
    actor: &Actor,
    filter: &Filter,
    events: Vec<Raw>,
) -> Result<Vec<LiveEvent>> {
    let registry = kernel.registry();
    let mut wanted: BTreeMap<&str, BTreeSet<Uuid>> = BTreeMap::new();
    for event in &events {
        for (resource, id) in &event.subjects {
            wanted.entry(resource.as_str()).or_default().insert(*id);
        }
    }
    let mut conn = kernel.pool().acquire().await?;
    let mut ctx = Ctx::internal(&mut conn, actor, kernel, STREAM);
    let mut readable: BTreeSet<(String, Uuid)> = BTreeSet::new();
    for (resource, ids) in wanted {
        let ids: Vec<Uuid> = ids.into_iter().collect();
        let found = if registry.entity(resource).is_ok() {
            crate::entity::reachable_ids(&mut ctx, resource, "read", &ids).await?
        } else if registry.doc_type(resource).is_ok() {
            // Documents of this type only: a subject names its type.
            let typed: Vec<Uuid> =
                sqlx::query_scalar("SELECT id FROM document WHERE id = ANY($1) AND doc_type = $2")
                    .bind(&ids)
                    .bind(resource)
                    .fetch_all(&mut *ctx.conn)
                    .await?;
            crate::document::reachable(&mut ctx, "read", &typed).await?
        } else if crate::record_type::is_type_name(resource) {
            crate::record_type::reachable(&mut ctx, resource, "read", &ids).await?
        } else {
            // Not a record anyone reads as such: an attachment, a payload.
            BTreeSet::new()
        };
        readable.extend(found.into_iter().map(|id| (resource.to_owned(), id)));
    }
    Ok(events
        .into_iter()
        .filter_map(|event| {
            let subjects: Vec<Subject> = event
                .subjects
                .into_iter()
                .filter(|subject| readable.contains(subject))
                .filter(|(resource, id)| {
                    (filter.resources.is_empty() || filter.resources.contains(resource))
                        && (filter.record_ids.is_empty() || filter.record_ids.contains(id))
                })
                .map(|(resource, record_id)| Subject {
                    resource,
                    record_id,
                })
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            (!subjects.is_empty()).then_some(LiveEvent {
                id: event.id,
                created_at: event.created_at,
                topic: event.topic,
                subjects,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_floor_is_below_every_id_of_its_millisecond() {
        let id = Uuid::now_v7();
        let same = floor(id, std::time::Duration::ZERO);
        assert!(same <= id);
        assert_eq!(same.get_version_num(), 7);
        let earlier = floor(id, std::time::Duration::from_secs(30));
        assert!(earlier < same);
        let later = Uuid::now_v7();
        assert!(floor(later, std::time::Duration::ZERO) <= later);
    }

    #[test]
    fn a_resumed_stream_looks_back_a_day_at_most() {
        let long_ago = floor_at(1_000);
        let cursor = Cursor::new(Some(long_ago));
        let day = floor(
            Uuid::now_v7(),
            MAX_RESUME + std::time::Duration::from_secs(60),
        );
        assert!(cursor.start > day, "an id from long ago resumes a day back");
        let recent = Uuid::now_v7();
        assert_eq!(Cursor::new(Some(recent)).start, recent);
    }
}
