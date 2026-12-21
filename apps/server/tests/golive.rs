//! Going live: undoing an import, duplicate suggestions, a guessed
//! mapping, the opening position check, and practice companies.

use crate::common;

use axum::http::StatusCode;
use common::{Company, TestApp, dec};
use serde_json::{Value, json};

async fn ok(t: &TestApp, command: &str, input: Value) -> Value {
    let (status, body) = t.command(&t.admin, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

async fn work(t: &TestApp) {
    erpcraft_kernel::import::work(&t.kernel, None)
        .await
        .unwrap();
}

async fn get(t: &TestApp, import: &Value) -> Value {
    ok(t, "import.get", json!({ "id": import["id"] })).await
}

/// Create an import of a file and run it to the end.
async fn import(t: &TestApp, content: &str, mapping: Value, company: Option<&str>) -> Value {
    let import = ok(
        t,
        "import.create",
        json!({ "content": content, "filename": "file.csv", "mapping": mapping,
                "company_id": company }),
    )
    .await;
    ok(t, "import.run", json!({ "id": import["id"] })).await;
    work(t).await;
    get(t, &import).await
}

async fn system(t: &TestApp) {
    t.create(
        "external_system",
        json!({ "code": "old", "name": "The system before" }),
    )
    .await;
}

fn customers() -> Value {
    json!({
        "command": "entity.create",
        "key": { "system": "old", "column": "No" },
        "fields": [
            { "path": "entity", "value": "customer" },
            { "path": "data.code", "column": "No" },
            { "path": "data.name", "column": "Name" },
        ],
    })
}

fn items() -> Value {
    json!({
        "command": "entity.create",
        "key": { "system": "old", "column": "Code" },
        "fields": [
            { "path": "entity", "value": "item" },
            { "path": "data.code", "column": "Code" },
            { "path": "data.name", "column": "Name" },
        ],
    })
}

async fn undo_check(t: &TestApp, import: &Value) -> Value {
    ok(t, "import.undo_check", json!({ "id": import["id"] })).await
}

#[tokio::test]
async fn undo_is_refused_while_a_later_document_refers_to_what_it_made() {
    let t = TestApp::start().await;
    system(&t).await;
    let c = t.company("ACME", "USD").await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    let item = t
        .create("item", json!({ "code": "I1", "name": "Widget" }))
        .await;
    let done = import(
        &t,
        "No,Name\nC1,First customer\nC2,Second customer\n",
        customers(),
        None,
    )
    .await;
    assert_eq!(done["outcome"], json!({ "created": 2 }), "{done}");
    let first: String = sqlx::query_scalar("SELECT id::text FROM customer WHERE code = 'C1'")
        .fetch_one(&t.pool)
        .await
        .unwrap();

    // An order is built on the first customer.
    let order = ok(
        &t,
        "document.create",
        json!({ "doc_type": "sales_order", "company_id": c.id, "doc_date": "2026-03-15",
                "body": { "customer_id": first, "lines": [
                    { "item_id": item, "warehouse_id": warehouse, "qty": "1", "unit_price": "5" }
                ] } }),
    )
    .await;

    let check = undo_check(&t, &done).await;
    assert_eq!(check["ready"], false, "{check}");
    assert_eq!(check["blocked"], 1);
    assert_eq!(check["actions"], json!({ "delete": 1 }));
    let row = &check["rows"][0];
    assert_eq!(row["lines"], json!([2]));
    assert_eq!(row["action"], "delete");
    assert_eq!(row["blockers"][0]["kind"], "referenced", "{row}");
    assert_eq!(row["blockers"][0]["by"]["doc_type"], "sales_order");
    assert_eq!(row["blockers"][0]["by"]["id"], order["id"]);

    // Undo is refused, says what blocks, and changes nothing.
    let (status, body) = t
        .command(&t.admin, "import.undo", json!({ "id": done["id"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("line 2") && message.contains("sales_order"),
        "{message}"
    );
    assert_eq!(t.count("SELECT count(*) FROM customer").await, 2);
    assert_eq!(get(&t, &done).await["state"], "done");

    // With the order gone, nothing stands in the way.
    ok(
        &t,
        "document.delete",
        json!({ "doc_type": "sales_order", "id": order["id"] }),
    )
    .await;
    assert_eq!(undo_check(&t, &done).await["ready"], true);
    let undoing = ok(&t, "import.undo", json!({ "id": done["id"] })).await;
    assert_eq!(undoing["state"], "undoing");
    work(&t).await;
    let undone = get(&t, &done).await;
    assert_eq!(undone["state"], "undone", "{undone}");
    assert_eq!(undone["undone"], json!({ "undone": 2 }));
    assert_eq!(t.count("SELECT count(*) FROM customer").await, 0);
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM audit_log WHERE command = 'entity.delete'
               AND origin = 'import:{}'",
            done["id"].as_str().unwrap()
        ))
        .await,
        2
    );
    // An undone import runs no more; the file loads again as a new one.
    let (status, _) = t
        .command(&t.admin, "import.run", json!({ "id": done["id"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let again = import(
        &t,
        "No,Name\nC1,First customer\nC2,Second customer\n",
        customers(),
        None,
    )
    .await;
    assert_eq!(again["outcome"], json!({ "created": 2 }), "{again}");
    t.stop().await;
}

#[tokio::test]
async fn undo_restores_what_a_run_changed_and_reverses_what_it_posted() {
    let t = TestApp::start().await;
    system(&t).await;
    let c = t.company("ACME", "USD").await;
    let done = import(&t, "Code,Name\nA1,Apple\nA2,Pear\n", items(), None).await;
    assert_eq!(done["outcome"], json!({ "created": 2 }));

    // A second file renames both.
    let mut update = items();
    update["on_existing"] = json!("update");
    update["update_command"] = json!("entity.update");
    let renamed = import(
        &t,
        "Code,Name\nA1,Green apple\nA2,Red pear\n",
        update.clone(),
        None,
    )
    .await;
    assert_eq!(renamed["outcome"], json!({ "updated": 2 }), "{renamed}");
    let name = |code: &'static str| {
        let pool = t.pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT name FROM item WHERE code = $1")
                .bind(code)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(name("A1").await, "Green apple");

    // Someone renames the pear by hand: that unit stands in the way.
    let pear: String = sqlx::query_scalar("SELECT id::text FROM item WHERE code = 'A2'")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    ok(
        &t,
        "entity.update",
        json!({ "entity": "item", "id": pear, "data": { "name": "Pear by hand" } }),
    )
    .await;
    let check = undo_check(&t, &renamed).await;
    assert_eq!(check["blocked"], 1, "{check}");
    assert_eq!(check["actions"], json!({ "restore": 1 }));
    assert_eq!(check["rows"][0]["lines"], json!([3]));
    assert_eq!(check["rows"][0]["blockers"][0]["kind"], "changed");

    // A file that renames only the apple is undone: the apple's name is
    // the one from before.
    let apple_only = import(&t, "Code,Name\nA1,Golden apple\n", update, None).await;
    assert_eq!(apple_only["outcome"], json!({ "updated": 1 }));
    ok(&t, "import.undo", json!({ "id": apple_only["id"] })).await;
    work(&t).await;
    let undone = get(&t, &apple_only).await;
    assert_eq!(undone["state"], "undone", "{undone}");
    assert_eq!(name("A1").await, "Green apple");
    assert_eq!(name("A2").await, "Pear by hand");

    // An opening entry imported and posted is reversed, not deleted.
    let journal = json!({
        "command": "document.create",
        "key": { "system": "old", "column": "Entry" },
        "group_by": "Entry",
        "then": ["journal_entry.post"],
        "fields": [
            { "path": "doc_type", "value": "journal_entry" },
            { "path": "company_id", "value": c.id },
            { "path": "doc_date", "value": "2026-01-01" },
            { "path": "body.lines[].account_id", "column": "Account",
              "map": { "100": c.cash, "400": c.revenue } },
            { "path": "body.lines[].debit", "column": "Debit", "type": "decimal" },
            { "path": "body.lines[].credit", "column": "Credit", "type": "decimal" },
        ],
    });
    let posted = import(
        &t,
        "Entry,Account,Debit,Credit\nOB,100,500.00,\nOB,400,,500.00\n",
        journal,
        Some(&c.id),
    )
    .await;
    assert_eq!(posted["outcome"], json!({ "created": 1 }), "{posted}");
    let entries = t.count("SELECT count(*) FROM gl_entry").await;
    let check = undo_check(&t, &posted).await;
    assert_eq!(check["actions"], json!({ "reverse": 1 }), "{check}");
    ok(&t, "import.undo", json!({ "id": posted["id"] })).await;
    work(&t).await;
    assert_eq!(get(&t, &posted).await["state"], "undone");
    assert_eq!(
        t.count(
            "SELECT count(*) FROM document WHERE doc_type = 'journal_entry' AND status = 'reversed'"
        )
        .await,
        1
    );
    assert_eq!(t.count("SELECT count(*) FROM gl_entry").await, entries * 2);
    let tb = ok(&t, "gl.trial_balance", json!({ "company_id": c.id })).await;
    for row in tb["rows"].as_array().unwrap() {
        assert_eq!(dec(&row["balance"]), 0.0, "{row}");
    }
    t.stop().await;
}

#[tokio::test]
async fn a_check_suggests_duplicates_and_merges_nothing() {
    let t = TestApp::start().await;
    system(&t).await;
    ok(
        &t,
        "custom_field.create",
        json!({ "resource": "customer", "name": "tax_id", "label": "Tax identifier",
                "kind": "text" }),
    )
    .await;
    ok(
        &t,
        "custom_field.create",
        json!({ "resource": "customer", "name": "email", "label": "Email", "kind": "text" }),
    )
    .await;
    let existing = t
        .create(
            "customer",
            json!({ "code": "C-0042", "name": "Acme Supply Inc.",
                    "custom": { "tax_id": "DE 123 456 789", "email": "buyer@acme-supply.example" } }),
        )
        .await;
    // Accents and legal forms count for nothing in the database either.
    let accented = t
        .create(
            "customer",
            json!({ "code": "Z-1", "name": "Société Générale SA" }),
        )
        .await;
    let mut mapping = customers();
    mapping["fields"].as_array_mut().unwrap().extend([
        json!({ "path": "data.custom.tax_id", "column": "Tax" }),
        json!({ "path": "data.custom.email", "column": "Email" }),
    ]);
    let file = "No,Name,Tax,Email\n\
                N1,\"ACME SUPPLY, LTD\",,\n\
                C42,Other name,,\n\
                N3,Third,DE123456789,\n\
                N4,Fourth,,sales@acme-supply.example\n\
                N5,Beta Trading,,\n\
                N6,beta trading,,someone@gmail.com\n\
                N7,Unrelated,,x@gmail.com\n\
                N8,SOCIETE GENERALE,,\n";
    let created = ok(
        &t,
        "import.create",
        json!({ "content": file, "filename": "customers.csv", "mapping": mapping }),
    )
    .await;
    ok(&t, "import.check", json!({ "id": created["id"] })).await;
    work(&t).await;
    let checked = get(&t, &created).await;
    assert_eq!(checked["checked"], json!({ "new": 8 }), "{checked}");
    let dups = checked["duplicates"].as_array().unwrap();
    let of = |line: i64| {
        dups.iter()
            .find(|d| d["lines"] == json!([line]))
            .unwrap_or_else(|| panic!("line {line}: {checked}"))["matches"]
            .clone()
    };
    let record = |line: i64, reason: &str| {
        let matches = of(line);
        assert_eq!(matches[0]["kind"], "record", "{matches}");
        assert_eq!(matches[0]["record_id"], existing, "{matches}");
        assert_eq!(matches[0]["reasons"], json!([reason]), "{matches}");
    };
    record(2, "name");
    record(3, "code");
    record(4, "tax_id");
    record(5, "email_domain");
    let row = of(7);
    assert_eq!(row[0]["kind"], "row", "{row}");
    assert_eq!(row[0]["lines"], json!([6]));
    assert_eq!(row[0]["reasons"], json!(["name"]));
    let societe = of(9);
    assert_eq!(societe[0]["record_id"], accented, "{societe}");
    assert_eq!(societe[0]["reasons"], json!(["name"]));
    // A shared mailbox domain says nothing, and nothing else matches.
    assert!(dups.iter().all(|d| d["lines"] != json!([8])), "{checked}");
    assert_eq!(dups.len(), 6);

    // Someone who may see the import but not the customers is shown the
    // rows that match each other, and no customer.
    let (reader, _) = t
        .user_with_rules("reader@example.com", json!(["import:read"]), None)
        .await;
    let (status, seen) = t
        .command(&reader, "import.get", json!({ "id": created["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{seen}");
    let seen = seen["duplicates"].as_array().unwrap();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0]["lines"], json!([7]));
    assert_eq!(seen[0]["matches"][0]["kind"], "row");

    // Nothing was merged: the run creates every row.
    ok(&t, "import.run", json!({ "id": created["id"] })).await;
    work(&t).await;
    assert_eq!(get(&t, &created).await["outcome"], json!({ "created": 8 }));
    assert_eq!(t.count("SELECT count(*) FROM customer").await, 10);
    t.stop().await;
}

#[tokio::test]
async fn a_mapping_is_guessed_from_headers_and_saved_mappings() {
    let t = TestApp::start().await;
    let guess = ok(
        &t,
        "import.guess_mapping",
        json!({ "entity": "item", "columns": ["SKU", "Description", "Unit", "Colour"] }),
    )
    .await;
    assert_eq!(
        guess["mapping"],
        json!({ "command": "entity.create", "fields": [
            { "path": "entity", "value": "item" },
            { "path": "data.code", "column": "SKU" },
            { "path": "data.name", "column": "Description" },
            { "path": "data.uom", "column": "Unit" },
        ] }),
        "{guess}"
    );
    assert_eq!(guess["columns"][0]["how"], "synonym");
    assert!(guess["columns"][3]["path"].is_null());
    assert_eq!(guess["missing_required"], json!([]));
    // The same headers give the same guess.
    let again = ok(
        &t,
        "import.guess_mapping",
        json!({ "entity": "item", "columns": ["SKU", "Description", "Unit", "Colour"] }),
    )
    .await;
    assert_eq!(again, guess);

    // A customer file: the name after the record type, a missing code.
    let guess = ok(
        &t,
        "import.guess_mapping",
        json!({ "entity": "customer", "columns": ["Customer Name", "Remarks"] }),
    )
    .await;
    assert_eq!(guess["columns"][0]["path"], "data.name", "{guess}");
    assert_eq!(guess["missing_required"], json!(["data.code"]));

    // A saved mapping teaches a header nothing else would.
    t.create(
        "import_mapping",
        json!({ "code": "customers", "name": "Customers", "mapping": {
            "command": "entity.create",
            "fields": [
                { "path": "entity", "value": "customer" },
                { "path": "data.code", "column": "Acct" },
                { "path": "data.name", "column": "Customer Name" },
            ] } }),
    )
    .await;
    let guess = ok(
        &t,
        "import.guess_mapping",
        json!({ "entity": "customer", "columns": ["Acct", "Customer Name"] }),
    )
    .await;
    assert_eq!(guess["columns"][0]["path"], "data.code", "{guess}");
    assert_eq!(guess["columns"][0]["how"], "saved");
    assert_eq!(guess["saved"], json!(["customers"]));

    // Documents: header fields, links by name, line fields.
    let guess = ok(
        &t,
        "import.guess_mapping",
        json!({ "command": "document.create", "doc_type": "sales_order",
                "columns": ["Order Date", "Customer", "Item", "Quantity", "Price"] }),
    )
    .await;
    let paths: Vec<&str> = guess["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["path"].as_str().unwrap_or("-"))
        .collect();
    assert_eq!(
        paths,
        [
            "doc_date",
            "body.customer_id",
            "body.lines[].item_id",
            "body.lines[].qty",
            "body.lines[].unit_price"
        ],
        "{guess}"
    );
    assert_eq!(guess["columns"][1]["link"], true);
    t.stop().await;
}

/// An account of a company.
async fn account(t: &TestApp, c: &Company, code: &str, kind: &str) -> String {
    t.create(
        "account",
        json!({ "company_id": c.id, "code": code, "name": code, "account_type": kind }),
    )
    .await
}

#[tokio::test]
async fn the_opening_check_shows_what_does_not_tie() {
    let t = TestApp::start().await;
    system(&t).await;
    let c = t.company("ACME", "USD").await;
    let receivable = account(&t, &c, "1200", "asset").await;
    let opening = account(&t, &c, "3900", "equity").await;
    let cogs = account(&t, &c, "5000", "expense").await;
    t.create(
        "sales_settings",
        json!({ "company_id": c.id, "receivable_account_id": receivable,
                "revenue_account_id": c.revenue, "cogs_account_id": cogs }),
    )
    .await;
    import(&t, "No,Name\nC1,First customer\n", customers(), None).await;
    // The open invoice, against the opening account.
    let open_items = json!({
        "command": "document.create",
        "key": { "system": "old", "column": "Invoice" },
        "then": ["sales_invoice.post"],
        "fields": [
            { "path": "doc_type", "value": "sales_invoice" },
            { "path": "company_id", "value": c.id },
            { "path": "doc_date", "value": "2026-01-01" },
            { "path": "body.customer_id", "column": "Customer",
              "external": { "system": "old", "resource": "customer" } },
            { "path": "body.lines[].account_id", "value": opening },
            { "path": "body.lines[].description", "value": "Opening balance" },
            { "path": "body.lines[].qty", "value": "1" },
            { "path": "body.lines[].unit_price", "column": "Open", "type": "decimal" },
        ],
    });
    let done = import(
        &t,
        "Invoice,Customer,Open\nINV-7,C1,120.00\n",
        open_items,
        Some(&c.id),
    )
    .await;
    assert_eq!(done["outcome"], json!({ "created": 1 }), "{done}");

    // The old trial balance, as a draft, wrongly carrying receivables the
    // invoice already put on the ledger.
    let draft = |lines: Value| {
        let t = &t;
        let company = c.id.clone();
        async move {
            ok(
                t,
                "document.create",
                json!({ "doc_type": "journal_entry", "company_id": company,
                        "doc_date": "2026-01-01", "body": { "lines": lines } }),
            )
            .await
        }
    };
    let wrong = draft(json!([
        { "account_id": c.cash, "debit": "500" },
        { "account_id": receivable, "debit": "100" },
        { "account_id": opening, "credit": "600" },
    ]))
    .await;
    let check = ok(
        &t,
        "import.opening_check",
        json!({ "company_id": c.id, "as_of": "2026-01-01",
                "opening": { "doc_type": "journal_entry", "id": wrong["id"] } }),
    )
    .await;
    assert_eq!(check["ties"], false, "{check}");
    let receivables = check["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source"] == "receivables")
        .unwrap();
    assert_eq!(receivables["included"], true);
    assert_eq!(dec(&receivables["total"]), 120.0);
    let row = check["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["code"] == "1200")
        .unwrap();
    assert_eq!(dec(&row["subledger"]), 120.0, "{row}");
    assert_eq!(dec(&row["ledger"]), 120.0);
    assert_eq!(dec(&row["opening"]), 100.0);
    assert_eq!(dec(&row["difference"]), -100.0);
    assert_eq!(row["sources"], json!(["receivables"]));

    // The entry without the receivables ties.
    let right = draft(json!([
        { "account_id": c.cash, "debit": "500" },
        { "account_id": opening, "credit": "500" },
    ]))
    .await;
    let check = ok(
        &t,
        "import.opening_check",
        json!({ "company_id": c.id, "as_of": "2026-01-01",
                "opening": { "doc_type": "journal_entry", "id": right["id"] } }),
    )
    .await;
    assert_eq!(check["ties"], true, "{check}");
    assert_eq!(dec(&check["total_difference"]), 0.0);

    // Someone without the right to run imports for the company may not.
    let clerk = t
        .user_with_role("clerk@example.com", &["gl_entry:read"], &c.id)
        .await;
    let (status, _) = t
        .command(
            &clerk,
            "import.opening_check",
            json!({ "company_id": c.id, "as_of": "2026-01-01" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    t.stop().await;
}

/// The wipe's maintenance connection: the test database's own role, which
/// may pass the ledgers' guards (the wipe connects to the database the
/// server uses, whatever database the address names).
fn maintenance() {
    erpcraft_kernel::import::set_maintenance_url(
        std::env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgres://erpcraft:erpcraft@127.0.0.1:54320/erpcraft".into()),
    );
}

/// A company created as a practice company, with the accounts a journal
/// entry needs.
async fn practice_company(t: &TestApp, code: &str) -> (String, String, String) {
    let id = ok(
        t,
        "entity.create",
        json!({ "entity": "company", "data": { "code": code, "name": "Rehearsal",
                "base_currency": "USD", "practice": true } }),
    )
    .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let account = |code: &'static str, kind: &'static str| {
        let company = id.clone();
        async move {
            t.create(
                "account",
                json!({ "company_id": company, "code": code, "name": code, "account_type": kind,
                        "is_bank": code == "1000" }),
            )
            .await
        }
    };
    let cash = account("1000", "asset").await;
    let opening = account("3900", "equity").await;
    t.create(
        "fiscal_period",
        json!({ "company_id": id, "name": "2026", "start_date": "2026-01-01",
                "end_date": "2026-12-31" }),
    )
    .await;
    (id, cash, opening)
}

fn journal(company: &str, cash: &str, opening: &str) -> Value {
    json!({
        "command": "document.create",
        "key": { "system": "old", "column": "Entry" },
        "group_by": "Entry",
        "then": ["journal_entry.post"],
        "fields": [
            { "path": "doc_type", "value": "journal_entry" },
            { "path": "company_id", "value": company },
            { "path": "doc_date", "value": "2026-01-01" },
            { "path": "body.lines[].account_id", "column": "Account",
              "map": { "100": cash, "390": opening } },
            { "path": "body.lines[].debit", "column": "Debit", "type": "decimal" },
            { "path": "body.lines[].credit", "column": "Credit", "type": "decimal" },
        ],
    })
}

const BALANCES: &str = "Entry,Account,Debit,Credit\nOB,100,500.00,\nOB,390,,500.00\n";

#[tokio::test]
async fn a_practice_company_is_wiped_and_a_real_one_never_is() {
    maintenance();
    let t = TestApp::start().await;
    system(&t).await;
    let real = t.company("REAL", "USD").await;
    let real_opening = account(&t, &real, "3900", "equity").await;
    let posted = import(
        &t,
        BALANCES,
        journal(&real.id, &real.cash, &real_opening),
        Some(&real.id),
    )
    .await;
    assert_eq!(posted["outcome"], json!({ "created": 1 }), "{posted}");

    // A real company cannot be marked a practice company afterwards.
    let (status, body) = t
        .command(
            &t.admin,
            "entity.update",
            json!({ "entity": "company", "id": real.id, "data": { "practice": true } }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    // ... and is never wiped.
    let (status, body) = t
        .command(
            &t.admin,
            "import.practice_wipe",
            json!({ "company_id": real.id, "confirm": "REAL" }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let real_entries = t
        .count(&format!(
            "SELECT count(*) FROM gl_entry WHERE company_id = '{}'",
            real.id
        ))
        .await;
    let real_documents = t
        .count(&format!(
            "SELECT count(*) FROM document WHERE company_id = '{}'",
            real.id
        ))
        .await;

    // Two rehearsals, each wiped.
    for round in 0..2 {
        let (practice, cash, opening) = practice_company(&t, "PRACTICE").await;
        let loaded = import(
            &t,
            "Code,Name\nP1,Practice item\nP2,Another\n",
            items(),
            Some(&practice),
        )
        .await;
        assert_eq!(
            loaded["outcome"],
            json!({ "created": 2 }),
            "{round}: {loaded}"
        );
        let posted = import(
            &t,
            BALANCES,
            journal(&practice, &cash, &opening),
            Some(&practice),
        )
        .await;
        assert_eq!(
            posted["outcome"],
            json!({ "created": 1 }),
            "{round}: {posted}"
        );
        let check = ok(
            &t,
            "import.opening_check",
            json!({ "company_id": practice, "as_of": "2026-01-01" }),
        )
        .await;
        assert_eq!(check["ties"], true, "{check}");

        let (status, body) = t
            .command(
                &t.admin,
                "import.practice_wipe",
                json!({ "company_id": practice, "confirm": "WRONG" }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let wiped = ok(
            &t,
            "import.practice_wipe",
            json!({ "company_id": practice, "confirm": "PRACTICE" }),
        )
        .await;
        assert_eq!(wiped["deleted"]["company"], 1, "{wiped}");
        assert!(
            wiped["deleted"]["gl_entry"].as_i64().unwrap_or(0) >= 2,
            "{wiped}"
        );
        assert_eq!(wiped["shared_deleted"].as_array().unwrap().len(), 2);
        assert_eq!(
            t.count(&format!(
                "SELECT count(*) FROM company WHERE id = '{practice}'"
            ))
            .await,
            0
        );
        assert_eq!(
            t.count("SELECT count(*) FROM item WHERE code IN ('P1', 'P2')")
                .await,
            0
        );
        assert_eq!(
            t.count(&format!(
                "SELECT count(*) FROM gl_entry WHERE company_id = '{practice}'"
            ))
            .await,
            0
        );
    }

    // The real company is as it was.
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM gl_entry WHERE company_id = '{}'",
            real.id
        ))
        .await,
        real_entries
    );
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM document WHERE company_id = '{}'",
            real.id
        ))
        .await,
        real_documents
    );
    assert!(
        t.count("SELECT count(*) FROM audit_log WHERE command = 'import.practice_wipe'")
            .await
            >= 2
    );
    t.stop().await;
}

#[tokio::test]
async fn an_undo_by_someone_else_confirms_the_mapping_and_needs_to_read_what_it_made() {
    let t = TestApp::start().await;
    system(&t).await;
    let done = import(&t, "Code,Name\nU1,One\nU2,Two\n", items(), None).await;
    assert_eq!(done["outcome"], json!({ "created": 2 }));
    let (clerk, _) = t
        .user_with_rules(
            "clerk@example.com",
            json!(["import:run", "import:read"]),
            None,
        )
        .await;

    // Someone other than who ran it confirms what they undo.
    let (status, body) = t
        .command(&clerk, "import.undo", json!({ "id": done["id"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("mapping_digest"), "{body}");

    // The items are there, but the clerk cannot read them: not "gone".
    let (status, check) = t
        .command(&clerk, "import.undo_check", json!({ "id": done["id"] }))
        .await;
    assert_eq!(status, StatusCode::OK, "{check}");
    assert_eq!(check["blocked"], 2, "{check}");
    assert_eq!(
        check["rows"][0]["blockers"][0]["kind"], "refused",
        "{check}"
    );
    let (status, body) = t
        .command(
            &clerk,
            "import.undo",
            json!({ "id": done["id"], "mapping_digest": done["mapping_digest"] }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert_eq!(
        t.count("SELECT count(*) FROM item WHERE code IN ('U1', 'U2')")
            .await,
        2
    );
    t.stop().await;
}

#[tokio::test]
async fn a_wipe_follows_keys_of_several_columns_and_keeps_what_others_link_to() {
    maintenance();
    let t = TestApp::start().await;
    system(&t).await;
    let real = t.company("REAL", "USD").await;
    for sql in [
        "CREATE TABLE wipe_head (company_id uuid NOT NULL REFERENCES company (id),
             code text NOT NULL, PRIMARY KEY (company_id, code))",
        // Reached only through the key of two columns.
        "CREATE TABLE wipe_line (id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
             company_id uuid NOT NULL, code text NOT NULL,
             FOREIGN KEY (company_id, code) REFERENCES wipe_head)",
        // No primary key: deleted where the key matches.
        "CREATE TABLE wipe_note (head_company uuid, head_code text, note text,
             FOREIGN KEY (head_company, head_code) REFERENCES wipe_head ON DELETE CASCADE)",
        // A key that empties itself, from rows of any company.
        "CREATE TABLE wipe_pointer (id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
             company_id uuid NOT NULL REFERENCES company (id), head_company uuid, head_code text,
             FOREIGN KEY (head_company, head_code) REFERENCES wipe_head ON DELETE SET NULL)",
    ] {
        sqlx::query(sql).execute(&t.pool).await.unwrap();
    }
    let (practice, _, _) = practice_company(&t, "PRACTICE").await;
    let loaded = import(
        &t,
        "Code,Name\nP1,Practice item\n",
        items(),
        Some(&practice),
    )
    .await;
    assert_eq!(loaded["outcome"], json!({ "created": 1 }), "{loaded}");
    let run = |sql: String| {
        let pool = t.pool.clone();
        async move { sqlx::query(&sql).execute(&pool).await.unwrap() }
    };
    run(format!(
        "INSERT INTO wipe_head VALUES ('{practice}', 'H1'), ('{}', 'H1')",
        real.id
    ))
    .await;
    run(format!(
        "INSERT INTO wipe_line (company_id, code) VALUES ('{practice}', 'H1'), ('{practice}', 'H1'),
             ('{}', 'H1')",
        real.id
    ))
    .await;
    run(format!(
        "INSERT INTO wipe_note VALUES ('{practice}', 'H1', 'one'), ('{}', 'H1', 'kept')",
        real.id
    ))
    .await;
    run(format!(
        "INSERT INTO wipe_pointer (company_id, head_company, head_code)
         VALUES ('{}', '{practice}', 'H1')",
        real.id
    ))
    .await;

    // Another company's row would be emptied: refused, nothing wiped.
    let (status, body) = t
        .command(
            &t.admin,
            "import.practice_wipe",
            json!({ "company_id": practice, "confirm": "PRACTICE" }),
        )
        .await;
    assert_ne!(status, StatusCode::OK, "{body}");
    assert!(body.to_string().contains("wipe_pointer"), "{body}");
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM wipe_line WHERE company_id = '{practice}'"
        ))
        .await,
        2
    );

    // The pointer is the practice company's own; and a field of a real
    // company's account links to the item the practice import made.
    run(format!("UPDATE wipe_pointer SET company_id = '{practice}'")).await;
    ok(
        &t,
        "custom_field.create",
        json!({ "resource": "account", "name": "linked_item", "label": "Linked item",
                "kind": "link", "settings": { "target": "item" } }),
    )
    .await;
    run(format!(
        "UPDATE account SET custom = jsonb_build_object('linked_item',
             (SELECT id::text FROM item WHERE code = 'P1'))
         WHERE id = '{}'",
        real.cash
    ))
    .await;

    let wiped = ok(
        &t,
        "import.practice_wipe",
        json!({ "company_id": practice, "confirm": "PRACTICE" }),
    )
    .await;
    assert_eq!(wiped["deleted"]["wipe_head"], 1, "{wiped}");
    assert_eq!(wiped["deleted"]["wipe_line"], 2, "{wiped}");
    assert_eq!(wiped["deleted"]["wipe_note"], 1, "{wiped}");
    assert_eq!(wiped["deleted"]["wipe_pointer"], 1, "{wiped}");
    assert_eq!(wiped["shared_deleted"], json!([]), "{wiped}");
    let kept = &wiped["shared_kept"][0];
    assert_eq!(kept["resource"], "item", "{wiped}");
    assert!(
        kept["kept_because"]
            .as_str()
            .unwrap()
            .contains("linked_item"),
        "{wiped}"
    );
    assert_eq!(
        t.count("SELECT count(*) FROM item WHERE code = 'P1'").await,
        1
    );
    // The other company's rows are as they were.
    for table in ["wipe_head", "wipe_line", "wipe_note"] {
        assert_eq!(
            t.count(&format!(
                "SELECT count(*) FROM {table} WHERE {} = '{practice}'",
                if table == "wipe_note" {
                    "head_company"
                } else {
                    "company_id"
                }
            ))
            .await,
            0,
            "{table}"
        );
    }
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM wipe_line WHERE company_id = '{}'",
            real.id
        ))
        .await,
        1
    );
    assert_eq!(
        t.count("SELECT count(*) FROM wipe_note WHERE note = 'kept'")
            .await,
        1
    );
    t.stop().await;
}
