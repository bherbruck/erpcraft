//! Work a module does by itself at an interval: polling a mailbox,
//! retrying a send. A job declares how often it runs at most
//! ([`Job::every`]); the server's background task asks [`run_due`] on each
//! pass, and each job runs on one server at a time: its row in `job_run`
//! is locked while it runs, and another server skips it.
//!
//! A job runs with the kernel only, as no one. What it changes it changes
//! through commands run as a named user (`authz::load_actor` and
//! `command::execute`), so the change is authorised and audited as that
//! user's.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::{Kernel, Result};

#[async_trait]
pub trait Job: Send + Sync + 'static {
    /// Lowercase, dotted: `edi.poll`.
    fn name(&self) -> &'static str;

    /// How often the job runs at most.
    fn every(&self) -> Duration;

    async fn run(&self, kernel: &Kernel) -> Result<()>;
}

/// What [`run_due`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Ran {
    pub ran: Vec<&'static str>,
    pub failed: Vec<&'static str>,
}

/// Run every job that is due and that no other server is running. A job
/// that fails or panics is recorded and does not stop the others.
pub async fn run_due(kernel: &Kernel) -> Result<Ran> {
    let mut ran = Ran::default();
    let jobs: Vec<Arc<dyn Job>> = kernel.registry().jobs().to_vec();
    for job in jobs {
        let name = job.name();
        sqlx::query("INSERT INTO job_run (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
            .bind(name)
            .execute(kernel.pool())
            .await?;
        let mut tx = kernel.pool().begin().await?;
        let due: Option<String> = sqlx::query_scalar(
            "SELECT name FROM job_run
             WHERE name = $1
               AND (last_started_at IS NULL
                    OR last_started_at <= now() - make_interval(secs => $2))
             FOR NO KEY UPDATE SKIP LOCKED",
        )
        .bind(name)
        .bind(job.every().as_secs_f64())
        .fetch_optional(&mut *tx)
        .await?;
        if due.is_none() {
            tx.rollback().await?;
            continue;
        }
        sqlx::query("UPDATE job_run SET last_started_at = now() WHERE name = $1")
            .bind(name)
            .execute(&mut *tx)
            .await?;
        // Its own task, so a panic costs this run only.
        let outcome = tokio::spawn({
            let (job, kernel) = (job.clone(), kernel.clone());
            async move { job.run(&kernel).await }
        })
        .await;
        let error = match outcome {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(panic) => Some(format!("the job panicked: {panic}")),
        };
        if let Some(error) = &error {
            tracing::error!(job = name, %error, "a background job failed");
            ran.failed.push(name);
        } else {
            ran.ran.push(name);
        }
        sqlx::query(
            "UPDATE job_run SET last_finished_at = now(), last_error = $2, runs = runs + 1
             WHERE name = $1",
        )
        .bind(name)
        .bind(&error)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    Ok(ran)
}
