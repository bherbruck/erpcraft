//! The published event list: what the outbox carries, by name, so that a
//! wire, a webhook or a module in another zone can be written against it
//! without reading the code that emits it.
//!
//! Two kinds of event reach the outbox:
//!
//! - **Command events.** Every command that changes something publishes
//!   one when it commits, named after the command (`entity.create`). Its
//!   payload is the envelope [`envelope_schema`] describes: the command,
//!   the user, the input and the output (left out for a command that
//!   handles secrets), and `cause` when a wire ran it, or a subscriber
//!   handling an event.
//! - **Module events.** What a module publishes itself with
//!   [`crate::Ctx::publish`] (`edi.send_failed`), declared with
//!   [`crate::Module::events`] so that it is listed with its payload
//!   schema.
//!
//! Both are listed in `meta.describe` under `events`, with [`PROMISE`].

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

/// What may change in a published event, and what may not.
pub const PROMISE: &str = "An event's name and the fields its payload has are kept: a field may \
     be added, and none is removed, renamed or given another meaning without a release note that \
     says so and the old name kept alongside for one release. A command event's input and output \
     follow the command's input and output schema, which make the same promise. Events marked \
     experimental may change without notice.";

/// An event a module publishes itself, for [`crate::Module::events`].
#[derive(Debug, Clone)]
pub struct EventSpec {
    /// The module's name, a dot, then lowercase words joined by dots:
    /// `edi.send_failed`. As [`crate::Ctx::publish`] is called with it.
    pub name: &'static str,
    pub description: &'static str,
    /// JSON Schema of the `payload` the module passes to `publish`.
    pub payload_schema: Value,
    /// The commands that publish it.
    pub emitted_by: Vec<&'static str>,
    pub stability: Stability,
}

impl EventSpec {
    pub fn new(name: &'static str, description: &'static str) -> Self {
        EventSpec {
            name,
            description,
            payload_schema: json!({ "type": "object" }),
            emitted_by: vec![],
            stability: Stability::Stable,
        }
    }

    /// The payload's schema, from its type.
    pub fn payload<T: JsonSchema>(mut self) -> Self {
        self.payload_schema = serde_json::to_value(schemars::schema_for!(T)).unwrap_or_default();
        self
    }

    /// The commands that publish it.
    pub fn emitted_by(mut self, commands: &[&'static str]) -> Self {
        self.emitted_by = commands.to_vec();
        self
    }

    /// Not promised yet: it may change without notice.
    pub fn experimental(mut self) -> Self {
        self.stability = Stability::Experimental;
        self
    }
}

/// How far an event's shape is promised; see [`PROMISE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Stability {
    Stable,
    Experimental,
}

/// Where an event comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A command changed something: the payload is the envelope.
    Command,
    /// A module published it: the payload is `{event, user_id, payload}`,
    /// with `payload` as `payload_schema` says.
    Module,
}

/// A published event, as `meta.describe` lists it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct EventMeta {
    /// The outbox topic: what a wire's `topic` names.
    pub name: String,
    pub module: String,
    pub kind: EventKind,
    pub description: String,
    /// The commands that emit it: for a command event, the command.
    pub emitted_by: Vec<String>,
    /// A command event of a command that handles secrets carries neither
    /// its input nor its output.
    pub carries_input: bool,
    /// For a module event, the schema of its `payload`. A command event's
    /// payload is the envelope (`event_envelope`), whose input and output
    /// are those of the command in `commands`.
    pub payload_schema: Option<Value>,
    pub stability: Stability,
}

/// Check the events a module declares.
pub(crate) fn check_spec(module: &str, spec: &EventSpec) -> std::result::Result<(), String> {
    if !crate::payload::owned_name(module, spec.name) {
        return Err(format!(
            "event '{}' must be named '{module}.' and lowercase words joined by dots",
            spec.name
        ));
    }
    if spec.description.trim().is_empty() {
        return Err(format!("event '{}' has no description", spec.name));
    }
    Ok(())
}

/// The schema of a command event's payload.
pub fn envelope_schema() -> Value {
    json!({
        "type": "object",
        "title": "Command event",
        "required": ["command", "user_id"],
        "properties": {
            "command": { "type": "string", "description": "The command that made the change." },
            "user_id": { "type": "string", "format": "uuid", "description": "Who ran it." },
            "input": {
                "type": "object",
                "description": "The command's input as it ran, with references resolved. Left out for a command that handles secrets.",
            },
            "output": {
                "description": "What the command returned. Left out for a command that handles secrets; a digest for one whose output is not kept.",
            },
            "cause": {
                "type": "object",
                "description": "Set when a wire ran the command, or a subscriber handling an event ran it: the wire (for a wire), the event that set it off, every wire in the chain, oldest first, and the first event of the chain.",
                "properties": {
                    "wire_id": { "type": "string", "format": "uuid" },
                    "event_id": { "type": "string", "format": "uuid" },
                    "chain": { "type": "array", "items": { "type": "string", "format": "uuid" } },
                    "root_event_id": { "type": "string", "format": "uuid" },
                },
            },
            "changes": {
                "type": "object",
                "description": "What the command changed in its record, field by field: each field changed (a custom field as `custom.<name>`) with its value before and after, as `{ field: { before, after } }`. Set when the command changed a record and noted it (entity, record and document updates and transitions do). A field that a field-level read rule of any role can withhold is left out; a wire whose user may read it sees it. Left out for a command that handles secrets.",
                "additionalProperties": {
                    "type": "object",
                    "properties": { "before": {}, "after": {} },
                },
            },
            "changes_of": {
                "type": "object",
                "description": "The record `changes` is about.",
                "properties": {
                    "resource": { "type": "string" },
                    "id": { "type": "string", "format": "uuid" },
                },
            },
            "more_changes": {
                "type": "array",
                "description": "The changes of any other record the command changed, each as `{ resource, id, changes }`.",
                "items": {
                    "type": "object",
                    "properties": {
                        "resource": { "type": "string" },
                        "id": { "type": "string", "format": "uuid" },
                        "changes": { "type": "object" },
                    },
                },
            },
        },
    })
}

/// The company an event is about, as far as its payload says: the
/// `company_id` of the command's input, of the record it created
/// (`data.company_id`), of its output, of a module event's payload, or
/// the payload's own `company_id`, as the kernel's approval events carry
/// it.
pub fn company_of(payload: &Value) -> Option<Uuid> {
    [
        &payload["input"]["company_id"],
        &payload["input"]["data"]["company_id"],
        &payload["output"]["company_id"],
        &payload["payload"]["company_id"],
        &payload["company_id"],
    ]
    .into_iter()
    .find_map(|value| value.as_str().and_then(|id| Uuid::parse_str(id).ok()))
}

/// The wires that led to an event, oldest first: empty unless a wire ran
/// the command that published it.
pub fn chain_of(payload: &Value) -> Vec<Uuid> {
    payload["cause"]["chain"]
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str().and_then(|id| Uuid::parse_str(id).ok()))
                .collect()
        })
        .unwrap_or_default()
}

/// The first event of the chain that led to an event: the `root_event_id`
/// of its cause, else the event that set off the wire that ran its
/// command, else the event itself.
pub fn root_of(id: Uuid, payload: &Value) -> Uuid {
    [
        &payload["cause"]["root_event_id"],
        &payload["cause"]["event_id"],
    ]
    .into_iter()
    .find_map(|value| value.as_str().and_then(|id| Uuid::parse_str(id).ok()))
    .unwrap_or(id)
}

/// The cause a command run by a subscriber handling the event `id` carries
/// on: the event, the wires that led to it, and the first event of the
/// chain. No wire is added: a subscriber is not a wire.
pub fn inherited_cause(id: Uuid, payload: &Value) -> Value {
    json!({
        "event_id": id,
        "chain": chain_of(payload),
        "root_event_id": root_of(id, payload),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_company_comes_from_the_input_the_record_or_the_output() {
        let id = Uuid::nil().to_string();
        assert!(company_of(&json!({ "input": { "company_id": id } })).is_some());
        assert!(company_of(&json!({ "input": { "data": { "company_id": id } } })).is_some());
        assert!(company_of(&json!({ "output": { "company_id": id } })).is_some());
        assert!(company_of(&json!({ "payload": { "company_id": id } })).is_some());
        // An approval event says its company at the top.
        assert_eq!(
            company_of(&json!({ "approval_request_id": id, "company_id": id })),
            Some(Uuid::nil())
        );
        assert!(company_of(&json!({ "input": { "company_id": "nope" } })).is_none());
    }

    #[test]
    fn a_chain_is_read_from_the_cause() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let payload = json!({ "cause": { "chain": [a, b] } });
        assert_eq!(chain_of(&payload), vec![a, b]);
        assert!(chain_of(&json!({})).is_empty());
    }

    #[test]
    fn the_root_is_the_first_event_of_the_chain() {
        let (a, b, c) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        assert_eq!(root_of(a, &json!({})), a);
        assert_eq!(root_of(a, &json!({ "cause": { "event_id": b } })), b);
        let deep = json!({ "cause": { "event_id": b, "root_event_id": c, "chain": [a] } });
        assert_eq!(root_of(a, &deep), c);
        let inherited = inherited_cause(a, &deep);
        assert_eq!(inherited["root_event_id"], json!(c));
        assert_eq!(inherited["chain"], json!([a]));
        assert_eq!(inherited["event_id"], json!(a));
    }
}
