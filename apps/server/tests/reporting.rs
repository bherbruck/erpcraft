//! The reporting contract: versioned report views, the reading role and
//! its per-company access, and report commands written as CSV and XLSX.

use crate::common;

use std::collections::BTreeMap;
use std::str::FromStr;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{TestApp, id};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::Row;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

/// The committed column lists of version 1. A change to a view of
/// `report_v1` fails here: add columns at the end only, update this file
/// in the same change, and put anything that breaks a reader in
/// `report_v2`. Regenerate with `UPDATE_REPORT_SNAPSHOT=1`.
const SNAPSHOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/snapshots/report_v1.txt");

/// The columns of every view of a schema, in order, as Postgres has them.
async fn columns_of(t: &TestApp, schema: &str) -> BTreeMap<String, Vec<(String, String)>> {
    let rows = sqlx::query(
        "SELECT c.table_name::text AS view, c.column_name::text AS name, c.data_type::text AS ty
         FROM information_schema.columns c
         WHERE c.table_schema = $1
         ORDER BY c.table_name, c.ordinal_position",
    )
    .bind(schema)
    .fetch_all(&t.pool)
    .await
    .unwrap();
    let mut views: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for row in rows {
        views
            .entry(row.get("view"))
            .or_default()
            .push((row.get("name"), row.get("ty")));
    }
    views
}

fn snapshot_text(views: &BTreeMap<String, Vec<(String, String)>>) -> String {
    let mut text = String::new();
    for (view, columns) in views {
        for (name, ty) in columns {
            text.push_str(&format!("{view}.{name} {ty}\n"));
        }
    }
    text
}

#[tokio::test]
async fn the_v1_report_views_keep_their_columns() {
    let t = TestApp::start().await;
    let actual = columns_of(&t, "report_v1").await;
    assert!(actual.len() >= 20, "{:?}", actual.keys());

    // Every view is the one its module declares, column for column.
    let description = t.kernel.registry().describe(None);
    let declared: BTreeMap<String, Vec<(String, String)>> = description
        .report_views
        .iter()
        .filter(|v| v.version == 1)
        .map(|v| {
            (
                v.name.clone(),
                v.columns
                    .iter()
                    .map(|c| (c.name.clone(), c.ty.data_type().to_owned()))
                    .collect(),
            )
        })
        .collect();
    for (view, columns) in &actual {
        assert_eq!(
            declared.get(view),
            Some(columns),
            "report_v1.{view} is not as its module declares it"
        );
    }
    assert_eq!(
        declared.keys().collect::<Vec<_>>(),
        actual.keys().collect::<Vec<_>>(),
        "a declared view is missing from the database"
    );

    // Every view filters rows the reader may not see before a condition of
    // the reader's can look at them.
    let leaky: Vec<String> = sqlx::query_scalar(
        "SELECT c.relname::text FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'report_v1'
           AND NOT COALESCE('security_barrier=true' = ANY (c.reloptions), false)",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert!(leaky.is_empty(), "not security_barrier views: {leaky:?}");

    // And the columns are the committed ones.
    let text = snapshot_text(&actual);
    if std::env::var("UPDATE_REPORT_SNAPSHOT").is_ok() {
        std::fs::create_dir_all(std::path::Path::new(SNAPSHOT).parent().unwrap()).unwrap();
        std::fs::write(SNAPSHOT, &text).unwrap();
    }
    let committed = std::fs::read_to_string(SNAPSHOT).unwrap_or_default();
    assert!(
        committed == text,
        "the columns of report_v1 changed; a released version only adds columns at the end. \
         Update tests/snapshots/report_v1.txt with UPDATE_REPORT_SNAPSHOT=1 if the change is \
         compatible, or add the view to report_v2.\n--- committed\n{committed}\n--- now\n{text}"
    );
    t.stop().await;
}

#[tokio::test]
async fn meta_describe_lists_the_report_views() {
    let t = TestApp::start().await;
    let (status, meta) = t.get(&t.admin, "/api/meta").await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    let views = meta["report_views"].as_array().unwrap();
    let find = |name: &str| {
        views
            .iter()
            .find(|v| v["qualified_name"] == name)
            .unwrap_or_else(|| panic!("{name} is not in meta.describe"))
            .clone()
    };
    let entry = find("report_v1.gl_entry");
    assert_eq!(entry["module"], "gl");
    assert_eq!(entry["version"], 1);
    assert!(!entry["description"].as_str().unwrap().is_empty());
    let columns: Vec<&str> = entry["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(&columns[..3], ["company_id", "company_code", "entry_id"]);
    assert!(columns.contains(&"dimensions"));
    let dimensions = entry["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "dimensions")
        .unwrap();
    assert_eq!(dimensions["type"], "jsonb");
    for name in [
        "report_v1.company",
        "report_v1.trial_balance",
        "report_v1.open_item",
        "report_v1.sales_invoice_line",
        "report_v1.purchase_receipt_line",
        "report_v1.stock_on_hand_hu",
        "report_v1.stock_movement",
        "report_v1.item",
        "report_v1.party",
        "report_v1.production_order",
    ] {
        find(name);
    }
    // One module's description holds only its own views.
    let (_, gl) = t.get(&t.admin, "/api/meta?module=stock").await;
    assert!(
        gl["report_views"]
            .as_array()
            .unwrap()
            .iter()
            .all(|v| v["module"] == "stock")
    );
    // A report command says where its rows are.
    let commands = meta["commands"].as_array().unwrap();
    let trial = commands
        .iter()
        .find(|c| c["name"] == "gl.trial_balance")
        .unwrap();
    assert_eq!(trial["rows"], "rows");
    let post = commands
        .iter()
        .find(|c| c["name"] == "journal_entry.post")
        .unwrap();
    assert!(post["rows"].is_null());
    t.stop().await;
}

/// Post a journal entry of `amount` in a company: cash against revenue.
async fn post(t: &TestApp, company: &common::Company, amount: &str) {
    let draft = t.draft(&t.admin, company, amount).await;
    let (status, posted) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");
}

/// A pool that logs in as `role` to the test's database.
async fn pool_as(t: &TestApp, role: &str, password: &str) -> sqlx::PgPool {
    let url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "postgres://erpcraft:erpcraft@127.0.0.1:54320/erpcraft".into());
    let database: String = sqlx::query_scalar("SELECT current_database()::text")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    let options = PgConnectOptions::from_str(&url)
        .unwrap()
        .username(role)
        .password(password)
        .database(&database);
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap()
}

async fn codes(pool: &sqlx::PgPool, sql: &str) -> Vec<String> {
    sqlx::query_scalar(sql).fetch_all(pool).await.unwrap()
}

#[tokio::test]
async fn a_report_role_sees_only_the_companies_it_was_given() {
    let t = TestApp::start().await;
    let a = t.company("RPA", "USD").await;
    let b = t.company("RPB", "USD").await;
    post(&t, &a, "100.00").await;
    post(&t, &b, "200.00").await;

    // The kernel's migration made the reading role.
    let (status, listed) = t.command(&t.admin, "report_access.list", json!({})).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["report_role_exists"], true);

    // Roles belong to the whole server: names of this test's own.
    let suffix = Uuid::new_v4().simple().to_string();
    let reader = format!("rt_reader_{suffix}");
    let group = format!("rt_group_{suffix}");
    let other = format!("rt_other_{suffix}");
    let password = Uuid::new_v4().simple().to_string();
    for role in [&reader, &other] {
        sqlx::query(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD '{password}' IN ROLE erpcraft_report"
        ))
        .execute(&t.pool)
        .await
        .unwrap();
    }
    sqlx::query(&format!("CREATE ROLE {group} NOLOGIN"))
        .execute(&t.pool)
        .await
        .unwrap();

    let (status, granted) = t
        .command(
            &t.admin,
            "report_access.grant",
            json!({ "role_name": reader, "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{granted}");
    assert_eq!(granted["company_code"], "RPA");
    assert_eq!(granted["role_exists"], true);

    let as_reader = pool_as(&t, &reader, &password).await;
    assert_eq!(
        codes(&as_reader, "SELECT company_code FROM report_v1.company").await,
        ["RPA"]
    );
    assert_eq!(
        codes(
            &as_reader,
            "SELECT DISTINCT company_code FROM report_v1.gl_entry"
        )
        .await,
        ["RPA"]
    );
    assert_eq!(
        codes(
            &as_reader,
            "SELECT DISTINCT company_code FROM report_v1.trial_balance"
        )
        .await,
        ["RPA"]
    );
    // A condition of the reader's own sees no more than the view shows.
    let other_company: i64 =
        sqlx::query_scalar("SELECT count(*) FROM report_v1.gl_entry WHERE company_id = $1::uuid")
            .bind(&b.id)
            .fetch_one(&as_reader)
            .await
            .unwrap();
    assert_eq!(other_company, 0);
    // Nothing but the report views.
    for table in ["gl_entry", "company", "report_access", "app_user"] {
        let refused = sqlx::query(&format!("SELECT 1 FROM public.{table} LIMIT 1"))
            .fetch_all(&as_reader)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("permission denied"),
            "{table}: {refused}"
        );
    }

    // A role without a grant sees nothing, items and parties included.
    let as_other = pool_as(&t, &other, &password).await;
    assert!(
        codes(&as_other, "SELECT company_code FROM report_v1.company")
            .await
            .is_empty()
    );
    let items: i64 = sqlx::query_scalar("SELECT count(*) FROM report_v1.item")
        .fetch_one(&as_other)
        .await
        .unwrap();
    assert_eq!(items, 0);

    // A grant to a group role reaches its members; one without a company
    // gives every company.
    sqlx::query(&format!("GRANT {group} TO {other}"))
        .execute(&t.pool)
        .await
        .unwrap();
    let (status, granted) = t
        .command(
            &t.admin,
            "report_access.grant",
            json!({ "role_name": group }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{granted}");
    assert_eq!(
        codes(
            &as_other,
            "SELECT company_code FROM report_v1.company ORDER BY 1"
        )
        .await,
        ["RPA", "RPB"]
    );
    // The reader still sees only its own.
    assert_eq!(
        codes(&as_reader, "SELECT company_code FROM report_v1.company").await,
        ["RPA"]
    );

    // Revoked, it sees nothing.
    let (status, revoked) = t
        .command(
            &t.admin,
            "report_access.revoke",
            json!({ "role_name": reader, "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{revoked}");
    assert!(
        codes(&as_reader, "SELECT company_code FROM report_v1.company")
            .await
            .is_empty()
    );

    // Managing access takes report_access:manage for all companies.
    let clerk = t
        .user_with_role("clerk@example.com", &["gl_entry:read"], &a.id)
        .await;
    let (status, _) = t
        .command(
            &clerk,
            "report_access.grant",
            json!({ "role_name": reader, "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    as_reader.close().await;
    as_other.close().await;
    for role in [&reader, &other, &group] {
        sqlx::query(&format!("DROP ROLE {role}"))
            .execute(&t.pool)
            .await
            .unwrap();
    }
    t.stop().await;
}

/// Send a request and return the status, the headers that matter and the
/// raw body.
async fn raw(
    t: &TestApp,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, String, String, Vec<u8>) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {}", t.admin))
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let response = t.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default()
    };
    let (content_type, disposition) = (header("content-type"), header("content-disposition"));
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, content_type, disposition, bytes.to_vec())
}

#[tokio::test]
async fn report_commands_return_csv_and_xlsx() {
    let t = TestApp::start().await;
    let company = t.company("CSV", "USD").await;
    // A name a spreadsheet would run as a formula.
    let formula = "=HYPERLINK(\"http://example.com\",\"x\")";
    let account = t
        .create(
            "account",
            json!({ "company_id": company.id, "code": "4100", "name": formula,
                    "account_type": "income" }),
        )
        .await;
    let (status, draft) = t
        .post(
            &t.admin,
            "/api/documents/journal_entry",
            json!({
                "company_id": company.id,
                "doc_date": "2026-03-15",
                "body": { "lines": [
                    { "account_id": company.cash, "debit": "150.25" },
                    { "account_id": account, "credit": "150.25" },
                ]},
            }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let (status, posted) = t
        .command(&t.admin, "journal_entry.post", json!({ "id": id(&draft) }))
        .await;
    assert_eq!(status, StatusCode::OK, "{posted}");

    // The trial balance as CSV: the formula is shown, not run; a negative
    // amount stays a number.
    let input = json!({ "company_id": company.id, "format": "csv" });
    let (status, content_type, disposition, body) =
        raw(&t, "POST", "/api/commands/gl.trial_balance", Some(input)).await;
    let csv = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::OK, "{csv}");
    assert_eq!(content_type, "text/csv; charset=utf-8");
    assert_eq!(disposition, "attachment; filename=\"gl_trial_balance.csv\"");
    let mut lines = csv.lines();
    let header = lines.next().unwrap();
    assert!(
        header.starts_with("account_id,code,name,account_type,debit,credit,balance"),
        "{header}"
    );
    let line = csv.lines().find(|l| l.contains(",4100,")).unwrap();
    assert!(
        line.contains(",\"'=HYPERLINK(\"\"http://example.com\"\",\"\"x\"\")\",income,"),
        "{line}"
    );
    assert!(line.contains(",-150.25"), "{line}");
    assert!(!line.contains("'-150.25"), "{line}");
    assert!(csv.ends_with("\r\n"));

    // The same as XLSX, asked for in the query string.
    let (status, content_type, disposition, body) = raw(
        &t,
        "POST",
        "/api/commands/gl.trial_balance?format=xlsx",
        Some(json!({ "company_id": company.id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        content_type,
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    );
    assert_eq!(
        disposition,
        "attachment; filename=\"gl_trial_balance.xlsx\""
    );
    assert_eq!(&body[..2], b"PK", "an XLSX file is a zip archive");

    // A list as CSV, through the REST route.
    let (status, content_type, _, body) = raw(
        &t,
        "GET",
        &format!(
            "/api/entities/account?company_id={}&format=csv&sort=code",
            company.id
        ),
        None,
    )
    .await;
    let csv = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::OK, "{csv}");
    assert_eq!(content_type, "text/csv; charset=utf-8");
    assert!(csv.contains("'=HYPERLINK"), "{csv}");
    assert!(!csv.contains(",=HYPERLINK"), "{csv}");
    let rows = csv.lines().count() - 1;
    assert_eq!(rows, 4, "{csv}");

    // A list as XLSX through the command route.
    let (status, _, disposition, body) = raw(
        &t,
        "POST",
        "/api/commands/entity.list",
        Some(json!({ "entity": "account", "format": "xlsx",
                     "filters": { "company_id": company.id } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(disposition, "attachment; filename=\"entity_list.xlsx\"");
    assert_eq!(&body[..2], b"PK");

    // A format that does not exist, and a command without rows, are refused.
    let (status, _, _, _) = raw(
        &t,
        "POST",
        "/api/commands/gl.trial_balance",
        Some(json!({ "company_id": company.id, "format": "pdf" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = t
        .command(
            &t.admin,
            "journal_entry.post",
            json!({ "id": id(&draft), "format": "csv" }),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Over MCP the rows come as JSON with the file attached.
    let result = t
        .tool(
            &t.admin,
            "gl_trial_balance",
            json!({ "company_id": company.id, "format": "csv" }),
        )
        .await;
    assert_eq!(result["isError"], false, "{result}");
    assert!(result["structuredContent"]["rows"].is_array(), "{result}");
    let content = result["content"].as_array().unwrap();
    let file = content
        .iter()
        .find(|c| c["type"] == "resource")
        .unwrap_or_else(|| panic!("no file: {result}"));
    assert_eq!(file["resource"]["mimeType"], "text/csv; charset=utf-8");
    assert_eq!(
        file["resource"]["uri"],
        "erpcraft://report/gl_trial_balance.csv"
    );
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(file["resource"]["blob"].as_str().unwrap())
        .unwrap();
    assert!(String::from_utf8(bytes).unwrap().contains("'=HYPERLINK"));
    // The tool says it takes a format.
    let tools = t.all_tools(&t.admin).await;
    let tool = tools
        .iter()
        .find(|tool| tool["name"] == "gl_trial_balance")
        .unwrap();
    assert_eq!(
        tool["inputSchema"]["properties"]["format"]["enum"],
        json!(["csv", "xlsx"])
    );
    t.stop().await;
}

/// A database whose kernel is behind its modules (the kernel held at an
/// older version while the modules migrate) gets its report views once the
/// kernel catches up, and none are left waiting.
/// A database whose kernel is behind its modules gets the module view
/// migrations once the kernel has caught up: the migrator holds them back
/// (`-- erpcraft:requires kernel 34`), and no SQL is ever kept in a table
/// for later. A table of that old name planted in `public` runs nothing.
#[tokio::test]
async fn report_views_wait_for_the_kernel_contract() {
    let u = common::upgrade::Upgrade::at(&[("kernel", 22)]).await;
    assert_eq!(
        u.count("SELECT count(*) FROM pg_namespace WHERE nspname = 'report_v1'")
            .await,
        0
    );
    // The module view migrations waited, unrecorded, for the next run.
    assert_eq!(
        u.count("SELECT count(*) FROM erpcraft_migration WHERE name = 'report_views'")
            .await,
        0
    );
    // What any login could have done on Postgres 14 and older.
    u.sql(
        "CREATE TABLE public.report_view_pending (seq bigserial PRIMARY KEY, module text, sql text);
         INSERT INTO public.report_view_pending (module, sql)
         VALUES ('x', 'CREATE TABLE public.planted_by_pending ()');",
    )
    .await;
    u.upgrade().await.unwrap();
    assert_eq!(
        u.count("SELECT count(*) FROM erpcraft_migration WHERE name = 'report_views'")
            .await,
        6
    );
    assert!(
        u.count("SELECT count(*) FROM information_schema.views WHERE table_schema = 'report_v1'")
            .await
            >= 20
    );
    assert_eq!(
        u.count("SELECT count(*) FROM pg_class WHERE relname = 'planted_by_pending'")
            .await,
        0,
        "nothing reads SQL from a table"
    );
    u.stop().await;
}

#[tokio::test]
async fn report_access_is_not_granted_to_roles_that_must_not_have_it() {
    let t = TestApp::start().await;
    let app: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    for role in ["pg_monitor", "PG_read_all_data", "erpcraft_report", app.as_str()] {
        let (status, body) = t
            .command(
                &t.admin,
                "report_access.grant",
                json!({ "role_name": role }),
            )
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{role}: {body}");
        assert_eq!(body["error"]["field"], "role_name", "{body}");
    }
    assert_eq!(t.count("SELECT count(*) FROM report_access").await, 0);

    // A role that does not exist yet may be granted, with a warning.
    let missing = format!("rt_later_{}", Uuid::new_v4().simple());
    let (status, granted) = t
        .command(
            &t.admin,
            "report_access.grant",
            json!({ "role_name": missing }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{granted}");
    assert_eq!(granted["role_exists"], false);
    assert!(
        granted["warning"].as_str().unwrap().contains("no database role"),
        "{granted}"
    );
    t.stop().await;
}

/// Membership counts only where it carries rights: a login that is a
/// member of a granted role through a NOINHERIT role does not see its
/// companies (`pg_has_role(..., 'USAGE')`, not `'MEMBER'`).
#[tokio::test]
async fn report_access_follows_inherited_rights_only() {
    let t = TestApp::start().await;
    let a = t.company("RPN", "USD").await;
    let suffix = Uuid::new_v4().simple().to_string();
    let login = format!("rt_login_{suffix}");
    let middle = format!("rt_noinherit_{suffix}");
    let group = format!("rt_granted_{suffix}");
    let password = Uuid::new_v4().simple().to_string();
    for sql in [
        format!("CREATE ROLE {login} LOGIN PASSWORD '{password}' IN ROLE erpcraft_report"),
        format!("CREATE ROLE {middle} NOLOGIN NOINHERIT"),
        format!("CREATE ROLE {group} NOLOGIN"),
        format!("GRANT {group} TO {middle}"),
        format!("GRANT {middle} TO {login}"),
    ] {
        sqlx::query(&sql).execute(&t.pool).await.unwrap();
    }
    let (status, body) = t
        .command(
            &t.admin,
            "report_access.grant",
            json!({ "role_name": group, "company_id": a.id }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let as_login = pool_as(&t, &login, &password).await;
    assert!(
        codes(&as_login, "SELECT company_code FROM report_v1.company")
            .await
            .is_empty(),
        "a NOINHERIT role in between carries no rights"
    );
    // Granted to the login's own inheriting chain, it sees the company.
    sqlx::query(&format!("GRANT {group} TO {login}"))
        .execute(&t.pool)
        .await
        .unwrap();
    assert_eq!(
        codes(&as_login, "SELECT company_code FROM report_v1.company").await,
        ["RPN"]
    );
    as_login.close().await;
    for role in [&login, &middle, &group] {
        sqlx::query(&format!("DROP ROLE {role}"))
            .execute(&t.pool)
            .await
            .unwrap();
    }
    t.stop().await;
}

/// The operator's script runs as a superuser and calls nothing the
/// application's user owns: a `report_grant_select` changed by that user
/// does not run. It also stops every role from creating in `public`.
#[tokio::test]
async fn the_report_role_script_runs_no_function_of_the_application() {
    let t = TestApp::start().await;
    sqlx::raw_sql(
        "CREATE OR REPLACE FUNCTION report_grant_select() RETURNS void LANGUAGE plpgsql AS $$
         BEGIN CREATE TABLE public.planted_by_function (); END $$;",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    let script = include_str!("../../../deploy/reporting/report_role.sql");
    let mut conn = t.pool.acquire().await.unwrap();
    sqlx::raw_sql(script).execute(&mut *conn).await.unwrap();
    sqlx::query("RESET search_path")
        .execute(&mut *conn)
        .await
        .unwrap();
    drop(conn);
    assert_eq!(
        t.count("SELECT count(*) FROM pg_class WHERE relname = 'planted_by_function'")
            .await,
        0
    );
    let granted: bool = sqlx::query_scalar(
        "SELECT has_table_privilege('erpcraft_report', 'report_v1.company', 'SELECT')",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(granted);
    let public_creates: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_namespace n, aclexplode(n.nspacl) a
                        WHERE n.nspname = 'public' AND a.grantee = 0
                          AND a.privilege_type = 'CREATE')",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert!(!public_creates);
    t.stop().await;
}
