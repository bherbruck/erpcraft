//! The secret store: values sealed and opened, refused in another place,
//! master key rotation, the upgrade of every column that held plain text,
//! and secrets kept out of what is recorded or shown.

use axum::http::StatusCode;
use base64::Engine;
use erpcraft_kernel::secret::{MasterKeys, Secret, SecretContext};
use serde_json::json;
use uuid::Uuid;

use crate::common;
use common::TestApp;
use common::upgrade::Upgrade;

fn new_key(byte: u8) -> String {
    base64::engine::general_purpose::STANDARD.encode([byte; 32])
}

fn kernel_with(pool: &sqlx::PgPool, keys: MasterKeys) -> erpcraft_kernel::Kernel {
    erpcraft_server::modules(pool.clone())
        .master_keys(keys)
        .build()
        .unwrap()
}

#[tokio::test]
async fn a_value_opens_only_where_it_was_sealed_and_survives_rotation() {
    let t = TestApp::start().await;
    let company = Uuid::parse_str(&t.company("SEC", "USD").await.id).unwrap();
    let secrets = t.kernel.secrets();
    let here = SecretContext::new(Some(company), "example_secret", "value_sealed", "row-1");
    let value = Secret::new("a value nobody may read");

    let stored = secrets.seal(&here, &value).await.unwrap();
    assert!(stored.starts_with("ec1:1:"), "{stored}");
    assert!(!stored.contains("nobody"));
    assert_ne!(
        stored,
        secrets.seal(&here, &value).await.unwrap(),
        "a new nonce each time"
    );
    assert_eq!(secrets.open(&here, &stored).await.unwrap(), value);

    // Another row, column, table or company does not open it, nor does a
    // changed text.
    for elsewhere in [
        SecretContext::new(Some(company), "example_secret", "value_sealed", "row-2"),
        SecretContext::new(Some(company), "example_secret", "other_sealed", "row-1"),
        SecretContext::new(Some(company), "other_secret", "value_sealed", "row-1"),
        SecretContext::new(None, "example_secret", "value_sealed", "row-1"),
    ] {
        let error = secrets.open(&elsewhere, &stored).await.unwrap_err();
        assert!(!format!("{error:?}").contains("nobody"));
    }
    let mut changed = stored.clone();
    changed.pop();
    changed.push(if stored.ends_with('A') { 'B' } else { 'A' });
    assert!(secrets.open(&here, &changed).await.is_err());
    assert!(secrets.open(&here, "plain text").await.is_err());
    assert_eq!(format!("{value:?}"), "Secret([redacted])");

    // One data key per company, wrapped by the (development) master key.
    let global = SecretContext::new(None, "example_secret", "value_sealed", "row-9");
    let global_stored = secrets.seal(&global, &value).await.unwrap();
    assert_eq!(
        t.count("SELECT count(*) FROM secret_key WHERE master_key_id = 'development'")
            .await,
        2
    );

    // Rotation: a server given the new key, with the old one as previous,
    // rewraps every data key; values are not touched.
    let new = new_key(9);
    let rotating = kernel_with(
        &t.pool,
        MasterKeys::parse(Some(&new), "development", true).unwrap(),
    );
    let rotation = rotating.secrets().rotate_master().await.unwrap();
    assert_eq!((rotation.rewrapped, rotation.unchanged), (2, 0));
    // Nothing was made under another key meanwhile: none left over.
    assert_eq!((rotation.stragglers, rotation.remaining), (0, 0));
    let again = rotating.secrets().rotate_master().await.unwrap();
    assert_eq!((again.rewrapped, again.unchanged), (0, 2));
    assert_eq!(
        t.count("SELECT count(*) FROM secret_key WHERE master_key_id = 'development'")
            .await,
        0
    );
    // The running server keeps working with the keys it had opened.
    assert_eq!(
        t.kernel.secrets().open(&here, &stored).await.unwrap(),
        value
    );
    // A server with only the new key reads everything.
    let after = kernel_with(&t.pool, MasterKeys::parse(Some(&new), "", true).unwrap());
    after.secrets().check().await.unwrap();
    assert_eq!(after.secrets().open(&here, &stored).await.unwrap(), value);
    assert_eq!(
        after.secrets().open(&global, &global_stored).await.unwrap(),
        value
    );
    // One with only the old key reads nothing, and says so at startup.
    let stale = kernel_with(&t.pool, MasterKeys::development());
    let error = stale.secrets().check().await.unwrap_err();
    assert!(
        format!("{error:?}").contains("ERPCRAFT_MASTER_KEY_PREVIOUS"),
        "{error:?}"
    );
    assert!(stale.secrets().open(&here, &stored).await.is_err());
    // Nor with a wrong key.
    let wrong = kernel_with(
        &t.pool,
        MasterKeys::parse(Some(&new_key(3)), "", true).unwrap(),
    );
    assert!(wrong.secrets().open(&here, &stored).await.is_err());
    t.stop().await;
}

/// A data key wrapped by the development key (from a time the
/// installation ran in development) is rewrapped with the real master key
/// when a production server starts, and production never opens one
/// otherwise, even when the development key is named as a previous key.
#[tokio::test]
async fn production_rewraps_development_data_keys_at_startup() {
    let t = TestApp::start().await;
    let company = Uuid::parse_str(&t.company("SED", "USD").await.id).unwrap();
    let here = SecretContext::new(Some(company), "example_secret", "value_sealed", "row-1");
    let value = Secret::new("sealed while in development");
    let stored = t.kernel.secrets().seal(&here, &value).await.unwrap();
    let development = "SELECT count(*) FROM secret_key WHERE master_key_id = 'development'";
    assert_eq!(t.count(development).await, 1);

    // Production refuses the development key as the current one.
    assert!(MasterKeys::parse(Some("development"), "", true).is_err());

    let real = new_key(11);
    let production = kernel_with(&t.pool, MasterKeys::parse(Some(&real), "", true).unwrap());
    // Before startup, a production server does not open it.
    assert!(production.secrets().open(&here, &stored).await.is_err());
    // At startup it is rewrapped, with no previous key given.
    production.secrets().check().await.unwrap();
    assert_eq!(t.count(development).await, 0);
    let fresh = kernel_with(&t.pool, MasterKeys::parse(Some(&real), "", true).unwrap());
    assert_eq!(fresh.secrets().open(&here, &stored).await.unwrap(), value);
    // A development server can no longer open it.
    assert!(
        kernel_with(&t.pool, MasterKeys::development())
            .secrets()
            .open(&here, &stored)
            .await
            .is_err()
    );

    // A development-wrapped data key that appears later (a development
    // server on the same database) is refused, not silently used, even
    // with the development key named as previous.
    let other = Uuid::parse_str(&t.company("SEE", "USD").await.id).unwrap();
    let there = SecretContext::new(Some(other), "example_secret", "value_sealed", "row-1");
    let late = kernel_with(&t.pool, MasterKeys::development())
        .secrets()
        .seal(&there, &value)
        .await
        .unwrap();
    let naming = kernel_with(
        &t.pool,
        MasterKeys::parse(Some(&real), "development", true).unwrap(),
    );
    let error = naming.secrets().open(&there, &late).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("development key"),
        "{error:?}"
    );
    // Until the next startup rewraps it.
    naming.secrets().check().await.unwrap();
    assert_eq!(t.count(development).await, 0);
    let restarted = kernel_with(&t.pool, MasterKeys::parse(Some(&real), "", true).unwrap());
    assert_eq!(
        restarted.secrets().open(&there, &late).await.unwrap(),
        value
    );
    t.stop().await;
}

/// Table, column, row expression, company, row and the plain value.
type Case = (
    &'static str,
    &'static str,
    &'static str,
    Option<Uuid>,
    String,
    &'static str,
);

const COMPANY: &str = "00000000-0000-0000-0000-0000000000c1";
const USER: &str = "00000000-0000-0000-0000-0000000000a1";
const WEBHOOK: &str = "00000000-0000-0000-0000-0000000000b1";
const PROVIDER: &str = "00000000-0000-0000-0000-0000000000b2";
const TRANSPORT: &str = "00000000-0000-0000-0000-0000000000b3";
const AS2_KEY: &str = "00000000-0000-0000-0000-0000000000b4";
const BINDING: &str = "00000000-0000-0000-0000-0000000000b5";

/// Every column that held a secret as given, written as the code of the
/// time wrote it, is sealed when the upgraded server starts, opens with
/// the context the code now uses, and its plain column is emptied.
#[tokio::test]
async fn plain_secrets_from_before_are_sealed_at_startup() {
    let u = Upgrade::at(&[
        ("kernel", 37),
        ("auth", 4),
        ("webhooks", 2),
        ("mail", 4),
        ("edi", 10),
        ("notifications", 2),
    ])
    .await;
    u.sql(&format!(
        "INSERT INTO company (id, code, name, base_currency) VALUES ('{COMPANY}', 'UPG', 'Upgrade', 'USD');
         INSERT INTO app_user (id, email, name) VALUES ('{USER}', 'old@example.com', 'Old');
         INSERT INTO webhook (id, name, url) VALUES ('{WEBHOOK}', 'old', 'https://example.com/hook');
         INSERT INTO webhook_secret VALUES ('{WEBHOOK}', 'plain-webhook-secret');
         INSERT INTO smtp_settings (company_id, host, port, username, from_address)
             VALUES ('{COMPANY}', 'smtp.example.com', 587, 'mailer', 'a@example.com');
         INSERT INTO smtp_secret VALUES ('{COMPANY}', 'plain-smtp-password');
         INSERT INTO sso_provider (id, name, slug, issuer, client_id)
             VALUES ('{PROVIDER}', 'Old', 'old', 'https://id.example.com', 'client');
         INSERT INTO sso_provider_secret VALUES ('{PROVIDER}', 'plain-client-secret');
         INSERT INTO sso_login_attempt (state_hash, provider_id, nonce, pkce_verifier,
                 browser_hash, return_to, expires_at)
             VALUES ('state-hash', '{PROVIDER}', 'n', 'plain-pkce-verifier', 'b', '/',
                     now() + interval '5 minutes');
         INSERT INTO edi_transport (id, company_id, code, name, kind)
             VALUES ('{TRANSPORT}', '{COMPANY}', 'OLD', 'Old', 'manual');
         INSERT INTO edi_transport_secret (transport_id, kind, secret)
             VALUES ('{TRANSPORT}', 'password', 'plain-transport-password');
         INSERT INTO edi_as2_key (id, transport_id, certificate, private_key, fingerprint, not_after)
             VALUES ('{AS2_KEY}', '{TRANSPORT}', '-----BEGIN CERTIFICATE-----x',
                     'plain-private-key', 'f', now() + interval '1 year');
         INSERT INTO notification_channel_binding (user_id, channel, address)
             VALUES ('{USER}', 'slack', 'https://chat.example.com/plain-hook-token');
         INSERT INTO module_route_binding (id, module, route, company_id, run_as, secret, created_by)
             VALUES ('{BINDING}', 'example', 'callback', '{COMPANY}', '{USER}',
                     'plain-route-secret-of-24-chars-or-more', '{USER}');"
    ))
    .await;
    u.upgrade().await.unwrap();
    // The SQL migrations keep the values; sealing is the server's at start.
    let kernel = erpcraft_server::modules(u.pool.clone()).build().unwrap();
    kernel.migrate().await.unwrap();

    let company = Some(Uuid::parse_str(COMPANY).unwrap());
    let cases: [Case; 8] = [
        (
            "webhook_secret",
            "secret",
            "webhook_id",
            None,
            WEBHOOK.into(),
            "plain-webhook-secret",
        ),
        (
            "smtp_secret",
            "password",
            "company_id",
            company,
            COMPANY.into(),
            "plain-smtp-password",
        ),
        (
            "sso_provider_secret",
            "client_secret",
            "provider_id",
            None,
            PROVIDER.into(),
            "plain-client-secret",
        ),
        (
            "sso_login_attempt",
            "pkce_verifier",
            "state_hash",
            None,
            "state-hash".into(),
            "plain-pkce-verifier",
        ),
        (
            "edi_transport_secret",
            "secret",
            "transport_id",
            company,
            TRANSPORT.into(),
            "plain-transport-password",
        ),
        (
            "edi_as2_key",
            "private_key",
            "id",
            company,
            AS2_KEY.into(),
            "plain-private-key",
        ),
        (
            "notification_channel_binding",
            "address",
            "user_id::text || '/' || channel",
            None,
            format!("{USER}/slack"),
            "https://chat.example.com/plain-hook-token",
        ),
        (
            "module_route_binding",
            "secret",
            "id",
            company,
            BINDING.into(),
            "plain-route-secret-of-24-chars-or-more",
        ),
    ];
    for (table, column, row, company, id, plain) in cases {
        let (legacy, sealed): (Option<String>, String) = sqlx::query_as(&format!(
            "SELECT {column}_legacy, {column}_sealed FROM {table} WHERE ({row})::text = $1"
        ))
        .bind(&id)
        .fetch_one(&u.pool)
        .await
        .unwrap_or_else(|e| panic!("{table}: {e}"));
        assert_eq!(legacy, None, "{table}: the plain column is emptied");
        assert!(!sealed.contains(plain), "{table}");
        let sealed_column: &'static str = Box::leak(format!("{column}_sealed").into_boxed_str());
        let context = SecretContext::new(company, table, sealed_column, &id);
        let opened = kernel.secrets().open(&context, &sealed).await.unwrap();
        assert_eq!(opened.expose(), plain, "{table}");
    }
    // Nothing is left in plain text anywhere in those tables.
    let everything: String = sqlx::query_scalar(
        "SELECT concat(
            (SELECT string_agg(x::text, ' ') FROM webhook_secret x),
            (SELECT string_agg(x::text, ' ') FROM notification_channel_binding x),
            (SELECT string_agg(x::text, ' ') FROM sso_provider_secret x),
            (SELECT string_agg(x::text, ' ') FROM sso_login_attempt x),
            (SELECT string_agg(x::text, ' ') FROM edi_transport_secret x),
            (SELECT string_agg(x::text, ' ') FROM edi_as2_key x),
            (SELECT string_agg(x::text, ' ') FROM notification_channel_binding x),
            (SELECT string_agg(x::text, ' ') FROM module_route_binding x),
            (SELECT string_agg(x::text, ' ') FROM secret_key x))",
    )
    .fetch_one(&u.pool)
    .await
    .unwrap();
    assert!(!everything.contains("plain-"), "{everything}");
    // Starting again seals nothing more.
    assert_eq!(kernel.secrets().seal_legacy().await.unwrap(), 0);
    drop(kernel);
    u.stop().await;
}

/// Secrets given to commands are not in the audit log, the outbox, the
/// idempotency keys, any command's output after the one that made them,
/// or `meta.describe`.
#[tokio::test]
async fn secrets_are_not_recorded_or_shown() {
    let t = TestApp::start().await;
    let given = ["webhook-secret-not-to-be-seen", "5550199"];
    let (status, body) = t
        .command(
            &t.admin,
            "webhook.create",
            json!({ "name": "seen", "url": "https://example.com/hook", "secret": given[0] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let webhook = body["id"].clone();
    // A phone number is checked without the network, unlike an SMTP host.
    let (status, body) = t
        .command(
            &t.admin,
            "channel_binding.set",
            json!({ "channel": "sms", "address": "+1 555 0199" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hint"], "…99");
    let (status, body) = t.command(&t.admin, "channel_binding.list", json!({})).await;
    assert_eq!(body["items"][0]["hint"], "…99", "{body}");
    let mut shown = format!("{status}{body}");
    let (_, body) = t
        .get(
            &t.admin,
            &format!("/api/entities/webhook/{}", webhook.as_str().unwrap()),
        )
        .await;
    shown.push_str(&body.to_string());
    let (_, body) = t
        .command(
            &t.admin,
            "webhook.deliveries",
            json!({ "webhook_id": webhook }),
        )
        .await;
    shown.push_str(&body.to_string());
    let (_, describe) = t.command(&t.admin, "meta.describe", json!({})).await;
    shown.push_str(&describe.to_string());

    let recorded: String = sqlx::query_scalar(
        "SELECT concat(
            (SELECT string_agg(a::text, ' ') FROM audit_log a),
            (SELECT string_agg(o::text, ' ') FROM outbox_event o),
            (SELECT string_agg(k::text, ' ') FROM idempotency_key k),
            (SELECT string_agg(x::text, ' ') FROM webhook_secret x),
            (SELECT string_agg(x::text, ' ') FROM notification_channel_binding x),
            (SELECT string_agg(x::text, ' ') FROM secret_key x))",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    for secret in &given {
        assert!(!shown.contains(secret), "{secret} was shown");
        assert!(!recorded.contains(secret), "{secret} was recorded");
    }
    t.stop().await;
}
