//! Who is acting and what they may do.
//!
//! A role holds permission rules. A rule allows or denies one
//! `resource:action`, optionally only for records matching a condition and
//! optionally only for some fields:
//!
//! ```json
//! "account:read"
//! { "allow": "stock_entry:read", "where": "record.warehouse in user.warehouses" }
//! { "allow": "item:update", "fields": ["description", "bin"] }
//! { "deny":  "item:read", "fields": ["cost"] }
//! { "deny":  "journal_entry:post", "where": "record.created_by == user.id" }
//! ```
//!
//! A role is granted to a user for one company or for all companies. The
//! outcome for a record is: denied if any deny rule applies, otherwise
//! allowed if any allow rule applies, otherwise denied. A rule that cannot
//! be decided never works in the caller's favor.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use erpcraft_core::{Error, Result};
use erpcraft_rules::{Bind, ColumnType, Rule, SqlScope};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    Allow,
    Deny,
}

/// One rule of a role.
#[derive(Debug, Clone)]
pub struct PermissionRule {
    pub effect: Effect,
    /// `resource:action`; either side may be `*`.
    pub permission: String,
    /// Applies only to records for which this is true.
    pub condition: Option<Arc<Rule>>,
    /// Allow: the only fields granted. Deny: the fields withheld, leaving
    /// the rest of the record alone.
    pub fields: Option<Vec<String>>,
    /// The stored rule could not be read. It then never allows and always
    /// denies.
    pub broken: bool,
}

impl PermissionRule {
    /// Read a rule from its stored JSON form.
    pub fn from_json(value: &Value) -> Result<PermissionRule> {
        let bad = |why: &str| Error::validation(format!("permission rule {value}: {why}"));
        let (effect, permission, condition, fields) = match value {
            Value::String(permission) => (Effect::Allow, permission.clone(), None, None),
            Value::Object(rule) => {
                for key in rule.keys() {
                    if !matches!(key.as_str(), "allow" | "deny" | "where" | "fields") {
                        return Err(bad(&format!("unknown key '{key}'")));
                    }
                }
                let (effect, permission) = match (rule.get("allow"), rule.get("deny")) {
                    (Some(Value::String(p)), None) => (Effect::Allow, p.clone()),
                    (None, Some(Value::String(p))) => (Effect::Deny, p.clone()),
                    _ => return Err(bad("give exactly one of 'allow' or 'deny', as a string")),
                };
                let condition = match rule.get("where") {
                    None | Some(Value::Null) => None,
                    // A rule of a role is kept by the installation: it is
                    // remembered where no request can push it out.
                    Some(Value::String(source)) => Some(Arc::new(Rule::parse_stored(source)?)),
                    Some(_) => return Err(bad("'where' must be a string")),
                };
                let fields = match rule.get("fields") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(items)) if !items.is_empty() => Some(
                        items
                            .iter()
                            .map(|item| item.as_str().map(str::to_owned))
                            .collect::<Option<Vec<String>>>()
                            .ok_or_else(|| bad("'fields' must be a list of field names"))?,
                    ),
                    Some(_) => return Err(bad("'fields' must be a non-empty list of field names")),
                };
                (effect, permission, condition, fields)
            }
            _ => return Err(bad("must be a string or an object")),
        };
        let well_formed = permission == "*"
            || permission
                .split_once(':')
                .is_some_and(|(resource, action)| !resource.is_empty() && !action.is_empty());
        if !well_formed {
            return Err(bad("the permission must look like 'resource:action'"));
        }
        Ok(PermissionRule {
            effect,
            permission,
            condition,
            fields,
            broken: false,
        })
    }

    /// The resource a rule is about, unless it is a wildcard.
    pub fn resource(&self) -> Option<&str> {
        self.permission
            .split_once(':')
            .map(|(resource, _)| resource)
            .filter(|r| *r != "*")
    }

    fn to_json(&self) -> Value {
        let key = if self.effect == Effect::Allow {
            "allow"
        } else {
            "deny"
        };
        let mut rule = json!({ key: self.permission });
        if let Some(condition) = &self.condition {
            rule["where"] = json!(condition.source());
        }
        if let Some(fields) = &self.fields {
            rule["fields"] = json!(fields);
        }
        if self.broken {
            rule["broken"] = json!(true);
        }
        rule
    }

    /// Is the rule in force for this record? `unknown` is the answer when
    /// that cannot be decided.
    fn applies(&self, record: Option<&Value>, user: &Value, unknown: bool) -> bool {
        if self.broken {
            return unknown;
        }
        match (&self.condition, record) {
            (None, _) => true,
            (Some(_), None) => unknown,
            (Some(condition), Some(record)) => condition.matches(record, user).unwrap_or(unknown),
        }
    }
}

impl Serialize for PermissionRule {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.to_json().serialize(serializer)
    }
}

/// One role assignment, flattened to its rules.
#[derive(Debug, Clone, Serialize)]
pub struct Grant {
    /// `None`: valid for every company.
    pub company_id: Option<Uuid>,
    pub rules: Vec<PermissionRule>,
}

/// Which grants count for a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A record of this company: grants for it and grants for all companies.
    Company(Uuid),
    /// A record shared by all companies, being changed: only grants for all
    /// companies.
    Global,
    /// Any grant at all.
    Any,
}

/// Which fields of a record an actor may use for one action.
#[derive(Debug, Clone, Default)]
pub struct FieldAccess {
    all: bool,
    only: BTreeSet<String>,
    denied: BTreeSet<String>,
}

impl FieldAccess {
    pub fn everything() -> FieldAccess {
        FieldAccess {
            all: true,
            ..FieldAccess::default()
        }
    }

    /// The `id` of a record the actor can reach is never withheld.
    pub fn allows(&self, field: &str) -> bool {
        field == "id" || ((self.all || self.only.contains(field)) && !self.denied.contains(field))
    }

    pub fn unrestricted(&self) -> bool {
        self.all && self.denied.is_empty()
    }

    /// Whether the custom field `name` is allowed. A rule names every
    /// custom field of a record as `custom`, and one of them as
    /// `custom.<name>`.
    pub fn allows_custom(&self, name: &str) -> bool {
        let path = format!("custom.{name}");
        (self.all || self.only.contains("custom") || self.only.contains(&path))
            && !self.denied.contains("custom")
            && !self.denied.contains(&path)
    }

    /// The fields both allow: for a device acting for a person, who may
    /// use a field only if each of them may.
    pub fn intersect(self, other: FieldAccess) -> FieldAccess {
        let only = match (self.all, other.all) {
            (true, true) => BTreeSet::new(),
            (true, false) => other.only,
            (false, true) => self.only,
            (false, false) => self.only.intersection(&other.only).cloned().collect(),
        };
        FieldAccess {
            all: self.all && other.all,
            only,
            denied: self.denied.union(&other.denied).cloned().collect(),
        }
    }
}

/// How far an actor's use of one field goes, across all records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Reach {
    /// On every record the actor can reach.
    All,
    /// On some records: it depends on the record or on its company.
    #[serde(rename = "some")]
    Partial,
    /// On no record.
    #[serde(rename = "none")]
    Never,
}

/// What a row filter is compiled against.
pub struct RowScope<'a> {
    pub alias: &'a str,
    pub columns: &'a BTreeMap<String, ColumnType>,
    /// The column holding the owning company, if records have one.
    pub company_column: Option<&'a str>,
}

/// Who is acting, and what they may do.
#[derive(Debug, Clone, Serialize)]
pub struct Actor {
    pub user_id: Uuid,
    pub email: String,
    pub name: String,
    /// An administrator may do everything; rules do not apply to them.
    pub is_admin: bool,
    /// Free-form facts about the user that rules can refer to, such as the
    /// warehouses they work in.
    pub attributes: Value,
    pub grants: Vec<Grant>,
    /// A cap set by the credential in use: the actor can do only what both
    /// these patterns and the grants allow. `None`: no cap.
    pub scopes: Option<Vec<String>>,
    /// How the credential in use was obtained, as the authenticator says:
    /// `password`, or `sso:` and a provider. A token made from another
    /// carries its origin on. `None` where nothing is known.
    #[serde(skip)]
    pub credential: Option<String>,
    /// A person, or a service principal with its code and owner.
    pub principal: super::client::Principal,
    /// What the actor may do beyond its rights, as a client: which
    /// commands at all, how large a page, how much and from where. `None`:
    /// no client policy.
    #[serde(skip)]
    pub client: Option<Arc<super::client::ClientPolicy>>,
    /// The person a shared device acts for, when the device (a service
    /// principal) named one (see [`crate::acting`]). Every check then
    /// asks both, so the actor may do only what the device and the person
    /// may each do. The audit log names both. `None`: the actor acts on
    /// its own account.
    pub acting: Option<Box<Actor>>,
    /// The credential the actor came in with, when it was a stored token:
    /// its id and the name it was given (the app or device it was made
    /// for). The audit log keeps both. `None` for work the server does on
    /// its own and for actors loaded without a credential.
    #[serde(skip)]
    pub token: Option<TokenRef>,
}

/// A stored token an actor came in with: see [`Actor::token`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenRef {
    pub id: Uuid,
    /// What the token is for, as named when it was made: an app, a device,
    /// a sign-in.
    pub name: String,
}

/// Whether a rule's permission `pattern` covers `permission`.
pub fn permission_matches(pattern: &str, permission: &str) -> bool {
    matches(pattern, permission)
}

/// `pattern` is `resource:action` where either side may be `*`, or a bare `*`.
fn matches(pattern: &str, permission: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    match (pattern.split_once(':'), permission.split_once(':')) {
        (Some((pr, pa)), Some((r, a))) => (pr == "*" || pr == r) && (pa == "*" || pa == a),
        _ => false,
    }
}

fn denied(permission: &str) -> Error {
    Error::forbidden(format!("permission '{permission}' is required"))
}

impl Actor {
    fn in_scope(&self, permission: &str) -> bool {
        match &self.scopes {
            None => true,
            Some(scopes) => scopes.iter().any(|s| matches(s, permission)),
        }
    }

    /// The user as rules see it: the attributes, plus `id`, `email`,
    /// `name`, `kind` (`person` or `service`) and `code` (a service
    /// principal's, else null), which attributes cannot override.
    pub fn rule_user(&self) -> Value {
        let mut user = match &self.attributes {
            Value::Object(map) => map.clone(),
            _ => serde_json::Map::new(),
        };
        user.insert("id".into(), json!(self.user_id));
        user.insert("email".into(), json!(self.email));
        user.insert("name".into(), json!(self.name));
        user.insert("kind".into(), json!(self.principal.kind.as_str()));
        user.insert("code".into(), json!(self.principal.code));
        Value::Object(user)
    }

    /// Who acts, as policy conditions see it under the name `actor`:
    /// `kind`, `code`, `owner_id`, and `credential` (how the credential in
    /// use was obtained: `password`, `sso:` and a provider, `service`).
    pub fn rule_actor(&self) -> Value {
        json!({
            "kind": self.principal.kind.as_str(),
            "code": self.principal.code,
            "owner_id": self.principal.owner_id,
            "credential": self.credential,
            "acting_person_id": self.acting.as_ref().map(|person| person.user_id),
        })
    }

    /// The person the actor acts for, if it is a device that named one.
    pub fn acting_user_id(&self) -> Option<Uuid> {
        self.acting.as_ref().map(|person| person.user_id)
    }

    /// Whether the actor acts as an administrator: it is one, and so is
    /// the person it acts for, if any. Use this, not the `is_admin` field,
    /// wherever being an administrator skips a check: a device that is an
    /// administrator does not make the person at it one, nor the other way
    /// round.
    pub fn is_full_admin(&self) -> bool {
        self.is_admin
            && self
                .acting
                .as_ref()
                .is_none_or(|person| person.is_full_admin())
    }

    /// Everyone the actor speaks for: itself and the person it acts for.
    pub fn parties(&self) -> impl Iterator<Item = Uuid> + '_ {
        std::iter::once(self.user_id).chain(self.acting_user_id())
    }

    /// May the actor run `command` at all, as its client policy says?
    /// Rights are checked besides; this is a cap, like scopes.
    pub fn may_run(&self, command: &str) -> bool {
        self.client
            .as_ref()
            .is_none_or(|policy| policy.allows_command(command))
            && self.acting.as_ref().is_none_or(|person| person.may_run(command))
    }

    /// Refuse a command the actor's client policy does not allow.
    pub fn require_command(&self, command: &str) -> Result<()> {
        super::client::require_command(self.client.as_ref(), command)?;
        match &self.acting {
            Some(person) => person.require_command(command),
            None => Ok(()),
        }
    }

    /// How many records one page of a list returns: what was asked, else
    /// `default`, at least 1 and at most `max` or the client policy's
    /// `max_page_size`, whichever is less.
    pub fn page_limit(&self, asked: Option<i64>, default: i64, max: i64) -> i64 {
        let max = match self.client.as_ref().and_then(|p| p.max_page_size) {
            Some(size) => max.min(i64::from(size)),
            None => max,
        };
        let limit = asked.unwrap_or(default).clamp(1, max.max(1));
        match &self.acting {
            Some(person) => limit.min(person.page_limit(asked, default, max)),
            None => limit,
        }
    }

    fn rules<'a>(
        &'a self,
        permission: &'a str,
        target: Target,
    ) -> impl Iterator<Item = (&'a Grant, &'a PermissionRule)> {
        self.grants
            .iter()
            .filter(move |grant| match target {
                Target::Company(id) => grant.company_id.is_none_or(|c| c == id),
                Target::Global => grant.company_id.is_none(),
                Target::Any => true,
            })
            .flat_map(|grant| grant.rules.iter().map(move |rule| (grant, rule)))
            .filter(move |(_, rule)| matches(&rule.permission, permission))
    }

    /// The device's answer and, when it acts for a person, the person's:
    /// both must allow.
    fn decide(&self, permission: &str, target: Target, record: Option<&Value>) -> bool {
        self.decide_alone(permission, target, record)
            && self
                .acting
                .as_ref()
                .is_none_or(|person| person.decide(permission, target, record))
    }

    fn decide_alone(&self, permission: &str, target: Target, record: Option<&Value>) -> bool {
        if !self.in_scope(permission) {
            return false;
        }
        if self.is_admin {
            return true;
        }
        let user = self.rule_user();
        let mut allowed = false;
        for (_, rule) in self.rules(permission, target) {
            match rule.effect {
                // A deny limited to fields withholds those fields, not the record.
                Effect::Deny if rule.fields.is_none() => {
                    if rule.applies(record, &user, true) {
                        return false;
                    }
                }
                Effect::Deny => {}
                Effect::Allow => allowed = allowed || rule.applies(record, &user, false),
            }
        }
        allowed
    }

    /// May the actor use `permission` in `company_id`, whatever the record?
    /// Rules with a condition cannot be decided here, so they do not allow
    /// and they do deny. Prefer [`Actor::can_on`] when there is a record.
    pub fn can(&self, permission: &str, company_id: Uuid) -> bool {
        self.decide(permission, Target::Company(company_id), None)
    }

    /// May the actor use `permission` on this record?
    pub fn can_on(&self, permission: &str, target: Target, record: &Value) -> bool {
        self.decide(permission, target, Some(record))
    }

    /// May the actor use `permission` on things shared by all companies?
    pub fn can_global(&self, permission: &str) -> bool {
        self.decide(permission, Target::Global, None)
    }

    /// Could the actor ever use `permission`, for some company and some
    /// record? A coarse check for deciding what to offer; the precise check
    /// still happens when the action runs.
    pub fn can_any(&self, permission: &str) -> bool {
        self.in_scope(permission)
            && (self.is_admin
                || self
                    .rules(permission, Target::Any)
                    .any(|(_, rule)| rule.effect == Effect::Allow && !rule.broken))
            && self
                .acting
                .as_ref()
                .is_none_or(|person| person.can_any(permission))
    }

    pub fn require(&self, permission: &str, company_id: Uuid) -> Result<()> {
        if self.can(permission, company_id) {
            Ok(())
        } else {
            Err(denied(permission))
        }
    }

    pub fn require_on(&self, permission: &str, target: Target, record: &Value) -> Result<()> {
        if self.can_on(permission, target, record) {
            Ok(())
        } else {
            Err(denied(permission))
        }
    }

    pub fn require_global(&self, permission: &str) -> Result<()> {
        if self.can_global(permission) {
            Ok(())
        } else {
            Err(denied(permission))
        }
    }

    pub fn require_any(&self, permission: &str) -> Result<()> {
        if self.can_any(permission) {
            Ok(())
        } else {
            Err(denied(permission))
        }
    }

    /// The fields of `record` the actor may use for `permission`.
    pub fn fields(&self, permission: &str, target: Target, record: &Value) -> FieldAccess {
        let own = self.fields_alone(permission, target, record);
        match &self.acting {
            Some(person) => own.intersect(person.fields(permission, target, record)),
            None => own,
        }
    }

    fn fields_alone(&self, permission: &str, target: Target, record: &Value) -> FieldAccess {
        if self.is_admin {
            return FieldAccess::everything();
        }
        let user = self.rule_user();
        let mut access = FieldAccess::default();
        for (_, rule) in self.rules(permission, target) {
            match (rule.effect, &rule.fields) {
                (Effect::Allow, fields) => {
                    if rule.applies(Some(record), &user, false) {
                        match fields {
                            None => access.all = true,
                            Some(fields) => access.only.extend(fields.iter().cloned()),
                        }
                    }
                }
                (Effect::Deny, Some(fields)) => {
                    if rule.applies(Some(record), &user, true) {
                        access.denied.extend(fields.iter().cloned());
                    }
                }
                (Effect::Deny, None) => {}
            }
        }
        access
    }

    /// Does any rule limit fields for `permission`? When none does, there
    /// is nothing to work out per record.
    pub fn limits_fields(&self, permission: &str) -> bool {
        (!self.is_admin
            && self
                .rules(permission, Target::Any)
                .any(|(_, rule)| rule.fields.is_some()))
            || self
                .acting
                .as_ref()
                .is_some_and(|person| person.limits_fields(permission))
    }

    /// Might `field` be withheld from the actor on some record? Such a
    /// field must not be usable to filter or sort, or its values leak.
    pub fn may_withhold(&self, permission: &str, field: &str) -> bool {
        (!self.is_admin
            && field != "id"
            && self.rules(permission, Target::Any).any(|(_, rule)| {
                match (rule.effect, &rule.fields) {
                    (Effect::Deny, Some(fields)) => fields.iter().any(|f| f == field),
                    (Effect::Allow, Some(fields)) => !fields.iter().any(|f| f == field),
                    _ => false,
                }
            }))
            || self
                .acting
                .as_ref()
                .is_some_and(|person| person.may_withhold(permission, field))
    }

    /// [`Actor::may_withhold`] for the custom field `name`, which rules
    /// name as `custom` (every custom field) or `custom.<name>`.
    pub fn may_withhold_custom(&self, permission: &str, name: &str) -> bool {
        let path = format!("custom.{name}");
        let named = |fields: &Vec<String>| fields.iter().any(|f| f == "custom" || *f == path);
        (!self.is_admin
            && self.rules(permission, Target::Any).any(|(_, rule)| {
                match (rule.effect, &rule.fields) {
                    (Effect::Deny, Some(fields)) => named(fields),
                    (Effect::Allow, Some(fields)) => !named(fields),
                    _ => false,
                }
            }))
            || self
                .acting
                .as_ref()
                .is_some_and(|person| person.may_withhold_custom(permission, name))
    }

    /// [`Actor::field_reach`] for the custom field `name`, which rules
    /// name as `custom` (every custom field) or `custom.<name>`.
    pub fn custom_field_reach(&self, permission: &str, name: &str) -> Reach {
        let own = self.reach_of(permission, "custom", &format!("custom.{name}"));
        match (&self.acting, own) {
            (None, own) | (Some(_), own @ Reach::Never) => own,
            (Some(person), own) => match person.custom_field_reach(permission, name) {
                Reach::All => own,
                narrower => narrower,
            },
        }
    }

    /// How far the actor's use of `field` goes for `permission`. Meant for
    /// deciding what to show; it errs towards [`Reach::Partial`], and the
    /// precise answer is the one [`Actor::fields`] gives for a record.
    pub fn field_reach(&self, permission: &str, field: &str) -> Reach {
        let own = self.field_reach_alone(permission, field);
        match (&self.acting, own) {
            (None, own) | (Some(_), own @ Reach::Never) => own,
            (Some(person), own) => match person.field_reach(permission, field) {
                Reach::All => own,
                narrower => narrower,
            },
        }
    }

    fn field_reach_alone(&self, permission: &str, field: &str) -> Reach {
        self.reach_of(permission, field, field)
    }

    /// How far the actor's use of a field goes that rules name as `field`
    /// or as `alias`.
    fn reach_of(&self, permission: &str, field: &str, alias: &str) -> Reach {
        if !self.can_any(permission) {
            return Reach::Never;
        }
        if self.is_admin || field == "id" {
            return Reach::All;
        }
        let (mut granted, mut limited) = (false, false);
        for (grant, rule) in self.rules(permission, Target::Any) {
            let named = rule
                .fields
                .as_ref()
                .is_some_and(|fields| fields.iter().any(|f| f == field || f == alias));
            match (rule.effect, &rule.fields) {
                (Effect::Allow, _) if rule.broken => {}
                (Effect::Allow, None) => granted = true,
                (Effect::Allow, Some(_)) if named => granted = true,
                (Effect::Allow, Some(_)) => limited = true,
                (Effect::Deny, Some(_)) if named => {
                    // Withheld on every record of every company.
                    if grant.company_id.is_none() && (rule.broken || rule.condition.is_none()) {
                        return Reach::Never;
                    }
                    limited = true;
                }
                (Effect::Deny, _) => {}
            }
        }
        match (granted, limited) {
            (false, _) => Reach::Never,
            (true, true) => Reach::Partial,
            (true, false) => Reach::All,
        }
    }

    /// A SQL condition selecting the rows the actor may use `permission`
    /// on. `Ok(None)` means every row. Fails when the actor can reach no
    /// row at all. Parameters are appended to `binds`.
    ///
    /// With `global_only`, only grants for all companies count: use it when
    /// changing records that all companies share.
    pub fn row_filter(
        &self,
        permission: &str,
        scope: &RowScope<'_>,
        global_only: bool,
        binds: &mut Vec<Bind>,
    ) -> Result<Option<String>> {
        let own = self.row_filter_alone(permission, scope, global_only, binds)?;
        let Some(person) = &self.acting else {
            return Ok(own);
        };
        // The rows both reach.
        Ok(
            match (own, person.row_filter(permission, scope, global_only, binds)?) {
                (None, other) | (other, None) => other,
                (Some(own), Some(other)) => Some(format!("({own}) AND ({other})")),
            },
        )
    }

    fn row_filter_alone(
        &self,
        permission: &str,
        scope: &RowScope<'_>,
        global_only: bool,
        binds: &mut Vec<Bind>,
    ) -> Result<Option<String>> {
        if !self.in_scope(permission) {
            return Err(denied(permission));
        }
        if self.is_admin {
            return Ok(None);
        }
        let user = self.rule_user();
        let sql_scope = SqlScope::new(scope.alias, scope.columns, &user);
        let target = if global_only {
            Target::Global
        } else {
            Target::Any
        };

        // Each rule contributes "its company AND its condition".
        let term = |grant: &Grant,
                    rule: &PermissionRule,
                    binds: &mut Vec<Bind>|
         -> Result<Option<String>> {
            let mut parts = vec![];
            if let (Some(column), Some(company)) = (scope.company_column, grant.company_id) {
                binds.push(Bind::Text(Some(company.to_string())));
                parts.push(format!("{}.{column} = ${}::uuid", scope.alias, binds.len()));
            }
            if let Some(condition) = &rule.condition {
                parts.push(condition.to_sql(&sql_scope, binds)?);
            }
            Ok(if parts.is_empty() {
                None
            } else {
                Some(format!("({})", parts.join(" AND ")))
            })
        };

        // A rule without a condition, under a grant that is not limited to
        // one company here, allows every row: the other allows add nothing.
        // They are then not compiled at all, so that no value is bound that
        // the SQL does not use. sqlx caches prepared statements by their
        // text, and a text prepared with an unused parameter fails when the
        // same text later runs on that connection without it, and the
        // other way round.
        let mut allow_all = self.rules(permission, target).any(|(grant, rule)| {
            matches!(rule.effect, Effect::Allow)
                && !rule.broken
                && rule.condition.is_none()
                && (scope.company_column.is_none() || grant.company_id.is_none())
        });
        let mut allows = vec![];
        let mut denies = vec![];
        for (grant, rule) in self.rules(permission, target) {
            match rule.effect {
                Effect::Allow if rule.broken || allow_all => {}
                Effect::Allow => {
                    let mark = binds.len();
                    match term(grant, rule, binds) {
                        Ok(None) => allow_all = true,
                        Ok(Some(sql)) => allows.push(sql),
                        // A rule that cannot be compiled allows nothing.
                        Err(_) => binds.truncate(mark),
                    }
                }
                Effect::Deny if rule.fields.is_some() => {}
                Effect::Deny => {
                    let mark = binds.len();
                    let compiled = if rule.broken {
                        Ok(None)
                    } else {
                        term(grant, rule, binds)
                    };
                    match compiled {
                        Ok(Some(sql)) => denies.push(sql),
                        // Denies everything, or cannot be compiled: nothing is reachable.
                        Ok(None) => return Err(denied(permission)),
                        Err(_) => {
                            binds.truncate(mark);
                            return Err(denied(permission));
                        }
                    }
                }
            }
        }
        if !allow_all && allows.is_empty() {
            return Err(denied(permission));
        }

        let mut conditions = vec![];
        if !allow_all {
            conditions.push(format!("({})", allows.join(" OR ")));
        }
        if !denies.is_empty() {
            // A deny that evaluates to unknown also removes the row.
            conditions.push(format!("COALESCE(NOT ({}), false)", denies.join(" OR ")));
        }
        Ok(if conditions.is_empty() {
            None
        } else {
            Some(conditions.join(" AND "))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(items: &[Value]) -> Vec<PermissionRule> {
        items
            .iter()
            .map(|item| PermissionRule::from_json(item).unwrap())
            .collect()
    }

    fn actor(grants: Vec<(Option<Uuid>, Vec<Value>)>) -> Actor {
        Actor {
            user_id: Uuid::from_u128(99),
            email: "a@b.c".into(),
            name: "A".into(),
            is_admin: false,
            attributes: json!({"warehouses": ["W1"]}),
            credential: None,
            principal: Default::default(),
            client: None,
            acting: None,
            token: None,
            grants: grants
                .into_iter()
                .map(|(company_id, items)| Grant {
                    company_id,
                    rules: rules(&items),
                })
                .collect(),
            scopes: None,
        }
    }

    const A: Uuid = Uuid::from_u128(1);
    const B: Uuid = Uuid::from_u128(2);

    fn columns() -> BTreeMap<String, ColumnType> {
        BTreeMap::from([
            ("company_id".to_owned(), ColumnType::Uuid),
            ("warehouse".to_owned(), ColumnType::Text),
            ("created_by".to_owned(), ColumnType::Uuid),
        ])
    }

    fn filter(actor: &Actor, permission: &str) -> Result<(Option<String>, Vec<Bind>)> {
        let columns = columns();
        let scope = RowScope {
            alias: "t",
            columns: &columns,
            company_column: Some("company_id"),
        };
        let mut binds = vec![];
        actor
            .row_filter(permission, &scope, false, &mut binds)
            .map(|sql| (sql, binds))
    }

    #[test]
    fn patterns() {
        assert!(matches("*", "account:read"));
        assert!(matches("account:*", "account:read"));
        assert!(matches("*:read", "account:read"));
        assert!(!matches("account:read", "account:update"));
        assert!(!matches("account", "account:read"));
    }

    #[test]
    fn a_client_policy_caps_commands_and_pages() {
        use super::super::client::{ClientPolicy, Principal, PrincipalKind};
        let mut a = actor(vec![]);
        assert!(a.may_run("item.create"));
        assert_eq!(a.page_limit(Some(900), 50, 500), 500);
        a.client = Some(Arc::new(ClientPolicy {
            allowed_commands: Some(vec!["item.*".into(), "*.list".into()]),
            max_page_size: Some(20),
            ..Default::default()
        }));
        assert!(a.require_command("item.create").is_ok());
        assert!(a.require_command("order.list").is_ok());
        assert!(a.require_command("meta.describe").is_ok());
        assert!(a.require_command("order.post").is_err());
        assert_eq!(a.page_limit(None, 50, 500), 20);
        assert_eq!(a.page_limit(Some(5), 50, 500), 5);
        assert_eq!(a.page_limit(Some(0), 50, 500), 1);

        // Attributes do not make a service principal a person.
        a.attributes = json!({"kind": "person", "code": "x", "sites": ["S1"]});
        a.principal = Principal {
            kind: PrincipalKind::Service,
            code: Some("shop".into()),
            owner_id: Some(Uuid::from_u128(7)),
        };
        let user = a.rule_user();
        assert_eq!(user["kind"], "service");
        assert_eq!(user["code"], "shop");
        assert_eq!(user["sites"], json!(["S1"]));
        assert_eq!(a.rule_actor()["owner_id"], json!(Uuid::from_u128(7)));
    }

    #[test]
    fn rules_are_read_from_json_strictly() {
        assert!(PermissionRule::from_json(&json!("account:read")).is_ok());
        assert!(
            PermissionRule::from_json(&json!({"deny": "item:read", "fields": ["cost"]})).is_ok()
        );
        for bad in [
            json!("account"),
            json!(5),
            json!({"allow": "a:b", "deny": "a:b"}),
            json!({"where": "true"}),
            json!({"allow": "a:b", "wher": "true"}),
            json!({"allow": "a:b", "where": "record.x >"}),
            json!({"allow": "a:b", "fields": []}),
            json!({"allow": "a:b", "fields": [1]}),
        ] {
            assert!(
                PermissionRule::from_json(&bad).is_err(),
                "{bad} should be refused"
            );
        }
    }

    #[test]
    fn grants_are_scoped_to_their_company() {
        let user = actor(vec![(Some(A), vec![json!("account:*")])]);
        assert!(user.can("account:read", A));
        assert!(!user.can("account:read", B));
        assert!(!user.can_global("account:read"));
        assert!(user.can_any("account:read"));
        assert!(!user.can_any("role:read"));
    }

    #[test]
    fn scopes_cap_even_an_administrator() {
        let mut admin = actor(vec![]);
        admin.is_admin = true;
        admin.scopes = Some(vec!["*:read".into()]);
        assert!(admin.can("account:read", A));
        assert!(!admin.can("account:create", A));
        assert!(filter(&admin, "account:create").is_err());
    }

    #[test]
    fn a_condition_decides_per_record() {
        let user = actor(vec![(
            None,
            vec![json!({"allow": "stock:read", "where": "record.warehouse in user.warehouses"})],
        )]);
        assert!(user.can_on(
            "stock:read",
            Target::Company(A),
            &json!({"warehouse": "W1"})
        ));
        assert!(!user.can_on(
            "stock:read",
            Target::Company(A),
            &json!({"warehouse": "W2"})
        ));
        // Without a record, or without the field, the rule cannot allow.
        assert!(!user.can("stock:read", A));
        assert!(!user.can_on("stock:read", Target::Company(A), &json!({})));
        // But the user could read some stock, so the action is offered.
        assert!(user.can_any("stock:read"));
    }

    #[test]
    fn deny_wins_and_fails_closed() {
        let user = actor(vec![(
            None,
            vec![
                json!("journal_entry:*"),
                json!({"deny": "journal_entry:post", "where": "record.created_by == user.id"}),
            ],
        )]);
        let own = json!({"created_by": Uuid::from_u128(99)});
        let other = json!({"created_by": Uuid::from_u128(7)});
        assert!(!user.can_on("journal_entry:post", Target::Company(A), &own));
        assert!(user.can_on("journal_entry:post", Target::Company(A), &other));
        assert!(user.can_on("journal_entry:read", Target::Company(A), &own));
        // Undecidable deny: denied.
        assert!(!user.can("journal_entry:post", A));
        assert!(!user.can_on("journal_entry:post", Target::Company(A), &json!({})));

        let mut broken = actor(vec![(
            None,
            vec![json!("item:*"), json!({"deny": "item:read"})],
        )]);
        broken.grants[0].rules[1].permission = "item:update".into();
        broken.grants[0].rules[1].broken = true;
        assert!(broken.can("item:read", A));
        assert!(!broken.can("item:update", A));
    }

    #[test]
    fn field_rules_combine() {
        let user = actor(vec![(
            None,
            vec![
                json!("item:read"),
                json!({"deny": "item:read", "fields": ["cost"]}),
                json!({"allow": "item:update", "fields": ["description"]}),
            ],
        )]);
        let record = json!({});
        let read = user.fields("item:read", Target::Company(A), &record);
        assert!(read.allows("name") && read.allows("id") && !read.allows("cost"));
        let update = user.fields("item:update", Target::Company(A), &record);
        assert!(update.allows("description") && !update.allows("name"));
        // A field-only deny does not block the record itself.
        assert!(user.can("item:read", A));
        assert!(user.limits_fields("item:read") && user.may_withhold("item:read", "cost"));
        assert!(
            !user.may_withhold("item:read", "name") && user.may_withhold("item:update", "name")
        );
    }

    #[test]
    fn a_device_and_its_person_hold_only_what_both_hold() {
        // The device: the stock of its own warehouse, every field.
        let mut device = actor(vec![(
            None,
            vec![
                json!({"allow": "stock:read", "where": "record.warehouse in user.warehouses"}),
                json!("item:read"),
                json!("item:update"),
            ],
        )]);
        // The person: stock of company A, items without their cost, no
        // updates.
        let person = actor(vec![(
            Some(A),
            vec![
                json!("stock:read"),
                json!("item:read"),
                json!({"deny": "item:read", "fields": ["cost"]}),
            ],
        )]);
        device.acting = Some(Box::new(person));
        let w1 = json!({"warehouse": "W1"});
        let w2 = json!({"warehouse": "W2"});
        assert!(device.can_on("stock:read", Target::Company(A), &w1));
        assert!(!device.can_on("stock:read", Target::Company(A), &w2), "not the device's");
        assert!(!device.can_on("stock:read", Target::Company(B), &w1), "not the person's");
        assert!(!device.can_any("item:update"), "the person may not update");
        let read = device.fields("item:read", Target::Company(A), &json!({}));
        assert!(read.allows("name") && !read.allows("cost"));
        assert!(device.may_withhold("item:read", "cost"));
        assert_eq!(device.field_reach("item:read", "cost"), Reach::Partial);
        assert_eq!(device.acting_user_id(), Some(Uuid::from_u128(99)));
        assert_eq!(device.rule_actor()["acting_person_id"], json!(Uuid::from_u128(99)));

        // Rows: the device's condition and the person's company, both.
        let (sql, binds) = filter(&device, "stock:read").unwrap();
        assert_eq!(
            sql.unwrap(),
            "((((t.warehouse = ANY($1::text[]))))) AND (((t.company_id = $2::uuid)))"
        );
        assert_eq!(binds.len(), 2);
        assert!(filter(&device, "item:update").is_err());
    }

    #[test]
    fn an_administrator_acts_as_one_only_with_an_administrator() {
        let mut device = actor(vec![]);
        device.is_admin = true;
        assert!(device.is_full_admin());
        let mut person = actor(vec![]);
        person.user_id = Uuid::from_u128(99);
        device.acting = Some(Box::new(person.clone()));
        assert!(!device.is_full_admin(), "the person is not one");
        assert_eq!(
            device.parties().collect::<Vec<_>>(),
            [device.user_id, Uuid::from_u128(99)]
        );
        person.is_admin = true;
        device.is_admin = false;
        device.acting = Some(Box::new(person));
        assert!(!device.is_full_admin(), "the device is not one");
    }

    #[test]
    fn field_access_intersects() {
        let all = FieldAccess::everything();
        let some = FieldAccess {
            all: false,
            only: ["a".to_owned(), "b".to_owned()].into(),
            denied: ["b".to_owned()].into(),
        };
        let other = FieldAccess {
            all: false,
            only: ["a".to_owned(), "c".to_owned()].into(),
            denied: BTreeSet::new(),
        };
        let both = some.clone().intersect(all.clone());
        assert!(both.allows("a") && !both.allows("b") && !both.allows("c"));
        let both = some.intersect(other);
        assert!(both.allows("a") && !both.allows("c") && both.allows("id"));
        assert!(all.clone().intersect(all).unrestricted());
    }

    #[test]
    fn row_filters_compile_companies_conditions_and_denies() {
        let everything = actor(vec![(None, vec![json!("stock:read")])]);
        assert_eq!(filter(&everything, "stock:read").unwrap().0, None);
        assert!(filter(&everything, "stock:update").is_err());

        // A grant for all companies makes a narrower one moot, and nothing
        // is bound for it: the SQL would not use the value.
        let both = actor(vec![
            (Some(A), vec![json!("stock:read")]),
            (None, vec![json!("stock:read")]),
        ]);
        assert_eq!(filter(&both, "stock:read").unwrap(), (None, vec![]));
        let both_denied = actor(vec![
            (Some(A), vec![json!("stock:read")]),
            (
                None,
                vec![
                    json!("stock:read"),
                    json!({"deny": "stock:read", "where": "record.created_by == user.id"}),
                ],
            ),
        ]);
        let (sql, binds) = filter(&both_denied, "stock:read").unwrap();
        assert_eq!(
            sql.unwrap(),
            "COALESCE(NOT (((t.created_by = $1::uuid))), false)"
        );
        assert_eq!(binds.len(), 1);

        let one_company = actor(vec![(Some(A), vec![json!("stock:read")])]);
        let (sql, binds) = filter(&one_company, "stock:read").unwrap();
        assert_eq!(sql.unwrap(), "((t.company_id = $1::uuid))");
        assert_eq!(binds, [Bind::Text(Some(A.to_string()))]);

        let ruled = actor(vec![(
            Some(A),
            vec![
                json!({"allow": "stock:read", "where": "record.warehouse in user.warehouses"}),
                json!({"deny": "stock:read", "where": "record.created_by == user.id"}),
            ],
        )]);
        let (sql, binds) = filter(&ruled, "stock:read").unwrap();
        assert_eq!(
            sql.unwrap(),
            "((t.company_id = $1::uuid AND (t.warehouse = ANY($2::text[])))) \
             AND COALESCE(NOT ((t.company_id = $3::uuid AND (t.created_by = $4::uuid))), false)"
        );
        assert_eq!(binds.len(), 4);

        let denied_everywhere = actor(vec![(
            None,
            vec![json!("stock:read"), json!({"deny": "stock:read"})],
        )]);
        assert!(filter(&denied_everywhere, "stock:read").is_err());
    }
}
