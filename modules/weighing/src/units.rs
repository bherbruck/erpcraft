//! Units of weight. A ticket keeps its weights in one unit, its first
//! scale's; a weight in another unit (a second scale's, a stored tare) is
//! converted to it.

use erpcraft_kernel::{Decimal, Error, Result};

/// The units of weight a scale, a tare or a ticket may be in.
pub(crate) const UNITS: &[&str] = &["kg", "g", "t", "lb", "oz", "ton"];

/// Kilograms in one `uom`: `ton` is the short ton (2000 lb), `t` the
/// metric tonne.
fn kilograms(uom: &str) -> Option<Decimal> {
    Some(match uom {
        "kg" => Decimal::ONE,
        "g" => Decimal::new(1, 3),
        "t" => Decimal::new(1000, 0),
        "lb" => Decimal::new(45359237, 8),
        "oz" => Decimal::new(28349523125, 12),
        "ton" => Decimal::new(90718474, 5),
        _ => return None,
    })
}

/// Refuse a unit that is not one of [`UNITS`].
pub(crate) fn check(uom: &str, field: &str) -> Result<()> {
    if kilograms(uom).is_none() {
        return Err(Error::field(
            field,
            format!("is one of {}", UNITS.join(", ")),
        ));
    }
    Ok(())
}

/// `weight` in `from` converted to `to`, to 4 decimal places.
pub(crate) fn convert(weight: Decimal, from: &str, to: &str) -> Result<Decimal> {
    if from == to {
        return Ok(weight);
    }
    let (Some(f), Some(t)) = (kilograms(from), kilograms(to)) else {
        return Err(Error::validation(format!(
            "a weight in {from} cannot be converted to {to}"
        )));
    };
    Ok((weight * f / t).round_dp(4))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_between_units() {
        assert_eq!(
            convert(Decimal::new(1000, 0), "kg", "t").unwrap(),
            Decimal::ONE
        );
        assert_eq!(
            convert(Decimal::new(2000, 0), "lb", "ton").unwrap(),
            Decimal::ONE
        );
        assert_eq!(
            convert(Decimal::new(100, 0), "lb", "kg").unwrap(),
            Decimal::new(453592, 4)
        );
        assert!(convert(Decimal::ONE, "kg", "stone").is_err());
        assert!(check("lb", "weight_uom").is_ok());
        assert!(check("LB", "weight_uom").is_err());
    }
}
