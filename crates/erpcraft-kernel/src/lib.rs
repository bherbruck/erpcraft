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
pub mod placeholders;
pub mod policy;
pub mod registry;
mod schema;
pub mod users;

use std::sync::Arc;

pub use async_trait::async_trait;
pub use erpcraft_core::{
    DateTime, Decimal, Detail, Error, NaiveDate, Reason, Result, Utc, Uuid, new_id, round_money,
};
pub use erpcraft_db::{Migration, PgConnection, PgPool};
pub use schemars::{self, JsonSchema};

pub use authz::{Actor, Authenticator};
pub use command::{Command, CommandSpec, Ctx, DynCommand, Options, PrimaryWhenSpec, command};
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
}

impl Kernel {
    /// Start a kernel. The kernel's own module is always registered first.
    pub fn builder(pool: PgPool) -> KernelBuilder {
        KernelBuilder {
            pool,
            modules: vec![Box::new(builtin::KernelModule)],
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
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
        applied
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
}

pub struct KernelBuilder {
    pool: PgPool,
    modules: Vec<Box<dyn Module>>,
}

impl KernelBuilder {
    /// Register a module. A module must come after the modules it depends on.
    pub fn module(mut self, module: impl Module) -> Self {
        self.modules.push(Box::new(module));
        self
    }

    pub fn build(self) -> Result<Kernel> {
        Ok(Kernel {
            pool: self.pool,
            registry: Arc::new(Registry::build(self.modules)?),
            tables: Arc::default(),
        })
    }
}
