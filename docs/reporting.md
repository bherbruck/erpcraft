# Reporting: BI tools, read replicas and report files

erpcraft gives reporting tools (Power BI, Tableau, Metabase, a spreadsheet,
a data pipeline) two ways in:

1. **The report views**: stable SQL views in the schema `report_v1`, read
   with a database login that holds the role `erpcraft_report`. Use them
   for dashboards, warehouses and anything that reads many rows.
2. **Report files**: any query command that returns rows (`gl.trial_balance`,
   `tax.report`, `stock.on_hand`, the aging reports, entity and document
   lists) returns them as CSV or XLSX when asked for `format`.

## The report views

`report_v1` holds one view per kind of fact or record. `meta.describe`
(`GET /api/meta`, field `report_views`) lists each view with its module,
a description, and its columns with their types and meaning.

| View | One row per |
|---|---|
| `company` | company |
| `account`, `fiscal_period`, `dimension_value` | account, fiscal period, dimension value (cost objects included) |
| `gl_entry` | posted general-ledger entry, with account, document, period and dimension values (`dimensions`, an object of dimension code to value code) |
| `trial_balance` | fiscal period and account: opening balance, debits, credits, closing balance |
| `open_item` | receivable or payable not settled in full, with `days_overdue` and `aging_bucket` as of today |
| `party` | customer and vendor |
| `sales_order_line`, `sales_delivery_line`, `sales_invoice_line` | line of a sales order, delivery or invoice, with the header |
| `purchase_order_line`, `purchase_receipt_line`, `vendor_invoice_line` | line of a purchase order, receipt or vendor invoice, with the header |
| `item`, `warehouse` | item, warehouse |
| `stock_on_hand` | item and warehouse: quantity and value |
| `stock_on_hand_lot`, `stock_on_hand_hu` | lot, or handling unit, item and warehouse |
| `stock_movement` | posted stock-ledger entry, with the lots it moved |
| `production_order` | production order |

What the contract promises:

- Within `report_v1`, a view keeps its name and its columns keep their
  names, order and types. Columns may be added at the end. A change that
  would break a reader goes into a new schema, `report_v2`, and
  `report_v1` stays as it was. A test locks the column lists
  (`apps/server/tests/snapshots/report_v1.txt`).
- Rows show ids with codes and names. Custom fields are one `jsonb`
  column, `custom` (`line_custom` for document lines). Every custom field
  is in it, including fields hidden from some users in the application:
  whoever may read a company's report views reads all its custom values.
- Amounts are in the company's currency unless a column says otherwise
  (`txn_` columns, and invoice lines in the document's currency with
  `fx_rate`).
- Document views include every status; filter on `status` (`posted`,
  `closed`) for posted facts. Ledger views (`gl_entry`, `stock_movement`)
  hold posted entries only; a reversal is a row of its own.

## The reading role and per-company access

The kernel's migration creates `erpcraft_report`, a role that cannot log
in. It holds `USAGE` on the `report_vN` schemas and `SELECT` on their
views, and nothing else: no application table, no other schema.

Give each reporting tool its own login and the role:

```sql
CREATE ROLE bi_reader LOGIN PASSWORD '<a long random password>' IN ROLE erpcraft_report;
```

Then say which companies that login may see, as an erpcraft user with
`report_access:manage` for all companies:

```
report_access.grant   {"role_name": "bi_reader", "company_id": "<company id>"}
report_access.grant   {"role_name": "bi_group"}            # every company
report_access.revoke  {"role_name": "bi_reader", "company_id": "<company id>"}
report_access.list    {}
```

A login sees the companies granted to it and to every role whose rights it
inherits (`pg_has_role(..., 'USAGE')`), so a grant to a group role covers
all its members. Membership through a `NOINHERIT` role does not count.
`report_access.grant` refuses Postgres's own roles (`pg_*`),
`erpcraft_report` itself, and the role the application connects as. It
accepts a role that does not exist yet and says so in `warning`: the grant
takes effect once the role is created, so check the spelling. A role with no
grant sees no rows at all, not even items and parties. (Items and parties
belong to no company; a role that may see at least one company sees all of
them.) The views are `security_barrier` views: a condition the reader adds
cannot see rows the view filtered out. A superuser counts as a member of
every role and sees every company named in any grant, so do not report as
one.

### Several erpcraft databases on one server

Roles belong to the whole Postgres server (the cluster), not to one
database. `erpcraft_report` is one role for every erpcraft database on the
server, and so is every login you create. Company access is per database
(`report_access` is a table of each database), but a login that holds
`erpcraft_report` can connect to every database on the server that allows
it to, and read that database's report views for whatever companies are
granted to its name there. Keep reporting logins apart:

- name each login for its database (`bi_reader_prod`, `bi_reader_test`),
  and grant companies only in the database it belongs to; and
- take the connect right away where a login does not belong:
  `REVOKE CONNECT ON DATABASE <other database> FROM PUBLIC;` then
  `GRANT CONNECT ON DATABASE <other database> TO <its own logins>;`.

Better still, give each erpcraft installation a server of its own.

### When the migrating user may not create roles

On a managed database the application's user often may not `CREATE ROLE`.
The migration then goes on, logs a notice, and creates no role. Run this
once per erpcraft database, as a superuser (or as a role with `CREATEROLE`
that also owns the erpcraft schema):

```
psql "<admin connection to the erpcraft database>" -f deploy/reporting/report_role.sql
```

It creates `erpcraft_report` if missing and grants it every report view.
It also revokes `CREATE` on the schema `public` from every role
(`PUBLIC`): on Postgres 14 and older any login may create objects there.
The script is plain SQL with `search_path` set to `pg_catalog` and calls no
function of the erpcraft schema, since the application's user owns those
and could change what they do. It is safe to run again. Later migrations
grant their new views to the role themselves once it exists.

The view migrations of the modules need the kernel's reporting contract.
On a database whose kernel is behind its modules, the migrator holds them
back until the kernel's migration has run, in the same run (their scripts
say `-- erpcraft:requires kernel 34`). No SQL is kept in a table to run
later.

## Pointing a BI tool at a read replica

Reporting reads should not run on the primary that takes postings. Use a
Postgres streaming replica (physical replication):

1. Create the replica with your platform's tooling (a managed read
   replica, or `pg_basebackup -R` against the primary). Roles, grants,
   `report_access` and the views all replicate; nothing is set up on the
   replica itself.
2. Create the login and grant its companies on the **primary**, as above.
   They reach the replica within its replication lag.
3. Point the BI tool at the replica's host with that login, the erpcraft
   database name, and `sslmode=require` (or `verify-full`). Limit the
   tool to the schema `report_v1` if it asks.
4. On the replica, set `hot_standby_feedback = on`, or raise
   `max_standby_streaming_delay`, if long reports are cancelled by
   replication conflicts. Set a `statement_timeout` for the login
   (`ALTER ROLE bi_reader SET statement_timeout = '5min'`).
5. Allow only the BI host in the replica's `pg_hba.conf` (or firewall).

Logical replication into a separate warehouse works too. Either replicate
the application tables the views read and create the views there from the
migration files (`*/migrations/*_report_views.sql`), or copy the views'
rows on a schedule.

## Report files: CSV and XLSX

Any query command whose output has rows takes `format`:

```
POST /api/commands/gl.trial_balance
{"company_id": "...", "format": "csv"}

POST /api/commands/tax.report?format=xlsx
GET  /api/entities/item?format=csv
GET  /api/documents/sales_invoice?status=posted&format=xlsx
```

The answer is the file. Its `Content-Type` is `text/csv; charset=utf-8` or
the XLSX media type, and its `Content-Disposition` is `attachment;
filename="gl_trial_balance.csv"`. In `meta.describe`, each command's `rows`
says where its rows are in the output (null when it has none to give as a
file). Nested objects become columns named with a dot (`group.code`), and
arrays are written as JSON text. A command that has an input of its own
called `format` (an export with its own file formats) keeps it.

Over MCP, a tool with rows takes `format` too. The result is the usual
structured content, plus the file as an embedded resource
(`erpcraft://report/<file name>`, base64) that the client saves or passes
on.

CSV is safe to open in a spreadsheet. Text starting with `=`, `+`, `-`,
`@`, a tab or a carriage return is written after an apostrophe, so it is
shown and not run as a formula. Plain numbers such as `-12.50` are left as
they are. A spreadsheet set to another list separator (`;` in much of
Europe) splits each line at that separator and ignores quotes that do not
open a field, so text such as `a;=1+1` would put `=1+1` in a cell of its
own. The file therefore also puts an apostrophe before a formula character
that follows a `,` or `;` inside text (spaces between them allowed):
`a;'=1+1`. Quoting every cell would not prevent this. In XLSX, text is
always text and numbers are numbers.

A report file is at most 32 MiB. A larger one is refused with a message
to filter the report or page through it (`limit` and `offset` where the
command takes them). Over MCP the file travels in base64, and the encoded
size is what counts, so the raw file can be at most about 24 MiB there.
An XLSX sheet also holds at most 1,048,575 rows.
