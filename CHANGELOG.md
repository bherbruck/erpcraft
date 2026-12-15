# Changelog

What changed, by area, from the commit history (`python3 tools/changelog.py`). Upgrading between versions: see [docs/ops/UPGRADING.md](docs/ops/UPGRADING.md).

## 0.1.0 (unreleased)

103 commits, 2026-11-15 to 2026-11-25.

### Dependencies

- One crypto backend, post-quantum ready: sqlx (`tls-rustls-aws-lc-rs`) and lettre (`aws-lc-rs`) move off ring, so `ring` is no longer built. rustls gets `prefer-post-quantum`, so outbound HTTPS, Postgres TLS and SMTP offer hybrid X25519MLKEM768 first and fall back to X25519 or P-256/P-384. The SFTP client keeps russh 0.65's default, `mlkem768x25519-sha256` first with curve25519 and DH fallbacks. `deny.toml` (cargo-deny) allows only permissive licences, plus MPL-2.0 for cssparser and dtoa-short via ammonia, and bans ring, OpenSSL and native-tls (uncommitted, 2026-12-15)

### Admin UI

- Add Astryx UI spike (ui-astryx) (06f6515, 2026-11-18)
- Add @erpcraft/grid: headless Excel-style data grid (08165d8, 2026-11-18)
- Generate the Astryx UI from /api/meta (39eae01, 2026-11-18)
- Make @erpcraft/grid fully unstyled with render-prop slots (a58f138, 2026-11-18)
- Astryx UI: typed filter bar, mobile nav, smoke test (8b44c24, 2026-11-18)
- Astryx UI: self-hosted font, tablet nav, DecimalInput, compact errors (64c59a6, 2026-11-18)
- Astryx UI: lazy-load every route (c14aba2, 2026-11-18)
- Astryx UI: reports, approvals, printing, commands, views, palette (93cdcbb, 2026-11-18)
- Astryx UI: axe audit with zero violations (a7f9f1e, 2026-11-18)
- Astryx UI: parity with ui/ (53bc00c, 2026-11-18)
- Grid: toErpcraftQuery uses the new list conditions (8f9226e, 2026-11-18)
- Astryx UI: document lines on @erpcraft/grid (e412380, 2026-11-18)
- Astryx UI: lists on @erpcraft/grid in server mode (4469cf2, 2026-11-18)
- Astryx UI: editable line links, fitted widths, reports on the grid (53787b7, 2026-11-18)
- Add Astryx vs shadcn comparison for the UI decision (d29d024, 2026-11-18)
- Switch the admin UI to real shadcn/ui (5e6e2d6, 2026-11-18)
- Astryx UI: regenerate API types from the server (1cf142f, 2026-11-18)
- Admin UI: retake screenshots; sidebar starts closed below 1024px (eef85bd, 2026-11-18)
- Admin UI: regenerate API types, drop removed VAT category seed (1900946, 2026-11-18)
- Astryx UI: polish pass with Astryx's own agent guidance (7659f6b, 2026-11-18)
- Astryx UI: regenerate API types after the server upgrade (cc1e76c, 2026-11-18)
- Admin UI: shadcn Field, Checkbox, RadioGroup, toasts and date picker (daa6773, 2026-11-18)
- Grid: virtual columns for wide grids; Ctrl+Enter fills the selection (40e665f, 2026-11-18)
- Astryx UI: guidance-first rebuild of the sales order page (b6021ce, 2026-11-18)
- Admin UI: PDFs, sending documents, logo and mail settings, EDI inbox (392b45e, 2026-11-18)
- Admin UI: frontend-design polish (theme.css, IBM Plex Sans) (f32ad3d, 2026-11-18)
- Admin UI: the grid on lists and lines, one primary action, help behind ⓘ (6a014f0, 2026-11-25)
- Admin UI: payment runs, sites and locations, two-step transfers, delegation (a2d8663, 2026-11-25)
- Admin UI: lots and serial numbers on stock lines, lots on hand, lot trace (1af3a0e, 2026-11-25)

### Tax

- Support tax the buyer accounts for: reverse charge and use tax (74e5048, 2026-11-18)
- Propose a line's tax code from tax rules (1dc3dd3, 2026-11-18)
- E-invoices: VAT category per tax code; K, G and AE written correctly (74ed4ad, 2026-11-18)
- Tax: a group the buyer accounts for makes its components so; reversed adjustments stay adjustments (a8e1144, 2026-11-18)
- Tax by destination: US sales tax, Canada by province, EU One-Stop Shop (eb91c38, 2026-11-25)

### Electronic invoices and EDI

- Add payments, banking, assets, e-invoicing, party data and admin UI (4cfb393, 2026-11-18)
- EDI: decide the design; spike the X12 and EDIFACT format layer (8644556, 2026-11-18)
- EDI: keep the research; X12's licence as a constraint; SFTP before AS2 (1d51109, 2026-11-18)
- EDI phase 1: partners, the interchange log, 850 in, 997/999/TA1 out, proposal and draft (6d86c81, 2026-11-18)
- Write ZUGFeRD PDFs and send invoices in each customer's e-invoice format (7164c0f, 2026-11-18)
- EDI phase 2: the 855, 856 and 810 out, packing with SSCCs, shipping, 997s matched (6b25faa, 2026-11-18)
- EDI: fixes from the review of phase 1 (a92ba2c, 2026-11-18)
- EDI: drafts of one order number one at a time (78eeed7, 2026-11-25)
- The month scenario names the company of its EDI cross-references (3b17803, 2026-11-25)
- EDI 0003: drop the old xref indexes before copying partner-less references (5df884f, 2026-11-25)

### Accounting

- Add erpcraft kernel, general ledger and reference server (3118608, 2026-11-15)
- Close a year of monthly periods in one step (f9aa256, 2026-11-18)
- Use an exchange rate recorded the other way round (c6697b8, 2026-11-18)
- Refuse a year-end close over dates another close already covers (a3dad9c, 2026-11-18)
- Keep exchange rates to 18 places, so an inverse rate converts exactly (5947c3a, 2026-11-18)
- Intercompany: mirror sales to a sister company as drafts; balances of both sides (0181be9, 2026-11-18)
- Consolidation: a group's statements in one currency, intercompany eliminated (4c1c4b1, 2026-11-18)
- Month-end gaps: monthly periods, splitting a year, as-of open items, manufacturer templates (d33195a, 2026-11-25)
- Budgets by account, month and dimension; the cash flow statement (7c13797, 2026-11-25)

### Manufacturing and planning

- Absorb labor, machine time and overhead into production (7a842ed, 2026-11-18)
- Suggest what to buy or make from reorder rules (a0c9801, 2026-11-18)
- Draft production orders for what planning says to make (621c2f0, 2026-11-18)
- Add work centers and routings with actual time and variance (bce5f49, 2026-11-18)
- Refuse absorbed cost credited to a stock account (1d45381, 2026-11-18)
- Planning: drafts count as planned; the rule says buy or make (9287e7f, 2026-11-18)
- Review 7: routing cost never credits stock; net time decides variance (d1ab1a4, 2026-11-18)

### Inventory and warehousing

- Add stock ledger, inventory, purchasing and sales (b926e15, 2026-11-16)
- Add stock availability: committed, on order, in production (9942a11, 2026-11-18)
- Architecture: decide multi-site design (dimensions, location tree, transit) (f465059, 2026-11-18)
- Reserve stock for sales and production orders (5c0199e, 2026-11-18)
- Stock 0007: trigram indexes for finding items by part of code or name (a4c6300, 2026-11-18)
- Several sites: GL dimensions, sites and location tree, two-step transfers (de2c750, 2026-11-18)
- Availability shows what is reserved and what is free of reservations (8f9249d, 2026-11-18)
- Multi-site review fixes: warehouse guards, close short, rules by site (fe5f19b, 2026-11-18)
- Reservations: lock before checking, one lock order, never more than on hand (2a365bb, 2026-11-18)
- Lots and serial numbers, slice 1: the stock ledger, adjustments and transfers (dbe3a15, 2026-11-25)
- Lots and serial numbers, slice 2: receipts, deliveries, returns, production, traceability, the 856 (bb2d2d9, 2026-11-25)
- ARCHITECTURE: how the 856 carries lots (93cc19f, 2026-11-25)
- Physical inventory and cycle counts, ABC classes and a count schedule (a08f717, 2026-11-25)
- Units of measure: a stock unit per item, purchase and sales units by exact factor (dc775f2, 2026-11-25)

### Purchasing and payables

- Take a credit from a vendor without an invoice (52c7e85, 2026-11-18)
- Report returns that still await a credit note (7b20657, 2026-11-18)
- Sales 0013, purchasing 0014: indexes for party lists and summary sorts (77dc719, 2026-11-18)
- Payment runs: vendors paid in a batch, SEPA pain.001 and NACHA files, remittance by mail (380135d, 2026-11-25)

### Sales and receivables

- Credit a customer without an invoice (a5adef1, 2026-11-18)
- Collections: customer statements and dunning runs with letters by mail (6610622, 2026-11-25)
- Sales orders keep the customer's reference and requested date (bce40c0, 2026-11-25)
- Price lists: proposed prices on order lines, quantity breaks, groups, last price paid (b6a53bf, 2026-11-25)
- Sales quotes won into orders or lost; recurring invoices on a schedule (cff1cfa, 2026-11-25)

### Payments and banking

- Make invoices due in parts (f3dda82, 2026-11-18)
- Open items: read parts after the lock; lock terms when adding parts (f79c405, 2026-11-18)
- Payments: write off without money, credits and parts; hide open amounts (c94048b, 2026-11-18)

### Printing and mail

- Print on the letterhead, make PDFs on the server, send documents by email (0042238, 2026-11-18)
- Server CSP: allow data: images so a printed document shows its logo (1f0beef, 2026-11-18)
- Review 7: bound the logo, the PDF and mail (c47bf93, 2026-11-18)

### Platform

- Add list queries, record history, outbox delivery and UI guidelines (06c6993, 2026-11-16)
- License under Apache-2.0 (1739b7d, 2026-11-18)
- Keep the parties a document was posted with (1082ebe, 2026-11-18)
- List conditions: text tests, params, relative dates, time zone, summary fields (fb678ec, 2026-11-18)
- List sorting: choices in declared order, links by name, nulls first or last (1393433, 2026-11-18)
- Let an approver delegate their approvals for a span of days (e7ec9c6, 2026-11-18)
- Fill draft line figures in views and previews; lookups take limit (1692d55, 2026-11-18)
- Lists: plan each query with its values; sort id links through a join (b477de4, 2026-11-18)
- Kernel 0011: date index for document lists; find stale summaries by index (d09f828, 2026-11-18)
- Delegating approvals takes approval:delegate; limited tokens cannot (8fbfb89, 2026-11-18)
- Scenario: a month in the life of Ohio Widgets, with every ledger tied (0e8da8d, 2026-11-18)
- Ending a delegation keeps its record; delegation days are UTC days (51a9511, 2026-11-18)
- CommandSpec::redact: large inputs reach the audit log as a hash (fbe5480, 2026-11-25)
- Commands say when they are a record's primary action (bf5a9da, 2026-11-25)
- Kernel 0015: one handler path for every command run, approved runs included; the audit log keeps where each command came from (uncommitted, 2026-12-15)
- Kernel 0016, 0017, auth 0004: service principals (token-only users owned by a person, never administrators), client policies (allowed commands, page size, idempotency retention), token issue, rotation, listing and revocation, the policy name `actor` and the point `service.command`. `Actor` has two new fields, `principal` and `client`: code that builds an `Actor` literal must set them (uncommitted, 2026-12-15)
- Kernel 0018: external keys. `$external` references resolve anywhere in an input, `$external_key` makes a create happen once (200 and `Erpcraft-Existing: true` over REST, `existing` over MCP), and `external_key.bind`, `.lookup` and `.list`. `Outcome::existing` now means a record that existed; an idempotent replay is `Outcome::replayed` (uncommitted, 2026-12-15)
- `POST /api/entities/{entity}` and `POST /api/documents/{doc_type}` answer 202 when the create waits for approval, as `/api/commands` does; they answered 201 (uncommitted, 2026-12-15)
- EDI SFTP pins its key exchanges: mlkem768x25519-sha256 first, then curve25519-sha256, then the classic groups (uncommitted, 2026-12-15)
- Kernel 0020: schedules. A command run on a cron expression in a time zone as a named user (usually a service principal), through the same executor as any command, audited with origin `schedule:<id>`; `schedule.create`, `.update`, `.delete`, `.list`, `.runs`, `.run_now`, `.defaults`, `.install_default` (permission `schedule:manage`). One run per due time across servers (`FOR NO KEY UPDATE SKIP LOCKED`, idempotency key `schedule:<id>:<due time>`), missed due times folded into one run, a user who may not act is `skipped`, a run sent to approval is `approval`. `Module::schedules()` offers defaults, installed inactive without a user (recurring invoices daily, planning's purchase orders nightly, both per company). `ERPCRAFT_SCHEDULER=off` turns it off on one server. `maintenance::Retention` has a new field, `schedule_run_hours` (90 days), and `Cleaned` a new `schedule_runs`: a `Retention` literal needs `..Retention::default()` (uncommitted, 2026-12-15)
- Kernel 0019: payloads and queues. `Module::payload_channels()` declares the channels files arrive on (permission, largest size, media types); `payload.store` keeps a file byte for byte with its sha256, one payload per channel and company (or per sender with no company), immutable, never in the audit log or the events (a hash instead), and its event `payload.store` carries the channel and id for the module's subscriber (`payload::of_event`, `payload::content`); `payload.get`, `.list`, `.content`, `.purge` (old files of no company that no queue item points to, `payload:purge`). `Module::queues()` declares queues with a read and a close permission; modules open items with `queue::open` (reopened under the same key with fresh findings) and close them with `queue::close`; people use `queue.list`, `.get`, `.assign`, `.dismiss`, filtered to the queues they may read for their companies. Both are listed in `meta.describe` (`payload_channels`, `queues`); `Description` has these two new fields (uncommitted, 2026-12-15)
- Client policy limits are applied over HTTP and MCP: `requests_per_minute`/`burst` and `max_concurrent` answer 429 with `Retry-After`, `allowed_cidrs` answers 403 and fails closed when the peer's address is not known, recorded as `auth_event` `client_refused` once a minute per client. `ERPCRAFT_TRUSTED_PROXIES` names the proxies whose `X-Forwarded-For` is believed; the server now serves with the peer's address. Limits are per server process (uncommitted, 2026-12-15)
- `POST /api/batch` and `command::execute_batch`: up to 500 commands, each in its own transaction with origin `batch:<index>`, item keys `<key>#<index>`, `stop_on_error`, at a rate cost of one request per item (uncommitted, 2026-12-15)
- `CommandSpec::listed_when`: a command is offered in `access.commands` and as an MCP tool only to a caller it is of use to; `payload.*` needs a declared channel's permission, `queue.*` a declared queue's read permission (uncommitted, 2026-12-15)
- Fixes from review: a schedule keeps the scopes of the credential that set it up (kernel 0021) and its runs are capped by them, and a scoped token runs now only a schedule set up with the same scopes; commands with a redacted output are not scheduled; `key_systems` narrows as a list where none means none; only an administrator gives a service principal attributes at creation; the owner of a service principal does not decide its requests, nor through a delegate; a key in use is refused in the words of any duplicate, on create and on bind; a service principal with no policy binds keys in no system; `X-Forwarded-For` is read from the right up to the first untrusted hop, ignoring what lies to its left (uncommitted, 2026-12-15)
- Kernel 0022: wires (#11). `wire.create/update/delete/list/get/runs/retry/test`: when an outbox topic happens, run a command, after commit, from the kernel subscriber `wires`, as a named user capped by the scopes of the credential that set the wire up, with origin `wire:<id>`. A CEL condition over `event`, a mapping (`{"from": path}` or `{"expr": cel}` per input field) over a fixed input, a run log (`wire_run`, one row per wire and event, so one run per event however many workers deliver it; idempotency key `wire:<id>:<event>`). Passing failures retry through the outbox (5 attempts); others are `failed` at once, open an item in the queue `kernel.wires`, and `wire.retry` runs them again. Loop protection: `Origin::Wire {id, event, chain}`, the command's event carries `cause`, a wire already in the chain is `refused`, chains stop at 8. `wire.test` maps a sample event and previews the command (uncommitted, 2026-12-15)
- Zones and optional modules (#11). `Module::zone()` (ledger by default, or silo), `Module::optional_dependencies()`, `Registry::has_command/has_module/zone_of`. `module.disable/enable/status`: a silo-zone module turned off for a company refuses its commands that change something for that company (409), keeps its records readable, and its subscribers and the wires that run its commands pass that company's events by; ledger-zone modules cannot be turned off (uncommitted, 2026-12-15)
- Published event list (#11): `meta.describe` lists `events` (one per command that changes something, plus what modules declare with `Module::events()` and publish with `Ctx::publish`, with payload schema, emitting commands and stability), the `event_envelope` schema and the `event_promise` of what may change. A test fails when a silo-zone module uses another module's crate or names another module's tables in its SQL (uncommitted, 2026-12-15)
- Kernel 0024: attachments (#2). `attachment.add/remove/list/content/purge`: files on any record of an entity or a document, stored as payloads on the channel `attachment` (hashed, immutable, once per company, at most 16 MiB), read with the right to read the record and added or removed with the right to update it; removing hides the link, and `attachment.purge` (`attachment:purge`) deletes bytes no link has shown for 7 days or more (uncommitted, 2026-12-15)
- Acting person (#2): a service principal (a shared device) names the person at it with `Erpcraft-Acting-Person: <their credential>` over HTTP, the event stream and MCP; the actor then holds only what both hold (`Actor::acting`, checked in every permission, row filter, field and client-policy check), and the audit log keeps the person in `acting_user_id` (`audit.list`/`.history` show it). Client policy `require_acting_person`. `Actor` has a new field, `acting`: code that builds an `Actor` literal must set it (`None`); `ClientPolicy` has `require_acting_person` (uncommitted, 2026-12-15)
- Live updates (#2): `GET /api/events/stream`, server-sent events from the outbox, each shown only to a reader who may read a record it touched and naming only those records (no payload); filters `resource`, `record_id`, `topic`; resume with `Last-Event-ID`; admitted through the client-policy gate and holding a place in flight while open; closed when the credential stops working. Outbox events are linked to their command's audit record (`outbox_event.audit_id`) by triggers. Offline devices' event ids need nothing new: `$external_key` for creates, `Idempotency-Key` with the device's `idempotency_hours` for the rest (uncommitted, 2026-12-15)
- Kernel 0023: custom fields and saved views (#15, #2). `custom_field.create/update/hide/list` (`custom_field:manage`): text, number with unit, money, date, choice, yes/no, link and computed (CEL) fields on entities, document headers and document lines, with required, default, help, CEL validation, read and write permissions and an optional expression index built concurrently by the job `custom_field.indexes`. Values are kept in `custom` (`jsonb`, added to every entity table by `Kernel::migrate`; `document.custom`, `document.line_custom`), read and written under `custom`, filtered and sorted as `custom.<name>`, read by conditions as `record.custom.<name>` and by policy rules as `facts.custom.<name>`, shown in print templates and `meta.describe` (`custom_fields`); role field rules name them as `custom` or `custom.<name>`. Definitions reload on every server within a second without a restart. `view.save/list/delete/set_default`: saved list views (table, board by state, calendar by date), private or shared with roles (`view:share`), with a default per person or role. `Description` has a new field `custom_fields`; `DocumentQuery` has a new field `custom`; `Document` has a new field `custom` (`#[sqlx(skip)]`); `document::create_with` and `update_with` take custom values (uncommitted, 2026-12-15)
- Kernel 0027, custom field fixes from review: filtering by a custom link to a record the reader may not read matches nothing (as a missing id does), and a `where` names a link field only for a reader who reads its whole target; a `validation` reads only what the writer may read (plus the value written); the index of a document type's field is partial (`WHERE doc_type = ...`) and a non-partial one is rebuilt; a failing index build is dropped at once and backs off exponentially (30 s doubling, at most a day), with `index_error` and `index_retry_at` on the definition for managers (uncommitted, 2026-12-15)
- Kernel 0026, wire and live update fixes from review: a device acting for a person creates, changes, tests and retries no wire, and creates, changes, runs now and installs no schedule (403; `scheduler::no_acting`), and `may_run_as` uses `Actor::is_full_admin`; a wire runs only on events whose records its user may read (or, for an event of no record, whose command it could run), else leaves no trace; `wire.runs` and `wire.retry` show a run's event, input, error and note only to `wire:manage` and to readers who may see the event (`WireRun::withheld` otherwise); the cause of an event is carried on by the commands module subscribers run (`command::with_cause`, `command::cause_of`) and through approvals (`approval_request.cause`), carries `root_event_id`, and caps one change at `wire::MAX_RUNS_PER_ROOT` (50) runs and one event at `wire::MAX_FANOUT` (20) wires; a wire does not run `schedule.*`; `Origin::Wire` has a new field `root`; runs are claimed (`claim`, `claimed_until`) instead of locked across the command; stored scopes that cannot be read fail closed for wires and schedules (`scheduler::stored_scopes`); a waiting run of a deactivated wire becomes `skipped`; `maintenance::Retention` has `wire_run_hours` (90 days) and `Cleaned` has `wire_runs`; a module turned off is found by the record's company before the input's, by `resource`/`record_id` too (`attachment.add`, external keys), and a change of no company is refused while any company has it off; the event stream resumes at most a day back (`live::MAX_RESUME`) and pauses between batches when behind (uncommitted, 2026-12-15)
- Kernel 0025, acting person fixes from review: an approval request keeps the person a device acted for (`approval_request.acting_user_id`, `acting_scopes`) and neither the device nor the person decides it, either way round; qualifying at a device takes both, the person's role and scopes included; the approved run is the device acting for the person again (a device with `require_acting_person` can run it) and its audit row and event carry `acting_user_id`; stored scopes that cannot be read refuse the run. `Actor::is_full_admin()` (device and person both administrators) and `Actor::parties()` are new, and administrator shortcuts use `is_full_admin()`. Idempotency keys are the device's and the person's (`idempotency_key.acting_user_id`, unique per `(user_id, acting_user_id, key)` in place of the primary key); keys from before name no person. `Gate::admit` applies the acting person's client policy too (addresses, rate, requests in flight; `Permit` holds both places). An outbox event uses up the audit id it takes, so events written after an approved run's audit row link to their own command's (uncommitted, 2026-12-15)
- MCP `tools/list` pages hold 100 tools (`erpcraft_mcp::TOOLS_PAGE_SIZE`), so what an everyday role may run fits on one page; `wire.test` takes `try_command` where it took `preview`, since a query takes no preview flag of its own (uncommitted, 2026-12-15)
