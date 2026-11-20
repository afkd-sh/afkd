//! `std:math`'s functions over a run's values (reference §14.15): `abs`, `sum`, `min` and
//! `max`, which take an int or a float and add or compare as the operators do. The float
//! functions are [`afkd_lang::stdcore::math`]'s. None hands back an error: each failure is a
//! fault, returned here as its reason, which the caller prefixes with the function's name.

use afkd_lang::ast::BinaryOp;
use afkd_lang::stdcore::math::finite;

use super::value::{self, Val};

/// `x` without its sign, an int for an int and a float for a float.
///
/// # Errors
///
/// The one int whose sign cannot be dropped, `-9223372036854775808`.
pub(super) fn abs(x: Val) -> Result<Val, String> {
    match x {
        Val::Int(n) => n
            .checked_abs()
            .map(Val::Int)
            .ok_or_else(|| "integer overflow".to_owned()),
        Val::Float(f) => finite(f.get().abs()).map(Val::Float),
        other => Err(format!(
            "cannot take the absolute value of {}",
            other.describe()
        )),
    }
}

/// The items of `xs` added from left to right as `+` adds them, so `[a, b, c]` sums to `(a +
/// b) + c`; `zero` when there are none. The sum starts from the first item, so `zero` gives
/// only an empty list's value.
///
/// # Errors
///
/// `+`'s fault for a partial sum past the int range or too large for a float.
pub(super) fn sum(xs: Vec<Val>, zero: Val) -> Result<Val, String> {
    let mut items = xs.into_iter();
    let Some(first) = items.next() else {
        return Ok(zero);
    };
    items.try_fold(first, |total, item| {
        value::binary(BinaryOp::Add, &total, &item)
    })
}

/// The first item of `xs` that no later item beats by `beats`: `<` for the least, `>` for the
/// greatest.
///
/// # Errors
///
/// An empty `xs`, which has neither.
pub(super) fn extreme(xs: Vec<Val>, beats: BinaryOp) -> Result<Val, String> {
    let mut items = xs.into_iter();
    let first = items.next().ok_or_else(|| "the list is empty".to_owned())?;
    items.try_fold(first, |best, item| {
        Ok(match value::binary(beats, &item, &best)? {
            Val::Bool(true) => item,
            _ => best,
        })
    })
}

#[cfg(test)]
mod tests {
    use afkd_lang::Float;

    use super::*;

    fn float(v: f64) -> Float {
        Float::new(v).unwrap()
    }

    fn floats(vs: &[f64]) -> Vec<Val> {
        vs.iter().map(|&v| Val::Float(float(v))).collect()
    }

    #[test]
    fn abs_keeps_the_type_and_faults_past_the_int_range() {
        assert_eq!(abs(Val::Int(-3)), Ok(Val::Int(3)));
        assert_eq!(abs(Val::Int(i64::MAX)), Ok(Val::Int(i64::MAX)));
        assert_eq!(abs(Val::Int(i64::MIN)), Err("integer overflow".to_owned()));
        assert_eq!(abs(Val::Float(float(-2.5))), Ok(Val::Float(float(2.5))));
        let Ok(Val::Float(zero)) = abs(Val::Float(float(-0.0))) else {
            panic!("abs of a float is a float");
        };
        assert_eq!(zero.to_string(), "0.0");
    }

    #[test]
    fn sum_adds_as_plus_does_and_gives_its_zero_when_empty() {
        let ints = |ns: &[i64]| ns.iter().map(|&n| Val::Int(n)).collect::<Vec<_>>();
        assert_eq!(
            sum(ints(&[1250, 87, 3, 4999]), Val::Int(0)),
            Ok(Val::Int(6339))
        );
        assert_eq!(sum(Vec::new(), Val::Int(0)), Ok(Val::Int(0)));
        let zero = Val::Float(float(0.0));
        assert_eq!(sum(Vec::new(), zero.clone()), Ok(zero));
        // The sum starts from the first item, so a mismatched zero is never added.
        assert_eq!(
            sum(floats(&[0.1, 0.2]), Val::Int(0)),
            Ok(Val::Float(float(0.1 + 0.2)))
        );
        // A partial sum past the range fails, though the last item would bring it back.
        assert_eq!(
            sum(ints(&[i64::MAX, 1, -2]), Val::Int(0)),
            Err("integer overflow".to_owned())
        );
        assert_eq!(
            sum(floats(&[f64::MAX, f64::MAX]), Val::Int(0)),
            Err("float overflow".to_owned())
        );
    }

    #[test]
    fn extremes_take_the_first_of_equals_and_refuse_an_empty_list() {
        let ints = [3, -7, 12, 12, -7].map(Val::Int).to_vec();
        assert_eq!(extreme(ints.clone(), BinaryOp::Lt), Ok(Val::Int(-7)));
        assert_eq!(extreme(ints, BinaryOp::Gt), Ok(Val::Int(12)));
        // `-0.0 == 0.0`, so the first of the two zeros is kept, sign and all.
        let zeros = floats(&[0.0, -0.0, 1.5]);
        let Ok(Val::Float(least)) = extreme(zeros, BinaryOp::Lt) else {
            panic!("the least of floats is a float");
        };
        assert_eq!(least.to_string(), "0.0");
        let Ok(Val::Float(least)) = extreme(floats(&[-0.0, 0.0]), BinaryOp::Lt) else {
            panic!("the least of floats is a float");
        };
        assert_eq!(least.to_string(), "-0.0");
        assert_eq!(
            extreme(floats(&[0.25, 1.5, 0.75]), BinaryOp::Gt),
            Ok(Val::Float(float(1.5)))
        );
        for beats in [BinaryOp::Lt, BinaryOp::Gt] {
            assert_eq!(
                extreme(Vec::new(), beats),
                Err("the list is empty".to_owned())
            );
        }
    }
}
