//! Service principals: users that are programs, and the client policies
//! that limit what a client may do beyond its rights.
//!
//! A service principal is a row of `app_user` with `kind = 'service'`: it
//! holds roles and attributes like any user, and the audit log names it as
//! it names a person. It has a code (`shop.orders`), it belongs to a person
//! (its owner), it is never an administrator, and it signs in only with
//! tokens that its owner or an administrator issues (the identity module's
//! `service_principal.issue_token`). It stops working the moment its owner
//! is deactivated. See [`crate::authz::load_actor`].

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result, new_id};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::authz::{ClientPolicy, check_command_pattern};
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::entity::{Page, like_pattern};

const CREATE: &str = "user:create";
const READ: &str = "user:read";
const SET_POLICY: &str = "client_policy:update";
const MAX_LIMIT: i64 = 500;
/// The domain of the address a service principal is given: reserved by
/// RFC 2606, so that nothing is ever delivered to it.
pub const SERVICE_EMAIL_DOMAIN: &str = "service.invalid";

pub(crate) fn commands() -> Vec<std::sync::Arc<dyn DynCommand>> {
    vec![
        command(Create),
        command(SetPolicy),
        command(List),
        command(Get),
    ]
}

/// A service principal as its owner or an administrator sees it.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct ServicePrincipal {
    pub id: Uuid,
    /// The principal's code, such as `shop.orders`.
    pub code: String,
    pub name: String,
    /// The address it is known by: the code at `service.invalid`, where
    /// nothing is ever delivered.
    pub email: String,
    /// An inactive principal's tokens do not work. A principal also stops
    /// working while its owner is inactive.
    pub active: bool,
    /// The person the principal belongs to.
    pub owner_id: Uuid,
    pub owner_name: String,
    pub owner_active: bool,
    /// Facts permission rules read as `user.<name>`.
    pub attributes: Value,
    pub created_at: DateTime<Utc>,
    /// What the principal may do beyond its rights; null for no limits.
    #[sqlx(json(nullable))]
    pub policy: Option<ClientPolicy>,
}

const VIEW: &str = "SELECT u.id, u.code, u.name, u.email, u.active, u.owner_id,
        o.name AS owner_name, o.active AS owner_active, u.attributes, u.created_at,
        (SELECT jsonb_build_object(
                    'allowed_commands', p.allowed_commands, 'key_systems', p.key_systems,
                    'requests_per_minute', p.requests_per_minute, 'burst', p.burst,
                    'max_concurrent', p.max_concurrent,
                    'allowed_cidrs', p.allowed_cidrs::text[],
                    'max_page_size', p.max_page_size, 'idempotency_hours', p.idempotency_hours,
                    'require_acting_person', p.require_acting_person)
         FROM client_policy p WHERE p.user_id = u.id) AS policy
     FROM app_user u JOIN app_user o ON o.id = u.owner_id";

async fn view(ctx: &mut Ctx<'_>, id: Uuid) -> Result<ServicePrincipal> {
    sqlx::query_as(&format!("{VIEW} WHERE u.id = $1 AND u.kind = 'service'"))
        .bind(id)
        .fetch_optional(&mut *ctx.conn)
        .await?
        .ok_or_else(|| Error::not_found("service principal"))
}

// ----------------------------------------------------------------- create

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateInput {
    /// A code for the principal: lower case letters, digits and `_ . -`,
    /// starting with a letter, 2 to 63 characters, such as `shop.orders`.
    code: String,
    /// What the principal is, as shown to people.
    name: String,
    /// The person the principal belongs to: you when omitted. Only an
    /// administrator names someone else.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    owner_id: Option<Uuid>,
    /// Facts permission rules read as `user.<name>`, such as
    /// `{"sites": ["S1"]}`. Only an administrator gives them here.
    attributes: Option<Map<String, Value>>,
}

struct Create;

#[async_trait]
impl Command for Create {
    type Input = CreateInput;
    type Output = ServicePrincipal;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "service_principal.create",
            "Create a service principal: a user for a program, such as another system that \
             sends orders. It holds roles like any user (user.assign_role), signs in only with \
             tokens its owner or an administrator issues (service_principal.issue_token), is \
             never an administrator, and stops working while its owner is inactive. The owner \
             is you unless an administrator names another person. Takes user:create for all \
             companies.",
        )
        .permission(CREATE)
        .label("New service principal")
        .resource("user")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateInput) -> Result<ServicePrincipal> {
        ctx.actor.require_global(CREATE)?;
        if ctx.actor.principal.is_service() {
            return Err(Error::forbidden(
                "a service principal cannot create service principals",
            ));
        }
        let owner_id = match input.owner_id {
            Some(owner) if owner != ctx.actor.user_id && !ctx.actor.is_full_admin() => {
                return Err(Error::forbidden(
                    "only an administrator can name another person as the owner",
                )
                .with_field("owner_id"));
            }
            Some(owner) => owner,
            None => ctx.actor.user_id,
        };
        let owner: Option<(String, bool)> =
            sqlx::query_as("SELECT kind, active FROM app_user WHERE id = $1")
                .bind(owner_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        match owner {
            Some((kind, true)) if kind == "person" => {}
            Some((kind, _)) if kind != "person" => {
                return Err(Error::field(
                    "owner_id",
                    "must be a person: a service principal cannot own one",
                ));
            }
            Some(_) => return Err(Error::field("owner_id", "must be an active user")),
            None => return Err(Error::field("owner_id", "must be a user")),
        }
        let code = input.code.trim().to_owned();
        let valid = (2..=63).contains(&code.len())
            && code.starts_with(|c: char| c.is_ascii_lowercase())
            && code
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c));
        if !valid {
            return Err(Error::field(
                "code",
                "must have 2 to 63 lower case letters, digits, '_', '.' or '-', starting with \
                 a letter",
            ));
        }
        let name = input.name.trim();
        if name.is_empty() || name.chars().count() > 200 {
            return Err(Error::field("name", "must have 1 to 200 characters"));
        }
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM app_user WHERE code = $1 OR email = $2)",
        )
        .bind(&code)
        .bind(format!("{code}@{SERVICE_EMAIL_DOMAIN}"))
        .fetch_one(&mut *ctx.conn)
        .await?;
        if taken {
            return Err(Error::duplicate(format!(
                "a service principal with the code {code} exists"
            ))
            .with_field("code"));
        }
        // Attributes widen what rules let a user reach, so giving them is
        // handing on rights: at creation, only an administrator does;
        // anyone else starts the principal with none.
        let attributes = input.attributes.unwrap_or_default();
        if !attributes.is_empty() && !ctx.actor.is_full_admin() {
            return Err(Error::forbidden(
                "only an administrator gives a service principal attributes as it is created; \
                 set them later with user.set_attributes, which checks what you may hand on",
            )
            .with_field("attributes"));
        }
        let id = new_id();
        sqlx::query(
            "INSERT INTO app_user (id, email, name, kind, code, owner_id, attributes)
             VALUES ($1, $2, $3, 'service', $4, $5, $6)",
        )
        .bind(id)
        .bind(format!("{code}@{SERVICE_EMAIL_DOMAIN}"))
        .bind(name)
        .bind(&code)
        .bind(owner_id)
        .bind(Value::Object(attributes))
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("user", id);
        view(ctx, id).await
    }
}

// ------------------------------------------------------------- set_policy

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetPolicyInput {
    /// The service principal, or person, the policy is for.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    user_id: Uuid,
    /// The commands the client may run at all: names, or patterns where
    /// `*` is one part of a name (`*.create`) or, last, the rest
    /// (`item.*`). meta.describe is always allowed. Omit for any command.
    allowed_commands: Option<Vec<String>>,
    /// The external systems the client may bind record keys in. Omit for
    /// none.
    key_systems: Option<Vec<String>>,
    /// Requests a minute, on average: 1 to 100000.
    requests_per_minute: Option<i32>,
    /// Requests that may come at once above the average: 1 to 100000.
    burst: Option<i32>,
    /// Requests in flight at once: 1 to 1000.
    max_concurrent: Option<i32>,
    /// The networks the client may call from, such as `10.0.0.0/8`. Omit
    /// for any address.
    allowed_cidrs: Option<Vec<String>>,
    /// The most records one page of a list returns: 1 to 500.
    max_page_size: Option<i32>,
    /// Hours the client's idempotency keys are kept: 1 to 9600.
    idempotency_hours: Option<i32>,
    /// True: the client changes nothing unless it names the person it
    /// acts for (the Erpcraft-Acting-Person header), as a device shared by
    /// several people should. Omit for no such requirement.
    require_acting_person: Option<bool>,
}

struct SetPolicy;

#[async_trait]
impl Command for SetPolicy {
    type Input = SetPolicyInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "service_principal.set_policy",
            "Set what a client may do beyond its rights, replacing its client policy as a \
             whole: the commands it may run at all (allowed_commands, names or patterns such \
             as item.* or *.create; meta.describe is always allowed), the external systems it \
             may bind keys in, requests a minute and burst, requests in flight at once, the \
             networks it may call from (allowed_cidrs), the largest page of a list, and how \
             many hours its idempotency keys are kept, and whether it must name the person it acts \
             for (require_acting_person). A limit left out is no limit. Someone \
             who is not an administrator may only narrow a policy, never widen it, and cannot \
             change the policy of an administrator. Takes client_policy:update for all \
             companies.",
        )
        .permission(SET_POLICY)
        .label("Set client policy")
        .resource("user")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SetPolicyInput) -> Result<Value> {
        ctx.actor.require_global(SET_POLICY)?;
        ctx.touch("user", input.user_id);
        let mut policy = ClientPolicy {
            allowed_commands: input.allowed_commands,
            key_systems: input.key_systems,
            requests_per_minute: input.requests_per_minute,
            burst: input.burst,
            max_concurrent: input.max_concurrent,
            allowed_cidrs: input.allowed_cidrs,
            max_page_size: input.max_page_size,
            idempotency_hours: input.idempotency_hours,
            require_acting_person: input.require_acting_person.filter(|required| *required),
        };
        for pattern in policy.allowed_commands.iter().flatten() {
            check_command_pattern(pattern).map_err(|why| Error::field("allowed_commands", why))?;
        }
        for system in policy.key_systems.iter().flatten() {
            if system.is_empty() || system.len() > 63 {
                return Err(Error::field("key_systems", "must have 1 to 63 characters"));
            }
        }
        // The networks as Postgres reads them, so that `10.0.0.0/8` sent
        // twice in two spellings is one network.
        if let Some(cidrs) = &policy.allowed_cidrs {
            let read: Vec<String> = sqlx::query_scalar("SELECT $1::text[]::cidr[]::text[]")
                .bind(cidrs)
                .fetch_one(&mut *ctx.conn)
                .await
                .map_err(|_| {
                    Error::field(
                        "allowed_cidrs",
                        "must be networks such as 10.0.0.0/8 or 2001:db8::/32",
                    )
                })?;
            policy.allowed_cidrs = Some(read);
        }

        let target: Option<bool> =
            sqlx::query_scalar("SELECT is_admin FROM app_user WHERE id = $1 FOR UPDATE")
                .bind(input.user_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some(target_is_admin) = target else {
            return Err(Error::field("user_id", "must be a user"));
        };
        if !ctx.actor.is_full_admin() {
            if target_is_admin {
                return Err(Error::forbidden(
                    "only an administrator can set the client policy of an administrator",
                ));
            }
            // The policy caps a client its owner may also hand rights on
            // to, so only an administrator widens it.
            let current = current(ctx, input.user_id).await?.unwrap_or_default();
            policy.narrows(&current).map_err(|why| {
                Error::forbidden(format!(
                    "only an administrator can widen a client policy: {why}"
                ))
            })?;
        }
        sqlx::query(
            "INSERT INTO client_policy (user_id, allowed_commands, key_systems,
                 requests_per_minute, burst, max_concurrent, allowed_cidrs, max_page_size,
                 idempotency_hours, updated_by, updated_at, require_acting_person)
             VALUES ($1, $2, $3, $4, $5, $6, $7::text[]::cidr[], $8, $9, $10, now(), $11)
             ON CONFLICT (user_id) DO UPDATE SET
                 allowed_commands = EXCLUDED.allowed_commands,
                 key_systems = EXCLUDED.key_systems,
                 requests_per_minute = EXCLUDED.requests_per_minute,
                 burst = EXCLUDED.burst,
                 max_concurrent = EXCLUDED.max_concurrent,
                 allowed_cidrs = EXCLUDED.allowed_cidrs,
                 max_page_size = EXCLUDED.max_page_size,
                 idempotency_hours = EXCLUDED.idempotency_hours,
                 require_acting_person = EXCLUDED.require_acting_person,
                 updated_by = EXCLUDED.updated_by,
                 updated_at = now()",
        )
        .bind(input.user_id)
        .bind(&policy.allowed_commands)
        .bind(&policy.key_systems)
        .bind(policy.requests_per_minute)
        .bind(policy.burst)
        .bind(policy.max_concurrent)
        .bind(&policy.allowed_cidrs)
        .bind(policy.max_page_size)
        .bind(policy.idempotency_hours)
        .bind(ctx.actor.user_id)
        .bind(policy.require_acting_person)
        .execute(&mut *ctx.conn)
        .await?;
        let mut out = serde_json::to_value(&policy).map_err(Error::internal)?;
        out["user_id"] = serde_json::json!(input.user_id);
        Ok(out)
    }
}

/// The client policy of a user as stored, if they have one.
pub(crate) async fn current(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<Option<ClientPolicy>> {
    let row: Option<sqlx::types::Json<ClientPolicy>> = sqlx::query_scalar(
        "SELECT jsonb_build_object(
                    'allowed_commands', p.allowed_commands, 'key_systems', p.key_systems,
                    'requests_per_minute', p.requests_per_minute, 'burst', p.burst,
                    'max_concurrent', p.max_concurrent,
                    'allowed_cidrs', p.allowed_cidrs::text[],
                    'max_page_size', p.max_page_size, 'idempotency_hours', p.idempotency_hours,
                    'require_acting_person', p.require_acting_person)
         FROM client_policy p WHERE p.user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    Ok(row.map(|json| json.0))
}

// ---------------------------------------------------------------- reading

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Text to look for in the code and the name.
    q: Option<String>,
    /// Only the principals of this owner.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    owner_id: Option<Uuid>,
    /// Only active principals (true) or only inactive ones (false).
    active: Option<bool>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
    /// Principals to skip, for paging.
    offset: Option<i64>,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Page<ServicePrincipal>;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "service_principal.list",
            "The service principals, by code, with their owners and client policies. Takes \
             user:read for all companies.",
        )
        .permission(READ)
        .label("Service principals")
        .resource("user")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Page<ServicePrincipal>> {
        ctx.actor.require_global(READ)?;
        let q = input
            .q
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(like_pattern);
        const WHERE: &str = "u.kind = 'service'
             AND ($1::text IS NULL OR u.code ILIKE $1 OR u.name ILIKE $1)
             AND ($2::uuid IS NULL OR u.owner_id = $2)
             AND ($3::bool IS NULL OR u.active = $3)";
        let total: i64 =
            sqlx::query_scalar(&format!("SELECT count(*) FROM app_user u WHERE {WHERE}"))
                .bind(&q)
                .bind(input.owner_id)
                .bind(input.active)
                .fetch_one(&mut *ctx.conn)
                .await?;
        let items = sqlx::query_as(&format!(
            "{VIEW} WHERE {WHERE} ORDER BY u.code LIMIT $4 OFFSET $5"
        ))
        .bind(&q)
        .bind(input.owner_id)
        .bind(input.active)
        .bind(ctx.actor.page_limit(input.limit, 50, MAX_LIMIT))
        .bind(input.offset.unwrap_or(0).max(0))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Page { items, total })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetInput {
    /// The service principal's user id.
    id: Uuid,
}

struct Get;

#[async_trait]
impl Command for Get {
    type Input = GetInput;
    type Output = ServicePrincipal;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "service_principal.get",
            "One service principal with its owner and client policy. Its roles are shown by \
             user.get. Takes user:read for all companies.",
        )
        .permission(READ)
        .label("Service principal")
        .resource("user")
        .target(true)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetInput) -> Result<ServicePrincipal> {
        ctx.actor.require_global(READ)?;
        view(ctx, input.id).await
    }
}
