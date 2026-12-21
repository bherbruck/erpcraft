//! What a late arrival stands in the way of, for `document.blockers`: any
//! document whose lines need an item that an inbound shipment brings, and
//! that shipment is late (expected after its promise, by more than the
//! company tolerates; or expected after the date the document needs it
//! by; or past its expected date and not yet delivered). A production
//! order waiting for components, a sales order waiting for goods to
//! resell, a transfer waiting for stock: the check reads the document's
//! body as the kernel gives it, and knows no module that keeps them.

use std::collections::BTreeSet;

use chrono::{NaiveDate, Utc};
use erpcraft_kernel::blockers::{Blocker, BlockerCheck, Resolution};
use erpcraft_kernel::document::{self, Document};
use erpcraft_kernel::{Ctx, Result, Uuid, async_trait};
use serde_json::{Value, json};

use crate::common::{LINK_KIND, settings};
use crate::load::LOAD;
use crate::shipment::SHIPMENT;

pub(crate) struct LateArrival;

/// The date a document needs its goods by, as its body says: the first of
/// its start, due, required, expected or delivery dates.
fn need_date(body: &Value) -> Option<NaiveDate> {
    [
        "start_date",
        "due_date",
        "required_date",
        "expected_date",
        "delivery_date",
    ]
    .iter()
    .find_map(|f| body[*f].as_str()?.get(..10)?.parse().ok())
}

/// The items a document's lines name.
fn items(body: &Value) -> Vec<Uuid> {
    let mut items = BTreeSet::new();
    if let Value::Object(fields) = body {
        for rows in fields.values().filter_map(Value::as_array) {
            for row in rows {
                if let Some(item) = row["item_id"].as_str().and_then(|i| i.parse().ok()) {
                    items.insert(item);
                }
            }
        }
    }
    items.into_iter().collect()
}

#[derive(sqlx::FromRow)]
struct Late {
    id: Uuid,
    number: Option<String>,
    item_id: Uuid,
    expected_date: Option<NaiveDate>,
    promised_date: Option<NaiveDate>,
    tracking_number: Option<String>,
}

#[async_trait]
impl BlockerCheck for LateArrival {
    async fn check(&self, ctx: &mut Ctx<'_>, doc: &Document, _step: &str) -> Result<Vec<Blocker>> {
        if [SHIPMENT, LOAD].contains(&doc.doc_type.as_str()) {
            return Ok(vec![]);
        }
        // Cheap first: no inbound shipment of the company is on its way.
        let any: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM shipping_shipment s JOIN document d
                 ON d.id = s.document_id
             WHERE d.company_id = $1 AND s.direction = 'inbound'
               AND d.status IN ('draft', 'in_transit'))",
        )
        .bind(doc.company_id)
        .fetch_one(&mut *ctx.conn)
        .await?;
        if !any {
            return Ok(vec![]);
        }
        let body = document::view(ctx, doc.clone()).await?.body;
        let items = items(&body);
        if items.is_empty() {
            return Ok(vec![]);
        }
        let need = need_date(&body);
        let tolerance = settings(&mut *ctx.conn, doc.company_id)
            .await?
            .late_tolerance_days;
        let today = Utc::now().date_naive();
        let late: Vec<Late> = sqlx::query_as(
            "SELECT DISTINCT ON (d.id, l.item_id) d.id, d.number, l.item_id, s.expected_date,
                    s.promised_date, s.tracking_number
             FROM shipping_shipment s
             JOIN document d ON d.id = s.document_id
             JOIN shipping_shipment_line l ON l.document_id = s.document_id
             WHERE d.company_id = $1 AND s.direction = 'inbound'
               AND d.status IN ('draft', 'in_transit') AND l.item_id = ANY($2)
               AND NOT EXISTS (SELECT 1 FROM document_link k
                               WHERE k.to_id = s.document_id AND k.kind = $3
                                 AND k.from_id = $4)
               AND s.expected_date IS NOT NULL
               AND (s.expected_date > COALESCE(s.promised_date, s.expected_date) + $5
                    OR s.expected_date < $6
                    OR ($7::date IS NOT NULL AND s.expected_date > $7))
             ORDER BY d.id, l.item_id",
        )
        .bind(doc.company_id)
        .bind(&items)
        .bind(LINK_KIND)
        .bind(doc.id)
        .bind(tolerance)
        .bind(today)
        .bind(need)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(late
            .into_iter()
            .map(|l| {
                let number = l.number.clone().unwrap_or_else(|| "a shipment".into());
                let expected = l.expected_date.map_or("unknown".into(), |d| d.to_string());
                Blocker::new(
                    "arrival_late",
                    format!(
                        "it needs goods that shipment {number} brings, which is late: expected \
                         {expected}{}",
                        l.promised_date
                            .map(|p| format!(", promised {p}"))
                            .unwrap_or_default()
                    ),
                )
                .facts(json!({
                    "shipment_id": l.id,
                    "shipment_number": l.number,
                    "item_id": l.item_id,
                    "expected_date": l.expected_date,
                    "promised_date": l.promised_date,
                    "needed_by": need,
                    "tracking_number": l.tracking_number,
                }))
                .resolve(
                    Resolution::new(
                        "shipment.refresh_tracking",
                        "ask the carrier where it is now",
                    )
                    .input(json!({ "id": l.id })),
                )
                .resolve(
                    Resolution::new("shipment.receive", "it arrived: count it and receive it")
                        .input(json!({ "id": l.id })),
                )
            })
            .collect())
    }
}
