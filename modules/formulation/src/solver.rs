//! The least-cost mix as a linear program, apart from the database.
//!
//! Each ingredient's share of the mix is a variable between its least and
//! most share; the shares add up to one. Each property of the mix is the
//! sum of the shares times the ingredients' values, held between its
//! minimum and maximum. The cost of the mix per unit is the sum of the
//! shares times the ingredients' costs, which is minimised.
//!
//! When no mix meets every limit, a second program finds the least
//! relaxation that does: every limit but "the shares add up to one" may
//! give, at a price per unit of give that is one over the limit's scale,
//! and the limits that gave are the ones that conflict.

use microlp::{ComparisonOp, OptimizationDirection, Problem as Lp, Variable};

/// One candidate ingredient.
#[derive(Debug, Clone)]
pub struct Ingredient {
    /// Cost per unit.
    pub cost: f64,
    /// Least and most share of the mix, from 0 to 1.
    pub min_share: f64,
    pub max_share: f64,
    /// Its value of each property, in the order of [`Problem::properties`].
    pub values: Vec<f64>,
}

/// A limit on a property of the mix.
#[derive(Debug, Clone, Default)]
pub struct Property {
    pub min: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct Problem {
    pub ingredients: Vec<Ingredient>,
    pub properties: Vec<Property>,
}

/// A limit of the problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    PropertyMin(usize),
    PropertyMax(usize),
    IngredientMin(usize),
    IngredientMax(usize),
}

/// A limit that holds the optimum where it is, and what one more unit of
/// it costs (per unit of mix): positive when tightening it costs more.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Binding {
    pub limit: Limit,
    pub shadow_price: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct Solved {
    /// Per ingredient.
    pub shares: Vec<f64>,
    /// Per unit of mix.
    pub cost: f64,
    /// Per property.
    pub values: Vec<f64>,
    pub binding: Vec<Binding>,
    /// Per ingredient: how much the cost per unit of mix would change per
    /// unit of its cost below which it would come in (for one left out)
    /// or its share be pushed (at a limit); zero for one between its
    /// limits.
    pub reduced_costs: Vec<Option<f64>>,
}

/// A limit that must give for a mix to exist, and by how much (in the
/// limit's own units: a share, or a property's unit).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Relaxation {
    pub limit: Limit,
    pub by: f64,
}

#[derive(Debug, Clone)]
pub enum Outcome {
    Optimal(Solved),
    Infeasible(Vec<Relaxation>),
}

const TOL: f64 = 1e-7;

fn near(a: f64, b: f64) -> bool {
    (a - b).abs() <= TOL * b.abs().max(1.0)
}

/// Solve for the least-cost mix.
pub fn solve(problem: &Problem) -> Result<Outcome, String> {
    if problem.ingredients.is_empty() {
        return Err("there are no ingredients to mix".into());
    }
    let finite = problem.ingredients.iter().all(|i| {
        i.cost.is_finite()
            && i.min_share.is_finite()
            && i.max_share.is_finite()
            && i.values.iter().all(|v| v.is_finite())
            && i.values.len() == problem.properties.len()
    }) && problem
        .properties
        .iter()
        .all(|p| p.min.is_none_or(f64::is_finite) && p.max.is_none_or(f64::is_finite));
    if !finite {
        return Err("a cost, value or limit is not a number".into());
    }
    let bounds_hold = problem
        .ingredients
        .iter()
        .all(|i| i.min_share <= i.max_share)
        && problem
            .properties
            .iter()
            .all(|p| !matches!((p.min, p.max), (Some(min), Some(max)) if min > max));
    if bounds_hold && let Some(solved) = optimum(problem)? {
        return Ok(Outcome::Optimal(solved));
    }
    Ok(Outcome::Infeasible(relax(problem)?))
}

fn optimum(problem: &Problem) -> Result<Option<Solved>, String> {
    let mut lp = Lp::new(OptimizationDirection::Minimize);
    let vars: Vec<Variable> = problem
        .ingredients
        .iter()
        .map(|i| lp.add_var(i.cost, (i.min_share.max(0.0), i.max_share.min(1.0))))
        .collect();
    let all: Vec<(Variable, f64)> = vars.iter().map(|v| (*v, 1.0)).collect();
    lp.add_constraint(all.as_slice(), ComparisonOp::Eq, 1.0);
    let mut rows = vec![];
    for (index, property) in problem.properties.iter().enumerate() {
        let terms: Vec<(Variable, f64)> = vars
            .iter()
            .zip(&problem.ingredients)
            .map(|(v, i)| (*v, i.values[index]))
            .collect();
        if let Some(min) = property.min {
            let row = lp.add_constraint(terms.as_slice(), ComparisonOp::Ge, min);
            rows.push((Limit::PropertyMin(index), row, min));
        }
        if let Some(max) = property.max {
            let row = lp.add_constraint(terms.as_slice(), ComparisonOp::Le, max);
            rows.push((Limit::PropertyMax(index), row, max));
        }
    }
    let solution = match lp.solve() {
        Ok(outcome) => match outcome.into_solution() {
            Ok(solution) => solution,
            Err(_) => return Err("the solver stopped before it found a mix".into()),
        },
        Err(microlp::Error::Infeasible) => return Ok(None),
        Err(e) => return Err(format!("the solver failed: {e}")),
    };
    let shares: Vec<f64> = vars
        .iter()
        .map(|v| solution.var_value(*v).clamp(0.0, 1.0))
        .collect();
    let values: Vec<f64> = (0..problem.properties.len())
        .map(|p| {
            shares
                .iter()
                .zip(&problem.ingredients)
                .map(|(s, i)| s * i.values[p])
                .sum()
        })
        .collect();
    let mut binding = vec![];
    for (limit, row, bound) in rows {
        let index = match limit {
            Limit::PropertyMin(i) | Limit::PropertyMax(i) => i,
            _ => continue,
        };
        if near(values[index], bound) {
            let price = solution.dual(row).map(|d| match limit {
                // Raising a minimum by one costs the dual; lowering a
                // maximum by one costs minus it.
                Limit::PropertyMax(_) => -d,
                _ => d,
            });
            if price.is_none_or(|p| p.abs() > TOL) {
                binding.push(Binding {
                    limit,
                    shadow_price: price,
                });
            }
        }
    }
    let reduced_costs: Vec<Option<f64>> = vars.iter().map(|v| solution.reduced_cost(*v)).collect();
    for (index, ingredient) in problem.ingredients.iter().enumerate() {
        let rc = reduced_costs[index];
        let share = shares[index];
        if ingredient.min_share > 0.0 && near(share, ingredient.min_share) {
            if rc.is_none_or(|r| r > TOL) {
                binding.push(Binding {
                    limit: Limit::IngredientMin(index),
                    shadow_price: rc,
                });
            }
        } else if ingredient.max_share < 1.0
            && near(share, ingredient.max_share)
            && rc.is_none_or(|r| r < -TOL)
        {
            binding.push(Binding {
                limit: Limit::IngredientMax(index),
                shadow_price: rc.map(|r| -r),
            });
        }
    }
    Ok(Some(Solved {
        cost: shares
            .iter()
            .zip(&problem.ingredients)
            .map(|(s, i)| s * i.cost)
            .sum(),
        shares,
        values,
        binding,
        reduced_costs,
    }))
}

/// The least weighted give of the limits that lets a mix exist.
fn relax(problem: &Problem) -> Result<Vec<Relaxation>, String> {
    let mut lp = Lp::new(OptimizationDirection::Minimize);
    let vars: Vec<Variable> = problem
        .ingredients
        .iter()
        .map(|_| lp.add_var(0.0, (0.0, 1.0)))
        .collect();
    let all: Vec<(Variable, f64)> = vars.iter().map(|v| (*v, 1.0)).collect();
    lp.add_constraint(all.as_slice(), ComparisonOp::Eq, 1.0);
    let mut gives: Vec<(Limit, Variable)> = vec![];
    for (index, (ingredient, var)) in problem.ingredients.iter().zip(&vars).enumerate() {
        if ingredient.min_share > 0.0 {
            let give = lp.add_var(1.0, (0.0, f64::INFINITY));
            lp.add_constraint(
                [(*var, 1.0), (give, 1.0)].as_slice(),
                ComparisonOp::Ge,
                ingredient.min_share.min(1.0),
            );
            gives.push((Limit::IngredientMin(index), give));
        }
        if ingredient.max_share < 1.0 {
            let give = lp.add_var(1.0, (0.0, f64::INFINITY));
            lp.add_constraint(
                [(*var, 1.0), (give, -1.0)].as_slice(),
                ComparisonOp::Le,
                ingredient.max_share.max(0.0),
            );
            gives.push((Limit::IngredientMax(index), give));
        }
    }
    for (index, property) in problem.properties.iter().enumerate() {
        // A unit of give is weighed against the size of the property's
        // values, so that a limit in thousands does not swamp one in
        // hundredths.
        let scale = problem
            .ingredients
            .iter()
            .map(|i| i.values[index].abs())
            .chain(property.min.map(f64::abs))
            .chain(property.max.map(f64::abs))
            .fold(0.0_f64, f64::max)
            .max(1e-6);
        let mut terms: Vec<(Variable, f64)> = vars
            .iter()
            .zip(&problem.ingredients)
            .map(|(v, i)| (*v, i.values[index] / scale))
            .collect();
        if let Some(min) = property.min {
            let give = lp.add_var(1.0, (0.0, f64::INFINITY));
            terms.push((give, 1.0));
            lp.add_constraint(terms.as_slice(), ComparisonOp::Ge, min / scale);
            terms.pop();
            gives.push((Limit::PropertyMin(index), give));
        }
        if let Some(max) = property.max {
            let give = lp.add_var(1.0, (0.0, f64::INFINITY));
            terms.push((give, -1.0));
            lp.add_constraint(terms.as_slice(), ComparisonOp::Le, max / scale);
            terms.pop();
            gives.push((Limit::PropertyMax(index), give));
        }
    }
    let solution = lp
        .solve()
        .map_err(|e| format!("the solver failed: {e}"))?
        .into_solution()
        .map_err(|_| "the solver stopped before it found a relaxation".to_owned())?;
    let scale_of = |limit: Limit| match limit {
        Limit::PropertyMin(index) | Limit::PropertyMax(index) => {
            let property = &problem.properties[index];
            problem
                .ingredients
                .iter()
                .map(|i| i.values[index].abs())
                .chain(property.min.map(f64::abs))
                .chain(property.max.map(f64::abs))
                .fold(0.0_f64, f64::max)
                .max(1e-6)
        }
        _ => 1.0,
    };
    Ok(gives
        .into_iter()
        .map(|(limit, give)| Relaxation {
            limit,
            by: solution.var_value(give) * scale_of(limit),
        })
        .filter(|r| r.by > 1e-6)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ingredient(cost: f64, values: &[f64]) -> Ingredient {
        Ingredient {
            cost,
            min_share: 0.0,
            max_share: 1.0,
            values: values.to_vec(),
        }
    }

    #[test]
    fn the_cheapest_mix_that_meets_a_minimum() {
        // A costs 10 with 40 of the property, B costs 2 with 10. At least
        // 20: a third of A, two thirds of B, at 14/3 a unit. Each unit
        // more of the minimum takes 1/30 more of A, at 8 more a share.
        let problem = Problem {
            ingredients: vec![ingredient(10.0, &[40.0]), ingredient(2.0, &[10.0])],
            properties: vec![Property {
                min: Some(20.0),
                max: None,
            }],
        };
        let Outcome::Optimal(solved) = solve(&problem).unwrap() else {
            panic!("a mix exists");
        };
        assert!((solved.shares[0] - 1.0 / 3.0).abs() < 1e-6, "{solved:?}");
        assert!((solved.cost - 14.0 / 3.0).abs() < 1e-6);
        assert!((solved.values[0] - 20.0).abs() < 1e-6);
        let binding = solved.binding[0];
        assert_eq!(binding.limit, Limit::PropertyMin(0));
        assert!((binding.shadow_price.unwrap() - 8.0 / 30.0).abs() < 1e-6);
    }

    #[test]
    fn a_limit_no_mix_can_meet_is_relaxed() {
        let problem = Problem {
            ingredients: vec![ingredient(10.0, &[40.0]), ingredient(2.0, &[10.0])],
            properties: vec![Property {
                min: Some(50.0),
                max: None,
            }],
        };
        let Outcome::Infeasible(relaxed) = solve(&problem).unwrap() else {
            panic!("no mix has 50");
        };
        assert_eq!(relaxed.len(), 1);
        assert_eq!(relaxed[0].limit, Limit::PropertyMin(0));
        assert!((relaxed[0].by - 10.0).abs() < 1e-6);
    }

    #[test]
    fn shares_that_cannot_add_up_conflict() {
        let mut a = ingredient(1.0, &[]);
        a.min_share = 0.8;
        let mut b = ingredient(1.0, &[]);
        b.min_share = 0.5;
        let problem = Problem {
            ingredients: vec![a, b],
            properties: vec![],
        };
        let Outcome::Infeasible(relaxed) = solve(&problem).unwrap() else {
            panic!("1.3 is more than the whole");
        };
        let total: f64 = relaxed.iter().map(|r| r.by).sum();
        assert!((total - 0.3).abs() < 1e-6, "{relaxed:?}");
    }
}
