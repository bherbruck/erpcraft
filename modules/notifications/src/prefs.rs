//! What a person chose: channels and the lowest priority each carries,
//! quiet hours in their time zone, the daily summary, and the hourly cap.

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use erpcraft_kernel::{JsonSchema, PgConnection, Result, Uuid, scheduler, schemars};
use serde::{Deserialize, Serialize};

/// How much a message matters. Only `urgent` breaks quiet hours.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    Normal,
    High,
    Urgent,
}

impl Priority {
    pub fn as_str(self) -> &'static str {
        match self {
            Priority::Low => "low",
            Priority::Normal => "normal",
            Priority::High => "high",
            Priority::Urgent => "urgent",
        }
    }

    pub fn parse(text: &str) -> Option<Priority> {
        match text {
            "low" => Some(Priority::Low),
            "normal" => Some(Priority::Normal),
            "high" => Some(Priority::High),
            "urgent" => Some(Priority::Urgent),
            _ => None,
        }
    }
}

/// A way a person is reached. Each is a small adapter (see
/// [`crate::channels`]).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ChannelName {
    /// The inbox in the app: every notification is there.
    InApp,
    /// The address on the person's account.
    Email,
    /// A phone number, through the installation's SMS provider.
    Sms,
    /// A URL of the person's own that is sent a JSON POST.
    Webhook,
    /// A chat webhook URL that takes a message card.
    Teams,
    /// A chat webhook URL that takes `{"text"}`.
    Slack,
    /// The person's registered devices, through the installation's push
    /// gateway.
    Push,
}

impl ChannelName {
    pub const ALL: [ChannelName; 7] = [
        ChannelName::InApp,
        ChannelName::Email,
        ChannelName::Sms,
        ChannelName::Webhook,
        ChannelName::Teams,
        ChannelName::Slack,
        ChannelName::Push,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ChannelName::InApp => "in_app",
            ChannelName::Email => "email",
            ChannelName::Sms => "sms",
            ChannelName::Webhook => "webhook",
            ChannelName::Teams => "teams",
            ChannelName::Slack => "slack",
            ChannelName::Push => "push",
        }
    }

    pub fn parse(text: &str) -> Option<ChannelName> {
        ChannelName::ALL.into_iter().find(|c| c.as_str() == text)
    }
}

/// How one channel is used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelPref {
    /// The lowest priority this channel carries.
    pub min_priority: Priority,
    /// Collect what is below high priority into one summary a day, at
    /// `summary_at`, instead of sending each at once.
    #[serde(default)]
    pub daily: bool,
}

/// Hours in which nothing but urgent messages and messages about one's own
/// account go out; the rest waits for one summary when they end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuietHours {
    /// When they begin, in the person's time zone (`22:00`).
    pub start: NaiveTime,
    /// When they end (`07:00`); before `start` for hours over midnight.
    pub end: NaiveTime,
}

/// Where preferences came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// The person's own.
    Own,
    /// The company's default.
    Company,
    /// Nobody chose: in the app, and high priority by email.
    Default,
}

/// A person's preferences, or a company's default.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Preferences {
    /// The channels used, each with the lowest priority it carries. A
    /// channel left out is not used; the inbox in the app always is.
    pub channels: BTreeMap<ChannelName, ChannelPref>,
    pub quiet_hours: Option<QuietHours>,
    /// An IANA time zone, such as `Europe/Berlin`.
    pub time_zone: String,
    /// When the daily summary goes out, in the time zone.
    pub summary_at: NaiveTime,
    /// The most messages one channel carries in an hour; the rest wait for
    /// a summary.
    pub hourly_cap: i32,
    pub source: Source,
}

impl Preferences {
    pub fn default_for_nobody() -> Preferences {
        let mut channels = BTreeMap::new();
        channels.insert(
            ChannelName::InApp,
            ChannelPref {
                min_priority: Priority::Low,
                daily: false,
            },
        );
        channels.insert(
            ChannelName::Email,
            ChannelPref {
                min_priority: Priority::High,
                daily: false,
            },
        );
        Preferences {
            channels,
            quiet_hours: None,
            time_zone: "UTC".into(),
            summary_at: NaiveTime::from_hms_opt(8, 0, 0).expect("a valid time"),
            hourly_cap: DEFAULT_CAP,
            source: Source::Default,
        }
    }
}

/// The hourly cap unless one is chosen.
pub const DEFAULT_CAP: i32 = 20;

#[derive(sqlx::FromRow)]
struct Row {
    channels: serde_json::Value,
    quiet_start: Option<NaiveTime>,
    quiet_end: Option<NaiveTime>,
    time_zone: String,
    summary_at: NaiveTime,
    hourly_cap: i32,
}

impl Row {
    fn into_preferences(self, source: Source) -> Preferences {
        Preferences {
            channels: serde_json::from_value(self.channels).unwrap_or_default(),
            quiet_hours: match (self.quiet_start, self.quiet_end) {
                (Some(start), Some(end)) => Some(QuietHours { start, end }),
                _ => None,
            },
            time_zone: self.time_zone,
            summary_at: self.summary_at,
            hourly_cap: self.hourly_cap,
            source,
        }
    }
}

const COLUMNS: &str = "channels, quiet_start, quiet_end, time_zone, summary_at, hourly_cap";

/// The company's default, if it set one.
pub async fn company_default(
    conn: &mut PgConnection,
    company: Uuid,
) -> Result<Option<Preferences>> {
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM notification_company_default WHERE company_id = $1"
    ))
    .bind(company)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|r| r.into_preferences(Source::Company)))
}

/// What applies to a person for a message of `company`: their own, else the
/// company's default, else the default for nobody.
pub async fn resolve(
    conn: &mut PgConnection,
    user: Uuid,
    company: Option<Uuid>,
) -> Result<Preferences> {
    let own: Option<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM notification_preference WHERE user_id = $1"
    ))
    .bind(user)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(own) = own {
        return Ok(own.into_preferences(Source::Own));
    }
    if let Some(company) = company
        && let Some(default) = company_default(conn, company).await?
    {
        return Ok(default);
    }
    Ok(Preferences::default_for_nobody())
}

/// The first moment at or after `day` + `time` in `zone`, in UTC. A time
/// that a change of clocks skips is taken an hour later.
fn local_moment<Z: TimeZone>(zone: &Z, day: NaiveDate, time: NaiveTime) -> DateTime<Utc> {
    let naive = day.and_time(time);
    zone.from_local_datetime(&naive)
        .earliest()
        .or_else(|| {
            zone.from_local_datetime(&(naive + Duration::hours(1)))
                .earliest()
        })
        .map(|moment| moment.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&naive))
}

/// When the quiet hours `quiet` that hold at `now` end, in `zone`; `None`
/// when they do not hold.
fn quiet_until<Z: TimeZone>(
    zone: &Z,
    quiet: QuietHours,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let local = now.with_timezone(zone).naive_local();
    let (today, time) = (local.date(), local.time());
    let QuietHours { start, end } = quiet;
    if start == end {
        return None;
    }
    if start < end {
        (start <= time && time < end).then(|| local_moment(zone, today, end))
    } else if time >= start {
        Some(local_moment(zone, today + Duration::days(1), end))
    } else if time < end {
        Some(local_moment(zone, today, end))
    } else {
        None
    }
}

/// The next time, after `now`, it is `at` in `zone`.
fn next_at<Z: TimeZone>(zone: &Z, at: NaiveTime, now: DateTime<Utc>) -> DateTime<Utc> {
    let today = now.with_timezone(zone).naive_local().date();
    let moment = local_moment(zone, today, at);
    if moment > now {
        moment
    } else {
        local_moment(zone, today + Duration::days(1), at)
    }
}

impl Preferences {
    /// When the person's quiet hours end, if they are in them at `now`.
    pub fn quiet_until(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let quiet = self.quiet_hours?;
        match scheduler::parse_zone(&self.time_zone) {
            Ok(zone) => quiet_until(&zone, quiet, now),
            Err(_) => quiet_until(&Utc, quiet, now),
        }
    }

    /// When the next daily summary goes out after `now`.
    pub fn next_summary(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        match scheduler::parse_zone(&self.time_zone) {
            Ok(zone) => next_at(&zone, self.summary_at, now),
            Err(_) => next_at(&Utc, self.summary_at, now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn hm(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn prefs(zone: &str, quiet: Option<(NaiveTime, NaiveTime)>) -> Preferences {
        Preferences {
            quiet_hours: quiet.map(|(start, end)| QuietHours { start, end }),
            time_zone: zone.into(),
            ..Preferences::default_for_nobody()
        }
    }

    #[test]
    fn quiet_hours_over_midnight() {
        let p = prefs("UTC", Some((hm(22, 0), hm(7, 0))));
        assert_eq!(
            p.quiet_until(at("2026-03-10T23:30:00Z")),
            Some(at("2026-03-11T07:00:00Z"))
        );
        assert_eq!(
            p.quiet_until(at("2026-03-11T06:59:00Z")),
            Some(at("2026-03-11T07:00:00Z"))
        );
        assert_eq!(p.quiet_until(at("2026-03-11T07:00:00Z")), None);
        assert_eq!(p.quiet_until(at("2026-03-11T12:00:00Z")), None);
    }

    #[test]
    fn quiet_hours_within_a_day() {
        let p = prefs("UTC", Some((hm(12, 0), hm(13, 0))));
        assert_eq!(
            p.quiet_until(at("2026-03-10T12:15:00Z")),
            Some(at("2026-03-10T13:00:00Z"))
        );
        assert_eq!(p.quiet_until(at("2026-03-10T13:15:00Z")), None);
        assert_eq!(
            prefs("UTC", None).quiet_until(at("2026-03-10T12:15:00Z")),
            None
        );
    }

    #[test]
    fn quiet_hours_are_in_the_persons_time_zone() {
        // 22:00 to 07:00 in New York (UTC-5 in winter): 03:00 UTC is 22:00
        // there, so quiet until 12:00 UTC.
        let p = prefs("America/New_York", Some((hm(22, 0), hm(7, 0))));
        assert_eq!(
            p.quiet_until(at("2026-01-15T03:00:00Z")),
            Some(at("2026-01-15T12:00:00Z"))
        );
        assert_eq!(p.quiet_until(at("2026-01-15T20:00:00Z")), None);
    }

    #[test]
    fn the_daily_summary_is_the_next_one() {
        let p = Preferences {
            summary_at: hm(8, 0),
            ..prefs("Europe/Berlin", None)
        };
        // 06:00 UTC is 07:00 in Berlin in winter: today at 08:00 there.
        assert_eq!(
            p.next_summary(at("2026-01-15T06:00:00Z")),
            at("2026-01-15T07:00:00Z")
        );
        assert_eq!(
            p.next_summary(at("2026-01-15T07:00:00Z")),
            at("2026-01-16T07:00:00Z")
        );
    }

    #[test]
    fn priorities_are_ordered() {
        assert!(Priority::Urgent > Priority::High);
        assert!(Priority::High > Priority::Normal);
        assert!(Priority::Normal > Priority::Low);
        assert_eq!(Priority::parse("high"), Some(Priority::High));
        assert_eq!(ChannelName::parse("in_app"), Some(ChannelName::InApp));
    }
}
