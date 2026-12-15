//! Upgrading to service principals (kernel 16 and 17, auth 4) changes no
//! user and no token: everyone is a person, tokens still work, and
//! idempotency keys written before are cleaned as they were.

use crate::common;

use common::upgrade::Upgrade;

#[tokio::test]
async fn users_tokens_and_keys_from_before_keep_working() {
    let u = Upgrade::at(&[("kernel", 15), ("auth", 3)]).await;
    u.sql(
        "INSERT INTO app_user (id, email, name, is_admin)
             VALUES ('00000000-0000-0000-0000-0000000000a1', 'old@example.com', 'Old', false),
                    ('00000000-0000-0000-0000-0000000000a2', 'boss@example.com', 'Boss', true);
         INSERT INTO api_token (id, token_hash, user_id, name, expires_at, signed_in_with)
             VALUES ('00000000-0000-0000-0000-0000000000b1',
                     encode(sha256('erp_old_token'::bytea), 'hex'),
                     '00000000-0000-0000-0000-0000000000a1', 'login',
                     now() + interval '30 days', 'password');
         INSERT INTO idempotency_key (user_id, key, command, input_hash, output, created_at)
             VALUES ('00000000-0000-0000-0000-0000000000a1', 'old', 'x.y', 'h', '{}',
                     now() - interval '25 hours'),
                    ('00000000-0000-0000-0000-0000000000a1', 'new', 'x.y', 'h', '{}', now());",
    )
    .await;
    u.upgrade().await.unwrap();
    assert_eq!(
        u.count("SELECT count(*) FROM app_user WHERE kind = 'person' AND code IS NULL AND owner_id IS NULL")
            .await,
        2
    );
    assert_eq!(
        u.count(
            "SELECT count(*) FROM api_token WHERE rotated_from IS NULL AND issued_by IS NULL
             AND last_used_at IS NULL"
        )
        .await,
        1
    );
    assert_eq!(
        u.count("SELECT count(*) FROM idempotency_key WHERE expires_at IS NULL")
            .await,
        2
    );

    let kernel = erpcraft_server::modules(u.pool.clone()).build().unwrap();
    let actor = kernel.authenticate("erp_old_token").await.unwrap();
    assert_eq!(actor.email, "old@example.com");
    assert!(!actor.principal.is_service());
    assert!(actor.client.is_none());
    assert_eq!(actor.credential.as_deref(), Some("password"));
    // Using it is noted.
    assert_eq!(
        u.count("SELECT count(*) FROM api_token WHERE last_used_at IS NOT NULL")
            .await,
        1
    );

    // The old key goes after the installation's retention, the new stays.
    let cleaned = erpcraft_kernel::maintenance::clean(&kernel, Default::default())
        .await
        .unwrap();
    assert_eq!(cleaned.idempotency_keys, 1);
    assert_eq!(
        u.count("SELECT count(*) FROM idempotency_key WHERE key = 'new'")
            .await,
        1
    );
    drop(kernel);
    u.stop().await;
}
