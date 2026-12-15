//! Custom fields: fields a company adds to an entity, to a document's
//! header and to its lines, without a build. Written and read under
//! `custom`, filtered and sorted as `custom.<name>`, read by conditions as
//! `record.custom.<name>`, with the rules of each field applied on every
//! path that reads or writes them.

use crate::common;

use axum::http::StatusCode;
use common::upgrade::Upgrade;
use common::{Company, TestApp, id};
use serde_json::{Value, json};

/// Define a custom field as the administrator; it must be accepted.
async fn field(t: &TestApp, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, "custom_field.create", input).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn message(body: &Value) -> String {
    body["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn codes(page: &Value) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["code"].as_str().unwrap().to_owned())
        .collect()
}

async fn item(t: &TestApp, token: &str, code: &str, custom: Value) -> (StatusCode, Value) {
    t.post(
        token,
        "/api/entities/item",
        json!({ "code": code, "name": code, "custom": custom }),
    )
    .await
}

/// The fields of an item most tests use.
async fn item_fields(t: &TestApp) {
    field(
        t,
        json!({ "resource": "item", "name": "grade", "label": "Grade", "kind": "choice",
                "settings": { "options": [{ "value": "a" }, { "value": "b" }, { "value": "c" }] },
                "required": true }),
    )
    .await;
    field(
        t,
        json!({ "resource": "item", "name": "weight", "label": "Weight", "kind": "number",
                "settings": { "unit": "kg", "scale": 3 },
                "validation": "record.custom.weight > 0",
                "validation_message": "a weight is more than nothing" }),
    )
    .await;
    field(
        t,
        json!({ "resource": "item", "name": "fragile", "label": "Fragile", "kind": "yes_no",
                "default": false }),
    )
    .await;
    field(
        t,
        json!({ "resource": "item", "name": "reviewed_on", "label": "Reviewed on",
                "kind": "date" }),
    )
    .await;
    field(
        t,
        json!({ "resource": "item", "name": "double_weight", "label": "Double weight",
                "kind": "computed",
                "settings": { "expression": "record.custom.weight * 2.0" } }),
    )
    .await;
}

#[tokio::test]
async fn an_entity_field_is_written_read_filtered_and_sorted() {
    let t = TestApp::start().await;
    item_fields(&t).await;

    let (status, created) = item(
        &t,
        &t.admin,
        "W1",
        json!({ "grade": "b", "weight": "12.5", "reviewed_on": "2026-03-15" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    // The default is filled in, the computed field worked out on read.
    assert_eq!(created["custom"]["grade"], json!("b"));
    assert_eq!(created["custom"]["weight"], json!("12.5"));
    assert_eq!(created["custom"]["fragile"], json!(false));
    assert_eq!(created["custom"]["reviewed_on"], json!("2026-03-15"));
    assert_eq!(created["custom"]["double_weight"].as_f64(), Some(25.0));
    item(&t, &t.admin, "W2", json!({ "grade": "a", "weight": "3" })).await;
    item(
        &t,
        &t.admin,
        "W3",
        json!({ "grade": "c", "weight": "100", "fragile": true }),
    )
    .await;

    // A person must give a required field, values must fit their kind and
    // pass the validation, and a computed field cannot be set.
    let (status, body) = item(&t, &t.admin, "X1", json!({ "weight": "1" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("grade"), "{body}");
    for (custom, says) in [
        (json!({ "grade": "z" }), "one of"),
        (
            json!({ "grade": "a", "weight": "-1" }),
            "a weight is more than nothing",
        ),
        (
            json!({ "grade": "a", "weight": "1.2345" }),
            "decimal places",
        ),
        (
            json!({ "grade": "a", "reviewed_on": "15.3.2026" }),
            "2026-03-15",
        ),
        (json!({ "grade": "a", "double_weight": 3 }), "worked out"),
        (json!({ "grade": "a", "colour": "red" }), "colour"),
    ] {
        let (status, body) = item(&t, &t.admin, "X1", custom.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{custom}: {body}");
        assert!(message(&body).contains(says), "{custom}: {body}");
    }

    // A change sends only what changes.
    let w1 = id(&created);
    let (status, changed) = t
        .patch(
            &t.admin,
            &format!("/api/entities/item/{w1}"),
            json!({ "custom": { "weight": "20" } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["custom"]["grade"], json!("b"));
    assert_eq!(changed["custom"]["weight"], json!("20"));
    assert_eq!(changed["custom"]["double_weight"].as_f64(), Some(40.0));

    // Lists filter, sort and search by them like built-in fields.
    let (status, page) = t.get(&t.admin, "/api/entities/item?custom.grade=a").await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(codes(&page), ["W2"]);
    let (status, page) = t
        .get(&t.admin, "/api/entities/item?custom.fragile=true")
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(codes(&page), ["W3"]);
    let (status, page) = t
        .get(&t.admin, "/api/entities/item?sort=-custom.weight")
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    // As numbers, not as text: 100 before 20 before 3.
    assert_eq!(codes(&page), ["W3", "W1", "W2"]);
    let (status, page) = t
        .get(&t.admin, "/api/entities/item?sort=custom.grade")
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    // A choice sorts in the order of its options.
    assert_eq!(codes(&page), ["W2", "W1", "W3"]);
    let (status, page) = t
        .command(
            &t.admin,
            "entity.list",
            json!({ "entity": "item", "where": "record.custom.weight >= 20 && !record.custom.fragile",
                    "sort": ["code"] }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(codes(&page), ["W1"]);
    // A computed field cannot be filtered by: it is not stored.
    let (status, body) = t
        .get(&t.admin, "/api/entities/item?custom.double_weight=40")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // An entity with no custom fields shows none.
    let (_, warehouses) = t.get(&t.admin, "/api/entities/currency").await;
    assert!(
        warehouses["items"][0].get("custom").is_none(),
        "{warehouses}"
    );
    t.stop().await;
}

#[tokio::test]
async fn a_hidden_field_disappears_and_its_values_stay() {
    let t = TestApp::start().await;
    let made = field(
        &t,
        json!({ "resource": "item", "name": "colour", "label": "Colour", "kind": "text" }),
    )
    .await;
    let (_, created) = item(&t, &t.admin, "W1", json!({ "colour": "red" })).await;
    let path = format!("/api/entities/item/{}", id(&created));

    let (status, hidden) = t
        .command(&t.admin, "custom_field.hide", json!({ "id": made["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{hidden}");
    assert_eq!(hidden["hidden"], json!(true));
    let (_, read) = t.get(&t.admin, &path).await;
    assert!(read.get("custom").is_none(), "{read}");
    let (status, body) = t
        .get(&t.admin, "/api/entities/item?custom.colour=red")
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = item(&t, &t.admin, "W2", json!({ "colour": "blue" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // A new field cannot take its name; showing it again brings it back.
    let (status, body) = t
        .command(
            &t.admin,
            "custom_field.create",
            json!({ "resource": "item", "name": "colour", "label": "Colour", "kind": "text" }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, shown) = t
        .command(
            &t.admin,
            "custom_field.update",
            json!({ "id": made["id"], "hidden": false }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{shown}");
    let (_, read) = t.get(&t.admin, &path).await;
    assert_eq!(read["custom"]["colour"], json!("red"), "{read}");

    // The list of definitions shows hidden ones on request.
    let (status, list) = t
        .command(&t.admin, "custom_field.list", json!({ "resource": "item" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "{list}");
    t.stop().await;
}

#[tokio::test]
async fn managing_fields_takes_its_own_permission() {
    let t = TestApp::start().await;
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["item:read", "item:create", "item:update"]),
            None,
        )
        .await;
    let (status, body) = t
        .command(
            &clerk,
            "custom_field.create",
            json!({ "resource": "item", "name": "colour", "label": "Colour", "kind": "text" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Bad definitions are refused with the field at fault.
    for (input, says) in [
        (
            json!({ "resource": "nothing", "name": "x", "label": "X", "kind": "text" }),
            "nothing",
        ),
        (
            json!({ "resource": "item", "name": "Bad Name", "label": "X", "kind": "text" }),
            "name",
        ),
        (
            json!({ "resource": "item", "name": "x", "label": "X", "kind": "choice" }),
            "options",
        ),
        (
            json!({ "resource": "item", "name": "x", "label": "X", "kind": "link",
                 "settings": { "target": "nothing" } }),
            "nothing",
        ),
        (
            json!({ "resource": "item", "name": "x", "label": "X", "kind": "computed",
                 "settings": { "expression": "record.custom.x +" } }),
            "expression",
        ),
        (
            json!({ "resource": "item", "name": "x", "label": "X", "kind": "text",
                 "settings": { "unit": "kg" } }),
            "unit",
        ),
    ] {
        let (status, body) = t
            .command(&t.admin, "custom_field.create", input.clone())
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{input}: {body}");
        assert!(message(&body).contains(says), "{input}: {body}");
    }
    t.stop().await;
}

#[tokio::test]
async fn field_rules_hold_on_every_path() {
    let t = TestApp::start().await;
    item_fields(&t).await;
    field(
        &t,
        json!({ "resource": "item", "name": "landed_cost", "label": "Landed cost",
                "kind": "money", "settings": { "currency": "USD" },
                "read_permission": "item:read_cost", "write_permission": "item:write_cost" }),
    )
    .await;
    let (_, created) = item(
        &t,
        &t.admin,
        "W1",
        json!({ "grade": "a", "weight": "2", "landed_cost": "9.50" }),
    )
    .await;
    assert_eq!(created["custom"]["landed_cost"], json!("9.50"));
    let path = format!("/api/entities/item/{}", id(&created));

    // A clerk without item:read_cost, and whose role withholds the weight.
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["item:read", "item:create", "item:update", "print_template:create",
                   { "deny": "item:read", "fields": ["custom.weight"] }]),
            None,
        )
        .await;
    let (status, read) = t.get(&clerk, &path).await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert_eq!(read["custom"]["grade"], json!("a"));
    assert!(read["custom"].get("landed_cost").is_none(), "{read}");
    assert!(read["custom"].get("weight").is_none(), "{read}");
    // What is worked out from a withheld field is worked out without it.
    assert!(read["custom"]["double_weight"].is_null(), "{read}");
    let (_, page) = t.get(&clerk, "/api/entities/item").await;
    assert!(
        page["items"][0]["custom"].get("landed_cost").is_none(),
        "{page}"
    );

    // Neither can be filtered or sorted by, which would tell the value.
    for query in [
        "custom.landed_cost=9.50",
        "custom.weight=2",
        "sort=custom.landed_cost",
    ] {
        let (status, body) = t.get(&clerk, &format!("/api/entities/item?{query}")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{query}: {body}");
    }
    let (status, body) = t
        .command(
            &clerk,
            "entity.list",
            json!({ "entity": "item", "where": "record.custom.landed_cost > 1.0" }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");

    // Nor written.
    let (status, body) = t
        .patch(&clerk, &path, json!({ "custom": { "landed_cost": "1" } }))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = t
        .patch(&clerk, &path, json!({ "custom": { "grade": "b" } }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // The stored value of the field they cannot write stays.
    let (_, read) = t.get(&t.admin, &path).await;
    assert_eq!(read["custom"]["landed_cost"], json!("9.50"));

    // meta.describe tells the interface what the clerk may do with each.
    let (status, described) = t.command(&clerk, "meta.describe", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{described}");
    let fields = described["custom_fields"].as_array().unwrap();
    let named = |name: &str| fields.iter().find(|f| f["name"] == name).cloned();
    assert!(named("landed_cost").is_none(), "{described}");
    assert!(named("weight").is_none(), "{described}");
    let grade = named("grade").unwrap();
    assert_eq!(
        grade["access"],
        json!({ "read": true, "write": true, "query": true })
    );
    assert_eq!(grade["path"], json!("custom.grade"));

    // MCP: the tools of the resource list the fields the clerk may write.
    let tools = t
        .tool(&clerk, "erpcraft_tools", json!({ "resource": "item" }))
        .await;
    let text = tools.to_string();
    assert!(text.contains("grade"), "{text}");
    assert!(!text.contains("landed_cost"), "{text}");
    let tools = t
        .tool(&t.admin, "erpcraft_tools", json!({ "resource": "item" }))
        .await;
    assert!(tools.to_string().contains("landed_cost"));
    t.stop().await;
}

/// A journal entry with header and line fields, as `token`.
async fn entry(
    t: &TestApp,
    token: &str,
    c: &Company,
    custom: Value,
    lines: [Value; 2],
) -> (StatusCode, Value) {
    let [first, second] = lines;
    let mut debit = json!({ "account_id": c.cash, "debit": "10.00" });
    let mut credit = json!({ "account_id": c.revenue, "credit": "10.00" });
    if !first.is_null() {
        debit["custom"] = first;
    }
    if !second.is_null() {
        credit["custom"] = second;
    }
    t.post(
        token,
        "/api/documents/journal_entry",
        json!({ "company_id": c.id, "doc_date": "2026-03-15", "custom": custom,
                "body": { "lines": [debit, credit] } }),
    )
    .await
}

#[tokio::test]
async fn documents_carry_fields_on_the_header_and_the_lines() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    field(
        &t,
        json!({ "resource": "journal_entry", "name": "reference", "label": "Reference",
                "kind": "text", "required": true, "indexed": true }),
    )
    .await;
    field(
        &t,
        json!({ "resource": "journal_entry", "collection": "lines", "name": "cost_center",
                "label": "Cost center", "kind": "choice", "required": true,
                "settings": { "options": [{ "value": "north" }, { "value": "south" }] } }),
    )
    .await;
    field(
        &t,
        json!({ "resource": "journal_entry", "collection": "lines", "name": "first_reference",
                "label": "First reference", "kind": "computed",
                "settings": { "expression": "document.custom.reference == 'R-1'" } }),
    )
    .await;

    let (status, body) = entry(
        &t,
        &t.admin,
        &c,
        json!({}),
        [
            json!({ "cost_center": "north" }),
            json!({ "cost_center": "south" }),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("reference"), "{body}");
    let (status, body) = entry(
        &t,
        &t.admin,
        &c,
        json!({ "reference": "R-1" }),
        [json!({ "cost_center": "north" }), Value::Null],
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("line 2"), "{body}");

    let (status, doc) = entry(
        &t,
        &t.admin,
        &c,
        json!({ "reference": "R-1" }),
        [
            json!({ "cost_center": "north" }),
            json!({ "cost_center": "south" }),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{doc}");
    assert_eq!(doc["custom"]["reference"], json!("R-1"));
    let lines = doc["body"]["lines"].as_array().unwrap();
    assert_eq!(lines[0]["custom"]["cost_center"], json!("north"));
    assert_eq!(lines[1]["custom"]["cost_center"], json!("south"));
    assert_eq!(lines[1]["custom"]["first_reference"], json!(true));
    entry(
        &t,
        &t.admin,
        &c,
        json!({ "reference": "R-2" }),
        [
            json!({ "cost_center": "north" }),
            json!({ "cost_center": "north" }),
        ],
    )
    .await;

    // An edit that sends lines back without their custom fields keeps them;
    // one that sends a value changes only it.
    let doc_id = id(&doc);
    let mut lines = doc["body"]["lines"].clone();
    for line in lines.as_array_mut().unwrap() {
        line.as_object_mut().unwrap().remove("custom");
    }
    lines[1]["custom"] = json!({ "cost_center": "north" });
    let (status, changed) = t
        .command(
            &t.admin,
            "document.update",
            json!({ "doc_type": "journal_entry", "id": doc_id, "version": doc["version"],
                    "body": { "lines": lines }, "custom": { "reference": "R-1b" } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["custom"]["reference"], json!("R-1b"));
    assert_eq!(
        changed["body"]["lines"][0]["custom"]["cost_center"],
        json!("north")
    );
    assert_eq!(
        changed["body"]["lines"][1]["custom"]["cost_center"],
        json!("north")
    );

    // Lists filter, sort and condition by the header's fields.
    let (status, page) = t
        .get(
            &t.admin,
            "/api/documents/journal_entry?custom.reference=R-2",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().unwrap().len(), 1, "{page}");
    assert_eq!(page["items"][0]["custom"]["reference"], json!("R-2"));
    let (status, page) = t
        .get(
            &t.admin,
            "/api/documents/journal_entry?sort=-custom.reference",
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"][0]["custom"]["reference"], json!("R-2"));
    let (status, page) = t
        .command(
            &t.admin,
            "document.list",
            json!({ "doc_type": "journal_entry", "where": "record.custom.reference == 'R-1b'" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["items"].as_array().unwrap().len(), 1, "{page}");

    // Print templates read them like any other field.
    let (status, page) = t
        .command(
            &t.admin,
            "print_template.preview",
            json!({ "doc_type": "journal_entry", "id": doc_id,
                    "body": "<p>{{ doc.custom.reference }}{% for l in doc.body.lines %} {{ l.custom.cost_center }}{% endfor %} {{ meta.custom_fields | length }}</p>" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(
        page["html"]
            .as_str()
            .unwrap()
            .contains("<p>R-1b north north 3</p>"),
        "{page}"
    );

    // The index asked for is built in the background, concurrently, and
    // dropped when the field no longer wants one.
    let built = erpcraft_kernel::custom_field::sync_indexes(&t.kernel)
        .await
        .unwrap();
    assert_eq!(built.created.len(), 1, "{built:?}");
    assert_eq!(
        t.count("SELECT count(*) FROM pg_indexes WHERE tablename = 'document' AND indexname LIKE 'erp_cf_%'")
            .await,
        1
    );
    let again = erpcraft_kernel::custom_field::sync_indexes(&t.kernel)
        .await
        .unwrap();
    assert!(
        again.created.is_empty() && again.dropped.is_empty(),
        "{again:?}"
    );
    t.stop().await;
}

async fn warehouse(
    t: &TestApp,
    token: &str,
    c: &Company,
    code: &str,
    custom: Value,
) -> (StatusCode, Value) {
    t.post(
        token,
        "/api/entities/warehouse",
        json!({ "company_id": c.id, "code": code, "name": code, "custom": custom }),
    )
    .await
}

#[tokio::test]
async fn a_link_never_shows_a_record_the_reader_cannot_read() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    field(
        &t,
        json!({ "resource": "warehouse", "name": "account", "label": "Account", "kind": "link",
                "settings": { "target": "account" } }),
    )
    .await;
    field(
        &t,
        json!({ "resource": "warehouse", "name": "source", "label": "Source", "kind": "link",
                "settings": { "target": "journal_entry" } }),
    )
    .await;
    let entry_b = id(&t.draft(&t.admin, &b, "5.00").await);
    let (status, both) = warehouse(
        &t,
        &t.admin,
        &a,
        "W1",
        json!({ "account": b.cash, "source": entry_b }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{both}");
    let (_, mine) = warehouse(&t, &t.admin, &a, "W2", json!({ "account": a.cash })).await;

    // A clerk of company A only.
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!([
                "warehouse:read",
                "warehouse:create",
                "warehouse:update",
                "account:read",
                "journal_entry:read"
            ]),
            Some(&a.id),
        )
        .await;
    let (status, read) = t
        .get(&clerk, &format!("/api/entities/warehouse/{}", id(&both)))
        .await;
    assert_eq!(status, StatusCode::OK, "{read}");
    assert!(read["custom"]["account"].is_null(), "{read}");
    assert!(read["custom"]["source"].is_null(), "{read}");
    let (_, read) = t
        .get(&clerk, &format!("/api/entities/warehouse/{}", id(&mine)))
        .await;
    assert_eq!(read["custom"]["account"], json!(a.cash));

    // Writing one the writer cannot read is refused as if it did not exist.
    let (status, unreadable) = warehouse(&t, &clerk, &a, "W3", json!({ "account": b.cash })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{unreadable}");
    let (status, missing) = warehouse(
        &t,
        &clerk,
        &a,
        "W3",
        json!({ "account": "00000000-0000-0000-0000-000000000001" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{missing}");
    assert_eq!(message(&unreadable), message(&missing));
    // An id of another kind of record is not a link either.
    let (status, body) = warehouse(&t, &t.admin, &a, "W3", json!({ "source": a.cash })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // `$external` stands for the record here as anywhere.
    t.create("external_system", json!({ "code": "shop", "name": "shop" }))
        .await;
    let (status, body) = t
        .command(
            &t.admin,
            "external_key.bind",
            json!({ "system": "shop", "resource": "account", "external_id": "CASH",
                    "record_id": a.cash }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = warehouse(
        &t,
        &clerk,
        &a,
        "W4",
        json!({ "account": { "$external": { "system": "shop", "resource": "account", "id": "CASH" } } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["custom"]["account"], json!(a.cash));
    t.stop().await;
}

/// What receiving into stock needs: a company that buys, an item, a
/// vendor, a warehouse and an approved order for 100 of the item.
async fn approved_order(t: &TestApp) -> (Company, String, Value) {
    let c = t.company("ACME", "USD").await;
    let account = |code: &'static str, kind: &'static str| {
        let company = c.id.clone();
        async move {
            t.create(
                "account",
                json!({ "company_id": company, "code": code, "name": code, "account_type": kind }),
            )
            .await
        }
    };
    let inventory = account("1300", "asset").await;
    let payable = account("2000", "liability").await;
    let grni = account("2100", "liability").await;
    let variance = account("5200", "expense").await;
    t.create(
        "purchasing_settings",
        json!({ "company_id": c.id, "grni_account_id": grni, "payable_account_id": payable,
                "price_variance_account_id": variance }),
    )
    .await;
    t.inventory_rule(&c.id, &inventory).await;
    let item = t
        .create("item", json!({ "code": "PART", "name": "Part" }))
        .await;
    let vendor = t
        .create("vendor", json!({ "code": "V1", "name": "Vendor" }))
        .await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/purchase_order",
            json!({ "company_id": c.id, "doc_date": "2026-03-15",
                    "body": { "vendor_id": vendor, "lines": [{ "item_id": item,
                              "warehouse_id": warehouse, "qty": "100", "unit_price": "2.00" }] } }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, order) = t
        .command(
            &t.admin,
            "purchase_order.approve",
            json!({ "id": id(&draft) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{order}");
    (c, warehouse, order)
}

#[tokio::test]
async fn a_policy_reads_the_fields_of_its_record() {
    let t = TestApp::start().await;
    let (c, _, order) = approved_order(&t).await;
    field(
        &t,
        json!({ "resource": "purchase_receipt", "name": "counted_twice", "label": "Counted twice",
                "kind": "yes_no", "default": false }),
    )
    .await;
    // More than was ordered is accepted only when it was counted twice.
    for data in [
        json!({ "company_id": c.id, "point": "purchase_receipt.over_receipt", "effect": "allow",
                "condition": "facts.custom.counted_twice == true", "priority": 10 }),
        json!({ "company_id": c.id, "point": "purchase_receipt.over_receipt", "effect": "refuse",
                "condition": null, "message": "count it twice first", "priority": 20 }),
    ] {
        let (status, body) = t.post(&t.admin, "/api/entities/policy_rule", data).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let receive = |custom: Value| {
        let t = &t;
        let c = &c;
        let order = &order;
        async move {
            let (status, draft) = t
                .post(
                    &t.admin,
                    "/api/documents/purchase_receipt",
                    json!({ "company_id": c.id, "doc_date": "2026-03-15", "custom": custom,
                            "body": { "purchase_order_id": order["id"], "lines": [{
                                "order_line_id": order["body"]["lines"][0]["id"], "qty": "106" }] } }),
                )
                .await;
            assert_eq!(status, StatusCode::CREATED, "{draft}");
            t.command(
                &t.admin,
                "purchase_receipt.post",
                json!({ "id": id(&draft) }),
            )
            .await
        }
    };
    let (status, body) = receive(json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(message(&body).contains("count it twice first"), "{body}");
    let (status, body) = receive(json!({ "counted_twice": true })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn definitions_changed_elsewhere_are_seen_without_a_restart() {
    let t = TestApp::start().await;
    field(
        &t,
        json!({ "resource": "item", "name": "colour", "label": "Colour", "kind": "text" }),
    )
    .await;
    let (_, created) = item(&t, &t.admin, "W1", json!({ "colour": "red" })).await;
    let path = format!("/api/entities/item/{}", id(&created));
    // Another server hides it: only the database changes.
    sqlx::query("UPDATE custom_field SET hidden = true")
        .execute(&t.pool)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    let (_, read) = t.get(&t.admin, &path).await;
    assert!(read.get("custom").is_none(), "{read}");
    t.stop().await;
}

/// Records written before custom fields existed get an empty set of them
/// and keep working.
#[tokio::test]
async fn records_from_before_get_empty_custom_fields() {
    let u = Upgrade::at(&[("kernel", 22)]).await;
    u.sql(
        "INSERT INTO item (id, code, name) VALUES ('00000000-0000-0000-0000-0000000000c1', 'OLD', 'Old');",
    )
    .await;
    u.upgrade().await.unwrap();
    let kernel = erpcraft_server::modules(u.pool.clone()).build().unwrap();
    kernel.migrate().await.unwrap();
    assert_eq!(
        u.count("SELECT count(*) FROM item WHERE custom = '{}'::jsonb")
            .await,
        1
    );
    assert_eq!(
        u.count(
            "SELECT count(*) FROM information_schema.columns
             WHERE table_name = 'document' AND column_name IN ('custom', 'line_custom')"
        )
        .await,
        2
    );
    // Migrating again changes nothing.
    kernel.migrate().await.unwrap();
    drop(kernel);
    u.stop().await;
}

/// The warehouses whose custom link `account` names `id`, as `token`.
async fn by_account(t: &TestApp, token: &str, id: &str) -> (StatusCode, Value) {
    t.get(
        token,
        &format!("/api/entities/warehouse?custom.account={id}"),
    )
    .await
}

/// Filtering by a link names an id: for one the reader may not read, the
/// list answers as for an id that names nothing, or it would tell them
/// which records link to a record they cannot see.
#[tokio::test]
async fn filtering_by_a_link_reveals_no_record_the_reader_cannot_read() {
    let t = TestApp::start().await;
    let a = t.company("ACME", "USD").await;
    let b = t.company("BETA", "USD").await;
    field(
        &t,
        json!({ "resource": "warehouse", "name": "account", "label": "Account", "kind": "link",
                "settings": { "target": "account" } }),
    )
    .await;
    let (status, body) = warehouse(&t, &t.admin, &a, "W1", json!({ "account": b.cash })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = warehouse(&t, &t.admin, &a, "W2", json!({ "account": a.cash })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["warehouse:read", "account:read"]),
            Some(&a.id),
        )
        .await;

    // The administrator finds each by what it links to.
    let (_, page) = by_account(&t, &t.admin, &b.cash).await;
    assert_eq!(codes(&page), ["W1"], "{page}");
    // The clerk finds the one they may follow ...
    let (_, page) = by_account(&t, &clerk, &a.cash).await;
    assert_eq!(codes(&page), ["W2"], "{page}");
    // ... and nothing for an account of another company, exactly as for an
    // id that names no record.
    let (status, unreadable) = by_account(&t, &clerk, &b.cash).await;
    let (missing_status, missing) =
        by_account(&t, &clerk, "00000000-0000-0000-0000-000000000001").await;
    assert_eq!(status, StatusCode::OK, "{unreadable}");
    assert_eq!(status, missing_status);
    assert_eq!(unreadable["items"], json!([]), "{unreadable}");
    assert_eq!(unreadable["items"], missing["items"]);

    // A condition compares the stored id too: it may name the link only
    // for a reader who may follow it on every record.
    let condition = format!("record.custom.account == '{}'", &b.cash);
    let (status, body) = t
        .command(
            &clerk,
            "entity.list",
            json!({ "entity": "warehouse", "where": condition }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "entity.list",
            json!({ "entity": "warehouse", "where": condition }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(codes(&body), ["W1"], "{body}");
    t.stop().await;
}

/// A validation reads the record as its writer may read it: whether it
/// holds never tells them a field withheld from them.
#[tokio::test]
async fn a_validation_tells_no_writer_a_field_withheld_from_them() {
    let t = TestApp::start().await;
    field(
        &t,
        json!({ "resource": "item", "name": "level", "label": "Level", "kind": "number",
                "read_permission": "item:read_level", "write_permission": "item:read_level" }),
    )
    .await;
    // One rule over a built-in field, one over a withheld custom field.
    field(
        &t,
        json!({ "resource": "item", "name": "note", "label": "Note", "kind": "text",
                "validation": "record.name != 'Secret'" }),
    )
    .await;
    field(
        &t,
        json!({ "resource": "item", "name": "remark", "label": "Remark", "kind": "text",
                "validation": "record.custom.level < 5.0" }),
    )
    .await;
    let mut paths = vec![];
    for (code, name, level) in [("S", "Secret", "9"), ("P", "Plain", "1")] {
        let (status, created) = t
            .post(
                &t.admin,
                "/api/entities/item",
                json!({ "code": code, "name": name, "custom": { "level": level } }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        paths.push(format!("/api/entities/item/{}", id(&created)));
    }

    // The administrator reads everything: the rules hold on one and not
    // on the other.
    for (field, ok) in [("note", [false, true]), ("remark", [false, true])] {
        for (path, ok) in paths.iter().zip(ok) {
            let (status, body) = t
                .patch(&t.admin, path, json!({ "custom": { field: "x" } }))
                .await;
            assert_eq!(status == StatusCode::OK, ok, "{field} {path}: {body}");
        }
    }

    // A clerk who may change items but reads neither the name nor the
    // level gets one answer for both items.
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["item:read", "item:update",
                   { "deny": "item:read", "fields": ["name"] }]),
            None,
        )
        .await;
    for field in ["note", "remark"] {
        let mut answers = vec![];
        for path in &paths {
            let (status, body) = t
                .patch(&clerk, path, json!({ "custom": { field: "y" } }))
                .await;
            answers.push((status, message(&body)));
        }
        assert_eq!(answers[0], answers[1], "{field}: {answers:?}");
    }
    t.stop().await;
}

/// The index of a document type's field covers that type's rows only:
/// writing a document of another type does not pay for it. One built
/// before that is replaced.
#[tokio::test]
async fn a_document_field_index_covers_its_type_only() {
    let t = TestApp::start().await;
    let def = field(
        &t,
        json!({ "resource": "journal_entry", "name": "reference", "label": "Reference",
                "kind": "text", "indexed": true }),
    )
    .await;
    field(
        &t,
        json!({ "resource": "item", "name": "colour", "label": "Colour", "kind": "text",
                "indexed": true }),
    )
    .await;
    let built = erpcraft_kernel::custom_field::sync_indexes(&t.kernel)
        .await
        .unwrap();
    assert_eq!(built.created.len(), 2, "{built:?}");
    let index = format!("erp_cf_{}", def["id"].as_str().unwrap().replace('-', ""));
    let definition = |name: String| {
        let pool = t.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT indexdef FROM pg_indexes WHERE indexname = $1")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let on_document = definition(index.clone()).await;
    assert!(
        on_document.contains("WHERE (doc_type = 'journal_entry'::text)"),
        "{on_document}"
    );
    assert_eq!(
        t.count(
            "SELECT count(*) FROM pg_indexes WHERE tablename = 'item'
             AND indexname LIKE 'erp_cf_%' AND indexdef NOT LIKE '%WHERE%'"
        )
        .await,
        1
    );

    // An index of the whole table, as built before, is built again.
    sqlx::query(&format!("DROP INDEX {index}"))
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query(&format!(
        "CREATE INDEX {index} ON document (doc_type, ((custom->>'reference')))"
    ))
    .execute(&t.pool)
    .await
    .unwrap();
    let again = erpcraft_kernel::custom_field::sync_indexes(&t.kernel)
        .await
        .unwrap();
    assert_eq!(again.created, vec![index.clone()], "{again:?}");
    assert!(definition(index).await.contains("WHERE"));
    t.stop().await;
}

/// A build that fails is not tried again every half minute: the field
/// shows why, and the next try waits longer after each failure.
#[tokio::test]
async fn a_failing_index_backs_off_and_says_why() {
    let t = TestApp::start().await;
    let def = field(
        &t,
        json!({ "resource": "item", "name": "size", "label": "Size", "kind": "number",
                "indexed": true }),
    )
    .await;
    let field_id = def["id"].as_str().unwrap().to_owned();
    let (status, body) = item(&t, &t.admin, "W1", json!({ "size": "3" })).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    // A value no number: as another tool might have left it.
    sqlx::query(
        "UPDATE item SET custom = jsonb_set(custom, '{size}', '\"lots\"') WHERE code = 'W1'",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    let sync = || erpcraft_kernel::custom_field::sync_indexes(&t.kernel);
    let state = || {
        let pool = t.pool.clone();
        let id = field_id.clone();
        async move {
            sqlx::query_as::<_, (i32, Option<f64>)>(
                "SELECT index_failures,
                        extract(epoch FROM index_retry_at - now())::float8
                 FROM custom_field WHERE id = $1::uuid",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let indexes =
        "SELECT count(*) FROM pg_indexes WHERE tablename = 'item' AND indexname LIKE 'erp_cf_%'";

    let done = sync().await.unwrap();
    assert!(done.created.is_empty(), "{done:?}");
    // What the failed build left is gone; writes do not keep it up.
    assert_eq!(t.count(indexes).await, 0);
    let (failures, wait) = state().await;
    assert_eq!(failures, 1);
    let first = wait.unwrap();
    assert!(first > 20.0 && first <= 30.0, "{first}");

    // The field says why, to those who manage fields, without the value.
    let (_, listed) = t
        .command(&t.admin, "custom_field.list", json!({ "resource": "item" }))
        .await;
    let error = listed["items"][0]["index_error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(error.contains("does not fit"), "{listed}");
    assert!(!error.contains("lots"), "{listed}");
    assert!(listed["items"][0]["index_retry_at"].is_string(), "{listed}");
    let (reader, _) = t
        .user_with_rules("reader@example.com", json!(["item:read"]), None)
        .await;
    let (_, listed) = t
        .command(&reader, "custom_field.list", json!({ "resource": "item" }))
        .await;
    assert!(listed["items"][0]["index_error"].is_null(), "{listed}");

    // Not tried again before it is due ...
    sync().await.unwrap();
    assert_eq!(state().await.0, 1);
    // ... and when it is, it waits twice as long after failing again.
    let due = format!(
        "UPDATE custom_field SET index_retry_at = now() - interval '1 second' WHERE id = '{field_id}'"
    );
    sqlx::query(&due).execute(&t.pool).await.unwrap();
    sync().await.unwrap();
    let (failures, wait) = state().await;
    assert_eq!(failures, 2);
    let second = wait.unwrap();
    assert!(second > 50.0 && second <= 60.0, "{second}");

    // Once the values are put right, the next try builds it and the field
    // forgets the failures.
    sqlx::query("UPDATE item SET custom = jsonb_set(custom, '{size}', '\"4\"') WHERE code = 'W1'")
        .execute(&t.pool)
        .await
        .unwrap();
    sqlx::query(&due).execute(&t.pool).await.unwrap();
    let done = sync().await.unwrap();
    assert_eq!(done.created.len(), 1, "{done:?}");
    assert_eq!(state().await, (0, None));
    let (_, listed) = t
        .command(&t.admin, "custom_field.list", json!({ "resource": "item" }))
        .await;
    assert!(listed["items"][0]["index_error"].is_null(), "{listed}");
    t.stop().await;
}
