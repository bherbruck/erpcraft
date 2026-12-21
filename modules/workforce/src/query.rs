//! The published queries: who is on shift, a crew's people, and leads.
//! Other modules (a tasks module, dispatch, scheduling) ask these by
//! command name and never read this module's tables.
//!
//! Who may ask: anyone with some standing in the company (a grant for it
//! or for all companies; a device and the person at it both). What they
//! hear is user ids and shift times, nothing personal. A crew or a shift
//! of a company the caller has no standing in is not found, as one that
//! does not exist.

use chrono::{DateTime, Utc};
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Error, JsonSchema, Result, async_trait, schemars,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::companies;

/// The most rows one answer holds.
const MAX_ROWS: i64 = 1000;

/// The company of a crew the caller may ask about, else not found.
async fn crew_company(ctx: &mut Ctx<'_>, crew: Uuid, within: &Option<Vec<Uuid>>) -> Result<Uuid> {
    let company: Option<Uuid> = sqlx::query_scalar("SELECT company_id FROM crew WHERE id = $1")
        .bind(crew)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    company
        .filter(|c| within.as_ref().is_none_or(|w| w.contains(c)))
        .ok_or_else(|| Error::not_found("crew"))
}

/// The company of a shift the caller may ask about, else not found.
async fn shift_company(ctx: &mut Ctx<'_>, shift: Uuid, within: &Option<Vec<Uuid>>) -> Result<Uuid> {
    let company: Option<Uuid> = sqlx::query_scalar("SELECT company_id FROM shift WHERE id = $1")
        .bind(shift)
        .fetch_optional(&mut *ctx.conn)
        .await?;
    company
        .filter(|c| within.as_ref().is_none_or(|w| w.contains(c)))
        .ok_or_else(|| Error::not_found("shift"))
}

// --------------------------------------------------------------- on shift

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OnShiftInput {
    /// Only this company; every company the caller has standing in when
    /// omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The moment to ask about; now when omitted.
    at: Option<DateTime<Utc>>,
    /// Only who works this shift.
    shift_id: Option<Uuid>,
    /// Only members of this crew.
    crew_id: Option<Uuid>,
    /// Only who holds this role in the shift's company.
    role_id: Option<Uuid>,
    /// Only this person: is this person on shift?
    user_id: Option<Uuid>,
    /// Only who is clocked in now (their last clock event in the company
    /// is a check-in).
    #[serde(default)]
    present_only: bool,
}

/// One person on one shift.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct OnShiftRow {
    pub user_id: Uuid,
    pub company_id: Uuid,
    pub shift_id: Uuid,
    /// The shift's name.
    pub shift_name: String,
    pub shift_pattern_id: Uuid,
    /// The crew they work it with, when the shift went to a crew.
    pub crew_id: Option<Uuid>,
    /// When this run of the shift started, and when it ends.
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    /// Their last clock event in the company is a check-in.
    pub clocked_in: bool,
}

#[derive(Serialize, JsonSchema)]
pub struct OnShiftOutput {
    /// The moment asked about.
    at: DateTime<Utc>,
    /// Who is on shift then, by person and shift.
    items: Vec<OnShiftRow>,
}

pub struct OnShift;

#[async_trait]
impl Command for OnShift {
    type Input = OnShiftInput;
    type Output = OnShiftOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "workforce.on_shift",
            "Who is on shift at a moment (now when omitted): the people assigned to a shift, \
             themselves or through their crew, whose shift has started and not ended, read \
             in the time zone of its pattern; a shift that ends at or before it starts runs \
             past midnight. Narrow it to a shift, a crew, a role or one person, or to who is \
             clocked in. Anyone with standing in the company may ask; the answer is user ids \
             and shift times.",
        )
        .label("On shift")
        .resource("shift")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: OnShiftInput) -> Result<OnShiftOutput> {
        let within = companies(ctx.actor, input.company_id)?;
        if let Some(shift) = input.shift_id {
            shift_company(ctx, shift, &within).await?;
        }
        if let Some(crew) = input.crew_id {
            crew_company(ctx, crew, &within).await?;
        }
        let at = input.at.unwrap_or_else(Utc::now);
        let mut items: Vec<OnShiftRow> = sqlx::query_as(
            "WITH occurrence AS (
                SELECT s.id AS shift_id, s.name AS shift_name, p.id AS shift_pattern_id,
                       p.company_id, d.day,
                       (d.day + s.start_time::time) AT TIME ZONE p.time_zone AS starts_at,
                       (d.day + s.end_time::time
                          + CASE WHEN s.end_time <= s.start_time
                                 THEN interval '1 day' ELSE interval '0 days' END)
                          AT TIME ZONE p.time_zone AS ends_at
                FROM shift s
                JOIN shift_pattern p ON p.id = s.shift_pattern_id
                CROSS JOIN LATERAL (VALUES (($1 AT TIME ZONE p.time_zone)::date),
                                           (($1 AT TIME ZONE p.time_zone)::date - 1)) AS d (day)
                WHERE p.active AND s.active
                  AND ($2::uuid[] IS NULL OR p.company_id = ANY ($2))
                  AND ($3::uuid IS NULL OR s.id = $3)
                  AND (ARRAY['mon','tue','wed','thu','fri','sat','sun'])
                        [extract(isodow FROM d.day)::int] = ANY (s.days)
             ), working AS (
                SELECT o.*, COALESCE(a.user_id, m.user_id) AS user_id, a.crew_id
                FROM occurrence o
                JOIN shift_assignment a ON a.shift_id = o.shift_id
                     AND a.valid_from <= o.day AND (a.valid_to IS NULL OR a.valid_to >= o.day)
                LEFT JOIN crew c ON c.id = a.crew_id
                LEFT JOIN crew_member m ON m.crew_id = a.crew_id
                WHERE o.starts_at <= $1 AND $1 < o.ends_at
                  AND (a.crew_id IS NULL OR c.active)
             )
             SELECT DISTINCT ON (w.user_id, w.shift_id)
                    w.user_id, w.company_id, w.shift_id, w.shift_name, w.shift_pattern_id,
                    w.crew_id, w.starts_at, w.ends_at,
                    COALESCE((SELECT e.direction = 'in' FROM clock_event e
                              WHERE e.company_id = w.company_id AND e.user_id = w.user_id
                                AND e.at <= $1
                              ORDER BY e.at DESC LIMIT 1), false) AS clocked_in
             FROM working w
             JOIN app_user u ON u.id = w.user_id AND u.active
             WHERE ($4::uuid IS NULL OR w.user_id = $4)
               AND ($5::uuid IS NULL OR EXISTS (SELECT 1 FROM crew_member cm
                                                WHERE cm.crew_id = $5 AND cm.user_id = w.user_id))
               AND ($6::uuid IS NULL OR EXISTS (SELECT 1 FROM role_assignment ra
                                                WHERE ra.role_id = $6 AND ra.user_id = w.user_id
                                                  AND (ra.company_id IS NULL
                                                       OR ra.company_id = w.company_id)))
             ORDER BY w.user_id, w.shift_id, w.crew_id NULLS FIRST, w.starts_at
             LIMIT $7",
        )
        .bind(at)
        .bind(&within)
        .bind(input.shift_id)
        .bind(input.user_id)
        .bind(input.crew_id)
        .bind(input.role_id)
        .bind(MAX_ROWS)
        .fetch_all(&mut *ctx.conn)
        .await?;
        if input.present_only {
            items.retain(|row| row.clocked_in);
        }
        Ok(OnShiftOutput { at, items })
    }
}

// ---------------------------------------------------------------- members

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MembersInput {
    /// Only this company; every company the caller has standing in when
    /// omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The crew whose people to list.
    crew_id: Option<Uuid>,
    /// The person whose crews to list.
    user_id: Option<Uuid>,
}

/// One person in one crew.
#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Membership {
    pub crew_id: Uuid,
    pub company_id: Uuid,
    pub user_id: Uuid,
    /// The crew's lead.
    pub lead_id: Option<Uuid>,
}

#[derive(Serialize, JsonSchema)]
pub struct MembersOutput {
    items: Vec<Membership>,
}

pub struct Members;

#[async_trait]
impl Command for Members {
    type Input = MembersInput;
    type Output = MembersOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "workforce.members",
            "The people of an active crew, or the active crews a person belongs to (give \
             crew_id or user_id, or both to ask whether one is in the other), with each \
             crew's lead. Only active users. Anyone with standing in the company may ask.",
        )
        .label("Crew members")
        .resource("crew")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: MembersInput) -> Result<MembersOutput> {
        if input.crew_id.is_none() && input.user_id.is_none() {
            return Err(Error::field("crew_id", "give crew_id, user_id or both"));
        }
        let within = companies(ctx.actor, input.company_id)?;
        if let Some(crew) = input.crew_id {
            crew_company(ctx, crew, &within).await?;
        }
        let items = sqlx::query_as(
            "SELECT m.crew_id, c.company_id, m.user_id, c.lead_id
             FROM crew_member m
             JOIN crew c ON c.id = m.crew_id AND c.active
             JOIN app_user u ON u.id = m.user_id AND u.active
             WHERE ($1::uuid[] IS NULL OR c.company_id = ANY ($1))
               AND ($2::uuid IS NULL OR m.crew_id = $2)
               AND ($3::uuid IS NULL OR m.user_id = $3)
             ORDER BY m.crew_id, m.user_id
             LIMIT $4",
        )
        .bind(&within)
        .bind(input.crew_id)
        .bind(input.user_id)
        .bind(MAX_ROWS)
        .fetch_all(&mut *ctx.conn)
        .await?;
        Ok(MembersOutput { items })
    }
}

// ---------------------------------------------------------------- lead of

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LeadOfInput {
    /// The company to look in: the person's crews in it only. Every
    /// company the caller has standing in when omitted.
    #[schemars(extend("x-field-type" = { "kind": "link", "entity": "company", "key": "id" }))]
    company_id: Option<Uuid>,
    /// The crew whose lead to name.
    crew_id: Option<Uuid>,
    /// The shift whose leads to name: the leads of the crews that work it
    /// on the day of `at`.
    shift_id: Option<Uuid>,
    /// The person whose leads to name: the leads of their crews, never
    /// themselves.
    user_id: Option<Uuid>,
    /// The moment, for a shift; now when omitted.
    at: Option<DateTime<Utc>>,
}

#[derive(Serialize, JsonSchema)]
pub struct LeadOfOutput {
    /// The leads, active users, each once.
    leads: Vec<Uuid>,
}

pub struct LeadOf;

#[async_trait]
impl Command for LeadOf {
    type Input = LeadOfInput;
    type Output = LeadOfOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "workforce.lead_of",
            "Who leads a crew, a shift (the leads of the crews assigned to it that day) or a \
             person (the leads of their crews): the one to tell when work waits. Give one of \
             crew_id, shift_id and user_id. Anyone with standing in the company may ask.",
        )
        .label("Lead of")
        .resource("crew")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: LeadOfInput) -> Result<LeadOfOutput> {
        let given = [
            input.crew_id.is_some(),
            input.shift_id.is_some(),
            input.user_id.is_some(),
        ];
        if given.iter().filter(|g| **g).count() != 1 {
            return Err(Error::field(
                "crew_id",
                "give one of crew_id, shift_id and user_id",
            ));
        }
        let within = companies(ctx.actor, input.company_id)?;
        let at = input.at.unwrap_or_else(Utc::now);
        let leads: Vec<Uuid> = if let Some(crew) = input.crew_id {
            crew_company(ctx, crew, &within).await?;
            sqlx::query_scalar(
                "SELECT c.lead_id FROM crew c JOIN app_user u ON u.id = c.lead_id AND u.active
                 WHERE c.id = $1",
            )
            .bind(crew)
            .fetch_all(&mut *ctx.conn)
            .await?
        } else if let Some(shift) = input.shift_id {
            shift_company(ctx, shift, &within).await?;
            sqlx::query_scalar(
                "SELECT DISTINCT c.lead_id
                 FROM shift s
                 JOIN shift_pattern p ON p.id = s.shift_pattern_id
                 JOIN shift_assignment a ON a.shift_id = s.id
                 JOIN crew c ON c.id = a.crew_id AND c.active
                 JOIN app_user u ON u.id = c.lead_id AND u.active
                 WHERE s.id = $1
                   AND a.valid_from <= ($2 AT TIME ZONE p.time_zone)::date
                   AND (a.valid_to IS NULL OR a.valid_to >= ($2 AT TIME ZONE p.time_zone)::date - 1)
                 ORDER BY c.lead_id",
            )
            .bind(shift)
            .bind(at)
            .fetch_all(&mut *ctx.conn)
            .await?
        } else {
            sqlx::query_scalar(
                "SELECT DISTINCT c.lead_id
                 FROM crew_member m
                 JOIN crew c ON c.id = m.crew_id AND c.active
                 JOIN app_user u ON u.id = c.lead_id AND u.active
                 WHERE m.user_id = $1 AND c.lead_id <> $1
                   AND ($2::uuid[] IS NULL OR c.company_id = ANY ($2))
                 ORDER BY c.lead_id",
            )
            .bind(input.user_id)
            .bind(&within)
            .fetch_all(&mut *ctx.conn)
            .await?
        };
        Ok(LeadOfOutput { leads })
    }
}
