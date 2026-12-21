//! Commands: the only way business state changes or is queried.
//!
//! HTTP, MCP and the UI all call [`execute`]. It wraps the command's handler
//! in one database transaction and adds what every command needs:
//! authorization, idempotency, the audit record and the outbox event.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use erpcraft_core::{Error, Result, new_id};
use erpcraft_db::{PgConnection, PgPool};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::Kernel;
use crate::authz::{Actor, Target};
use crate::registry::CommandEntry;

/// What a command handler works with. `conn` is the command's transaction.
pub struct Ctx<'a> {
    pub conn: &'a mut PgConnection,
    pub actor: &'a Actor,
    pub kernel: &'a Kernel,
    /// Name of the command being run.
    pub command: &'a str,
    pub(crate) changed: bool,
    pub(crate) touched: Subjects,
    /// The active policy rules of a company, read once per command: a
    /// posting asks several points, and each asked them anew before.
    pub(crate) policy_rules: crate::policy::RuleCache,
    /// Bodies of documents loaded in this command, by id and version, so
    /// that the view at the end does not load again what the summary just
    /// read. See [`crate::document::refresh_summary`].
    pub(crate) bodies: std::collections::HashMap<(Uuid, i32), Value>,
    /// The caller asked for a document's header and summary only.
    pub(crate) view: View,
    /// What an approval rule needs, or what was approved for this run.
    /// See [`crate::approval`].
    pub(crate) approval: crate::approval::Slot,
    /// Where the command came from. See [`Origin`].
    pub(crate) origin: Origin,
    /// The run is a preview, or a trial run whose work is rolled back. See
    /// [`Ctx::is_preview`].
    pub(crate) preview: bool,
    /// What the command changed, field by field. See [`crate::changes`].
    pub(crate) changes: crate::changes::Changes,
}

impl<'a> Ctx<'a> {
    /// Where the command being run came from: the API, MCP, an approval
    /// and so on.
    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    /// The command runs as a preview: its transaction is rolled back and
    /// nothing it did stays. A handler whose work leaves the system (a
    /// call to another system, a message) must not send it when this is
    /// true. Also true for the trial runs that find what blocks a step
    /// (`document.blockers`). Read-only commands are never previews.
    pub fn is_preview(&self) -> bool {
        self.preview
    }

    /// Nothing this run does will stay: it is a preview or a trial run
    /// (see [`Ctx::is_preview`]), or a policy point has already asked for
    /// approval, so the executor will roll the run back and keep a request
    /// instead. Work that leaves the system (a call to another system, a
    /// message, a label sent to a printer) must check this, not
    /// [`Ctx::is_preview`], right before it goes out, and should go out
    /// as late in the handler as it can: a point that asks after it went
    /// out cannot take it back. Work queued in the transaction (the
    /// outbox, a queued job) needs no check, since the rollback drops it.
    pub fn is_trial(&self) -> bool {
        if self.preview {
            return true;
        }
        let slot = self.approval.lock();
        slot.collecting && !slot.needed.is_empty()
    }

    /// A context for work the server does on its own, outside any command
    /// a caller ran: nothing is audited or published for it.
    pub(crate) fn internal(
        conn: &'a mut PgConnection,
        actor: &'a Actor,
        kernel: &'a Kernel,
        command: &'a str,
    ) -> Self {
        Ctx {
            conn,
            actor,
            kernel,
            command,
            changed: false,
            touched: Subjects::new(),
            policy_rules: Default::default(),
            bodies: Default::default(),
            view: View::Full,
            approval: Default::default(),
            origin: Origin::default(),
            preview: false,
            changes: Default::default(),
        }
    }

    /// The records this context touched, taken out of it.
    pub(crate) fn take_touched(&mut self) -> Subjects {
        std::mem::take(&mut self.touched)
    }
}

/// The records a command touched, as `(resource, id)`.
pub(crate) type Subjects = BTreeSet<(String, Uuid)>;

/// A point a command can return to: a part of its work that may fail on
/// its own, such as one template of a run, without failing the rest. See
/// [`Ctx::savepoint`].
#[must_use = "release the savepoint or roll back to it"]
pub struct Savepoint {
    name: String,
    touched: Subjects,
    changed: bool,
    changes: crate::changes::Changes,
}

impl Ctx<'_> {
    /// Mark a point in the command's transaction to roll back to. What the
    /// context keeps beside the database (the records it touched, the
    /// bodies it read) is kept with it.
    pub async fn savepoint(&mut self) -> Result<Savepoint> {
        let name = format!("part_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("SAVEPOINT {name}"))
            .execute(&mut *self.conn)
            .await?;
        Ok(Savepoint {
            name,
            touched: self.touched.clone(),
            changed: self.changed,
            changes: self.changes.clone(),
        })
    }

    /// Keep what was done since the savepoint.
    pub async fn release(&mut self, point: Savepoint) -> Result<()> {
        sqlx::query(&format!("RELEASE SAVEPOINT {}", point.name))
            .execute(&mut *self.conn)
            .await?;
        Ok(())
    }

    /// Undo what was done since the savepoint, in the database and in the
    /// context: a record touched since is no longer named in the audit.
    pub async fn roll_back_to(&mut self, point: Savepoint) -> Result<()> {
        sqlx::query(&format!("ROLLBACK TO SAVEPOINT {}", point.name))
            .execute(&mut *self.conn)
            .await?;
        sqlx::query(&format!("RELEASE SAVEPOINT {}", point.name))
            .execute(&mut *self.conn)
            .await?;
        self.touched = point.touched;
        self.changed = point.changed;
        self.changes = point.changes;
        self.bodies.clear();
        Ok(())
    }
}

impl Ctx<'_> {
    /// Publish an event of the module's own, besides the command's: an
    /// `edi.send_failed` that a webhook or a subscriber can react to. It is
    /// written in the command's transaction, so it goes out only if the
    /// command commits. The topic is `module.event`; the payload says what
    /// happened, never a secret.
    pub async fn publish(&mut self, topic: &str, payload: Value) -> Result<()> {
        if !topic.contains('.') || !topic.split('.').all(crate::registry::is_ident) {
            return Err(Error::internal(format!(
                "event topic '{topic}' is not module.event"
            )));
        }
        sqlx::query("INSERT INTO outbox_event (id, topic, payload) VALUES ($1, $2, $3)")
            .bind(new_id())
            .bind(topic)
            .bind({
                let mut event =
                    json!({ "event": topic, "user_id": self.actor.user_id, "payload": payload });
                if let Some(cause) = cause_of(&self.origin) {
                    event["cause"] = cause;
                }
                event
            })
            .execute(&mut *self.conn)
            .await?;
        Ok(())
    }

    /// Declare that this run changed nothing, for example because it
    /// repeated a command that had already taken effect. No outbox event is
    /// published for it, so subscribers see each change once.
    pub fn no_change(&mut self) {
        self.changed = false;
    }

    /// Note that this command creates, changes or acts on a record, so the
    /// command appears in that record's history. `resource` is an entity
    /// name, a document type, or `user`. The kernel's own functions for
    /// entities and documents already do this.
    pub fn touch(&mut self, resource: &str, id: Uuid) {
        self.touched.insert((resource.to_owned(), id));
    }

    /// Fail unless the actor holds `permission` for `company_id`, whatever
    /// the record. Rules with a condition cannot be decided this way and
    /// count against the actor; use [`Ctx::require_on`] when there is a
    /// record.
    pub fn require(&self, permission: &str, company_id: Uuid) -> Result<()> {
        self.actor.require(permission, company_id)
    }

    /// Fail unless the actor holds `permission` for this record of
    /// `company_id`.
    pub fn require_on(&self, permission: &str, company_id: Uuid, record: &Value) -> Result<()> {
        self.actor
            .require_on(permission, Target::Company(company_id), record)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    /// `subject.action`, for example `journal_entry.post`.
    pub name: &'static str,
    pub description: &'static str,
    /// The actor must hold this for at least one company before the handler
    /// runs. The handler still checks it against the company of the records
    /// it touches. `None` when the permission depends on the input.
    pub permission: Option<&'static str>,
    /// A query: changes nothing, so it is not audited.
    pub read_only: bool,
    /// Input or output holds secrets: neither is written to the audit log,
    /// the outbox or the idempotency table.
    pub sensitive: bool,
    /// See [`CommandSpec::redact`].
    pub redact: &'static [&'static str],
    /// See [`CommandSpec::redact_output`].
    pub redact_output: bool,
    /// See [`CommandSpec::no_preview`].
    pub no_preview: bool,
    /// See [`CommandSpec::max_input_bytes`].
    pub max_input_bytes: Option<usize>,
    /// See [`CommandSpec::label`].
    pub label: Option<&'static str>,
    /// See [`CommandSpec::resource`].
    pub resource: Option<&'static str>,
    /// See [`CommandSpec::target`].
    pub target: Option<bool>,
    /// See [`CommandSpec::from_states`].
    pub from_states: &'static [&'static str],
    /// See [`CommandSpec::destructive`].
    pub destructive: bool,
    /// See [`CommandSpec::primary_when`].
    pub primary_when: Option<PrimaryWhenSpec>,
    /// See [`CommandSpec::report`].
    pub report: Option<&'static str>,
    /// See [`CommandSpec::creates`].
    pub creates: Option<&'static str>,
    /// See [`CommandSpec::listed_when`].
    pub listed_when: Option<ListedWhen>,
    /// See [`CommandSpec::personal`].
    pub personal: bool,
    /// See [`CommandSpec::rows`].
    pub rows: Option<&'static str>,
}

/// Whether a command is of use to an actor at all, given what the modules
/// declared: see [`CommandSpec::listed_when`].
pub type ListedWhen = fn(&crate::Registry, &Actor) -> bool;

impl CommandSpec {
    /// A command that changes state.
    pub const fn action(name: &'static str, description: &'static str) -> Self {
        CommandSpec {
            name,
            description,
            permission: None,
            read_only: false,
            sensitive: false,
            redact: &[],
            redact_output: false,
            no_preview: false,
            max_input_bytes: None,
            label: None,
            resource: None,
            target: None,
            from_states: &[],
            destructive: false,
            primary_when: None,
            report: None,
            creates: None,
            listed_when: None,
            personal: false,
            rows: None,
        }
    }

    /// A command that only reads.
    pub const fn query(name: &'static str, description: &'static str) -> Self {
        let mut spec = CommandSpec::action(name, description);
        spec.read_only = true;
        spec
    }

    pub const fn permission(mut self, permission: &'static str) -> Self {
        self.permission = Some(permission);
        self
    }

    /// Offer the command (in `meta.describe`'s `access.commands` and as an
    /// MCP tool) only to an actor for whom `listed` holds, beyond holding
    /// its permission: for a command that works only on what modules
    /// declare, such as a queue's items, and is of no use to someone who
    /// may use none of it. Running it is still checked as always.
    pub const fn listed_when(mut self, listed: ListedWhen) -> Self {
        self.listed_when = Some(listed);
        self
    }

    /// The command changes what is the caller's own and no company's: their
    /// preferences, where they are reached. A module turned off for a
    /// company does not refuse it unless its input names that company
    /// (`company_id`); see [`crate::zone`].
    pub const fn personal(mut self) -> Self {
        self.personal = true;
        self
    }

    pub const fn sensitive(mut self) -> Self {
        self.sensitive = true;
        self
    }

    /// Top-level input fields too large to keep, such as a file's content:
    /// the audit log and the outbox hold `{sha256, bytes}` of each instead
    /// of its value; for a field named `*_base64`, of the bytes it decodes
    /// to. Unlike [`CommandSpec::sensitive`], the rest of the
    /// input is kept, and the idempotency key still compares the whole
    /// input, so different contents are different requests.
    pub const fn redact(mut self, fields: &'static [&'static str]) -> Self {
        self.redact = fields;
        self
    }

    /// The output is a file or holds what must not travel further, such
    /// as a full tax number: the outbox holds `{sha256, bytes}` of it in
    /// its place (the input is kept as given), and an idempotency key is
    /// not taken, because the table of keys would have to keep the output
    /// to replay it. The audit log never holds an output.
    pub const fn redact_output(mut self) -> Self {
        self.redact_output = true;
        self
    }

    /// A preview is refused. For a command whose output leaves the system
    /// when it is returned, such as an export file: a preview would hand
    /// it out and roll back the record that it was made.
    pub const fn no_preview(mut self) -> Self {
        self.no_preview = true;
        self
    }

    /// The largest request body the command takes, in bytes, when that is
    /// more than [`DEFAULT_MAX_INPUT_BYTES`]: a command that takes a file.
    /// The command still checks the size of what it was given.
    pub const fn max_input_bytes(mut self, bytes: usize) -> Self {
        self.max_input_bytes = Some(bytes);
        self
    }

    /// What a button or a menu entry for the command says. Without it the
    /// label is made from the action in the name: "Post" for
    /// `journal_entry.post`, "Close short" for `purchase_order.close_short`.
    pub const fn label(mut self, label: &'static str) -> Self {
        self.label = Some(label);
        self
    }

    /// The entity or document type the command is about, when that is not
    /// the part of its name before the dot.
    pub const fn resource(mut self, resource: &'static str) -> Self {
        self.resource = Some(resource);
        self
    }

    /// Whether the command acts on one record of its resource, named by
    /// the input `id`, so that an interface can offer it on that record.
    /// Without this, it does if its resource is an entity or a document
    /// type and its input has an `id`.
    pub const fn target(mut self, target: bool) -> Self {
        self.target = Some(target);
        self
    }

    /// For a command on a document, or on an entity with a state field
    /// (see [`crate::EntityMeta::state_field`]): the states it applies
    /// from. In any other state it is refused, or returns the record
    /// unchanged, so an interface need not offer it.
    pub const fn from_states(mut self, states: &'static [&'static str]) -> Self {
        self.from_states = states;
        self
    }

    /// The command takes something back or away: it reverses, cancels or
    /// deletes. An interface should make that plain and ask first.
    pub const fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }

    /// When the command is the one an interface should put first on a
    /// record: in one of these states, and with a collection of the
    /// document empty or not. See [`PrimaryWhenSpec`].
    pub const fn primary_when(mut self, when: PrimaryWhenSpec) -> Self {
        self.primary_when = Some(when);
        self
    }

    /// The command creates a document of this type and returns it: the
    /// receipt that follows from an order, for example. An interface goes
    /// to the new document instead of staying on the one it started from.
    pub const fn creates(mut self, doc_type: &'static str) -> Self {
        self.creates = Some(doc_type);
        self
    }

    /// The command is a report: a query whose result is worth a page of
    /// its own, under this title.
    pub const fn report(mut self, title: &'static str) -> Self {
        self.report = Some(title);
        self
    }

    /// Where the rows of a query's output are, as a dotted path (`rows`,
    /// `aging.lines`; `""` for an output that is itself an array): what
    /// `format: "csv" | "xlsx"` writes as a file. Without it, a query's
    /// rows are its output when that is an array, else its only top-level
    /// array field. See [`crate::tabular`].
    pub const fn rows(mut self, path: &'static str) -> Self {
        self.rows = Some(path);
        self
    }
}

/// The largest request body a command takes unless it declares more
/// ([`CommandSpec::max_input_bytes`]).
pub const DEFAULT_MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;

/// See [`CommandSpec::primary_when`]: the command is the primary action
/// on a record in one of `states` (any state when empty), when the
/// collection `empty` names has no rows and the one `not_empty` names has
/// some. An interface takes the first command of a record that matches,
/// else its first command that is not destructive.
#[derive(Debug, Clone, Copy)]
pub struct PrimaryWhenSpec {
    pub states: &'static [&'static str],
    pub empty: Option<&'static str>,
    pub not_empty: Option<&'static str>,
}

impl PrimaryWhenSpec {
    pub const fn states(states: &'static [&'static str]) -> Self {
        PrimaryWhenSpec {
            states,
            empty: None,
            not_empty: None,
        }
    }

    pub const fn empty(mut self, collection: &'static str) -> Self {
        self.empty = Some(collection);
        self
    }

    pub const fn not_empty(mut self, collection: &'static str) -> Self {
        self.not_empty = Some(collection);
        self
    }
}

/// See [`CommandSpec::primary_when`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct PrimaryWhen {
    /// The states of the record it is primary in; any state when empty.
    pub states: Vec<String>,
    /// A collection of the document that must have no rows.
    pub empty: Option<String>,
    /// A collection of the document that must have rows.
    pub not_empty: Option<String>,
}

/// What kind of thing a command's resource is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Entity,
    Document,
}

/// See [`CommandSpec::report`].
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReportMeta {
    pub title: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct CommandMeta {
    pub name: String,
    pub module: String,
    /// What a button for the command says.
    pub label: String,
    pub description: String,
    /// What the command is about: by default the part of the name before
    /// the dot.
    pub resource: String,
    /// Whether `resource` is an entity or a document type. `None` when it
    /// is neither, as for `gl` in `gl.trial_balance`.
    pub resource_kind: Option<ResourceKind>,
    /// The part of the name after the dot.
    pub action: String,
    /// The command acts on one record of `resource`, named by the input
    /// `id`.
    pub target: bool,
    /// For a command on a document, or on an entity with a state field:
    /// the states it applies from, values of the document's state or of
    /// the entity's `state_field`. Empty when the command does not depend
    /// on a state.
    pub from_states: Vec<String>,
    /// The command reverses, cancels or deletes.
    pub destructive: bool,
    /// When an interface should make the command a record's primary
    /// action: the first command whose condition matches. Without one
    /// matching, the first command that is not destructive.
    pub primary_when: Option<PrimaryWhen>,
    /// Set when the command is a report to show as a page.
    pub report: Option<ReportMeta>,
    /// Set when the command creates a document of this type and returns
    /// it, as the commands do that draft the next document from one that
    /// exists.
    pub creates: Option<String>,
    pub permission: Option<String>,
    pub read_only: bool,
    /// Whether a call may ask for a preview. A command whose output leaves
    /// the system when it is returned (an export file) may not.
    pub previewable: bool,
    #[serde(skip)]
    pub sensitive: bool,
    /// See [`CommandSpec::redact_output`].
    #[serde(skip)]
    pub redact_output: bool,
    /// See [`CommandSpec::redact`].
    #[serde(skip)]
    pub redact: &'static [&'static str],
    /// The largest request body the command takes, in bytes.
    pub max_input_bytes: usize,
    /// JSON Schema of the input.
    pub input_schema: Value,
    /// JSON Schema of the output.
    pub output_schema: Value,
    /// What the declaration said about `target`, until the registry
    /// settles it.
    #[serde(skip)]
    pub(crate) declared_target: Option<bool>,
    /// See [`CommandSpec::listed_when`].
    #[serde(skip)]
    pub listed_when: Option<ListedWhen>,
    /// See [`CommandSpec::personal`].
    #[serde(skip)]
    pub personal: bool,
    /// Where the rows of the output are, as a dotted path (`""` for the
    /// output itself), when the command can return them as a file: such a
    /// command takes `format`, `csv` or `xlsx`, over HTTP and MCP. Null
    /// when it cannot. See `docs/reporting.md`.
    pub rows: Option<String>,
}

impl CommandMeta {
    /// Whether to offer the command to `actor`: it holds the command's
    /// permission for some company, its client policy allows the command,
    /// and the command's [`CommandSpec::listed_when`] holds.
    pub fn offered_to(&self, registry: &crate::Registry, actor: &Actor) -> bool {
        self.permission.as_deref().is_none_or(|p| actor.can_any(p))
            && actor.may_run(&self.name)
            && self
                .listed_when
                .is_none_or(|listed| listed(registry, actor))
    }

    /// The command's name as an MCP tool.
    pub fn tool_name(&self) -> String {
        self.name.replace('.', "_")
    }
}

/// Give every property of an input a title, unless its type states one:
/// "Company" for `company_id`, "Doc date" for `doc_date`. A form can then
/// label every input; the description, where there is one, says more.
fn titled(mut schema: Value) -> Value {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for (name, property) in properties {
            let Some(property) = property.as_object_mut() else {
                continue;
            };
            let title = match name.as_str() {
                "id" => "ID".to_owned(),
                other => crate::registry::humanize(other.strip_suffix("_id").unwrap_or(other)),
            };
            property.entry("title").or_insert(Value::String(title));
        }
    }
    schema
}

/// [`titled`] for every object anywhere in a schema, its definitions
/// included: the columns of a report's rows get a heading each.
pub(crate) fn titled_throughout(schema: Value) -> Value {
    let mut schema = titled(schema);
    match &mut schema {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                // Property names are not schemas; their schemas are.
                if key == "properties" {
                    if let Value::Object(properties) = value {
                        for property in properties.values_mut() {
                            *property = titled_throughout(std::mem::take(property));
                        }
                    }
                } else {
                    *value = titled_throughout(std::mem::take(value));
                }
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                *item = titled_throughout(std::mem::take(item));
            }
        }
        _ => {}
    }
    schema
}

/// A business operation with typed input and output.
#[async_trait]
pub trait Command: Send + Sync + 'static {
    type Input: DeserializeOwned + JsonSchema + Send + 'static;
    type Output: Serialize + JsonSchema + Send + 'static;

    fn spec(&self) -> CommandSpec;

    async fn run(&self, ctx: &mut Ctx<'_>, input: Self::Input) -> Result<Self::Output>;
}

/// A [`Command`] with its types erased, as the registry stores it.
#[async_trait]
pub trait DynCommand: Send + Sync + 'static {
    fn meta(&self) -> CommandMeta;

    async fn run_json(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value>;
}

struct Erased<C>(C);

#[async_trait]
impl<C: Command> DynCommand for Erased<C> {
    fn meta(&self) -> CommandMeta {
        let spec = self.0.spec();
        let (subject, action) = spec.name.split_once('.').unwrap_or((spec.name, ""));
        let schema = |schema: schemars::Schema| {
            serde_json::to_value(schema).unwrap_or_else(|_| json!({"type": "object"}))
        };
        let mut meta = CommandMeta {
            name: spec.name.into(),
            module: String::new(),
            label: spec
                .label
                .map_or_else(|| crate::registry::humanize(action), Into::into),
            description: spec.description.into(),
            resource: spec.resource.unwrap_or(subject).into(),
            resource_kind: None,
            action: action.into(),
            target: false,
            from_states: spec.from_states.iter().map(|s| (*s).into()).collect(),
            destructive: spec.destructive,
            primary_when: spec.primary_when.map(|w| PrimaryWhen {
                states: w.states.iter().map(|s| (*s).into()).collect(),
                empty: w.empty.map(Into::into),
                not_empty: w.not_empty.map(Into::into),
            }),
            report: spec.report.map(|title| ReportMeta {
                title: title.into(),
            }),
            creates: spec.creates.map(Into::into),
            permission: spec.permission.map(Into::into),
            read_only: spec.read_only,
            previewable: !spec.read_only && !spec.no_preview,
            sensitive: spec.sensitive,
            redact_output: spec.redact_output,
            redact: spec.redact,
            personal: spec.personal,
            max_input_bytes: spec
                .max_input_bytes
                .unwrap_or(DEFAULT_MAX_INPUT_BYTES)
                .max(DEFAULT_MAX_INPUT_BYTES),
            input_schema: titled(schema(schemars::schema_for!(C::Input))),
            // As the output is written, not as it would be read: a decimal
            // is always a string on the way out.
            output_schema: {
                let output = schema(
                    schemars::generate::SchemaSettings::default()
                        .for_serialize()
                        .into_generator()
                        .into_root_schema_for::<C::Output>(),
                );
                // A report is shown as a table: every column has a heading.
                if spec.report.is_some() {
                    titled_throughout(output)
                } else {
                    output
                }
            },
            declared_target: spec.target,
            listed_when: spec.listed_when,
            rows: None,
        };
        // A command with an input of its own called `format` (an export
        // that writes a file of its own) keeps it.
        let own_format = meta
            .input_schema
            .get("properties")
            .is_some_and(|p| p.get("format").is_some());
        meta.rows = match spec.rows {
            _ if own_format => None,
            Some(path) => Some(path.to_owned()),
            None if spec.read_only => crate::tabular::infer_rows(&meta.output_schema),
            None => None,
        };
        meta
    }

    async fn run_json(&self, ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        let input: C::Input = crate::input::parse(input, "input")?;
        let output = self.0.run(ctx, input).await?;
        serde_json::to_value(output).map_err(Error::internal)
    }
}

/// Wrap a command for [`Module::commands`](crate::Module::commands).
pub fn command(cmd: impl Command) -> Arc<dyn DynCommand> {
    Arc::new(Erased(cmd))
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Retrying with the same key and input returns the first result
    /// without running the command again.
    pub idempotency_key: Option<String>,
    /// Run the command, return what it would produce, then roll back.
    /// A preview reserves nothing: the real run validates again.
    pub preview: bool,
    /// How much of a document a command that returns one returns.
    pub view: View,
    /// Where the command came from, as the audit log records it.
    pub origin: Origin,
}

/// Where a command came from. The audit log keeps it in `origin` as text
/// (see [`Origin`]'s `Display`): `api`, `mcp`, `batch:<index>`,
/// `schedule:<id>`, `approval`, `subscriber` or `import:<id>`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Origin {
    /// The HTTP API, and any caller that does not say.
    #[default]
    Api,
    /// A tool called over MCP.
    Mcp,
    /// One item of a batch, by its place in the batch (from 0).
    Batch { index: usize },
    /// A scheduled run.
    Schedule { id: Uuid },
    /// A command that waited for approval, run once it was approved.
    Approval,
    /// A subscriber that runs commands when something happened.
    Subscriber,
    /// A wire, set off by the event `event`. `chain` holds every wire that
    /// led here, oldest first, this one last: a wire already in it is not
    /// run again, and a chain is at most [`crate::wire::MAX_CHAIN`] long.
    /// `root` is the first event of the chain, which caps how many wire
    /// runs one change sets off in all ([`crate::wire::MAX_RUNS_PER_ROOT`]).
    /// The command's own event carries it on as its `cause`.
    Wire {
        id: Uuid,
        event: Uuid,
        chain: Vec<Uuid>,
        root: Uuid,
    },
    /// A module's HTTP route (see [`crate::route`]), by the module's name.
    Ext { module: String },
    /// A unit of an import (see [`crate::import`]), by the import's id.
    Import { id: Uuid },
}

impl Origin {
    /// What a command event records of where its command came from: for a
    /// wire, `{wire_id, event_id, chain, root_event_id}`. `None` otherwise.
    pub fn cause(&self) -> Option<Value> {
        match self {
            Origin::Wire {
                id,
                event,
                chain,
                root,
            } => Some(json!({ "wire_id": id, "event_id": event, "chain": chain,
                              "root_event_id": root })),
            _ => None,
        }
    }
}

tokio::task_local! {
    /// The cause of the outbox event a subscriber is handling, carried on
    /// to the commands it runs. See [`with_cause`].
    static CAUSE: Option<Value>;
}

/// Run `work` (a subscriber handling an event) so that every command it
/// runs in this task carries `cause` on in its own events, as a command a
/// wire ran does: a chain of wires is not broken, nor its count of runs
/// reset, by a subscriber between two wires. The outbox calls every
/// subscriber this way.
pub async fn with_cause<F: std::future::Future>(cause: Option<Value>, work: F) -> F::Output {
    CAUSE.scope(cause, work).await
}

/// The cause a command's events carry: the origin's own (a wire), else the
/// one inherited from the event a subscriber is handling, if any.
pub fn cause_of(origin: &Origin) -> Option<Value> {
    origin
        .cause()
        .or_else(|| CAUSE.try_with(|cause| cause.clone()).ok().flatten())
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Origin::Api => f.write_str("api"),
            Origin::Mcp => f.write_str("mcp"),
            Origin::Batch { index } => write!(f, "batch:{index}"),
            Origin::Schedule { id } => write!(f, "schedule:{id}"),
            Origin::Approval => f.write_str("approval"),
            Origin::Subscriber => f.write_str("subscriber"),
            Origin::Wire { id, .. } => write!(f, "wire:{id}"),
            Origin::Ext { module } => write!(f, "ext:{module}"),
            Origin::Import { id } => write!(f, "import:{id}"),
        }
    }
}

/// What [`execute_with`] returns: the command's output, and how it came
/// about.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub output: Value,
    /// Nothing was created: the create's `$external_key` names a record
    /// that exists, and the output is that record (see
    /// [`crate::external_key`]).
    pub existing: bool,
    /// Nothing ran: the output is what an earlier run with the same
    /// idempotency key returned.
    pub replayed: bool,
    /// Nothing ran: the command waits for approval, and the output says so
    /// (see [`crate::approval::is_pending`]).
    pub pending_approval: bool,
}

/// What [`run_handler`] returns.
pub(crate) struct HandlerOutcome {
    pub(crate) output: Value,
    /// The handler did not run: the record the create's `$external_key`
    /// names exists, and the output is that record.
    pub(crate) existing: bool,
}

/// Run a command's handler. Every caller of a handler on behalf of a
/// command goes through here: the read path and [`run_action`] of
/// [`execute_with`], and the run of an approved request. A check that must
/// hold however a command is run belongs here.
///
/// `input` is left as resolved: its `$external` references replaced by
/// ids, as the audit log, the outbox and an approval request keep it. Its
/// `$external_key` stays in it, so that an approved run binds the key.
pub(crate) async fn run_handler(
    ctx: &mut Ctx<'_>,
    entry: &CommandEntry,
    input: &mut Value,
) -> Result<HandlerOutcome> {
    // 1. Client policy: may this caller run this command at all.
    ctx.actor.require_command(&entry.meta.name)?;
    crate::acting::require_person(ctx.actor, &entry.meta)?;

    // 2. `$external` references in the input, resolved to ids.
    crate::external_key::resolve_refs(ctx, input).await?;

    // 2a. A silo-zone module turned off for the company refuses changes.
    crate::zone::check_write(ctx, &entry.meta, input).await?;

    // 3. The `service.command` policy point, for a service principal's
    //    commands that change something.
    if ctx.actor.principal.is_service() && !entry.meta.read_only {
        ask_service_command(ctx, entry, input).await?;
    }

    // 4. `$external_key`: a record already created with this key is
    //    returned instead of running the handler. The handler never sees
    //    the key.
    let mut handler_input = input.clone();
    let key = crate::external_key::take_create_key(entry, &mut handler_input)?;
    if let Some(key) = &key
        && let Some(output) = crate::external_key::existing(ctx, key).await?
    {
        ctx.no_change();
        return Ok(HandlerOutcome {
            output,
            existing: true,
        });
    }

    // 5. The handler.
    let output = entry.handler.run_json(ctx, handler_input).await?;

    // 6. The external key bound to what the handler created.
    if let Some(key) = &key {
        crate::external_key::bind_created(ctx, key, &output).await?;
    }

    Ok(HandlerOutcome {
        output,
        existing: false,
    })
}

/// Ask [`crate::policy::SERVICE_COMMAND`] about a command a service
/// principal is about to run, for the company the input names (its
/// `company_id`, or `data.company_id` for the generic entity commands).
/// Without one, only the rules for all companies apply.
async fn ask_service_command(ctx: &mut Ctx<'_>, entry: &CommandEntry, input: &Value) -> Result<()> {
    let meta = &entry.meta;
    let company = [&input["company_id"], &input["data"]["company_id"]]
        .into_iter()
        .find_map(|value| value.as_str().and_then(|id| Uuid::parse_str(id).ok()));
    // The generic commands act on the entity or document type they name.
    let resource = [&input["entity"], &input["doc_type"]]
        .into_iter()
        .find_map(Value::as_str)
        .unwrap_or(&meta.resource)
        .to_owned();
    let action = meta.name.rsplit('.').next().unwrap_or_default().to_owned();
    let facts = json!({ "command": meta.name, "resource": resource, "action": action });
    ctx.decide(
        crate::policy::SERVICE_COMMAND,
        company.unwrap_or(Uuid::nil()),
        facts,
    )
    .await?;
    // An approval is asked in a company; without one there is nobody to
    // ask.
    if company.is_none()
        && ctx
            .approval
            .lock()
            .needed
            .iter()
            .any(|n| n.point == crate::policy::SERVICE_COMMAND)
    {
        return Err(Error::validation(format!(
            "{} needs approval for this client, and its input names no company_id to ask it in",
            meta.name
        )));
    }
    Ok(())
}

/// How much of a document a command returns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// Header, summary, body, postings with their entries, and links.
    #[default]
    Full,
    /// Header and summary only: the body is null, and postings and links
    /// are empty. For a client that only needs to know what happened,
    /// such as an importer; it saves the queries that read the rest.
    Header,
}

/// Run a command by name on behalf of `actor`. See [`execute_with`] for
/// how the output came about.
pub async fn execute(
    kernel: &Kernel,
    actor: &Actor,
    name: &str,
    input: Value,
    options: Options,
) -> Result<Value> {
    execute_with(kernel, actor, name, input, options)
        .await
        .map(|outcome| outcome.output)
}

/// Run a command by name on behalf of `actor`, and say whether it ran, was
/// replayed or waits for approval.
pub async fn execute_with(
    kernel: &Kernel,
    actor: &Actor,
    name: &str,
    input: Value,
    options: Options,
) -> Result<Outcome> {
    let entry = kernel.registry().command(name)?;
    let meta = &entry.meta;

    // Sending a form runs another command: done here, so that the form is
    // read on a connection given back before that command takes its own.
    // See [`crate::form::submit`].
    if name == crate::form::SUBMIT {
        return crate::form::submit(kernel, actor, entry, input, options).await;
    }

    if meta.read_only {
        if let Some(permission) = &meta.permission {
            actor.require_any(permission)?;
        }
        let mut conn = kernel.pool().acquire().await?;
        let mut ctx = Ctx {
            conn: &mut conn,
            actor,
            kernel,
            command: name,
            changed: false,
            touched: Subjects::new(),
            policy_rules: Default::default(),
            bodies: Default::default(),
            view: options.view,
            approval: Default::default(),
            origin: options.origin,
            preview: false,
            changes: Default::default(),
        };
        let mut input = input;
        let ran = run_handler(&mut ctx, entry, &mut input).await?;
        return Ok(Outcome {
            output: ran.output,
            existing: ran.existing,
            replayed: false,
            pending_approval: false,
        });
    }

    let preview = options.preview;
    let origin = options.origin.clone();
    let mut touched = Subjects::new();
    let mut result = run_action(kernel, actor, entry, &input, options.clone(), &mut touched).await;
    // A deadlock or serialization failure undid everything the command
    // did: once more, on a fresh transaction, before the caller hears of it.
    if result.as_ref().is_err_and(Error::is_retry) {
        tracing::warn!(
            command = name,
            "a command met a concurrent change; trying it once more"
        );
        touched = Subjects::new();
        result = run_action(kernel, actor, entry, &input, options, &mut touched).await;
    }
    // A refused or failed attempt to change something is part of the
    // record. A preview attempts nothing.
    if let (Err(error), false) = (&result, preview) {
        let recorded_input = recorded(meta, &input);
        let message = if meta.sensitive {
            unrevealing(error).to_owned()
        } else {
            error.to_string()
        };
        if let Err(audit_error) = record_failure(
            kernel.pool(),
            actor,
            name,
            recorded_input.as_ref(),
            error.code(),
            &message,
            &touched,
            &origin,
        )
        .await
        {
            tracing::error!(%audit_error, command = name, "could not audit a failed command");
        }
    }
    result
}

/// What the audit log says about the failure of a command that handles
/// secrets. The rule: nothing that was made from the input is recorded.
/// An error's message is written by the handler or by the input parser and
/// may repeat what was sent, a secret pasted into the wrong field for one,
/// and no kind of error is exempt, because any of them can quote a value.
/// So only the kind of error is kept, as a fixed sentence. The caller
/// still gets the real message in the response.
fn unrevealing(error: &Error) -> &'static str {
    match error {
        Error::Validation(_) => "the input was refused",
        Error::Conflict(_) => "the request conflicted with the state of a record",
        Error::NotFound(_) => "a record was not found",
        Error::Forbidden(_) => "the request was not allowed",
        Error::Unauthorized => "not authenticated",
        Error::Internal(_) => "internal error",
    }
}

/// The input as the audit log and the outbox keep it: nothing for a
/// sensitive command, and `{sha256, bytes}` in place of each field it
/// redacts (see [`CommandSpec::redact`]).
pub(crate) fn recorded(meta: &CommandMeta, input: &Value) -> Option<Value> {
    if meta.sensitive {
        return None;
    }
    let Value::Object(map) = input else {
        return Some(input.clone());
    };
    let kept = map.iter().map(|(key, value)| {
        let value = match value {
            Value::Null => Value::Null,
            _ if meta.redact.contains(&key.as_str()) => redacted(key, value),
            _ => value.clone(),
        };
        (key.clone(), value)
    });
    Some(Value::Object(kept.collect()))
}

/// `{sha256, bytes}` of a redacted field: of the text, or of the bytes a
/// field named `*_base64` decodes to, so that the hash is the file's
/// whichever way it was sent. Base64 that does not decode is hashed as
/// text.
fn redacted(key: &str, value: &Value) -> Value {
    use base64::Engine as _;
    let text = match value {
        Value::String(s) => std::borrow::Cow::Borrowed(s.as_str()),
        other => std::borrow::Cow::Owned(other.to_string()),
    };
    let decoded = key
        .ends_with("_base64")
        .then(|| {
            base64::engine::general_purpose::STANDARD
                .decode(text.trim())
                .ok()
        })
        .flatten();
    let bytes = decoded.as_deref().unwrap_or(text.as_bytes());
    json!({
        "sha256": format!("{:x}", Sha256::digest(bytes)),
        "bytes": bytes.len(),
    })
}

/// Put on record a command refused before it had a transaction, as
/// [`execute_with`] records a failed one. A failure to record is logged.
pub(crate) async fn record_refusal(
    kernel: &Kernel,
    actor: &Actor,
    name: &str,
    input: &Value,
    error: &Error,
    options: &Options,
) {
    let entry = kernel.registry().command(name);
    let recorded_input = entry.ok().and_then(|entry| recorded(&entry.meta, input));
    if let Err(audit_error) = record_failure(
        kernel.pool(),
        actor,
        name,
        recorded_input.as_ref(),
        error.code(),
        &error.to_string(),
        &Subjects::new(),
        &options.origin,
    )
    .await
    {
        tracing::error!(%audit_error, command = name, "could not audit a failed command");
    }
}

/// Write the audit record of a failed command. The command's transaction
/// is gone, so this is a transaction of its own.
#[allow(clippy::too_many_arguments)]
async fn record_failure(
    pool: &PgPool,
    actor: &Actor,
    name: &str,
    input: Option<&Value>,
    error_code: &str,
    error_message: &str,
    touched: &Subjects,
    origin: &Origin,
) -> Result<()> {
    let mut tx = pool.begin().await?;
    let audit_id = new_id();
    sqlx::query(
        "INSERT INTO audit_log (id, user_id, command, input, outcome, error_code, error_message,
             origin, acting_user_id, token_id, token_name, acting_token_id, acting_token_name)
         VALUES ($1, $2, $3, $4, 'error', $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(audit_id)
    .bind(actor.user_id)
    .bind(name)
    .bind(input)
    .bind(error_code)
    .bind(error_message)
    .bind(origin.to_string())
    .bind(actor.acting_user_id())
    .bind(audit_tokens(actor).0)
    .bind(audit_tokens(actor).1)
    .bind(audit_tokens(actor).2)
    .bind(audit_tokens(actor).3)
    .execute(&mut *tx)
    .await?;
    record_subjects(&mut tx, audit_id, touched).await?;
    tx.commit().await?;
    Ok(())
}

/// The tokens the audit log names for `actor`: the one it came in with,
/// and the one of the person a device acted for, each by id and name.
#[allow(clippy::type_complexity)]
pub(crate) fn audit_tokens(
    actor: &Actor,
) -> (Option<Uuid>, Option<&str>, Option<Uuid>, Option<&str>) {
    let token = actor.token.as_ref();
    let acting = actor
        .acting
        .as_ref()
        .and_then(|person| person.token.as_ref());
    (
        token.map(|t| t.id),
        token.map(|t| t.name.as_str()),
        acting.map(|t| t.id),
        acting.map(|t| t.name.as_str()),
    )
}

pub(crate) async fn record_subjects(
    conn: &mut PgConnection,
    audit_id: Uuid,
    touched: &Subjects,
) -> Result<()> {
    if touched.is_empty() {
        return Ok(());
    }
    let (resources, ids): (Vec<&str>, Vec<Uuid>) = touched
        .iter()
        .map(|(resource, id)| (resource.as_str(), *id))
        .unzip();
    sqlx::query(
        "INSERT INTO audit_subject (audit_id, resource, record_id)
         SELECT $1, * FROM unnest($2::text[], $3::uuid[])",
    )
    .bind(audit_id)
    .bind(resources)
    .bind(ids)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// `value` with the keys of every object in sorted order. JSON objects keep
/// the order their keys came in, so text hashed for comparison is written
/// from this.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|key| (key.clone(), sorted(&map[key])))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// The output as the outbox keeps it: for a command that redacts its
/// output ([`CommandSpec::redact_output`]), its SHA-256 and size.
pub(crate) fn outbox_output(meta: &CommandMeta, output: &Value) -> Value {
    if meta.redact_output {
        let text = output.to_string();
        json!({
            "sha256": format!("{:x}", Sha256::digest(text.as_bytes())),
            "bytes": text.len(),
        })
    } else {
        output.clone()
    }
}

async fn run_action(
    kernel: &Kernel,
    actor: &Actor,
    entry: &CommandEntry,
    input: &Value,
    options: Options,
    touched: &mut Subjects,
) -> Result<Outcome> {
    let meta = &entry.meta;
    let name = meta.name.as_str();
    if options.preview && !meta.previewable {
        return Err(Error::validation(format!(
            "{name} cannot be previewed: what it returns leaves the system, and a preview would \
             not record that it did; run it"
        )));
    }
    if let Some(permission) = &meta.permission {
        actor.require_any(permission)?;
    }

    let mut tx = kernel.pool().begin().await?;

    let key = options
        .idempotency_key
        .filter(|_| !options.preview && !meta.sensitive && !meta.redact_output);
    if let Some(key) = &key {
        // The same input with its keys in another order is the same input.
        let input = sorted(input);
        let hash = format!(
            "{:x}",
            Sha256::digest(
                match options.view {
                    // A replay returns what was stored, so the view is part of
                    // what must be the same.
                    View::Full => format!("{name}\n{input}"),
                    View::Header => format!("{name}\nheader\n{input}"),
                }
                .as_bytes()
            )
        );
        // A concurrent request with the same key blocks here until the
        // first one commits or rolls back. A key is the caller's: the
        // device and the person at it, so that one person at a shared
        // device does not replay what another ran there.
        let inserted = sqlx::query(
            "INSERT INTO idempotency_key (user_id, acting_user_id, key, command, input_hash,
                 expires_at)
             VALUES ($1, $6, $2, $3, $4, now() + make_interval(hours => $5))
             ON CONFLICT (user_id, acting_user_id, key) DO NOTHING",
        )
        .bind(actor.user_id)
        .bind(key)
        .bind(name)
        .bind(&hash)
        // Kept as the caller's client policy says, else as the
        // installation keeps keys (`maintenance::Retention`).
        .bind(actor.client.as_ref().and_then(|p| p.idempotency_hours))
        .bind(actor.acting_user_id())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            let (command, input_hash, output): (String, String, Option<Value>) = sqlx::query_as(
                "SELECT command, input_hash, output FROM idempotency_key
                 WHERE user_id = $1 AND acting_user_id IS NOT DISTINCT FROM $3 AND key = $2",
            )
            .bind(actor.user_id)
            .bind(key)
            .bind(actor.acting_user_id())
            .fetch_one(&mut *tx)
            .await?;
            if command != name || input_hash != hash {
                return Err(Error::conflict(
                    "this idempotency key was already used with a different command or input",
                ));
            }
            let output = output.ok_or_else(|| {
                Error::conflict("the first request with this key has not finished")
            })?;
            return Ok(Outcome {
                output,
                existing: false,
                replayed: true,
                pending_approval: false,
            });
        }
    }

    // Tried to the end to learn every point that asks for approval.
    let slot = crate::approval::Slot::collecting();
    let (output, existing, changed, resolved, changes) = {
        let mut ctx = Ctx {
            conn: &mut tx,
            actor,
            kernel,
            command: name,
            changed: true,
            touched: Subjects::new(),
            policy_rules: Default::default(),
            bodies: Default::default(),
            view: options.view,
            approval: slot.clone(),
            origin: options.origin.clone(),
            preview: options.preview,
            changes: Default::default(),
        };
        // As resolved, for the audit, the outbox and an approval request;
        // the idempotency key above was over the input as sent.
        let mut resolved = input.clone();
        let outcome = run_handler(&mut ctx, entry, &mut resolved).await;
        let input = &resolved;
        *touched = std::mem::take(&mut ctx.touched);
        // Policy rules sent the command to approval: nothing it did
        // stays, and it is kept as a request instead, for every point that
        // asked. A command that fails anyway is told so, not sent.
        let needs = std::mem::take(&mut slot.lock().needed);
        if !needs.is_empty() {
            tx.rollback().await?;
            outcome?;
            // Its input would be kept on the request and in the audit log
            // until it runs: a command that handles secrets is not kept.
            if meta.sensitive {
                return Err(Error::state(format!(
                    "{name} handles secrets and is not kept waiting for approval; the policy \
                     rule that asks for approval at {} cannot apply to it",
                    needs[0].point
                )));
            }
            // Nor one whose output must not be kept: the request would have
            // to keep it for whoever asked.
            if meta.redact_output {
                return Err(Error::state(format!(
                    "{name} returns what is not kept, such as a file, and is not kept waiting \
                     for approval; the policy rule that asks for approval at {} cannot apply \
                     to it",
                    needs[0].point
                )));
            }
            let output = crate::approval::request(
                kernel,
                actor,
                name,
                input,
                key.as_deref(),
                needs,
                options.preview,
                &options.origin,
            )
            .await?;
            return Ok(Outcome {
                output,
                existing: false,
                replayed: false,
                pending_approval: true,
            });
        }
        let ran = outcome?;
        let changes = std::mem::take(&mut ctx.changes);
        (ran.output, ran.existing, ctx.changed, resolved, changes)
    };
    let input = &resolved;
    let done = |output| Outcome {
        output,
        existing,
        replayed: false,
        pending_approval: false,
    };

    if options.preview {
        tx.rollback().await?;
        return Ok(done(output));
    }

    let recorded_input = recorded(meta, input);
    // What it changed, field by field: not for a command that handles
    // secrets or whose output is not kept.
    let changes = match (changed, meta.sensitive || meta.redact_output) {
        (true, false) => {
            // The company the event will be about, as its readers tell it.
            let company = crate::events::company_of(&json!({
                "input": &recorded_input, "output": outbox_output(meta, &output),
            }));
            crate::changes::parts(kernel, &mut tx, &changes, company).await?
        }
        _ => None,
    };
    let audit_id = new_id();
    sqlx::query(
        "INSERT INTO audit_log (id, user_id, command, input, origin, acting_user_id, token_id,
             token_name, acting_token_id, acting_token_name, changes)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(audit_id)
    .bind(actor.user_id)
    .bind(name)
    .bind(&recorded_input)
    .bind(options.origin.to_string())
    .bind(actor.acting_user_id())
    .bind(audit_tokens(actor).0)
    .bind(audit_tokens(actor).1)
    .bind(audit_tokens(actor).2)
    .bind(audit_tokens(actor).3)
    .bind(changes.as_ref().map(|c| &c.all))
    .execute(&mut *tx)
    .await?;
    record_subjects(&mut tx, audit_id, touched).await?;

    if changed {
        let mut payload = match &recorded_input {
            None => json!({"command": name, "user_id": actor.user_id}),
            Some(input) => json!({"command": name, "user_id": actor.user_id, "input": input,
                                  "output": outbox_output(meta, &output)}),
        };
        // Where a wire ran it, or a subscriber handling an event a wire
        // caused: what set it off, and the chain so far.
        if let Some(cause) = cause_of(&options.origin) {
            payload["cause"] = cause;
        }
        if let (Some(parts), Value::Object(map)) = (&changes, &mut payload) {
            map.extend(parts.public.clone());
        }
        sqlx::query(
            "INSERT INTO outbox_event (id, topic, payload, restricted_changes)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(new_id())
        .bind(name)
        .bind(&payload)
        .bind(changes.as_ref().and_then(|c| c.restricted.as_ref()))
        .execute(&mut *tx)
        .await?;
    }

    if let Some(key) = &key {
        sqlx::query(
            "UPDATE idempotency_key SET output = $3
             WHERE user_id = $1 AND acting_user_id IS NOT DISTINCT FROM $4 AND key = $2",
        )
        .bind(actor.user_id)
        .bind(key)
        .bind(&output)
        .bind(actor.acting_user_id())
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(done(output))
}

// -------------------------------------------------------------------- batch

/// The most items one batch holds.
pub const MAX_BATCH_ITEMS: usize = 500;
/// The largest request a batch is sent in, over HTTP.
pub const MAX_BATCH_BYTES: usize = 8 * 1024 * 1024;

/// One command of a batch.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BatchItem {
    /// The command's name, such as `entity.create`.
    pub command: String,
    /// The command's input.
    #[serde(default)]
    pub input: Value,
    /// The item's own idempotency key. Without one, an item of a batch
    /// sent with a key has the key `<batch key>#<index>`.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// How a batch runs.
#[derive(Debug, Clone, Default)]
pub struct BatchOptions {
    /// Run no further item once one fails.
    pub stop_on_error: bool,
    /// The batch's idempotency key, from which each item without a key of
    /// its own gets one.
    pub idempotency_key: Option<String>,
}

/// What became of one item of a batch.
#[derive(Debug)]
pub struct ItemResult {
    /// The item's place in the batch, from 0.
    pub index: usize,
    /// What it returned, or why it failed. `None`: not run, because an
    /// earlier item failed and the batch stops on error.
    pub result: Option<Result<Outcome>>,
}

/// Run a batch of commands, one after the other, each in a transaction of
/// its own and recorded as `batch:<index>`: an item sees what the items
/// before it committed, so it can name what they created by `$external`.
/// An item that fails does not undo the others. A batch is not a command:
/// a command owns one transaction, and a batch must not.
pub async fn execute_batch(
    kernel: &Kernel,
    actor: &Actor,
    items: Vec<BatchItem>,
    options: BatchOptions,
) -> Result<Vec<ItemResult>> {
    if items.len() > MAX_BATCH_ITEMS {
        return Err(Error::field(
            "items",
            format!(
                "holds {} items; a batch holds at most {MAX_BATCH_ITEMS}",
                items.len()
            ),
        ));
    }
    let mut results = Vec::with_capacity(items.len());
    let mut failed = false;
    for (index, item) in items.into_iter().enumerate() {
        if failed && options.stop_on_error {
            results.push(ItemResult {
                index,
                result: None,
            });
            continue;
        }
        let key = item.idempotency_key.or_else(|| {
            options
                .idempotency_key
                .as_ref()
                .map(|key| format!("{key}#{index}"))
        });
        // An item holds no more than its command takes on its own.
        let size = serde_json::to_vec(&item.input).map_or(0, |bytes| bytes.len());
        let limit = kernel
            .registry()
            .command(&item.command)
            .map_or(DEFAULT_MAX_INPUT_BYTES, |entry| entry.meta.max_input_bytes);
        if size > limit {
            failed = true;
            results.push(ItemResult {
                index,
                result: Some(Err(Error::field(
                    "input",
                    format!("is {size} bytes; {} takes at most {limit}", item.command),
                ))),
            });
            continue;
        }
        let outcome = execute_with(
            kernel,
            actor,
            &item.command,
            item.input,
            Options {
                idempotency_key: key,
                preview: false,
                view: View::Full,
                origin: Origin::Batch { index },
            },
        )
        .await;
        failed |= outcome.is_err();
        results.push(ItemResult {
            index,
            result: Some(outcome),
        });
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A handler is run, on behalf of a command, only by `run_handler`: the
    /// executor and the run of an approved request call nothing else.
    #[test]
    fn every_run_of_a_command_goes_through_run_handler() {
        // Spelled in two halves so that this test does not count itself.
        let call = concat!(".run_", "json(");
        assert_eq!(include_str!("command.rs").matches(call).count(), 1);
        assert_eq!(include_str!("approval.rs").matches(call).count(), 0);
        assert_eq!(
            include_str!("approval.rs")
                .matches("crate::command::run_handler(")
                .count(),
            1
        );
    }

    #[test]
    fn origins_read_as_the_audit_log_keeps_them() {
        assert_eq!(Origin::default().to_string(), "api");
        assert_eq!(Origin::Mcp.to_string(), "mcp");
        assert_eq!(Origin::Batch { index: 3 }.to_string(), "batch:3");
        assert_eq!(
            Origin::Schedule { id: Uuid::nil() }.to_string(),
            "schedule:00000000-0000-0000-0000-000000000000"
        );
        assert_eq!(Origin::Approval.to_string(), "approval");
        assert_eq!(Origin::Subscriber.to_string(), "subscriber");
        let wire = Origin::Wire {
            id: Uuid::nil(),
            event: Uuid::nil(),
            chain: vec![Uuid::nil()],
            root: Uuid::nil(),
        };
        assert_eq!(
            wire.to_string(),
            "wire:00000000-0000-0000-0000-000000000000"
        );
        assert_eq!(wire.cause().unwrap()["chain"].as_array().unwrap().len(), 1);
        assert!(Origin::Api.cause().is_none());
    }

    #[test]
    fn inputs_hash_alike_whatever_the_order_of_their_keys() {
        let a: Value =
            serde_json::from_str(r#"{"b": 1, "a": {"y": [{"q": 1, "p": 2}], "x": 2}}"#).unwrap();
        let b: Value =
            serde_json::from_str(r#"{"a": {"x": 2, "y": [{"p": 2, "q": 1}]}, "b": 1}"#).unwrap();
        assert_eq!(sorted(&a).to_string(), sorted(&b).to_string());
        assert_eq!(
            sorted(&a).to_string(),
            r#"{"a":{"x":2,"y":[{"p":2,"q":1}]},"b":1}"#
        );
    }
}
