//! The tokens of service principals, and every user's own tokens: issuing,
//! rotating, listing and revoking them.
//!
//! A service principal signs in only with tokens. Its owner or an
//! administrator issues them; the principal never issues its own. A
//! rotation issues the new token and shortens the old one to an overlap,
//! so that a client can switch without a gap; it never lengthens a token.
//! Every issue, rotation and revocation is recorded in `auth.events` as an
//! event of kind `token`.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{MAX_DERIVED_TOKEN_DAYS, events, hash_token};

/// What the tokens of a service principal say they came from: no sign-in,
/// but an issue to the principal.
pub(crate) const SERVICE_CREDENTIAL: &str = "service";
const DEFAULT_OVERLAP_HOURS: i32 = 24;
const MAX_OVERLAP_HOURS: i32 = 168;

/// A token just issued. The token itself is shown once.
#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Issued {
    /// The token's id, to rotate or revoke it.
    id: Uuid,
    /// The token. It is shown once and never stored.
    token: String,
    expires_at: DateTime<Utc>,
}

/// Insert a token. Returns its id, the token and when it expires.
#[allow(clippy::too_many_arguments)]
async fn insert(
    ctx: &mut Ctx<'_>,
    user_id: Uuid,
    name: &str,
    scopes: Option<&[String]>,
    expires_at: Option<DateTime<Utc>>,
    days: i32,
    signed_in_with: Option<&str>,
    rotated_from: Option<Uuid>,
) -> Result<Issued> {
    let id = new_id();
    let token = format!("erp_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let expires_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO api_token (id, token_hash, user_id, name, scopes, expires_at,
             signed_in_with, rotated_from, issued_by)
         VALUES ($1, $2, $3, $4, $5, COALESCE($6, now() + make_interval(days => $7)), $8, $9,
             $10)
         RETURNING expires_at",
    )
    .bind(id)
    .bind(hash_token(&token))
    .bind(user_id)
    .bind(name)
    .bind(scopes)
    .bind(expires_at)
    .bind(days)
    .bind(signed_in_with)
    .bind(rotated_from)
    .bind(ctx.actor.user_id)
    .fetch_one(&mut *ctx.conn)
    .await?;
    Ok(Issued {
        id,
        token,
        expires_at,
    })
}

/// Record a change to a token in `auth.events`, in the command's
/// transaction.
async fn record(ctx: &mut Ctx<'_>, what: &str) -> Result<()> {
    events::record_token(&mut *ctx.conn, &ctx.actor.email, ctx.actor.user_id, what).await
}

/// A user whose tokens are being handled: whether they are a service
/// principal, its owner, and the address to name them by.
struct Holder {
    kind: String,
    owner_id: Option<Uuid>,
    email: String,
    active: bool,
}

async fn holder(ctx: &mut Ctx<'_>, user_id: Uuid) -> Result<Option<Holder>> {
    let row: Option<(String, Option<Uuid>, String, bool)> = sqlx::query_as(
        "SELECT kind, owner_id, email, active FROM app_user WHERE id = $1 FOR SHARE",
    )
    .bind(user_id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    Ok(row.map(|(kind, owner_id, email, active)| Holder {
        kind,
        owner_id,
        email,
        active,
    }))
}

/// May the actor handle the tokens of this user? Their own (except, for
/// `minting`, a service principal's own), a principal they own, or any
/// as an administrator. A token limited by scopes handles none but, when
/// not minting, its user's own.
fn may_handle(ctx: &Ctx<'_>, user_id: Uuid, holder: &Holder, minting: bool) -> bool {
    let actor = ctx.actor;
    if minting && actor.scopes.is_some() {
        return false;
    }
    if user_id == actor.user_id {
        return !(minting && actor.principal.is_service());
    }
    if actor.scopes.is_some() || actor.principal.is_service() {
        return false;
    }
    actor.is_full_admin() || (holder.kind == "service" && holder.owner_id == Some(actor.user_id))
}

// -------------------------------------------------------------- issue_token

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IssueInput {
    /// The service principal the token is for.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    user_id: Uuid,
    /// What the token is for, for example where it is installed.
    name: String,
    /// Permission patterns such as `sales_order:create`. The token can do
    /// only what both these and the principal's rights allow. Omit for all
    /// of the principal's rights.
    scopes: Option<Vec<String>>,
    /// Days until the token stops working: at most 365.
    expires_in_days: i32,
}

pub(crate) struct Issue;

#[async_trait]
impl Command for Issue {
    type Input = IssueInput;
    type Output = Issued;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "service_principal.issue_token",
            "Issue an access token for a service principal you own (an administrator: any). \
             The token is shown once. A service principal signs in with nothing else, and \
             cannot issue its own tokens. Recorded in auth.events.",
        )
        .label("Issue token")
        .resource("user")
        .target(false)
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IssueInput) -> Result<Issued> {
        let Some(target) = holder(ctx, input.user_id).await? else {
            return Err(Error::field("user_id", "must be a service principal"));
        };
        if target.kind != "service" {
            return Err(Error::field(
                "user_id",
                "must be a service principal: a person creates their own tokens with \
                 auth.create_token",
            ));
        }
        if input.user_id == ctx.actor.user_id || !may_handle(ctx, input.user_id, &target, true) {
            return Err(Error::forbidden(
                "only the owner of a service principal or an administrator issues its tokens",
            ));
        }
        if !target.active {
            return Err(Error::state("the service principal is inactive"));
        }
        if !(1..=MAX_DERIVED_TOKEN_DAYS).contains(&input.expires_in_days) {
            return Err(Error::field(
                "expires_in_days",
                format!("must be 1 to {MAX_DERIVED_TOKEN_DAYS}"),
            ));
        }
        let name = input.name.trim();
        if name.is_empty() || name.chars().count() > 200 {
            return Err(Error::field("name", "must have 1 to 200 characters"));
        }
        ctx.touch("user", input.user_id);
        let issued = insert(
            ctx,
            input.user_id,
            name,
            input.scopes.as_deref(),
            None,
            input.expires_in_days,
            Some(SERVICE_CREDENTIAL),
            None,
        )
        .await?;
        record(
            ctx,
            &format!("issued token {} '{name}' to {}", issued.id, target.email),
        )
        .await?;
        Ok(issued)
    }
}

// ------------------------------------------------------------- rotate_token

/// A token as kept, without its hash.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub(crate) struct TokenView {
    id: Uuid,
    user_id: Uuid,
    name: String,
    /// The permission patterns that cap the token; null for none.
    scopes: Option<Vec<String>>,
    /// How the token was obtained: `password`, `sso:` and a provider,
    /// `service` for a service principal's, or null.
    signed_in_with: Option<String>,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    /// Within the hour: use is noted at most once an hour.
    last_used_at: Option<DateTime<Utc>>,
    /// The token this one replaced when it was rotated.
    rotated_from: Option<Uuid>,
    /// Who issued the token.
    issued_by: Option<Uuid>,
}

const TOKEN_VIEW: &str = "SELECT id, user_id, name, scopes, signed_in_with, created_at,
        expires_at, last_used_at, rotated_from, issued_by FROM api_token";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RotateInput {
    /// The token to replace.
    token_id: Uuid,
    /// Hours the old token keeps working beside the new one: 24 when
    /// omitted, 0 to 168. The old token never works longer than it would
    /// have.
    overlap_hours: Option<i32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct Rotated {
    #[serde(flatten)]
    issued: Issued,
    /// The old token, with when it now stops working.
    previous: TokenView,
}

pub(crate) struct Rotate;

#[async_trait]
impl Command for Rotate {
    type Input = RotateInput;
    type Output = Rotated;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "auth.rotate_token",
            "Replace a token with a new one of the same name, scopes and lifetime, and let the \
             old one work beside it only for an overlap (24 hours when not said, at most 168). \
             Your own tokens, those of a service principal you own, or any as an \
             administrator; a service principal does not rotate its own. The new token is \
             shown once. Recorded in auth.events.",
        )
        .label("Rotate token")
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RotateInput) -> Result<Rotated> {
        let overlap = input.overlap_hours.unwrap_or(DEFAULT_OVERLAP_HOURS);
        if !(0..=MAX_OVERLAP_HOURS).contains(&overlap) {
            return Err(Error::field(
                "overlap_hours",
                format!("must be 0 to {MAX_OVERLAP_HOURS}"),
            ));
        }
        let old: Option<TokenView> = sqlx::query_as(&format!(
            "{TOKEN_VIEW} WHERE id = $1 AND expires_at > now() FOR UPDATE"
        ))
        .bind(input.token_id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        let Some(old) = old else {
            return Err(Error::not_found("token"));
        };
        let allowed = match holder(ctx, old.user_id).await? {
            Some(target) => may_handle(ctx, old.user_id, &target, true),
            None => false,
        };
        if !allowed {
            return Err(Error::not_found("token"));
        }
        // As long again as the old one was given, and never more than a
        // derived token may last.
        let lifetime = (old.expires_at - old.created_at)
            .num_seconds()
            .clamp(3600, i64::from(MAX_DERIVED_TOKEN_DAYS) * 86_400);
        let expires_at = Utc::now() + chrono::Duration::seconds(lifetime);
        ctx.touch("user", old.user_id);
        let issued = insert(
            ctx,
            old.user_id,
            &old.name,
            old.scopes.as_deref(),
            Some(expires_at),
            1,
            old.signed_in_with.as_deref(),
            Some(old.id),
        )
        .await?;
        let previous: TokenView = sqlx::query_as(
            "UPDATE api_token SET expires_at = LEAST(expires_at, now() + make_interval(hours => $2))
             WHERE id = $1
             RETURNING id, user_id, name, scopes, signed_in_with, created_at, expires_at,
                       last_used_at, rotated_from, issued_by",
        )
        .bind(old.id)
        .bind(overlap)
        .fetch_one(&mut *ctx.conn)
        .await?;
        record(
            ctx,
            &format!(
                "rotated token {} '{}' to {}; the old one works until {}",
                old.id, old.name, issued.id, previous.expires_at
            ),
        )
        .await?;
        Ok(Rotated { issued, previous })
    }
}

// ------------------------------------------------------------------ tokens

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TokensInput {
    /// Whose tokens: yours when omitted, a service principal you own, or
    /// anyone's as an administrator.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "user", "key": "id" }))]
    user_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub(crate) struct TokenList {
    /// The tokens that still work, newest first.
    items: Vec<TokenView>,
}

pub(crate) struct Tokens;

#[async_trait]
impl Command for Tokens {
    type Input = TokensInput;
    type Output = TokenList;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "auth.tokens",
            "The tokens that still work: your own, a service principal's you own, or anyone's \
             as an administrator. Never the tokens themselves.",
        )
        .label("Tokens")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TokensInput) -> Result<TokenList> {
        let user_id = input.user_id.unwrap_or(ctx.actor.user_id);
        let allowed = match holder(ctx, user_id).await? {
            Some(target) => may_handle(ctx, user_id, &target, false),
            None => false,
        };
        if !allowed {
            return Err(Error::forbidden(
                "you can see your own tokens and those of the service principals you own",
            ));
        }
        let items = sqlx::query_as(&format!(
            "{TOKEN_VIEW} WHERE user_id = $1 AND expires_at > now()
             ORDER BY created_at DESC, id DESC"
        ))
        .bind(user_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(TokenList { items })
    }
}

// ------------------------------------------------------------- revoke_token

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RevokeInput {
    /// The token to revoke.
    token_id: Uuid,
}

pub(crate) struct Revoke;

#[async_trait]
impl Command for Revoke {
    type Input = RevokeInput;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "auth.revoke_token",
            "Revoke a token at once: your own, a service principal's you own, or anyone's as \
             an administrator. Recorded in auth.events.",
        )
        .label("Revoke token")
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RevokeInput) -> Result<Value> {
        let row: Option<(Uuid, String)> =
            sqlx::query_as("SELECT user_id, name FROM api_token WHERE id = $1 FOR UPDATE")
                .bind(input.token_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((user_id, name)) = row else {
            return Err(Error::not_found("token"));
        };
        let allowed = match holder(ctx, user_id).await? {
            Some(target) => may_handle(ctx, user_id, &target, false),
            None => false,
        };
        if !allowed {
            return Err(Error::not_found("token"));
        }
        ctx.touch("user", user_id);
        sqlx::query("DELETE FROM api_token WHERE id = $1")
            .bind(input.token_id)
            .execute(&mut *ctx.conn)
            .await?;
        record(ctx, &format!("revoked token {} '{name}'", input.token_id)).await?;
        Ok(json!({ "token_id": input.token_id, "revoked": true }))
    }
}
