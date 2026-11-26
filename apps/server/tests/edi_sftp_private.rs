//! An SFTP transport may not point at the internal network: without
//! ERPCRAFT_EDI_ALLOW_PRIVATE (unset in this process), a private or local
//! host is refused when the transport is saved.

mod common;

use axum::http::StatusCode;
use common::TestApp;
use serde_json::json;

#[tokio::test]
async fn a_private_sftp_host_is_refused() {
    let t = TestApp::start().await;
    let c = t.company("CH", "USD").await;
    for host in ["127.0.0.1", "10.0.0.5", "169.254.169.254", "localhost"] {
        let (status, body) = t
            .command(
                &t.admin,
                "edi_transport.create",
                json!({ "company_id": c.id, "code": "VAN", "name": "VAN", "kind": "sftp",
                        "host": host, "username": "u",
                        "host_key_sha256": format!("SHA256:{}", "A".repeat(43)) }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{host}: {body}");
        assert_eq!(body["error"]["field"], "host", "{host}: {body}");
    }
    t.stop().await;
}

/// Edi 0007 on a database with interchanges from before it: they keep
/// their transport (`manual`) and start with no attempts.
#[tokio::test]
async fn edi_0007_upgrades_interchanges_written_before_it() {
    use common::upgrade::Upgrade;
    let u = Upgrade::at(&[("edi", 5)]).await;
    u.sql(
        "INSERT INTO edi_interchange (id, direction, sha256, size, payload, state)
         VALUES (gen_random_uuid(), 'in', repeat('a', 64), 3, 'abc', 'unreadable');",
    )
    .await;
    let upgraded = u.upgrade().await;
    let kept = u
        .count(
            "SELECT count(*) FROM edi_interchange
             WHERE transport = 'manual' AND attempts = 0 AND transport_id IS NULL",
        )
        .await;
    u.stop().await;
    upgraded.unwrap();
    assert_eq!(kept, 1);
}
