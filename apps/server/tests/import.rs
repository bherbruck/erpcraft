//! Imports: a file of rows turned into commands, checked first without
//! changing anything, then run in the background as the person who
//! started it, idempotent through external keys, with failed rows in a
//! queue and an error file to correct.

use crate::common;

use axum::http::StatusCode;
use base64::Engine as _;
use common::{TestApp, dec};
use serde_json::{Value, json};

async fn ok(t: &TestApp, token: &str, command: &str, input: Value) -> Value {
    let (status, body) = t.command(token, command, input).await;
    assert_eq!(status, StatusCode::OK, "{command}: {body}");
    body
}

/// Do the work the background job would.
async fn work(t: &TestApp) {
    erpcraft_kernel::import::work(&t.kernel, None)
        .await
        .unwrap();
}

async fn get(t: &TestApp, token: &str, import: &Value) -> Value {
    ok(t, token, "import.get", json!({ "id": import["id"] })).await
}

async fn run(t: &TestApp, token: &str, import: &Value) -> Value {
    ok(t, token, "import.run", json!({ "id": import["id"] })).await;
    work(t).await;
    get(t, token, import).await
}

async fn system(t: &TestApp) {
    t.create(
        "external_system",
        json!({ "code": "old", "name": "The system before" }),
    )
    .await;
}

fn item_mapping() -> Value {
    json!({
        "command": "entity.create",
        "key": { "system": "old", "column": "Code" },
        "fields": [
            { "path": "entity", "value": "item" },
            { "path": "data.code", "column": "Code" },
            { "path": "data.name", "column": "Name", "required": true },
        ],
    })
}

const ITEMS: &str = "Code,Name\nA1,Apple\n A2 ,Pear\nA3,Plum\n";

async fn items(t: &TestApp) -> i64 {
    t.count("SELECT count(*) FROM item").await
}

#[tokio::test]
async fn a_csv_of_items_is_imported_and_a_second_run_changes_nothing() {
    let t = TestApp::start().await;
    system(&t).await;
    let before = items(&t).await;

    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping(),
                "save_as": { "code": "items", "name": "Items from the system before" } }),
    )
    .await;
    assert_eq!(import["state"], "ready");
    assert_eq!(import["rows"], 3);
    assert_eq!(import["units"], 3);
    assert_eq!(import["columns"], json!(["Code", "Name"]));
    assert_eq!(
        import["sample"]["input"],
        json!({ "entity": "item", "data": { "code": "A1", "name": "Apple" },
                "$external_key": { "system": "old", "id": "A1" } })
    );

    // The check changes nothing.
    ok(&t, &t.admin, "import.check", json!({ "id": import["id"] })).await;
    work(&t).await;
    let checked = get(&t, &t.admin, &import).await;
    assert_eq!(checked["state"], "checked");
    assert_eq!(checked["checked"], json!({ "new": 3 }));
    assert_eq!(items(&t).await, before);

    let done = run(&t, &t.admin, &import).await;
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["outcome"], json!({ "created": 3 }));
    assert_eq!(items(&t).await, before + 3);
    let pear: String = sqlx::query_scalar("SELECT name FROM item WHERE code = 'A2'")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(pear, "Pear");
    // Audited as the import's.
    assert_eq!(
        t.count(&format!(
            "SELECT count(*) FROM audit_log WHERE command = 'entity.create'
               AND origin = 'import:{}'",
            import["id"].as_str().unwrap()
        ))
        .await,
        3
    );

    // The same file again, through the saved mapping: nothing new.
    let again = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": ITEMS, "filename": "items.csv", "mapping_code": "items" }),
    )
    .await;
    assert_eq!(again["payload_id"], import["payload_id"], "one payload");
    let again = run(&t, &t.admin, &again).await;
    assert_eq!(again["outcome"], json!({ "existing": 3 }));
    assert_eq!(items(&t).await, before + 3);
    // And running the first import once more is the same.
    let rerun = run(&t, &t.admin, &import).await;
    assert_eq!(rerun["outcome"], json!({ "existing": 3 }));

    // With on_existing update, the names change and nothing is created.
    let mut mapping = item_mapping();
    mapping["on_existing"] = json!("update");
    mapping["update_command"] = json!("entity.update");
    let renamed = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": "Code;Name\nA1;Green apple\n", "filename": "items.csv",
                "mapping": mapping }),
    )
    .await;
    ok(&t, &t.admin, "import.check", json!({ "id": renamed["id"] })).await;
    work(&t).await;
    assert_eq!(
        get(&t, &t.admin, &renamed).await["checked"],
        json!({ "update": 1 })
    );
    let renamed = run(&t, &t.admin, &renamed).await;
    assert_eq!(renamed["outcome"], json!({ "updated": 1 }), "{renamed}");
    let apple: String = sqlx::query_scalar("SELECT name FROM item WHERE code = 'A1'")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(apple, "Green apple");
    assert_eq!(items(&t).await, before + 3);
    t.stop().await;
}

#[tokio::test]
async fn sales_orders_are_grouped_by_number_and_link_by_external_keys() {
    let t = TestApp::start().await;
    system(&t).await;
    let c = t.company("ACME", "USD").await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    // Items and customers first, keyed as the old system knows them.
    let done = run(
        &t,
        &t.admin,
        &ok(
            &t,
            &t.admin,
            "import.create",
            json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping() }),
        )
        .await,
    )
    .await;
    assert_eq!(done["outcome"], json!({ "created": 3 }));
    let customers = json!({
        "command": "entity.create",
        "key": { "system": "old", "column": "No" },
        "fields": [
            { "path": "entity", "value": "customer" },
            { "path": "data.code", "column": "No" },
            { "path": "data.name", "column": "Name" },
        ],
    });
    let jsonl = "{\"No\": \"C1\", \"Name\": \"First customer\"}\n\
                 {\"No\": \"C2\", \"Name\": \"Second customer\"}\n";
    let done = run(
        &t,
        &t.admin,
        &ok(
            &t,
            &t.admin,
            "import.create",
            json!({ "content": jsonl, "format": "jsonl", "mapping": customers }),
        )
        .await,
    )
    .await;
    assert_eq!(done["outcome"], json!({ "created": 2 }));

    // Two orders of the three rows, and a third whose customer the old
    // system knows but this one does not yet.
    let orders = "Order;Date;Customer;Item;Qty;Price\n\
                  SO-1;15.03.2026;C1;A1;2;1,50\n\
                  SO-2;16.03.2026;C2;A3;1;4,00\n\
                  SO-1;15.03.2026;C1;A2;3;2,25\n\
                  SO-3;17.03.2026;C9;A1;1;1,50\n";
    let mapping = json!({
        "command": "document.create",
        "key": { "system": "old", "column": "Order" },
        "group_by": "Order",
        "fields": [
            { "path": "doc_type", "value": "sales_order" },
            { "path": "company_id", "value": c.id },
            { "path": "doc_date", "column": "Date", "type": "date", "date_format": "%d.%m.%Y" },
            { "path": "body.customer_id", "column": "Customer",
              "external": { "system": "old", "resource": "customer" } },
            { "path": "body.lines[].item_id", "column": "Item",
              "external": { "system": "old", "resource": "item" } },
            { "path": "body.lines[].warehouse_id", "value": warehouse },
            { "path": "body.lines[].qty", "column": "Qty", "type": "decimal" },
            { "path": "body.lines[].unit_price", "column": "Price", "type": "decimal",
              "decimal_comma": true },
        ],
    });
    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": orders, "filename": "orders.csv", "mapping": mapping,
                "company_id": c.id }),
    )
    .await;
    assert_eq!(import["rows"], 4);
    assert_eq!(import["units"], 3);
    let done = run(&t, &t.admin, &import).await;
    assert_eq!(
        done["outcome"],
        json!({ "created": 2, "failed": 1 }),
        "{done}"
    );
    let error = &done["errors"][0];
    assert_eq!(error["lines"], json!([5]));
    assert_eq!(error["errors"][0]["line"], 5);
    assert_eq!(error["errors"][0]["column"], "Customer");
    assert!(
        error["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("no customer with key old/C9"),
        "{error}"
    );

    let order = ok(
        &t,
        &t.admin,
        "external_key.lookup",
        json!({ "system": "old", "resource": "sales_order", "external_ids": ["SO-1"] }),
    )
    .await;
    let order = ok(
        &t,
        &t.admin,
        "document.get",
        json!({ "doc_type": "sales_order", "id": order["items"][0]["record_id"] }),
    )
    .await;
    assert_eq!(order["doc_date"], "2026-03-15");
    let lines = order["body"]["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(dec(&lines[1]["qty"]), 3.0);
    assert_eq!(dec(&lines[1]["unit_price"]), 2.25);

    // The failed order waits in the queue; once its customer exists, the
    // failed rows run again, and only they.
    assert_eq!(
        t.count("SELECT count(*) FROM queue_item WHERE queue = 'kernel.import' AND state = 'open'")
            .await,
        1
    );
    ok(
        &t,
        &t.admin,
        "entity.create",
        json!({ "entity": "customer", "data": { "code": "C9", "name": "Late customer" },
                "$external_key": { "system": "old", "id": "C9" } }),
    )
    .await;
    ok(
        &t,
        &t.admin,
        "import.run",
        json!({ "id": import["id"], "failed_only": true }),
    )
    .await;
    work(&t).await;
    let retried = get(&t, &t.admin, &import).await;
    assert_eq!(retried["outcome"], json!({ "created": 3 }), "{retried}");
    assert_eq!(
        t.count("SELECT count(*) FROM queue_item WHERE queue = 'kernel.import' AND state = 'open'")
            .await,
        0
    );
    assert_eq!(
        t.count("SELECT count(*) FROM document WHERE doc_type = 'sales_order'")
            .await,
        3
    );
    t.stop().await;
}

#[tokio::test]
async fn a_check_reports_each_failed_row_and_the_error_file_holds_them() {
    let t = TestApp::start().await;
    system(&t).await;
    let before = items(&t).await;
    let mut mapping = item_mapping();
    mapping["fields"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "path": "data.uom", "column": "Unit", "map": { "EA": "ea" } }));
    // Line 3 has no name, line 4 a unit the map does not know.
    let file = "Code,Name,Unit\nB1,Bolt,EA\nB2,,EA\nB3,Nut,BOX\n";
    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": file, "filename": "parts.csv", "mapping": mapping }),
    )
    .await;
    ok(&t, &t.admin, "import.check", json!({ "id": import["id"] })).await;
    work(&t).await;
    let checked = get(&t, &t.admin, &import).await;
    assert_eq!(checked["checked"]["failed"], 2, "{checked}");
    let errors = checked["errors"].as_array().unwrap();
    assert_eq!(errors[0]["errors"][0]["line"], 3);
    assert_eq!(errors[0]["errors"][0]["column"], "Name");
    assert_eq!(errors[0]["errors"][0]["field"], "data.name");
    assert_eq!(errors[1]["errors"][0]["line"], 4);
    assert_eq!(errors[1]["errors"][0]["column"], "Unit");
    assert!(
        errors[1]["errors"][0]["message"]
            .as_str()
            .unwrap()
            .contains("'BOX'"),
        "{errors:?}"
    );
    assert_eq!(items(&t).await, before, "a check changes nothing");

    let file = ok(
        &t,
        &t.admin,
        "import.error_file",
        json!({ "id": import["id"] }),
    )
    .await;
    assert_eq!(file["filename"], "parts-errors.csv");
    assert_eq!(file["rows"], 2);
    let content = file["content"].as_str().unwrap();
    let lines: Vec<&str> = content.lines().collect();
    assert_eq!(lines[0], "Code,Name,Unit,error");
    assert!(lines[1].starts_with("B2,,EA,\"Name: is empty"), "{content}");
    assert!(
        lines[2].starts_with("B3,Nut,BOX,\"Unit: has the value 'BOX'"),
        "{content}"
    );

    // The run creates the good row and leaves the others in the queue.
    let done = run(&t, &t.admin, &import).await;
    assert_eq!(done["outcome"], json!({ "created": 1, "failed": 2 }));
    assert_eq!(items(&t).await, before + 1);
    let run_file = ok(
        &t,
        &t.admin,
        "import.error_file",
        json!({ "id": import["id"], "phase": "run" }),
    )
    .await;
    assert_eq!(run_file["rows"], 2);
    t.stop().await;
}

#[tokio::test]
async fn a_cancelled_import_runs_no_further_rows() {
    let t = TestApp::start().await;
    system(&t).await;
    let before = items(&t).await;
    let mut file = String::from("Code,Name\n");
    for n in 0..6 {
        file.push_str(&format!("C{n},Thing {n}\n"));
    }
    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": file, "filename": "things.csv", "mapping": item_mapping() }),
    )
    .await;
    ok(&t, &t.admin, "import.run", json!({ "id": import["id"] })).await;
    // Two rows, then a pause: the next pass resumes where it stopped.
    assert_eq!(
        erpcraft_kernel::import::work(&t.kernel, Some(2))
            .await
            .unwrap(),
        2
    );
    let paused = ok(&t, &t.admin, "import.stop", json!({ "id": import["id"] })).await;
    assert_eq!(paused["state"], "paused");
    assert_eq!(paused["done"], 2);
    work(&t).await;
    assert_eq!(items(&t).await, before + 2, "a paused import waits");
    ok(&t, &t.admin, "import.run", json!({ "id": import["id"] })).await;
    assert_eq!(
        erpcraft_kernel::import::work(&t.kernel, Some(1))
            .await
            .unwrap(),
        1
    );
    let cancelled = ok(
        &t,
        &t.admin,
        "import.stop",
        json!({ "id": import["id"], "cancel": true }),
    )
    .await;
    assert_eq!(cancelled["state"], "cancelled");
    work(&t).await;
    assert_eq!(items(&t).await, before + 3);
    let (status, body) = t
        .command(&t.admin, "import.run", json!({ "id": import["id"] }))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    t.stop().await;
}

#[tokio::test]
async fn opening_stock_comes_in_at_its_cost_against_an_opening_account() {
    let t = TestApp::start().await;
    system(&t).await;
    let c = t.company("ACME", "USD").await;
    let account = |code: &'static str, kind: &'static str| {
        let company = c.id.clone();
        let t = &t;
        async move {
            t.create(
                "account",
                json!({ "company_id": company, "code": code, "name": code, "account_type": kind }),
            )
            .await
        }
    };
    let inventory = account("1300", "asset").await;
    let opening = account("3900", "equity").await;
    t.inventory_rule(&c.id, &inventory).await;
    let warehouse = t
        .create(
            "warehouse",
            json!({ "company_id": c.id, "code": "MAIN", "name": "Main" }),
        )
        .await;
    run(
        &t,
        &t.admin,
        &ok(
            &t,
            &t.admin,
            "import.create",
            json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping() }),
        )
        .await,
    )
    .await;

    // Stock on hand with its cost, as an XLSX workbook: one adjustment,
    // posted against the opening balance account.
    let rows = [("A1", 10.0, 2.5), ("A2", 4.0, 7.25)];
    let xlsx = workbook(&rows);
    let mapping = json!({
        "command": "document.create",
        "key": { "system": "old", "column": "Batch" },
        "group_by": "Batch",
        "then": ["stock_adjustment.post"],
        "fields": [
            { "path": "doc_type", "value": "stock_adjustment" },
            { "path": "company_id", "value": c.id },
            { "path": "doc_date", "value": "2026-01-01" },
            { "path": "memo", "value": "Opening stock" },
            { "path": "body.offset_account_id", "value": opening },
            { "path": "body.lines[].item_id", "column": "Item",
              "external": { "system": "old", "resource": "item" } },
            { "path": "body.lines[].warehouse_id", "value": warehouse },
            { "path": "body.lines[].qty", "column": "Qty", "type": "decimal" },
            { "path": "body.lines[].unit_cost", "column": "Cost", "type": "decimal" },
        ],
    });
    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content_base64": base64::engine::general_purpose::STANDARD.encode(&xlsx),
                "filename": "stock.xlsx", "mapping": mapping, "company_id": c.id }),
    )
    .await;
    assert_eq!(import["format"], "xlsx");
    assert_eq!(import["rows"], 2);
    assert_eq!(import["units"], 1);
    let done = run(&t, &t.admin, &import).await;
    assert_eq!(done["outcome"], json!({ "created": 1 }), "{done}");

    // 10 x 2.50 + 4 x 7.25 = 54.00, in stock and on both sides of the GL.
    let (status, tb) = t
        .command(&t.admin, "gl.trial_balance", json!({ "company_id": c.id }))
        .await;
    assert_eq!(status, StatusCode::OK, "{tb}");
    assert_eq!(tb["total_debit"], tb["total_credit"]);
    let balance = |code: &str| {
        tb["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == code)
            .map_or(0.0, |r| dec(&r["balance"]))
    };
    assert_eq!(balance("1300"), 54.0);
    assert_eq!(balance("3900"), -54.0);
    let on_hand = ok(&t, &t.admin, "stock.on_hand", json!({ "company_id": c.id })).await;
    assert_eq!(dec(&on_hand["total_value"]), 54.0);

    // Again: the adjustment exists and is posted, so nothing happens.
    let again = run(&t, &t.admin, &import).await;
    assert_eq!(again["outcome"], json!({ "existing": 1 }), "{again}");
    let on_hand = ok(&t, &t.admin, "stock.on_hand", json!({ "company_id": c.id })).await;
    assert_eq!(dec(&on_hand["total_value"]), 54.0);

    // An open receivable: an invoice of one line on the opening account.
    let receivable = account("1200", "asset").await;
    let cogs = account("5000", "expense").await;
    t.create(
        "sales_settings",
        json!({ "company_id": c.id, "receivable_account_id": receivable,
                "revenue_account_id": c.revenue, "cogs_account_id": cogs }),
    )
    .await;
    ok(
        &t,
        &t.admin,
        "entity.create",
        json!({ "entity": "customer", "data": { "code": "C1", "name": "First customer" },
                "$external_key": { "system": "old", "id": "C1" } }),
    )
    .await;
    let open_items = json!({
        "command": "document.create",
        "key": { "system": "old", "column": "Invoice" },
        "then": ["sales_invoice.post"],
        "fields": [
            { "path": "doc_type", "value": "sales_invoice" },
            { "path": "company_id", "value": c.id },
            { "path": "doc_date", "value": "2026-01-01" },
            { "path": "memo", "column": "Invoice" },
            { "path": "body.customer_id", "column": "Customer",
              "external": { "system": "old", "resource": "customer" } },
            { "path": "body.lines[].account_id", "value": opening },
            { "path": "body.lines[].description", "value": "Opening balance" },
            { "path": "body.lines[].qty", "value": "1" },
            { "path": "body.lines[].unit_price", "column": "Open", "type": "decimal" },
        ],
    });
    let done = run(
        &t,
        &t.admin,
        &ok(
            &t,
            &t.admin,
            "import.create",
            json!({ "content": "Invoice,Customer,Open\nINV-7,C1,120.00\n",
                    "filename": "open-items.csv", "mapping": open_items }),
        )
        .await,
    )
    .await;
    assert_eq!(done["outcome"], json!({ "created": 1 }), "{done}");

    // The general ledger's own balances, old account codes mapped to ids.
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
              "map": { "100": c.cash, "390": opening } },
            { "path": "body.lines[].debit", "column": "Debit", "type": "decimal" },
            { "path": "body.lines[].credit", "column": "Credit", "type": "decimal" },
        ],
    });
    let done = run(
        &t,
        &t.admin,
        &ok(
            &t,
            &t.admin,
            "import.create",
            json!({ "content": "Entry,Account,Debit,Credit\nOB,100,500.00,\nOB,390,,500.00\n",
                    "filename": "balances.csv", "mapping": journal }),
        )
        .await,
    )
    .await;
    assert_eq!(done["outcome"], json!({ "created": 1 }), "{done}");
    let (_, tb) = t
        .command(&t.admin, "gl.trial_balance", json!({ "company_id": c.id }))
        .await;
    assert_eq!(tb["total_debit"], tb["total_credit"]);
    let balance = |code: &str| {
        tb["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["code"] == code)
            .map_or(0.0, |r| dec(&r["balance"]))
    };
    assert_eq!(balance("1200"), 120.0);
    assert_eq!(balance("1000"), 500.0);
    assert_eq!(balance("3900"), -674.0);
    t.stop().await;
}

/// A workbook with a sheet of Batch, Item, Qty, Cost.
fn workbook(rows: &[(&str, f64, f64)]) -> Vec<u8> {
    let mut sheet = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><sheetData>\
         <row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>Batch</t></is></c>\
         <c r=\"B1\" t=\"inlineStr\"><is><t>Item</t></is></c>\
         <c r=\"C1\" t=\"inlineStr\"><is><t>Qty</t></is></c>\
         <c r=\"D1\" t=\"inlineStr\"><is><t>Cost</t></is></c></row>",
    );
    for (i, (item, qty, cost)) in rows.iter().enumerate() {
        let r = i + 2;
        sheet.push_str(&format!(
            "<row r=\"{r}\"><c r=\"A{r}\" t=\"inlineStr\"><is><t>OPEN</t></is></c>\
             <c r=\"B{r}\" t=\"inlineStr\"><is><t>{item}</t></is></c>\
             <c r=\"C{r}\"><v>{qty}</v></c><c r=\"D{r}\"><v>{cost}</v></c></row>"
        ));
    }
    sheet.push_str("</sheetData></worksheet>");
    let files = [
        (
            "[Content_Types].xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
             <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
             <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
             <Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
             <Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
             </Types>"
                .to_owned(),
        ),
        (
            "_rels/.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
             <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
             </Relationships>"
                .to_owned(),
        ),
        (
            "xl/workbook.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
             xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
             <sheets><sheet name=\"Stock\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>"
                .to_owned(),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
             <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
             </Relationships>"
                .to_owned(),
        ),
        ("xl/worksheets/sheet1.xml", sheet),
    ];
    stored_zip(&files)
}

/// A zip archive of these files, stored without compression.
fn stored_zip(files: &[(&str, String)]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    let mut out = vec![];
    let mut central = vec![];
    for (name, content) in files {
        let data = content.as_bytes();
        let crc = crc32(data);
        let offset = out.len() as u32;
        let header = |sig: u32, central: bool| {
            let mut h = vec![];
            h.extend(sig.to_le_bytes());
            if central {
                h.extend(20u16.to_le_bytes());
            }
            h.extend(20u16.to_le_bytes()); // version needed
            h.extend(0u16.to_le_bytes()); // flags
            h.extend(0u16.to_le_bytes()); // stored
            h.extend(0u32.to_le_bytes()); // time and date
            h.extend(crc.to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend((data.len() as u32).to_le_bytes());
            h.extend((name.len() as u16).to_le_bytes());
            h.extend(0u16.to_le_bytes()); // extra
            if central {
                h.extend(0u16.to_le_bytes()); // comment
                h.extend(0u16.to_le_bytes()); // disk
                h.extend(0u16.to_le_bytes()); // internal attributes
                h.extend(0u32.to_le_bytes()); // external attributes
                h.extend(offset.to_le_bytes());
            }
            h.extend(name.as_bytes());
            h
        };
        out.extend(header(0x0403_4b50, false));
        out.extend(data);
        central.extend(header(0x0201_4b50, true));
    }
    let start = out.len() as u32;
    out.extend(&central);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((files.len() as u16).to_le_bytes());
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

#[tokio::test]
async fn an_import_does_only_what_its_person_may() {
    let t = TestApp::start().await;
    system(&t).await;
    let c = t.company("ACME", "USD").await;
    let before = items(&t).await;
    // May import, may not create items.
    let clerk = t
        .user_with_role("clerk@example.com", &["import:run"], &c.id)
        .await;
    let import = ok(
        &t,
        &clerk,
        "import.create",
        json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping(),
                "company_id": c.id }),
    )
    .await;
    let done = run(&t, &clerk, &import).await;
    assert_eq!(done["outcome"], json!({ "failed": 3 }), "{done}");
    assert_eq!(done["errors"][0]["errors"][0]["code"], "forbidden");
    assert_eq!(items(&t).await, before);

    // Nobody else's import is theirs to see.
    let theirs = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping() }),
    )
    .await;
    let (status, _) = t
        .command(&clerk, "import.get", json!({ "id": theirs["id"] }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = t
        .command(&clerk, "import.run", json!({ "id": theirs["id"] }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Without import:run, nothing at all.
    let reader = t
        .user_with_role("reader@example.com", &["item:read"], &c.id)
        .await;
    let (status, _) = t
        .command(
            &reader,
            "import.create",
            json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping() }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // The admin who runs the clerk's import runs it with the admin's
    // rights: whoever starts a run is who it runs as. So they say which
    // mapping they saw: without its digest, or with another, it does not
    // start.
    let (status, body) = t
        .command(&t.admin, "import.run", json!({ "id": import["id"] }))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "mapping_digest", "{body}");
    let (status, body) = t
        .command(
            &t.admin,
            "import.check",
            json!({ "id": import["id"], "mapping_digest": "0".repeat(64) }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let seen = get(&t, &t.admin, &import).await;
    assert_eq!(seen["then"], json!([]));
    ok(
        &t,
        &t.admin,
        "import.run",
        json!({ "id": import["id"], "mapping_digest": seen["mapping_digest"] }),
    )
    .await;
    work(&t).await;
    let done = get(&t, &t.admin, &import).await;
    assert_eq!(done["outcome"], json!({ "created": 3 }), "{done}");
    assert_eq!(items(&t).await, before + 3);
    t.stop().await;
}

#[tokio::test]
async fn a_mapping_that_names_a_missing_column_is_refused() {
    let t = TestApp::start().await;
    let mut mapping = item_mapping();
    mapping["fields"][1]["column"] = json!("Number");
    let (status, body) = t
        .command(
            &t.admin,
            "import.create",
            json!({ "content": ITEMS, "filename": "items.csv", "mapping": mapping }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("'Number'"),
        "{body}"
    );
    // A saved mapping is checked when written.
    let (status, body) = t
        .command(
            &t.admin,
            "entity.create",
            json!({ "entity": "import_mapping", "data": { "code": "bad", "name": "Bad",
                    "mapping": { "command": "no.such", "fields": [] } } }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    t.stop().await;
}

// ------------------------------------------------- hardening regressions

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use erpcraft_kernel::payload::PayloadChannel;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, Module, Result, async_trait, command,
};

/// While set, `relay.finish` fails.
static FINISH_FAILS: AtomicBool = AtomicBool::new(true);
/// How many times `relay.finish` succeeded.
static FINISHED: AtomicUsize = AtomicUsize::new(0);

/// A module with a step to run after a record is made, which fails until
/// its cause is put right, and a channel of files of its own.
struct Relay;

impl Module for Relay {
    fn name(&self) -> &'static str {
        "relay"
    }

    fn payload_channels(&self) -> Vec<PayloadChannel> {
        vec![PayloadChannel::new(
            "relay.files",
            "Files",
            "relay_files:read",
        )]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(Finish)]
    }
}

use std::sync::Arc;

struct Finish;

#[async_trait]
impl Command for Finish {
    /// `{"id": ...}`.
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("relay.finish", "Finish a record after it is made.")
    }

    async fn run(&self, _ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        if FINISH_FAILS.load(Ordering::SeqCst) {
            return Err(erpcraft_kernel::Error::state("not ready to finish"));
        }
        FINISHED.fetch_add(1, Ordering::SeqCst);
        Ok(json!({ "id": input["id"] }))
    }
}

async fn start_with_relay() -> TestApp {
    TestApp::start_with(|b| b.module(Relay)).await
}

#[tokio::test]
async fn rows_run_again_after_a_failed_then_make_nothing_twice() {
    let t = start_with_relay().await;
    let before = items(&t).await;
    // No key: only the import's own bookkeeping keeps a record from being
    // made twice.
    let mapping = json!({
        "command": "entity.create",
        "then": ["relay.finish"],
        "fields": [
            { "path": "entity", "value": "item" },
            { "path": "data.code", "column": "Code" },
            { "path": "data.name", "column": "Name" },
        ],
    });
    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": "Code,Name\nR1,One\nR2,Two\n", "filename": "relay.csv",
                "mapping": mapping }),
    )
    .await;
    assert_eq!(import["then"], json!(["relay.finish"]));
    let checked = ok(&t, &t.admin, "import.check", json!({ "id": import["id"] })).await;
    assert_eq!(
        checked["then"],
        json!(["relay.finish"]),
        "a check lists its then commands"
    );
    work(&t).await;

    let done = run(&t, &t.admin, &import).await;
    assert_eq!(done["outcome"], json!({ "failed": 2 }), "{done}");
    assert!(
        done["errors"][0]["errors"][0]["message"]
            .as_str()
            .unwrap()
            .starts_with("relay.finish:"),
        "{done}"
    );
    assert_eq!(items(&t).await, before + 2, "the records were made");

    // The cause is put right: the failed rows run their then command, and
    // make nothing again.
    FINISH_FAILS.store(false, Ordering::SeqCst);
    ok(
        &t,
        &t.admin,
        "import.run",
        json!({ "id": import["id"], "failed_only": true }),
    )
    .await;
    work(&t).await;
    let retried = get(&t, &t.admin, &import).await;
    assert_eq!(retried["outcome"], json!({ "created": 2 }), "{retried}");
    assert_eq!(items(&t).await, before + 2, "nothing made twice");
    assert_eq!(FINISHED.load(Ordering::SeqCst), 2);

    // A whole run again replays what was made, and finishes nothing twice.
    let again = run(&t, &t.admin, &import).await;
    assert_eq!(again["outcome"], json!({ "existing": 2 }), "{again}");
    assert_eq!(items(&t).await, before + 2);
    assert_eq!(FINISHED.load(Ordering::SeqCst), 2);
    t.stop().await;
}

#[tokio::test]
async fn a_file_from_a_module_channel_shows_only_to_who_may_read_it() {
    let t = start_with_relay().await;
    system(&t).await;
    let c = t.company("ACME", "USD").await;
    let stored = ok(
        &t,
        &t.admin,
        "payload.store",
        json!({ "channel": "relay.files", "company_id": c.id, "content": "Code,Name\n=1+2,\n",
                "filename": "partner.csv", "media_type": "text/csv" }),
    )
    .await;
    let import = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "payload_id": stored["id"], "company_id": c.id, "mapping": item_mapping() }),
    )
    .await;
    ok(&t, &t.admin, "import.check", json!({ "id": import["id"] })).await;
    work(&t).await;

    // Imports of the company, but not the channel's files.
    let viewer = t
        .user_with_role("viewer@example.com", &["import:read"], &c.id)
        .await;
    for command in ["import.get", "import.error_file"] {
        let (status, body) = t
            .command(&viewer, command, json!({ "id": import["id"] }))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{command}: {body}");
    }
    let listed = ok(&t, &viewer, "import.list", json!({})).await;
    assert_eq!(listed["items"], json!([]), "{listed}");

    let reader = t
        .user_with_role(
            "partner-reader@example.com",
            &["import:read", "relay_files:read"],
            &c.id,
        )
        .await;
    ok(&t, &reader, "import.get", json!({ "id": import["id"] })).await;
    let listed = ok(&t, &reader, "import.list", json!({})).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 1);

    // The error file shows a cell that looks like a formula as text.
    let file = ok(
        &t,
        &reader,
        "import.error_file",
        json!({ "id": import["id"] }),
    )
    .await;
    assert_eq!(file["rows"], 1, "{file}");
    let content = file["content"].as_str().unwrap();
    assert!(
        content.lines().nth(1).unwrap().starts_with("'=1+2,,"),
        "{content}"
    );

    // A stored file larger than an import takes is refused.
    let big: String = sqlx::query_scalar(
        "INSERT INTO payload (id, channel, company_id, sha256, size, content, filename,
                              source, received_by)
         SELECT gen_random_uuid(), channel, company_id, encode(sha256(c), 'hex'),
                length(c), c, 'big.csv', 'test', received_by
         FROM payload, (SELECT convert_to(repeat('a', 33554433), 'UTF8') AS c) big
         WHERE id = $1::uuid
         RETURNING id::text",
    )
    .bind(stored["id"].as_str().unwrap())
    .fetch_one(&t.pool)
    .await
    .unwrap();
    let (status, body) = t
        .command(
            &t.admin,
            "import.create",
            json!({ "payload_id": big, "company_id": c.id, "mapping": item_mapping() }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["field"], "payload_id", "{body}");
    t.stop().await;
}

#[tokio::test]
async fn an_import_stops_when_its_person_can_no_longer_run_it() {
    let t = TestApp::start().await;
    system(&t).await;
    let before = items(&t).await;
    let mut file = String::from("Code,Name\n");
    for n in 0..6 {
        file.push_str(&format!("S{n},Thing {n}\n"));
    }
    // Deactivated part way through.
    let (clerk, clerk_id) = t
        .user_with_rules("leaver@example.com", json!(["import:run", "item:*"]), None)
        .await;
    let import = ok(
        &t,
        &clerk,
        "import.create",
        json!({ "content": file, "filename": "things.csv", "mapping": item_mapping() }),
    )
    .await;
    ok(&t, &clerk, "import.run", json!({ "id": import["id"] })).await;
    assert_eq!(
        erpcraft_kernel::import::work(&t.kernel, Some(2))
            .await
            .unwrap(),
        2
    );
    sqlx::query("UPDATE app_user SET active = false WHERE id = $1::uuid")
        .bind(&clerk_id)
        .execute(&t.pool)
        .await
        .unwrap();
    work(&t).await;
    let stopped = get(&t, &t.admin, &import).await;
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    assert!(
        stopped["error"].as_str().unwrap().contains("deactivated"),
        "{stopped}"
    );
    assert_eq!(items(&t).await, before + 2);

    // Without import:run any more.
    let (mover, mover_id) = t
        .user_with_rules("mover@example.com", json!(["import:run", "item:*"]), None)
        .await;
    let mut file = String::from("Code,Name\n");
    for n in 0..4 {
        file.push_str(&format!("M{n},Thing {n}\n"));
    }
    let import = ok(
        &t,
        &mover,
        "import.create",
        json!({ "content": file, "filename": "more.csv", "mapping": item_mapping() }),
    )
    .await;
    ok(&t, &mover, "import.run", json!({ "id": import["id"] })).await;
    erpcraft_kernel::import::work(&t.kernel, Some(1))
        .await
        .unwrap();
    sqlx::query(
        "UPDATE role SET permissions = '[\"item:*\"]'
         WHERE id IN (SELECT role_id FROM role_assignment WHERE user_id = $1::uuid)",
    )
    .bind(&mover_id)
    .execute(&t.pool)
    .await
    .unwrap();
    work(&t).await;
    let stopped = get(&t, &t.admin, &import).await;
    assert_eq!(stopped["state"], "stopped", "{stopped}");
    assert!(
        stopped["error"].as_str().unwrap().contains("import:run"),
        "{stopped}"
    );
    assert_eq!(items(&t).await, before + 3);
    t.stop().await;
}

#[tokio::test]
async fn the_list_finds_your_imports_behind_many_others() {
    let t = TestApp::start().await;
    let c = t.company("ACME", "USD").await;
    let clerk = t
        .user_with_role("lister@example.com", &["import:run"], &c.id)
        .await;
    let mine = ok(
        &t,
        &clerk,
        "import.create",
        json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping(),
                "company_id": c.id }),
    )
    .await;
    let theirs = ok(
        &t,
        &t.admin,
        "import.create",
        json!({ "content": ITEMS, "filename": "items.csv", "mapping": item_mapping() }),
    )
    .await;
    // More of someone else's, newer than the clerk's, than one page of
    // the old reading held.
    sqlx::query(
        "INSERT INTO import_job (id, company_id, payload_id, format, mapping, row_count,
                                 unit_count, run_as, created_at)
         SELECT gen_random_uuid(), company_id, payload_id, format, mapping, row_count,
                unit_count, run_as, now() + make_interval(secs => n)
         FROM import_job, generate_series(1, 2100) AS n WHERE id = $1::uuid",
    )
    .bind(theirs["id"].as_str().unwrap())
    .execute(&t.pool)
    .await
    .unwrap();
    let listed = ok(&t, &clerk, "import.list", json!({ "limit": 5 })).await;
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{listed}");
    assert_eq!(items[0]["id"], mine["id"]);
    t.stop().await;
}

/// A workbook of one sheet whose rows are given as XML, with a date style
/// (index 1), in the 1904 date system when asked.
fn workbook_of(rows: &str, date1904: bool) -> Vec<u8> {
    let sheet = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <worksheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
         <sheetData>{rows}</sheetData></worksheet>"
    );
    let pr = if date1904 {
        "<workbookPr date1904=\"1\"/>"
    } else {
        ""
    };
    let files = [
        (
            "[Content_Types].xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
             <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
             <Default Extension=\"xml\" ContentType=\"application/xml\"/>\
             <Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/>\
             <Override PartName=\"/xl/worksheets/sheet1.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/>\
             <Override PartName=\"/xl/styles.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml\"/>\
             </Types>"
                .to_owned(),
        ),
        (
            "_rels/.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
             <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/>\
             </Relationships>"
                .to_owned(),
        ),
        (
            "xl/workbook.xml",
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                 <workbook xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\" \
                 xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
                 {pr}<sheets><sheet name=\"Data\" sheetId=\"1\" r:id=\"rId1\"/></sheets></workbook>"
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
             <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"worksheets/sheet1.xml\"/>\
             <Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles\" Target=\"styles.xml\"/>\
             </Relationships>"
                .to_owned(),
        ),
        (
            "xl/styles.xml",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\">\
             <cellXfs count=\"2\"><xf numFmtId=\"0\"/><xf numFmtId=\"14\" applyNumberFormat=\"1\"/></cellXfs>\
             </styleSheet>"
                .to_owned(),
        ),
        ("xl/worksheets/sheet1.xml", sheet),
    ];
    stored_zip(&files)
}

async fn create_xlsx(t: &TestApp, bytes: &[u8], mapping: Value) -> (StatusCode, Value) {
    t.command(
        &t.admin,
        "import.create",
        json!({ "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
                "filename": "data.xlsx", "mapping": mapping }),
    )
    .await
}

#[tokio::test]
async fn a_file_that_would_fill_memory_is_refused() {
    let t = TestApp::start().await;
    let header = "<row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>Code</t></is></c>\
                  <c r=\"B1\" t=\"inlineStr\"><is><t>Name</t></is></c></row>";
    // One value in the sheet's last cell: a grid of every cell up to it
    // would be billions of cells.
    let far = workbook_of(
        &format!(
            "{header}<row r=\"1048576\"><c r=\"XFD1048576\" t=\"inlineStr\"><is><t>x</t></is></c></row>"
        ),
        false,
    );
    assert!(far.len() < 4096, "a small file");
    let (status, body) = create_xlsx(&t, &far, item_mapping()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("column 16384"),
        "{body}"
    );

    // A part that says it unpacks to a gigabyte is not unpacked.
    let mut bomb = workbook_of(header, false);
    let name = b"xl/worksheets/sheet1.xml";
    // The central directory entry of the sheet: the last one.
    let at = bomb
        .windows(4)
        .rposition(|w| w == 0x0201_4b50u32.to_le_bytes())
        .unwrap();
    assert_eq!(&bomb[at + 46..at + 46 + name.len()], name);
    bomb[at + 24..at + 28].copy_from_slice(&(1u32 << 30).to_le_bytes());
    let (status, body) = create_xlsx(&t, &bomb, item_mapping()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unpacks to more"),
        "{body}"
    );

    // A CSV header of more columns than an import reads.
    let wide: Vec<String> = (0..5000).map(|n| format!("c{n}")).collect();
    let (status, body) = t
        .command(
            &t.admin,
            "import.create",
            json!({ "content": format!("{}\n", wide.join(",")), "filename": "wide.csv",
                    "mapping": item_mapping() }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("5000 columns"),
        "{body}"
    );
    t.stop().await;
}

#[tokio::test]
async fn dates_and_numbers_keep_their_values() {
    let t = TestApp::start().await;
    let mapping = json!({
        "command": "entity.create",
        "fields": [
            { "path": "entity", "value": "item" },
            { "path": "data.code", "column": "Code" },
            { "path": "data.name", "column": "Day", "type": "date" },
        ],
    });
    let rows = "<row r=\"1\"><c r=\"A1\" t=\"inlineStr\"><is><t>Code</t></is></c>\
                <c r=\"B1\" t=\"inlineStr\"><is><t>Day</t></is></c></row>\
                <row r=\"2\"><c r=\"A2\" t=\"inlineStr\"><is><t>D1</t></is></c>\
                <c r=\"B2\" s=\"1\"><v>44560</v></c></row>";
    // The same serial is a different day in the 1904 date system.
    let (status, body) = create_xlsx(&t, &workbook_of(rows, true), mapping.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["sample"]["input"]["data"]["name"], "2025-12-31",
        "{body}"
    );
    let (status, body) = create_xlsx(&t, &workbook_of(rows, false), mapping.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["sample"]["input"]["data"]["name"], "2021-12-30",
        "{body}"
    );
    // Before March 1900, Excel's day numbers are one behind.
    let early = rows.replace("44560", "59");
    let (_, body) = create_xlsx(&t, &workbook_of(&early, false), mapping.clone()).await;
    assert_eq!(
        body["sample"]["input"]["data"]["name"], "1900-02-28",
        "{body}"
    );

    // A comma that does not group thousands is not one.
    let decimal = json!({
        "command": "entity.create",
        "fields": [
            { "path": "entity", "value": "item" },
            { "path": "data.code", "column": "Code" },
            { "path": "data.weight", "column": "Weight", "type": "decimal" },
        ],
    });
    let (status, body) = t
        .command(
            &t.admin,
            "import.create",
            json!({ "content": "Code;Weight\nW1;1,5\n", "filename": "w.csv",
                    "mapping": decimal }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let message = body["sample"]["errors"][0]["message"].as_str().unwrap();
    assert!(message.contains("'1,5'"), "{body}");
    t.stop().await;
}
