//! What the registry refuses when the server starts.

use std::sync::Arc;

use erpcraft_kernel::{
    Command, CommandSpec, Ctx, DynCommand, Module, PrimaryWhenSpec, Result, async_trait, command,
};
use serde_json::Value;

struct Odd;

impl Module for Odd {
    fn name(&self) -> &'static str {
        "odd"
    }

    fn commands(&self) -> Vec<Arc<dyn DynCommand>> {
        vec![command(Reclose)]
    }
}

/// A command on fiscal periods that applies to open ones but says it is
/// the primary action on closed ones.
struct Reclose;

#[async_trait]
impl Command for Reclose {
    type Input = Value;
    type Output = Value;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action("fiscal_period.reclose", "Close an open period again.")
            .resource("fiscal_period")
            .from_states(&["open"])
            .primary_when(PrimaryWhenSpec::states(&["closed"]))
    }

    async fn run(&self, _ctx: &mut Ctx<'_>, input: Value) -> Result<Value> {
        Ok(input)
    }
}

/// Review 9: primary_when's states must be states the command applies from.
#[tokio::test]
async fn a_command_is_not_primary_in_a_state_it_does_not_apply_from() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .unwrap();
    let error = erpcraft_server::modules(pool)
        .module(Odd)
        .build()
        .err()
        .expect("the registry took a primary state the command does not apply from");
    let message = error.to_string();
    assert!(
        message.contains("is primary in state 'closed', which it does not apply from"),
        "{message}"
    );
}

/// A module's default schedule must name a command some module declares.
#[tokio::test]
async fn a_default_schedule_of_an_unknown_command_is_refused() {
    struct Calendar;

    impl Module for Calendar {
        fn name(&self) -> &'static str {
            "calendar"
        }

        fn schedules(&self) -> Vec<erpcraft_kernel::scheduler::ScheduleSpec> {
            vec![erpcraft_kernel::scheduler::ScheduleSpec::new(
                "calendar.tick",
                "calendar.no_such_command",
                "@hourly",
                "Runs nothing that exists.",
            )]
        }
    }

    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://nobody@127.0.0.1:1/none")
        .unwrap();
    let error = erpcraft_server::modules(pool)
        .module(Calendar)
        .build()
        .err()
        .expect("the registry took a schedule of a command no module declares");
    let message = error.to_string();
    assert!(
        message.contains("runs the command 'calendar.no_such_command', which no module declares"),
        "{message}"
    );
}

/// A module's default schedule must have a cron expression and a time
/// zone that can be read.
#[tokio::test]
async fn a_default_schedule_with_a_bad_cron_or_zone_is_refused() {
    struct Calendar(&'static str, &'static str);

    impl Module for Calendar {
        fn name(&self) -> &'static str {
            "calendar"
        }

        fn schedules(&self) -> Vec<erpcraft_kernel::scheduler::ScheduleSpec> {
            vec![
                erpcraft_kernel::scheduler::ScheduleSpec::new(
                    "calendar.tick",
                    "meta.describe",
                    self.0,
                    "Describes the system.",
                )
                .time_zone(self.1),
            ]
        }
    }

    for (cron, zone, expected) in [
        ("every hour", "UTC", "cannot be read"),
        ("@hourly", "Mars/Olympus", "is not a known time zone"),
    ] {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let error = erpcraft_server::modules(pool)
            .module(Calendar(cron, zone))
            .build()
            .err()
            .expect("the registry took a schedule it cannot read");
        let message = error.to_string();
        assert!(message.contains(expected), "{message}");
    }
}

/// Payload channels and queues are named after their module, once, with
/// permissions such as `resource:action`.
#[tokio::test]
async fn bad_payload_channels_and_queues_are_refused() {
    use erpcraft_kernel::payload::PayloadChannel;
    use erpcraft_kernel::queue::QueueMeta;

    struct Inbox {
        channels: Vec<PayloadChannel>,
        queues: Vec<QueueMeta>,
    }

    impl Module for Inbox {
        fn name(&self) -> &'static str {
            "inbox"
        }

        fn payload_channels(&self) -> Vec<PayloadChannel> {
            self.channels.clone()
        }

        fn queues(&self) -> Vec<QueueMeta> {
            self.queues.clone()
        }
    }

    let channel = |name: &str, permission: &str| PayloadChannel::new(name, "Files", permission);
    let queue =
        |name: &str, read: &str| QueueMeta::new(name, "Queue", "", read, "inbox_item:close");
    let cases = [
        (
            vec![
                channel("inbox.files", "inbox_file:store"),
                channel("inbox.files", "inbox_file:store"),
            ],
            vec![],
            "payload channel 'inbox.files' is declared twice",
        ),
        (
            vec![channel("other.files", "inbox_file:store")],
            vec![],
            "must be named 'inbox.'",
        ),
        (
            vec![channel("inbox.files", "inbox_file")],
            vec![],
            "is not a permission",
        ),
        (
            vec![channel("inbox.files", "inbox_file:store").max_bytes(0)],
            vec![],
            "max_bytes",
        ),
        (
            vec![channel("inbox.files", "inbox_file:store").media_types(&["csv"])],
            vec![],
            "is not a media type",
        ),
        (
            vec![],
            vec![
                queue("inbox.review", "inbox_item:read"),
                queue("inbox.review", "inbox_item:read"),
            ],
            "queue 'inbox.review' is declared twice",
        ),
        (
            vec![],
            vec![queue("inbox", "inbox_item:read")],
            "must be named 'inbox.'",
        ),
        (
            vec![],
            vec![queue("inbox.review", "Inbox:read")],
            "is not a permission",
        ),
    ];
    for (channels, queues, expected) in cases {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .unwrap();
        let error = erpcraft_server::modules(pool)
            .module(Inbox { channels, queues })
            .build()
            .err()
            .unwrap_or_else(|| {
                panic!("the registry took a declaration it should refuse: {expected}")
            });
        let message = error.to_string();
        assert!(message.contains(expected), "{expected}: {message}");
    }
}
