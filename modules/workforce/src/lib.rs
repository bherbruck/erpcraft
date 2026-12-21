//! Workforce: crews, shift patterns and who is on shift (#14). See
//! "Workforce" in ARCHITECTURE.md.
//!
//! A crew is people who work together, with a lead. A shift pattern is a
//! set of named shifts (the days each starts on, its hours, crossing
//! midnight or not) read in one time zone, for a company or for one site
//! or work center. A person or a whole crew is assigned to a shift from
//! one day to another. Clock events say who checked in or out at a
//! station; they are kept as they happened.
//!
//! What other modules ask is published as queries: `workforce.on_shift`
//! (who is on a shift, in a crew or holding a role at a time),
//! `workforce.members` (a crew's people, or a person's crews) and
//! `workforce.lead_of` (who leads a crew, a shift or a person). A tasks
//! module sends work to a crew or a shift through them, by command name.
//!
//! Out of scope: pay, personnel records and anything personal beyond the
//! link to a user.
//!
//! A silo-zone module: it imports no other module and reads no other
//! module's tables.

use std::sync::Arc;

use erpcraft_kernel::{
    Actor, DynCommand, EntityMeta, Error, FieldMeta, FieldType, Migration, Module, Registry,
    Result, command,
};
use serde_json::{Map, Value};
use uuid::Uuid;

mod clock;
mod query;

/// Record clock events for oneself.
pub const CLOCK: &str = "workforce:clock";
/// Record clock events for anyone of a company, and read them all.
pub const MANAGE: &str = "workforce:manage";

/// The days a shift starts on, as stored.
pub const DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

pub struct WorkforceModule;

impl Module for WorkforceModule {
    fn name(&self) -> &'static str {
        "workforce"
    }

    fn label(&self) -> String {
        "Workforce".into()
    }

    fn zone(&self) -> erpcraft_kernel::zone::Zone {
        erpcraft_kernel::zone::Zone::Silo
    }

    fn owned_resources(&self) -> Vec<erpcraft_kernel::OwnedResource> {
        use erpcraft_kernel::OwnedResource;
        vec![OwnedResource::new(
            "clock_event",
            "clock_event",
            "company_id",
        )]
    }

    fn migrations(&self) -> Vec<Migration> {
        vec![Migration {
            version: 1,
            name: "workforce",
            sql: include_str!("../migrations/0001_workforce.sql"),
        }]
    }

    fn entities(&self) -> Vec<EntityMeta> {
        let created = || FieldMeta::new("created_at", "Created", FieldType::Timestamp).readonly();
        let company = || {
            FieldMeta::new("company_id", "Company", FieldType::link("company"))
                .required()
                .immutable()
        };
        let inherited = || {
            FieldMeta::new("company_id", "Company", FieldType::link("company"))
                .immutable()
                .help("The parent's company; filled in from it.")
        };
        vec![
            EntityMeta::new("crew", "Crew")
                .field(company())
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(
                    FieldMeta::new("lead_id", "Lead", FieldType::link("user")).help(
                        "Who leads the crew: told when the crew's work waits too long, and \
                         asked for by workforce.lead_of.",
                    ),
                )
                .field(FieldMeta::new("active", "Active", FieldType::Bool))
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .active_field("active")
                .company_field("company_id"),
            EntityMeta::new("crew_member", "Crew member")
                .field(
                    FieldMeta::new("crew_id", "Crew", FieldType::link("crew"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("user_id", "Person", FieldType::link("user"))
                        .required()
                        .immutable(),
                )
                .field(inherited())
                .field(created())
                .order_by(&["crew_id"])
                .child_of("crew", "crew_id")
                .company_field("company_id"),
            EntityMeta::new("shift_pattern", "Shift pattern")
                .field(company())
                .field(FieldMeta::new("code", "Code", FieldType::Text).required())
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(
                    FieldMeta::new("time_zone", "Time zone", FieldType::Text).help(
                        "The time zone its shifts' hours are read in, such as \
                         America/Chicago; UTC when left out.",
                    ),
                )
                .field(
                    FieldMeta::new("site_code", "Site", FieldType::Text)
                        .help("The site it is for, by its code; the whole company when empty."),
                )
                .field(
                    FieldMeta::new("work_center_code", "Work center", FieldType::Text)
                        .help("The work center it is for, by its code; every one when empty."),
                )
                .field(FieldMeta::new("active", "Active", FieldType::Bool))
                .field(created())
                .order_by(&["code"])
                .search(&["code", "name"])
                .active_field("active")
                .company_field("company_id")
                .validator(validate_pattern),
            EntityMeta::new("shift", "Shift")
                .field(
                    FieldMeta::new(
                        "shift_pattern_id",
                        "Pattern",
                        FieldType::link("shift_pattern"),
                    )
                    .required()
                    .immutable(),
                )
                .field(FieldMeta::new("name", "Name", FieldType::Text).required())
                .field(FieldMeta::new("days", "Days", FieldType::TextArray).help(
                    "The days it starts on: mon, tue, wed, thu, fri, sat, sun; Monday to \
                         Friday when left out.",
                ))
                .field(
                    FieldMeta::new("start_time", "Starts", FieldType::Text)
                        .required()
                        .help("When it starts, HH:MM in the pattern's time zone."),
                )
                .field(
                    FieldMeta::new("end_time", "Ends", FieldType::Text)
                        .required()
                        .help(
                            "When it ends, HH:MM. At or before the start it ends the next day: \
                             the shift crosses midnight.",
                        ),
                )
                .field(FieldMeta::new("active", "Active", FieldType::Bool))
                .field(inherited())
                .field(created())
                .order_by(&["shift_pattern_id", "start_time"])
                .search(&["name"])
                .active_field("active")
                .child_of("shift_pattern", "shift_pattern_id")
                .company_field("company_id")
                .validator(validate_shift),
            EntityMeta::new("shift_assignment", "Shift assignment")
                .field(
                    FieldMeta::new("shift_id", "Shift", FieldType::link("shift"))
                        .required()
                        .immutable(),
                )
                .field(
                    FieldMeta::new("user_id", "Person", FieldType::link("user"))
                        .help("The person who works the shift; or give a crew."),
                )
                .field(
                    FieldMeta::new("crew_id", "Crew", FieldType::link("crew"))
                        .help("The crew that works the shift, all its members; or give a person."),
                )
                .field(
                    FieldMeta::new("valid_from", "From", FieldType::Date)
                        .required()
                        .help("The first day a shift starts on that it covers."),
                )
                .field(
                    FieldMeta::new("valid_to", "To", FieldType::Date)
                        .help("The last day a shift starts on that it covers; open when empty."),
                )
                .field(inherited())
                .field(created())
                .order_by(&["shift_id", "valid_from"])
                .child_of("shift", "shift_id")
                .company_field("company_id")
                .written_together(&["user_id", "crew_id"])
                .validator(validate_assignment),
        ]
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![
            command(query::OnShift),
            command(query::Members),
            command(query::LeadOf),
            command(clock::Record),
            command(clock::List),
        ]
    }
}

// ------------------------------------------------------------- validators

fn validate_pattern(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    if let Some(zone) = data.get("time_zone").and_then(Value::as_str) {
        erpcraft_kernel::scheduler::parse_zone(zone)
            .map_err(|why| Error::field("time_zone", why))?;
    }
    Ok(())
}

/// Whether `text` is a time of day, HH:MM.
pub(crate) fn is_time(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() == 5
        && b[2] == b':'
        && b[..2].iter().chain(&b[3..]).all(u8::is_ascii_digit)
        && text[..2] < *"24"
        && text[3..] < *"60"
}

fn validate_shift(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    for field in ["start_time", "end_time"] {
        if let Some(value) = data.get(field)
            && !value.as_str().is_some_and(is_time)
        {
            return Err(Error::field(field, "must be a time of day, HH:MM"));
        }
    }
    if let Some(days) = data.get("days") {
        let ok = days.as_array().is_some_and(|days| {
            !days.is_empty()
                && days
                    .iter()
                    .all(|d| d.as_str().is_some_and(|d| DAYS.contains(&d)))
        });
        if !ok {
            return Err(Error::field(
                "days",
                "must be some of mon, tue, wed, thu, fri, sat, sun",
            ));
        }
    }
    Ok(())
}

fn validate_assignment(_: &Registry, data: &Map<String, Value>) -> Result<()> {
    let given = |f: &str| data.get(f).is_some_and(|v| !v.is_null());
    if (data.contains_key("user_id") || data.contains_key("crew_id"))
        && given("user_id") == given("crew_id")
    {
        return Err(Error::field(
            "user_id",
            "a shift goes to a person or to a crew: give one of user_id and crew_id",
        ));
    }
    if let (Some(from), Some(to)) = (
        data.get("valid_from").and_then(Value::as_str),
        data.get("valid_to").and_then(Value::as_str),
    ) && to < from
    {
        return Err(Error::field("valid_to", "must not be before valid_from"));
    }
    Ok(())
}

// ----------------------------------------------------------------- people

/// The person behind the actor: the person at a device, else the actor.
pub(crate) fn person(actor: &Actor) -> Uuid {
    actor.acting_user_id().unwrap_or(actor.user_id)
}

/// The companies the actor has some standing in (a grant for it, or for
/// all companies), with the person at a device too: `None` for all.
pub(crate) fn reach(actor: &Actor) -> Option<Vec<Uuid>> {
    let one = |a: &Actor| -> Option<Vec<Uuid>> {
        if a.is_admin || a.grants.iter().any(|g| g.company_id.is_none()) {
            return None;
        }
        Some(a.grants.iter().filter_map(|g| g.company_id).collect())
    };
    let mine = one(actor);
    let theirs = actor.acting.as_deref().map(one);
    match (mine, theirs) {
        (mine, None) => mine,
        (None, Some(theirs)) => theirs,
        (Some(mine), Some(None)) => Some(mine),
        (Some(mine), Some(Some(theirs))) => {
            Some(mine.into_iter().filter(|c| theirs.contains(c)).collect())
        }
    }
}

/// The companies to look in: the one asked about, which the actor must
/// have standing in, or all those they have.
pub(crate) fn companies(actor: &Actor, company: Option<Uuid>) -> Result<Option<Vec<Uuid>>> {
    let reach = reach(actor);
    match company {
        Some(company) => {
            if reach.as_ref().is_some_and(|r| !r.contains(&company)) {
                return Err(Error::forbidden("you have no standing in this company"));
            }
            Ok(Some(vec![company]))
        }
        None => Ok(reach),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_of_day_are_checked() {
        for ok in ["00:00", "07:30", "23:59", "22:00"] {
            assert!(is_time(ok), "{ok}");
        }
        for bad in ["24:00", "7:30", "07:60", "0730", "aa:bb", "07:30:00"] {
            assert!(!is_time(bad), "{bad}");
        }
    }
}
