//! The `float` value (reference §1.7, §2.2, §3.2): a 64-bit IEEE double that is never
//! NaN or infinite.
//!
//! A [`Float`] is built only through [`Float::new`], which refuses a non-finite value,
//! so every literal, constant and run-time result that holds one is already known
//! finite. That is what makes its `==` an equivalence and its order total, so it may sit
//! in the `Eq` tokens, trees and values beside `i64`.
//!
//! Decisions the spec leaves to the value:
//! - **Zero is signed but equal.** `-0.0 == 0.0`, as IEEE has it, and both sort alike;
//!   the sign shows only in the text (`-0.0`).
//! - **The text** is the shortest decimal that reads back as the same value, never in
//!   exponent form, and always with a `.`: `2.0`, `0.92`, `1000000000000000000000.0`.
//!   It is also the literal's source form.
//! - **To an int** the fraction is dropped, toward zero, as Odin's conversion does.

use std::cmp::Ordering;
use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A finite 64-bit float.
#[derive(Debug, Clone, Copy)]
pub struct Float(f64);

impl Float {
    /// `value` as a `Float`, or `None` when it is NaN or infinite.
    #[must_use]
    pub fn new(value: f64) -> Option<Self> {
        value.is_finite().then_some(Self(value))
    }

    /// The double this holds.
    #[must_use]
    pub fn get(self) -> f64 {
        self.0
    }

    /// `float(n)`: the nearest double to `n`, which is `n` exactly up to 2^53.
    #[must_use]
    pub fn from_int(n: i64) -> Self {
        Self(n as f64)
    }

    /// `int(f)`: the whole part of `f`, rounded toward zero, or `None` when that is
    /// outside the 64-bit integer range.
    #[must_use]
    pub fn to_int(self) -> Option<i64> {
        // -2^63 is an i64 and exactly a double; 2^63 is the first double past i64::MAX.
        const BOUND: f64 = 9_223_372_036_854_775_808.0;
        let whole = self.0.trunc();
        (-BOUND..BOUND).contains(&whole).then_some(whole as i64)
    }
}

impl PartialEq for Float {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

// Sound: `Float::new` never holds a NaN, the one value not equal to itself.
impl Eq for Float {}

impl PartialOrd for Float {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Float {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .partial_cmp(&other.0)
            .expect("a finite float is ordered against every other")
    }
}

impl fmt::Display for Float {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `{}` on an f64 is already the shortest round-trip decimal, never an exponent.
        let text = self.0.to_string();
        if text.contains('.') {
            f.write_str(&text)
        } else {
            write!(f, "{text}.0")
        }
    }
}

/// Written as the double; read back only when it is finite, so a program from elsewhere cannot
/// hold the NaN the order and `Eq` above rule out.
impl Serialize for Float {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f64(self.0)
    }
}

impl<'de> Deserialize<'de> for Float {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f64::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| D::Error::custom(format!("a float is finite, not {value}")))
    }
}

#[cfg(test)]
mod tests {
    use serde::de::value::Error;
    use serde::de::IntoDeserializer;

    use super::*;

    #[test]
    fn a_non_finite_double_is_not_read_as_a_float() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let read = Float::deserialize(IntoDeserializer::<Error>::into_deserializer(value));
            assert!(read.is_err(), "{value} read as a float");
        }
        let read = Float::deserialize(IntoDeserializer::<Error>::into_deserializer(0.5));
        assert_eq!(read, Ok(float(0.5)));
    }

    fn float(value: f64) -> Float {
        Float::new(value).unwrap()
    }

    #[test]
    fn text_is_the_shortest_round_trip_with_a_point() {
        for (value, text) in [
            (2.0, "2.0"),
            (0.92, "0.92"),
            (1250.5, "1250.5"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e21, "1000000000000000000000.0"),
            (1e-7, "0.0000001"),
            (-0.0, "-0.0"),
            (-0.87, "-0.87"),
        ] {
            let shown = float(value).to_string();
            assert_eq!(shown, text);
            assert_eq!(shown.parse::<f64>().unwrap(), value);
        }
    }

    #[test]
    fn only_finite_values_are_floats() {
        assert!(Float::new(f64::NAN).is_none());
        assert!(Float::new(f64::INFINITY).is_none());
        assert!(Float::new(f64::NEG_INFINITY).is_none());
        assert!(Float::new(f64::MAX).is_some());
    }

    #[test]
    fn zero_is_equal_whatever_its_sign() {
        assert_eq!(float(-0.0), float(0.0));
        assert_eq!(float(-0.0).cmp(&float(0.0)), Ordering::Equal);
        assert!(float(-1.5) < float(0.5));
    }

    #[test]
    fn to_int_drops_the_fraction_within_range() {
        assert_eq!(float(2.9).to_int(), Some(2));
        assert_eq!(float(-2.9).to_int(), Some(-2));
        assert_eq!(float(-9_223_372_036_854_775_808.0).to_int(), Some(i64::MIN));
        assert_eq!(float(9_223_372_036_854_775_808.0).to_int(), None);
        assert_eq!(float(-1e19).to_int(), None);
        assert_eq!(Float::from_int(i64::MAX).to_int(), None);
        assert_eq!(Float::from_int(-7).get(), -7.0);
    }
}
