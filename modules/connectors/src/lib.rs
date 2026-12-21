//! Connectors: talking to the systems that stay, without a module of code
//! for each.
//!
//! A silo-zone module (see `ARCHITECTURE.md`, "Connectors"). It imports no
//! other module and reads no other module's tables; what it does reaches
//! the rest of the system through its commands and its events, which wires
//! can react to.
//!
//! - [`connection`]: a connection to one system (its address, its sign-in,
//!   its owner, its health) and its actions, each defined as data: a
//!   method, a path template, headers, the body and the query mapped from
//!   the call's input, the result mapped from the response, a timeout.
//!   The credential is sealed by the kernel's secret store.
//! - [`call`]: `connection.call` asks for one action with an input. The
//!   request is rendered and checked in the command (so a preview shows it,
//!   credentials redacted, and sends nothing) and kept as a call; it is
//!   sent after commit.
//!   An action marked inline (a GET or HEAD read) is sent in the command
//!   instead and its answer returned; a preview still sends nothing.
//! - [`inbound`]: events another system sends to a connection's own URL,
//!   checked against its secret, kept as they came, and mapped onto one
//!   command run once per event id.
//! - [`manifest`]: a connection as data, exported and imported, each
//!   action with an example answer that a test double gives.
//! - [`deliver`]: sending what is due, at most the connection's rate, with
//!   retries and growing waits for methods that are safe to repeat; and the
//!   connection's health, with the events `connectors.connection_failing`
//!   and `connectors.connection_recovered`.

pub mod call;
pub mod connection;
pub mod deliver;
pub mod http;
pub mod inbound;
pub mod manifest;
pub mod template;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use erpcraft_kernel::events::EventSpec;
use erpcraft_kernel::jobs::Job;
use erpcraft_kernel::{
    DynCommand, Event, Kernel, Migration, Module, OwnedResource, Result, Subscriber, async_trait,
    command, egress,
};

use crate::http::Http;

/// The module's name.
pub const MODULE: &str = "connectors";
/// Create and change a company's connections and their actions, and set
/// their credentials.
pub const MANAGE: &str = "connector:manage";
/// Run a connection's actions (`connection.call`) and retry its calls. A
/// connection may name a permission the caller needs besides.
pub const CALL: &str = "connector:call";
/// See a company's connections, their health and their calls.
pub const READ: &str = "connector:read";
/// The job that sends what is due.
pub const JOB: &str = "connectors.deliver";

/// What the module's commands, subscriber and job share.
pub struct State {
    pub http: Http,
    /// A sweep is running on this server: another is not started.
    sweeping: AtomicBool,
}

impl State {
    pub fn new(allow_private: bool, operator: Vec<egress::Entry>) -> Arc<State> {
        Arc::new(State {
            http: Http::new(allow_private, operator),
            sweeping: AtomicBool::new(false),
        })
    }

    /// Send what is due in a task of its own, unless a sweep is running on
    /// this server already: neither the outbox nor the jobs wait for an
    /// answer from outside.
    fn sweep_in_background(self: &Arc<Self>, kernel: &Kernel) {
        if self.sweeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let state = self.clone();
        let kernel = kernel.clone();
        tokio::spawn(async move {
            if let Err(error) = deliver::deliver_due(&kernel, &state).await {
                tracing::warn!(%error, "connector calls could not be sent");
            }
            state.sweeping.store(false, Ordering::Release);
        });
    }
}

pub struct ConnectorsModule {
    state: Arc<State>,
}

impl ConnectorsModule {
    /// As the environment says: private addresses for development
    /// ([`http::ALLOW_PRIVATE`]) and the operator's egress allowlist
    /// (`ERPCRAFT_EGRESS_ALLOW`), read once, now.
    pub fn from_env() -> Self {
        let allow_private = std::env::var(http::ALLOW_PRIVATE).is_ok_and(|v| v == "1");
        Self::with(allow_private, egress::env_list())
    }

    /// Say directly what may be reached: every private address
    /// (`allow_private`), or the operator's allowlist.
    pub fn with(allow_private: bool, operator: Vec<egress::Entry>) -> Self {
        ConnectorsModule {
            state: State::new(allow_private, operator),
        }
    }
}

fn migrations() -> Vec<Migration> {
    vec![
        Migration {
            version: 1,
            name: "connectors",
            sql: include_str!("../migrations/0001_connectors.sql"),
        },
        Migration {
            version: 2,
            name: "inline_double",
            sql: include_str!("../migrations/0002_inline_double.sql"),
        },
        Migration {
            version: 3,
            name: "inbound",
            sql: include_str!("../migrations/0003_inbound.sql"),
        },
        Migration {
            version: 4,
            name: "refused_kept_small",
            sql: include_str!("../migrations/0004_refused_kept_small.sql"),
        },
    ]
}

impl Module for ConnectorsModule {
    fn name(&self) -> &'static str {
        MODULE
    }

    fn label(&self) -> String {
        "Connectors".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    /// A command on one connection or call acts in its company, so turning
    /// the module off for one company refuses it there only.
    fn owned_resources(&self) -> Vec<OwnedResource> {
        vec![
            OwnedResource::new("connection", "connector_connection", "company_id"),
            OwnedResource::new("connector_call", "connector_call", "company_id"),
        ]
    }

    fn migrations(&self) -> Vec<Migration> {
        migrations()
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        let state = &self.state;
        vec![
            command(connection::Create {
                state: state.clone(),
            }),
            command(connection::Update {
                state: state.clone(),
            }),
            command(connection::SetSecret {
                state: state.clone(),
            }),
            command(connection::List),
            command(connection::Get),
            command(connection::Health),
            command(connection::SetAction),
            command(connection::RemoveAction),
            command(call::Call {
                state: state.clone(),
            }),
            command(call::GetCall),
            command(call::ListCalls),
            command(call::Retry),
            command(inbound::SetInbound),
            command(inbound::RemoveInbound),
            command(inbound::ListEvents),
            command(manifest::Export),
            command(manifest::Import {
                state: state.clone(),
            }),
        ]
    }

    fn routes(&self) -> Vec<erpcraft_kernel::route::RouteSpec> {
        vec![inbound::route()]
    }

    fn subscribers(&self) -> Vec<Arc<dyn Subscriber>> {
        vec![Arc::new(Kick {
            state: self.state.clone(),
        })]
    }

    fn jobs(&self) -> Vec<Arc<dyn Job>> {
        vec![
            Arc::new(Deliver {
                state: self.state.clone(),
            }),
            Arc::new(Purge),
        ]
    }

    fn events(&self) -> Vec<EventSpec> {
        vec![
            EventSpec::new(
                "connectors.call_succeeded",
                "A call to another system was answered with success. `result` is the response \
                 as the action's response mapping made it (or its body). A wire can carry it \
                 on, such as a tracking number onto a record.",
            )
            .payload::<deliver::CallFinished>()
            .emitted_by(&["connection.call", "connector_call.retry"]),
            EventSpec::new(
                "connectors.call_failed",
                "A call to another system failed for good: refused, or tried as often as its \
                 action allows. `error` says why in plain words. A call refused for its \
                 credentials is sent again by itself once they are replaced.",
            )
            .payload::<deliver::CallFinished>()
            .emitted_by(&["connection.call", "connector_call.retry"]),
            EventSpec::new(
                "connectors.connection_failing",
                "A connection stopped working: its credentials were refused, or as many \
                 attempts in a row as its failure threshold failed. Published once, until it \
                 recovers. A wire can open a task or send a notification from it.",
            )
            .payload::<deliver::HealthChanged>()
            .emitted_by(&["connection.call", "connector_call.retry"]),
            EventSpec::new(
                "connectors.connection_recovered",
                "A connection that was failing answered with success again.",
            )
            .payload::<deliver::HealthChanged>()
            .emitted_by(&["connection.call", "connector_call.retry"]),
        ]
    }
}

/// Starts sending as soon as a call is committed, instead of at the job's
/// next run.
struct Kick {
    state: Arc<State>,
}

#[async_trait]
impl Subscriber for Kick {
    fn name(&self) -> &'static str {
        "connectors"
    }

    fn wants(&self, topic: &str) -> bool {
        matches!(
            topic,
            "connection.call" | "connector_call.retry" | "connection.set_secret"
        )
    }

    async fn handle(&self, kernel: &Kernel, _event: &Event) -> Result<()> {
        self.state.sweep_in_background(kernel);
        Ok(())
    }
}

/// Sends what is due: retries whose time came, calls waiting for the rate
/// limit, and calls a server stopped while sending.
struct Deliver {
    state: Arc<State>,
}

#[async_trait]
impl Job for Deliver {
    fn name(&self) -> &'static str {
        JOB
    }

    fn every(&self) -> Duration {
        Duration::from_secs(15)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        self.state.sweep_in_background(kernel);
        Ok(())
    }
}

/// Forgets old inbound signatures and events past their keeping.
struct Purge;

#[async_trait]
impl Job for Purge {
    fn name(&self) -> &'static str {
        "connectors.purge"
    }

    fn every(&self) -> Duration {
        Duration::from_secs(3600)
    }

    async fn run(&self, kernel: &Kernel) -> Result<()> {
        inbound::purge(kernel).await.map(|_| ())
    }
}

impl ConnectorsModule {
    /// A handle on the module's state, kept before the module is handed to
    /// a kernel builder, to send what is due and wait for it.
    pub fn handle(&self) -> ConnectorsHandle {
        ConnectorsHandle {
            state: self.state.clone(),
        }
    }
}

/// A handle on an installed module's state, to send what is due from
/// tests and tools.
#[derive(Clone)]
pub struct ConnectorsHandle {
    state: Arc<State>,
}

impl ConnectorsHandle {
    pub async fn deliver_due(&self, kernel: &Kernel) -> Result<deliver::Swept> {
        deliver::deliver_due(kernel, &self.state).await
    }
}
