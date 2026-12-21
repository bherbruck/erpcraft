//! `document.trail`: everything a document is related to.
//!
//! Documents follow from one another: an order leads to deliveries and
//! invoices, an invoice to a payment, a document in one company to its
//! mirror in another (the link kind `intercompany`). Each step is a
//! `document_link`. The trail follows those links both ways from where it
//! starts, across every company, and returns them as a tree: the start at
//! the root, each document under the one it was reached from, with its
//! company, number, state, and the ids other systems know it by.
//!
//! It starts from a document, from an external key (the id another system
//! knows a document by), or from a reference a document's summary carries,
//! such as the customer's purchase order number on a sales order: every
//! document of that type with that reference, in every company the reader
//! may see, is a root.
//!
//! The reader sees only what they may read. A document they may not read
//! is left out, and so is everything only it leads to: the trail does not
//! walk through what it does not show, so neither the hidden documents nor
//! how many there are can be told from the answer. A start the reader may
//! not read is answered as one that does not exist.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use async_trait::async_trait;
use chrono::NaiveDate;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};
use crate::document::{self, Document};
use crate::registry::FieldType;

/// How deep a trail goes when the caller does not say.
const DEFAULT_DEPTH: u32 = 10;
const MAX_DEPTH: u32 = 25;
/// The most documents one trail returns.
const MAX_NODES: usize = 500;
/// The most roots a reference or an external key starts from.
const MAX_ROOTS: i64 = 50;
/// The most pages of [`MAX_ROOTS`] candidates read to find readable roots:
/// records the reader may not read do not crowd out those they may.
const MAX_ROOT_PAGES: i64 = 20;

pub(crate) fn commands() -> Vec<std::sync::Arc<dyn DynCommand>> {
    vec![command(Trail)]
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExternalStart {
    /// The external system, as in external_key.bind.
    pub system: String,
    /// The document type the key is of, such as sales_order.
    pub resource: String,
    /// The id the system knows the document by.
    pub id: String,
    /// The company whose document it is, when keys are per company. Left
    /// out: every company's.
    pub company_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReferenceStart {
    /// The document type, such as sales_order.
    pub doc_type: String,
    /// A text field of the type's summary (see meta.describe), such as
    /// customer_reference.
    pub field: String,
    /// The value it holds, exactly.
    pub value: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrailInput {
    /// Start from this document. Give exactly one of id, external and
    /// reference.
    pub id: Option<Uuid>,
    /// Start from the document an external system knows by this id.
    pub external: Option<ExternalStart>,
    /// Start from every document of a type whose summary holds this
    /// reference, such as a customer's purchase order number.
    pub reference: Option<ReferenceStart>,
    /// How many links away from the start the trail goes: 10 when left
    /// out, 25 at most.
    pub depth: Option<u32>,
}

/// An id another system knows a document by.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct TrailKey {
    pub system: String,
    pub external_id: String,
}

/// One document of the trail, with the documents reached from it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TrailNode {
    pub id: Uuid,
    pub doc_type: String,
    pub company_id: Uuid,
    pub company_code: Option<String>,
    pub number: Option<String>,
    /// The document's state: draft, open, posted ...
    pub status: String,
    pub doc_date: NaiveDate,
    /// How it was reached from the node above: `source` (the node above
    /// follows from it) or `result` (it follows from the node above).
    /// Absent at a root.
    pub relation: Option<String>,
    /// What the later document is to the earlier one: delivery, invoice,
    /// intercompany ...
    pub kind: Option<String>,
    /// The ids other systems know it by.
    pub external_keys: Vec<TrailKey>,
    pub children: Vec<TrailNode>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TrailOutput {
    /// The documents the trail starts from, each with what it leads to.
    pub roots: Vec<TrailNode>,
    /// How many documents the trail shows.
    pub count: usize,
    /// The trail was cut at its depth or at its size: there may be more.
    pub truncated: bool,
}

struct Trail;

#[async_trait]
impl Command for Trail {
    type Input = TrailInput;
    type Output = TrailOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "document.trail",
            "Everything a document is related to, across companies: from a document, from the \
             id an external system knows one by, or from a reference a document's summary \
             carries (such as a customer's purchase order number on sales orders), the trail \
             follows the links between documents both ways (orders to deliveries and invoices, \
             a document to its intercompany mirror in another company, and back) and returns \
             them as a tree, each document with its company, number, state and external keys. \
             Only documents the reader may read are shown, and the trail does not go through \
             one it does not show.",
        )
        .label("Document trail")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TrailInput) -> Result<TrailOutput> {
        trail(ctx, input).await
    }
}

/// The documents with these ids, by id.
async fn load(ctx: &mut Ctx<'_>, ids: &[Uuid]) -> Result<HashMap<Uuid, Document>> {
    let docs: Vec<Document> = sqlx::query_as("SELECT * FROM document WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(&mut *ctx.conn)
        .await?;
    Ok(docs.into_iter().map(|d| (d.id, d)).collect())
}

/// The documents the trail starts from, before the reader's rights: the
/// page of [`MAX_ROOTS`] at `offset`.
async fn starts(ctx: &mut Ctx<'_>, input: &TrailInput, offset: i64) -> Result<Vec<Uuid>> {
    let given = [
        input.id.is_some(),
        input.external.is_some(),
        input.reference.is_some(),
    ];
    if given.iter().filter(|g| **g).count() != 1 {
        return Err(Error::validation(
            "give exactly one of id, external and reference to start the trail from",
        ));
    }
    if let Some(id) = input.id {
        return Ok(vec![id]);
    }
    let registry = ctx.kernel.registry();
    if let Some(external) = &input.external {
        registry
            .doc_type(&external.resource)
            .map_err(|_| Error::validation("external.resource must be a document type"))?;
        return Ok(sqlx::query_scalar(
            "SELECT record_id FROM external_key
             WHERE system = $1 AND resource = $2 AND external_id = $3
               AND ($4::uuid IS NULL OR company_id = $4)
             ORDER BY created_at, record_id LIMIT $5 OFFSET $6",
        )
        .bind(&external.system)
        .bind(&external.resource)
        .bind(&external.id)
        .bind(external.company_id)
        .bind(MAX_ROOTS)
        .bind(offset)
        .fetch_all(&mut *ctx.conn)
        .await?);
    }
    let reference = input.reference.as_ref().expect("one start is given");
    let entry = registry
        .doc_type(&reference.doc_type)
        .map_err(|_| Error::validation("reference.doc_type must be a document type"))?;
    let declared = entry
        .meta
        .summary
        .iter()
        .any(|f| f.name == reference.field && matches!(f.ty, FieldType::Text));
    if !declared {
        return Err(Error::validation(format!(
            "reference.field must be a text field of the summary of {}",
            reference.doc_type
        ))
        .with_field("reference"));
    }
    let value = reference.value.trim();
    if value.is_empty() {
        return Err(Error::validation("reference.value is empty").with_field("reference"));
    }
    Ok(sqlx::query_scalar(
        "SELECT id FROM document WHERE doc_type = $1 AND summary ->> $2 = $3
         ORDER BY doc_date, created_at, id LIMIT $4 OFFSET $5",
    )
    .bind(&reference.doc_type)
    .bind(&reference.field)
    .bind(value)
    .bind(MAX_ROOTS)
    .bind(offset)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

/// Walk the trail for the reader.
pub async fn trail(ctx: &mut Ctx<'_>, input: TrailInput) -> Result<TrailOutput> {
    let depth = input.depth.unwrap_or(DEFAULT_DEPTH).min(MAX_DEPTH);
    // Page through the candidates until MAX_ROOTS readable ones are found.
    let mut roots: Vec<Uuid> = vec![];
    for page in 0..MAX_ROOT_PAGES {
        let start = starts(ctx, &input, page * MAX_ROOTS).await?;
        let full = start.len() as i64 == MAX_ROOTS && input.id.is_none();
        let readable = document::readable(ctx, &start).await?;
        roots.extend(start.into_iter().filter(|id| readable.contains(id)));
        if !full || roots.len() as i64 >= MAX_ROOTS {
            break;
        }
    }
    roots.truncate(MAX_ROOTS as usize);
    if roots.is_empty() {
        // Missing and hidden answer alike.
        return Err(Error::not_found("document"));
    }

    // Breadth first: each document hangs under the first one that reached
    // it, at the least depth.
    let mut seen: BTreeSet<Uuid> = roots.iter().copied().collect();
    // child -> (parent, relation as seen from the parent, kind)
    let mut parent: HashMap<Uuid, (Uuid, &'static str, String)> = HashMap::new();
    let mut order: Vec<Uuid> = roots.clone();
    let mut frontier = roots.clone();
    let mut truncated = false;
    for level in 0..=depth {
        if frontier.is_empty() {
            break;
        }
        let links: Vec<(Uuid, Uuid, String)> = sqlx::query_as(
            "SELECT from_id, to_id, kind FROM document_link
             WHERE from_id = ANY($1) OR to_id = ANY($1)
             ORDER BY created_at, from_id, to_id",
        )
        .bind(&frontier)
        .fetch_all(&mut *ctx.conn)
        .await?;
        // Each new document once, from the first document that links it.
        let mut found: Vec<(Uuid, Uuid, &'static str, String)> = vec![];
        let at: BTreeSet<Uuid> = frontier.iter().copied().collect();
        for (from, to, kind) in links {
            let (here, there, relation) = if at.contains(&from) {
                (from, to, "result")
            } else {
                (to, from, "source")
            };
            if seen.contains(&there) || found.iter().any(|f| f.1 == there) {
                continue;
            }
            found.push((here, there, relation, kind));
        }
        // Only what the reader may read counts, for going on and for
        // saying there is more: a hidden document is not hinted at.
        let ids: Vec<Uuid> = found.iter().map(|f| f.1).collect();
        let shown = document::readable(ctx, &ids).await?;
        found.retain(|f| shown.contains(&f.1));
        if found.is_empty() {
            break;
        }
        if level == depth {
            truncated = true;
            break;
        }
        frontier = vec![];
        for (here, there, relation, kind) in found {
            if !shown.contains(&there) {
                continue;
            }
            if order.len() >= MAX_NODES {
                truncated = true;
                break;
            }
            seen.insert(there);
            parent.insert(there, (here, relation, kind));
            order.push(there);
            frontier.push(there);
        }
        if truncated {
            break;
        }
    }

    let docs = load(ctx, &order).await?;
    let companies: Vec<Uuid> = docs.values().map(|d| d.company_id).collect();
    let codes: HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, code FROM company WHERE id = ANY($1)")
            .bind(&companies)
            .fetch_all(&mut *ctx.conn)
            .await?
            .into_iter()
            .collect();
    let keys: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT record_id, resource, system, external_id FROM external_key
         WHERE record_id = ANY($1) ORDER BY system, external_id",
    )
    .bind(&order)
    .fetch_all(&mut *ctx.conn)
    .await?;
    let mut node: BTreeMap<Uuid, TrailNode> = BTreeMap::new();
    for id in &order {
        let Some(doc) = docs.get(id) else { continue };
        let link = parent.get(id);
        node.insert(
            *id,
            TrailNode {
                id: doc.id,
                doc_type: doc.doc_type.clone(),
                company_id: doc.company_id,
                company_code: codes.get(&doc.company_id).cloned(),
                number: doc.number.clone(),
                status: doc.status.clone(),
                doc_date: doc.doc_date,
                relation: link.map(|(_, r, _)| (*r).to_owned()),
                kind: link.map(|(_, _, k)| k.clone()),
                external_keys: keys
                    .iter()
                    .filter(|(record, resource, _, _)| record == id && *resource == doc.doc_type)
                    .map(|(_, _, system, external_id)| TrailKey {
                        system: system.clone(),
                        external_id: external_id.clone(),
                    })
                    .collect(),
                children: vec![],
            },
        );
    }
    let count = node.len();
    // Children before parents: the order is breadth first, so walking it
    // backwards hangs every node under its parent once it is complete.
    for id in order.iter().rev() {
        let Some((up, _, _)) = parent.get(id) else {
            continue;
        };
        if let Some(child) = node.remove(id)
            && let Some(above) = node.get_mut(up)
        {
            above.children.insert(0, child);
        }
    }
    let roots = roots.iter().filter_map(|id| node.remove(id)).collect();
    Ok(TrailOutput {
        roots,
        count,
        truncated,
    })
}
