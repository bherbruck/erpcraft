//! The users the kernel knows, and how a credential becomes an actor.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use erpcraft_db::{PgConnection, PgPool};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::actor::{Actor, Effect, Grant, PermissionRule};
use super::client::{ClientPolicy, Principal, PrincipalKind};
use crate::Kernel;

/// Turns a credential into an actor. Exactly one module supplies it; see
/// [`Module::authenticator`](crate::Module::authenticator).
#[async_trait]
pub trait Authenticator: Send + Sync + 'static {
    /// Returns [`Error::Unauthorized`] for a credential that is unknown,
    /// expired or revoked.
    async fn authenticate(&self, kernel: &Kernel, token: &str) -> Result<Actor>;

    /// Record that `actor` was refused for where it called from, for an
    /// administrator to see. Called at most once a minute per user. Does
    /// nothing unless the module keeps such a record.
    async fn refused(&self, _kernel: &Kernel, _actor: &Actor, _reason: &str) {}
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct User {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    pub is_admin: bool,
    pub active: bool,
    pub created_at: DateTime<Utc>,
}

/// Add a user to the directory. Performs no permission check; callers
/// decide who may. The user cannot sign in until an identity module gives
/// them a credential.
pub async fn create_user(
    conn: &mut PgConnection,
    email: &str,
    name: &str,
    is_admin: bool,
) -> Result<User> {
    let email = email.trim().to_lowercase();
    if email.len() < 3 || !email.contains('@') {
        return Err(Error::validation("a valid email address is required"));
    }
    if email.ends_with(&format!("@{}", crate::principals::SERVICE_EMAIL_DOMAIN)) {
        return Err(Error::validation(
            "this domain is kept for service principals, which sign in only with tokens",
        ));
    }
    let user = sqlx::query_as(
        "INSERT INTO app_user (id, email, name, is_admin) VALUES ($1, $2, $3, $4)
         RETURNING id, email, name, is_admin, active, created_at",
    )
    .bind(new_id())
    .bind(&email)
    .bind(name.trim())
    .bind(is_admin)
    .fetch_one(&mut *conn)
    .await?;
    Ok(user)
}

/// The user and their roles, as [`load_actor`] reads them.
#[derive(sqlx::FromRow)]
struct Loaded {
    email: String,
    name: String,
    is_admin: bool,
    attributes: Value,
    assignments: Value,
    kind: String,
    code: Option<String>,
    owner_id: Option<Uuid>,
    policy: Option<sqlx::types::Json<ClientPolicy>>,
}

/// Build the actor for an active user from their current roles and client
/// policy. `scopes` is the cap of the credential they presented, if it has
/// one. A service principal whose owner is inactive is not active either.
pub async fn load_actor(
    pool: &PgPool,
    user_id: Uuid,
    scopes: Option<Vec<String>>,
) -> Result<Actor> {
    // The user, their roles and their client policy in one round trip:
    // this runs for every request.
    let user: Option<Loaded> = sqlx::query_as(
        "SELECT u.email, u.name, u.is_admin, u.attributes,
                COALESCE(jsonb_agg(jsonb_build_array(ra.company_id, r.permissions))
                             FILTER (WHERE r.id IS NOT NULL), '[]') AS assignments,
                u.kind, u.code, u.owner_id,
                (SELECT jsonb_build_object(
                            'allowed_commands', p.allowed_commands,
                            'key_systems', p.key_systems,
                            'requests_per_minute', p.requests_per_minute, 'burst', p.burst,
                            'max_concurrent', p.max_concurrent,
                            'allowed_cidrs', p.allowed_cidrs::text[],
                            'max_page_size', p.max_page_size,
                            'idempotency_hours', p.idempotency_hours,
                            'require_acting_person', p.require_acting_person)
                 FROM client_policy p WHERE p.user_id = u.id) AS policy
         FROM app_user u
         LEFT JOIN role_assignment ra ON ra.user_id = u.id
         LEFT JOIN role r ON r.id = ra.role_id
         WHERE u.id = $1 AND u.active
           AND (u.owner_id IS NULL
                OR EXISTS (SELECT 1 FROM app_user o WHERE o.id = u.owner_id AND o.active))
         GROUP BY u.id",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let Some(user) = user else {
        return Err(Error::Unauthorized);
    };
    let assignments: Vec<(Option<Uuid>, Value)> = user
        .assignments
        .as_array()
        .into_iter()
        .flatten()
        .map(|pair| {
            let company_id = pair[0].as_str().and_then(|id| Uuid::parse_str(id).ok());
            (company_id, pair[1].clone())
        })
        .collect();
    let grants = assignments
        .into_iter()
        .map(|(company_id, permissions)| Grant {
            company_id,
            rules: permissions
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(stored_rule)
                .collect(),
        })
        .collect();
    Ok(Actor {
        user_id,
        email: user.email,
        name: user.name,
        is_admin: user.is_admin,
        attributes: user.attributes,
        grants,
        scopes,
        credential: None,
        principal: Principal {
            kind: PrincipalKind::parse(&user.kind),
            code: user.code,
            owner_id: user.owner_id,
        },
        client: user.policy.map(|policy| Arc::new(policy.0)),
        acting: None,
        token: None,
    })
}

/// Read a rule that was validated when it was saved. If it can no longer
/// be read, for example after an upgrade changed what rules may contain,
/// it must not start allowing: an allow is dropped, and a deny is kept as a
/// rule that denies everything it names.
fn stored_rule(value: &Value) -> Option<PermissionRule> {
    match PermissionRule::from_json(value) {
        Ok(rule) => Some(rule),
        Err(error) => {
            tracing::warn!(%error, "a stored permission rule cannot be read");
            let permission = value.get("deny")?.as_str()?.to_owned();
            Some(PermissionRule {
                effect: Effect::Deny,
                permission,
                condition: None,
                fields: None,
                broken: true,
            })
        }
    }
}
