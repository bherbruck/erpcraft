//! Home pages per role (#15 layer 3): what someone holding a role sees
//! first, made of blocks ([`crate::block`]) that point at what exists: a
//! saved view, a count from one, a form, a command button, text.
//!
//! `home.save` keeps one page per role (kernel 0041 `home_page`); it takes
//! `home:manage` for all companies. `home.get` returns the pages of the
//! roles the caller holds, each with only the blocks they may use: a view
//! they do not see, a form they may not use or a command they may not run
//! is left out, as if it were not there. The page grants nothing; the
//! reader still reads and runs each thing under their own rights.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::block::{self, Block, MAX_BLOCKS};
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};

/// The permission to save and remove the home pages of roles, for all
/// companies.
pub const MANAGE: &str = "home:manage";

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Get), command(Save)]
}

// ---------------------------------------------------------------------- get

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GetInput {
    /// Only the page of this role, one you hold.
    role_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
struct Page {
    role_id: Uuid,
    role_name: String,
    title: String,
    /// The blocks you may use, in order, each with what it points at under
    /// `resolved`.
    blocks: Vec<Value>,
    updated_at: DateTime<Utc>,
}

#[derive(Serialize, JsonSchema)]
struct GetOutput {
    /// The pages of the roles you hold, by role name.
    pages: Vec<Page>,
}

struct Get;

#[async_trait]
impl Command for Get {
    type Input = GetInput;
    type Output = GetOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "home.get",
            "Your home pages: one per role you hold that has one, each a list of blocks (saved \
             views, counts, forms, command buttons, text). Blocks you could not use are left \
             out.",
        )
        .resource("home_page")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: GetInput) -> Result<GetOutput> {
        let rows: Vec<(Uuid, String, String, Value, DateTime<Utc>)> = sqlx::query_as(
            "SELECT h.role_id, r.name, h.title, h.blocks, h.updated_at
             FROM home_page h JOIN role r ON r.id = h.role_id
             WHERE h.role_id IN (SELECT role_id FROM role_assignment WHERE user_id = $1)
               AND ($2::uuid IS NULL OR h.role_id = $2)
             ORDER BY r.name",
        )
        .bind(ctx.actor.user_id)
        .bind(input.role_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut pages = Vec::with_capacity(rows.len());
        for (role_id, role_name, title, blocks, updated_at) in rows {
            let blocks: Vec<Block> = serde_json::from_value(blocks).unwrap_or_default();
            pages.push(Page {
                role_id,
                role_name,
                title,
                blocks: block::resolve_all(ctx, &blocks).await?,
                updated_at,
            });
        }
        Ok(GetOutput { pages })
    }
}

// --------------------------------------------------------------------- save

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SaveInput {
    /// The role whose holders see the page.
    role_id: Uuid,
    /// What the page is called.
    title: String,
    /// The blocks, in order. Each points at something that exists: a saved
    /// view (shared with the role, or its holders will not see it), a form
    /// by name, a command, or text. Empty removes the page.
    blocks: Vec<Block>,
}

#[derive(Serialize, JsonSchema)]
struct SaveOutput {
    role_id: Uuid,
    title: String,
    /// As saved; null when the page was removed.
    blocks: Option<Vec<Block>>,
}

struct Save;

#[async_trait]
impl Command for Save {
    type Input = SaveInput;
    type Output = SaveOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "home.save",
            "Save the home page of a role: blocks that each point at a saved view, a count from \
             one, a form, a command or text. Each must exist; whether a reader may use it is \
             decided when they open the page. No blocks removes the page. Takes home:manage.",
        )
        .label("Save home page")
        .resource("home_page")
        .target(false)
        .permission(MANAGE)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SaveInput) -> Result<SaveOutput> {
        ctx.actor.require_global(MANAGE)?;
        let role: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM role WHERE id = $1)")
            .bind(input.role_id)
            .fetch_one(&mut *ctx.conn)
            .await?;
        if !role {
            return Err(Error::field("role_id", "names a role that does not exist"));
        }
        let title = input.title.trim().to_owned();
        if title.is_empty() || title.chars().count() > 200 {
            return Err(Error::field("title", "is 1 to 200 characters"));
        }
        if input.blocks.is_empty() {
            sqlx::query("DELETE FROM home_page WHERE role_id = $1")
                .bind(input.role_id)
                .execute(&mut *ctx.conn)
                .await?;
            return Ok(SaveOutput {
                role_id: input.role_id,
                title,
                blocks: None,
            });
        }
        if input.blocks.len() > MAX_BLOCKS {
            return Err(Error::field("blocks", format!("are at most {MAX_BLOCKS}")));
        }
        for (index, block) in input.blocks.iter().enumerate() {
            block::check(ctx, block, index).await?;
            // A view the role's holders do not see would show nobody
            // anything.
            if let Block::View { view_id, .. } | Block::Count { view_id, .. } = block {
                let shared: bool = sqlx::query_scalar(
                    "SELECT $2 = ANY(shared_with) FROM saved_view WHERE id = $1",
                )
                .bind(view_id)
                .bind(input.role_id)
                .fetch_one(&mut *ctx.conn)
                .await?;
                if !shared {
                    return Err(Error::field(
                        "blocks",
                        format!(
                            "block {index}: the view {view_id} is not shared with the role; \
                             share it first"
                        ),
                    ));
                }
            }
        }
        let blocks_json = serde_json::to_value(&input.blocks).map_err(Error::internal)?;
        sqlx::query(
            "INSERT INTO home_page (role_id, title, blocks, updated_by) VALUES ($1, $2, $3, $4)
             ON CONFLICT (role_id) DO UPDATE SET title = EXCLUDED.title,
                 blocks = EXCLUDED.blocks, updated_by = EXCLUDED.updated_by, updated_at = now()",
        )
        .bind(input.role_id)
        .bind(&title)
        .bind(&blocks_json)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?;
        Ok(SaveOutput {
            role_id: input.role_id,
            title,
            blocks: Some(input.blocks),
        })
    }
}
