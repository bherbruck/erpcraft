//! `formulation.solve` and `formulation.save_as_bill`.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use chrono::NaiveDate;
use erpcraft_kernel::{
    Command, CommandSpec, Ctx, Decimal, Error, JsonSchema, Result, async_trait, new_id, schemars,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::solver::{self, Limit, Outcome};
use crate::{SAVE, SOLVE, call, call_keyed};

// ------------------------------------------------------------------ input

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PropertyLimitInput {
    /// The item property's code.
    property: String,
    /// The least the mix may have; no minimum when omitted.
    min: Option<Decimal>,
    /// The most the mix may have; no maximum when omitted.
    max: Option<Decimal>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpecInput {
    /// The product the mix makes; the specification's when omitted.
    item_id: Option<Uuid>,
    /// How much one batch makes, in the product's stock unit; the
    /// specification's (else 1) when omitted.
    batch_size: Option<Decimal>,
    /// Limits on the properties of the mix. With spec_id, a limit here
    /// replaces the specification's for the same property, and adds one
    /// it lacks.
    #[serde(default)]
    properties: Vec<PropertyLimitInput>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CandidateInput {
    /// The ingredient.
    item_id: Uuid,
    /// Its cost per stock unit; its current average cost in the company
    /// (at the site or warehouse, if given) when omitted.
    cost: Option<Decimal>,
    /// Its values of properties by code, in place of the values recorded
    /// for it.
    #[serde(default)]
    properties: BTreeMap<String, Decimal>,
    /// The least share of the batch (0 to 1); the specification's when
    /// omitted.
    min_share: Option<Decimal>,
    /// The most share of the batch (0 to 1); the specification's when
    /// omitted.
    max_share: Option<Decimal>,
    /// The least quantity in one batch; the specification's when omitted.
    min_qty: Option<Decimal>,
    /// The most quantity in one batch; the specification's when omitted.
    max_qty: Option<Decimal>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SolveInput {
    /// The company whose costs are used.
    company_id: Uuid,
    /// The recipe specification to meet.
    spec_id: Option<Uuid>,
    /// A specification given here, or changes to spec_id's: batch size and
    /// property limits. One of spec_id and spec is needed.
    spec: Option<SpecInput>,
    /// The ingredients that may go in, with their cost and limits. When
    /// omitted, the specification's ingredients. An ingredient the
    /// specification requires (a least share or quantity) is added when
    /// left out.
    #[serde(default)]
    ingredients: Vec<CandidateInput>,
    /// The site whose current costs are used.
    site_id: Option<Uuid>,
    /// The warehouse whose current costs are used.
    warehouse_id: Option<Uuid>,
    /// The day the property values are taken on; today when omitted.
    on: Option<NaiveDate>,
}

// ----------------------------------------------------------------- output

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct IngredientResult {
    pub item_id: Uuid,
    pub item_code: Option<String>,
    /// Per stock unit.
    pub cost: Decimal,
    /// given or current.
    pub cost_source: String,
    pub min_share: Decimal,
    pub max_share: Decimal,
    /// Its share of the batch; null when there is no mix.
    pub share: Option<Decimal>,
    /// Its quantity in one batch; null when there is no mix.
    pub qty: Option<Decimal>,
    /// How much its cost would have to fall before more of it went in
    /// (positive), or rise before less did (negative), per unit of mix;
    /// zero between its limits.
    pub reduced_cost: Option<Decimal>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct PropertyResult {
    pub property: String,
    pub name: Option<String>,
    pub unit: Option<String>,
    pub min: Option<Decimal>,
    pub max: Option<Decimal>,
    /// What the mix comes to; null when there is no mix.
    pub value: Option<Decimal>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LimitRef {
    /// property or ingredient.
    pub kind: String,
    /// min or max.
    pub bound: String,
    pub property: Option<String>,
    pub item_id: Option<Uuid>,
    /// The limit: a property's value, or an ingredient's share.
    pub limit: Decimal,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct BindingResult {
    #[serde(flatten)]
    pub limit: LimitRef,
    /// What the mix would cost more per unit for one unit more of the
    /// limit (a minimum raised, a maximum lowered; for an ingredient, a
    /// whole share). Null when the solver gives none.
    pub shadow_price: Option<Decimal>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct RelaxationResult {
    #[serde(flatten)]
    pub limit: LimitRef,
    /// How far the limit must give (a minimum down, a maximum up) for a
    /// mix to exist.
    pub relax_by: Decimal,
    pub explanation: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MissingValue {
    pub item_id: Uuid,
    pub property: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SolveOutput {
    /// Whether a mix meets every limit.
    pub feasible: bool,
    pub spec_id: Option<Uuid>,
    pub item_id: Option<Uuid>,
    pub batch_size: Decimal,
    /// The day the property values are of.
    pub on: NaiveDate,
    /// The cost of one unit of the mix.
    pub unit_cost: Option<Decimal>,
    /// The cost of one batch.
    pub batch_cost: Option<Decimal>,
    pub ingredients: Vec<IngredientResult>,
    pub properties: Vec<PropertyResult>,
    /// The limits that hold the mix where it is.
    pub binding: Vec<BindingResult>,
    /// When no mix exists: the limits that conflict, and how far each must
    /// give.
    pub relaxation: Vec<RelaxationResult>,
    /// Property values no ingredient has recorded by then: taken as zero.
    pub missing_values: Vec<MissingValue>,
}

// --------------------------------------------------------------- numbers

fn to_f64(value: Decimal) -> f64 {
    value.to_string().parse().unwrap_or(0.0)
}

fn to_decimal(value: f64) -> Decimal {
    if !value.is_finite() {
        return Decimal::ZERO;
    }
    Decimal::from_str(&format!("{value:.6}"))
        .unwrap_or_default()
        .normalize()
}

fn uuid_of(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|v| Uuid::parse_str(v).ok())
}

fn decimal_of(value: &Value) -> Option<Decimal> {
    match value {
        Value::String(text) => Decimal::from_str(text).ok(),
        Value::Number(number) => Decimal::from_str(&number.to_string()).ok(),
        _ => None,
    }
}

// ------------------------------------------------------------ the problem

struct Candidate {
    item_id: Uuid,
    code: Option<String>,
    cost: Option<Decimal>,
    values: BTreeMap<String, Decimal>,
    min_share: Option<Decimal>,
    max_share: Option<Decimal>,
    min_qty: Option<Decimal>,
    max_qty: Option<Decimal>,
}

struct PropertyLimit {
    code: String,
    name: Option<String>,
    unit: Option<String>,
    min: Option<Decimal>,
    max: Option<Decimal>,
}

/// Read the specification, the candidates' costs and property values, and
/// solve.
async fn solve(ctx: &mut Ctx<'_>, input: &SolveInput) -> Result<SolveOutput> {
    ctx.require(SOLVE, input.company_id)?;
    if input.spec_id.is_none() && input.spec.is_none() {
        return Err(Error::field(
            "spec_id",
            "name a specification, or give one in spec",
        ));
    }
    let mut item_id = None;
    let mut batch_size = Decimal::ONE;
    let mut limits: Vec<PropertyLimit> = vec![];
    let mut candidates: Vec<Candidate> = vec![];
    if let Some(spec_id) = input.spec_id {
        let spec = call(ctx, "recipe_spec.get", json!({ "id": spec_id }), false)
            .await
            .map_err(|e| match e {
                Error::NotFound(_) => Error::field("spec_id", "no such recipe specification"),
                other => other,
            })?;
        item_id = uuid_of(&spec["item_id"]);
        batch_size = decimal_of(&spec["batch_size"]).unwrap_or(Decimal::ONE);
        for limit in spec["properties"].as_array().into_iter().flatten() {
            limits.push(PropertyLimit {
                code: limit["code"].as_str().unwrap_or_default().to_owned(),
                name: limit["name"].as_str().map(str::to_owned),
                unit: limit["unit"].as_str().map(str::to_owned),
                min: decimal_of(&limit["min_value"]),
                max: decimal_of(&limit["max_value"]),
            });
        }
        for limit in spec["ingredients"].as_array().into_iter().flatten() {
            let Some(item) = uuid_of(&limit["item_id"]) else {
                continue;
            };
            candidates.push(Candidate {
                item_id: item,
                code: limit["item_code"].as_str().map(str::to_owned),
                cost: None,
                values: BTreeMap::new(),
                min_share: decimal_of(&limit["min_share"]),
                max_share: decimal_of(&limit["max_share"]),
                min_qty: decimal_of(&limit["min_qty"]),
                max_qty: decimal_of(&limit["max_qty"]),
            });
        }
    }
    if let Some(spec) = &input.spec {
        item_id = spec.item_id.or(item_id);
        if let Some(size) = spec.batch_size {
            batch_size = size;
        }
        for given in &spec.properties {
            let code = given.property.trim().to_owned();
            if let (Some(min), Some(max)) = (given.min, given.max)
                && min > max
            {
                return Err(Error::field(
                    "spec",
                    format!("the minimum of {code} is more than its maximum"),
                ));
            }
            match limits.iter_mut().find(|l| l.code == code) {
                Some(limit) => {
                    limit.min = given.min;
                    limit.max = given.max;
                }
                None => limits.push(PropertyLimit {
                    code,
                    name: None,
                    unit: None,
                    min: given.min,
                    max: given.max,
                }),
            }
        }
    }
    if batch_size <= Decimal::ZERO {
        return Err(Error::field(
            "spec",
            "the batch size must be more than zero",
        ));
    }
    // The ingredients given replace the specification's, keeping its
    // limits where they say none; one it requires is added.
    if !input.ingredients.is_empty() {
        let from_spec = std::mem::take(&mut candidates);
        let mut seen = BTreeSet::new();
        for (index, given) in input.ingredients.iter().enumerate() {
            if !seen.insert(given.item_id) {
                return Err(Error::line(
                    "ingredients",
                    index + 1,
                    Some("item_id"),
                    "the ingredient is listed twice",
                ));
            }
            let spec = from_spec.iter().find(|c| c.item_id == given.item_id);
            candidates.push(Candidate {
                item_id: given.item_id,
                code: spec.and_then(|s| s.code.clone()),
                cost: given.cost,
                values: given
                    .properties
                    .iter()
                    .map(|(k, v)| (k.trim().to_owned(), *v))
                    .collect(),
                min_share: given.min_share.or(spec.and_then(|s| s.min_share)),
                max_share: given.max_share.or(spec.and_then(|s| s.max_share)),
                min_qty: given.min_qty.or(spec.and_then(|s| s.min_qty)),
                max_qty: given.max_qty.or(spec.and_then(|s| s.max_qty)),
            });
        }
        for required in from_spec {
            let needed = required.min_share.is_some_and(|s| s > Decimal::ZERO)
                || required.min_qty.is_some_and(|q| q > Decimal::ZERO);
            if needed && !seen.contains(&required.item_id) {
                candidates.push(required);
            }
        }
    }
    if candidates.is_empty() {
        return Err(Error::field(
            "ingredients",
            "give the ingredients that may go in, or a specification that lists them",
        ));
    }
    if candidates.len() > 500 {
        return Err(Error::field("ingredients", "at most 500 ingredients"));
    }
    if item_id.is_some_and(|product| candidates.iter().any(|c| c.item_id == product)) {
        return Err(Error::field(
            "ingredients",
            "the product cannot be one of its own ingredients",
        ));
    }
    // Every ingredient is one the caller may read.
    for candidate in candidates.iter_mut().filter(|c| c.code.is_none()) {
        let item = erpcraft_kernel::entity::get(ctx, "item", candidate.item_id)
            .await
            .map_err(|_| Error::field("ingredients", "no such item"))?;
        candidate.code = item["code"].as_str().map(str::to_owned);
    }

    // Current costs, where none is given: what the company's stock is
    // worth per unit, at the site or warehouse if named.
    let mut current: BTreeMap<Uuid, (Decimal, Decimal)> = BTreeMap::new();
    if candidates.iter().any(|c| c.cost.is_none()) {
        let mut query = json!({ "company_id": input.company_id, "transit": false });
        if let Some(site) = input.site_id {
            query["site_id"] = json!(site);
        }
        if let Some(warehouse) = input.warehouse_id {
            query["warehouse_id"] = json!(warehouse);
        }
        let on_hand = call(ctx, "stock.on_hand", query, false).await?;
        for row in on_hand["rows"].as_array().into_iter().flatten() {
            let (Some(item), Some(qty), Some(value)) = (
                uuid_of(&row["item_id"]),
                decimal_of(&row["qty"]),
                decimal_of(&row["value"]),
            ) else {
                continue;
            };
            if qty > Decimal::ZERO {
                let entry = current.entry(item).or_default();
                entry.0 += qty;
                entry.1 += value;
            }
        }
    }
    let mut no_cost = vec![];
    let mut costs = vec![];
    for candidate in &candidates {
        match candidate.cost {
            Some(cost) => costs.push((cost, "given")),
            None => match current.get(&candidate.item_id) {
                Some((qty, value)) => costs.push(((*value / *qty).round_dp(6), "current")),
                None => {
                    no_cost.push(candidate.code.clone().unwrap_or_default());
                    costs.push((Decimal::ZERO, "none"));
                }
            },
        }
    }
    if !no_cost.is_empty() {
        return Err(Error::field(
            "ingredients",
            format!(
                "no current cost of {}: none is on hand; give a cost",
                no_cost.join(", ")
            ),
        ));
    }

    // Property values on the day, where none is given.
    let on = input.on.unwrap_or_else(|| chrono::Utc::now().date_naive());
    let codes: Vec<String> = limits.iter().map(|l| l.code.clone()).collect();
    let mut recorded: BTreeMap<(Uuid, String), Decimal> = BTreeMap::new();
    if !codes.is_empty() {
        let items: Vec<Uuid> = candidates.iter().map(|c| c.item_id).collect();
        let values = call(
            ctx,
            "item_property.values",
            json!({ "item_ids": items, "properties": codes, "on": on }),
            false,
        )
        .await?;
        for row in values["rows"].as_array().into_iter().flatten() {
            if let (Some(item), Some(code), Some(value)) = (
                uuid_of(&row["item_id"]),
                row["property_code"].as_str(),
                decimal_of(&row["value"]),
            ) {
                recorded.insert((item, code.to_owned()), value);
            }
            // The specification given here names properties by code only.
            if let Some(code) = row["property_code"].as_str()
                && let Some(limit) = limits.iter_mut().find(|l| l.code == code)
            {
                if limit.name.is_none() {
                    limit.name = row["property_name"].as_str().map(str::to_owned);
                }
                if limit.unit.is_none() {
                    limit.unit = row["unit"].as_str().map(str::to_owned);
                }
            }
        }
    }
    let mut missing_values = vec![];
    let mut problem = solver::Problem {
        ingredients: vec![],
        properties: limits
            .iter()
            .map(|l| solver::Property {
                min: l.min.map(to_f64),
                max: l.max.map(to_f64),
            })
            .collect(),
    };
    let mut shares = vec![];
    for (candidate, (cost, _)) in candidates.iter().zip(&costs) {
        let mut values = vec![];
        for limit in &limits {
            let value = candidate
                .values
                .get(&limit.code)
                .or_else(|| recorded.get(&(candidate.item_id, limit.code.clone())));
            if value.is_none() {
                missing_values.push(MissingValue {
                    item_id: candidate.item_id,
                    property: limit.code.clone(),
                });
            }
            values.push(value.copied().map(to_f64).unwrap_or(0.0));
        }
        // A quantity limit is a share of the batch.
        let mut min = candidate.min_share.unwrap_or(Decimal::ZERO);
        let mut max = candidate.max_share.unwrap_or(Decimal::ONE);
        if let Some(qty) = candidate.min_qty {
            min = min.max(qty / batch_size);
        }
        if let Some(qty) = candidate.max_qty {
            max = max.min(qty / batch_size);
        }
        shares.push((min.round_dp(9), max.round_dp(9)));
        problem.ingredients.push(solver::Ingredient {
            cost: to_f64(*cost),
            min_share: to_f64(min),
            max_share: to_f64(max),
            values,
        });
    }

    let outcome = solver::solve(&problem).map_err(Error::validation)?;
    let limit_ref = |limit: Limit| -> LimitRef {
        match limit {
            Limit::PropertyMin(i) | Limit::PropertyMax(i) => {
                let min = matches!(limit, Limit::PropertyMin(_));
                LimitRef {
                    kind: "property".into(),
                    bound: if min { "min" } else { "max" }.into(),
                    property: Some(limits[i].code.clone()),
                    item_id: None,
                    limit: if min { limits[i].min } else { limits[i].max }.unwrap_or_default(),
                }
            }
            Limit::IngredientMin(i) | Limit::IngredientMax(i) => {
                let min = matches!(limit, Limit::IngredientMin(_));
                LimitRef {
                    kind: "ingredient".into(),
                    bound: if min { "min" } else { "max" }.into(),
                    property: None,
                    item_id: Some(candidates[i].item_id),
                    limit: if min { shares[i].0 } else { shares[i].1 }.normalize(),
                }
            }
        }
    };
    let mut output = SolveOutput {
        feasible: false,
        spec_id: input.spec_id,
        item_id,
        batch_size,
        on,
        unit_cost: None,
        batch_cost: None,
        ingredients: candidates
            .iter()
            .zip(&costs)
            .zip(&shares)
            .map(|((c, (cost, source)), (min, max))| IngredientResult {
                item_id: c.item_id,
                item_code: c.code.clone(),
                cost: *cost,
                cost_source: (*source).into(),
                min_share: min.normalize(),
                max_share: max.normalize(),
                share: None,
                qty: None,
                reduced_cost: None,
            })
            .collect(),
        properties: limits
            .iter()
            .map(|l| PropertyResult {
                property: l.code.clone(),
                name: l.name.clone(),
                unit: l.unit.clone(),
                min: l.min,
                max: l.max,
                value: None,
            })
            .collect(),
        binding: vec![],
        relaxation: vec![],
        missing_values,
    };
    match outcome {
        Outcome::Optimal(solved) => {
            output.feasible = true;
            // Quantities to 6 places that add up to the batch exactly: what
            // rounding leaves goes on the largest.
            let mut quantities: Vec<Decimal> = solved
                .shares
                .iter()
                .map(|s| to_decimal(*s * to_f64(batch_size)).round_dp(6))
                .collect();
            let rest = batch_size - quantities.iter().copied().sum::<Decimal>();
            if let Some(largest) = quantities
                .iter_mut()
                .max_by(|a, b| a.cmp(b))
                .filter(|_| !rest.is_zero())
            {
                *largest += rest;
            }
            for (index, result) in output.ingredients.iter_mut().enumerate() {
                result.share = Some(to_decimal(solved.shares[index]));
                result.qty = Some(quantities[index].normalize());
                result.reduced_cost = solved.reduced_costs[index].map(to_decimal);
            }
            for (index, result) in output.properties.iter_mut().enumerate() {
                result.value = Some(to_decimal(solved.values[index]));
            }
            let unit_cost = to_decimal(solved.cost);
            output.unit_cost = Some(unit_cost);
            output.batch_cost = Some(
                output
                    .ingredients
                    .iter()
                    .map(|i| i.cost * i.qty.unwrap_or_default())
                    .sum::<Decimal>()
                    .round_dp(6)
                    .normalize(),
            );
            output.binding = solved
                .binding
                .iter()
                .map(|b| BindingResult {
                    limit: limit_ref(b.limit),
                    shadow_price: b.shadow_price.map(to_decimal),
                })
                .collect();
        }
        Outcome::Infeasible(relaxed) => {
            output.relaxation = relaxed
                .iter()
                .map(|r| {
                    let limit = limit_ref(r.limit);
                    let by = to_decimal(r.by);
                    let what = match (&limit.property, limit.item_id) {
                        (Some(code), _) => format!("property {code}"),
                        (None, Some(item)) => format!(
                            "the share of {}",
                            candidates
                                .iter()
                                .find(|c| c.item_id == item)
                                .and_then(|c| c.code.clone())
                                .unwrap_or_else(|| item.to_string())
                        ),
                        _ => String::new(),
                    };
                    let explanation = if limit.bound == "min" {
                        format!(
                            "the minimum {} of {what} must come down by {by}",
                            limit.limit
                        )
                    } else {
                        format!("the maximum {} of {what} must go up by {by}", limit.limit)
                    };
                    RelaxationResult {
                        limit,
                        relax_by: by,
                        explanation,
                    }
                })
                .collect();
        }
    }
    Ok(output)
}

// ------------------------------------------------------------------ solve

pub struct Solve;

#[async_trait]
impl Command for Solve {
    type Input = SolveInput;
    type Output = SolveOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::query(
            "formulation.solve",
            "Work out the least-cost mix that meets a recipe specification (spec_id, or limits \
             given in spec): the share and quantity per batch of each ingredient, the \
             properties the mix comes to (each the average of the ingredients' values weighted \
             by their shares, as item_property.values gives them on the day, or values given), the cost \
             per unit and per batch (each ingredient's cost given, else its current average \
             cost as stock.on_hand gives it), the limits that hold the mix where it is with their \
             shadow prices, and each ingredient's reduced cost. When no mix meets every limit, \
             feasible is false and relaxation names the limits that conflict and how far each \
             must give. A property value no ingredient has is taken as zero and listed in \
             missing_values. Saves nothing.",
        )
        .permission(SOLVE)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SolveInput) -> Result<SolveOutput> {
        solve(ctx, &input).await
    }
}

// ----------------------------------------------------------- save as bill

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveInput {
    /// The company whose costs are used, and that keeps the record of the
    /// formulation.
    company_id: Uuid,
    /// The recipe specification to meet.
    spec_id: Option<Uuid>,
    /// A specification given here, or changes to spec_id's. One of spec_id
    /// and spec is needed; the product must be known.
    spec: Option<SpecInput>,
    /// The ingredients that may go in; the specification's when omitted.
    #[serde(default)]
    ingredients: Vec<CandidateInput>,
    /// The site whose current costs are used, and the bill's site; every
    /// site when omitted (or the superseded bill's).
    site_id: Option<Uuid>,
    /// The warehouse whose current costs are used.
    warehouse_id: Option<Uuid>,
    /// The day the property values are taken on; valid_from, else today,
    /// when omitted.
    on: Option<NaiveDate>,
    /// The new bill's code, unique among bills.
    code: String,
    /// The new bill's name; the superseded bill's, else the code, when
    /// omitted.
    name: Option<String>,
    /// The first day the bill is in force.
    valid_from: NaiveDate,
    /// The last day the bill is in force; with no end when omitted.
    valid_to: Option<NaiveDate>,
    /// The bill this one supersedes, which ends the day before.
    supersedes_id: Option<Uuid>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct SaveOutput {
    /// The record of this formulation.
    pub formulation_run_id: Uuid,
    /// The bill of materials written.
    pub bom: Value,
    /// The mix, as formulation.solve gives it.
    pub formulation: SolveOutput,
}

pub struct SaveAsBill;

#[async_trait]
impl Command for SaveAsBill {
    type Input = SaveInput;
    type Output = SaveOutput;

    fn spec(&self) -> CommandSpec {
        CommandSpec::action(
            "formulation.save_as_bill",
            "Work out the least-cost mix as formulation.solve does and write it as a new \
             version of a bill of materials (bom.create_version) for the specification's \
             product, in force from valid_from: one batch is its output, each ingredient's \
             quantity per batch a line, and the bill names the specification. With \
             supersedes_id, the new bill is a version of that bill, which ends the day before. \
             Refused when no mix meets every limit, saying which limits conflict. A preview \
             solves and saves nothing. Takes formulation:save, and bom:create for the bill.",
        )
        .label("Save as bill")
        .permission(SAVE)
    }

    async fn run(&self, ctx: &mut Ctx<'_>, input: SaveInput) -> Result<SaveOutput> {
        ctx.require(SAVE, input.company_id)?;
        let problem = SolveInput {
            company_id: input.company_id,
            spec_id: input.spec_id,
            spec: input.spec.clone(),
            ingredients: input.ingredients.clone(),
            site_id: input.site_id,
            warehouse_id: input.warehouse_id,
            on: input.on.or(Some(input.valid_from)),
        };
        let solved = solve(ctx, &problem).await?;
        if !solved.feasible {
            let why: Vec<&str> = solved
                .relaxation
                .iter()
                .map(|r| r.explanation.as_str())
                .collect();
            return Err(Error::validation(format!(
                "no mix meets every limit: {}",
                why.join("; ")
            )));
        }
        let Some(product) = solved.item_id else {
            return Err(Error::field(
                "spec",
                "name the product the mix makes (spec.item_id)",
            ));
        };
        let lines: Vec<Value> = solved
            .ingredients
            .iter()
            .filter(|i| i.qty.is_some_and(|q| q > Decimal::ZERO))
            .map(|i| json!({ "item_id": i.item_id, "qty": i.qty }))
            .collect();
        let mut bill = json!({
            "item_id": product,
            "code": input.code,
            "valid_from": input.valid_from,
            "output_qty": solved.batch_size,
            "lines": lines,
        });
        let optional = [
            ("supersedes_id", json!(input.supersedes_id)),
            ("name", json!(input.name)),
            ("valid_to", json!(input.valid_to)),
            ("site_id", json!(input.site_id)),
            ("spec_id", json!(input.spec_id)),
        ];
        for (field, value) in optional {
            if !value.is_null() {
                bill[field] = value;
            }
        }
        // The bill is written in a transaction of its own. Keyed by its
        // code (unique among bills), a retry after this run failed gets the
        // same bill back, and records the run the first did not; a retry
        // after it succeeded gets the run it recorded. Saves of one code
        // wait for each other here.
        let key = format!("formulation.save_as_bill:{}", input.code.trim());
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&key)
            .execute(&mut *ctx.conn)
            .await?;
        let bom = call_keyed(ctx, "bom.create_version", bill, true, Some(key)).await?;
        let bom_id = uuid_of(&bom["id"]);
        let recorded: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM formulation_run WHERE bom_id = $1 AND company_id = $2
             ORDER BY created_at LIMIT 1",
        )
        .bind(bom_id)
        .bind(input.company_id)
        .fetch_optional(&mut *ctx.conn)
        .await?;
        if let Some(id) = recorded {
            ctx.no_change();
            return Ok(SaveOutput {
                formulation_run_id: id,
                bom,
                formulation: solved,
            });
        }
        let id = new_id();
        sqlx::query(
            "INSERT INTO formulation_run (id, company_id, spec_id, item_id, bom_id, bom_code,
                 unit_cost, result, created_by)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(id)
        .bind(input.company_id)
        .bind(input.spec_id)
        .bind(product)
        .bind(bom_id)
        .bind(bom["code"].as_str())
        .bind(solved.unit_cost)
        .bind(serde_json::to_value(&solved).map_err(|e| Error::internal(e.to_string()))?)
        .bind(ctx.actor.acting_user_id().unwrap_or(ctx.actor.user_id))
        .execute(&mut *ctx.conn)
        .await?;
        ctx.touch("formulation_run", id);
        Ok(SaveOutput {
            formulation_run_id: id,
            bom,
            formulation: solved,
        })
    }
}
