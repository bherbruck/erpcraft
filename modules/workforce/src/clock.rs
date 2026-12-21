//! Clock events: a person checked in or out at a station. Kept as they
//! happened (the table refuses changes): a wrong one is set right by
//! another. They say who is here; they are not pay and not a timesheet.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{CLOCK, MANAGE, person};

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    In,
    Out,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordInput {
    /// The company they work for.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// `in` or `out`.
    direction: Direction,
    /// Where: the station, gate or device, as the company names it.
    station: Option<String>,
    /// Who checked in or out: the person at the device, or the caller,
    /// when omitted. Someone else takes workforce:manage.
    user_id: Option<Uuid>,
    /// A word on it, such as why a missed check-out is recorded now.
    note: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct ClockEvent {
    pub id: Uuid,
    pub company_id: Uuid,
    pub user_id: Uuid,
    /// `in` or `out`.
    pub direction: String,
    pub station: Option<String>,
    pub at: DateTime<Utc>,
    /// The user that recorded it (a device, or the person).
    pub recorded_by: Uuid,
    /// The person at the device, when a device recorded it.
    pub acting_user_id: Option<Uuid>,
    pub note: Option<String>,
}

fn clean(text: Option<String>, max: usize) -> Option<String> {
    text.map(|t| {
        t.chars()
            .filter(|c| !c.is_control())
            .take(max)
            .collect::<String>()
            .trim()
            .to_owned()
    })
    .filter(|t| !t.is_empty())
}

pub struct Record;

#[async_trait]
impl Command for Record {
    type Input = RecordInput;
    type Output = ClockEvent;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "clock.record",
            "Say a person checked in or out at a station, now: the person at the device, or \
             the caller. Takes workforce:clock for the company; recording for someone else \
             takes workforce:manage. A device with nobody at it records only for someone \
             named, with workforce:manage. Clock events are never changed or removed.",
        )
        .label("Clock in or out")
        .resource("clock_event")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RecordInput) -> Result<ClockEvent> {
        let actor = ctx.actor;
        let nobody_at_device = actor.principal.is_service() && actor.acting.is_none();
        let subject = match input.user_id {
            Some(user) if nobody_at_device || user != person(actor) => {
                ctx.require(MANAGE, input.company_id)?;
                user
            }
            Some(user) => user,
            None if nobody_at_device => {
                return Err(Error::field(
                    "user_id",
                    "a device with nobody at it records a clock event only for a person named",
                ));
            }
            None => person(actor),
        };
        if !actor.can(MANAGE, input.company_id) {
            ctx.require(CLOCK, input.company_id)?;
        }
        let is_person: Option<bool> =
            sqlx::query_scalar("SELECT active AND kind = 'person' FROM app_user WHERE id = $1")
                .bind(subject)
                .fetch_optional(&mut *ctx.conn)
                .await?;
        if is_person != Some(true) {
            return Err(Error::field("user_id", "must be an active person"));
        }
        let id = new_id();
        let event: ClockEvent = sqlx::query_as(
            "INSERT INTO clock_event (id, company_id, user_id, direction, station, recorded_by,
                acting_user_id, note)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             RETURNING id, company_id, user_id, direction, station, at, recorded_by,
                acting_user_id, note",
        )
        .bind(id)
        .bind(input.company_id)
        .bind(subject)
        .bind(match input.direction {
            Direction::In => "in",
            Direction::Out => "out",
        })
        .bind(clean(input.station, 200))
        .bind(actor.user_id)
        .bind(actor.acting_user_id())
        .bind(clean(input.note, 2000))
        .fetch_one(&mut *ctx.conn)
        .await?;
        ctx.touch("clock_event", id);
        Ok(event)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListInput {
    /// The company.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Uuid,
    /// Only this person's; the caller's own when they do not hold
    /// workforce:manage.
    user_id: Option<Uuid>,
    /// Only events at or after this time.
    since: Option<DateTime<Utc>>,
    /// At most 500; 100 when omitted.
    limit: Option<i64>,
}

#[derive(Serialize, JsonSchema)]
pub struct ClockPage {
    /// Newest first.
    items: Vec<ClockEvent>,
}

pub struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = ClockPage;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "clock.list",
            "Clock events of a company, newest first: anyone's with workforce:manage, else \
             only the caller's own (with workforce:clock).",
        )
        .label("Clock events")
        .resource("clock_event")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: ListInput) -> Result<ClockPage> {
        let me = person(ctx.actor);
        let user = if ctx.actor.can(MANAGE, input.company_id) {
            input.user_id
        } else {
            ctx.require(CLOCK, input.company_id)?;
            if input.user_id.is_some_and(|u| u != me) {
                return Err(Error::forbidden(format!(
                    "reading another person's clock events takes '{MANAGE}'"
                )));
            }
            Some(me)
        };
        let limit = ctx.actor.page_limit(input.limit, 100, 500);
        let items = sqlx::query_as(
            "SELECT id, company_id, user_id, direction, station, at, recorded_by,
                acting_user_id, note
             FROM clock_event
             WHERE company_id = $1 AND ($2::uuid IS NULL OR user_id = $2)
               AND ($3::timestamptz IS NULL OR at >= $3)
             ORDER BY at DESC, id DESC LIMIT $4",
        )
        .bind(input.company_id)
        .bind(user)
        .bind(input.since)
        .bind(limit)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(ClockPage { items })
    }
}
