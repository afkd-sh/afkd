//! `std:math`'s functions (lang-v2 §14.15), over the run's `i64` and [`Float`]. None hands
//! back an error: each failure is a fault, returned here as its reason, which the caller
//! prefixes with the function's name. A rounding gives no `-0.0`, since its result is for
//! display, where a sign on zero only misleads.

use afkd_lang::ast::BinaryOp;
use afkd_lang::Float;

use super::value::{self, Val};

/// `x` rounded half away from zero to `places` decimals, on the decimal `x` prints as (§2.6),
/// not on the double just below it: `2.675` to 2 places is `2.68`. Where `x` shows no more
/// than `places` decimals it is returned as it is.
///
/// # Errors
///
/// A `places` below 0.
pub(super) fn round(x: Float, places: i64) -> Result<Float, String> {
    if places < 0 {
        return Err(format!("places cannot be negative, found {places}"));
    }
    // Past `usize`, more places than any float shows: `x` as it is.
    let places = usize::try_from(places).unwrap_or(usize::MAX);
    // `{}` on an f64 never writes an exponent, so this is every digit `x` shows.
    let shown = x.get().abs().to_string();
    let (whole, fraction) = shown.split_once('.').unwrap_or((&shown, ""));
    if fraction.len() <= places {
        return finite(positive_zero(x.get()));
    }
    let mut digits: Vec<u8> = whole.bytes().chain(fraction.bytes().take(places)).collect();
    if fraction.as_bytes()[places] >= b'5' {
        carry(&mut digits);
    }
    let point = digits.len() - places;
    let (whole, fraction) = digits.split_at(point);
    let text = format!(
        "{}.{}",
        String::from_utf8_lossy(whole),
        String::from_utf8_lossy(fraction)
    );
    let rounded: f64 = text.parse().map_err(|_| format!("cannot read {text}"))?;
    finite(positive_zero(rounded.copysign(x.get())))
}

/// Adds one to the decimal number `digits` spells, carrying, one digit longer when every
/// digit was a 9.
fn carry(digits: &mut Vec<u8>) {
    for digit in digits.iter_mut().rev() {
        if *digit == b'9' {
            *digit = b'0';
        } else {
            *digit += 1;
            return;
        }
    }
    digits.insert(0, b'1');
}

/// The greatest whole number not above `x`.
///
/// # Errors
///
/// None in practice: a whole number near a finite double is finite.
pub(super) fn floor(x: Float) -> Result<Float, String> {
    finite(positive_zero(x.get().floor()))
}

/// The least whole number not below `x`.
///
/// # Errors
///
/// None in practice: a whole number near a finite double is finite.
pub(super) fn ceil(x: Float) -> Result<Float, String> {
    finite(positive_zero(x.get().ceil()))
}

/// `x` to the power `y`.
///
/// # Errors
///
/// A zero `x` with a negative `y`, which divides by zero; a result that is no real number, a
/// negative `x` to a fractional `y`; and one too large for a float.
pub(super) fn pow(x: Float, y: Float) -> Result<Float, String> {
    if x.get() == 0.0 && y.get() < 0.0 {
        return Err("division by zero".to_owned());
    }
    let power = x.get().powf(y.get());
    if power.is_nan() {
        return Err(format!("{x} to the power {y} is not a real number"));
    }
    finite(power)
}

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

/// `-0.0` as `0.0`, any other value as it is.
fn positive_zero(v: f64) -> f64 {
    v + 0.0
}

/// `v` as a run's float, which is never infinite or NaN.
fn finite(v: f64) -> Result<Float, String> {
    Float::new(v).ok_or_else(|| "float overflow".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn float(v: f64) -> Float {
        Float::new(v).unwrap()
    }

    fn floats(vs: &[f64]) -> Vec<Val> {
        vs.iter().map(|&v| Val::Float(float(v))).collect()
    }

    #[test]
    fn round_is_half_away_from_zero_on_the_printed_decimal() {
        let big = float(1e300).to_string();
        for (x, places, rounded) in [
            (2.5, 0, "3.0"),
            (-2.5, 0, "-3.0"),
            (0.5, 0, "1.0"),
            (0.499_999_999_999_999_94, 0, "0.0"),
            (2.675, 2, "2.68"),
            (1.005, 2, "1.01"),
            (-1.005, 2, "-1.01"),
            (9.995, 2, "10.0"),
            (0.1 + 0.2, 2, "0.3"),
            (1234.5678, 2, "1234.57"),
            (1234.5678, 0, "1235.0"),
            (99.96, 1, "100.0"),
            (1.25, 50, "1.25"),
            (1e300, 2, big.as_str()),
            (5e-324, 2, "0.0"),
            (-0.004, 2, "0.0"),
            (-0.0, 0, "0.0"),
        ] {
            let got = round(float(x), places).unwrap();
            assert_eq!(
                got.to_string(),
                rounded,
                "math.round({x}, ~places={places})"
            );
            assert!(
                got.get() != 0.0 || got.get().is_sign_positive(),
                "{x} rounds to a positive zero"
            );
        }
        assert_eq!(
            round(float(2.5), i64::MAX).unwrap().to_string(),
            "2.5",
            "a huge places sizes nothing"
        );
        assert_eq!(
            round(float(2.5), -1),
            Err("places cannot be negative, found -1".to_owned())
        );
    }

    #[test]
    fn floor_and_ceil_give_whole_floats_and_no_negative_zero() {
        let big = float(1e300).to_string();
        for (x, down, up) in [
            (2.7, "2.0", "3.0"),
            (-2.7, "-3.0", "-2.0"),
            (-0.5, "-1.0", "0.0"),
            (4.0, "4.0", "4.0"),
            (1e300, big.as_str(), big.as_str()),
        ] {
            assert_eq!(floor(float(x)).unwrap().to_string(), down, "floor {x}");
            assert_eq!(ceil(float(x)).unwrap().to_string(), up, "ceil {x}");
        }
    }

    #[test]
    fn pow_faults_where_the_result_is_not_finite() {
        for (x, y, power) in [
            (2.0, 10.0, "1024.0"),
            (2.0, -1.0, "0.5"),
            (9.0, 0.5, "3.0"),
            (-2.0, 3.0, "-8.0"),
            (10.0, -400.0, "0.0"),
            (0.0, 0.0, "1.0"),
        ] {
            assert_eq!(
                pow(float(x), float(y)).unwrap().to_string(),
                power,
                "{x} ** {y}"
            );
        }
        for (x, y, fault) in [
            (10.0, 400.0, "float overflow"),
            (0.0, -1.0, "division by zero"),
            (-0.0, -0.5, "division by zero"),
            (-8.0, 0.5, "-8.0 to the power 0.5 is not a real number"),
        ] {
            assert_eq!(pow(float(x), float(y)), Err(fault.to_owned()), "{x} ** {y}");
        }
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
