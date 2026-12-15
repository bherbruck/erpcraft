//! Removing what is only useful for a while.
//!
//! No table cleaned here is a record of the business: the audit log
//! and the ledgers are, and they are never cleaned.

use erpcraft_core::Result;

use crate::Kernel;

/// How long to keep things, in hours.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    /// Idempotency keys. A retry with a key older than this runs the
    /// command again, so this must exceed the longest time a caller keeps
    /// retrying. A client policy's `idempotency_hours` overrides it for
    /// the keys of that client.
    pub idempotency_hours: i32,
    /// Events every subscriber has handled.
    pub published_event_hours: i32,
    /// The record of schedules' runs (what each run did is in the audit
    /// log, which is kept).
    pub schedule_run_hours: i32,
    /// The log of wires' runs that are done (what each run did is in the
    /// audit log). A run that failed and waits for a person, or that will
    /// be tried again, is kept however old.
    pub wire_run_hours: i32,
}

impl Default for Retention {
    /// One day for keys, thirty days for delivered events.
    fn default() -> Self {
        Retention {
            idempotency_hours: 24,
            published_event_hours: 24 * 30,
            schedule_run_hours: 24 * 90,
            wire_run_hours: 24 * 90,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Cleaned {
    pub idempotency_keys: u64,
    pub events: u64,
    pub schedule_runs: u64,
    pub wire_runs: u64,
}

/// Delete expired idempotency keys, old delivered events and old records
/// of schedules' and wires' runs.
pub async fn clean(kernel: &Kernel, retention: Retention) -> Result<Cleaned> {
    // A key whose caller's client policy says how long it is kept carries
    // its own expiry; any other is kept as long as `retention` says.
    let idempotency_keys = sqlx::query(
        "DELETE FROM idempotency_key
         WHERE expires_at < now()
            OR (expires_at IS NULL AND created_at < now() - make_interval(hours => $1))",
    )
    .bind(retention.idempotency_hours)
    .execute(kernel.pool())
    .await?
    .rows_affected();
    let events = sqlx::query(
        "DELETE FROM outbox_event
         WHERE published_at IS NOT NULL AND published_at < now() - make_interval(hours => $1)",
    )
    .bind(retention.published_event_hours)
    .execute(kernel.pool())
    .await?
    .rows_affected();
    let schedule_runs = sqlx::query(
        "DELETE FROM schedule_run WHERE started_at < now() - make_interval(hours => $1)",
    )
    .bind(retention.schedule_run_hours)
    .execute(kernel.pool())
    .await?
    .rows_affected();
    let wire_runs = sqlx::query(
        "DELETE FROM wire_run
         WHERE status IN ('ok', 'approval', 'refused', 'skipped')
           AND started_at < now() - make_interval(hours => $1)",
    )
    .bind(retention.wire_run_hours)
    .execute(kernel.pool())
    .await?
    .rows_affected();
    Ok(Cleaned {
        idempotency_keys,
        events,
        schedule_runs,
        wire_runs,
    })
}
