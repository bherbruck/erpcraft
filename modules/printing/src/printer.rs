//! Label printers and print jobs.
//!
//! A `label_printer` is reached through a [`Driver`], chosen by the
//! printer's kind:
//!
//! - `zpl_tcp`: raw ZPL to a network label printer's port (9100 to 9109).
//!   The printer's host goes through the installation's egress rules
//!   ([`erpcraft_kernel::egress`]) as every outbound address does: a
//!   printer on the private network is reached only when the operator
//!   opened its range in `ERPCRAFT_EGRESS_ALLOW`. No other port, and no
//!   other kind of address, is ever connected to.
//! - `spool`: nothing is sent. The job keeps its bytes, and a browser or a
//!   print agent fetches them with `print_job.get` and prints them.
//!
//! Tests and installations add drivers with [`register_driver`] (a test
//! double that keeps what it is sent, a print agent).
//!
//! A `print_job` is queued by the command that makes it and sent after
//! that command commits, by the `printing.send` job (or [`send_due`]). A
//! send that fails is tried again later, up to [`MAX_ATTEMPTS`] times,
//! then the job is `failed` until `print_job.retry`.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

use erpcraft_kernel::{Kernel, Result, async_trait};
use uuid::Uuid;

/// The ports a raw printer listens on.
pub const PORTS: std::ops::RangeInclusive<i32> = 9100..=9109;
/// How often a job is tried before it is failed.
pub const MAX_ATTEMPTS: i32 = 5;
/// How long a connection and a send may take.
const TIMEOUT: Duration = Duration::from_secs(10);
/// How many jobs one pass sends at most.
const BATCH: i64 = 20;

/// A printer, as a driver sees it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Printer {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub kind: String,
    pub host: Option<String>,
    pub port: Option<i32>,
}

/// What to print.
#[derive(Debug, Clone)]
pub struct Payload {
    pub job_id: Uuid,
    /// `zpl` or `pdf`.
    pub content_type: String,
    pub data: Vec<u8>,
    pub copies: i32,
}

/// How a kind of printer is reached.
#[async_trait]
pub trait Driver: Send + Sync + 'static {
    /// The content types it prints: `zpl`, `pdf`.
    fn accepts(&self) -> &'static [&'static str];

    /// Whether `printer` is set up so that it can be reached: a host, a
    /// port. The words go to whoever saved it.
    fn check(&self, _host: Option<&str>, _port: Option<i32>) -> std::result::Result<(), String> {
        Ok(())
    }

    /// Send it. An error is kept on the job and the send tried again.
    async fn send(
        &self,
        kernel: &Kernel,
        printer: &Printer,
        payload: &Payload,
    ) -> std::result::Result<(), String>;
}

type Drivers = RwLock<HashMap<String, Arc<dyn Driver>>>;

fn drivers() -> &'static Drivers {
    static DRIVERS: OnceLock<Drivers> = OnceLock::new();
    DRIVERS.get_or_init(|| {
        let mut map: HashMap<String, Arc<dyn Driver>> = HashMap::new();
        map.insert("zpl_tcp".into(), Arc::new(ZplTcp));
        map.insert("spool".into(), Arc::new(Spool));
        RwLock::new(map)
    })
}

/// Add a kind of printer. The built-in kinds (`zpl_tcp`, `spool`) cannot
/// be replaced. `kind` is a lowercase identifier.
pub fn register_driver(kind: &str, driver: Arc<dyn Driver>) -> std::result::Result<(), String> {
    let ident = kind.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && kind
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && kind.len() <= 32;
    if !ident {
        return Err(format!("'{kind}' is not a lowercase identifier"));
    }
    if matches!(kind, "zpl_tcp" | "spool") {
        return Err(format!("'{kind}' is built in"));
    }
    drivers()
        .write()
        .expect("the driver list is not poisoned")
        .insert(kind.to_owned(), driver);
    Ok(())
}

/// The driver of a kind of printer.
pub fn driver(kind: &str) -> Option<Arc<dyn Driver>> {
    drivers()
        .read()
        .expect("the driver list is not poisoned")
        .get(kind)
        .cloned()
}

/// The kinds of printer there are drivers for.
pub fn kinds() -> Vec<String> {
    let mut kinds: Vec<String> = drivers()
        .read()
        .expect("the driver list is not poisoned")
        .keys()
        .cloned()
        .collect();
    kinds.sort();
    kinds
}

/// Keeps the bytes on the job, for a browser or an agent to fetch.
struct Spool;

#[async_trait]
impl Driver for Spool {
    fn accepts(&self) -> &'static [&'static str] {
        &["zpl", "pdf"]
    }

    async fn send(&self, _: &Kernel, _: &Printer, _: &Payload) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Raw ZPL over TCP, through the egress rules.
struct ZplTcp;

/// Whether `host` is a host name or an address, and nothing else.
fn plain_host(host: &str) -> bool {
    if host.parse::<IpAddr>().is_ok() {
        return true;
    }
    matches!(
        erpcraft_kernel::egress::Entry::parse(host),
        Ok(erpcraft_kernel::egress::Entry::Host(_))
    )
}

#[async_trait]
impl Driver for ZplTcp {
    fn accepts(&self) -> &'static [&'static str] {
        &["zpl"]
    }

    fn check(&self, host: Option<&str>, port: Option<i32>) -> std::result::Result<(), String> {
        let host = host.map(str::trim).filter(|h| !h.is_empty());
        let Some(host) = host else {
            return Err("a zpl_tcp printer needs its host".into());
        };
        if !plain_host(host) {
            return Err(format!("'{host}' is not a host name or an address"));
        }
        if !PORTS.contains(&port.unwrap_or(9100)) {
            return Err(format!(
                "a raw printer port is {} to {}",
                PORTS.start(),
                PORTS.end()
            ));
        }
        Ok(())
    }

    async fn send(
        &self,
        kernel: &Kernel,
        printer: &Printer,
        payload: &Payload,
    ) -> std::result::Result<(), String> {
        use tokio::io::AsyncWriteExt;
        let host = printer.host.as_deref().unwrap_or_default().trim();
        let port = printer.port.unwrap_or(9100);
        self.check(Some(host), Some(port))?;
        let port = u16::try_from(port).map_err(|_| "the port is out of range".to_owned())?;
        let policy = erpcraft_kernel::egress::Policy::load(
            kernel,
            &erpcraft_kernel::egress::env_list(),
            false,
        )
        .await
        .map_err(|e| e.to_string())?;
        let literal = host.parse::<IpAddr>().is_ok();
        let addresses: Vec<std::net::SocketAddr> =
            tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((host, port)))
                .await
                .map_err(|_| format!("looking up {host} took too long"))?
                .map_err(|e| format!("{host} cannot be found: {e}"))?
                .collect();
        if addresses.is_empty() {
            return Err(format!("{host} has no address"));
        }
        // Every address the name leads to must be allowed, so that a name
        // cannot pass with one address and be reached at another.
        let name = (!literal).then_some(host);
        if let Some(denied) = addresses.iter().find(|a| !policy.permits(name, a.ip())) {
            return Err(format!(
                "{} is not allowed by the egress rules (ERPCRAFT_EGRESS_ALLOW)",
                denied.ip()
            ));
        }
        let mut stream =
            tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect(&addresses[..]))
                .await
                .map_err(|_| format!("connecting to {host} took too long"))?
                .map_err(|e| format!("{host} cannot be reached: {e}"))?;
        let copies = payload.copies.clamp(1, 999);
        tokio::time::timeout(TIMEOUT, async {
            for _ in 0..copies {
                stream.write_all(&payload.data).await?;
            }
            stream.flush().await?;
            stream.shutdown().await
        })
        .await
        .map_err(|_| format!("sending to {host} took too long"))?
        .map_err(|e| format!("sending to {host} failed: {e}"))?;
        Ok(())
    }
}

/// When a job that failed `attempts` times is tried again: 30 seconds,
/// doubling, at most an hour.
pub fn backoff(attempts: i32) -> Duration {
    let secs = 30u64.saturating_mul(1u64 << attempts.clamp(0, 7) as u32);
    Duration::from_secs(secs.min(3600))
}

/// How long a claim on a job holds: longer than a lookup, a connection
/// and a send together take.
pub const CLAIM: Duration = Duration::from_secs(60);

/// A job claimed for sending.
type Claimed = (Uuid, Uuid, String, Vec<u8>, i32, i32);

/// Claim the next due job, in a transaction of its own: a queued job whose
/// time has come, or one left 'sending' by a server that stopped before it
/// recorded the result (not confirmed sent, so it is sent again). The claim
/// counts as an attempt.
async fn claim(kernel: &Kernel) -> Result<Option<Claimed>> {
    // A job that ran out of attempts while claimed is not tried again.
    sqlx::query(
        "UPDATE print_job SET status = 'failed', claimed_until = NULL,
                last_error = 'the server stopped while sending it; it may have printed'
         WHERE status = 'sending' AND claimed_until < now() AND attempts >= $1",
    )
    .bind(MAX_ATTEMPTS)
    .execute(kernel.pool())
    .await?;
    Ok(sqlx::query_as(
        "UPDATE print_job SET status = 'sending', attempts = attempts + 1,
                claimed_until = now() + make_interval(secs => $1)
         WHERE id = (SELECT id FROM print_job
                     WHERE (status = 'queued' AND next_attempt_at <= now())
                        OR (status = 'sending' AND claimed_until < now())
                     ORDER BY next_attempt_at, created_at
                     LIMIT 1
                     FOR UPDATE SKIP LOCKED)
         RETURNING id, printer_id, content_type, data, copies, attempts",
    )
    .bind(CLAIM.as_secs_f64())
    .fetch_optional(kernel.pool())
    .await?)
}

/// Send the print jobs that are due, each once; what fails is kept for
/// later. Each job is claimed in a short transaction, sent outside any,
/// and its result recorded in a transaction of its own, so a server that
/// stops sends again only the job it was sending. Returns how many were
/// sent.
pub async fn send_due(kernel: &Kernel) -> Result<usize> {
    let mut sent = 0;
    for _ in 0..BATCH {
        let Some((job_id, printer_id, content_type, data, copies, attempts)) =
            claim(kernel).await?
        else {
            break;
        };
        let printer: Option<(Printer, bool)> = sqlx::query_as::<_, (Uuid, Uuid, String, String, Option<String>, Option<i32>, bool)>(
            "SELECT id, company_id, name, kind, host, port, active FROM label_printer WHERE id = $1",
        )
        .bind(printer_id)
        .fetch_optional(kernel.pool())
        .await?
        .map(|(id, company_id, name, kind, host, port, active)| {
            (
                Printer {
                    id,
                    company_id,
                    name,
                    kind,
                    host,
                    port,
                },
                active,
            )
        });
        let outcome = match &printer {
            None => Err("the printer was removed".to_owned()),
            Some((_, false)) => Err("the printer is not active".to_owned()),
            Some((printer, true)) => match driver(&printer.kind) {
                None => Err(format!("no driver for printers of kind '{}'", printer.kind)),
                Some(driver) if !driver.accepts().contains(&content_type.as_str()) => Err(format!(
                    "printers of kind '{}' do not print {content_type}",
                    printer.kind
                )),
                Some(driver) => {
                    let payload = Payload {
                        job_id,
                        content_type: content_type.clone(),
                        data,
                        copies,
                    };
                    driver.send(kernel, printer, &payload).await
                }
            },
        };
        match outcome {
            Ok(()) => {
                sent += 1;
                sqlx::query(
                    "UPDATE print_job SET status = 'sent', sent_at = now(), last_error = NULL,
                            claimed_until = NULL
                     WHERE id = $1 AND status = 'sending'",
                )
                .bind(job_id)
                .execute(kernel.pool())
                .await?;
            }
            Err(error) => {
                let status = if attempts >= MAX_ATTEMPTS {
                    "failed"
                } else {
                    "queued"
                };
                sqlx::query(
                    "UPDATE print_job SET status = $2, last_error = $3, claimed_until = NULL,
                            next_attempt_at = now() + make_interval(secs => $4)
                     WHERE id = $1 AND status = 'sending'",
                )
                .bind(job_id)
                .bind(status)
                .bind(error.chars().take(500).collect::<String>())
                .bind(backoff(attempts).as_secs_f64())
                .execute(kernel.pool())
                .await?;
            }
        }
    }
    Ok(sent)
}

/// The job that sends print jobs.
pub(crate) struct SendJob;

#[async_trait]
impl erpcraft_kernel::jobs::Job for SendJob {
    fn name(&self) -> &'static str {
        "printing.send"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(5)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        send_due(kernel).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_printers_take_a_host_and_a_printer_port_only() {
        let tcp = ZplTcp;
        assert!(tcp.check(Some("printer-1.example.com"), Some(9100)).is_ok());
        assert!(tcp.check(Some("10.0.0.7"), None).is_ok());
        assert!(tcp.check(None, Some(9100)).is_err());
        assert!(tcp.check(Some("10.0.0.0/8"), Some(9100)).is_err());
        assert!(tcp.check(Some("*.example.com"), Some(9100)).is_err());
        assert!(tcp.check(Some("example.com"), Some(22)).is_err());
        assert!(register_driver("spool", Arc::new(Spool)).is_err());
        assert!(register_driver("Bad Kind", Arc::new(Spool)).is_err());
        assert_eq!(backoff(1), Duration::from_secs(60));
        assert_eq!(backoff(20), Duration::from_secs(3600));
    }
}
