//! Who a user is as a client: a person, or a service principal (a program
//! that holds a user of its own, signs in only with tokens and belongs to a
//! person), and the client policy that limits what it may do beyond its
//! rights.
//!
//! A client policy is not a permission. Rights still come from roles; the
//! policy caps which commands may be run at all (`allowed_commands`), how
//! large a page of a list may be, and how long idempotency keys are kept.
//! Its rate, concurrency and address limits are kept here and applied by
//! the HTTP and MCP layers.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ipnet::IpNet;

use erpcraft_core::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A person, or a program acting on its own account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    #[default]
    Person,
    /// A service principal: signs in only with tokens, is never an
    /// administrator, and stops working when its owner is deactivated.
    Service,
}

impl PrincipalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PrincipalKind::Person => "person",
            PrincipalKind::Service => "service",
        }
    }

    /// As `app_user.kind` keeps it. Anything unknown is taken as a
    /// service, the kind with fewer ways in.
    pub fn parse(kind: &str) -> PrincipalKind {
        match kind {
            "person" => PrincipalKind::Person,
            _ => PrincipalKind::Service,
        }
    }
}

/// What kind of user acts, and for a service principal its code and its
/// owner.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Principal {
    pub kind: PrincipalKind,
    /// The service principal's code, such as `shop.orders`. `None` for a
    /// person.
    pub code: Option<String>,
    /// The person the service principal belongs to. `None` for a person.
    pub owner_id: Option<Uuid>,
}

impl Principal {
    pub fn is_service(&self) -> bool {
        self.kind == PrincipalKind::Service
    }
}

/// The client policy of a user, as the table `client_policy` keeps it.
/// `None` in a field: no limit of that kind.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClientPolicy {
    /// The commands the client may run at all: names such as
    /// `sales_order.create`, or patterns where `*` stands for one part of
    /// a name (`*.create`) or, last, for the rest (`item.*`, `*`).
    /// `meta.describe` is always allowed.
    pub allowed_commands: Option<Vec<String>>,
    /// The external systems the client may bind record keys in. `None`:
    /// none.
    pub key_systems: Option<Vec<String>>,
    /// Requests a minute, on average.
    pub requests_per_minute: Option<i32>,
    /// Requests that may come at once above the average.
    pub burst: Option<i32>,
    /// Requests that may be in flight at once.
    pub max_concurrent: Option<i32>,
    /// The networks the client may call from, such as `10.0.0.0/8`.
    /// `None`: any address.
    pub allowed_cidrs: Option<Vec<String>>,
    /// The most records one page of a list returns, at most 500.
    pub max_page_size: Option<i32>,
    /// How long the client's idempotency keys are kept, in hours.
    pub idempotency_hours: Option<i32>,
    /// The client changes nothing unless it names the person it acts for
    /// (see [`crate::acting`]): for a device shared by several people.
    #[serde(default)]
    pub require_acting_person: Option<bool>,
}

/// The command that is always allowed: a client must be able to learn
/// what it may do.
const ALWAYS_ALLOWED: &str = "meta.describe";

/// Does `pattern` name `command`? `*` stands for one dot-separated part of
/// the name, or, as the last part of the pattern, for one or more parts.
pub fn command_matches(pattern: &str, command: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('.').collect();
    let name: Vec<&str> = command.split('.').collect();
    for (index, part) in pattern.iter().enumerate() {
        let last = index + 1 == pattern.len();
        match name.get(index) {
            None => return false,
            Some(_) if *part == "*" && last => return true,
            Some(segment) if *part == "*" || part == segment => {}
            Some(_) => return false,
        }
    }
    pattern.len() == name.len()
}

/// Check the command patterns of a client policy as they are saved.
pub fn check_command_pattern(pattern: &str) -> std::result::Result<(), String> {
    let valid = pattern.len() <= 200
        && pattern.split('.').all(|part| {
            part == "*"
                || (!part.is_empty()
                    && part
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
        });
    if valid {
        Ok(())
    } else {
        Err(format!(
            "'{pattern}' is not a command name or pattern such as sales_order.create, item.* or \
             *.create"
        ))
    }
}

impl ClientPolicy {
    /// May a client under this policy run `command`?
    pub fn allows_command(&self, command: &str) -> bool {
        command == ALWAYS_ALLOWED
            || self
                .allowed_commands
                .as_ref()
                .is_none_or(|patterns| patterns.iter().any(|p| command_matches(p, command)))
    }

    /// Is `self` at most as wide as `other` in every limit it sets? A
    /// person who is not an administrator may only narrow a policy, never
    /// widen it. Returns what would widen it.
    pub fn narrows(&self, other: &ClientPolicy) -> std::result::Result<(), String> {
        fn listed(
            field: &str,
            new: &Option<Vec<String>>,
            old: &Option<Vec<String>>,
            covered: impl Fn(&str, &str) -> bool,
        ) -> std::result::Result<(), String> {
            match (new, old) {
                (_, None) => Ok(()),
                (None, Some(_)) => Err(format!("{field} would no longer be limited")),
                (Some(new), Some(old)) => {
                    match new.iter().find(|n| !old.iter().any(|o| covered(n, o))) {
                        Some(wider) => Err(format!("{field} would add '{wider}'")),
                        None => Ok(()),
                    }
                }
            }
        }
        fn limit(
            field: &str,
            new: Option<i32>,
            old: Option<i32>,
        ) -> std::result::Result<(), String> {
            match (new, old) {
                (_, None) => Ok(()),
                (None, Some(_)) => Err(format!("{field} would no longer be limited")),
                (Some(new), Some(old)) if new > old => {
                    Err(format!("{field} would rise from {old} to {new}"))
                }
                _ => Ok(()),
            }
        }
        // A pattern is covered by an old one when the old one names every
        // command the new one could: the new pattern read as a name.
        listed(
            "allowed_commands",
            &self.allowed_commands,
            &other.allowed_commands,
            |new, old| command_matches(old, new),
        )?;
        // For key systems none means none, not any: a new list may only
        // name systems the old one did.
        let old_systems = other.key_systems.as_deref().unwrap_or_default();
        if let Some(wider) = self
            .key_systems
            .iter()
            .flatten()
            .find(|system| !old_systems.contains(system))
        {
            return Err(format!("key_systems would add '{wider}'"));
        }
        listed(
            "allowed_cidrs",
            &self.allowed_cidrs,
            &other.allowed_cidrs,
            |n, o| n == o,
        )?;
        limit(
            "requests_per_minute",
            self.requests_per_minute,
            other.requests_per_minute,
        )?;
        limit("burst", self.burst, other.burst)?;
        limit("max_concurrent", self.max_concurrent, other.max_concurrent)?;
        limit("max_page_size", self.max_page_size, other.max_page_size)?;
        if other.require_acting_person == Some(true) && self.require_acting_person != Some(true) {
            return Err("require_acting_person would no longer be required".into());
        }
        Ok(())
    }
}

/// Refuse a command the client policy does not allow.
pub(crate) fn require_command(policy: Option<&Arc<ClientPolicy>>, command: &str) -> Result<()> {
    match policy {
        Some(policy) if !policy.allows_command(command) => Err(Error::forbidden(format!(
            "this client may not run {command}: its client policy does not allow it"
        ))),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------- the gate

/// How long a user's limiter is kept after its last request.
const IDLE: Duration = Duration::from_secs(600);
/// How often refusals for an address are recorded, per user.
const NOTE_EVERY: Duration = Duration::from_secs(60);
/// Admissions between sweeps of idle limiters.
const SWEEP_EVERY: u64 = 256;

/// Why a request was refused before it ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Too many requests: the rate or the number in flight. Try again
    /// after this many seconds.
    TooMany { retry_after: u64, reason: String },
    /// Not from a network the client may call from, or from an address
    /// that is not known. `note`: record it, the first time in a minute.
    Address { note: bool },
}

impl Refusal {
    pub fn message(&self) -> String {
        match self {
            Refusal::TooMany { reason, .. } => reason.clone(),
            Refusal::Address { .. } => {
                "this client may not call from this address: its client policy names the \
                 networks it may call from"
                    .into()
            }
        }
    }
}

/// Holds a place among a user's requests in flight, until dropped: the
/// device's and, when it acts for a person, the person's.
#[derive(Debug, Default)]
pub struct Permit {
    in_flight: Vec<Arc<AtomicU32>>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        for count in self.in_flight.drain(..) {
            count.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// A token bucket: `capacity` requests at once, refilled at `rate` a
/// second.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    /// Take `cost` tokens, or say in how many seconds there are enough.
    /// A cost above the capacity is taken from a full bucket, leaving a
    /// debt that refills before the next request, so a large batch is
    /// possible but never more often than its cost allows.
    fn take(&mut self, now: Instant, rate: f64, capacity: f64, cost: f64) -> Result<(), u64> {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * rate).min(capacity);
        self.at = now;
        let needed = cost.min(capacity);
        if self.tokens + 1e-9 >= needed {
            self.tokens -= cost;
            Ok(())
        } else {
            Err((((needed - self.tokens) / rate).ceil() as u64).max(1))
        }
    }
}

/// The limits of one user, as last seen, and where it stands.
struct Slot {
    limits: (Option<i32>, Option<i32>),
    bucket: Option<Bucket>,
    in_flight: Arc<AtomicU32>,
    used: Instant,
}

/// Rate, concurrency and address limits of client policies, per server
/// process. A user's limiter is made at its first request and dropped
/// when it has been idle for ten minutes. Users without a client policy
/// that limits them are never held here.
#[derive(Default)]
pub struct Gate {
    /// Proxies whose `X-Forwarded-For` is believed.
    trusted: Vec<IpNet>,
    slots: Mutex<HashMap<Uuid, Slot>>,
    /// When a refusal for an address was last recorded, per user.
    noted: Mutex<HashMap<Uuid, Instant>>,
    admitted: AtomicU64,
}

impl Gate {
    pub fn new(trusted: Vec<IpNet>) -> Gate {
        Gate {
            trusted,
            ..Gate::default()
        }
    }

    /// The address a request came from: the peer, or, when the peer is a
    /// trusted proxy, the right-most address of `X-Forwarded-For` that is
    /// not one, so a client cannot name its own address by sending the
    /// header. `None` when the peer is unknown or the header unreadable.
    pub fn client_address(
        &self,
        peer: Option<IpAddr>,
        forwarded_for: Option<&str>,
    ) -> Option<IpAddr> {
        let peer = canonical(peer?);
        if !self.is_trusted(peer) {
            return Some(peer);
        }
        let Some(header) = forwarded_for else {
            return Some(peer);
        };
        // From the right, the hops the trusted proxies added, up to the
        // first that is not one: that is the client. What lies to its left
        // the client wrote itself, and is not read, unreadable or not.
        let mut last = peer;
        for hop in header.rsplit(',') {
            let hop = canonical(hop.trim().parse::<IpAddr>().ok()?);
            if !self.is_trusted(hop) {
                return Some(hop);
            }
            last = hop;
        }
        // Every hop a trusted proxy: the left-most is the client.
        Some(last)
    }

    fn is_trusted(&self, address: IpAddr) -> bool {
        self.trusted.iter().any(|net| net.contains(&address))
    }

    /// Let a request of `actor` from `address` in, at the cost of `cost`
    /// requests against its rate. Hold the permit while the request runs.
    /// A device acting for a person is let in only if both are, each under
    /// their own policy: its addresses, and the request counted against
    /// each one's rate and requests in flight.
    pub fn admit(
        &self,
        actor: &super::Actor,
        address: Option<IpAddr>,
        cost: u32,
    ) -> std::result::Result<Permit, Refusal> {
        // Addresses first, for both: a refused address charges no one.
        self.address_allowed(actor, address)?;
        if let Some(person) = &actor.acting {
            self.address_allowed(person, address)?;
        }
        let mut permit = self.admit_alone(actor, cost)?;
        if let Some(person) = &actor.acting {
            // Dropped on a refusal, the device's place is given back.
            let mut theirs = self.admit_alone(person, cost)?;
            permit.in_flight.append(&mut theirs.in_flight);
        }
        Ok(permit)
    }

    fn address_allowed(
        &self,
        actor: &super::Actor,
        address: Option<IpAddr>,
    ) -> std::result::Result<(), Refusal> {
        let Some(policy) = actor.client.as_deref() else {
            return Ok(());
        };
        if let Some(cidrs) = &policy.allowed_cidrs {
            let allowed = address.is_some_and(|address| {
                cidrs.iter().any(|cidr| {
                    cidr.parse::<IpNet>()
                        .is_ok_and(|net| net.contains(&canonical(address)))
                })
            });
            if !allowed {
                return Err(Refusal::Address {
                    note: self.note(actor.user_id),
                });
            }
        }
        Ok(())
    }

    /// The rate and the requests in flight of `actor` alone.
    fn admit_alone(&self, actor: &super::Actor, cost: u32) -> std::result::Result<Permit, Refusal> {
        let Some(policy) = actor.client.as_deref() else {
            return Ok(Permit::default());
        };
        let rate = policy.requests_per_minute;
        let concurrent = policy.max_concurrent;
        if rate.is_none() && concurrent.is_none() {
            return Ok(Permit::default());
        }
        let now = Instant::now();
        let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        if self
            .admitted
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(SWEEP_EVERY)
        {
            slots.retain(|_, slot| {
                now.saturating_duration_since(slot.used) < IDLE
                    || slot.in_flight.load(Ordering::Acquire) > 0
            });
        }
        let limits = (rate, policy.burst);
        let slot = slots.entry(actor.user_id).or_insert_with(|| Slot {
            limits,
            bucket: None,
            in_flight: Arc::default(),
            used: now,
        });
        if slot.limits != limits {
            // The policy changed: start from a full bucket under it.
            slot.limits = limits;
            slot.bucket = None;
        }
        slot.used = now;
        if let Some(max) = concurrent
            && slot.in_flight.load(Ordering::Acquire) >= max.max(1) as u32
        {
            return Err(Refusal::TooMany {
                retry_after: 1,
                reason: format!(
                    "this client may have {max} requests in flight at once; \
                     wait for one to finish"
                ),
            });
        }
        if let Some(per_minute) = rate {
            let per_minute = f64::from(per_minute.max(1));
            let capacity = f64::from(policy.burst.unwrap_or(per_minute as i32).max(1));
            let bucket = slot.bucket.get_or_insert(Bucket {
                tokens: capacity,
                at: now,
            });
            if let Err(retry_after) =
                bucket.take(now, per_minute / 60.0, capacity, f64::from(cost.max(1)))
            {
                return Err(Refusal::TooMany {
                    retry_after,
                    reason: format!(
                        "this client may make {per_minute} requests a minute; \
                         try again in {retry_after} seconds"
                    ),
                });
            }
        }
        slot.in_flight.fetch_add(1, Ordering::AcqRel);
        Ok(Permit {
            in_flight: vec![slot.in_flight.clone()],
        })
    }

    /// Whether to record a refusal for `user` now: once a minute at most.
    fn note(&self, user: Uuid) -> bool {
        let now = Instant::now();
        let mut noted = self.noted.lock().unwrap_or_else(|p| p.into_inner());
        noted.retain(|_, at| now.saturating_duration_since(*at) < NOTE_EVERY);
        match noted.get(&user) {
            Some(_) => false,
            None => {
                noted.insert(user, now);
                true
            }
        }
    }
}

/// An IPv4 address mapped into IPv6 as the IPv4 address, so that
/// `10.0.0.0/8` holds `::ffff:10.1.2.3`.
fn canonical(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    }
}

/// The proxies `ERPCRAFT_TRUSTED_PROXIES` names, comma-separated networks
/// such as `10.0.0.0/8,127.0.0.1/32`. A single address is a network of
/// one.
pub fn parse_trusted_proxies(text: &str) -> Result<Vec<IpNet>> {
    text.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| {
            part.parse::<IpNet>()
                .or_else(|_| part.parse::<IpAddr>().map(IpNet::from))
                .map_err(|_| {
                    Error::internal(format!(
                        "{TRUSTED_PROXIES} holds {part}, which is not a network such as 10.0.0.0/8"
                    ))
                })
        })
        .collect()
}

/// The environment variable that names the trusted proxies.
pub const TRUSTED_PROXIES: &str = "ERPCRAFT_TRUSTED_PROXIES";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_patterns() {
        assert!(command_matches("*", "sales_order.create"));
        assert!(command_matches("*", "meta.describe"));
        assert!(command_matches("sales_order.create", "sales_order.create"));
        assert!(!command_matches("sales_order.create", "sales_order.post"));
        assert!(command_matches("item.*", "item.create"));
        assert!(command_matches("item.*", "item.price.update"));
        assert!(!command_matches("item.*", "item"));
        assert!(!command_matches("item.*", "items.create"));
        assert!(command_matches("*.create", "item.create"));
        assert!(!command_matches("*.create", "item.price.create"));
        assert!(!command_matches("*.create", "item.post"));
        assert!(!command_matches("sales_order", "sales_order.create"));
    }

    #[test]
    fn patterns_are_checked_when_saved() {
        assert!(check_command_pattern("sales_order.create").is_ok());
        assert!(check_command_pattern("*.create").is_ok());
        assert!(check_command_pattern("*").is_ok());
        assert!(check_command_pattern("").is_err());
        assert!(check_command_pattern("item..create").is_err());
        assert!(check_command_pattern("item.cre*").is_err());
        assert!(check_command_pattern("Item.create").is_err());
    }

    #[test]
    fn meta_describe_is_always_allowed() {
        let policy = ClientPolicy {
            allowed_commands: Some(vec![]),
            ..Default::default()
        };
        assert!(policy.allows_command("meta.describe"));
        assert!(!policy.allows_command("item.create"));
        assert!(ClientPolicy::default().allows_command("item.create"));
    }

    #[test]
    fn a_policy_is_narrowed_never_widened() {
        let old = ClientPolicy {
            allowed_commands: Some(vec!["item.*".into(), "*.create".into()]),
            requests_per_minute: Some(60),
            ..Default::default()
        };
        let narrower = ClientPolicy {
            allowed_commands: Some(vec!["item.create".into(), "order.create".into()]),
            requests_per_minute: Some(30),
            max_page_size: Some(100),
            ..Default::default()
        };
        assert_eq!(narrower.narrows(&old), Ok(()));
        let wider = ClientPolicy {
            allowed_commands: Some(vec!["order.post".into()]),
            requests_per_minute: Some(60),
            ..Default::default()
        };
        assert!(wider.narrows(&old).unwrap_err().contains("order.post"));
        let unlimited = ClientPolicy {
            allowed_commands: Some(vec!["item.create".into()]),
            ..Default::default()
        };
        assert!(
            unlimited
                .narrows(&old)
                .unwrap_err()
                .contains("requests_per_minute")
        );
        // Anything narrows no policy at all.
        assert_eq!(wider.narrows(&ClientPolicy::default()), Ok(()));
    }

    fn person() -> super::super::Actor {
        super::super::Actor {
            user_id: Uuid::new_v4(),
            email: "client@example.com".into(),
            name: "Client".into(),
            is_admin: false,
            attributes: serde_json::Value::Null,
            grants: vec![],
            scopes: None,
            credential: None,
            principal: Principal::default(),
            client: None,
            acting: None,
            token: None,
        }
    }

    fn limited(policy: ClientPolicy) -> super::super::Actor {
        let mut actor = person();
        actor.client = Some(Arc::new(policy));
        actor
    }

    #[test]
    fn key_systems_are_narrowed_as_a_list_where_none_is_none() {
        let with = |systems: Option<Vec<&str>>| ClientPolicy {
            key_systems: systems.map(|s| s.into_iter().map(String::from).collect()),
            ..ClientPolicy::default()
        };
        // From none, nothing may be added.
        assert!(with(Some(vec!["shop"])).narrows(&with(None)).is_err());
        assert!(with(None).narrows(&with(Some(vec!["shop"]))).is_ok());
        assert!(
            with(Some(vec![]))
                .narrows(&with(Some(vec!["shop"])))
                .is_ok()
        );
        assert!(
            with(Some(vec!["shop", "crm"]))
                .narrows(&with(Some(vec!["shop"])))
                .is_err()
        );
        assert!(
            with(Some(vec!["shop"]))
                .narrows(&with(Some(vec!["shop", "crm"])))
                .is_ok()
        );
    }

    #[test]
    fn buckets_refill_at_their_rate() {
        let start = Instant::now();
        let mut bucket = Bucket {
            tokens: 2.0,
            at: start,
        };
        // One a second, two at once.
        assert!(bucket.take(start, 1.0, 2.0, 1.0).is_ok());
        assert!(bucket.take(start, 1.0, 2.0, 1.0).is_ok());
        assert_eq!(bucket.take(start, 1.0, 2.0, 1.0), Err(1));
        let later = start + Duration::from_millis(1500);
        assert!(bucket.take(later, 1.0, 2.0, 1.0).is_ok());
        // A cost above the capacity waits for a full bucket and leaves a
        // debt.
        let full = later + Duration::from_secs(10);
        assert!(bucket.take(full, 1.0, 2.0, 5.0).is_ok());
        assert_eq!(bucket.take(full, 1.0, 2.0, 1.0), Err(4));
    }

    #[test]
    fn rate_and_concurrency_are_held_per_user() {
        let gate = Gate::default();
        let actor = limited(ClientPolicy {
            requests_per_minute: Some(60),
            burst: Some(2),
            max_concurrent: Some(1),
            ..ClientPolicy::default()
        });
        let first = gate.admit(&actor, None, 1).unwrap();
        assert!(matches!(
            gate.admit(&actor, None, 1),
            Err(Refusal::TooMany { .. })
        ));
        drop(first);
        let _second = gate.admit(&actor, None, 1).unwrap();
        drop(_second);
        match gate.admit(&actor, None, 1) {
            Err(Refusal::TooMany { retry_after, .. }) => assert_eq!(retry_after, 1),
            other => panic!("{other:?}"),
        }
        // Without a policy, nothing is held.
        let person = person();
        for _ in 0..100 {
            gate.admit(&person, None, 1).unwrap();
        }
    }

    #[test]
    fn a_device_and_the_person_at_it_are_each_held_to_their_policy() {
        let gate = Gate::default();
        let mut device = limited(ClientPolicy {
            requests_per_minute: Some(600),
            max_concurrent: Some(10),
            ..ClientPolicy::default()
        });
        device.user_id = Uuid::from_u128(1);
        let mut person = limited(ClientPolicy {
            max_concurrent: Some(1),
            allowed_cidrs: Some(vec!["10.0.0.0/8".into()]),
            ..ClientPolicy::default()
        });
        person.user_id = Uuid::from_u128(2);
        device.acting = Some(Box::new(person));
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        // The person's networks hold at the device.
        assert!(matches!(
            gate.admit(&device, ip("192.0.2.1"), 1),
            Err(Refusal::Address { .. })
        ));
        // And their requests in flight: one at a time, though the device
        // may have ten.
        let first = gate.admit(&device, ip("10.1.2.3"), 1).unwrap();
        assert!(matches!(
            gate.admit(&device, ip("10.1.2.3"), 1),
            Err(Refusal::TooMany { .. })
        ));
        drop(first);
        let both = gate.admit(&device, ip("10.1.2.3"), 1).unwrap();
        assert_eq!(both.in_flight.len(), 2, "both are counted");
        drop(both);
        // A refusal for the person gives the device's place back.
        let slots = gate.slots.lock().unwrap();
        assert_eq!(
            slots[&Uuid::from_u128(1)].in_flight.load(Ordering::Acquire),
            0
        );
    }

    #[test]
    fn addresses_are_matched_and_unknown_ones_refused() {
        let gate = Gate::default();
        let actor = limited(ClientPolicy {
            allowed_cidrs: Some(vec!["10.0.0.0/8".into(), "2001:db8::/32".into()]),
            ..ClientPolicy::default()
        });
        let ip = |s: &str| Some(s.parse::<IpAddr>().unwrap());
        assert!(gate.admit(&actor, ip("10.1.2.3"), 1).is_ok());
        assert!(gate.admit(&actor, ip("::ffff:10.1.2.3"), 1).is_ok());
        assert!(gate.admit(&actor, ip("2001:db8::1"), 1).is_ok());
        assert_eq!(
            gate.admit(&actor, ip("192.0.2.1"), 1).unwrap_err(),
            Refusal::Address { note: true }
        );
        // Noted once a minute.
        assert_eq!(
            gate.admit(&actor, None, 1).unwrap_err(),
            Refusal::Address { note: false }
        );
    }

    #[test]
    fn forwarded_for_is_believed_only_from_trusted_proxies() {
        let gate = Gate::new(parse_trusted_proxies("127.0.0.1, 10.0.0.0/8").unwrap());
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        // Not a proxy: its own address, whatever it says.
        assert_eq!(
            gate.client_address(Some(ip("192.0.2.9")), Some("10.1.1.1")),
            Some(ip("192.0.2.9"))
        );
        // A proxy: the right-most hop that is not one.
        assert_eq!(
            gate.client_address(
                Some(ip("127.0.0.1")),
                Some("203.0.113.5, 198.51.100.7, 10.2.2.2")
            ),
            Some(ip("198.51.100.7"))
        );
        assert_eq!(
            gate.client_address(Some(ip("127.0.0.1")), None),
            Some(ip("127.0.0.1"))
        );
        assert_eq!(
            gate.client_address(Some(ip("127.0.0.1")), Some("junk")),
            None
        );
        // What the client wrote left of the first untrusted hop is not read.
        assert_eq!(
            gate.client_address(Some(ip("127.0.0.1")), Some("junk, 203.0.113.5, 10.2.2.2")),
            Some(ip("203.0.113.5"))
        );
        assert_eq!(
            gate.client_address(Some(ip("127.0.0.1")), Some("10.1.1.1, 10.2.2.2")),
            Some(ip("10.1.1.1"))
        );
        assert_eq!(gate.client_address(None, Some("203.0.113.5")), None);
        assert!(parse_trusted_proxies("nonsense").is_err());
    }
}
