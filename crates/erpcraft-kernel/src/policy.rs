//! Policies: the business judgements a company configures.
//!
//! An invariant holds for everyone: the books balance, an entry is never
//! edited. A policy is a judgement a careful company could make either
//! way: whether to accept a delivery of a few percent more than was
//! ordered, or an invoice above the order price.
//!
//! A module declares each such place as a [`PolicyPoint`]: its name, the
//! facts it supplies, and what happens when the company has configured
//! nothing. A company then configures the point with `policy_rule`
//! records: allow or refuse, when a condition over the facts and the user
//! holds. The module asks at the moment of the judgement:
//!
//! ```ignore
//! ctx.decide("purchase_receipt.over_receipt", company_id, json!({ ... })).await?;
//! ```
//!
//! The rules of a point are looked at in order of priority, a company's own
//! before those for all companies at the same priority, and the first whose
//! condition holds decides. If none does, the point's default decides.
//!
//! **Nothing undecidable loosens anything.** A rule whose condition cannot
//! be worked out (a user attribute that is missing, a text compared with a
//! number) does not match when it would allow, and does match when it would
//! refuse.
//!
//! An administrator is subject to policies like anyone else: a policy says
//! how the company works, not who may do what.
//!
//! Conditions see numbers as floating-point numbers, including exact
//! decimals such as quantities and prices. That is right for a threshold
//! or a percentage; a condition decides, it never produces an amount.
//!
//! **A value point** sets a value instead of deciding: a tolerance, a
//! default, a price adjustment, an allowance. The module declares what it
//! yields (a whole number, a decimal, a text or one of a list of choices)
//! and the value when nothing is configured; a company's rules with effect
//! `value` give an expression for it, with or without a condition. The
//! module asks with `ctx.policy_value(point, company_id, facts)`. Value
//! points work with exact decimals throughout, conditions included: see
//! [`Policy::value`].

use std::collections::BTreeSet;

use erpcraft_core::{Error, Result};
use erpcraft_rules::Expression;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use erpcraft_core::Decimal;

use crate::command::Ctx;
use crate::registry::{DecimalMeta, DecimalRole, Registry, ValueSource};

/// The names a policy condition can use: the point's facts, the user as
/// permission rules see them ([`Actor::rule_user`](crate::Actor::rule_user)),
/// and who acts as a client ([`Actor::rule_actor`](crate::Actor::rule_actor):
/// `kind`, `code`, `owner_id`, `credential`). Beside the facts a point
/// declares, every point has `facts.custom`: the custom fields of the
/// record it is about, as far as the user may read them (see
/// [`Ctx::policy`]).
const NAMES: [&str; 3] = ["facts", "user", "actor"];

/// The fact every point has: the custom fields of its record.
const CUSTOM_FACT: &str = "custom";

/// What kind of value a fact is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FactType {
    /// A number. An exact decimal may be supplied as its text; conditions
    /// see it as a floating-point number.
    Number,
    Text,
    Bool,
    /// A list of texts, which a condition tests with `in`:
    /// `'SITE:OHIO' in facts.values`.
    List,
}

/// One fact a policy point supplies to its rules, read as `facts.<name>`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FactMeta {
    pub name: String,
    /// What a person reads: "Net total". The name in words unless the
    /// point says otherwise.
    pub label: String,
    #[serde(rename = "type")]
    pub ty: FactType,
    pub description: String,
    /// For a number: what kind of number it is, as for a field: money (and
    /// in which currency: `{"from": "field", "field": "currency"}` names
    /// another fact of the point), a quantity, a unit price, a rate, a
    /// percent. Absent for a plain count, such as days or lines.
    pub decimal: Option<DecimalMeta>,
    /// The fact depends on when it is asked (days from today), not only on
    /// what is decided: an approval given on one day still holds for it
    /// on another.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub changes_with_time: bool,
}

/// A fact's name in words: `over_percent` is "Over percent".
fn label_of(name: &str) -> String {
    let words = name.replace('_', " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    Allow,
    Refuse,
}

impl Effect {
    fn opposite(self) -> Effect {
        match self {
            Effect::Allow => Effect::Refuse,
            Effect::Refuse => Effect::Allow,
        }
    }
}

/// What a policy point decides when no configured rule matches: `effect`
/// when `condition` holds or is absent, the opposite otherwise.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PolicyDefault {
    pub effect: Effect,
    /// An expression over `facts`.
    pub condition: Option<String>,
}

/// What a value point yields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ValueType {
    /// A whole number: days, a count.
    Integer,
    /// An exact decimal, rounded to the point's scale: a percent, a
    /// quantity, an amount, a price. Read and returned as its text.
    Decimal,
    Text,
    /// One of the point's `choices`.
    Choice,
}

/// How the values of several rules that apply make one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Combine {
    /// The first rule that applies, in order of priority, sets the value.
    /// The default: rules read like a table, most specific first.
    #[default]
    First,
    /// The smallest value of all the rules that apply.
    Min,
    /// The largest value of all the rules that apply.
    Max,
    /// The sum of the values of all the rules that apply: adjustments that
    /// add up, such as a discount per quality measurement.
    Sum,
}

/// What a value point sets. See [`PolicyPoint::yields_decimal`] and the
/// others.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ValueSpec {
    #[serde(rename = "type")]
    pub ty: ValueType,
    /// For a decimal: what kind of number it is and its scale, the decimal
    /// places it is rounded to (half away from zero).
    pub decimal: Option<DecimalMeta>,
    /// For a choice: the values it may take.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    /// The value when no rule applies: a whole number as a number, a
    /// decimal as its text, a text or choice as text.
    pub default: Value,
    pub combine: Combine,
}

/// A place where a module makes a business judgement that a company can
/// configure. Declared in [`Module::policies`](crate::Module::policies).
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PolicyPoint {
    /// `subject.judgement`, for example `purchase_receipt.over_receipt`.
    pub name: String,
    pub module: String,
    /// For people and agents: what is being judged, and when.
    pub description: String,
    pub facts: Vec<FactMeta>,
    pub default: PolicyDefault,
    /// What a refused user is told when neither the rule nor the module
    /// has better words.
    pub refusal: String,
    /// Whether a rule may ask for approval here. Not where a ledger checks
    /// the rule that allowed an entry itself (`stock.negative`): approval
    /// is a judgement, and a ledger's invariant is not one.
    pub approvable: bool,
    /// For a value point: what it sets. Its rules have effect `value`;
    /// `default`, `refusal` and `approvable` do not apply to it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<ValueSpec>,
}

impl PolicyPoint {
    /// A point that allows until told otherwise.
    pub fn new(name: &str, description: &str) -> Self {
        PolicyPoint {
            name: name.into(),
            module: String::new(),
            description: description.into(),
            facts: vec![],
            default: PolicyDefault {
                effect: Effect::Allow,
                condition: None,
            },
            refusal: "this is against the company's policy".into(),
            approvable: true,
            value: None,
        }
    }

    fn yields(mut self, ty: ValueType, decimal: Option<DecimalMeta>, default: Value) -> Self {
        self.approvable = false;
        let combine = self.value.as_ref().map(|v| v.combine).unwrap_or_default();
        self.value = Some(ValueSpec {
            ty,
            decimal,
            choices: vec![],
            default,
            combine,
        });
        self
    }

    fn yields_role(
        self,
        default: &str,
        role: DecimalRole,
        scale: u32,
        currency: Option<ValueSource>,
    ) -> Self {
        let decimal = DecimalMeta {
            role,
            scale: Some(scale),
            currency,
            unit: None,
        };
        self.yields(ValueType::Decimal, Some(decimal), Value::from(default))
    }

    /// A value point that sets a whole number, `default` unless a rule
    /// says otherwise: days, a count.
    pub fn yields_integer(self, default: i64) -> Self {
        self.yields(ValueType::Integer, None, Value::from(default))
    }

    /// A value point that sets an exact decimal of `scale` places,
    /// `default` (its text, such as `"0"`) unless a rule says otherwise.
    pub fn yields_decimal(self, default: &str, scale: u32) -> Self {
        self.yields_role(default, DecimalRole::Rate, scale, None)
    }

    /// A value point that sets a share of a hundred: a tolerance, an
    /// allowance, a discount.
    pub fn yields_percent(self, default: &str) -> Self {
        self.yields_role(default, DecimalRole::Percent, 6, None)
    }

    /// A value point that sets a quantity of goods.
    pub fn yields_quantity(self, default: &str) -> Self {
        self.yields_role(default, DecimalRole::Quantity, 6, None)
    }

    /// A value point that sets an amount of money, in the currency the
    /// fact `currency_fact` names if any.
    pub fn yields_money(self, default: &str, currency_fact: Option<&str>) -> Self {
        let currency = currency_fact.map(|field| ValueSource::Field {
            field: field.into(),
        });
        self.yields_role(default, DecimalRole::Money, 4, currency)
    }

    /// A value point that sets the price of one unit, or an adjustment to
    /// one, in the currency the fact `currency_fact` names if any.
    pub fn yields_unit_price(self, default: &str, currency_fact: Option<&str>) -> Self {
        let currency = currency_fact.map(|field| ValueSource::Field {
            field: field.into(),
        });
        self.yields_role(default, DecimalRole::UnitPrice, 6, currency)
    }

    /// A value point that sets a text.
    pub fn yields_text(self, default: &str) -> Self {
        self.yields(ValueType::Text, None, Value::from(default))
    }

    /// A value point that sets one of `choices`: a code, a method.
    pub fn yields_choice(self, choices: &[&str], default: &str) -> Self {
        let mut point = self.yields(ValueType::Choice, None, Value::from(default));
        if let Some(spec) = &mut point.value {
            spec.choices = choices.iter().map(|c| c.to_string()).collect();
        }
        point
    }

    /// How the values of several rules that apply make one; the first by
    /// default. Declare the value first.
    pub fn combined_by(mut self, combine: Combine) -> Self {
        if let Some(spec) = &mut self.value {
            spec.combine = combine;
        }
        self
    }

    /// No rule may ask for approval at this point. See
    /// [`PolicyPoint::approvable`].
    pub fn not_approvable(mut self) -> Self {
        self.approvable = false;
        self
    }

    pub fn fact(mut self, name: &str, ty: FactType, description: &str) -> Self {
        self.facts.push(FactMeta {
            name: name.into(),
            label: label_of(name),
            ty,
            description: description.into(),
            decimal: None,
            changes_with_time: false,
        });
        self
    }

    /// The fact declared last depends on the day it is asked. See
    /// [`FactMeta::changes_with_time`].
    pub fn changes_with_time(mut self) -> Self {
        if let Some(fact) = self.facts.last_mut() {
            fact.changes_with_time = true;
        }
        self
    }

    /// The label of the fact declared last. See [`FactMeta::label`].
    pub fn labelled(mut self, label: &str) -> Self {
        if let Some(fact) = self.facts.last_mut() {
            fact.label = label.into();
        }
        self
    }

    fn decimal(mut self, role: DecimalRole, scale: u32, currency: Option<ValueSource>) -> Self {
        if let Some(fact) = self.facts.last_mut() {
            fact.decimal = Some(DecimalMeta {
                role,
                scale: Some(scale),
                currency,
                unit: None,
            });
        }
        self
    }

    /// The fact declared last is an amount of money: in the currency the
    /// fact `currency_fact` names, or, without one, in a currency the facts
    /// do not say.
    pub fn as_money(self, currency_fact: Option<&str>) -> Self {
        let currency = currency_fact.map(|field| ValueSource::Field {
            field: field.into(),
        });
        self.decimal(DecimalRole::Money, 4, currency)
    }

    /// The fact declared last is money in the company's accounting
    /// currency.
    pub fn as_company_money(self) -> Self {
        self.decimal(DecimalRole::Money, 4, Some(ValueSource::Company))
    }

    /// The fact declared last is a price of one unit, in the currency the
    /// fact `currency_fact` names, if any.
    pub fn as_unit_price(self, currency_fact: Option<&str>) -> Self {
        let currency = currency_fact.map(|field| ValueSource::Field {
            field: field.into(),
        });
        self.decimal(DecimalRole::UnitPrice, 6, currency)
    }

    /// The fact declared last is a quantity of goods.
    pub fn as_quantity(self) -> Self {
        self.decimal(DecimalRole::Quantity, 6, None)
    }

    /// The fact declared last is a share of a hundred.
    pub fn as_percent(self) -> Self {
        self.decimal(DecimalRole::Percent, 6, None)
    }

    /// The fact declared last is a factor, such as an exchange rate.
    pub fn as_rate(self) -> Self {
        self.decimal(DecimalRole::Rate, 10, None)
    }

    /// A number fact, the most common kind.
    pub fn number(self, name: &str, description: &str) -> Self {
        self.fact(name, FactType::Number, description)
    }

    /// A text fact.
    pub fn text(self, name: &str, description: &str) -> Self {
        self.fact(name, FactType::Text, description)
    }

    /// A fact that is true or false.
    pub fn boolean(self, name: &str, description: &str) -> Self {
        self.fact(name, FactType::Bool, description)
    }

    /// A list of texts.
    pub fn list(self, name: &str, description: &str) -> Self {
        self.fact(name, FactType::List, description)
    }

    /// With no rule configured, refuse when this condition over `facts`
    /// holds and allow otherwise.
    pub fn refuse_when(mut self, condition: &str) -> Self {
        self.default = PolicyDefault {
            effect: Effect::Refuse,
            condition: Some(condition.into()),
        };
        self
    }

    /// With no rule configured, allow only when this condition over `facts`
    /// holds.
    pub fn allow_when(mut self, condition: &str) -> Self {
        self.default = PolicyDefault {
            effect: Effect::Allow,
            condition: Some(condition.into()),
        };
        self
    }

    /// With no rule configured, always refuse.
    pub fn refuse_by_default(mut self) -> Self {
        self.default = PolicyDefault {
            effect: Effect::Refuse,
            condition: None,
        };
        self
    }

    /// See [`PolicyPoint::refusal`].
    pub fn refusal(mut self, message: &str) -> Self {
        self.refusal = message.into();
        self
    }

    fn fact_names(&self) -> String {
        let names: Vec<&str> = self.facts.iter().map(|f| f.name.as_str()).collect();
        if names.is_empty() {
            "it supplies no facts".into()
        } else {
            format!("its facts are: {}", names.join(", "))
        }
    }

    /// Parse a condition for this point: it may read only the facts the
    /// point declares, and the user.
    fn condition(&self, source: &str) -> Result<Expression> {
        // Kept by the installation, so remembered with the stored rules.
        let expression = Expression::parse_stored(source, &NAMES)?;
        for fact in expression.fields_of("facts") {
            if fact != CUSTOM_FACT && !self.facts.iter().any(|f| f.name == fact) {
                return Err(Error::validation(format!(
                    "expression `{}`: the policy point '{}' supplies no fact '{fact}'; {}",
                    expression.source(),
                    self.name,
                    self.fact_names()
                )));
            }
        }
        Ok(expression)
    }

    /// Checked when the module is registered. An error is a plain text; the
    /// registry says which module it is about.
    pub(crate) fn check(&self) -> std::result::Result<(), String> {
        if let Some(spec) = &self.value {
            self.check_value(spec)?;
        }
        if self.facts.iter().any(|f| f.name == CUSTOM_FACT) {
            return Err(format!(
                "policy point '{}' declares a fact '{CUSTOM_FACT}', which every point has: \
                 the custom fields of its record",
                self.name
            ));
        }
        if let Some(condition) = &self.default.condition {
            let expression = self.condition(condition).map_err(|e| e.to_string())?;
            if !expression.fields_of("user").is_empty()
                || !expression.fields_of("actor").is_empty()
                || expression.fields_of("facts").contains(CUSTOM_FACT)
            {
                return Err(format!(
                    "the default of policy point '{}' must depend on facts only, not on the user",
                    self.name
                ));
            }
        }
        Ok(())
    }

    fn check_value(&self, spec: &ValueSpec) -> std::result::Result<(), String> {
        let name = &self.name;
        if self.default.condition.is_some() || self.default.effect != Effect::Allow {
            return Err(format!(
                "policy point '{name}' sets a value; it has a default value, not a default decision"
            ));
        }
        if spec.combine != Combine::First
            && !matches!(spec.ty, ValueType::Integer | ValueType::Decimal)
        {
            return Err(format!(
                "policy point '{name}' combines its values by {:?}, which only numbers can be",
                spec.combine
            ));
        }
        if spec.ty == ValueType::Choice {
            let distinct: BTreeSet<&String> = spec.choices.iter().collect();
            if spec.choices.is_empty() || distinct.len() != spec.choices.len() {
                return Err(format!(
                    "policy point '{name}' sets a choice, and needs choices, each once"
                ));
            }
        }
        let default = match &spec.default {
            Value::String(text) if spec.ty == ValueType::Decimal => {
                erpcraft_rules::Computed::Number(text.parse::<Decimal>().map_err(|_| {
                    format!("the default of policy point '{name}' is not a decimal: {text}")
                })?)
            }
            Value::String(text) => erpcraft_rules::Computed::Text(text.clone()),
            Value::Number(n) => {
                erpcraft_rules::Computed::Number(Decimal::from(n.as_i64().ok_or("a whole number")?))
            }
            _ => return Err(format!("policy point '{name}' has a default of no use")),
        };
        spec.convert(default)
            .map(|_| ())
            .map_err(|why| format!("the default of policy point '{name}': {why}"))
    }

    /// Parse the value expression of a rule of this value point: like a
    /// condition, it reads only the facts the point declares and the user.
    /// One that is a literal is checked against what the point sets.
    fn value_expression(&self, source: &str) -> Result<Expression> {
        let expression = self.condition(source)?;
        if let (Some(spec), Some(literal)) = (&self.value, expression.literal())
            && !matches!(literal, erpcraft_rules::Computed::Null)
        {
            spec.convert(literal).map_err(|why| {
                Error::validation(format!(
                    "expression `{}`: policy point '{}' {why}",
                    expression.source(),
                    self.name
                ))
            })?;
        }
        Ok(expression)
    }
}

impl ValueSpec {
    /// What an expression worked out, as this point sets it: rounded to
    /// the scale, or refused when of another kind. The reason completes
    /// "policy point 'x' …".
    fn convert(&self, computed: erpcraft_rules::Computed) -> std::result::Result<Value, String> {
        use erpcraft_rules::Computed;
        match (self.ty, computed) {
            (ValueType::Integer, Computed::Number(n)) if n.fract().is_zero() => i64::try_from(n)
                .map(Value::from)
                .map_err(|_| "sets a whole number, and this one is too large".to_string()),
            (ValueType::Integer, Computed::Number(n)) => {
                Err(format!("sets a whole number, not {n}"))
            }
            (ValueType::Decimal, Computed::Number(n)) => {
                let scale = self.decimal.as_ref().and_then(|d| d.scale).unwrap_or(6);
                Ok(Value::from(
                    erpcraft_core::round_money(n, scale).normalize().to_string(),
                ))
            }
            (ValueType::Text, Computed::Text(text)) => Ok(Value::from(text)),
            (ValueType::Choice, Computed::Text(text)) if self.choices.contains(&text) => {
                Ok(Value::from(text))
            }
            (ValueType::Choice, Computed::Text(text)) => Err(format!(
                "sets one of {}, not '{text}'",
                self.choices.join(", ")
            )),
            (ty, other) => Err(format!(
                "sets {}, not {}",
                match ty {
                    ValueType::Integer => "a whole number",
                    ValueType::Decimal => "a number",
                    ValueType::Text => "a text",
                    ValueType::Choice => "a choice, as text",
                },
                other.kind()
            )),
        }
    }
}

/// What a value point set for one set of facts. See [`Policy::value`].
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyValue {
    /// A whole number as a number, a decimal as its text (rounded to the
    /// point's scale), a text or choice as text.
    pub value: Value,
    /// The rules whose values made it, in order; empty when no rule
    /// applied and the point's default stands.
    pub rule_ids: Vec<Uuid>,
}

impl PolicyValue {
    /// The value of a point that sets a number, whole or decimal, exactly.
    pub fn decimal(&self) -> Result<Decimal> {
        match &self.value {
            Value::String(text) => text.parse().ok(),
            Value::Number(n) => n.as_i64().map(Decimal::from),
            _ => None,
        }
        .ok_or_else(|| Error::internal("this policy point does not set a number"))
    }

    /// The value of a point that sets a whole number.
    pub fn integer(&self) -> Result<i64> {
        self.value
            .as_i64()
            .ok_or_else(|| Error::internal("this policy point does not set a whole number"))
    }

    /// The value of a point that sets a text or a choice.
    pub fn text(&self) -> Result<&str> {
        self.value
            .as_str()
            .ok_or_else(|| Error::internal("this policy point does not set a text"))
    }

    /// No rule applied: the value is the point's default.
    pub fn is_default(&self) -> bool {
        self.rule_ids.is_empty()
    }
}

/// The outcome of a policy point for one set of facts.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    Allowed,
    Refused(Refusal),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Refusal {
    /// The message of the rule that refused, if it has one. `None` when
    /// the rule has none or the point's default refused: the module then
    /// says it in its own words, or uses [`PolicyPoint::refusal`].
    pub message: Option<String>,
}

/// A decision and where it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct Ruling {
    pub decision: Decision,
    /// The `policy_rule` that decided. `None`: no rule matched and the
    /// point's default decided.
    pub rule_id: Option<Uuid>,
}

struct LoadedRule {
    id: Uuid,
    effect: Effect,
    /// For a rule that asks for approval: who approves. The rule then
    /// counts as refusing until approval is granted.
    approval: Option<crate::approval::Approvers>,
    /// `None`: always. `Some(Err)`: stored, but no longer valid.
    condition: Option<Result<Expression>>,
    message: Option<String>,
    /// For a rule of a value point: the expression of its value.
    value: Option<Result<Expression>>,
}

/// A policy point with the rules that apply to one company and the acting
/// user, ready to decide any number of times. See [`Ctx::policy`].
pub struct Policy<'r> {
    point: &'r PolicyPoint,
    rules: Vec<LoadedRule>,
    default: Option<Result<Expression>>,
    user: Value,
    actor: Value,
    /// The custom fields of the record the point is about: `facts.custom`.
    custom: Value,
    company_id: Uuid,
    /// Where an approval rule leaves what it needs, and where an approved
    /// run finds what was approved. Shared with the command's context.
    approval: crate::approval::Slot,
}

impl Policy<'_> {
    /// Decide for these facts: an object with every fact the point
    /// declares. A number may be given as a number or as the text of an
    /// exact decimal.
    pub fn evaluate(&self, facts: Value) -> Result<Decision> {
        self.ruling(facts).map(|ruling| ruling.decision)
    }

    /// Like [`Policy::evaluate`], and also says which rule decided. A
    /// ledger that must record why it let something through uses this.
    pub fn ruling(&self, facts: Value) -> Result<Ruling> {
        let point = self.point;
        if point.value.is_some() {
            return Err(Error::internal(format!(
                "policy point '{}' sets a value; ask it with policy_value",
                point.name
            )));
        }
        let (mut facts, shown) = self.facts(facts)?;
        if let Value::Object(map) = &mut facts {
            map.insert(CUSTOM_FACT.into(), self.custom.clone());
        }
        let variables = json!({ "facts": facts, "user": self.user, "actor": self.actor });

        for rule in &self.rules {
            let holds = match &rule.condition {
                None => Ok(true),
                Some(Ok(expression)) => expression.is_true(&variables),
                Some(Err(error)) => Err(Error::validation(error.to_string())),
            };
            let matched = match holds {
                Ok(holds) => holds,
                // Undecidable: an allow rule does not match, a refuse rule does.
                Err(error) => {
                    tracing::warn!(
                        point = %point.name, rule = %rule.id, %error,
                        "a policy rule could not be evaluated; it is taken as {}",
                        if rule.effect == Effect::Refuse { "refusing" } else { "not matching" }
                    );
                    rule.effect == Effect::Refuse || rule.approval.is_some()
                }
            };
            if matched && let Some(approvers) = &rule.approval {
                return self.approval_ruling(rule, approvers, &facts, &shown);
            }
            if matched {
                return Ok(Ruling {
                    decision: match rule.effect {
                        Effect::Allow => Decision::Allowed,
                        Effect::Refuse => Decision::Refused(Refusal {
                            message: rule.message.as_deref().map(|m| fill(m, &shown)),
                        }),
                    },
                    rule_id: Some(rule.id),
                });
            }
        }

        let effect = match &self.default {
            None => point.default.effect,
            Some(Ok(expression)) => match expression.is_true(&variables) {
                Ok(true) => point.default.effect,
                Ok(false) => point.default.effect.opposite(),
                Err(error) => {
                    tracing::warn!(point = %point.name, %error, "the default of a policy point could not be evaluated; it refuses");
                    Effect::Refuse
                }
            },
            Some(Err(_)) => Effect::Refuse,
        };
        Ok(Ruling {
            decision: match effect {
                Effect::Allow => Decision::Allowed,
                Effect::Refuse => Decision::Refused(Refusal { message: None }),
            },
            rule_id: None,
        })
    }

    /// A rule that asks for approval decided. With approval granted for
    /// this point and these very facts (the run of an approved request),
    /// it allows. Otherwise what is needed is left in the slot and the
    /// command stops with an error the command executor turns into an
    /// approval request; approval given for other facts is stale.
    fn approval_ruling(
        &self,
        rule: &LoadedRule,
        approvers: &crate::approval::Approvers,
        facts: &Value,
        shown: &[(String, String)],
    ) -> Result<Ruling> {
        let point = self.point;
        let mut slot = self.approval.lock();
        // Facts that depend on the day are left out of the comparison: an
        // approval asked one day and given the next still holds for them.
        let lasting = |facts: &Value| {
            let mut facts = facts.clone();
            if let Some(map) = facts.as_object_mut() {
                for fact in point.facts.iter().filter(|f| f.changes_with_time) {
                    map.remove(&fact.name);
                }
            }
            facts
        };
        if let Some(granted) = &slot.granted {
            // The run of an approved request: allowed for exactly what was
            // approved, at each point that asked.
            let approved = granted
                .asks
                .iter()
                .any(|(name, granted)| *name == point.name && lasting(granted) == lasting(facts));
            if approved {
                return Ok(Ruling {
                    decision: Decision::Allowed,
                    rule_id: Some(rule.id),
                });
            }
            slot.stale = true;
            return Err(Error::state(format!(
                "the approval was not given for these facts at '{}': what it was about has \
                 changed since, so the approval no longer applies",
                point.name
            )));
        }
        let message = rule.message.as_deref().map(|m| fill(m, shown));
        let known = slot
            .needed
            .iter()
            .any(|n| n.point == point.name && n.facts == *facts);
        if !known {
            slot.needed.push(crate::approval::Needed {
                point: point.name.clone(),
                rule_id: rule.id,
                company_id: self.company_id,
                facts: facts.clone(),
                shown: shown.to_vec(),
                message: message.clone(),
                approvers: approvers.clone(),
            });
        }
        // Trying the command to learn every point that asks: go on. The
        // executor rolls it all back and keeps the request.
        if slot.collecting {
            return Ok(Ruling {
                decision: Decision::Allowed,
                rule_id: Some(rule.id),
            });
        }
        Err(Error::conflict(format!(
            "this needs approval{}",
            message.map(|m| format!(": {m}")).unwrap_or_default()
        )))
    }

    /// The value a value point sets for these facts: an object with every
    /// fact the point declares, as for [`Policy::evaluate`].
    ///
    /// The active rules (effect `value`) are looked at in order, as for a
    /// decision. A rule applies when its condition holds and its value
    /// expression does not work out to `null` (so `facts.grade == 'A' ?
    /// 1.5 : null` applies only to grade A). With [`Combine::First`], the
    /// default, the first rule that applies sets the value; with `Min`,
    /// `Max` or `Sum` every rule that applies counts. With none, the
    /// point's default stands.
    ///
    /// **Exact.** Conditions and values here are worked out with exact
    /// decimals, never floating-point numbers: a number fact given as the
    /// text of a decimal is read as that decimal, whatever its length, and
    /// a literal such as `1.05` is the decimal it reads as. A decimal value
    /// is then rounded to the point's scale, half away from zero.
    ///
    /// **Nothing undecidable is guessed.** A rule whose condition or value
    /// cannot be worked out, or whose value is of the wrong kind (a text
    /// where a number is set, a choice that is not one), is an error: the
    /// command stops and says which rule, rather than go on with a value
    /// the company did not mean.
    pub fn value(&self, facts: Value) -> Result<PolicyValue> {
        let point = self.point;
        let spec = point.value.as_ref().ok_or_else(|| {
            Error::internal(format!(
                "policy point '{}' decides; it does not set a value",
                point.name
            ))
        })?;
        let (mut exact, decimal_text) = self.exact_facts(&facts)?;
        self.facts(facts)?;
        if let Value::Object(map) = &mut exact {
            map.insert(CUSTOM_FACT.into(), self.custom.clone());
        }
        let variables = json!({ "facts": exact, "user": self.user, "actor": self.actor });
        let broken = |rule: &LoadedRule, why: String| {
            tracing::warn!(point = %point.name, rule = %rule.id, %why, "a value policy rule could not be worked out");
            Error::validation(format!(
                "the policy rule {} of '{}' could not be worked out, so nothing was done: {why}",
                rule.id, point.name
            ))
        };
        let mut found: Vec<(Uuid, Value)> = vec![];
        for rule in &self.rules {
            let holds = match &rule.condition {
                None => true,
                Some(Ok(expression)) => expression
                    .holds_exactly(&variables, &decimal_text)
                    .map_err(|e| broken(rule, e.to_string()))?,
                Some(Err(error)) => return Err(broken(rule, error.to_string())),
            };
            if !holds {
                continue;
            }
            let computed = match &rule.value {
                Some(Ok(expression)) => expression
                    .compute(&variables, &decimal_text)
                    .map_err(|e| broken(rule, e.to_string()))?,
                Some(Err(error)) => return Err(broken(rule, error.to_string())),
                None => return Err(broken(rule, "it has no value".into())),
            };
            if computed == erpcraft_rules::Computed::Null {
                continue;
            }
            let value = spec
                .convert(computed)
                .map_err(|why| broken(rule, format!("policy point '{}' {why}", point.name)))?;
            found.push((rule.id, value));
            if spec.combine == Combine::First {
                break;
            }
        }
        if found.is_empty() {
            return Ok(PolicyValue {
                value: spec.default.clone(),
                rule_ids: vec![],
            });
        }
        let rule_ids = found.iter().map(|(id, _)| *id).collect();
        let value = match spec.combine {
            Combine::First => found.swap_remove(0).1,
            combine => {
                let numbers = found
                    .iter()
                    .map(|(_, v)| {
                        PolicyValue {
                            value: v.clone(),
                            rule_ids: vec![],
                        }
                        .decimal()
                    })
                    .collect::<Result<Vec<Decimal>>>()?;
                let combined = match combine {
                    Combine::Min => numbers.into_iter().min(),
                    Combine::Max => numbers.into_iter().max(),
                    _ => numbers
                        .into_iter()
                        .try_fold(Decimal::ZERO, |sum, n| sum.checked_add(n)),
                }
                .ok_or_else(|| {
                    Error::validation("the values of the policy rules add up to too much")
                })?;
                spec.convert(erpcraft_rules::Computed::Number(combined))
                    .map_err(Error::validation)?
            }
        };
        Ok(PolicyValue { value, rule_ids })
    }

    /// The facts as a value point's expressions see them: a number given
    /// as the text of a decimal stays that text, named in the second part
    /// so that it is read as the decimal it is.
    fn exact_facts(&self, facts: &Value) -> Result<(Value, Vec<String>)> {
        let mut exact = Map::new();
        let mut decimal_text = vec![];
        if let Value::Object(given) = facts {
            for fact in &self.point.facts {
                if let Some(value) = given.get(&fact.name) {
                    if fact.ty == FactType::Number && value.is_string() {
                        decimal_text.push(format!("facts.{}", fact.name));
                    }
                    exact.insert(fact.name.clone(), value.clone());
                }
            }
        }
        Ok((Value::Object(exact), decimal_text))
    }

    /// Decide, and turn a refusal into an error in plain words: the rule's
    /// message, or else the point's own.
    pub fn decide(&self, facts: Value) -> Result<()> {
        match self.evaluate(facts)? {
            Decision::Allowed => Ok(()),
            Decision::Refused(refusal) => Err(Error::validation(
                refusal
                    .message
                    .unwrap_or_else(|| self.point.refusal.clone()),
            )),
        }
    }

    /// The facts as conditions see them, and as messages show them. The
    /// module must supply exactly what the point declares; anything else is
    /// a mistake in the module, not in the request.
    fn facts(&self, facts: Value) -> Result<(Value, Vec<(String, String)>)> {
        let point = self.point;
        let wrong = |why: String| Error::internal(format!("policy point '{}': {why}", point.name));
        let Value::Object(mut given) = facts else {
            return Err(wrong("the facts must be an object".into()));
        };
        let mut seen = Map::new();
        let mut shown = vec![];
        for fact in &point.facts {
            let value = given
                .remove(&fact.name)
                .ok_or_else(|| wrong(format!("the fact '{}' was not supplied", fact.name)))?;
            let text = match &value {
                Value::String(text) => text.clone(),
                Value::Array(items) => items
                    .iter()
                    .map(|item| match item {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
                other => other.to_string(),
            };
            let value = match (fact.ty, value) {
                (FactType::Number, Value::Number(n)) => Value::Number(n),
                (FactType::Number, Value::String(text)) => text
                    .parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .map(Value::from)
                    .ok_or_else(|| wrong(format!("the fact '{}' is not a number", fact.name)))?,
                (FactType::Text, Value::String(text)) => Value::String(text),
                (FactType::Bool, Value::Bool(b)) => Value::Bool(b),
                (FactType::List, Value::Array(items)) if items.iter().all(Value::is_string) => {
                    Value::Array(items)
                }
                _ => {
                    return Err(wrong(format!(
                        "the fact '{}' is not of its declared type",
                        fact.name
                    )));
                }
            };
            seen.insert(fact.name.clone(), value);
            shown.push((fact.name.clone(), text));
        }
        if let Some(extra) = given.keys().next() {
            return Err(wrong(format!("the fact '{extra}' is not declared")));
        }
        Ok((Value::Object(seen), shown))
    }
}

/// A policy rule as read.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct RuleRow {
    point: String,
    id: Uuid,
    effect: String,
    condition: Option<String>,
    message: Option<String>,
    approver_role_id: Option<Uuid>,
    approver_permission: Option<String>,
    approvals_needed: i32,
    approval_days: i32,
    value: Option<String>,
}

/// The active rules of each company asked about within one command, in
/// the order they are tried. A command that changes policy rules and then
/// asks a point would see the rules as they were when first read; no
/// command does that.
pub(crate) type RuleCache = std::collections::HashMap<Uuid, Vec<RuleRow>>;

/// Put facts into a message: `{over_percent}` becomes the fact's value.
fn fill(message: &str, facts: &[(String, String)]) -> String {
    let mut filled = message.to_owned();
    for (name, value) in facts {
        filled = filled.replace(&format!("{{{name}}}"), value);
    }
    filled
}

impl<'a> Ctx<'a> {
    /// Load a policy point with the rules that apply to `company_id`: the
    /// company's own and those for all companies. Use it to decide for
    /// several lines of one document without reading the rules each time.
    pub async fn policy(&mut self, point: &str, company_id: Uuid) -> Result<Policy<'a>> {
        let point = self.kernel.registry().policy(point)?;
        if !self.policy_rules.contains_key(&company_id) {
            let all: Vec<RuleRow> = sqlx::query_as(
                "SELECT point, id, effect, condition, message, approver_role_id,
                        approver_permission, approvals_needed, approval_days, value
                 FROM policy_rule
                 WHERE active AND (company_id = $1 OR company_id IS NULL)
                 ORDER BY priority, (company_id IS NULL), created_at, id",
            )
            .bind(company_id)
            .fetch_all(&mut *self.conn)
            .await?;
            self.policy_rules.insert(company_id, all);
        }
        let rules = self.policy_rules[&company_id]
            .iter()
            .filter(|row| row.point == point.name)
            // A value point reads only rules that set a value, a deciding
            // point only rules that decide.
            .filter(|row| (row.effect == "value") == point.value.is_some())
            .map(|row| LoadedRule {
                id: row.id,
                // The table allows nothing else; anything else refuses.
                effect: if row.effect == "allow" {
                    Effect::Allow
                } else {
                    Effect::Refuse
                },
                approval: (row.effect == "approve" && point.approvable).then(|| {
                    crate::approval::Approvers {
                        role_id: row.approver_role_id,
                        permission: row.approver_permission.clone(),
                        needed: row.approvals_needed,
                        days: row.approval_days,
                    }
                }),
                condition: row
                    .condition
                    .as_deref()
                    .map(|source| point.condition(source)),
                message: row.message.clone().filter(|m| !m.trim().is_empty()),
                value: row
                    .value
                    .as_deref()
                    .map(|source| point.value_expression(source)),
            })
            .collect();
        Ok(Policy {
            point,
            rules,
            default: point
                .default
                .condition
                .as_deref()
                .map(|source| point.condition(source)),
            custom: self.policy_custom(&point.name).await?,
            user: self.actor.rule_user(),
            actor: self.actor.rule_actor(),
            company_id,
            approval: self.approval.clone(),
        })
    }

    /// What a point's rules read as `facts.custom`: the custom fields the
    /// user may read of the record of the point's subject
    /// (`purchase_receipt` for `purchase_receipt.over_receipt`) that the
    /// command touched, when it touched exactly one. Without one `{}`: a
    /// condition that reads a field of it cannot be decided, which loosens
    /// nothing.
    async fn policy_custom(&mut self, point: &str) -> Result<Value> {
        let Some((resource, _)) = point.split_once('.') else {
            return Ok(json!({}));
        };
        // A record of a type defined at runtime: the one the command touched.
        if resource == crate::record_type::RESOURCE {
            return crate::record_type::policy_custom(self).await;
        }
        let defs = crate::custom_field::defs(self.kernel, &mut *self.conn).await?;
        if defs.shown(resource, None).is_empty() {
            return Ok(json!({}));
        }
        let ids: Vec<Uuid> = self
            .touched
            .iter()
            .filter(|(r, _)| r == resource)
            .map(|(_, id)| *id)
            .collect();
        let [id] = ids.as_slice() else {
            return Ok(json!({}));
        };
        let registry = self.kernel.registry();
        let custom = if registry.entity(resource).is_ok() {
            match crate::entity::get(self, resource, *id).await {
                Ok(row) => row.get(crate::custom_field::KEY).cloned(),
                Err(Error::NotFound(_) | Error::Forbidden(_)) => None,
                Err(error) => return Err(error),
            }
        } else if registry.doc_type(resource).is_ok() {
            match crate::document::header(self, resource, *id).await {
                Ok(mut doc) => {
                    crate::document::redact_summaries(self, &mut [&mut doc]).await?;
                    Some(doc.custom)
                }
                Err(Error::NotFound(_) | Error::Forbidden(_)) => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        Ok(match custom {
            Some(custom @ Value::Object(_)) => custom,
            _ => json!({}),
        })
    }

    /// Ask a policy point whether what is about to happen may happen in
    /// `company_id`. `facts` is an object with every fact the point
    /// declares. A refusal is a validation error carrying the message of
    /// the rule that refused, or else the point's own.
    pub async fn decide(&mut self, point: &str, company_id: Uuid, facts: Value) -> Result<()> {
        self.policy(point, company_id).await?.decide(facts)
    }

    /// Ask a value point what it sets in `company_id` for these facts: see
    /// [`Policy::value`]. To ask for several lines, load it once with
    /// [`Ctx::policy`] and call `value` for each.
    pub async fn policy_value(
        &mut self,
        point: &str,
        company_id: Uuid,
        facts: Value,
    ) -> Result<PolicyValue> {
        self.policy(point, company_id).await?.value(facts)
    }
}

/// The policy point asked for every posting, in every module: may a
/// posting carry this date? The kernel declares it, because every posting
/// is opened by [`create_posting`](crate::document::create_posting) or
/// [`reverse_posting`](crate::document::reverse_posting).
pub const POSTING_DATE: &str = "posting.date";

/// The policy point asked before a service principal runs any command that
/// changes something, whatever the command. The kernel declares it, and
/// the command executor asks it (see `command::run_handler`).
pub const SERVICE_COMMAND: &str = "service.command";

pub(crate) fn kernel_points() -> Vec<PolicyPoint> {
    vec![
        PolicyPoint::new(
            SERVICE_COMMAND,
            "Asked before a service principal (a program signing in with a token) runs any \
             command that changes something, in every module. Unless configured otherwise it \
             is allowed. A rule can refuse what a client should not do, or send it for a \
             person's approval, for example when `actor.code == 'shop' && facts.action == \
             'post'`. Asked for the company in the input's company_id (or data.company_id); \
             without one, only rules for all companies apply, and such a command cannot be \
             sent for approval.",
        )
        .text("command", "The command, such as sales_order.create")
        .text(
            "resource",
            "What the command acts on, such as sales_order or warehouse",
        )
        .text(
            "action",
            "The last part of the command's name, such as create, update or post",
        )
        .refusal("this client may not run this command"),
        PolicyPoint::new(
            POSTING_DATE,
            "Asked for every posting a document makes, in every module, and for every reversal: \
             may the posting carry this date? Unless configured otherwise any date is accepted \
             (a closed fiscal period still refuses it, whatever the policy says). A company that \
             wants to catch typing mistakes refuses dates far from today, for example when \
             `facts.days_from_today > 7 || facts.days_from_today < -60`, perhaps letting \
             reversals or one document type through. Today is the date in UTC.",
        )
        .number(
            "days_from_today",
            "The posting date minus today, in days: negative for a date in the past, positive \
             for one in the future",
        )
        .changes_with_time()
        .text(
            "doc_type",
            "The type of the document that posts, such as journal_entry or sales_invoice",
        )
        .text("posting_date", "The posting date, written as 2026-03-15")
        .boolean("reversal", "Whether the posting reverses an earlier one")
        .refusal("this posting date is not accepted"),
    ]
}

/// Ask [`POSTING_DATE`] about a posting `company_id` is about to make.
pub(crate) async fn check_posting_date(
    ctx: &mut Ctx<'_>,
    company_id: Uuid,
    doc_type: &str,
    posting_date: chrono::NaiveDate,
    reversal: bool,
) -> Result<()> {
    let today = chrono::Utc::now().date_naive();
    let facts = json!({
        "days_from_today": (posting_date - today).num_days(),
        "doc_type": doc_type,
        "posting_date": posting_date.to_string(),
        "reversal": reversal,
    });
    ctx.decide(POSTING_DATE, company_id, facts).await
}

/// Check a `policy_rule` when it is saved, so that a stored rule can always
/// be evaluated: its point exists, and its condition parses and reads only
/// the facts that point supplies.
pub(crate) fn validate_rule(registry: &Registry, data: &Map<String, Value>) -> Result<()> {
    let point = data.get("point").and_then(Value::as_str);
    let condition = data.get("condition");
    let value = data.get("value").filter(|v| !v.is_null());
    // Whether a rule decides or sets a value is its point's to say. An
    // effect is changed only with the point it is checked against; a rule
    // put on a value point without its effect must send its value, which
    // the table holds to effect `value`; and `check_rule_write` keeps a
    // stored value rule from moving to another point without its effect.
    // So a value rule never lands on a point that decides, nor the reverse.
    let effect = data.get("effect").filter(|v| !v.is_null());
    if point.is_none() && effect.is_some() {
        return Err(Error::validation(
            "send 'point' together with 'effect', so that the effect can be checked against \
             that policy point",
        )
        .with_field("point"));
    }
    if let Some(name) = point
        && effect.is_none()
        && value.is_none()
        && registry.policy(name).is_ok_and(|p| p.value.is_some())
    {
        return Err(Error::validation(format!(
            "policy point '{name}' sets a value: send 'effect' value and the 'value' with it"
        ))
        .with_field("effect"));
    }
    if point.is_none() && value.is_some() {
        return Err(Error::validation(
            "send 'point' together with 'value', so that the value can be checked against the \
             facts of that policy point",
        )
        .with_field("point"));
    }
    // The condition is checked against the point's facts, and only the
    // fields sent are known here, so the two travel together.
    match (point, condition) {
        (None, None) => return Ok(()),
        (None, Some(Value::Null)) => return Ok(()),
        (None, Some(_)) => {
            return Err(Error::validation(
                "send 'point' together with 'condition', so that the condition can be checked \
                 against the facts of that policy point",
            )
            .with_field("point"));
        }
        (Some(_), None) => {
            return Err(Error::validation(
                "send 'condition' together with 'point': an expression over facts and user, or \
                 null for a rule that always applies",
            )
            .with_field("condition"));
        }
        (Some(_), Some(_)) => {}
    }
    let (Some(name), Some(condition)) = (point, condition) else {
        return Ok(());
    };
    let point = registry.policy(name).map_err(|_| {
        let known: BTreeSet<&str> = registry.policies().map(|p| p.name.as_str()).collect();
        Error::validation(format!(
            "there is no policy point '{name}'; the policy points are: {}",
            known.into_iter().collect::<Vec<_>>().join(", ")
        ))
        .with_field("point")
    })?;
    check_value_rule(point, data.get("effect").and_then(Value::as_str), value)?;
    if data.get("effect").and_then(Value::as_str) == Some("approve") {
        if !point.approvable {
            return Err(Error::validation(format!(
                "policy point '{}' cannot ask for approval: a ledger checks the rule that \
                 allows it",
                point.name
            ))
            .with_field("effect"));
        }
        let named = |field: &str| data.get(field).is_some_and(|v| !v.is_null());
        if !named("approver_role_id") && !named("approver_permission") {
            return Err(Error::validation(
                "a rule that asks for approval says who approves: approver_role_id, \
                 approver_permission, or both",
            )
            .with_field("approver_role_id"));
        }
    }
    match condition {
        Value::Null => Ok(()),
        Value::String(source) => point
            .condition(source)
            .map(|_| ())
            .map_err(|error| error.with_field("condition")),
        _ => Err(
            Error::validation("'condition' must be an expression as text, or null")
                .with_field("condition"),
        ),
    }
}

/// The other half of [`validate_rule`], with the rule as stored: a value
/// rule moved to another point says its effect again, so that it is
/// checked against the point it moves to.
pub(crate) fn check_rule_write(
    _actor: &crate::Actor,
    current: Option<&Value>,
    data: &Map<String, Value>,
) -> Result<()> {
    let Some(current) = current else {
        return Ok(());
    };
    let moved = data
        .get("point")
        .and_then(Value::as_str)
        .is_some_and(|point| current.get("point").and_then(Value::as_str) != Some(point));
    let restated = data.get("effect").is_some_and(|e| !e.is_null());
    if moved && !restated && current.get("effect").and_then(Value::as_str) == Some("value") {
        return Err(Error::validation(
            "this rule sets a value: moved to another policy point, it says its 'effect' again, \
             so that it is checked against that point",
        )
        .with_field("effect"));
    }
    Ok(())
}

/// Check what a rule sends of effect and value against its point: a value
/// point's rules set a value, other points' rules decide.
fn check_value_rule(
    point: &PolicyPoint,
    effect: Option<&str>,
    value: Option<&Value>,
) -> Result<()> {
    match (&point.value, effect) {
        (Some(_), Some(effect)) if effect != "value" => {
            return Err(Error::validation(format!(
                "policy point '{}' sets a value: its rules have effect value, and say the value \
                 in 'value'",
                point.name
            ))
            .with_field("effect"));
        }
        (None, Some("value")) => {
            return Err(Error::validation(format!(
                "policy point '{}' decides; its rules allow, refuse or approve, and set no value",
                point.name
            ))
            .with_field("effect"));
        }
        (Some(_), Some(_)) if value.is_none() => {
            return Err(Error::validation(
                "a rule that sets a value says it in 'value': an expression over facts and user, \
                 such as 2.5 or facts.ordered * 0.02",
            )
            .with_field("value"));
        }
        _ => {}
    }
    match value {
        None => Ok(()),
        Some(_) if point.value.is_none() => Err(Error::validation(format!(
            "policy point '{}' decides; its rules set no value",
            point.name
        ))
        .with_field("value")),
        Some(Value::String(source)) => point
            .value_expression(source)
            .map(|_| ())
            .map_err(|error| error.with_field("value")),
        Some(_) => Err(
            Error::validation("'value' must be an expression as text, such as \"2.5\"")
                .with_field("value"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_shows_the_facts_it_names() {
        let facts = vec![
            ("over_percent".to_owned(), "6".to_owned()),
            ("ordered".to_owned(), "100".to_owned()),
        ];
        assert_eq!(
            fill(
                "{over_percent}% over the {ordered} ordered; {other}",
                &facts
            ),
            "6% over the 100 ordered; {other}"
        );
    }

    #[test]
    fn a_point_checks_its_own_default() {
        let point = PolicyPoint::new("receipt.over", "Over-receipt")
            .number("over_by", "By how much")
            .as_quantity();
        assert!(
            point
                .clone()
                .refuse_when("facts.over_by > 0")
                .check()
                .is_ok()
        );
        let error = point
            .clone()
            .refuse_when("facts.nope > 0")
            .check()
            .unwrap_err();
        assert!(
            error.contains("supplies no fact 'nope'; its facts are: over_by"),
            "{error}"
        );
        assert!(
            point
                .clone()
                .refuse_when("facts.over_by >")
                .check()
                .is_err()
        );
        assert!(point.refuse_when("user.is_manager").check().is_err());
    }
}
