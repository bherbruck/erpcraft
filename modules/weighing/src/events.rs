//! The events weighing publishes itself. Every command's own event is
//! published too, as for any command.

use erpcraft_kernel::events::EventSpec;

use crate::ticket::Ticket;

pub(crate) const COMPLETED: &str = "weighing.ticket_completed";
pub(crate) const VOIDED: &str = "weighing.ticket_voided";

pub(crate) fn specs() -> Vec<EventSpec> {
    vec![
        EventSpec::new(
            COMPLETED,
            "A scale ticket has both its weights: its net is known. A wire drafts the receipt \
             or delivery it is for, or applies it to an agreement.",
        )
        .payload::<Ticket>()
        .emitted_by(&[
            "scale_ticket.weigh_in",
            "scale_ticket.weigh_out",
            "scale_ticket.record",
            "scale_ticket.correct",
        ]),
        EventSpec::new(
            VOIDED,
            "A scale ticket was voided, on its own or by a correction that replaces it.",
        )
        .payload::<Ticket>()
        .emitted_by(&["scale_ticket.void", "scale_ticket.correct"]),
    ]
}
