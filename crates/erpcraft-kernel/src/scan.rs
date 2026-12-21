//! Scan to act (#5): `scan.resolve` takes what a scanner or a camera read
//! and the station it was read at, and answers with the record it names
//! and the actions the person may take on it now.
//!
//! **How a scan is resolved.** In order, and the first that finds a record
//! the reader may read wins:
//!
//! 1. A code row ([`crate::code`]): the exact text was linked to a record
//!    with `code.link`. One text may be linked to several records (in
//!    different companies, or a box and its contents); every readable one
//!    is a match.
//! 2. A module's natural key ([`ScanKey`]): a field of an entity whose
//!    value is itself a code, such as a handling unit's SSCC or a
//!    location's code. No code row is needed.
//! 3. A GS1 string ([`crate::gs1`]): an SSCC (AI 00) names a handling unit
//!    through the keys that carry AI 00; a GTIN (AI 01) names an item
//!    through its `gtin` code rows (or keys that carry AI 01), and with a
//!    lot (AI 10) or a serial number (AI 21) the lot of that item. The
//!    parsed elements (quantity, expiry and so on) come back either way.
//!
//! **Nothing is guessed.** Text that names nothing (or nothing the reader
//! may read) is `unknown`: the answer offers `code.link` to link it, and
//! writes nothing. A record the reader may not read, or of a module turned
//! off for its company, is answered exactly as text that names nothing.
//!
//! **Actions.** Modules declare what may be done with a scanned record of
//! a resource ([`ScanAction`], through `Module::scan_actions`). An action
//! is offered when its command is installed and offered to the reader,
//! the reader holds the command's permission in the record's company (for
//! a record of no company, for all companies), the
//! record is a document in one of the command's `from_states` (if it
//! declares any), the action's line rule holds, and its [`ScanOffer`], if
//! any, says yes now. The answer gives the command and the input to run it
//! with; `scan.resolve` itself never runs it.

use std::sync::Arc;

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::command::Ctx;

/// A thing a person may do with a scanned record: a command, with the
/// scanned record's id put into its input. Declared by a module with
/// `Module::scan_actions`.
#[derive(Clone)]
pub struct ScanAction {
    /// What the scanned record must be: an entity, a document type, a
    /// record type or an owned resource (`stock_hu`, `production_order`).
    pub resource: &'static str,
    /// The command the action runs (`production_order.start_operation`).
    /// Need not be installed: the action is then never offered.
    pub command: &'static str,
    /// What the button says.
    pub label: &'static str,
    /// The input the record's id goes into; `id` unless set.
    pub record_field: &'static str,
    /// The input the code's line number goes into (an operation of an
    /// order, a line of a document). Set: the action is offered only for a
    /// code that names a line. Unset: only for one that names none.
    pub line_field: Option<&'static str>,
    /// The input the station goes into, when the scan named one.
    pub station_field: Option<&'static str>,
    /// Whether to offer it now, and what else to put in the input.
    pub offer: Option<Arc<dyn ScanOffer>>,
}

impl ScanAction {
    pub fn new(resource: &'static str, command: &'static str, label: &'static str) -> Self {
        ScanAction {
            resource,
            command,
            label,
            record_field: "id",
            line_field: None,
            station_field: None,
            offer: None,
        }
    }

    pub fn record_field(mut self, field: &'static str) -> Self {
        self.record_field = field;
        self
    }

    pub fn line_field(mut self, field: &'static str) -> Self {
        self.line_field = Some(field);
        self
    }

    pub fn station_field(mut self, field: &'static str) -> Self {
        self.station_field = Some(field);
        self
    }

    pub fn offer(mut self, offer: Arc<dyn ScanOffer>) -> Self {
        self.offer = Some(offer);
        self
    }

    /// Every name is a lowercase identifier or a command name.
    pub(crate) fn check(&self) -> std::result::Result<(), String> {
        let ident = crate::registry::is_ident;
        if !ident(self.resource) {
            return Err(format!(
                "scan action resource '{}' is not a lowercase identifier",
                self.resource
            ));
        }
        let command_ok = self
            .command
            .split_once('.')
            .is_some_and(|(a, b)| ident(a) && ident(b));
        if !command_ok {
            return Err(format!(
                "scan action command '{}' is not a command name",
                self.command
            ));
        }
        if self.label.trim().is_empty() {
            return Err(format!("scan action '{}' has no label", self.command));
        }
        for field in [Some(self.record_field), self.line_field, self.station_field]
            .into_iter()
            .flatten()
        {
            if !ident(field) {
                return Err(format!(
                    "scan action '{}' names the input '{field}', which is not a lowercase \
                     identifier",
                    self.command
                ));
            }
        }
        Ok(())
    }
}

/// Whether a [`ScanAction`] is offered for this scan now, decided by the
/// module that declares it: an operation that is ready, a pick that is
/// claimed by this person. Runs in the reader's `scan.resolve`, read only.
#[async_trait]
pub trait ScanOffer: Send + Sync + 'static {
    /// `None`: not now. `Some(input)`: offer it, with `input` added to the
    /// command's input (over the record, line and station fields).
    async fn offer(
        &self,
        ctx: &mut Ctx<'_>,
        scanned: &Scanned,
    ) -> Result<Option<Map<String, Value>>>;
}

/// The record a scan named, as a [`ScanOffer`] sees it and as the answer
/// gives it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Scanned {
    /// The entity, document type, record type or owned resource.
    pub resource: String,
    pub id: Uuid,
    /// The line of the record the code names (an operation's line
    /// number), if any.
    pub line_no: Option<i32>,
    /// The record's company; none for a record of no one company (an item).
    pub company_id: Option<Uuid>,
    /// The document's status, for a document.
    pub status: Option<String>,
    /// What the record is shown as: its display fields or number.
    pub label: String,
    /// How it was found: `code` (a linked code), `key` (a module's
    /// natural key) or `gs1` (a GS1 element string).
    pub via: String,
    /// The station the scan was made at, as given.
    pub station: Option<String>,
    /// The GS1 elements read, when the scan was a GS1 string: an action
    /// can take the quantity or the expiry from it.
    pub gs1: Option<crate::gs1::Gs1>,
}

/// A field of an entity whose value is itself a code, so that scanning it
/// needs no code row: a handling unit's code (an SSCC), a location's code,
/// a lot's number. Declared by the module that owns the entity with
/// `Module::scan_keys`.
#[derive(Debug, Clone)]
pub struct ScanKey {
    /// The entity.
    pub entity: &'static str,
    /// Its text field holding the code.
    pub field: &'static str,
    /// The GS1 application identifier that carries this key in a GS1
    /// string (`00` for an SSCC, `10` for a lot, `21` for a serial
    /// number), if any.
    pub gs1_ai: Option<&'static str>,
    /// Whether a plain scan (not GS1) of the value finds it too.
    pub plain: bool,
    /// For a key unique only within another record (a lot number within
    /// its item): the field linking to that record, and the GS1 AI that
    /// names it in the same string (`item_id` and `01`). Such a key is
    /// found only through GS1, with the other record found first.
    pub within: Option<(&'static str, &'static str)>,
}

impl ScanKey {
    /// A key found by a plain scan of its value.
    pub const fn new(entity: &'static str, field: &'static str) -> Self {
        ScanKey {
            entity,
            field,
            gs1_ai: None,
            plain: true,
            within: None,
        }
    }

    /// Carried in GS1 strings under `ai` too.
    pub const fn gs1(mut self, ai: &'static str) -> Self {
        self.gs1_ai = Some(ai);
        self
    }

    /// Unique only within the record `field` links to, which the GS1 AI
    /// `ai` names in the same string; found only through GS1.
    pub const fn within(mut self, field: &'static str, ai: &'static str) -> Self {
        self.within = Some((field, ai));
        self.plain = false;
        self
    }

    pub(crate) fn check(&self) -> std::result::Result<(), String> {
        let ident = crate::registry::is_ident;
        let mut names = vec![self.entity, self.field];
        if let Some((field, _)) = self.within {
            names.push(field);
        }
        if let Some(bad) = names.into_iter().find(|n| !ident(n)) {
            return Err(format!(
                "scan key '{}.{}' names '{bad}', which is not a lowercase identifier",
                self.entity, self.field
            ));
        }
        let ais = self.gs1_ai.into_iter().chain(self.within.map(|(_, ai)| ai));
        for ai in ais {
            if crate::gs1::spec(ai).is_none() {
                return Err(format!(
                    "scan key '{}.{}' names the GS1 AI '{ai}', which is not known",
                    self.entity, self.field
                ));
            }
        }
        if self.within.is_some() && self.gs1_ai.is_none() {
            return Err(format!(
                "scan key '{}.{}' is unique within another record but names no GS1 AI",
                self.entity, self.field
            ));
        }
        Ok(())
    }
}

// ------------------------------------------------------------ resolving

/// The most matches one scan answers with.
const MAX_MATCHES: usize = 20;
/// The longest station name.
const MAX_STATION: usize = 64;

pub(crate) fn commands() -> Vec<Arc<dyn crate::command::DynCommand>> {
    vec![crate::command::command(Resolve)]
}

/// An action offered for a scanned record: run `command` with `input`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Offered {
    pub command: String,
    /// What the button says.
    pub label: String,
    /// The input to run the command with.
    pub input: Map<String, Value>,
}

/// A record a scan named, with what the reader may do with it now.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Match {
    #[serde(flatten)]
    pub record: Scanned,
    pub actions: Vec<Offered>,
}

/// How to link a code that named nothing.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LinkOffer {
    /// `code.link`.
    pub command: String,
    /// What to give it; add the record it should name.
    pub input: Map<String, Value>,
}

/// What `scan.resolve` answers.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Resolved {
    /// found: one record; ambiguous: several; unknown: none the reader may
    /// read.
    pub outcome: String,
    /// The text as read, trimmed.
    pub value: String,
    /// The GS1 elements, when the text is a GS1 string.
    pub gs1: Option<crate::gs1::Gs1>,
    pub matches: Vec<Match>,
    /// For an unknown text, when the reader may link codes: how to link
    /// it. Nothing is linked until they do.
    pub link: Option<LinkOffer>,
}

/// A record a scan may name, before it is checked.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Candidate {
    resource: String,
    id: Uuid,
    line_no: Option<i32>,
}

/// The most rows one lookup reads before readability is checked. Rows of
/// companies the reader may read come first, so that records of other
/// companies do not crowd theirs out.
const MAX_CANDIDATES: i64 = 2000;

/// The most candidates one lookup checks the readability of.
const MAX_CHECKED: usize = 500;

/// `rows` (resource, id, line, company) with those the reader may read the
/// resource of in their company first, in their order otherwise. A
/// record of no company counts as the reader's. Only an order: each is
/// checked for itself later.
fn readers_first(
    ctx: &Ctx<'_>,
    rows: Vec<(String, Uuid, Option<i32>, Option<Uuid>)>,
) -> Vec<Candidate> {
    let mut rows: Vec<(bool, Candidate)> = rows
        .into_iter()
        .map(|(resource, id, line_no, company)| {
            let mine =
                company.is_none_or(|company| ctx.actor.can(&format!("{resource}:read"), company));
            (
                mine,
                Candidate {
                    resource,
                    id,
                    line_no,
                },
            )
        })
        .collect();
    rows.sort_by_key(|(mine, _)| !*mine);
    rows.into_iter().map(|(_, c)| c).collect()
}

/// The records code rows with the text `value` name, in `company` (or of
/// none) when one is given.
async fn by_code(
    ctx: &mut Ctx<'_>,
    values: &[String],
    company: Option<Uuid>,
) -> Result<Vec<Candidate>> {
    let rows: Vec<(String, Uuid, Option<i32>, Option<Uuid>)> = sqlx::query_as(
        "SELECT resource, record_id, line_no, company_id FROM code
         WHERE value = ANY($1) AND ($2::uuid IS NULL OR company_id IS NULL OR company_id = $2)
         ORDER BY created_at, id LIMIT $3",
    )
    .bind(values)
    .bind(company)
    .bind(MAX_CANDIDATES)
    .fetch_all(&mut *ctx.conn)
    .await?;
    Ok(readers_first(ctx, rows))
}

/// The records of the entity of `key` whose key field holds `value`, and
/// (for a key within another record) whose linking field is one of
/// `within`; in `company` (or of none) when one is given.
async fn by_key(
    ctx: &mut Ctx<'_>,
    key: &ScanKey,
    value: &str,
    within: Option<&[Uuid]>,
    company: Option<Uuid>,
) -> Result<Vec<Candidate>> {
    let Ok(meta) = ctx.kernel.registry().entity(key.entity) else {
        return Ok(vec![]);
    };
    let table = meta.table.clone();
    // Every name comes from the registry, which allows identifiers only.
    let of = match meta.company_field.as_deref() {
        Some(field) if field != "id" => format!("t.{field}::uuid"),
        _ => "NULL::uuid".to_owned(),
    };
    let field = key.field;
    let rows: Vec<(Uuid, Option<Uuid>)> = match (key.within, within) {
        (Some((linking, _)), Some(within)) => {
            sqlx::query_as(&format!(
                "SELECT t.id, {of} FROM {table} AS t
                 WHERE t.{field} = $1 AND t.{linking} = ANY($2)
                   AND ($3::uuid IS NULL OR {of} IS NULL OR {of} = $3)
                 ORDER BY t.id LIMIT $4"
            ))
            .bind(value)
            .bind(within)
            .bind(company)
            .bind(MAX_CANDIDATES)
            .fetch_all(&mut *ctx.conn)
            .await?
        }
        (Some(_), None) => return Ok(vec![]),
        (None, _) => {
            sqlx::query_as(&format!(
                "SELECT t.id, {of} FROM {table} AS t
                 WHERE t.{field} = $1 AND ($2::uuid IS NULL OR {of} IS NULL OR {of} = $2)
                 ORDER BY t.id LIMIT $3"
            ))
            .bind(value)
            .bind(company)
            .bind(MAX_CANDIDATES)
            .fetch_all(&mut *ctx.conn)
            .await?
        }
    };
    let rows = rows
        .into_iter()
        .map(|(id, of)| (key.entity.to_owned(), id, None, of))
        .collect();
    Ok(readers_first(ctx, rows))
}

/// The keys of every module, cloned.
fn keys(ctx: &Ctx<'_>) -> Vec<ScanKey> {
    ctx.kernel
        .registry()
        .scan_keys()
        .map(|(_, k)| k.clone())
        .collect()
}

/// Of `candidates`, those the reader may read, in `company` when one is
/// given (a record of no company is in every one), as [`Scanned`].
async fn visible(
    ctx: &mut Ctx<'_>,
    mut candidates: Vec<Candidate>,
    via: &str,
    company: Option<Uuid>,
    station: Option<&str>,
    gs1: Option<&crate::gs1::Gs1>,
) -> Result<Vec<Scanned>> {
    // Once each, in the order found: the reader's companies first.
    let mut seen = std::collections::BTreeSet::new();
    candidates.retain(|c| seen.insert(c.clone()));
    let mut out = Vec::new();
    for candidate in candidates.into_iter().take(MAX_CHECKED) {
        let Some(reached) =
            crate::code::reach(ctx, &candidate.resource, candidate.id, "read").await?
        else {
            continue;
        };
        if let (Some(want), Some(of)) = (company, reached.company_id)
            && want != of
        {
            continue;
        }
        let label = crate::link_name::names(ctx, &candidate.resource, &[candidate.id], None)
            .await?
            .into_iter()
            .next()
            .filter(|n| n.available)
            .map_or_else(|| candidate.id.to_string(), |n| n.label);
        let label = match candidate.line_no {
            Some(line) => format!("{label} / {line}"),
            None => label,
        };
        out.push(Scanned {
            resource: candidate.resource,
            id: candidate.id,
            line_no: candidate.line_no,
            company_id: reached.company_id,
            status: reached.status,
            label,
            via: via.to_owned(),
            station: station.map(str::to_owned),
            gs1: gs1.cloned(),
        });
        if out.len() >= MAX_MATCHES {
            break;
        }
    }
    Ok(out)
}

/// The records a GS1 string names: a handling unit by its SSCC; an item by
/// its GTIN, or the lot or serial number of that item when the string
/// gives one.
async fn by_gs1(
    ctx: &mut Ctx<'_>,
    gs1: &crate::gs1::Gs1,
    company: Option<Uuid>,
    station: Option<&str>,
) -> Result<Vec<Scanned>> {
    let keys = keys(ctx);
    let mut found = Vec::new();
    if let Some(sscc) = &gs1.sscc {
        let mut candidates = by_code(ctx, std::slice::from_ref(sscc), company).await?;
        for key in keys
            .iter()
            .filter(|k| k.gs1_ai == Some("00") && k.within.is_none())
        {
            candidates.extend(by_key(ctx, key, sscc, None, company).await?);
        }
        found = visible(ctx, candidates, "gs1", company, station, Some(gs1)).await?;
    }
    if found.is_empty()
        && let Some(gtin) = &gs1.gtin
    {
        let mut candidates = by_code(ctx, std::slice::from_ref(gtin), company).await?;
        for key in keys
            .iter()
            .filter(|k| k.gs1_ai == Some("01") && k.within.is_none())
        {
            candidates.extend(by_key(ctx, key, gtin, None, company).await?);
        }
        let items = visible(ctx, candidates, "gs1", company, station, Some(gs1)).await?;
        let item_ids: Vec<Uuid> = items.iter().map(|s| s.id).collect();
        let mut parts = Vec::new();
        for (ai, value) in [("10", &gs1.lot), ("21", &gs1.serial)] {
            let Some(value) = value else { continue };
            for key in keys
                .iter()
                .filter(|k| k.gs1_ai == Some(ai) && k.within.is_some_and(|(_, of)| of == "01"))
            {
                parts.extend(by_key(ctx, key, value, Some(&item_ids), company).await?);
            }
        }
        let parts = if item_ids.is_empty() {
            vec![]
        } else {
            visible(ctx, parts, "gs1", company, station, Some(gs1)).await?
        };
        found = if parts.is_empty() { items } else { parts };
    }
    Ok(found)
}

/// The actions the reader may take on `scanned` now.
async fn actions(ctx: &mut Ctx<'_>, scanned: &Scanned) -> Result<Vec<Offered>> {
    let registry = ctx.kernel.registry();
    let declared: Vec<ScanAction> = registry
        .scan_actions()
        .filter(|(_, a)| a.resource == scanned.resource)
        .map(|(_, a)| a.clone())
        .collect();
    let mut out = Vec::new();
    for action in declared {
        if action.line_field.is_some() != scanned.line_no.is_some() {
            continue;
        }
        let Ok(entry) = registry.command(action.command) else {
            continue;
        };
        let meta = &entry.meta;
        if meta.sensitive || !meta.offered_to(registry, ctx.actor) {
            continue;
        }
        // In the record's company; for a record of no company (an item),
        // for all companies, as changing what all companies share takes.
        let may = match (&meta.permission, scanned.company_id) {
            (None, _) => true,
            (Some(permission), Some(company)) => ctx.actor.can(permission, company),
            (Some(permission), None) => ctx.actor.can_global(permission),
        };
        if !may {
            continue;
        }
        if !meta.from_states.is_empty()
            && registry.doc_type(&scanned.resource).is_ok()
            && !scanned
                .status
                .as_ref()
                .is_some_and(|s| meta.from_states.contains(s))
        {
            continue;
        }
        if let Some(company) = scanned.company_id
            && crate::zone::is_off(registry, &mut *ctx.conn, &meta.module, company).await?
        {
            continue;
        }
        let mut input = Map::new();
        input.insert(
            action.record_field.into(),
            Value::from(scanned.id.to_string()),
        );
        if let (Some(field), Some(line)) = (action.line_field, scanned.line_no) {
            input.insert(field.into(), Value::from(line));
        }
        if let (Some(field), Some(station)) = (action.station_field, &scanned.station) {
            input.insert(field.into(), Value::from(station.clone()));
        }
        if let Some(offer) = &action.offer {
            match offer.offer(ctx, scanned).await? {
                Some(extra) => input.extend(extra),
                None => continue,
            }
        }
        out.push(Offered {
            command: action.command.to_owned(),
            label: action.label.to_owned(),
            input,
        });
    }
    Ok(out)
}

/// Resolve a scan as the reader: see the module docs.
pub async fn resolve(
    ctx: &mut Ctx<'_>,
    raw: &str,
    station: Option<&str>,
    company: Option<Uuid>,
) -> Result<Resolved> {
    let value = raw
        .trim_matches(|c: char| c.is_whitespace() && c != crate::gs1::GS)
        .to_owned();
    if value.is_empty() {
        return Err(Error::field("raw", "is required"));
    }
    if value.chars().count() > crate::code::MAX_LEN {
        return Err(Error::field(
            "raw",
            format!("is longer than {} characters", crate::code::MAX_LEN),
        ));
    }
    let station = station.map(str::trim).filter(|s| !s.is_empty());
    if station.is_some_and(|s| s.chars().count() > MAX_STATION) {
        return Err(Error::field(
            "station",
            format!("is longer than {MAX_STATION} characters"),
        ));
    }
    let gs1 = crate::gs1::parse(&value).ok().flatten();

    // 1. Code rows, by the text and by the GTIN it may be.
    let mut values = vec![value.clone()];
    values.extend(crate::gs1::gtin14(&value).filter(|g| *g != value));
    let candidates = by_code(ctx, &values, company).await?;
    let mut found = visible(ctx, candidates, "code", company, station, gs1.as_ref()).await?;
    // 2. Natural keys.
    if found.is_empty() {
        let mut candidates = Vec::new();
        for key in keys(ctx).iter().filter(|k| k.plain) {
            candidates.extend(by_key(ctx, key, &value, None, company).await?);
        }
        found = visible(ctx, candidates, "key", company, station, gs1.as_ref()).await?;
    }
    // 3. GS1.
    if found.is_empty()
        && let Some(gs1) = &gs1
    {
        found = by_gs1(ctx, gs1, company, station).await?;
    }

    let mut matches = Vec::with_capacity(found.len());
    for record in found {
        let actions = actions(ctx, &record).await?;
        matches.push(Match { record, actions });
    }
    let outcome = match matches.len() {
        0 => "unknown",
        1 => "found",
        _ => "ambiguous",
    };
    let registry = ctx.kernel.registry();
    let link = (matches.is_empty()
        && registry
            .command("code.link")
            .is_ok_and(|e| e.meta.offered_to(registry, ctx.actor)))
    .then(|| {
        let symbology = if gs1
            .as_ref()
            .is_some_and(|g| g.sscc.is_some() && g.elements.len() == 1)
        {
            "sscc"
        } else if gs1.is_some() {
            "gs1_128"
        } else if crate::gs1::gtin14(&value).is_some() {
            "gtin"
        } else {
            "code128"
        };
        let mut input = Map::new();
        let linked = match (symbology, &gs1) {
            ("sscc", Some(g)) => g.sscc.clone().unwrap_or_else(|| value.clone()),
            _ => value.clone(),
        };
        input.insert("value".into(), Value::from(linked));
        input.insert("symbology".into(), Value::from(symbology));
        LinkOffer {
            command: "code.link".into(),
            input,
        }
    });
    Ok(Resolved {
        outcome: outcome.into(),
        value,
        gs1,
        matches,
        link,
    })
}

#[derive(serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResolveInput {
    /// What the scanner, the camera or the person typed read: plain text,
    /// or a GS1 string (with an AIM identifier such as ]C1, GS separators,
    /// or AIs in brackets).
    raw: String,
    /// Where it was scanned: a station, a work center, a dock, as the
    /// screen names it. Passed to the actions that take it.
    station: Option<String>,
    /// Only records of this company (and records of no one company).
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
}

struct Resolve;

#[async_trait]
impl crate::command::Command for Resolve {
    type Input = ResolveInput;
    type Output = Resolved;

    fn spec(&self) -> crate::command::CommandSpec {
        crate::command::CommandSpec::query(
            "scan.resolve",
            "What a scan names: the record a code, a module's key (such as an SSCC) or a GS1 \
             string points to, and the actions you may take on it now, each a command with its \
             input. Text that names nothing you may read is 'unknown' and offers code.link; \
             nothing is ever guessed or written.",
        )
        .label("Scan")
        .resource("scan")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ResolveInput) -> Result<Resolved> {
        resolve(ctx, &input.raw, input.station.as_deref(), input.company_id).await
    }
}
