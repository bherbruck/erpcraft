//! A person's devices for push notifications.
//!
//! A device (a phone app, a browser) registers the token a push gateway
//! knows it by. The token is sealed by the kernel's secret store and never
//! returned whole; the push channel sends each message to each active
//! device through the operator's gateway (see [`crate::channels`]). A
//! person may have several devices, and removes their own. Whether push is
//! used at all is the person's choice, as for every channel: push is in
//! their notification preferences or it is not.

use chrono::{DateTime, Utc};
use erpcraft_kernel::route::{hmac_sha256, to_hex};
use erpcraft_kernel::secret::{Secret, SecretContext};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, Uuid, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};

/// Where a device's token is sealed: the installation's key, as a person
/// is of no one company.
pub(crate) fn token_context(user: Uuid, device: Uuid) -> SecretContext {
    SecretContext::new(
        None,
        "notification_push_device",
        "token_sealed",
        format!("{user}/{device}"),
    )
}

/// The most devices a person has; registering one more replaces the
/// oldest (one the gateway called gone first).
pub const MAX_DEVICES: i64 = 20;

/// Where the digest key is sealed.
fn key_context() -> SecretContext {
    SecretContext::new(None, "notification_push_key", "key_sealed", "1")
}

/// The installation's key for token digests: random, made on first use,
/// and kept sealed by the secret store.
async fn digest_key(ctx: &mut Ctx<'_>) -> Result<Secret> {
    const READ: &str = "SELECT key_sealed FROM notification_push_key";
    let stored: Option<String> = sqlx::query_scalar(READ)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    let sealed = match stored {
        Some(sealed) => sealed,
        None => {
            let key = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
            let sealed = ctx
                .kernel
                .secrets()
                .seal(&key_context(), &Secret::new(key))
                .await?;
            // Two first registrations at once keep the one stored first.
            sqlx::query(
                "INSERT INTO notification_push_key (id, key_sealed) VALUES (1, $1)
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(&sealed)
            .execute(&mut *ctx.conn)
            .await?;
            sqlx::query_scalar(READ).fetch_one(&mut *ctx.conn).await?
        }
    };
    ctx.kernel.secrets().open(&key_context(), &sealed).await
}

/// One device registered once: a digest of its token under the
/// installation's sealed key.
fn digest(key: &Secret, token: &str) -> String {
    to_hex(&hmac_sha256(key.expose().as_bytes(), token.as_bytes()))
}

fn me(ctx: &Ctx<'_>) -> Uuid {
    ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id)
}

/// A device, as its commands return it: never its token.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct DeviceView {
    pub id: Uuid,
    pub platform: String,
    pub label: Option<String>,
    /// The token's last characters.
    pub hint: String,
    pub created_at: DateTime<Utc>,
    pub last_sent_at: Option<DateTime<Utc>>,
    /// Set when the gateway said the device is gone; registering it again
    /// resumes it.
    pub disabled_at: Option<DateTime<Utc>>,
    pub disabled_reason: Option<String>,
}

const COLUMNS: &str =
    "id, platform, label, hint, created_at, last_sent_at, disabled_at, disabled_reason";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegisterInput {
    /// The token the push gateway knows the device by. Sealed when stored;
    /// never returned.
    #[schemars(extend("writeOnly" = true))]
    token: String,
    /// What kind of device it is, as the gateway understands it: `ios`,
    /// `android`, `web` or another lowercase word.
    platform: String,
    /// A name to recognise it by: "Work phone".
    label: Option<String>,
}

pub struct Register;

#[async_trait]
impl Command for Register {
    type Input = RegisterInput;
    type Output = DeviceView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "push_device.register",
            "Register a device of the caller's for push notifications: the token the \
             installation's push gateway knows it by, sealed and never returned. Registering \
             the same token again renames it and resumes it. A person has at most 20 \
             devices: one more replaces the oldest. Push is used only when the caller's \
             notification preferences include it.",
        )
        .label("Register device")
        .personal()
        .resource("push_device")
        .target(false)
        .sensitive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RegisterInput) -> Result<DeviceView> {
        let user = me(ctx);
        let token = input.token.trim().to_owned();
        if token.len() < 8 || token.len() > 4096 || token.chars().any(char::is_control) {
            return Err(Error::field(
                "token",
                "must be 8 to 4096 characters, on one line",
            ));
        }
        let platform = input.platform.trim().to_owned();
        let valid = !platform.is_empty()
            && platform.len() <= 30
            && platform
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !valid {
            return Err(Error::field(
                "platform",
                "must be a lowercase word such as ios, android or web",
            ));
        }
        if input.label.as_ref().is_some_and(|l| l.len() > 100) {
            return Err(Error::field("label", "is longer than 100 characters"));
        }
        let hint: String = {
            let tail: Vec<char> = token.chars().rev().take(4).collect();
            format!("…{}", tail.into_iter().rev().collect::<String>())
        };
        let key = digest_key(ctx).await?;
        let digest = digest(&key, &token);
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM notification_push_device WHERE user_id = $1 AND token_digest = $2",
        )
        .bind(user)
        .bind(&digest)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if existing.is_none() {
            // A new device past the most: the oldest makes way, one the
            // gateway called gone first.
            sqlx::query(
                "DELETE FROM notification_push_device WHERE id IN (
                     SELECT id FROM notification_push_device WHERE user_id = $1
                     ORDER BY disabled_at IS NOT NULL, created_at DESC, id DESC
                     OFFSET $2 - 1)",
            )
            .bind(user)
            .bind(MAX_DEVICES)
            .execute(&mut *ctx.conn)
            .await?;
        }
        let id = existing.unwrap_or_else(new_id);
        let sealed = ctx
            .kernel
            .secrets()
            .seal(&token_context(user, id), &Secret::new(token))
            .await?;
        let view: DeviceView = sqlx::query_as(&format!(
            "INSERT INTO notification_push_device (id, user_id, platform, label, token_sealed,
                 token_digest, hint)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (user_id, token_digest) DO UPDATE SET
                 platform = EXCLUDED.platform, label = EXCLUDED.label,
                 token_sealed = EXCLUDED.token_sealed, disabled_at = NULL,
                 disabled_reason = NULL
             RETURNING {COLUMNS}"
        ))
        .bind(id)
        .bind(user)
        .bind(&platform)
        .bind(&input.label)
        .bind(&sealed)
        .bind(&digest)
        .bind(&hint)
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(view)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DevicesInput {}

#[derive(Serialize, JsonSchema)]
pub struct DeviceList {
    pub items: Vec<DeviceView>,
}

pub struct Devices;

#[async_trait]
impl Command for Devices {
    type Input = DevicesInput;
    type Output = DeviceList;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "push_device.list",
            "The caller's devices for push notifications, each shown by its token's last \
             characters, and whether the gateway said it is gone.",
        )
        .label("Push devices")
        .resource("push_device")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, _input: DevicesInput) -> Result<DeviceList> {
        let items = sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM notification_push_device WHERE user_id = $1
             ORDER BY created_at, id"
        ))
        .bind(me(ctx))
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(DeviceList { items })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoveInput {
    /// The device.
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub struct Removed {
    pub id: Uuid,
}

pub struct Remove;

#[async_trait]
impl Command for Remove {
    type Input = RemoveInput;
    type Output = Removed;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "push_device.remove",
            "Remove one of the caller's devices: nothing more is pushed to it.",
        )
        .label("Remove device")
        .personal()
        .resource("push_device")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RemoveInput) -> Result<Removed> {
        let removed =
            sqlx::query("DELETE FROM notification_push_device WHERE id = $1 AND user_id = $2")
                .bind(input.id)
                .bind(me(ctx))
                .execute(&mut *ctx.conn)
                .await?
                .rows_affected();
        if removed == 0 {
            // Another's device is as one that does not exist.
            return Err(Error::not_found("push_device"));
        }
        Ok(Removed { id: input.id })
    }
}
