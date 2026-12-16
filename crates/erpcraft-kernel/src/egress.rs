//! Egress: where the server may send a request whose address a user
//! names, such as a webhook's URL or a person's chat webhook.
//!
//! Every module that sends to such an address asks the same [`Policy`]:
//!
//! - **Public addresses only**, by default: an address that is not on the
//!   public internet ([`erpcraft_core::net::is_public`]) is refused, so that
//!   whoever may name an address cannot make the server reach its own
//!   loopback, the private network or a cloud's metadata service.
//! - **An allowlist**, when the installation keeps one: then only the hosts
//!   and address ranges on it are reached. It is the union of two lists:
//!   the operator's, in the environment variable [`ALLOW_ENV`], read when
//!   the server starts; and the one kept in the database, changed with
//!   `egress.allow` and `egress.remove` by holders of [`MANAGE`].
//! - **Private ranges stay closed** unless explicitly opened: only a range
//!   in the operator's list ([`ALLOW_ENV`]) opens a private address, or a
//!   module's own switch for development. A range added in the database
//!   counts for public addresses only: a person with an account, however
//!   trusted, does not open the inside of the network.
//!
//! A host entry is matched against the name in the URL, and every address
//! the name leads to must then be public (or in an opened private range).
//! The check belongs in the HTTP client's name lookup, so that a name
//! cannot pass with one address and be reached at another.

use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use erpcraft_core::{Error, Result};
use ipnet::IpNet;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::Kernel;
use crate::command::{Command, CommandSpec, Ctx, DynCommand, command};

/// The operator's allowlist: hosts, `*.` wildcards and CIDR ranges,
/// separated by commas or spaces. Read when the server starts.
pub const ALLOW_ENV: &str = "ERPCRAFT_EGRESS_ALLOW";

/// The permission to see and change the allowlist kept in the database.
/// Checked for all companies.
pub const MANAGE: &str = "egress:manage";

/// One entry of an allowlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    /// A host name, exactly.
    Host(String),
    /// Any subdomain of this name (not the name itself): `*.example.com`.
    Suffix(String),
    /// An address range.
    Net(IpNet),
}

impl Entry {
    /// Read an entry as a person writes it. A single address is a range of
    /// one.
    pub fn parse(text: &str) -> std::result::Result<Entry, String> {
        let text = text.trim().to_ascii_lowercase();
        if text.is_empty() {
            return Err("an entry is a host name, *.domain or an address range".into());
        }
        if let Ok(net) = text.parse::<IpNet>() {
            return Ok(Entry::Net(net.trunc()));
        }
        if let Ok(ip) = text.parse::<IpAddr>() {
            return Ok(Entry::Net(IpNet::from(ip)));
        }
        let (suffix, name) = match text.strip_prefix("*.") {
            Some(name) => (true, name),
            None => (false, text.as_str()),
        };
        let valid = !name.is_empty()
            && name.len() <= 253
            && name.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            });
        if !valid {
            return Err(format!(
                "'{text}' is not a host name, *.domain or an address range such as 203.0.113.0/24"
            ));
        }
        Ok(if suffix {
            Entry::Suffix(name.to_owned())
        } else {
            Entry::Host(name.to_owned())
        })
    }

    /// The entry as stored and shown.
    pub fn text(&self) -> String {
        match self {
            Entry::Host(name) => name.clone(),
            Entry::Suffix(name) => format!("*.{name}"),
            Entry::Net(net) => net.to_string(),
        }
    }

    fn names(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        match self {
            Entry::Host(name) => host == *name,
            Entry::Suffix(name) => host
                .strip_suffix(name.as_str())
                .is_some_and(|rest| rest.ends_with('.') && rest.len() > 1),
            Entry::Net(_) => false,
        }
    }

    fn holds(&self, ip: IpAddr) -> bool {
        match self {
            Entry::Net(net) => net.contains(&ip),
            _ => false,
        }
    }
}

/// Read a list of entries separated by commas or white space. An entry
/// that cannot be read is an error that names it.
pub fn parse_list(text: &str) -> Result<Vec<Entry>> {
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| Entry::parse(part).map_err(Error::validation))
        .collect()
}

/// The operator's allowlist, from [`ALLOW_ENV`]. An entry that cannot be
/// read is left out and logged: a typo does not open anything.
pub fn env_list() -> Vec<Entry> {
    let Ok(text) = std::env::var(ALLOW_ENV) else {
        return vec![];
    };
    text.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .filter_map(|part| match Entry::parse(part) {
            Ok(entry) => Some(entry),
            Err(error) => {
                tracing::error!(entry = part, %error, "an entry of {ALLOW_ENV} is ignored");
                None
            }
        })
        .collect()
}

/// Where requests may go, as one module sees it now.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    /// The module's own switch for development: every private address is
    /// open.
    pub allow_private: bool,
    /// The operator's list.
    pub operator: Vec<Entry>,
    /// The list kept in the database.
    pub stored: Vec<Entry>,
}

impl Policy {
    /// The policy with the database's list as it is now. `operator` is the
    /// list read from the environment when the module started.
    pub async fn load(kernel: &Kernel, operator: &[Entry], allow_private: bool) -> Result<Policy> {
        let rows: Vec<String> = sqlx::query_scalar("SELECT entry FROM egress_allow ORDER BY entry")
            .fetch_all(kernel.pool())
            .await?;
        Ok(Policy {
            allow_private,
            operator: operator.to_vec(),
            stored: rows
                .iter()
                .filter_map(|row| Entry::parse(row).ok())
                .collect(),
        })
    }

    /// Whether any list is kept: then only what is on it is reached.
    pub fn restricts(&self) -> bool {
        !self.operator.is_empty() || !self.stored.is_empty()
    }

    fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.operator.iter().chain(&self.stored)
    }

    /// Whether `ip` may be connected to, reached by the name `host` (`None`
    /// for an address written in the URL).
    pub fn permits(&self, host: Option<&str>, ip: IpAddr) -> bool {
        if !erpcraft_core::net::is_public(ip) {
            // Inside: only the operator, or the module's switch, opens it.
            return self.allow_private || self.operator.iter().any(|e| e.holds(ip));
        }
        if !self.restricts() {
            return true;
        }
        self.entries()
            .any(|e| e.holds(ip) || host.is_some_and(|host| e.names(host)))
    }
}

// ---------------------------------------------------------------- commands

pub(crate) fn commands() -> Vec<Arc<dyn DynCommand>> {
    vec![command(Allow), command(Remove), command(List)]
}

#[derive(Debug, Serialize, JsonSchema, sqlx::FromRow)]
pub struct StoredEntry {
    pub entry: String,
    pub note: Option<String>,
    pub created_by: Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AllowInput {
    /// A host name (`hooks.example.com`), its subdomains
    /// (`*.example.com`), or an address range (`203.0.113.0/24`). A range
    /// added here counts for public addresses only.
    entry: String,
    /// Why it is allowed.
    note: Option<String>,
}

struct Allow;

#[async_trait]
impl Command for Allow {
    type Input = AllowInput;
    type Output = StoredEntry;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "egress.allow",
            "Add a host, *.domain or address range to the installation's egress allowlist. \
             Once the list (this one with the operator's ERPCRAFT_EGRESS_ALLOW) has an entry, \
             webhooks and notification channels reach only what is on it. A private range \
             added here stays closed: only the operator's list opens one. Takes egress:manage \
             for all companies.",
        )
        .permission(MANAGE)
        .label("Allow destination")
        .resource("egress")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: AllowInput) -> Result<StoredEntry> {
        ctx.actor.require_global(MANAGE)?;
        let entry = Entry::parse(&input.entry).map_err(|e| Error::field("entry", e))?;
        let note = input
            .note
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.is_empty());
        let inserted = sqlx::query(
            "INSERT INTO egress_allow (entry, note, created_by) VALUES ($1, $2, $3)
             ON CONFLICT (entry) DO NOTHING",
        )
        .bind(entry.text())
        .bind(&note)
        .bind(ctx.actor.user_id)
        .execute(&mut *ctx.conn)
        .await?
        .rows_affected();
        if inserted == 0 {
            ctx.no_change();
        }
        Ok(sqlx::query_as(
            "SELECT entry, note, created_by, created_at FROM egress_allow WHERE entry = $1",
        )
        .bind(entry.text())
        .fetch_one(&mut *ctx.conn)
        .await?)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RemoveInput {
    /// The entry, as `egress.list` shows it.
    entry: String,
}

#[derive(Serialize, JsonSchema)]
struct Removed {
    entry: String,
}

struct Remove;

#[async_trait]
impl Command for Remove {
    type Input = RemoveInput;
    type Output = Removed;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "egress.remove",
            "Take an entry off the installation's egress allowlist. When the last one goes \
             (and the operator keeps none), any public address may be reached again. Takes \
             egress:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Remove destination")
        .resource("egress")
        .target(false)
        .destructive()
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: RemoveInput) -> Result<Removed> {
        ctx.actor.require_global(MANAGE)?;
        let text = Entry::parse(&input.entry)
            .map(|e| e.text())
            .unwrap_or_else(|_| input.entry.trim().to_ascii_lowercase());
        let deleted = sqlx::query("DELETE FROM egress_allow WHERE entry = $1")
            .bind(&text)
            .execute(&mut *ctx.conn)
            .await?
            .rows_affected();
        if deleted == 0 {
            return Err(Error::not_found("egress entry"));
        }
        Ok(Removed { entry: text })
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListInput {}

#[derive(Serialize, JsonSchema)]
struct Listed {
    /// The operator's entries: ERPCRAFT_EGRESS_ALLOW in this server's
    /// environment. Modules read it when the server starts, so a change
    /// takes a restart.
    operator: Vec<String>,
    /// The entries kept in the database.
    entries: Vec<StoredEntry>,
    /// Whether only listed destinations are reached.
    restricted: bool,
}

struct List;

#[async_trait]
impl Command for List {
    type Input = ListInput;
    type Output = Listed;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "egress.list",
            "The installation's egress allowlist: the operator's entries on this server and \
             those kept in the database, and whether destinations are limited to them. Takes \
             egress:manage for all companies.",
        )
        .permission(MANAGE)
        .label("Egress allowlist")
        .resource("egress")
        .target(false)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, _input: ListInput) -> Result<Listed> {
        ctx.actor.require_global(MANAGE)?;
        let entries: Vec<StoredEntry> = sqlx::query_as(
            "SELECT entry, note, created_by, created_at FROM egress_allow ORDER BY entry",
        )
        .fetch_all(&mut *ctx.conn)
        .await?;
        let operator: Vec<String> = env_list().iter().map(Entry::text).collect();
        Ok(Listed {
            restricted: !operator.is_empty() || !entries.is_empty(),
            operator,
            entries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(operator: &str, stored: &str) -> Policy {
        Policy {
            allow_private: false,
            operator: parse_list(operator).unwrap(),
            stored: parse_list(stored).unwrap(),
        }
    }

    #[test]
    fn entries_are_read_as_written() {
        assert_eq!(
            Entry::parse("Hooks.Example.com").unwrap(),
            Entry::Host("hooks.example.com".into())
        );
        assert_eq!(
            Entry::parse("*.example.com").unwrap().text(),
            "*.example.com"
        );
        assert_eq!(
            Entry::parse("203.0.113.7/24").unwrap().text(),
            "203.0.113.0/24"
        );
        assert_eq!(Entry::parse("8.8.8.8").unwrap().text(), "8.8.8.8/32");
        assert!(Entry::parse("not a host").is_err());
        assert!(Entry::parse("-bad.example.com").is_err());
        assert!(Entry::parse("").is_err());
    }

    #[test]
    fn without_a_list_every_public_address_is_reached() {
        let open = policy("", "");
        assert!(open.permits(Some("example.com"), "93.184.216.34".parse().unwrap()));
        assert!(!open.permits(Some("localhost"), "127.0.0.1".parse().unwrap()));
        assert!(!open.permits(None, "169.254.169.254".parse().unwrap()));
    }

    #[test]
    fn with_a_list_only_what_is_on_it() {
        let listed = policy("", "hooks.example.com, *.chat.example.org, 8.8.8.0/24");
        let public: IpAddr = "93.184.216.34".parse().unwrap();
        assert!(listed.permits(Some("hooks.example.com"), public));
        assert!(listed.permits(Some("HOOKS.example.com."), public));
        assert!(!listed.permits(Some("other.example.com"), public));
        assert!(listed.permits(Some("team.chat.example.org"), public));
        assert!(!listed.permits(Some("chat.example.org"), public));
        assert!(!listed.permits(Some("evilchat.example.org"), public));
        assert!(listed.permits(None, "8.8.8.8".parse().unwrap()));
        assert!(!listed.permits(None, "1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn a_private_range_opens_only_from_the_operator() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        // In the database, a private range or a name leading inside opens
        // nothing.
        let stored = policy("", "127.0.0.0/8, localhost");
        assert!(!stored.permits(Some("localhost"), loopback));
        // From the operator it does, for that range only.
        let operator = policy("127.0.0.0/8", "");
        assert!(operator.permits(Some("localhost"), loopback));
        assert!(!operator.permits(None, "10.0.0.1".parse().unwrap()));
        // A host entry alone does not open a private address it leads to.
        let named = policy("internal.example.com", "");
        assert!(!named.permits(Some("internal.example.com"), "10.0.0.1".parse().unwrap()));
        // The module's switch opens every private address.
        let switch = Policy {
            allow_private: true,
            ..policy("", "")
        };
        assert!(switch.permits(None, "10.0.0.1".parse().unwrap()));
    }
}
