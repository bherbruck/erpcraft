//! Manifests: a connection as data, to export from one installation and
//! import into another.
//!
//! A manifest holds what a connection is (its system, address, how it
//! signs in, its limits), its actions, and how it takes events, with each
//! action's example answer. It never holds a credential, a secret, an
//! owner or who events run as: those are the installation's, set when it
//! is imported. Imported as a test double (`test_double: true`), nothing
//! is sent: each call is answered from its action's example, so a manifest
//! can be tried end to end, wires and all, before the real system is
//! reached; `connection.update` with `test_double: false` then points it
//! at the real one.

use std::collections::BTreeMap;
use std::sync::Arc;

use erpcraft_kernel::wire::Mapping;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, Uuid, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::connection::{
    self, ActionRow, ActionView, AuthSpec, ConnectionView, CreateInput, Method, SetActionInput,
    visible,
};
use crate::inbound::{self, InboundManifest, InboundSet};
use crate::{MANAGE, READ, State};

/// The manifest format this server writes and reads.
pub const VERSION: u32 = 1;

/// One action, as a manifest holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActionManifest {
    /// The action's name.
    pub name: String,
    /// What it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The HTTP method.
    pub method: Method,
    /// The path template.
    pub path: String,
    /// Header templates, by name.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The query mapping.
    #[serde(default)]
    pub query: Mapping,
    /// The body mapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<Mapping>,
    /// The response mapping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response: Option<Mapping>,
    /// Seconds an attempt waits.
    pub timeout_seconds: i32,
    /// Attempts at most.
    pub max_attempts: i32,
    /// The idempotency header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_header: Option<String>,
    /// Answered inline.
    #[serde(default)]
    pub inline: bool,
    /// What the test double answers: `{status, body, headers}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<Value>,
}

impl ActionManifest {
    fn of(row: ActionRow) -> Result<ActionManifest> {
        let method = Method::parse(&row.method)
            .ok_or_else(|| Error::internal(format!("unknown method {}", row.method)))?;
        let view: ActionView = row.view();
        Ok(ActionManifest {
            name: view.name,
            description: view.description,
            method,
            path: view.path,
            headers: view.headers,
            query: view.query,
            body: view.body,
            response: view.response,
            timeout_seconds: view.timeout_seconds,
            max_attempts: view.max_attempts,
            idempotency_header: view.idempotency_header,
            inline: view.inline,
            example: view.example,
        })
    }

    fn to_input(&self, connection: Uuid) -> SetActionInput {
        SetActionInput {
            id: connection,
            name: self.name.clone(),
            description: self.description.clone(),
            method: self.method,
            path: self.path.clone(),
            headers: self.headers.clone(),
            query: self.query.clone(),
            body: self.body.clone(),
            response: self.response.clone(),
            timeout_seconds: Some(self.timeout_seconds),
            max_attempts: Some(self.max_attempts),
            idempotency_header: self.idempotency_header.clone(),
            inline: Some(self.inline),
            example: self.example.clone(),
        }
    }
}

/// A connection as data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// The manifest format: 1.
    pub manifest: u32,
    /// The connection's code.
    pub code: String,
    /// What the other system is.
    pub system: String,
    /// The address every action's path is added to.
    pub base_url: String,
    /// How it signs in; the secret is not in a manifest.
    pub auth: AuthSpec,
    /// A permission a caller needs besides connector:call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_permission: Option<String>,
    /// Requests in any minute, at most.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_minute: Option<i32>,
    /// Failures in a row before it counts as failing.
    pub failure_threshold: i32,
    /// Its actions, by name.
    #[serde(default)]
    pub actions: Vec<ActionManifest>,
    /// How it takes events, if it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inbound: Option<InboundManifest>,
}

// ------------------------------------------------------------------ export

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportInput {
    /// The connection.
    id: Uuid,
}

pub struct Export;

#[async_trait]
impl Command for Export {
    type Input = ExportInput;
    type Output = Manifest;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "connection.export",
            "A connection as a manifest: its system, address, sign-in (never the secret), \
             limits, actions with their example answers, and how it takes events (never its \
             secret or who they run as). connection.import makes it again, in this \
             installation or another, as the real connection or as a test double. Takes \
             connector:read for its company.",
        )
        .resource("connection")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ExportInput) -> Result<Manifest> {
        let connection = visible(ctx, input.id, &[READ, MANAGE], false).await?;
        let actions: Vec<ActionRow> =
            sqlx::query_as("SELECT * FROM connector_action WHERE connection_id = $1 ORDER BY name")
                .bind(connection.id)
                .fetch_all(&mut *ctx.conn)
                .await?;
        let inbound = match inbound::load(ctx.conn, connection.id).await? {
            Some(row) => Some(row.manifest()?),
            None => None,
        };
        Ok(Manifest {
            manifest: VERSION,
            code: connection.code.clone(),
            system: connection.system.clone(),
            base_url: connection.base_url.clone(),
            auth: connection.auth()?,
            call_permission: connection.call_permission.clone(),
            rate_limit_per_minute: connection.rate_limit_per_minute,
            failure_threshold: connection.failure_threshold,
            actions: actions
                .into_iter()
                .map(ActionManifest::of)
                .collect::<Result<_>>()?,
            inbound,
        })
    }
}

// ------------------------------------------------------------------ import

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImportInput {
    /// The company the connection is made in.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// The manifest, as connection.export wrote it.
    manifest: Manifest,
    /// A code in place of the manifest's.
    code: Option<String>,
    /// An address in place of the manifest's: the installation's own
    /// instance of the system.
    base_url: Option<String>,
    /// Make it a test double: nothing is sent; each call is answered from
    /// its action's example. False when omitted.
    test_double: Option<bool>,
    /// The person who looks after it.
    owner_id: Option<Uuid>,
    /// For a manifest that takes events: the service principal they run
    /// as. Needed when the manifest has `inbound`.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    run_as: Option<Uuid>,
}

/// What `connection.import` returns.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Imported {
    #[serde(flatten)]
    pub connection: ConnectionView,
    /// Its actions.
    pub actions: Vec<ActionView>,
    /// How it takes events, with the secret made for it, shown once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbound: Option<InboundSet>,
}

pub struct Import {
    pub state: Arc<State>,
}

#[async_trait]
impl Command for Import {
    type Input = ImportInput;
    type Output = Imported;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "connection.import",
            "Make a connection from a manifest (connection.export): its actions and how it \
             takes events, each checked as when set one by one. The credential is set apart \
             with connection.set_secret; for events, name the service principal they run as \
             (run_as), and the secret made for them is returned once. With test_double, \
             nothing is ever sent: calls are answered from the actions' examples. Takes \
             connector:manage.",
        )
        .permission(MANAGE)
        .resource("connection")
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ImportInput) -> Result<Imported> {
        ctx.require(MANAGE, input.company_id)?;
        let manifest = input.manifest;
        if manifest.manifest != VERSION {
            return Err(Error::field(
                "manifest",
                format!(
                    "is of format {}; this server reads format {VERSION}",
                    manifest.manifest
                ),
            ));
        }
        if manifest.actions.len() > 200 {
            return Err(Error::field("manifest", "has more than 200 actions"));
        }
        let run_as = match (&manifest.inbound, input.run_as) {
            (Some(_), None) => {
                return Err(Error::field(
                    "run_as",
                    "the manifest takes events: name the service principal they run as",
                ));
            }
            (_, run_as) => run_as,
        };
        let stored = connection::create(
            &self.state,
            ctx,
            CreateInput {
                company_id: input.company_id,
                code: input.code.unwrap_or(manifest.code),
                system: manifest.system,
                base_url: input.base_url.unwrap_or(manifest.base_url),
                auth: manifest.auth,
                owner_id: input.owner_id,
                call_permission: manifest.call_permission,
                rate_limit_per_minute: manifest.rate_limit_per_minute,
                failure_threshold: Some(manifest.failure_threshold),
                active: Some(true),
                test_double: input.test_double,
            },
        )
        .await?;
        let mut actions = Vec::with_capacity(manifest.actions.len());
        let mut seen = std::collections::BTreeSet::new();
        for (index, action) in manifest.actions.iter().enumerate() {
            if !seen.insert(action.name.clone()) {
                return Err(Error::field(
                    "manifest",
                    format!("the action '{}' is given twice", action.name),
                ));
            }
            let row = connection::set_action(ctx, &stored, action.to_input(stored.id))
                .await
                .map_err(|e| e.with_line("actions", index + 1))?;
            actions.push(row.view());
        }
        let inbound = match (&manifest.inbound, run_as) {
            (Some(spec), Some(run_as)) => {
                Some(inbound::set_inbound(ctx, &stored, spec.to_input(stored.id, run_as)).await?)
            }
            _ => None,
        };
        let connection = connection::reload(ctx, stored.id).await?;
        Ok(Imported {
            connection: connection.view()?,
            actions,
            inbound,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_manifest_reads_back_as_written() {
        let manifest: Manifest = serde_json::from_value(json!({
            "manifest": 1,
            "code": "parcels",
            "system": "Parcel service",
            "base_url": "https://api.example.com/v1",
            "auth": { "kind": "bearer" },
            "failure_threshold": 3,
            "actions": [{
                "name": "status", "method": "GET", "path": "/status/{ref}",
                "timeout_seconds": 10, "max_attempts": 3, "inline": true,
                "example": { "status": 200, "body": { "state": "moving" } }
            }]
        }))
        .unwrap();
        let again: Manifest =
            serde_json::from_value(serde_json::to_value(&manifest).unwrap()).unwrap();
        assert_eq!(manifest, again);
    }
}
