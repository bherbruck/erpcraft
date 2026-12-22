//! A ticket's steps: weighing in and out (or once, against a stored
//! tare), recording a ticket weighed elsewhere, readings, linking it to
//! the document it is for, drafting a purchase receipt for its net, and
//! voiding or correcting it.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::command::{Options, execute};
use erpcraft_kernel::document::{self, Document, DocumentView};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, Uuid, async_trait, new_id,
    schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::events;
use crate::ticket::{
    self, COMPLETE, CORRECTION, LINK_KIND, OPEN, ReadingInput, SCALE_TICKET, Scale, Ticket, VOIDED,
    scale_of, vehicle_of,
};
use crate::units;

/// Lock a ticket for `action`, checking `scale_ticket:<action>`.
async fn lock(ctx: &mut Ctx<'_>, id: Uuid, action: &str) -> Result<Document> {
    document::lock(ctx, SCALE_TICKET, id, action).await
}

fn refuse(doc: &Document, what: &str) -> Error {
    Error::state(format!(
        "a scale ticket that is {} cannot be {what}",
        doc.status
    ))
}

/// Which weight a ticket's first weighing is: the loaded vehicle for goods
/// coming in or moving, the empty one for goods going out.
fn first_slot(direction: &str) -> &'static str {
    if direction == "out" { "tare" } else { "gross" }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IdInput {
    /// The ticket.
    id: Uuid,
}

/// Run a command of another module as the caller, in its own transaction:
/// a call to a connection.
async fn ask(ctx: &Ctx<'_>, command: &str, input: Value) -> Result<Value> {
    execute(
        ctx.kernel,
        ctx.actor,
        command,
        input,
        Options {
            origin: ctx.origin().clone(),
            ..Options::default()
        },
    )
    .await
}

/// The weight a scale reads now, through its connection's read action,
/// as the caller. The answer is `{weight, uom, stable}`; an unstable
/// reading is refused. Not read in a run that will not stay.
pub(crate) async fn read_scale(ctx: &Ctx<'_>, scale: &Scale) -> Result<(Decimal, String)> {
    let (Some(connection), Some(action)) = (
        scale.connection_id,
        scale.read_action.clone().filter(|a| !a.is_empty()),
    ) else {
        return Err(Error::field(
            "weight",
            format!(
                "is needed: the scale {} has no connection to read it from",
                scale.code
            ),
        ));
    };
    if ctx.is_trial() {
        return Err(Error::validation(
            "a scale is not read in a preview or a trial run: give the weight",
        )
        .with_field("weight"));
    }
    if !ctx.kernel.registry().has_command("connection.call") {
        return Err(Error::field(
            "weight",
            "is needed: connections are not installed to read the scale",
        ));
    }
    let key = format!("weighing:read:{}:{}", scale.id, new_id().simple());
    let call = ask(
        ctx,
        "connection.call",
        json!({ "id": connection, "action": action, "input": { "scale": scale.code }, "key": key }),
    )
    .await?;
    if call["status"].as_str() != Some("succeeded") {
        return Err(Error::validation(format!(
            "the scale {} did not answer: {}",
            scale.code,
            call["error"].as_str().unwrap_or("no reading")
        )));
    }
    let result = &call["result"];
    if result["stable"] == json!(false) {
        return Err(Error::validation(format!(
            "the scale {} is not stable yet",
            scale.code
        )));
    }
    let weight = erpcraft_kernel::document::body::decimal(&result["weight"])
        .ok_or_else(|| Error::validation(format!("the scale {} answered no weight", scale.code)))?;
    let uom = result["uom"]
        .as_str()
        .unwrap_or(&scale.weight_uom)
        .to_owned();
    units::check(&uom, "weight_uom")?;
    Ok((weight, uom))
}

/// The permission to give a weight instead of reading it from a scale.
pub(crate) const ENTER_WEIGHT: &str = "scale_ticket:enter_weight";

/// A weight given or read, in the ticket's unit `to`, checked against the
/// scale's capacity, with where it came from: `weighed` when read from the
/// scale, `entered` when given. A given weight takes
/// `scale_ticket:enter_weight`: who may open a ticket may not, by that
/// alone, type its weights.
async fn weight_on(
    ctx: &Ctx<'_>,
    scale: &Scale,
    given: Option<Decimal>,
    given_uom: Option<&str>,
    to: &str,
) -> Result<(Decimal, &'static str)> {
    let (weight, uom, source) = match given {
        Some(w) => {
            ctx.require(ENTER_WEIGHT, scale.company_id)?;
            (
                w,
                given_uom.unwrap_or(&scale.weight_uom).to_owned(),
                "entered",
            )
        }
        None => {
            let (w, uom) = read_scale(ctx, scale).await?;
            (w, uom, "weighed")
        }
    };
    units::check(&uom, "weight_uom")?;
    if weight <= Decimal::ZERO {
        return Err(Error::field("weight", "must be more than zero"));
    }
    if let Some(capacity) = scale.capacity
        && units::convert(weight, &uom, &scale.weight_uom)? > capacity
    {
        return Err(Error::field(
            "weight",
            format!(
                "is more than the scale {} can weigh ({} {})",
                scale.code,
                capacity.normalize(),
                scale.weight_uom
            ),
        ));
    }
    Ok((units::convert(weight, &uom, to)?, source))
}

/// The stored tare of a vehicle, in `uom`, if it may still be used.
async fn stored_tare(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    vehicle: Option<Uuid>,
    uom: &str,
) -> Result<Decimal> {
    let vehicle = vehicle
        .ok_or_else(|| Error::field("vehicle_id", "is needed to weigh against a stored tare"))?;
    let v = vehicle_of(&mut *ctx.conn, company, vehicle).await?;
    let tare = v.tare.ok_or_else(|| {
        Error::field(
            "vehicle_id",
            format!("the vehicle {} has no stored tare", v.code),
        )
    })?;
    let days: Option<i32> =
        sqlx::query_scalar("SELECT stored_tare_days FROM weighing_settings WHERE company_id = $1")
            .bind(company)
            .fetch_optional(&mut *ctx.conn)
            .await?
            .flatten();
    if let Some(days) = days {
        let fresh = v
            .tare_at
            .is_some_and(|at| at + chrono::Duration::days(days.into()) >= Utc::now());
        if !fresh {
            return Err(Error::field(
                "vehicle_id",
                format!(
                    "the stored tare of the vehicle {} is older than {days} days: weigh it empty",
                    v.code
                ),
            ));
        }
    }
    units::convert(tare, &v.tare_uom, uom)
}

/// Set one weight of a ticket, with where it came from (weighed, entered,
/// or for a tare stored).
async fn set_weight(
    ctx: &mut Ctx<'_>,
    id: Uuid,
    slot: &str,
    weight: Decimal,
    at: DateTime<Utc>,
    scale: Option<Uuid>,
    source: Option<&str>,
) -> Result<()> {
    let sql = if slot == "gross" {
        "UPDATE weighing_ticket SET gross = $2, gross_at = $3, gross_scale_id = $4,
             gross_source = $5
         WHERE document_id = $1"
    } else {
        "UPDATE weighing_ticket SET tare = $2, tare_at = $3, tare_scale_id = $4, tare_source = $5
         WHERE document_id = $1"
    };
    sqlx::query(sql)
        .bind(id)
        .bind(weight)
        .bind(at)
        .bind(scale)
        .bind(source)
        .execute(&mut *ctx.conn)
        .await?;
    Ok(())
}

/// Note a change made outside the body: the document's version moves and
/// its summary is worked out again.
async fn touched(ctx: &mut Ctx<'_>, doc: &mut Document) -> Result<()> {
    sqlx::query("UPDATE document SET version = version + 1, updated_at = now() WHERE id = $1")
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
    doc.version += 1;
    document::refresh_summary(ctx, doc).await
}

/// Complete a ticket that has both weights: the heavier is the gross (a
/// vehicle that came in empty and left loaded swaps them), the net is
/// worked out, and `weighing.ticket_completed` is published.
async fn complete(ctx: &mut Ctx<'_>, doc: &mut Document) -> Result<()> {
    let before = ticket::row(&mut *ctx.conn, doc.id).await?;
    // A stored tare is the vehicle empty: a load lighter than it is not
    // swapped into a tare that was never weighed.
    if before.tare_source.as_deref() == Some("stored")
        && let (Some(gross), Some(tare)) = (before.gross, before.tare)
        && gross <= tare
    {
        return Err(Error::field(
            "weight",
            "is not more than the vehicle's stored tare: weigh it empty",
        ));
    }
    sqlx::query(
        "UPDATE weighing_ticket SET
            gross = GREATEST(gross, tare), tare = LEAST(gross, tare),
            gross_at = CASE WHEN gross >= tare THEN gross_at ELSE tare_at END,
            tare_at = CASE WHEN gross >= tare THEN tare_at ELSE gross_at END,
            gross_scale_id = CASE WHEN gross >= tare THEN gross_scale_id ELSE tare_scale_id END,
            tare_scale_id = CASE WHEN gross >= tare THEN tare_scale_id ELSE gross_scale_id END,
            gross_source = CASE WHEN gross >= tare THEN gross_source ELSE tare_source END,
            tare_source = CASE WHEN gross >= tare THEN tare_source ELSE gross_source END,
            net = GREATEST(gross, tare) - LEAST(gross, tare)
         WHERE document_id = $1",
    )
    .bind(doc.id)
    .execute(&mut *ctx.conn)
    .await?;
    let t = ticket::row(&mut *ctx.conn, doc.id).await?;
    if t.net.is_none_or(|n| n <= Decimal::ZERO) {
        return Err(Error::validation(
            "the two weighings are the same: the load weighs nothing",
        ));
    }
    sqlx::query("UPDATE document SET version = version + 1 WHERE id = $1")
        .bind(doc.id)
        .execute(&mut *ctx.conn)
        .await?;
    doc.version += 1;
    document::transition(ctx, doc, COMPLETE).await?;
    let t = ticket::row(&mut *ctx.conn, doc.id).await?;
    let mut t = t;
    t.readings = ticket::readings(&mut *ctx.conn, doc.id).await?;
    ctx.publish(events::COMPLETED, json!(t)).await
}

/// What a ticket is of.
pub(crate) struct Load {
    /// The vehicle weighed.
    vehicle_id: Option<Uuid>,
    /// Who the goods come from or go to, by id.
    party_id: Option<Uuid>,
    /// customer or vendor; vendor in and customer out when omitted.
    party_entity: Option<String>,
    /// The item, by id.
    item_id: Option<Uuid>,
    /// Where the goods are taken from or put, by id.
    warehouse_id: Option<Uuid>,
    /// A reference written on the ticket.
    reference: Option<String>,
    /// Notes.
    notes: Option<String>,
    /// What was measured of the load.
    readings: Vec<ReadingInput>,
}

/// Create an open ticket with its first weight in `slot`.
#[allow(clippy::too_many_arguments)]
async fn create(
    ctx: &mut Ctx<'_>,
    company: Uuid,
    direction: &str,
    scale: &Scale,
    load: Load,
    at: DateTime<Utc>,
    source: Option<(String, String)>,
    corrects: Option<Uuid>,
) -> Result<Document> {
    ctx.require("scale_ticket:create", company)?;
    if !["in", "out", "transfer"].contains(&direction) {
        return Err(Error::field("direction", "is in, out or transfer"));
    }
    let created = document::create(
        ctx,
        document::NewDocument {
            doc_type: SCALE_TICKET.into(),
            company_id: company,
            doc_date: at.date_naive(),
            memo: None,
            body: json!({
                "direction": direction,
                "scale_id": scale.id,
                "vehicle_id": load.vehicle_id,
                "party_id": load.party_id,
                "party_entity": load.party_entity,
                "item_id": load.item_id,
                "warehouse_id": load.warehouse_id,
                "reference": load.reference,
                "notes": load.notes,
                "readings": load.readings,
            }),
        },
    )
    .await?;
    let mut doc = created.header;
    if let Some((system, id)) = source {
        let system = ticket::text(Some(system), "source_system", 100)?
            .ok_or_else(|| Error::field("source_system", "must not be empty"))?;
        let id = ticket::text(Some(id), "external_id", 200)?
            .ok_or_else(|| Error::field("external_id", "must not be empty"))?;
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM weighing_ticket WHERE company_id = $1
                 AND source_system = $2 AND external_id = $3 AND voided_at IS NULL)",
        )
        .bind(company)
        .bind(&system)
        .bind(&id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if taken {
            return Err(Error::duplicate(format!(
                "a ticket from {system} with the id {id} is already received; void it to receive \
                 it again, or send it with $external_key to get the one received"
            )));
        }
        sqlx::query(
            "UPDATE weighing_ticket SET source_system = $2, external_id = $3
             WHERE document_id = $1",
        )
        .bind(doc.id)
        .bind(system)
        .bind(id)
        .execute(&mut *ctx.conn)
        .await?;
    }
    if let Some(corrects) = corrects {
        sqlx::query("UPDATE weighing_ticket SET corrects_id = $2 WHERE document_id = $1")
            .bind(doc.id)
            .bind(corrects)
            .execute(&mut *ctx.conn)
            .await?;
    }
    // A ticket is numbered when it is opened: its number is printed on
    // the slip the driver takes.
    document::assign_number(ctx, &mut doc).await?;
    Ok(doc)
}

fn source(system: Option<String>, id: Option<String>) -> Result<Option<(String, String)>> {
    match (system, id) {
        (Some(s), Some(i)) => Ok(Some((s, i))),
        (None, None) => Ok(None),
        _ => Err(Error::field(
            "external_id",
            "is given with source_system, or neither is",
        )),
    }
}

// --------------------------------------------------------------- weigh_in

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WeighInInput {
    /// The company.
    company_id: Uuid,
    /// in (from a vendor), out (to a customer) or transfer (between the
    /// company's own places).
    direction: String,
    /// The scale.
    scale_id: Uuid,
    /// The weight, typed (kept as entered; takes
    /// scale_ticket:enter_weight); read from the scale's connection when
    /// omitted.
    weight: Option<Decimal>,
    /// The weight's unit; the scale's when omitted.
    weight_uom: Option<String>,
    /// When it was weighed; now when omitted.
    weighed_at: Option<DateTime<Utc>>,
    /// The weight is the loaded vehicle's and the vehicle's stored tare
    /// completes the ticket at once (one pass).
    #[serde(default)]
    stored_tare: bool,
    /// The system the ticket comes from (the scale's software), with
    /// `external_id`.
    source_system: Option<String>,
    /// The ticket's id in that system.
    external_id: Option<String>,
    /// The vehicle weighed.
    vehicle_id: Option<Uuid>,
    /// Who the goods come from or go to, by id.
    party_id: Option<Uuid>,
    /// customer or vendor; vendor in and customer out when omitted.
    party_entity: Option<String>,
    /// The item, by id.
    item_id: Option<Uuid>,
    /// Where the goods are taken from or put, by id.
    warehouse_id: Option<Uuid>,
    /// A reference written on the ticket.
    reference: Option<String>,
    /// Notes.
    notes: Option<String>,
    /// What was measured of the load.
    #[serde(default)]
    readings: Vec<ReadingInput>,
}

pub struct WeighIn;

#[async_trait]
impl Command for WeighIn {
    type Input = WeighInInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.weigh_in",
            "Weigh a vehicle as it arrives and open a scale ticket, numbered at once. For goods \
             coming in or moving the weight is the gross (loaded); for goods going out it is \
             the tare (empty). scale_ticket.weigh_out takes the other weight. With stored_tare \
             the weight is the gross and the vehicle's stored tare completes the ticket in one \
             pass. Without a weight the scale is read through its connection. A scale's \
             software sends tickets with $external_key so that one sent twice is one ticket. \
             Takes scale_ticket:create; a weight given rather than read is kept as entered \
             and takes scale_ticket:enter_weight.",
        )
        .label("Weigh in")
        .permission("scale_ticket:create")
        .creates(SCALE_TICKET)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: WeighInInput) -> Result<DocumentView> {
        ctx.require("scale_ticket:create", input.company_id)?;
        let scale = scale_of(&mut *ctx.conn, input.company_id, input.scale_id, "scale_id").await?;
        let uom = scale.weight_uom.clone();
        let (weight, weight_source) =
            weight_on(ctx, &scale, input.weight, input.weight_uom.as_deref(), &uom).await?;
        let at = input.weighed_at.unwrap_or_else(Utc::now);
        let tare = if input.stored_tare {
            Some(stored_tare(ctx, input.company_id, input.vehicle_id, &uom).await?)
        } else {
            None
        };
        let source = source(input.source_system, input.external_id)?;
        let mut doc = create(
            ctx,
            input.company_id,
            &input.direction,
            &scale,
            Load {
                vehicle_id: input.vehicle_id,
                party_id: input.party_id,
                party_entity: input.party_entity,
                item_id: input.item_id,
                warehouse_id: input.warehouse_id,
                reference: input.reference,
                notes: input.notes,
                readings: input.readings,
            },
            at,
            source,
            None,
        )
        .await?;
        match tare {
            Some(tare) => {
                let s = Some(weight_source);
                set_weight(ctx, doc.id, "gross", weight, at, Some(scale.id), s).await?;
                set_weight(ctx, doc.id, "tare", tare, at, None, Some("stored")).await?;
                complete(ctx, &mut doc).await?;
            }
            None => {
                let slot = first_slot(&input.direction);
                let s = Some(weight_source);
                set_weight(ctx, doc.id, slot, weight, at, Some(scale.id), s).await?;
                touched(ctx, &mut doc).await?;
            }
        }
        document::get(ctx, SCALE_TICKET, doc.id).await
    }
}

// -------------------------------------------------------------- weigh_out

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WeighOutInput {
    /// The open ticket.
    id: Uuid,
    /// The scale; the ticket's first scale when omitted.
    scale_id: Option<Uuid>,
    /// The weight, typed (kept as entered; takes
    /// scale_ticket:enter_weight); read from the scale's connection when
    /// omitted.
    weight: Option<Decimal>,
    /// The weight's unit; the scale's when omitted.
    weight_uom: Option<String>,
    /// When it was weighed; now when omitted.
    weighed_at: Option<DateTime<Utc>>,
    /// Keep the empty weight as the vehicle's stored tare, for its next
    /// one-pass weighing. Takes vehicle:update.
    #[serde(default)]
    store_tare: bool,
}

pub struct WeighOut;

#[async_trait]
impl Command for WeighOut {
    type Input = WeighOutInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.weigh_out",
            "Weigh the vehicle of an open scale ticket as it leaves: the second weight. The \
             heavier of the two is the gross and the lighter the tare, each with when it was \
             weighed; the net is their difference and the ticket is complete. With store_tare \
             the empty weight becomes the vehicle's stored tare. Takes scale_ticket:update; a \
             weight given rather than read is kept as entered and takes \
             scale_ticket:enter_weight.",
        )
        .label("Weigh out")
        .permission("scale_ticket:update")
        .from_states(&[OPEN])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: WeighOutInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "update").await?;
        if doc.status != OPEN {
            return Err(refuse(&doc, "weighed again"));
        }
        let t = ticket::row(&mut *ctx.conn, doc.id).await?;
        let scale = scale_of(
            &mut *ctx.conn,
            doc.company_id,
            input.scale_id.unwrap_or(t.scale_id),
            "scale_id",
        )
        .await?;
        let (weight, source) = weight_on(
            ctx,
            &scale,
            input.weight,
            input.weight_uom.as_deref(),
            &t.weight_uom,
        )
        .await?;
        let at = input.weighed_at.unwrap_or_else(Utc::now);
        let slot = if t.gross.is_none() { "gross" } else { "tare" };
        set_weight(ctx, doc.id, slot, weight, at, Some(scale.id), Some(source)).await?;
        complete(ctx, &mut doc).await?;
        if input.store_tare {
            let vehicle = t.vehicle_id.ok_or_else(|| {
                Error::field(
                    "store_tare",
                    "the ticket names no vehicle to keep a tare for",
                )
            })?;
            ctx.require("vehicle:update", doc.company_id)?;
            let done = ticket::row(&mut *ctx.conn, doc.id).await?;
            sqlx::query(
                "UPDATE weighing_vehicle SET tare = $2, tare_uom = $3, tare_at = $4,
                     tare_scale_id = $5
                 WHERE id = $1",
            )
            .bind(vehicle)
            .bind(done.tare)
            .bind(&done.weight_uom)
            .bind(done.tare_at)
            .bind(done.tare_scale_id)
            .execute(&mut *ctx.conn)
            .await?;
            ctx.touch("vehicle", vehicle);
        }
        document::get(ctx, SCALE_TICKET, doc.id).await
    }
}

// ------------------------------------------------------------------ record

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordInput {
    /// The company.
    company_id: Uuid,
    /// in, out or transfer.
    direction: String,
    /// The scale it was weighed on.
    scale_id: Uuid,
    /// The unit of the weights; the scale's when omitted.
    weight_uom: Option<String>,
    /// The gross weight (loaded).
    gross: Decimal,
    /// When the gross was weighed; now when omitted.
    gross_at: Option<DateTime<Utc>>,
    /// The tare weight (empty); the vehicle's stored tare when omitted.
    tare: Option<Decimal>,
    /// When the tare was weighed; the gross's time when omitted.
    tare_at: Option<DateTime<Utc>>,
    /// The system the ticket comes from, with `external_id`.
    source_system: Option<String>,
    /// The ticket's id in that system.
    external_id: Option<String>,
    /// The vehicle weighed.
    vehicle_id: Option<Uuid>,
    /// Who the goods come from or go to, by id.
    party_id: Option<Uuid>,
    /// customer or vendor; vendor in and customer out when omitted.
    party_entity: Option<String>,
    /// The item, by id.
    item_id: Option<Uuid>,
    /// Where the goods are taken from or put, by id.
    warehouse_id: Option<Uuid>,
    /// A reference written on the ticket.
    reference: Option<String>,
    /// Notes.
    notes: Option<String>,
    /// What was measured of the load.
    #[serde(default)]
    readings: Vec<ReadingInput>,
}

pub struct Record;

#[async_trait]
impl Command for Record {
    type Input = RecordInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.record",
            "Record a complete scale ticket weighed elsewhere, such as by a scale's own \
             software: its gross and tare with when each was weighed (the vehicle's stored \
             tare when no tare is given), and its readings. Sent with $external_key by a \
             service principal, a ticket sent twice is one ticket. The weights are given, so it \
             takes scale_ticket:enter_weight as well as scale_ticket:create; they are kept as \
             weighed when the ticket names its source_system, as entered otherwise.",
        )
        .label("Record ticket")
        .permission("scale_ticket:create")
        .creates(SCALE_TICKET)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<DocumentView> {
        ctx.require("scale_ticket:create", input.company_id)?;
        let scale = scale_of(&mut *ctx.conn, input.company_id, input.scale_id, "scale_id").await?;
        let uom = scale.weight_uom.clone();
        // The weights are given, not read here: that takes
        // scale_ticket:enter_weight. Sent from a scale's own system (with
        // source_system) they are its weighings; otherwise typed.
        let given = if input.source_system.is_some() {
            "weighed"
        } else {
            "entered"
        };
        let (gross, _) = weight_on(
            ctx,
            &scale,
            Some(input.gross),
            input.weight_uom.as_deref(),
            &uom,
        )
        .await
        .map_err(|e| e.with_field("gross"))?;
        let gross_at = input.gross_at.unwrap_or_else(Utc::now);
        let (tare, tare_source) = match input.tare {
            Some(tare) => (
                weight_on(ctx, &scale, Some(tare), input.weight_uom.as_deref(), &uom)
                    .await
                    .map_err(|e| e.with_field("tare"))?
                    .0,
                given,
            ),
            None => (
                stored_tare(ctx, input.company_id, input.vehicle_id, &uom).await?,
                "stored",
            ),
        };
        let source = source(input.source_system, input.external_id)?;
        let mut doc = create(
            ctx,
            input.company_id,
            &input.direction,
            &scale,
            Load {
                vehicle_id: input.vehicle_id,
                party_id: input.party_id,
                party_entity: input.party_entity,
                item_id: input.item_id,
                warehouse_id: input.warehouse_id,
                reference: input.reference,
                notes: input.notes,
                readings: input.readings,
            },
            gross_at,
            source,
            None,
        )
        .await?;
        set_weight(
            ctx,
            doc.id,
            "gross",
            gross,
            gross_at,
            Some(scale.id),
            Some(given),
        )
        .await?;
        let tare_scale = (tare_source != "stored").then_some(scale.id);
        set_weight(
            ctx,
            doc.id,
            "tare",
            tare,
            input.tare_at.unwrap_or(gross_at),
            tare_scale,
            Some(tare_source),
        )
        .await?;
        complete(ctx, &mut doc).await?;
        document::get(ctx, SCALE_TICKET, doc.id).await
    }
}

// ----------------------------------------------------------------- measure

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MeasureInput {
    /// The ticket, open or complete.
    id: Uuid,
    /// Readings to set: each replaces the ticket's reading of the same
    /// attribute; the others are kept.
    readings: Vec<ReadingInput>,
    /// Attributes whose readings to remove.
    #[serde(default)]
    remove: Vec<String>,
}

pub struct Measure;

#[async_trait]
impl Command for Measure {
    type Input = MeasureInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.measure",
            "Set what was measured of a ticket's load (a probe's or a lab's readings), on an \
             open or complete ticket, attribute by attribute. Refused once a document it is \
             linked to is posted: the readings it was received by stay as they were. Takes \
             scale_ticket:update.",
        )
        .label("Readings")
        .permission("scale_ticket:update")
        .from_states(&[OPEN, COMPLETE])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: MeasureInput) -> Result<DocumentView> {
        // A complete ticket is locked: checked by its permission, as an
        // update, not through the body.
        let mut doc = lock(ctx, input.id, "update").await?;
        if doc.status == VOIDED {
            return Err(refuse(&doc, "measured"));
        }
        refuse_if_posted(ctx, doc.id, "its readings cannot change").await?;
        let mut readings: BTreeMap<String, ReadingInput> = ticket::readings(&mut *ctx.conn, doc.id)
            .await?
            .into_iter()
            .map(|r| {
                (
                    r.attribute.clone(),
                    ReadingInput {
                        id: None,
                        line_no: None,
                        attribute: r.attribute,
                        value: r.value,
                        text_value: r.text_value,
                        uom: r.uom,
                    },
                )
            })
            .collect();
        for key in &input.remove {
            readings.remove(key);
        }
        ticket::check_readings(&input.readings)?;
        for r in input.readings {
            readings.insert(r.attribute.clone(), r);
        }
        let readings: Vec<ReadingInput> = readings.into_values().collect();
        ticket::save_readings(&mut *ctx.conn, doc.id, &readings).await?;
        touched(ctx, &mut doc).await?;
        document::get(ctx, SCALE_TICKET, doc.id).await
    }
}

/// The documents a ticket is linked to (the receipt, delivery or transfer
/// it is for), with their status, locked for share until the command ends:
/// one being posted now is waited for, and none is posted under a check
/// that has just found it unposted.
async fn linked_locked(ctx: &mut Ctx<'_>, id: Uuid) -> Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT doc_type, COALESCE(number, ''), status FROM document
         WHERE id IN (SELECT to_id FROM document_link WHERE from_id = $1 AND kind = $2)
         ORDER BY id FOR SHARE",
    )
    .bind(id)
    .bind(LINK_KIND)
    .fetch_all(&mut *ctx.conn)
    .await?)
}

/// Refuse when a document the ticket is linked to is posted.
async fn refuse_if_posted(ctx: &mut Ctx<'_>, id: Uuid, why: &str) -> Result<()> {
    let linked = linked_locked(ctx, id).await?;
    if let Some((doc_type, number, _)) = linked.iter().find(|(_, _, s)| s == "posted") {
        return Err(Error::state(format!(
            "the {} {number} made from this ticket is posted, so {why}: reverse it first",
            doc_type.replace('_', " "),
        )));
    }
    Ok(())
}

/// Refuse when a document the ticket is linked to still stands: posted
/// (reverse it first) or not yet posted (a draft that could still be
/// posted for a ticket that no longer counts: delete or cancel it first).
async fn refuse_if_live(ctx: &mut Ctx<'_>, id: Uuid, why: &str) -> Result<()> {
    let linked = linked_locked(ctx, id).await?;
    if let Some((doc_type, number, _)) = linked.iter().find(|(_, _, s)| s == "posted") {
        return Err(Error::state(format!(
            "the {} {number} made from this ticket is posted, so {why}: reverse it first",
            doc_type.replace('_', " "),
        )));
    }
    if let Some((doc_type, number, status)) = linked
        .iter()
        .find(|(_, _, s)| !["reversed", "cancelled"].contains(&s.as_str()))
    {
        let number = if number.is_empty() {
            String::new()
        } else {
            format!(" {number}")
        };
        return Err(Error::state(format!(
            "the {}{number} made from this ticket is {status} and could still be posted, so \
             {why}: delete or cancel it first",
            doc_type.replace('_', " "),
        )));
    }
    Ok(())
}

// -------------------------------------------------------------------- void

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VoidInput {
    /// The ticket.
    id: Uuid,
    /// Why it is voided; kept with it.
    reason: String,
}

pub struct Void;

/// Void a locked ticket: kept as it was, with why.
async fn void(ctx: &mut Ctx<'_>, doc: &mut Document, reason: &str) -> Result<()> {
    if doc.status == VOIDED {
        return Err(refuse(doc, "voided again"));
    }
    let reason = ticket::text(Some(reason.to_owned()), "reason", 1000)?
        .ok_or_else(|| Error::field("reason", "says why the ticket is voided"))?;
    refuse_if_live(ctx, doc.id, "the ticket cannot be voided").await?;
    sqlx::query(
        "UPDATE weighing_ticket SET void_reason = $2, voided_at = now() WHERE document_id = $1",
    )
    .bind(doc.id)
    .bind(reason)
    .execute(&mut *ctx.conn)
    .await?;
    document::transition(ctx, doc, VOIDED).await?;
    let mut t = ticket::row(&mut *ctx.conn, doc.id).await?;
    t.readings = ticket::readings(&mut *ctx.conn, doc.id).await?;
    ctx.publish(events::VOIDED, json!(t)).await
}

#[async_trait]
impl Command for Void {
    type Input = VoidInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.void",
            "Void a scale ticket, open or complete, saying why. It is kept as it was, with \
             the reason and who voided it in its history. Refused while a document made \
             from it stands: reverse it when posted, delete or cancel it when not. Takes \
             scale_ticket:void.",
        )
        .label("Void")
        .permission("scale_ticket:void")
        .from_states(&[OPEN, COMPLETE])
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: VoidInput) -> Result<DocumentView> {
        let mut doc = lock(ctx, input.id, "void").await?;
        void(ctx, &mut doc, &input.reason).await?;
        document::view(ctx, doc).await
    }
}

// ----------------------------------------------------------------- correct

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CorrectInput {
    /// The complete ticket to correct.
    id: Uuid,
    /// Why; kept on the ticket voided.
    reason: String,
    /// The right gross; the ticket's when omitted.
    gross: Option<Decimal>,
    /// The right tare; the ticket's when omitted.
    tare: Option<Decimal>,
    /// The right vehicle; the ticket's when omitted.
    vehicle_id: Option<Uuid>,
    /// The right party; the ticket's when omitted.
    party_id: Option<Uuid>,
    /// customer or vendor, with party_id.
    party_entity: Option<String>,
    /// The right item; the ticket's when omitted.
    item_id: Option<Uuid>,
    /// The right warehouse; the ticket's when omitted.
    warehouse_id: Option<Uuid>,
    /// The right readings, all of them; the ticket's when omitted.
    readings: Option<Vec<ReadingInput>>,
}

pub struct Correct;

#[async_trait]
impl Command for Correct {
    type Input = CorrectInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.correct",
            "Correct a complete scale ticket: it is voided with the reason, and a new complete \
             ticket, numbered anew and linked to it, takes its place with the corrections \
             (weights entered by hand say so) and everything else as it was. The tare must be \
             less than the gross. Refused while a document made from it stands (posted or \
             not). Takes scale_ticket:void and scale_ticket:create, and \
             scale_ticket:enter_weight to give a weight.",
        )
        .label("Correct")
        .permission("scale_ticket:void")
        .from_states(&[COMPLETE])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CorrectInput) -> Result<DocumentView> {
        let mut original = lock(ctx, input.id, "void").await?;
        if original.status != COMPLETE {
            return Err(refuse(&original, "corrected"));
        }
        ctx.require("scale_ticket:create", original.company_id)?;
        if input.gross.is_some() || input.tare.is_some() {
            ctx.require(ENTER_WEIGHT, original.company_id)?;
        }
        let t = ticket::row(&mut *ctx.conn, original.id).await?;
        let positive = |v: Decimal, field: &str| {
            if v <= Decimal::ZERO {
                Err(Error::field(field, "must be more than zero"))
            } else {
                Ok(v)
            }
        };
        let (gross, gross_scale, gross_source) = match input.gross {
            Some(g) => (positive(g, "gross")?, None, Some("entered".to_owned())),
            None => (
                t.gross.unwrap_or_default(),
                t.gross_scale_id,
                t.gross_source.clone(),
            ),
        };
        let (tare, tare_scale, tare_source) = match input.tare {
            Some(v) => (positive(v, "tare")?, None, Some("entered".to_owned())),
            None => (
                t.tare.unwrap_or_default(),
                t.tare_scale_id,
                t.tare_source.clone(),
            ),
        };
        // Never swapped as a two-pass weighing is: a correction says which
        // weight is which.
        if tare >= gross {
            return Err(Error::field(
                if input.tare.is_some() {
                    "tare"
                } else {
                    "gross"
                },
                format!(
                    "the tare ({}) must be less than the gross ({})",
                    tare.normalize(),
                    gross.normalize()
                ),
            ));
        }
        void(ctx, &mut original, &input.reason).await?;
        let scale = scale_of(&mut *ctx.conn, original.company_id, t.scale_id, "scale_id").await?;
        let readings = match input.readings {
            Some(r) => r,
            None => ticket::readings(&mut *ctx.conn, t.id)
                .await?
                .into_iter()
                .map(|r| ReadingInput {
                    id: None,
                    line_no: None,
                    attribute: r.attribute,
                    value: r.value,
                    text_value: r.text_value,
                    uom: r.uom,
                })
                .collect(),
        };
        let party_changed = input.party_id.is_some();
        let load = Load {
            vehicle_id: input.vehicle_id.or(t.vehicle_id),
            party_id: input.party_id.or(t.party_id),
            party_entity: if party_changed {
                input.party_entity
            } else {
                t.party_entity.clone()
            },
            item_id: input.item_id.or(t.item_id),
            warehouse_id: input.warehouse_id.or(t.warehouse_id),
            reference: t.reference.clone(),
            notes: t.notes.clone(),
            readings,
        };
        let at = t.gross_at.or(t.tare_at).unwrap_or_else(Utc::now);
        let source = t.source_system.clone().zip(t.external_id.clone());
        let mut doc = create(
            ctx,
            original.company_id,
            &t.direction,
            &scale,
            load,
            at,
            source,
            Some(t.id),
        )
        .await?;
        // The unit is the original's.
        sqlx::query("UPDATE weighing_ticket SET weight_uom = $2 WHERE document_id = $1")
            .bind(doc.id)
            .bind(&t.weight_uom)
            .execute(&mut *ctx.conn)
            .await?;
        set_weight(
            ctx,
            doc.id,
            "gross",
            gross,
            t.gross_at.unwrap_or(at),
            gross_scale,
            gross_source.as_deref(),
        )
        .await?;
        set_weight(
            ctx,
            doc.id,
            "tare",
            tare,
            t.tare_at.unwrap_or(at),
            tare_scale,
            tare_source.as_deref(),
        )
        .await?;
        complete(ctx, &mut doc).await?;
        document::link(ctx, t.id, doc.id, CORRECTION).await?;
        document::get(ctx, SCALE_TICKET, doc.id).await
    }
}

// -------------------------------------------------------------------- link

/// The documents a ticket of each direction may be for.
fn linkable(direction: &str) -> &'static [&'static str] {
    match direction {
        "in" => &["purchase_receipt", "sales_return", "stock_transfer_receipt"],
        "out" => &["sales_delivery", "purchase_return", "stock_transfer"],
        _ => &["stock_transfer", "stock_transfer_receipt"],
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkInput {
    /// The complete ticket.
    id: Uuid,
    /// The document it is for: for goods in a purchase receipt, a sales
    /// return or a transfer receipt; out a delivery, a purchase return or
    /// a transfer; for a transfer a transfer or its receipt.
    document_id: Uuid,
}

pub struct Link;

#[async_trait]
impl Command for Link {
    type Input = LinkInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.link",
            "Link a complete scale ticket to the receipt, delivery or transfer it completes, \
             of the same company, so each shows the other. Takes scale_ticket:update and the \
             right to read the document.",
        )
        .label("Link document")
        .permission("scale_ticket:update")
        .from_states(&[COMPLETE])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LinkInput) -> Result<DocumentView> {
        let doc = lock(ctx, input.id, "update").await?;
        if doc.status != COMPLETE {
            return Err(refuse(&doc, "linked"));
        }
        let t = ticket::row(&mut *ctx.conn, doc.id).await?;
        let not_found = || Error::field("document_id", "names no document this ticket can be for");
        let found: Option<(String, Uuid, String)> =
            sqlx::query_as("SELECT doc_type, company_id, status FROM document WHERE id = $1")
                .bind(input.document_id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let Some((doc_type, company, status)) = found else {
            return Err(not_found());
        };
        // Read as the caller: one they may not read is not found.
        document::lock(ctx, &doc_type, input.document_id, "read")
            .await
            .map_err(|_| not_found())?;
        if company != doc.company_id || !linkable(&t.direction).contains(&doc_type.as_str()) {
            return Err(not_found());
        }
        if ["reversed", "cancelled"].contains(&status.as_str()) {
            return Err(Error::field(
                "document_id",
                format!("the document is {status}"),
            ));
        }
        document::link(ctx, doc.id, input.document_id, LINK_KIND).await?;
        ctx.touch(&doc_type, input.document_id);
        document::view(ctx, doc).await
    }
}

// ---------------------------------------------------------- create_receipt

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateReceiptInput {
    /// The complete ticket, of goods coming in.
    id: Uuid,
    /// The purchase order the goods are received on.
    purchase_order_id: Uuid,
    /// The line of the order; the order's only line for the ticket's
    /// item when omitted.
    order_line_id: Option<Uuid>,
    /// The weight, in the ticket's unit, of one unit of the order line
    /// (56 when a ticket in lb is received in a unit of 56 lb). Needed
    /// unless the order line is in the ticket's unit.
    weight_per_unit: Option<Decimal>,
    /// The agreement (a contract) the goods are delivered on, by its reference (number or id): picks
    /// the discount schedules made for it.
    agreement_ref: Option<String>,
    /// The receipt's date; the ticket's when omitted.
    doc_date: Option<NaiveDate>,
}

pub struct CreateReceipt;

#[async_trait]
impl Command for CreateReceipt {
    type Input = CreateReceiptInput;
    type Output = DocumentView;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale_ticket.create_receipt",
            "Draft a purchase receipt for a complete scale ticket of goods coming in: one line \
             on the order line, with the ticket's net (in the order line's unit) as the \
             quantity measured and its numeric readings as the measures. The receipt works out \
             what is paid for and booked to stock from the company's discount schedules. The \
             ticket is linked to it. Nothing is posted. Takes scale_ticket:update and \
             purchase_receipt:create; refused when purchasing is not installed.",
        )
        .label("Draft receipt")
        .permission("scale_ticket:update")
        .from_states(&[COMPLETE])
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: CreateReceiptInput) -> Result<DocumentView> {
        let registry = ctx.kernel.registry();
        if registry.doc_type("purchase_receipt").is_err()
            || registry.doc_type("purchase_order").is_err()
        {
            return Err(Error::validation(
                "purchasing is not installed: there are no purchase receipts to draft",
            ));
        }
        let doc = lock(ctx, input.id, "update").await?;
        if doc.status != COMPLETE {
            return Err(refuse(&doc, "received"));
        }
        let t = ticket::row(&mut *ctx.conn, doc.id).await?;
        if t.direction != "in" {
            return Err(Error::validation(
                "only a ticket of goods coming in is received on a purchase order",
            ));
        }
        // Received once: by this ticket, or by a ticket it corrects (and
        // the one that one corrects, back to the first), whose receipt
        // would otherwise stand beside this one.
        let open: Option<Option<String>> = sqlx::query_scalar(
            "WITH RECURSIVE chain (id) AS (
                 SELECT $1::uuid
                 UNION
                 SELECT t.corrects_id FROM weighing_ticket t JOIN chain c ON t.document_id = c.id
                 WHERE t.corrects_id IS NOT NULL
             )
             SELECT d.number FROM document_link l JOIN document d ON d.id = l.to_id
             WHERE l.from_id IN (SELECT id FROM chain) AND l.kind = $2
               AND d.doc_type = 'purchase_receipt'
               AND d.status NOT IN ('reversed', 'cancelled')
             LIMIT 1",
        )
        .bind(doc.id)
        .bind(LINK_KIND)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if open.is_some() {
            return Err(Error::state(
                "this ticket, or a ticket it corrects, is already received: reverse or delete \
                 that receipt first",
            ));
        }
        let net = t
            .net
            .ok_or_else(|| Error::internal("a complete ticket without its net"))?;
        // The order, read as the caller.
        let not_found = || {
            Error::field(
                "purchase_order_id",
                "names no open purchase order of this company",
            )
        };
        let order = document::get(ctx, "purchase_order", input.purchase_order_id)
            .await
            .map_err(|_| not_found())?;
        if order.header.company_id != doc.company_id || order.header.status != "open" {
            return Err(not_found());
        }
        // A ticket's party, when it names one, is the order's vendor.
        if let Some(party) = t.party_id {
            if t.party_entity.as_deref() != Some("vendor") {
                return Err(Error::validation(
                    "the ticket's party is not a vendor: it is not received on a purchase order",
                ));
            }
            if order.body["vendor_id"].as_str() != Some(party.to_string().as_str()) {
                return Err(Error::field(
                    "purchase_order_id",
                    "is an order of another vendor than the ticket's",
                ));
            }
        }
        let lines: Vec<&Value> = order.body["lines"]
            .as_array()
            .map(|l| l.iter().collect())
            .unwrap_or_default();
        let uuid = |v: &Value| v.as_str().and_then(|s| s.parse::<Uuid>().ok());
        let line = match input.order_line_id {
            Some(id) => lines
                .iter()
                .find(|l| uuid(&l["id"]) == Some(id))
                .copied()
                .ok_or_else(|| Error::field("order_line_id", "is not a line of the order"))?,
            None => {
                let of_item: Vec<&Value> = lines
                    .iter()
                    .filter(|l| t.item_id.is_some() && uuid(&l["item_id"]) == t.item_id)
                    .copied()
                    .collect();
                match of_item.as_slice() {
                    [one] => *one,
                    _ => {
                        return Err(Error::field(
                            "order_line_id",
                            "is needed: the order has no single line of the ticket's item",
                        ));
                    }
                }
            }
        };
        if let (Some(item), Some(ordered)) = (t.item_id, uuid(&line["item_id"]))
            && item != ordered
        {
            return Err(Error::field(
                "order_line_id",
                "is a line of another item than the ticket's",
            ));
        }
        let line_id =
            uuid(&line["id"]).ok_or_else(|| Error::internal("an order line without id"))?;
        let qty = match input.weight_per_unit {
            Some(per) if per > Decimal::ZERO => (net / per).round_dp(6),
            Some(_) => return Err(Error::field("weight_per_unit", "must be more than zero")),
            None => {
                let unit = line["uom"].as_str().unwrap_or_default();
                if !unit.eq_ignore_ascii_case(&t.weight_uom) {
                    return Err(Error::field(
                        "weight_per_unit",
                        format!(
                            "is needed: the order line is in {}, the ticket in {}",
                            if unit.is_empty() {
                                "the item's unit"
                            } else {
                                unit
                            },
                            t.weight_uom
                        ),
                    ));
                }
                net
            }
        };
        if qty <= Decimal::ZERO {
            return Err(Error::validation(
                "the ticket's net comes to nothing to receive",
            ));
        }
        let readings = ticket::readings(&mut *ctx.conn, doc.id).await?;
        let measures: BTreeMap<String, Decimal> = readings
            .into_iter()
            .filter_map(|r| Some((r.attribute, r.value?)))
            .collect();
        let receipt = document::create(
            ctx,
            document::NewDocument {
                doc_type: "purchase_receipt".into(),
                company_id: doc.company_id,
                doc_date: input.doc_date.unwrap_or(t.doc_date),
                memo: doc.number.as_ref().map(|n| format!("Scale ticket {n}")),
                body: json!({
                    "purchase_order_id": input.purchase_order_id,
                    "lines": [{
                        "order_line_id": line_id,
                        "qty": qty,
                        "measured_qty": qty,
                        "measures": measures,
                        "agreement_ref": input.agreement_ref,
                    }],
                }),
            },
        )
        .await?;
        document::link(ctx, doc.id, receipt.header.id, LINK_KIND).await?;
        document::get(ctx, "purchase_receipt", receipt.header.id).await
    }
}

// ------------------------------------------------------------------- reads

pub struct Get;

#[async_trait]
impl Command for Get {
    type Input = IdInput;
    type Output = Ticket;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "scale_ticket.get",
            "Read a scale ticket as a record: its weights with their times, its readings, the \
             documents it is linked to that the reader may read, and the purchase receipt it \
             is for. Takes scale_ticket:read.",
        )
        .resource(SCALE_TICKET)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Ticket> {
        // Read as the caller: one they may not read is not found.
        document::header(ctx, SCALE_TICKET, input.id)
            .await
            .map_err(|_| Error::not_found(SCALE_TICKET))?;
        ticket::full(ctx, input.id).await
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListInput {
    /// The company.
    company_id: Uuid,
    /// open, complete or voided; all when omitted.
    status: Option<String>,
    /// in, out or transfer; all when omitted.
    direction: Option<String>,
    /// Only of this party, by id.
    party_id: Option<Uuid>,
    /// Only of this item, by id.
    item_id: Option<Uuid>,
    /// Only of this vehicle, by id.
    vehicle_id: Option<Uuid>,
    /// From this date.
    from_date: Option<NaiveDate>,
    /// Up to and including this date.
    to_date: Option<NaiveDate>,
    /// At most this many; 100 when omitted, at most 500.
    limit: Option<i64>,
    /// Skip this many.
    offset: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct TicketList {
    pub items: Vec<Ticket>,
    /// How many match, over all pages.
    pub total: i64,
}

pub struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = TicketList;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "scale_ticket.list",
            "List a company's scale tickets, newest first, as records with their weights, \
             readings and linked documents: by status, direction, party, item, vehicle and \
             date. Takes scale_ticket:read.",
        )
        .resource(SCALE_TICKET)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<TicketList> {
        ctx.require("scale_ticket:read", input.company_id)?;
        let limit = input.limit.unwrap_or(100).clamp(1, 500);
        let offset = input.offset.unwrap_or(0).max(0);
        let filter = "WHERE t.company_id = $1
               AND ($2::text IS NULL OR d.status = $2)
               AND ($3::text IS NULL OR t.direction = $3)
               AND ($4::uuid IS NULL OR t.party_id = $4)
               AND ($5::uuid IS NULL OR t.item_id = $5)
               AND ($6::uuid IS NULL OR t.vehicle_id = $6)
               AND ($7::date IS NULL OR d.doc_date >= $7)
               AND ($8::date IS NULL OR d.doc_date <= $8)";
        let total: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM weighing_ticket t JOIN document d ON d.id = t.document_id
             {filter}"
        ))
        .bind(input.company_id)
        .bind(&input.status)
        .bind(&input.direction)
        .bind(input.party_id)
        .bind(input.item_id)
        .bind(input.vehicle_id)
        .bind(input.from_date)
        .bind(input.to_date)
        .fetch_one(&mut *ctx.conn)
        .await?;
        let mut items: Vec<Ticket> = sqlx::query_as(&format!(
            "{} {filter} ORDER BY d.doc_date DESC, d.created_at DESC, d.id LIMIT $9 OFFSET $10",
            ticket::TICKET_SELECT
        ))
        .bind(input.company_id)
        .bind(&input.status)
        .bind(&input.direction)
        .bind(input.party_id)
        .bind(input.item_id)
        .bind(input.vehicle_id)
        .bind(input.from_date)
        .bind(input.to_date)
        .bind(limit)
        .bind(offset)
        .fetch_all(&mut *ctx.conn)
        .await?;
        for t in &mut items {
            ticket::complete_view(ctx, t).await?;
        }
        Ok(TicketList { items, total })
    }
}

// --------------------------------------------------------------- scale.read

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadInput {
    /// The scale.
    id: Uuid,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ScaleReading {
    pub weight: Decimal,
    pub weight_uom: String,
}

pub struct ReadScale;

#[async_trait]
impl Command for ReadScale {
    type Input = ReadInput;
    type Output = ScaleReading;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "scale.read",
            "Read what a scale weighs now, through the connection and action its record \
             names; an unstable reading is refused. Not read in a preview. Takes \
             scale_ticket:create.",
        )
        .label("Read scale")
        .permission("scale_ticket:create")
        .no_preview()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ReadInput) -> Result<ScaleReading> {
        let company: Option<Uuid> =
            sqlx::query_scalar("SELECT company_id FROM weighing_scale WHERE id = $1")
                .bind(input.id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let missing = || Error::not_found("scale");
        let company = company.ok_or_else(missing)?;
        ctx.require("scale_ticket:create", company)
            .map_err(|_| missing())?;
        let scale = scale_of(&mut *ctx.conn, company, input.id, "id").await?;
        let (weight, weight_uom) = read_scale(ctx, &scale).await?;
        ctx.no_change();
        Ok(ScaleReading { weight, weight_uom })
    }
}
