//! File custom fields hold an attachment, with the attachment's rules, and
//! a gallery view lays records out by one.

use axum::http::StatusCode;
use base64::Engine as _;
use serde_json::{Value, json};

use crate::common::{self, TestApp};

const PRODUCT: &str = "x_cat.product";

async fn ok(t: &TestApp, token: &str, name: &str, input: Value) -> Value {
    let (status, body) = t.command(token, name, input).await;
    assert_eq!(status, StatusCode::OK, "{name}: {body}");
    body
}

async fn attach(t: &TestApp, resource: &str, id: &str, media_type: &str, bytes: &[u8]) -> String {
    let added = ok(
        t,
        &t.admin,
        "attachment.add",
        json!({
            "resource": resource, "record_id": id, "name": "file", "media_type": media_type,
            "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
        }),
    )
    .await;
    common::id(&added)
}

#[tokio::test]
async fn a_file_field_holds_an_attachment_its_reader_may_see() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    // A setting a file field does not have, and a media type that is not one.
    let (status, body) = t
        .command(
            &t.admin,
            "custom_field.create",
            json!({ "resource": "item", "name": "sheet", "label": "Sheet", "kind": "file",
                    "settings": { "accept": ["Image"] } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    ok(
        &t,
        &t.admin,
        "record_type.define",
        json!({
            "name": PRODUCT, "label": "Product",
            "fields": [
                { "name": "name", "label": "Name", "kind": "text" },
                { "name": "photo", "label": "Photo", "kind": "file",
                  "settings": { "accept": ["image/"] } },
            ],
            "display_fields": ["name"],
        }),
    )
    .await;
    ok(
        &t,
        &t.admin,
        "record_type.define",
        json!({ "name": "x_cat.secret", "label": "Secret",
                "fields": [{ "name": "name", "label": "Name", "kind": "text" }] }),
    )
    .await;
    let product = common::id(
        &ok(
            &t,
            &t.admin,
            "record.create",
            json!({ "type": PRODUCT, "company_id": a.id, "custom": { "name": "Bolt" } }),
        )
        .await,
    );
    let secret = common::id(
        &ok(
            &t,
            &t.admin,
            "record.create",
            json!({ "type": "x_cat.secret", "company_id": a.id, "custom": { "name": "S" } }),
        )
        .await,
    );
    let photo = attach(&t, PRODUCT, &product, "image/png", b"\x89PNG one").await;
    let text = attach(&t, PRODUCT, &product, "text/plain", b"notes").await;
    let hidden = attach(&t, "x_cat.secret", &secret, "image/png", b"\x89PNG two").await;

    let set =
        |value: Value| json!({ "type": PRODUCT, "id": product, "custom": { "photo": value } });
    // Not an image; not an attachment at all.
    let (status, body) = t.command(&t.admin, "record.update", set(json!(text))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("image/"), "{body}");
    let (status, body) = t
        .command(&t.admin, "record.update", set(json!(uuid::Uuid::new_v4())))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("names no attachment"), "{body}");

    let updated = ok(&t, &t.admin, "record.update", set(json!(photo))).await;
    assert_eq!(updated["custom"]["photo"], photo);

    // A reader of products who may not read the record a file is on sees
    // no file.
    let other = common::id(
        &ok(
            &t,
            &t.admin,
            "record.create",
            json!({ "type": PRODUCT, "company_id": a.id,
                    "custom": { "name": "Nut", "photo": hidden } }),
        )
        .await,
    );
    let clerk = t
        .user_with_role("clerk@example.com", &["x_cat.product:read"], &a.id)
        .await;
    let mine = ok(
        &t,
        &clerk,
        "record.get",
        json!({ "type": PRODUCT, "id": product }),
    )
    .await;
    assert_eq!(mine["custom"]["photo"], photo);
    let theirs = ok(
        &t,
        &clerk,
        "record.get",
        json!({ "type": PRODUCT, "id": other }),
    )
    .await;
    assert_eq!(theirs["custom"]["photo"], Value::Null, "{theirs}");
    // Filtering by it tells the clerk nothing either.
    let found = ok(
        &t,
        &clerk,
        "record.list",
        json!({ "type": PRODUCT, "filters": { "custom.photo": hidden } }),
    )
    .await;
    assert_eq!(found["items"].as_array().unwrap().len(), 0, "{found}");
    let found = ok(
        &t,
        &t.admin,
        "record.list",
        json!({ "type": PRODUCT, "filters": { "custom.photo": hidden } }),
    )
    .await;
    assert_eq!(found["items"].as_array().unwrap().len(), 1, "{found}");
    t.stop().await;
}

#[tokio::test]
async fn a_gallery_shows_the_picture_of_a_file_field() {
    let t = TestApp::start().await;
    ok(
        &t,
        &t.admin,
        "record_type.define",
        json!({
            "name": PRODUCT, "label": "Product",
            "fields": [
                { "name": "name", "label": "Name", "kind": "text" },
                { "name": "photo", "label": "Photo", "kind": "file" },
            ],
        }),
    )
    .await;
    let save = |extra: Value| {
        let mut input = json!({ "resource": PRODUCT, "name": "Pictures", "view_type": "gallery",
                                "columns": ["custom.name"] });
        for (k, v) in extra.as_object().unwrap() {
            input[k] = v.clone();
        }
        input
    };
    let (status, body) = t.command(&t.admin, "view.save", save(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "image_field");
    assert!(body.to_string().contains("custom.photo"), "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "view.save",
            save(json!({ "image_field": "custom.name" })),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let view = ok(
        &t,
        &t.admin,
        "view.save",
        save(json!({ "image_field": "custom.photo" })),
    )
    .await;
    assert_eq!(view["view_type"], "gallery");
    assert_eq!(view["image_field"], "custom.photo");
    let (status, body) = t
        .command(
            &t.admin,
            "view.save",
            json!({ "resource": PRODUCT, "name": "Rows", "image_field": "custom.photo" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // A gallery travels in a bundle.
    let bundle = ok(
        &t,
        &t.admin,
        "bundle.export",
        json!({ "name": "cat", "version": "1", "namespaces": ["x_cat"] }),
    )
    .await;
    assert_eq!(bundle["saved_views"][0]["view_type"], "gallery");
    assert_eq!(
        bundle["saved_views"][0]["definition"]["image_field"],
        "custom.photo"
    );
    t.stop().await;
}
