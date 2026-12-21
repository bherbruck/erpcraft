//! The events shipping publishes itself, with their payloads. Every
//! command's own event is published too, as for any command.

use chrono::{DateTime, NaiveDate, Utc};
use erpcraft_kernel::events::EventSpec;
use erpcraft_kernel::{Decimal, JsonSchema, Uuid, schemars};
use serde::Serialize;

use crate::common::Linked;

pub(crate) const SHIPPED: &str = "shipping.shipped";
pub(crate) const DELIVERED: &str = "shipping.delivered";
pub(crate) const ETA_CHANGED: &str = "shipping.eta_changed";
pub(crate) const EXCEPTION_REPORTED: &str = "shipping.exception_reported";
pub(crate) const TENDERED: &str = "shipping.tendered";
pub(crate) const TENDER_ANSWERED: &str = "shipping.tender_answered";
pub(crate) const TENDER_WITHDRAWN: &str = "shipping.tender_withdrawn";
pub(crate) const LOAD_DISPATCHED: &str = "shipping.load_dispatched";
pub(crate) const LOAD_OVER_CAPACITY: &str = "shipping.load_over_capacity";

#[derive(Debug, Serialize, JsonSchema)]
pub struct ShippedPackage {
    pub package_no: i32,
    pub tracking_number: Option<String>,
    pub weight: Option<Decimal>,
    pub weight_uom: Option<String>,
    pub hu_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Freight {
    pub amount: Option<Decimal>,
    pub currency: Option<String>,
    /// Where it goes: invoice (charged to the customer), expense (the
    /// company's cost) or none.
    pub to: String,
}

/// The payload of `shipping.shipped`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Shipped {
    pub company_id: Uuid,
    pub shipment_id: Uuid,
    pub number: Option<String>,
    pub direction: String,
    pub party_id: Option<Uuid>,
    pub carrier_account_id: Option<Uuid>,
    pub carrier_code: Option<String>,
    pub service: Option<String>,
    pub tracking_number: Option<String>,
    pub packages: Vec<ShippedPackage>,
    /// The documents it ships: orders, deliveries.
    pub documents: Vec<Linked>,
    pub freight: Freight,
    pub load_id: Option<Uuid>,
    pub expected_date: Option<NaiveDate>,
}

/// The payload of `shipping.delivered`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Delivered {
    pub company_id: Uuid,
    pub shipment_id: Uuid,
    pub number: Option<String>,
    pub direction: String,
    pub party_id: Option<Uuid>,
    pub delivered_at: DateTime<Utc>,
    pub promised_date: Option<NaiveDate>,
    pub tracking_number: Option<String>,
    pub documents: Vec<Linked>,
}

/// The payload of `shipping.eta_changed`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct EtaChanged {
    pub company_id: Uuid,
    pub shipment_id: Uuid,
    pub number: Option<String>,
    pub direction: String,
    /// The expected date before.
    pub before: Option<NaiveDate>,
    pub expected_date: NaiveDate,
    pub promised_date: Option<NaiveDate>,
    /// Days after the promise, when it is late.
    pub late_by_days: Option<i64>,
    /// The documents it brings or ships.
    pub documents: Vec<Linked>,
}

/// The payload of `shipping.exception_reported`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ExceptionReported {
    pub company_id: Uuid,
    pub shipment_id: Uuid,
    pub number: Option<String>,
    pub party_id: Option<Uuid>,
    /// The exceptions reported, read with shipment.exceptions.
    pub exception_ids: Vec<Uuid>,
}

/// The payload of the tender events.
#[derive(Debug, Serialize, JsonSchema)]
pub struct Tender {
    pub company_id: Uuid,
    pub load_id: Uuid,
    pub number: Option<String>,
    pub tender_id: Uuid,
    pub carrier_account_id: Uuid,
    pub carrier_code: Option<String>,
    /// sent, accepted, rejected, superseded or withdrawn.
    pub status: String,
    /// manual: a person sends it (an email with a link, a phone call); a
    /// wire can open a task from this event.
    pub channel: String,
    pub rate: Option<Decimal>,
    pub currency: Option<String>,
    pub reason: Option<String>,
    pub respond_by: Option<DateTime<Utc>>,
}

/// The payload of `shipping.load_dispatched`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct LoadDispatched {
    pub company_id: Uuid,
    pub load_id: Uuid,
    pub number: Option<String>,
    pub carrier_account_id: Option<Uuid>,
    pub trailer_number: Option<String>,
    pub seal_number: Option<String>,
    pub shipment_ids: Vec<Uuid>,
}

/// The payload of `shipping.load_over_capacity`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OverCapacity {
    pub company_id: Uuid,
    pub load_id: Uuid,
    pub number: Option<String>,
    /// What is over: floor_positions, weight or volume.
    pub over: Vec<String>,
}

pub(crate) fn specs() -> Vec<EventSpec> {
    vec![
        EventSpec::new(
            SHIPPED,
            "A shipment left, by itself or on a load: its tracking, packages, the documents it \
             ships and where its freight goes. A wire tells the customer, or bills the freight.",
        )
        .payload::<Shipped>()
        .emitted_by(&["shipment.ship", "load.dispatch", "shipment.track"]),
        EventSpec::new(
            DELIVERED,
            "The carrier says a shipment was delivered. For an inbound one this is not a \
             receipt: a task asks a person to count it.",
        )
        .payload::<Delivered>()
        .emitted_by(&[
            "shipment.track",
            "shipment.track_number",
            "shipment.refresh_tracking",
        ]),
        EventSpec::new(
            ETA_CHANGED,
            "A shipment's expected date moved. Shipping moves the expected date of the \
             purchase orders it brings by it.",
        )
        .payload::<EtaChanged>()
        .emitted_by(&[
            "shipment.track",
            "shipment.track_number",
            "shipment.refresh_tracking",
        ]),
        EventSpec::new(
            EXCEPTION_REPORTED,
            "Damage, a shortage or the wrong goods were found on an inbound shipment.",
        )
        .payload::<ExceptionReported>()
        .emitted_by(&["shipment.report_exception"]),
        EventSpec::new(
            TENDERED,
            "A load was offered to a carrier. With channel manual a person sends it: a wire \
             opens a task or a message.",
        )
        .payload::<Tender>()
        .emitted_by(&["load.tender"]),
        EventSpec::new(TENDER_ANSWERED, "A carrier accepted or rejected a load.")
            .payload::<Tender>()
            .emitted_by(&["load.respond"]),
        EventSpec::new(
            TENDER_WITHDRAWN,
            "A tender was withdrawn or superseded: the carrier is to be told.",
        )
        .payload::<Tender>()
        .emitted_by(&["load.withdraw", "load.tender"]),
        EventSpec::new(LOAD_DISPATCHED, "A load left with its shipments.")
            .payload::<LoadDispatched>()
            .emitted_by(&["load.dispatch"]),
        EventSpec::new(
            LOAD_OVER_CAPACITY,
            "A load was tendered or dispatched holding more than its vehicle takes.",
        )
        .payload::<OverCapacity>()
        .emitted_by(&["load.tender", "load.dispatch"]),
    ]
}
