//! Lot continuity across companies.
//!
//! When the buying company receives goods against a purchase order that
//! mirrors a sister company's sales order, each lot it receives is linked
//! to the seller's lot of the same item and code that the seller delivered
//! on that order line: the stock ledger's `origin_lot_id`. Traces then go
//! from one company's lot to the other's, for a reader who may read both.
//!
//! A subscriber links the lots after the receipt is posted;
//! `intercompany.link_lots` does it again by hand (for a receipt posted
//! before the seller's delivery was, for example). A lot already linked
//! keeps its origin, and only a lot whose goods first came in with this
//! receipt is linked: a lot of the same code the buyer already had, from
//! another vendor or its own production, is left alone.

use erpcraft_kernel::document::{self, Document};
use erpcraft_kernel::outbox::{Event, Subscriber};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Kernel, PgConnection, Result, async_trait,
    schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const PURCHASE_RECEIPT: &str = "purchase_receipt";

/// Link the lots `receipt_id` brought in to the seller's lots they are.
/// Returns how many were linked now.
async fn link(conn: &mut PgConnection, receipt_id: Uuid) -> Result<i64> {
    // The receipt's lots, through its line's mirrored purchase order line
    // to the seller's sales order line, its deliveries, and the lots they
    // took out, matched by item and code.
    let pairs: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT bl.id, sl.id
         FROM posting p
         JOIN stock_entry e ON e.posting_id = p.id AND e.qty > 0 AND e.reverses_id IS NULL
         JOIN stock_entry_lot el ON el.entry_id = e.id
         JOIN stock_lot bl ON bl.id = el.lot_id
         JOIN purchase_receipt_line rl ON rl.id = e.source_line_id
         JOIN intercompany_line il ON il.mirror_line_id = rl.order_line_id
         JOIN sales_delivery_line dl ON dl.order_line_id = il.source_line_id
         JOIN stock_entry se ON se.source_line_id = dl.id AND se.qty < 0
             AND se.reverses_id IS NULL
             AND NOT EXISTS (SELECT 1 FROM stock_entry r WHERE r.reverses_id = se.id)
         JOIN stock_entry_lot sel ON sel.entry_id = se.id
         JOIN stock_lot sl ON sl.id = sel.lot_id AND sl.item_id = bl.item_id
             AND sl.code = bl.code AND sl.company_id <> bl.company_id
         WHERE p.document_id = $1 AND bl.origin_lot_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM stock_entry r WHERE r.reverses_id = e.id)
           -- The lot's goods came in first with this receipt: a lot of the
           -- same code that was on hand before, from another vendor or
           -- made here, is another lot that happens to share the code.
           AND NOT EXISTS (
               SELECT 1 FROM stock_entry_lot oel
               JOIN stock_entry oe ON oe.id = oel.entry_id
               WHERE oel.lot_id = bl.id AND oel.qty > 0 AND oe.posting_id <> p.id
                 AND oe.reverses_id IS NULL
                 AND NOT EXISTS (SELECT 1 FROM stock_entry r WHERE r.reverses_id = oe.id)
                 AND (oe.seq IS NULL OR e.seq IS NULL OR oe.seq < e.seq))
         ORDER BY bl.id, sl.id",
    )
    .bind(receipt_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut linked = 0;
    let mut done = std::collections::BTreeSet::new();
    for (lot, origin) in pairs {
        // A lot code delivered twice by the seller is one lot there too.
        if done.insert(lot) && erpcraft_stock::lot_source::set_origin(conn, lot, origin).await? {
            linked += 1;
        }
    }
    Ok(linked)
}

/// Hears the buyer's posted receipts and links their lots.
pub(crate) struct LotLinking;

#[async_trait]
impl Subscriber for LotLinking {
    fn name(&self) -> &'static str {
        "intercompany_lots"
    }

    fn wants(&self, topic: &str) -> bool {
        topic == "purchase_receipt.post"
    }

    async fn handle(&self, kernel: &Kernel, event: &Event) -> Result<()> {
        let Some(receipt_id) = document::body::uuid(&event.payload["input"]["id"]) else {
            return Ok(());
        };
        let mut tx = kernel.pool().begin().await?;
        link(&mut tx, receipt_id).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkInput {
    /// The posted purchase receipt whose lots to link.
    id: Uuid,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct LinkOutput {
    /// How many of the receipt's lots were linked now to the selling
    /// company's lots.
    linked: i64,
}

pub(crate) struct LinkLots;

#[async_trait]
impl Command for LinkLots {
    type Input = LinkInput;
    type Output = LinkOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "intercompany.link_lots",
            "Link the lots a posted purchase receipt brought in from a sister company to that \
             company's lots: each received lot to the seller's lot of the same item and code \
             delivered on the sales order line the purchase order line mirrors. A lot already \
             linked keeps its link; a lot the buyer had before this receipt is not linked. \
             Done by itself when a receipt is posted; run it again for a receipt posted before \
             the seller's delivery.",
        )
        .permission("intercompany:mirror")
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LinkInput) -> Result<LinkOutput> {
        let doc: Option<Document> =
            sqlx::query_as("SELECT * FROM document WHERE id = $1 AND doc_type = $2")
                .bind(input.id)
                .bind(PURCHASE_RECEIPT)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        // Missing and not the caller's answer alike.
        let doc = doc
            .filter(|d| {
                ctx.actor.can("intercompany:mirror", d.company_id)
                    && ctx.actor.can("purchase_receipt:read", d.company_id)
            })
            .ok_or_else(|| Error::not_found("there is no such purchase receipt"))?;
        if doc.status != "posted" {
            return Err(Error::state("only a posted receipt's lots are linked"));
        }
        let linked = link(&mut *ctx.conn, doc.id).await?;
        if linked == 0 {
            ctx.no_change();
        }
        Ok(LinkOutput { linked })
    }
}
