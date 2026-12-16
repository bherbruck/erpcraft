//! The reporting contract: stable, versioned views for reporting tools.
//!
//! Business intelligence tools, spreadsheets and data pipelines should
//! never read a module's own tables, which change from one release to the
//! next. Each module instead publishes views in a schema per contract
//! version, `report_v1` for the first, and declares them with
//! [`crate::Module::report_views`], so that `meta.describe` lists each
//! view with its columns and what they hold.
//!
//! What a version promises:
//!
//! - A view of `report_vN` keeps its name, and its columns keep their
//!   names, order and types, for as long as version N is shipped. A column
//!   may be added at the end; nothing is renamed, retyped or removed. A
//!   change that would break a reader goes into a new schema,
//!   `report_vN+1`, while the old one stays.
//! - Views expose ids together with codes and names, never internal
//!   columns (versions, locks, caches). A record's custom fields are one
//!   `jsonb` column, `custom`.
//! - Every row that belongs to a company carries `company_id` and
//!   `company_code`, and a view shows only the companies the database role
//!   reading it was given in `report_access` (see below).
//!
//! Who may read them: the database role `erpcraft_report` (NOLOGIN) holds
//! `USAGE` on the `report_vN` schemas and `SELECT` on their views, and
//! nothing else. An operator grants it to a login role per reporting
//! tool, and lists the companies that login may see in `report_access`
//! (`report_access.grant`), by role name: a row with no company gives all
//! companies. A login role sees the companies granted to it or to any
//! role whose rights it has (`pg_has_role(..., 'USAGE')`: membership
//! through a NOINHERIT role does not count until it sets that role). Views are `security_barrier` views, so a
//! condition a reader adds cannot see rows the view filtered out. Master
//! data that belongs to no company (items, parties) is shown to a role
//! that may see at least one company.
//!
//! The kernel's migration creates the role when the migrating user may
//! create roles, and says so in a notice when it may not: the operator
//! then runs `deploy/reporting/report_role.sql` once as a superuser. See
//! `docs/reporting.md`.

use std::sync::Arc;

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};

/// The contract versions this build ships, oldest first.
pub const VERSIONS: &[u32] = &[1];

/// The type of a view's column, as Postgres has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReportType {
    Uuid,
    Text,
    Integer,
    Bigint,
    /// A decimal number. Amounts and quantities.
    Numeric,
    Date,
    Boolean,
    /// `timestamp with time zone`.
    Timestamp,
    /// A JSON object, such as `custom` or `dimensions`.
    Jsonb,
}

impl ReportType {
    /// The column's type as `information_schema.columns.data_type` gives it.
    pub fn data_type(self) -> &'static str {
        match self {
            ReportType::Uuid => "uuid",
            ReportType::Text => "text",
            ReportType::Integer => "integer",
            ReportType::Bigint => "bigint",
            ReportType::Numeric => "numeric",
            ReportType::Date => "date",
            ReportType::Boolean => "boolean",
            ReportType::Timestamp => "timestamp with time zone",
            ReportType::Jsonb => "jsonb",
        }
    }
}

/// A column of a report view.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReportColumn {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: ReportType,
    pub description: String,
}

/// A view of the reporting contract, for [`crate::Module::report_views`].
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReportView {
    /// The contract version: the view is `report_v<version>.<name>`.
    pub version: u32,
    /// The view's name in its schema, a lowercase identifier.
    pub name: String,
    /// The schema-qualified name to query: `report_v1.gl_entry`.
    pub qualified_name: String,
    /// The module that publishes it.
    pub module: String,
    /// What one row is, and anything a reader should know.
    pub description: String,
    /// The columns, in order.
    pub columns: Vec<ReportColumn>,
}

impl ReportView {
    /// A view of version 1 of the contract.
    pub fn v1(name: &str, description: &str) -> Self {
        ReportView {
            version: 1,
            name: name.into(),
            qualified_name: format!("report_v1.{name}"),
            module: String::new(),
            description: description.into(),
            columns: vec![],
        }
    }

    pub fn column(mut self, name: &str, ty: ReportType, description: &str) -> Self {
        self.columns.push(ReportColumn {
            name: name.into(),
            ty,
            description: description.into(),
        });
        self
    }

    /// `company_id` and `company_code`, which every row of a company has.
    pub fn company(self) -> Self {
        self.column("company_id", ReportType::Uuid, "The company's id.")
            .column("company_code", ReportType::Text, "The company's code.")
    }

    /// `custom`: the record's custom fields, by field name.
    pub fn custom(self, of: &str) -> Self {
        let description = format!("The custom fields of the {of}, by field name.");
        self.column("custom", ReportType::Jsonb, &description)
    }

    pub(crate) fn check(&self) -> std::result::Result<(), String> {
        let name = &self.qualified_name;
        if !VERSIONS.contains(&self.version) {
            return Err(format!(
                "report view '{name}' is of version {}, which this build does not ship",
                self.version
            ));
        }
        if !crate::registry::is_ident(&self.name) {
            return Err(format!(
                "report view '{name}' is not named with a lowercase identifier"
            ));
        }
        if self.description.trim().is_empty() {
            return Err(format!("report view '{name}' has no description"));
        }
        if self.columns.is_empty() {
            return Err(format!("report view '{name}' has no columns"));
        }
        let mut seen = std::collections::BTreeSet::new();
        for column in &self.columns {
            if !crate::registry::is_ident(&column.name) {
                return Err(format!(
                    "report view '{name}' has a column '{}' that is not a lowercase identifier",
                    column.name
                ));
            }
            if !seen.insert(column.name.as_str()) {
                return Err(format!(
                    "report view '{name}' has the column '{}' twice",
                    column.name
                ));
            }
            if column.description.trim().is_empty() {
                return Err(format!(
                    "report view '{name}' has no description for its column '{}'",
                    column.name
                ));
            }
        }
        Ok(())
    }
}

/// The kernel's own views.
pub(crate) fn kernel_views() -> Vec<ReportView> {
    use ReportType::*;
    vec![
        ReportView::v1("company", "One row per company.")
            .company()
            .column("company_name", Text, "The company's name.")
            .column(
                "base_currency",
                Text,
                "The currency its books are kept in, as an ISO 4217 code.",
            )
            .custom("company"),
    ]
}

// ---------------------------------------------------------------- commands

/// The permission to see and change which database roles may read which
/// companies through the report views. Checked for all companies.
pub const MANAGE: &str = "report_access:manage";

/// The longest name Postgres gives a role.
const MAX_ROLE_NAME: usize = 63;

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Grant), command(Revoke), command(List)]
}

/// A database role's access to the report views.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Access {
    /// The database role, as Postgres names it.
    pub role_name: String,
    /// The company it may read; all companies when null.
    pub company_id: Option<Uuid>,
    pub company_code: Option<String>,
    /// Whether a role of this name exists on the database server now.
    pub role_exists: bool,
    pub created_by: Option<Uuid>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AccessInput {
    /// The database role (a login role, or a group role granted to login
    /// roles), as Postgres names it: `bi_reader`. It need not exist yet.
    role_name: String,
    /// The company the role may read. Leave it out for all companies.
    company_id: Option<Uuid>,
}

/// The role every reading login is given. Access is granted to logins
/// and groups, never to it: a grant to it would reach every reporting
/// tool at once.
const REPORT_ROLE: &str = "erpcraft_report";

fn role_name(input: &str) -> Result<String> {
    let name = input.trim();
    if name.is_empty() || name.len() > MAX_ROLE_NAME || name.chars().any(char::is_control) {
        return Err(Error::field(
            "role_name",
            format!("a database role name has 1 to {MAX_ROLE_NAME} characters"),
        ));
    }
    Ok(name.to_owned())
}

/// Refuse roles that must never be given report access: Postgres's own
/// (`pg_*`), the shared reading role, and the role the application itself
/// connects as (a superuser or owner sees every company named anywhere).
async fn grantable(ctx: &mut Ctx<'_>, role: &str) -> Result<()> {
    if role.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("pg_")) {
        return Err(Error::field(
            "role_name",
            "roles starting with pg_ belong to Postgres and are not given report access",
        ));
    }
    if role == REPORT_ROLE {
        return Err(Error::field(
            "role_name",
            "erpcraft_report is the role every reporting login holds; grant companies to each \
             login (or a group of logins) instead",
        ));
    }
    let app: String = sqlx::query_scalar("SELECT current_user::text")
        .fetch_one(&mut *ctx.conn)
        .await?;
    if role == app {
        return Err(Error::field(
            "role_name",
            "this is the role the application connects as; give a reporting tool a login of \
             its own",
        ));
    }
    Ok(())
}

/// A grant, and what to do about it when its role does not exist yet.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Granted {
    #[serde(flatten)]
    pub access: Access,
    /// Why the grant does nothing yet, when it does nothing yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

const SELECT_ACCESS: &str = "SELECT a.role_name, a.company_id, c.code AS company_code,
        EXISTS (SELECT 1 FROM pg_roles r WHERE r.rolname = a.role_name) AS role_exists,
        a.created_by, a.created_at
     FROM report_access a LEFT JOIN company c ON c.id = a.company_id";

struct Grant;

#[async_trait]
impl Command for Grant {
    type Input = AccessInput;
    type Output = Granted;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "report_access.grant",
            "Let a database role read one company's rows in the report views \
             (report_v1 and later), or every company's when company_id is left out. The role \
             also needs the database role erpcraft_report; see docs/reporting.md. Takes \
             report_access:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Grant report access")
        .resource("report_access")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AccessInput) -> Result<Granted> {
        ctx.actor.require_global(MANAGE)?;
        let role = role_name(&input.role_name)?;
        grantable(ctx, &role).await?;
        if let Some(company_id) = input.company_id {
            let known: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM company WHERE id = $1)")
                    .bind(company_id)
                    .fetch_one(&mut *ctx.conn)
                    .await?;
            if !known {
                return Err(Error::not_found("company"));
            }
        }
        let inserted = sqlx::query(
            "INSERT INTO report_access (role_name, company_id, created_by)
             VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
        )
        .bind(&role)
        .bind(input.company_id)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if inserted == 0 {
            ctx.no_change();
        }
        let access: Access = sqlx::query_as(&format!(
            "{SELECT_ACCESS} WHERE a.role_name = $1 AND a.company_id IS NOT DISTINCT FROM $2"
        ))
        .bind(&role)
        .bind(input.company_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let warning = (!access.role_exists).then(|| {
            format!(
                "there is no database role '{role}' yet: the grant takes effect once it is \
                 created (CREATE ROLE ... LOGIN IN ROLE erpcraft_report); check the name's \
                 spelling and case"
            )
        });
        Ok(Granted { access, warning })
    }
}

#[derive(Serialize, JsonSchema)]
struct Revoked {
    role_name: String,
    company_id: Option<Uuid>,
}

struct Revoke;

#[async_trait]
impl Command for Revoke {
    type Input = AccessInput;
    type Output = Revoked;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "report_access.revoke",
            "Take back a database role's access to one company's rows in the report views, \
             or its access to every company (the grant without a company) when company_id is \
             left out. Takes report_access:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Revoke report access")
        .resource("report_access")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AccessInput) -> Result<Revoked> {
        ctx.actor.require_global(MANAGE)?;
        let role = role_name(&input.role_name)?;
        let deleted = sqlx::query(
            "DELETE FROM report_access WHERE role_name = $1 AND company_id IS NOT DISTINCT FROM $2",
        )
        .bind(&role)
        .bind(input.company_id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if deleted == 0 {
            return Err(Error::not_found("report access"));
        }
        Ok(Revoked {
            role_name: role,
            company_id: input.company_id,
        })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {
    /// Only the grants of this database role.
    role_name: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct Listed {
    /// The grants, by role and company.
    grants: Vec<Access>,
    /// Whether the database role erpcraft_report exists. Without it no
    /// login role can read the views; see docs/reporting.md.
    report_role_exists: bool,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Listed;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "report_access.list",
            "Which database roles may read which companies' rows in the report views, and \
             whether each role and the role erpcraft_report exist. Takes report_access:manage \
             for all companies.",
        )
        .permission(MANAGE)
        .label("Report access")
        .resource("report_access")
        .target(false)
        .rows("grants")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<Listed> {
        ctx.actor.require_global(MANAGE)?;
        let grants: Vec<Access> = sqlx::query_as(&format!(
            "{SELECT_ACCESS} WHERE $1::text IS NULL OR a.role_name = $1
             ORDER BY a.role_name, c.code NULLS FIRST"
        ))
        .bind(input.role_name.map(|r| r.trim().to_owned()))
        .fetch_all(&mut *ctx.conn)
        .await?;
        let report_role_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'erpcraft_report')",
        )
        .fetch_one(&mut *ctx.conn)
        .await?;
        Ok(Listed {
            grants,
            report_role_exists,
        })
    }
}
