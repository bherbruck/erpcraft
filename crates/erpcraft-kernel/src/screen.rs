//! Module screens (#2): touch screens a module ships outside the admin
//! layout, such as a kiosk, a station or a wall board.
//!
//! A module declares them with [`crate::Module::screens`]. A screen is a
//! declarative spec, not code: a title, a kind, the permission that shows
//! it, who may open it (people, devices, a device with a person at it), and
//! its blocks ([`crate::block::Block`]): lists, counts, command buttons,
//! scan boxes, forms and text, which only point at what the module's
//! commands and lists already offer. Any interface renders it with one
//! generic renderer, at the stable path `/screens/<module>/<id>`.
//!
//! `meta.describe` lists under `screens` the screens the caller may open,
//! and `screen.open` returns one with the blocks the caller may use. A
//! screen holds no rights of its own: what its blocks read and run is
//! checked as on any path.
//!
//! **Limiting a device to one screen.** A token's scopes cap what it may
//! open as they cap everything else: a token with scopes opens a screen
//! only when one of them names it, as `screen:<module>.<id>` (or
//! `screen:*`, or `*`). So a device's token issued with the scopes
//! `["screen:floor.pack", "work_order:*"]` opens that one screen and no
//! other, and does nothing beyond `work_order`. The person at a device is
//! capped by their own credential's scopes the same way.

use std::sync::Arc;

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Actor;
use crate::block::{Block, MAX_BLOCKS};
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Open)]
}

/// What a screen is for, as a hint to how it is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScreenKind {
    /// Anyone walks up and uses it: large buttons, one task at a time.
    Kiosk,
    /// A work place where someone does one job for a while: scan, record,
    /// next.
    Station,
    /// Shown on a wall: lists and counts that change as the data does,
    /// nothing to press.
    Board,
}

/// Who may open a screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OpenTo {
    /// People and devices.
    Anyone,
    /// People signed in on their own account, not a device.
    People,
    /// Devices (service principals), with or without a person at them.
    Devices,
    /// A device with a person named at it (`Erpcraft-Acting-Person`): a
    /// shared terminal where whoever stands at it signs in.
    DeviceWithPerson,
}

/// A screen as a module declares it.
#[derive(Debug, Clone)]
pub struct ScreenSpec {
    /// Unique in the module, a lowercase identifier: `pack`.
    pub id: &'static str,
    pub title: String,
    pub kind: ScreenKind,
    /// The caller must hold this for some company to open the screen.
    pub permission: Option<&'static str>,
    pub open_to: OpenTo,
    pub blocks: Vec<Block>,
}

impl ScreenSpec {
    pub fn new(id: &'static str, title: impl Into<String>, kind: ScreenKind) -> Self {
        ScreenSpec {
            id,
            title: title.into(),
            kind,
            permission: None,
            open_to: OpenTo::Anyone,
            blocks: vec![],
        }
    }

    pub fn permission(mut self, permission: &'static str) -> Self {
        self.permission = Some(permission);
        self
    }

    pub fn open_to(mut self, open_to: OpenTo) -> Self {
        self.open_to = open_to;
        self
    }

    pub fn block(mut self, block: Block) -> Self {
        self.blocks.push(block);
        self
    }

    /// What is wrong with the declaration, checked when the registry is
    /// built.
    pub(crate) fn check(&self) -> std::result::Result<(), String> {
        if !crate::registry::is_ident(self.id) {
            return Err(format!(
                "screen '{}' is not a lowercase identifier",
                self.id
            ));
        }
        if self.title.trim().is_empty() {
            return Err(format!("screen '{}' has no title", self.id));
        }
        if self.blocks.is_empty() || self.blocks.len() > MAX_BLOCKS {
            return Err(format!(
                "screen '{}' has {} blocks; it has 1 to {MAX_BLOCKS}",
                self.id,
                self.blocks.len()
            ));
        }
        Ok(())
    }

    /// As `meta.describe` lists it.
    pub fn meta(&self, module: &str) -> ScreenMeta {
        ScreenMeta {
            module: module.to_owned(),
            id: self.id.to_owned(),
            title: self.title.clone(),
            kind: self.kind,
            route: format!("/screens/{module}/{}", self.id),
            permission: self.permission.map(str::to_owned),
            open_to: self.open_to,
            scope: format!("screen:{module}.{}", self.id),
        }
    }
}

/// A screen as `meta.describe` lists it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ScreenMeta {
    pub module: String,
    pub id: String,
    pub title: String,
    pub kind: ScreenKind,
    /// Where an interface shows it: `/screens/<module>/<id>`.
    pub route: String,
    /// What the caller must hold to open it.
    pub permission: Option<String>,
    pub open_to: OpenTo,
    /// The scope that lets a token limited by scopes open it.
    pub scope: String,
}

/// Does `pattern` (a scope) name `permission`? As scopes are matched
/// elsewhere: `resource:action`, either side `*`, or a bare `*`.
fn scope_matches(pattern: &str, permission: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match (pattern.split_once(':'), permission.split_once(':')) {
        (Some((pr, pa)), Some((r, a))) => (pr == "*" || pr == r) && (pa == "*" || pa == a),
        _ => false,
    }
}

fn scopes_allow(actor: &Actor, scope: &str) -> bool {
    actor
        .scopes
        .as_ref()
        .is_none_or(|scopes| scopes.iter().any(|s| scope_matches(s, scope)))
}

/// Why `actor` may not open `meta`, if they may not.
pub fn refusal(actor: &Actor, meta: &ScreenMeta) -> Option<&'static str> {
    let device = actor.principal.is_service();
    let with_person = actor.acting.is_some();
    let admitted = match meta.open_to {
        OpenTo::Anyone => true,
        OpenTo::People => !device,
        OpenTo::Devices => device,
        OpenTo::DeviceWithPerson => device && with_person,
    };
    if !admitted {
        return Some(match meta.open_to {
            OpenTo::People => "this screen is for people signed in on their own account",
            OpenTo::Devices => "this screen opens only on a device",
            _ => "this screen opens only on a device with a person signed in at it",
        });
    }
    let capped = scopes_allow(actor, &meta.scope)
        && actor
            .acting
            .as_ref()
            .is_none_or(|person| scopes_allow(person, &meta.scope));
    if !capped {
        return Some("this credential is limited to other screens");
    }
    if let Some(permission) = &meta.permission
        && !actor.can_any(permission)
    {
        return Some("you may not open this screen");
    }
    None
}

/// The screens `actor` may open, as `meta.describe` lists them.
pub(crate) fn describe(
    registry: &crate::Registry,
    actor: &Actor,
    module: Option<&str>,
) -> Vec<ScreenMeta> {
    registry
        .screens()
        .filter(|(m, _)| module.is_none_or(|want| want == *m))
        .map(|(m, s)| s.meta(m))
        .filter(|meta| refusal(actor, meta).is_none())
        .collect()
}

// --------------------------------------------------------------------- open

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenInput {
    /// The module that ships the screen.
    module: String,
    /// The screen's id in the module.
    id: String,
}

#[derive(Serialize, JsonSchema)]
struct OpenOutput {
    #[serde(flatten)]
    meta: ScreenMeta,
    /// The blocks you may use, in order, each with what it points at under
    /// `resolved`.
    blocks: Vec<Value>,
}

struct Open;

#[async_trait]
impl Command for Open {
    type Input = OpenInput;
    type Output = OpenOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "screen.open",
            "Open a module's screen (a kiosk, a station, a wall board): its title, kind and the \
             blocks you may use, for a generic renderer to show. Refused for a caller the screen \
             is not open to: the wrong kind of caller, a token whose scopes do not name \
             `screen:<module>.<id>`, or one without the screen's permission.",
        )
        .resource("screen")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: OpenInput) -> Result<OpenOutput> {
        let registry = ctx.kernel.registry();
        let Some(spec) = registry
            .screens()
            .find(|(m, s)| *m == input.module && s.id == input.id)
            .map(|(_, s)| s.clone())
        else {
            return Err(Error::not_found("screen"));
        };
        let meta = spec.meta(&input.module);
        if let Some(why) = refusal(ctx.actor, &meta) {
            return Err(Error::forbidden(why));
        }
        let blocks = crate::block::resolve_all(ctx, &spec.blocks).await?;
        Ok(OpenOutput { meta, blocks })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_name_screens_as_permissions() {
        assert!(scope_matches("screen:floor.pack", "screen:floor.pack"));
        assert!(scope_matches("screen:*", "screen:floor.pack"));
        assert!(scope_matches("*", "screen:floor.pack"));
        assert!(!scope_matches("screen:floor.ship", "screen:floor.pack"));
        assert!(!scope_matches("work_order:*", "screen:floor.pack"));
    }
}
