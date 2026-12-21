//! The erpcraft kernel.
//!
//! A [`Kernel`] is a Postgres pool plus a [`Registry`] of everything the
//! installed modules declare: entities, document types, ledgers and
//! commands. Every change to business state runs as a command through
//! [`command::execute`], which supplies the transaction, authorization,
//! idempotency, audit record and outbox event.
//!
//! Compiled modules are trusted server code. The module API is an
//! architectural boundary, not a security sandbox.

pub mod approval;
pub mod audit;
pub mod authz;
pub mod blockers;
mod builtin;
pub mod command;
pub mod company;
pub mod document;
pub mod entity;
pub mod external_key;
pub mod i18n;
/// Expressions over facts, evaluated in memory, for modules that let a
/// company write one (such as an EDI guide's extra segments). The rule
/// engine itself stays the kernel's dependency.
pub mod expression {
    pub use erpcraft_rules::Expression;
}
pub mod input;
pub mod jobs;
pub mod maintenance;
pub mod numbering;
pub mod outbox;
pub mod payload;
pub mod placeholders;
pub mod policy;
pub mod principals;
pub mod queue;
pub mod registry;
pub mod scheduler;
mod schema;
pub mod users;
pub mod acting;
pub mod attachment;
pub mod live;
pub mod events;
pub mod wire;
pub mod zone;
pub mod custom_field;
pub mod saved_view;
pub mod egress;
pub mod route;
pub mod record_type;
pub mod bundle;
pub mod report_view;
pub mod tabular;
pub mod import;
pub mod secret;
pub mod screen;
pub mod form;
pub mod home;
pub mod block;
pub mod link_name;
pub mod code;
pub mod gs1;
pub mod scan;
pub mod changes;
pub mod trail;

use std::sync::Arc;

pub use async_trait::async_trait;
pub use erpcraft_core::{
    DateTime, Decimal, Detail, Error, NaiveDate, Reason, Result, Utc, Uuid, new_id, round_money,
};
pub use erpcraft_db::{Migration, PgConnection, PgPool};
pub use schemars::{self, JsonSchema};

pub use authz::{Actor, Authenticator};
pub use command::{
    Command, CommandSpec, Ctx, DynCommand, Options, Origin, Outcome, PrimaryWhenSpec, command,
};
pub use document::{Document, DocumentHandler, DocumentView, Ledger, Posting};
pub use outbox::{Event, Subscriber};
pub use policy::{Decision, FactType, PolicyPoint};
pub use registry::{
    Alternative, Alternatives, CollectionMeta, DecimalRole, DocTypeMeta, EntityMeta, FieldMeta,
    FieldType, Lookup, Module, Registry, StateMeta, Tone, ValueSource,
};

#[derive(Clone)]
pub struct Kernel {
    pool: PgPool,
    registry: Arc<Registry>,
    /// What was read from the database about the entities' tables.
    tables: Arc<schema::TableCache>,
    /// The custom fields, as last read from the database.
    custom_fields: Arc<custom_field::Cache>,
    /// The rate, concurrency and address limits of client policies.
    gate: Arc<authz::Gate>,
    /// The secret store: master keys and opened data keys.
    secrets: Arc<secret::Secrets>,
}

impl Kernel {
    /// Start a kernel. The kernel's own module is always registered first.
    pub fn builder(pool: PgPool) -> KernelBuilder {
        KernelBuilder {
            pool,
            modules: vec![Box::new(builtin::KernelModule)],
            trusted_proxies: None,
            master_keys: None,
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// The secret store. See [`secret`].
    pub fn secrets(&self) -> &secret::Secrets {
        &self.secrets
    }

    /// Resolve a credential to the actor it belongs to, using the
    /// authenticator a module registered.
    pub async fn authenticate(&self, token: &str) -> Result<Actor> {
        match self.registry.authenticator() {
            Some(authenticator) => authenticator.authenticate(self, token).await,
            None => Err(Error::internal("no module supplies an authenticator")),
        }
    }

    /// Apply every pending migration of every registered module.
    pub async fn migrate(&self) -> Result<usize> {
        let applied = erpcraft_db::migrate(&self.pool, self.registry.migration_sets()).await;
        // A migration may have changed a table the kernel had looked at.
        self.tables.clear();
        let applied = applied?;
        // Every entity table gets its column for custom fields, a new
        // module's too, and the definitions are read.
        custom_field::add_columns(self).await?;
        self.tables.clear();
        custom_field::load(self).await?;
        // Every data key must open with the master keys given; then what
        // modules stored as plain text before is sealed.
        self.secrets.check().await?;
        self.secrets.seal_legacy().await?;
        Ok(applied)
    }

    /// Where the database stands against this binary's migrations, changing
    /// nothing: what is pending, and what the database has that the binary
    /// does not know (a downgrade, which [`Kernel::migrate`] refuses).
    pub async fn migration_status(&self) -> Result<erpcraft_db::Status> {
        erpcraft_db::status(&self.pool, self.registry.migration_sets()).await
    }

    pub(crate) fn tables(&self) -> &schema::TableCache {
        &self.tables
    }

    pub(crate) fn custom_fields(&self) -> &custom_field::Cache {
        &self.custom_fields
    }

    /// The address a request came from, given the address of its peer
    /// (`None` when not known) and its `X-Forwarded-For` header: see
    /// [`authz::Gate::client_address`].
    pub fn client_address(
        &self,
        peer: Option<std::net::IpAddr>,
        forwarded_for: Option<&str>,
    ) -> Option<std::net::IpAddr> {
        self.gate.client_address(peer, forwarded_for)
    }

    /// Let a request of `actor` in under its client policy's limits: its
    /// address (`None` when not known, which a policy that names networks
    /// refuses), its rate at the cost of `cost` requests, and its requests
    /// in flight. Hold the permit until the request is answered. A refusal
    /// for an address is recorded through the authenticator, at most once
    /// a minute per user. The limits hold per server process.
    pub async fn admit(
        &self,
        actor: &Actor,
        address: Option<std::net::IpAddr>,
        cost: u32,
    ) -> std::result::Result<authz::Permit, authz::Refusal> {
        let admitted = self.gate.admit(actor, address, cost);
        if let Err(refusal @ authz::Refusal::Address { note: true }) = &admitted {
            tracing::warn!(user = %actor.user_id, ?address, "a client was refused for its address");
            if let Some(authenticator) = self.registry.authenticator() {
                let reason = match address {
                    Some(address) => format!("{address}: {}", refusal.message()),
                    None => format!("address not known: {}", refusal.message()),
                };
                authenticator.refused(self, actor, &reason).await;
            }
        } else if let Err(refusal @ authz::Refusal::TooMany { .. }) = &admitted {
            tracing::info!(user = %actor.user_id, reason = %refusal.message(), "a client was refused");
        }
        admitted
    }
}

pub struct KernelBuilder {
    pool: PgPool,
    modules: Vec<Box<dyn Module>>,
    /// `None`: as `ERPCRAFT_TRUSTED_PROXIES` says.
    trusted_proxies: Option<Vec<ipnet::IpNet>>,
    /// `None`: as `ERPCRAFT_MASTER_KEY` and the variables beside it say.
    master_keys: Option<secret::MasterKeys>,
}

impl KernelBuilder {
    /// Register a module. A module must come after the modules it depends on.
    pub fn module(mut self, module: impl Module) -> Self {
        self.modules.push(Box::new(module));
        self
    }

    /// The proxies whose `X-Forwarded-For` header is believed, in place of
    /// what `ERPCRAFT_TRUSTED_PROXIES` says.
    pub fn trusted_proxies(mut self, networks: Vec<ipnet::IpNet>) -> Self {
        self.trusted_proxies = Some(networks);
        self
    }

    /// The master keys that wrap the data keys of secrets, in place of
    /// what the environment says (see [`secret`]).
    pub fn master_keys(mut self, keys: secret::MasterKeys) -> Self {
        self.master_keys = Some(keys);
        self
    }

    pub fn build(self) -> Result<Kernel> {
        let trusted = match self.trusted_proxies {
            Some(networks) => networks,
            None => match std::env::var(authz::TRUSTED_PROXIES) {
                Ok(text) => authz::parse_trusted_proxies(&text)?,
                Err(_) => Vec::new(),
            },
        };
        let master_keys = match self.master_keys {
            Some(keys) => keys,
            None => secret::MasterKeys::from_env()?,
        };
        let secret_columns = self
            .modules
            .iter()
            .flat_map(|m| m.secret_columns())
            .collect();
        let secrets = Arc::new(secret::Secrets::new(
            self.pool.clone(),
            master_keys,
            secret_columns,
        ));
        Ok(Kernel {
            pool: self.pool,
            secrets,
            registry: Arc::new(Registry::build(self.modules)?),
            tables: Arc::default(),
            custom_fields: Arc::default(),
            gate: Arc::new(authz::Gate::new(trusted)),
        })
    }
}

/// See [`Module::owned_resources`].
pub use registry::OwnedResource;
