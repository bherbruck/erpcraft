//! From outbox events to notifications: who hears about an event, and what
//! each of them may be told.
//!
//! The module reads the event and nothing of another module: the payload,
//! the records the command touched (the kernel's audit), and what a
//! published command answers when run as the reader (`approval.get`,
//! `task.get`, `comment.get`). It knows these by name, and does without
//! any that is not installed.
//!
//! Who hears about it:
//!
//! - **Approvals** (`approval.requested`): the people who may approve,
//!   holders of the rule's role or permission, never the person who asked.
//!   Administrators qualify too, but are told only when nobody else does.
//!   `approval.approved` (once it ran), `approval.rejected`: the person who
//!   asked.
//! - **Tasks** (`task.create`, `task.reassign`): the assignee, or the
//!   holders of the assigned role; `tasks.escalated`: the person it names.
//! - **Comments** (`comments.mentioned`, `comments.replied`): the person
//!   each event names.
//! - **Security** (tokens made, rotated or revoked; sign-in identities and
//!   roles changed): the person whose account it is. Never held back.
//! - **Subscriptions**: by topic, by record (and the records that link to
//!   it), for a person, the holders of a role, or a record's followers.
//!
//! The person who made the change is not told about it, unless it is about
//! the security of their own account.
//!
//! What they may see: before anything about a record is written into a
//! notification, it is checked as the reader. A record the event touched
//! is checked with the kernel's live-update rule (`live::visible`): the
//! same reach as reading it. An approval, task or comment is checked by
//! running its `get` command as the reader. What the reader may not see is
//! told as a generic line with no link (a subscription), or not at all (an
//! approval, task or comment).

use std::collections::BTreeMap;

use chrono::Utc;
use erpcraft_kernel::authz::load_actor;
use erpcraft_kernel::command::{Options, Origin, execute_with};
use erpcraft_kernel::live::{self, Filter, Raw};
use erpcraft_kernel::{Actor, Event, Kernel, PgConnection, Result, Uuid, schemars};
use serde_json::{Value, json};

use crate::prefs::Priority;

/// Commands whose events are about the security of a person's account.
/// Each tells the person named by the input's `user_id`, else the person
/// who ran it.
pub const SECURITY_TOPICS: &[&str] = &[
    "auth.create_token",
    "auth.rotate_token",
    "auth.revoke_token",
    "sso_identity.set",
    "sso_identity.delete",
    "user.assign_role",
    "user.revoke_role",
];

/// Events this module never turns into notifications: its own, and the
/// email it asks for.
pub fn ignored(topic: &str) -> bool {
    topic.starts_with("notification.")
        || topic.starts_with("notification_preference.")
        || topic.starts_with("subscription.")
        || topic.starts_with("channel_binding.")
        || topic == crate::channels::MAIL_COMMAND
}

/// What kind of message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Event,
    /// About the person's own account: never held back.
    Security,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Event => "event",
            Kind::Security => "security",
        }
    }
}

/// A button: run `command` with `input`, as the reader.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, erpcraft_kernel::JsonSchema)]
pub struct Action {
    /// Names the button within its notification.
    pub key: String,
    pub label: String,
    pub command: String,
    pub input: Value,
}

/// How to tell whether the reader may see what a message is about.
#[derive(Debug, Clone)]
pub enum Probe {
    /// Nothing to check: about the reader's own account, or written by a
    /// sender who named no record.
    Nothing,
    /// Run this published query as the reader; refused or not found means
    /// not visible. Its output may give the content.
    Query { command: &'static str, input: Value },
    /// The records, as `(resource, id)`; at least one must be readable.
    Records(Vec<(String, Uuid)>),
}

/// How the content is written once the probe answers.
#[derive(Debug, Clone)]
pub enum Render {
    /// As given.
    Fixed,
    /// The approval as `approval.get` returned it.
    Approval { requested: bool },
    /// The task as `task.get` returned it.
    Task { prefix: &'static str },
    /// The comment as `comment.get` returned it.
    Comment { title: &'static str },
}

/// One person who is to be told.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub user_id: Uuid,
    pub priority: Priority,
    pub kind: Kind,
    pub title: String,
    pub body: String,
    /// About this record, when the reader may read it.
    pub about: Option<(String, Uuid)>,
    /// A path in the app.
    pub link: Option<String>,
    pub actions: Vec<Action>,
    pub probe: Probe,
    pub render: Render,
    /// Told something when the probe says no: a generic line, or nothing.
    pub generic: bool,
}

/// What a notification is made of once checked.
#[derive(Debug, Clone)]
pub struct Content {
    pub title: String,
    pub body: String,
    pub about: Option<(String, Uuid)>,
    pub link: Option<String>,
    pub actions: Vec<Action>,
}

/// The one line said when the reader may not see what changed.
pub const GENERIC: &str = "Something you follow changed";

fn uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|s| Uuid::parse_str(s).ok())
}

/// The app's path to a record of `resource`.
pub fn link_to(kernel: &Kernel, company: Option<Uuid>, resource: &str, id: Uuid) -> Option<String> {
    let company = company?;
    let registry = kernel.registry();
    if registry.entity(resource).is_ok() {
        Some(format!("/c/{company}/e/{resource}/{id}"))
    } else if registry.doc_type(resource).is_ok() {
        Some(format!("/c/{company}/d/{resource}/{id}"))
    } else {
        None
    }
}

/// What a person calls a resource.
fn resource_label(kernel: &Kernel, resource: &str) -> String {
    let registry = kernel.registry();
    if let Ok(entity) = registry.entity(resource) {
        return entity.label.clone();
    }
    if let Ok(doc) = registry.doc_type(resource) {
        return doc.meta.label.clone();
    }
    resource.replace('_', " ")
}

/// What a person calls a command.
fn command_label(kernel: &Kernel, command: &str) -> String {
    kernel
        .registry()
        .command(command)
        .map(|c| c.meta.label.clone())
        .unwrap_or_else(|_| command.to_owned())
}

/// The records the command behind an event touched.
pub async fn subjects(kernel: &Kernel, event: &Event) -> Result<Vec<(String, Uuid)>> {
    Ok(sqlx::query_as(
        "SELECT s.resource, s.record_id FROM outbox_event e
         JOIN audit_subject s ON s.audit_id = e.audit_id
         WHERE e.id = $1 ORDER BY s.resource, s.record_id",
    )
    .bind(event.id)
    .fetch_all(kernel.pool())
    .await?)
}

/// Active people holding `role`, for `company` or for all companies.
pub async fn role_holders(
    conn: &mut PgConnection,
    role: Uuid,
    company: Option<Uuid>,
) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT ra.user_id FROM role_assignment ra
         JOIN app_user u ON u.id = ra.user_id AND u.active AND u.kind = 'person'
         WHERE ra.role_id = $1
           AND (ra.company_id IS NULL OR $2::uuid IS NULL OR ra.company_id = $2)
         ORDER BY ra.user_id",
    )
    .bind(role)
    .bind(company)
    .fetch_all(&mut *conn)
    .await?)
}

/// Active people who hold `permission` for `company`, through any role,
/// with administrators apart.
async fn permission_holders(
    kernel: &Kernel,
    permission: &str,
    company: Uuid,
) -> Result<(Vec<Uuid>, Vec<Uuid>)> {
    let people: Vec<Uuid> = sqlx::query_scalar(
        "SELECT u.id FROM app_user u
         WHERE u.active AND u.kind = 'person'
           AND (u.is_admin OR EXISTS (
                SELECT 1 FROM role_assignment ra WHERE ra.user_id = u.id
                  AND (ra.company_id IS NULL OR ra.company_id = $1)))
         ORDER BY u.id",
    )
    .bind(company)
    .fetch_all(kernel.pool())
    .await?;
    let (mut holders, mut admins) = (vec![], vec![]);
    for person in people {
        let Ok(actor) = load_actor(kernel.pool(), person, None).await else {
            continue;
        };
        if actor.is_full_admin() {
            admins.push(person);
        } else if actor.can(permission, company) {
            holders.push(person);
        }
    }
    Ok((holders, admins))
}

fn candidate(user_id: Uuid, priority: Priority, title: String) -> Candidate {
    Candidate {
        user_id,
        priority,
        kind: Kind::Event,
        title,
        body: String::new(),
        about: None,
        link: None,
        actions: vec![],
        probe: Probe::Nothing,
        render: Render::Fixed,
        generic: false,
    }
}

/// The people the module itself knows to tell about an event, before
/// subscriptions.
pub async fn built_in(kernel: &Kernel, event: &Event) -> Result<Vec<Candidate>> {
    let p = &event.payload;
    let mut found = vec![];
    match event.topic.as_str() {
        "approval.requested" => {
            let (Some(id), Some(company)) =
                (uuid(&p["approval_request_id"]), uuid(&p["company_id"]))
            else {
                return Ok(found);
            };
            let mut people = vec![];
            if let Some(role) = uuid(&p["approvers"]["role_id"]) {
                let mut conn = kernel.pool().acquire().await?;
                people.extend(role_holders(&mut conn, role, Some(company)).await?);
            }
            if let Some(permission) = p["approvers"]["permission"].as_str() {
                let (holders, admins) = permission_holders(kernel, permission, company).await?;
                people.extend(holders);
                if people.is_empty() {
                    people.extend(admins);
                }
            }
            let asked = [uuid(&p["requested_by"]), uuid(&p["acting_user_id"])];
            for person in people {
                if asked.contains(&Some(person)) {
                    continue;
                }
                let mut c = candidate(person, Priority::High, String::new());
                c.link = Some(format!("/c/{company}/approvals/{id}"));
                c.actions = vec![Action {
                    key: "approve".into(),
                    label: "Approve".into(),
                    command: "approval.approve".into(),
                    input: json!({ "id": id }),
                }];
                c.probe = Probe::Query {
                    command: "approval.get",
                    input: json!({ "id": id }),
                };
                c.render = Render::Approval { requested: true };
                found.push(c);
            }
        }
        "approval.approved" | "approval.rejected" => {
            let status = p["status"].as_str().unwrap_or_default();
            // An approval that still waits for more approvers is not news to
            // the person who asked.
            if status == "pending" {
                return Ok(found);
            }
            let (Some(id), Some(company), Some(asker)) = (
                uuid(&p["approval_request_id"]),
                uuid(&p["company_id"]),
                uuid(&p["requested_by"]),
            ) else {
                return Ok(found);
            };
            let mut c = candidate(asker, Priority::Normal, String::new());
            c.link = Some(format!("/c/{company}/approvals/{id}"));
            c.probe = Probe::Query {
                command: "approval.get",
                input: json!({ "id": id }),
            };
            c.render = Render::Approval { requested: false };
            found.push(c);
        }
        "task.create" | "task.reassign" => {
            let task = &p["output"];
            let (Some(id), company) = (uuid(&task["id"]), uuid(&task["company_id"])) else {
                return Ok(found);
            };
            if task["state"]
                .as_str()
                .is_some_and(|s| s != "open" && s != "claimed")
            {
                return Ok(found);
            }
            let priority = task["priority"]
                .as_str()
                .and_then(Priority::parse)
                .unwrap_or(Priority::Normal);
            let mut people = vec![];
            if let Some(assignee) = uuid(&task["assignee_id"]) {
                people.push(assignee);
            } else if let Some(role) = uuid(&task["assignee_role_id"]) {
                let mut conn = kernel.pool().acquire().await?;
                people.extend(role_holders(&mut conn, role, company).await?);
            }
            for person in people {
                let mut c = candidate(person, priority, String::new());
                c.link = company.map(|company| format!("/c/{company}/tasks/{id}"));
                if task["claimed_by"].is_null() {
                    c.actions = vec![Action {
                        key: "claim".into(),
                        label: "Claim".into(),
                        command: "task.claim".into(),
                        input: json!({ "id": id }),
                    }];
                }
                c.probe = Probe::Query {
                    command: "task.get",
                    input: json!({ "id": id }),
                };
                c.render = Render::Task { prefix: "New task" };
                found.push(c);
            }
        }
        "tasks.escalated" => {
            let e = &p["payload"];
            let (Some(id), Some(person)) = (uuid(&e["task_id"]), uuid(&e["notify_user_id"])) else {
                return Ok(found);
            };
            let mut c = candidate(person, Priority::High, String::new());
            c.link = uuid(&e["company_id"]).map(|company| format!("/c/{company}/tasks/{id}"));
            c.probe = Probe::Query {
                command: "task.get",
                input: json!({ "id": id }),
            };
            c.render = Render::Task {
                prefix: if e["level"] == "lead" {
                    "Nobody has taken a task"
                } else {
                    "Reminder"
                },
            };
            found.push(c);
        }
        "comments.mentioned" | "comments.replied" => {
            let e = &p["payload"];
            let (Some(comment), Some(person)) = (uuid(&e["comment_id"]), uuid(&e["user_id"]))
            else {
                return Ok(found);
            };
            let mut c = candidate(person, Priority::Normal, String::new());
            if let (Some(resource), Some(record)) = (e["resource"].as_str(), uuid(&e["record_id"]))
            {
                c.link = link_to(kernel, uuid(&e["company_id"]), resource, record);
            }
            c.probe = Probe::Query {
                command: "comment.get",
                input: json!({ "id": comment }),
            };
            c.render = Render::Comment {
                title: if event.topic == "comments.mentioned" {
                    "You were mentioned"
                } else {
                    "New reply"
                },
            };
            found.push(c);
        }
        topic if SECURITY_TOPICS.contains(&topic) => {
            let Some(person) = uuid(&p["input"]["user_id"]).or_else(|| uuid(&p["user_id"])) else {
                return Ok(found);
            };
            let mut c = candidate(
                person,
                Priority::High,
                format!(
                    "Your account: {}",
                    command_label(kernel, topic).to_lowercase()
                ),
            );
            c.kind = Kind::Security;
            c.body = format!(
                "At {} UTC. If this was not you or your administrator, tell them now.",
                event.created_at.format("%Y-%m-%d %H:%M")
            );
            found.push(c);
        }
        _ => {}
    }
    Ok(found)
}

#[derive(sqlx::FromRow)]
struct Subscription {
    topic: Option<String>,
    record_id: Option<Uuid>,
    user_id: Option<Uuid>,
    role_id: Option<Uuid>,
    followers: bool,
    priority: String,
}

/// Whether a subscription's topic covers `topic`: the same name, or a
/// prefix ending in `*`.
pub fn topic_matches(pattern: &str, topic: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => topic.starts_with(prefix),
        None => pattern == topic,
    }
}

/// The ids a command event's record links to: the `*_id` fields of its
/// output, its input and the record it sent.
fn linked_ids(payload: &Value) -> Vec<Uuid> {
    let mut ids = vec![];
    for part in [
        &payload["output"],
        &payload["input"],
        &payload["input"]["data"],
    ] {
        if let Some(fields) = part.as_object() {
            for (name, value) in fields {
                if name.ends_with("_id")
                    && let Some(id) = uuid(value)
                {
                    ids.push(id);
                }
            }
        }
    }
    ids
}

/// The people subscriptions name for an event.
pub async fn subscribed(
    kernel: &Kernel,
    event: &Event,
    company: Option<Uuid>,
    touched: &[(String, Uuid)],
) -> Result<Vec<Candidate>> {
    let records: Vec<Uuid> = touched.iter().map(|(_, id)| *id).collect();
    let linked = linked_ids(&event.payload);
    let rows: Vec<Subscription> = sqlx::query_as(
        "SELECT topic, record_id, user_id, role_id, followers, priority
         FROM notification_subscription
         WHERE (company_id IS NULL OR company_id = $1)
           AND (record_id IS NULL OR record_id = ANY($2)
                OR (include_linked AND record_id = ANY($3)))",
    )
    .bind(company)
    .bind(&records)
    .bind(&linked)
    .fetch_all(kernel.pool())
    .await?;
    let label = command_label(kernel, &event.topic);
    let mut conn = kernel.pool().acquire().await?;
    let mut found = vec![];
    for row in rows {
        if let Some(topic) = &row.topic
            && !topic_matches(topic, &event.topic)
        {
            continue;
        }
        let priority = Priority::parse(&row.priority).unwrap_or(Priority::Normal);
        let mut people = vec![];
        if let Some(user) = row.user_id {
            people.push(user);
        }
        if let Some(role) = row.role_id {
            people.extend(role_holders(&mut conn, role, company).await?);
        }
        if row.followers {
            // A follower: a person with a subscription of their own to one
            // of the records the event touched.
            let followers: Vec<Uuid> = sqlx::query_scalar(
                "SELECT DISTINCT user_id FROM notification_subscription
                 WHERE user_id IS NOT NULL AND record_id = ANY($1)",
            )
            .bind(&records)
            .fetch_all(&mut *conn)
            .await?;
            people.extend(followers);
        }
        // What it is about: the subscribed record if touched, else the first
        // record the event touched.
        let about = row
            .record_id
            .and_then(|r| touched.iter().find(|(_, id)| *id == r).cloned())
            .or_else(|| touched.first().cloned());
        for person in people {
            let mut c = candidate(person, priority, String::new());
            match &about {
                Some((resource, id)) => {
                    c.title = format!("{label}: {}", resource_label(kernel, resource));
                    c.about = Some((resource.clone(), *id));
                    c.link = link_to(kernel, company, resource, *id);
                    c.probe = Probe::Records(touched.to_vec());
                }
                None if row.record_id.is_some() => {
                    // A linked record the event did not name as touched:
                    // nothing to check it by, so nothing but the line.
                    c.title = label.clone();
                    c.probe = Probe::Records(vec![]);
                }
                None => {
                    // A topic with no record, such as a module's own event:
                    // only its name.
                    c.title = label.clone();
                    c.probe = Probe::Records(vec![]);
                }
            }
            c.generic = true;
            found.push(c);
        }
    }
    Ok(found)
}

/// Keep one candidate per person: the module's own over a subscription,
/// then the higher priority.
pub fn one_each(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let rank = |c: &Candidate| (!c.generic, c.priority);
    let mut by_person: BTreeMap<Uuid, Candidate> = BTreeMap::new();
    for c in candidates {
        let better = by_person
            .get(&c.user_id)
            .is_none_or(|kept| rank(&c) > rank(kept));
        if better {
            by_person.insert(c.user_id, c);
        }
    }
    by_person.into_values().collect()
}

/// Whether the actor has standing in the company: an administrator, or
/// someone holding a role there or for every company. A device acting for
/// a person needs both to.
pub fn has_standing(actor: &Actor, company: Uuid) -> bool {
    (actor.is_admin
        || actor
            .grants
            .iter()
            .any(|grant| grant.company_id.is_none_or(|c| c == company)))
        && actor
            .acting
            .as_deref()
            .is_none_or(|person| has_standing(person, company))
}

/// Whether the reader may read the record, by the same rule as live
/// updates. A record that does not exist is not readable.
pub async fn readable(kernel: &Kernel, reader: &Actor, resource: &str, id: Uuid) -> Result<bool> {
    let raw = Raw {
        id: Uuid::nil(),
        created_at: Utc::now(),
        topic: String::new(),
        subjects: vec![(resource.to_owned(), id)],
    };
    let seen = live::visible(kernel, reader, &Filter::default(), vec![raw]).await?;
    Ok(!seen.is_empty())
}

/// Run a published query as the reader: its output, or `None` when it is
/// refused or not installed.
pub(crate) async fn ask(
    kernel: &Kernel,
    reader: &Actor,
    command: &str,
    input: Value,
) -> Option<Value> {
    if !kernel.registry().has_command(command) {
        return None;
    }
    let options = Options {
        origin: Origin::Subscriber,
        ..Options::default()
    };
    execute_with(kernel, reader, command, input, options)
        .await
        .ok()
        .map(|outcome| outcome.output)
}

fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut clipped: String = text.chars().take(max - 1).collect();
        clipped.push('…');
        clipped
    }
}

/// What `reader` may be told of a candidate about an event of `company`:
/// its content, a generic line, or nothing. A reader with no standing in
/// the company is told nothing, unless it is about their own account.
pub async fn check(
    kernel: &Kernel,
    reader: &Actor,
    company: Option<Uuid>,
    c: &Candidate,
) -> Result<Option<Content>> {
    if c.kind != Kind::Security
        && let Some(company) = company
        && !has_standing(reader, company)
    {
        return Ok(None);
    }
    let generic = || {
        c.generic.then(|| Content {
            title: GENERIC.to_owned(),
            body: String::new(),
            about: None,
            link: None,
            actions: vec![],
        })
    };
    let mut content = Content {
        title: c.title.clone(),
        body: c.body.clone(),
        about: c.about.clone(),
        link: c.link.clone(),
        actions: c.actions.clone(),
    };
    match &c.probe {
        Probe::Nothing => Ok(Some(content)),
        Probe::Records(records) => {
            if records.is_empty() {
                return Ok(if c.about.is_none() && c.link.is_none() {
                    Some(content)
                } else {
                    generic()
                });
            }
            let raw = Raw {
                id: Uuid::nil(),
                created_at: Utc::now(),
                topic: String::new(),
                subjects: records.clone(),
            };
            let seen = live::visible(kernel, reader, &Filter::default(), vec![raw]).await?;
            let readable: Vec<(String, Uuid)> = seen
                .into_iter()
                .flat_map(|e| e.subjects)
                .map(|s| (s.resource, s.record_id))
                .collect();
            match &c.about {
                Some(about) if readable.contains(about) => Ok(Some(content)),
                // What it is about is hidden; another record it touched is
                // not enough to say which.
                _ => Ok(generic()),
            }
        }
        Probe::Query { command, input } => {
            let Some(output) = ask(kernel, reader, command, input.clone()).await else {
                return Ok(generic());
            };
            match &c.render {
                Render::Fixed => {}
                Render::Approval { requested } => {
                    let what =
                        command_label(kernel, output["command"].as_str().unwrap_or("approval.get"));
                    let status = output["status"].as_str().unwrap_or_default();
                    content.title = if *requested {
                        format!("Approval needed: {what}")
                    } else {
                        match status {
                            "rejected" => format!("Rejected: {what}"),
                            "executed" => format!("Approved and done: {what}"),
                            "failed" => format!("Approved, but it failed: {what}"),
                            "stale" => format!("Approved too late, it changed: {what}"),
                            other => format!("Approval {other}: {what}"),
                        }
                    };
                    content.body = clip(output["message"].as_str().unwrap_or_default(), 500);
                    if !requested && let Some(error) = output["error"].as_str() {
                        content.body = clip(error, 500);
                    }
                }
                Render::Task { prefix } => {
                    let title = output["title"].as_str().unwrap_or("a task");
                    content.title = format!("{prefix}: {}", clip(title, 160));
                    if let Some(due) = output["due_at"].as_str() {
                        content.body = format!("Due {due}");
                    }
                }
                Render::Comment { title } => {
                    content.title = (*title).to_owned();
                    let text = ["body", "text"]
                        .iter()
                        .find_map(|f| output[*f].as_str())
                        .unwrap_or_default();
                    content.body = clip(text, 280);
                    if let (Some(resource), Some(record)) =
                        (output["resource"].as_str(), uuid(&output["record_id"]))
                    {
                        content.about = Some((resource.to_owned(), record));
                    }
                }
            }
            Ok(Some(content))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_match_by_name_or_prefix() {
        assert!(topic_matches("approval.*", "approval.requested"));
        assert!(topic_matches("journal_entry.post", "journal_entry.post"));
        assert!(!topic_matches(
            "journal_entry.post",
            "journal_entry.reverse"
        ));
        assert!(topic_matches("*", "anything"));
    }

    #[test]
    fn linked_ids_come_from_the_record() {
        let a = Uuid::from_u128(1);
        let b = Uuid::from_u128(2);
        let ids = linked_ids(&json!({
            "input": { "data": { "order_id": a, "name": "x" } },
            "output": { "parent_id": b, "id": Uuid::from_u128(3) },
        }));
        assert!(ids.contains(&a) && ids.contains(&b));
        assert!(!ids.contains(&Uuid::from_u128(3)));
    }

    #[test]
    fn own_routes_win_over_subscriptions() {
        let person = Uuid::from_u128(7);
        let mut sub = candidate(person, Priority::Urgent, "sub".into());
        sub.generic = true;
        let own = candidate(person, Priority::Normal, "own".into());
        let kept = one_each(vec![sub.clone(), own.clone()]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].title, "own");
        let kept = one_each(vec![own, sub]);
        assert_eq!(kept[0].title, "own");
    }

    #[test]
    fn its_own_events_are_ignored() {
        assert!(ignored("notification.send"));
        assert!(ignored("subscription.create"));
        assert!(ignored("mail.send_notice"));
        assert!(!ignored("approval.requested"));
    }
}
