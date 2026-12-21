//! Blocks: the pieces a home page or a module screen is made of.
//!
//! A block only points at something that exists: a saved view, a count
//! from one, a list, a form, a command, or text. It adds no logic of its
//! own, and it holds no rights: whoever opens the page reads and runs what
//! it points at under their own rights, and a block they could not use is
//! left out of what they are sent ([`resolve`]).

use std::collections::BTreeMap;

use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::Actor;
use crate::command::Ctx;

/// The longest text a text block holds.
const MAX_TEXT: usize = 4000;
/// The most blocks on one page or screen.
pub const MAX_BLOCKS: usize = 50;

/// One piece of a page.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Block {
    /// The records of a saved view, as the view lays them out.
    View {
        /// The saved view.
        view_id: Uuid,
        /// Shown above it; the view's name when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// How many records a saved view shows the reader.
    Count {
        /// The saved view whose records are counted.
        view_id: Uuid,
        /// Shown above it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// The records of a list with fixed filters, for a module's screen,
    /// which cannot name a company's saved views.
    List {
        /// An entity, a document type or a record type.
        resource: String,
        /// Field to the exact value it must have, as the list takes them.
        #[serde(default)]
        filters: BTreeMap<String, String>,
        /// The fields shown, in order; all when empty.
        #[serde(default)]
        columns: Vec<String>,
        /// Shown above it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// Show only how many records there are.
        #[serde(default)]
        count_only: bool,
    },
    /// A form (`form.get`), by its name.
    Form {
        /// The form's name.
        form: String,
    },
    /// A button that runs one command with the input given here, after
    /// asking.
    Command {
        /// The command the button runs.
        command: String,
        /// What the button says; the command's label when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// The input the command runs with.
        #[serde(default)]
        input: Map<String, Value>,
    },
    /// A box that runs one command with what is scanned or typed into it,
    /// put into the input under `field`, beside the input given here.
    Scan {
        /// The command the scanned text is sent to.
        command: String,
        /// The input the scanned text goes into.
        field: String,
        /// What the box says; the command's label when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// The rest of the input the command runs with.
        #[serde(default)]
        input: Map<String, Value>,
    },
    /// Plain text: a heading, an instruction.
    Text {
        /// The text, as it is shown.
        text: String,
    },
}

/// Check a block as it is saved: what it names must exist, now. Whether a
/// reader may use it is decided when the page is read.
pub(crate) async fn check(ctx: &mut Ctx<'_>, block: &Block, index: usize) -> Result<()> {
    let at = |message: String| Error::field("blocks", format!("block {index}: {message}"));
    match block {
        Block::View { view_id, title } | Block::Count { view_id, title } => {
            check_title(title.as_deref()).map_err(at)?;
            let found: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM saved_view WHERE id = $1)")
                    .bind(view_id)
                    .fetch_one(&mut *ctx.conn)
                    .await?;
            if !found {
                return Err(at(format!(
                    "names the view {view_id}, which does not exist"
                )));
            }
        }
        Block::List {
            resource, title, ..
        } => {
            check_title(title.as_deref()).map_err(at)?;
            if !is_list(ctx, resource).await? {
                return Err(at(format!(
                    "'{resource}' is neither an entity, a document type nor a record type"
                )));
            }
        }
        Block::Form { form } => {
            let found: bool =
                sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM form_def WHERE name = $1)")
                    .bind(form)
                    .fetch_one(&mut *ctx.conn)
                    .await?;
            if !found {
                return Err(at(format!("names the form '{form}', which does not exist")));
            }
        }
        Block::Command { command, label, .. } | Block::Scan { command, label, .. } => {
            check_title(label.as_deref()).map_err(at)?;
            let entry = ctx
                .kernel
                .registry()
                .command(command)
                .map_err(|_| at(format!("'{command}' is not a command")))?;
            if entry.meta.sensitive {
                return Err(at(format!(
                    "{command} handles secrets and is not put on a page"
                )));
            }
            if let Block::Scan { field, .. } = block
                && !crate::form::is_input_path(field)
            {
                return Err(at(format!("'{field}' is not an input name")));
            }
        }
        Block::Text { text } => {
            if text.trim().is_empty() || text.chars().count() > MAX_TEXT {
                return Err(at(format!("text is 1 to {MAX_TEXT} characters")));
            }
        }
    }
    Ok(())
}

fn check_title(title: Option<&str>) -> std::result::Result<(), String> {
    match title {
        Some(title) if title.trim().is_empty() || title.chars().count() > 200 => {
            Err("a title or label is 1 to 200 characters".into())
        }
        _ => Ok(()),
    }
}

async fn is_list(ctx: &mut Ctx<'_>, resource: &str) -> Result<bool> {
    let registry = ctx.kernel.registry();
    Ok(registry.entity(resource).is_ok()
        || registry.doc_type(resource).is_ok()
        || (crate::record_type::is_type_name(resource)
            && crate::record_type::exists(&mut *ctx.conn, resource).await?))
}

/// May `actor` read the list of `resource`, at least some of it?
pub(crate) fn may_list(actor: &Actor, resource: &str) -> bool {
    actor.can_any(&format!("{resource}:read"))
}

/// May `actor` use a command block that runs `command` with `input`: it is
/// offered to them (permission, client policy), and for the generic record
/// commands, they hold the action on the entity or document type the input
/// names.
pub(crate) fn may_run(
    registry: &crate::Registry,
    actor: &Actor,
    command: &str,
    input: &Map<String, Value>,
) -> bool {
    let Ok(entry) = registry.command(command) else {
        return false;
    };
    if entry.meta.sensitive || !entry.meta.offered_to(registry, actor) {
        return false;
    }
    let named = ["entity", "doc_type"]
        .into_iter()
        .find_map(|key| input.get(key).and_then(Value::as_str));
    match (named, command.split_once('.')) {
        (Some(resource), Some(("entity" | "document", action)))
            if matches!(action, "create" | "update" | "delete" | "get" | "list") =>
        {
            let action = match action {
                "get" | "list" => "read",
                other => other,
            };
            actor.can_any(&format!("{resource}:{action}"))
        }
        _ => true,
    }
}

/// A saved view the actor sees: their own or one shared with a role they
/// hold, of a list they may read. `None` for any other, as for one that
/// does not exist.
async fn view_of(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Option<Value>> {
    let row: Option<(String, String, String, Value)> = sqlx::query_as(
        "SELECT v.resource, v.name, v.view_type, v.definition FROM saved_view v
         WHERE v.id = $1
           AND (v.owner_id = $2
                OR v.shared_with && ARRAY(SELECT role_id FROM role_assignment WHERE user_id = $2))",
    )
    .bind(id)
    .bind(ctx.actor.user_id)
    .fetch_optional(&mut *ctx.conn)
    .await?;
    Ok(row
        .filter(|(resource, ..)| may_list(ctx.actor, resource))
        .map(|(resource, name, view_type, definition)| {
            json!({
                "id": id,
                "resource": resource,
                "name": name,
                "view_type": view_type,
                "definition": definition,
            })
        }))
}

/// What a reader is sent for a block they may use: the block, and under
/// `resolved` what it points at (a view's list and definition, a form's
/// title and command, a command's label). `None`: the reader may not use
/// it, or what it names is gone; the block is left out.
pub(crate) async fn resolve(ctx: &mut Ctx<'_>, block: &Block) -> Result<Option<Value>> {
    let registry = ctx.kernel.registry();
    let resolved = match block {
        Block::Text { .. } => Some(Value::Null),
        Block::View { view_id, .. } | Block::Count { view_id, .. } => {
            view_of(ctx, *view_id).await?
        }
        Block::List { resource, .. } => may_list(ctx.actor, resource).then(|| {
            json!({
                "kind": if registry.doc_type(resource).is_ok() { "document" } else if registry.entity(resource).is_ok() { "entity" } else { "record" },
            })
        }),
        Block::Form { form } => crate::form::summary_for(ctx, form).await?,
        Block::Command { command, input, .. } | Block::Scan { command, input, .. } => {
            may_run(registry, ctx.actor, command, input).then(|| {
                let meta = &registry.command(command).expect("checked").meta;
                json!({
                    "label": meta.label,
                    "description": meta.description,
                    "destructive": meta.destructive,
                })
            })
        }
    };
    Ok(resolved.map(|resolved| {
        let mut out = serde_json::to_value(block).unwrap_or(Value::Null);
        out["resolved"] = resolved;
        out
    }))
}

/// The blocks of a page the actor may use, in order, each resolved.
pub(crate) async fn resolve_all(ctx: &mut Ctx<'_>, blocks: &[Block]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        if let Some(resolved) = resolve(ctx, block).await? {
            out.push(resolved);
        }
    }
    Ok(out)
}
