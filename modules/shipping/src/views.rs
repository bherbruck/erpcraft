//! Reads for people: the dock (what arrives today, what is late, and what
//! waits for it), vendors' on-time performance, a shipment's exceptions
//! and a load's tenders.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::document;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, Uuid, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::IdInput;
use crate::flow::{ExceptionRow, Exceptions, exceptions};
use crate::load::LOAD;
use crate::shipment::SHIPMENT;

// ------------------------------------------------------------------- dock

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DockInput {
    /// The company.
    company_id: Uuid,
    /// The day to look at; today when omitted.
    date: Option<NaiveDate>,
    /// Only arrivals at this warehouse, by id.
    warehouse_id: Option<Uuid>,
    /// The document types whose open documents may wait for arrivals,
    /// such as production_order; none when omitted.
    #[serde(default)]
    waiting_doc_types: Vec<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Waiting {
    pub id: Uuid,
    pub doc_type: String,
    pub number: Option<String>,
    pub status: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Arrival {
    pub id: Uuid,
    pub number: Option<String>,
    pub status: String,
    pub party_id: Option<Uuid>,
    pub carrier_account_id: Option<Uuid>,
    pub tracking_number: Option<String>,
    pub expected_date: Option<NaiveDate>,
    pub promised_date: Option<NaiveDate>,
    /// Days past its promise (or past its expected date, when that passed).
    pub late_by_days: Option<i64>,
    pub item_ids: Vec<Uuid>,
    /// Open documents of the types asked for that need its items.
    pub waiting: Vec<Waiting>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Dock {
    pub date: NaiveDate,
    /// Expected on the day.
    pub today: Vec<Arrival>,
    /// Expected before the day, or after their promise, and not arrived.
    pub late: Vec<Arrival>,
    /// Delivered and not yet received: to count.
    pub to_receive: Vec<Arrival>,
}

#[derive(sqlx::FromRow)]
struct ArrivalRow {
    id: Uuid,
    number: Option<String>,
    status: String,
    party_id: Option<Uuid>,
    carrier_account_id: Option<Uuid>,
    tracking_number: Option<String>,
    expected_date: Option<NaiveDate>,
    promised_date: Option<NaiveDate>,
    item_ids: Vec<Uuid>,
}

pub struct DockView;

#[async_trait]
impl Command for DockView {
    type Input = DockInput;
    type Output = Dock;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "shipping.dock",
            "The receiving dock for a day: inbound shipments expected that day, those late \
             (expected before it, or after their promise, and not arrived), and those \
             delivered and not yet received. For each, its items, and the open documents of \
             the types asked for (such as production orders) whose lines need them. Takes \
             shipment:read.",
        )
        .label("Dock")
        .resource(SHIPMENT)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: DockInput) -> Result<Dock> {
        ctx.require("shipment:read", input.company_id)?;
        let date = input.date.unwrap_or_else(|| Utc::now().date_naive());
        let rows: Vec<ArrivalRow> = sqlx::query_as(
            "SELECT d.id, d.number, d.status, s.party_id, s.carrier_account_id,
                    s.tracking_number, s.expected_date, s.promised_date,
                    COALESCE(array_agg(DISTINCT l.item_id) FILTER (WHERE l.item_id IS NOT NULL),
                             '{}') AS item_ids
             FROM shipping_shipment s
             JOIN document d ON d.id = s.document_id
             LEFT JOIN shipping_shipment_line l ON l.document_id = s.document_id
             WHERE d.company_id = $1 AND s.direction = 'inbound'
               AND d.status IN ('draft', 'in_transit', 'delivered')
               AND ($2::uuid IS NULL OR s.warehouse_id = $2)
             GROUP BY d.id, d.number, d.status, s.document_id
             ORDER BY s.expected_date NULLS LAST, d.number",
        )
        .bind(input.company_id)
        .bind(input.warehouse_id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        // Which shipments the reader may read.
        let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
        let readable = document::readable(ctx, &ids).await?;
        // The open documents of the types asked for, and their items.
        let mut needs: Vec<(Waiting, Vec<Uuid>)> = vec![];
        for doc_type in &input.waiting_doc_types {
            let meta = ctx
                .kernel
                .registry()
                .doc_type(doc_type)
                .map_err(|_| {
                    Error::field("waiting_doc_types", format!("no document type {doc_type}"))
                })?
                .meta
                .clone();
            // Open: a state the document can still leave.
            let open: Vec<String> = meta
                .states
                .iter()
                .filter(|s| meta.transitions.iter().any(|(from, _)| *from == s.name))
                .map(|s| s.name.clone())
                .collect();
            let docs: Vec<document::Document> = sqlx::query_as(
                "SELECT * FROM document WHERE company_id = $1 AND doc_type = $2
                   AND status = ANY($3) ORDER BY doc_date, number LIMIT 200",
            )
            .bind(input.company_id)
            .bind(doc_type)
            .bind(&open)
            .fetch_all(&mut *ctx.conn)
            .await?;
            let doc_ids: Vec<Uuid> = docs.iter().map(|d| d.id).collect();
            let may = document::readable(ctx, &doc_ids).await?;
            for d in docs.into_iter().filter(|d| may.contains(&d.id)) {
                let body = document::view(ctx, d.clone()).await?.body;
                let mut items = vec![];
                if let Value::Object(fields) = &body {
                    for rows in fields.values().filter_map(Value::as_array) {
                        for row in rows {
                            if let Some(i) = row["item_id"].as_str().and_then(|i| i.parse().ok()) {
                                items.push(i);
                            }
                        }
                    }
                }
                needs.push((
                    Waiting {
                        id: d.id,
                        doc_type: d.doc_type.clone(),
                        number: d.number.clone(),
                        status: d.status.clone(),
                    },
                    items,
                ));
            }
        }
        let mut dock = Dock {
            date,
            today: vec![],
            late: vec![],
            to_receive: vec![],
        };
        for r in rows.into_iter().filter(|r| readable.contains(&r.id)) {
            let promised = r.promised_date.or(r.expected_date);
            let late_by = match (r.expected_date, promised) {
                (Some(e), Some(p)) if e > p => Some((e - p).num_days()),
                (Some(e), _) if e < date && r.status != "delivered" => Some((date - e).num_days()),
                _ => None,
            };
            let arrival = Arrival {
                waiting: needs
                    .iter()
                    .filter(|(_, items)| items.iter().any(|i| r.item_ids.contains(i)))
                    .map(|(w, _)| Waiting {
                        id: w.id,
                        doc_type: w.doc_type.clone(),
                        number: w.number.clone(),
                        status: w.status.clone(),
                    })
                    .collect(),
                id: r.id,
                number: r.number,
                status: r.status.clone(),
                party_id: r.party_id,
                carrier_account_id: r.carrier_account_id,
                tracking_number: r.tracking_number,
                expected_date: r.expected_date,
                promised_date: r.promised_date,
                late_by_days: late_by,
                item_ids: r.item_ids,
            };
            if r.status == "delivered" {
                dock.to_receive.push(arrival);
            } else if late_by.is_some() {
                dock.late.push(arrival);
            } else if arrival.expected_date == Some(date) {
                dock.today.push(arrival);
            }
        }
        Ok(dock)
    }
}

// ---------------------------------------------------------------- on time

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OnTimeInput {
    /// The company.
    company_id: Uuid,
    /// The first day of arrivals counted.
    from: NaiveDate,
    /// The last day of arrivals counted.
    to: NaiveDate,
    /// outbound or inbound (vendors); inbound when omitted.
    direction: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct PartyOnTime {
    /// The vendor or customer, by id; null for shipments that name none.
    pub party_id: Option<Uuid>,
    pub shipments: i64,
    pub on_time: i64,
    pub late: i64,
    /// On time, as a percent of the shipments.
    pub on_time_percent: Decimal,
    /// Average days late, of those late.
    pub average_days_late: Option<Decimal>,
    /// Damage, shortage or wrong goods reported.
    pub exceptions: i64,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct OnTime {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub direction: String,
    pub parties: Vec<PartyOnTime>,
}

pub struct OnTimeView;

#[async_trait]
impl Command for OnTimeView {
    type Input = OnTimeInput;
    type Output = OnTime;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "shipping.on_time",
            "On-time performance by vendor (inbound) or customer (outbound), from what \
             actually happened: shipments delivered in the period, on time when delivered on \
             or before the date promised, with the average days late and the damage and \
             shortages reported. Takes shipment:read.",
        )
        .label("On time")
        .resource(SHIPMENT)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: OnTimeInput) -> Result<OnTime> {
        ctx.require("shipment:read", input.company_id)?;
        let direction = input.direction.unwrap_or_else(|| "inbound".into());
        if !["outbound", "inbound"].contains(&direction.as_str()) {
            return Err(Error::field("direction", "is outbound or inbound"));
        }
        if input.to < input.from {
            return Err(Error::field("to", "is before from"));
        }
        let rows: Vec<(Uuid, Option<Uuid>, Option<i64>, i64)> = sqlx::query_as(
            "SELECT s.document_id, s.party_id,
                    (s.delivered_at::date - COALESCE(s.promised_date, s.expected_date))::bigint,
                    (SELECT count(*) FROM shipping_exception e
                     WHERE e.shipment_id = s.document_id)
             FROM shipping_shipment s JOIN document d ON d.id = s.document_id
             WHERE d.company_id = $1 AND s.direction = $2 AND s.delivered_at IS NOT NULL
               AND s.delivered_at::date BETWEEN $3 AND $4 AND d.status <> 'cancelled'",
        )
        .bind(input.company_id)
        .bind(&direction)
        .bind(input.from)
        .bind(input.to)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let ids: Vec<Uuid> = rows.iter().map(|r| r.0).collect();
        let readable = document::readable(ctx, &ids).await?;
        let mut by: BTreeMap<Option<Uuid>, (i64, i64, i64, i64, i64)> = BTreeMap::new();
        for (id, party, late_days, exceptions) in rows {
            if !readable.contains(&id) {
                continue;
            }
            let e = by.entry(party).or_default();
            e.0 += 1;
            match late_days {
                Some(d) if d > 0 => {
                    e.2 += 1;
                    e.3 += d;
                }
                _ => e.1 += 1,
            }
            e.4 += exceptions;
        }
        Ok(OnTime {
            from: input.from,
            to: input.to,
            direction,
            parties: by
                .into_iter()
                .map(|(party, (n, on, late, days, exc))| PartyOnTime {
                    party_id: party,
                    shipments: n,
                    on_time: on,
                    late,
                    on_time_percent: (Decimal::from(on) * Decimal::ONE_HUNDRED / Decimal::from(n))
                        .round_dp(1),
                    average_days_late: (late > 0)
                        .then(|| (Decimal::from(days) / Decimal::from(late)).round_dp(1)),
                    exceptions: exc,
                })
                .collect(),
        })
    }
}

// ------------------------------------------------------------- exceptions

pub struct ListExceptions;

#[async_trait]
impl Command for ListExceptions {
    type Input = IdInput;
    type Output = Exceptions;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "shipment.exceptions",
            "The damage, shortages and wrong goods reported on a shipment, with their photos \
             and the return drafted for each. Takes shipment:read.",
        )
        .label("Exceptions")
        .resource(SHIPMENT)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Exceptions> {
        let doc = document::header(ctx, SHIPMENT, input.id).await?;
        let rows: Vec<ExceptionRow> = exceptions(ctx, doc.id).await?;
        Ok(Exceptions {
            shipment_id: doc.id,
            rows,
        })
    }
}

// ------------------------------------------------------- tracking events

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct TrackingRow {
    pub status: String,
    pub code: Option<String>,
    pub description: Option<String>,
    pub location: Option<String>,
    pub occurred_at: DateTime<Utc>,
    pub expected_date: Option<NaiveDate>,
    pub temperature: Option<Decimal>,
    pub source: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Tracking {
    pub id: Uuid,
    /// Oldest first.
    pub events: Vec<TrackingRow>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrackingInput {
    /// A shipment or a load.
    id: Uuid,
}

pub struct TrackingView;

#[async_trait]
impl Command for TrackingView {
    type Input = TrackingInput;
    type Output = Tracking;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "shipping.tracking",
            "What happened on the way to a shipment or a load, oldest first: the carrier's \
             events, a driver's stops, temperatures. Takes shipment:read or load:read.",
        )
        .label("Tracking")
        .resource(SHIPMENT)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: TrackingInput) -> Result<Tracking> {
        let doc_type: Option<String> =
            sqlx::query_scalar("SELECT doc_type FROM document WHERE id = $1")
                .bind(input.id)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        let doc_type = doc_type
            .filter(|t| t == SHIPMENT || t == LOAD)
            .ok_or_else(|| Error::not_found("shipment"))?;
        let doc = document::header(ctx, &doc_type, input.id)
            .await
            .map_err(|_| Error::not_found("shipment"))?;
        let events = sqlx::query_as(
            "SELECT status, code, description, location, occurred_at, expected_date,
                    temperature, source
             FROM shipping_tracking_event WHERE shipment_id = $1 OR load_id = $1
             ORDER BY occurred_at, recorded_at",
        )
        .bind(doc.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Tracking { id: doc.id, events })
    }
}

// ----------------------------------------------------------------- tenders

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct TenderView {
    pub id: Uuid,
    pub carrier_account_id: Uuid,
    pub status: String,
    pub channel: String,
    pub rate: Option<Decimal>,
    pub currency: Option<String>,
    pub respond_by: Option<DateTime<Utc>>,
    pub carrier_reference: Option<String>,
    pub reason: Option<String>,
    pub sent_by: Uuid,
    pub sent_at: DateTime<Utc>,
    pub responded_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Tenders {
    pub load_id: Uuid,
    /// Newest first.
    pub tenders: Vec<TenderView>,
}

pub struct ListTenders;

#[async_trait]
impl Command for ListTenders {
    type Input = IdInput;
    type Output = Tenders;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "load.tenders",
            "Every tender of a load, newest first: to whom, how it was sent, the rate, the \
             answer and when. Takes load:read.",
        )
        .label("Tenders")
        .resource(LOAD)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: IdInput) -> Result<Tenders> {
        let doc = document::header(ctx, LOAD, input.id).await?;
        let tenders = sqlx::query_as(
            "SELECT id, carrier_account_id, status, channel, rate, currency, respond_by,
                    carrier_reference, reason, sent_by, sent_at, responded_at
             FROM shipping_tender WHERE load_id = $1 ORDER BY sent_at DESC, id",
        )
        .bind(doc.id)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(Tenders {
            load_id: doc.id,
            tenders,
        })
    }
}

// ---------------------------------------------------------------- sources

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourcesInput {
    /// The shipment whose documents to list.
    id: Option<Uuid>,
    /// Or these documents, or the documents of these lines, by id.
    #[serde(default)]
    ids: Vec<Uuid>,
    /// The most documents to list: at most 500; 50 when omitted.
    limit: Option<i64>,
}

/// A document goods are shipped for.
#[derive(Serialize, JsonSchema)]
pub struct SourceDocument {
    pub id: Uuid,
    pub doc_type: String,
    pub number: Option<String>,
    pub status: String,
}

/// A line of such a document that carries goods.
#[derive(Serialize, JsonSchema)]
pub struct SourceLine {
    pub id: Uuid,
    pub document_id: Uuid,
    pub document_number: Option<String>,
    pub line_no: Option<i64>,
    pub item_id: Option<Uuid>,
    pub description: Option<String>,
    pub qty: Option<Decimal>,
    pub uom: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct Sources {
    pub documents: Vec<SourceDocument>,
    pub lines: Vec<SourceLine>,
}

pub struct ListSources;

#[async_trait]
impl Command for ListSources {
    type Input = SourcesInput;
    type Output = Sources;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "shipment.sources",
            "The documents a shipment carries goods for, and their lines with goods: by the \
             shipment, or by the ids of documents or lines. Only documents the reader may \
             read are listed.",
        )
        .label("Shipped documents")
        .resource(SHIPMENT)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SourcesInput) -> Result<Sources> {
        let mut ids: Vec<Uuid> = vec![];
        if let Some(id) = input.id {
            // A shipment the reader may not read lists nothing.
            if document::header(ctx, SHIPMENT, id).await.is_ok() {
                ids.extend(
                    crate::common::linked(&mut *ctx.conn, id)
                        .await?
                        .into_iter()
                        .map(|l| l.id),
                );
            }
        }
        if !input.ids.is_empty() {
            let found: Vec<Uuid> = sqlx::query_scalar(
                "SELECT id FROM document WHERE id = ANY($1)
                 UNION
                 SELECT source_document_id FROM shipping_shipment_line
                 WHERE source_line_id = ANY($1) AND source_document_id IS NOT NULL",
            )
            .bind(&input.ids)
            .fetch_all(&mut *ctx.conn)
            .await?;
            ids.extend(found);
        }
        ids.sort();
        ids.dedup();
        let limit = input.limit.unwrap_or(50).clamp(1, 500) as usize;
        let mut out = Sources {
            documents: vec![],
            lines: vec![],
        };
        for id in ids {
            if out.documents.len() >= limit {
                break;
            }
            let doc_type: Option<String> =
                sqlx::query_scalar("SELECT doc_type FROM document WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut *ctx.conn)
                    .await?;
            let Some(doc_type) = doc_type else { continue };
            let Ok(view) = document::get(ctx, &doc_type, id).await else {
                continue;
            };
            for row in crate::flow::goods_rows(ctx, &view.body, false).await? {
                let Some(line_id) = row
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse().ok())
                else {
                    continue;
                };
                out.lines.push(SourceLine {
                    id: line_id,
                    document_id: id,
                    document_number: view.header.number.clone(),
                    line_no: row.get("line_no").and_then(Value::as_i64),
                    item_id: row
                        .get("item_id")
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse().ok()),
                    description: row
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    qty: row.get("qty").and_then(crate::common::dec),
                    uom: row.get("uom").and_then(Value::as_str).map(str::to_owned),
                });
            }
            out.documents.push(SourceDocument {
                id,
                doc_type,
                number: view.header.number.clone(),
                status: view.header.status.clone(),
            });
        }
        Ok(out)
    }
}

// ----------------------------------------------------------------- labels

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LabelsInput {
    /// The label attachments to list, by id.
    #[serde(default)]
    ids: Vec<Uuid>,
    /// At most 500; 50 when omitted.
    limit: Option<i64>,
}

/// A shipping label: a file attached to a shipment.
#[derive(Serialize, JsonSchema, sqlx::FromRow)]
pub struct Label {
    pub id: Uuid,
    pub shipment_id: Uuid,
    pub name: String,
    pub media_type: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct Labels {
    pub items: Vec<Label>,
}

pub struct ListLabels;

#[async_trait]
impl Command for ListLabels {
    type Input = LabelsInput;
    type Output = Labels;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "shipment.labels",
            "Label files attached to shipments, by the ids of the attachments: how a package \
             shows its label. Only labels of shipments the reader may read are listed; \
             attachment.content gives the file.",
        )
        .label("Shipping labels")
        .resource(SHIPMENT)
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LabelsInput) -> Result<Labels> {
        let limit = input.limit.unwrap_or(50).clamp(1, 500);
        let found: Vec<Label> = sqlx::query_as(
            "SELECT a.id, a.record_id AS shipment_id, a.name, a.media_type FROM attachment a
             WHERE a.id = ANY($1) AND a.resource = $2 AND a.removed_at IS NULL
             ORDER BY a.added_at, a.id LIMIT $3",
        )
        .bind(&input.ids)
        .bind(SHIPMENT)
        .bind(limit)
        .fetch_all(&mut *ctx.conn)
        .await?;
        let mut items = vec![];
        for label in found {
            // A shipment the reader may not read shows no label.
            if document::header(ctx, SHIPMENT, label.shipment_id)
                .await
                .is_ok()
            {
                items.push(label);
            }
        }
        Ok(Labels { items })
    }
}
