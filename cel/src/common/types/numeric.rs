//! Cross-type comparison and equality rules for CEL's numeric types (`int`,
//! `uint`, and `double`).

use crate::common::types::{CelDouble, CelInt, CelUInt};
use crate::common::value::Val;
use crate::ExecutionError;
use std::cmp::Ordering;

/// A CEL numeric value, extracted without copying.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Number {
    Int(i64),
    UInt(u64),
    Double(f64),
}

impl Number {
    /// Extracts a numeric value from `val`, or `None` if `val` is not an `int`,
    /// `uint`, or `double`.
    ///
    /// Uses `downcast_ref` directly so non-numeric values are rejected in
    /// constant time without inspecting or copying them.
    pub(crate) fn of(val: &dyn Val) -> Option<Self> {
        if let Some(i) = val.downcast_ref::<CelInt>() {
            Some(Self::Int(*i.inner()))
        } else if let Some(u) = val.downcast_ref::<CelUInt>() {
            Some(Self::UInt(*u.inner()))
        } else {
            val.downcast_ref::<CelDouble>()
                .map(|d| Self::Double(*d.inner()))
        }
    }

    /// Orders `self` against `other`: `None` if either is `NaN`.
    pub(crate) fn partial_cmp(self, other: Self) -> Option<Ordering> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(&b)),
            (Self::UInt(a), Self::UInt(b)) => Some(a.cmp(&b)),
            (Self::Double(a), Self::Double(b)) => a.partial_cmp(&b),
            (Self::Int(a), Self::UInt(b)) => Some(cmp_int_uint(a, b)),
            (Self::UInt(a), Self::Int(b)) => Some(cmp_int_uint(b, a).reverse()),
            (Self::Int(a), Self::Double(b)) => (a as f64).partial_cmp(&b),
            (Self::Double(a), Self::Int(b)) => a.partial_cmp(&(b as f64)),
            (Self::UInt(a), Self::Double(b)) => (a as f64).partial_cmp(&b),
            (Self::Double(a), Self::UInt(b)) => a.partial_cmp(&(b as f64)),
        }
    }

    /// Orders `self` against `rhs`: `None` if `rhs` isn't a number, or if
    /// either is `NaN`.
    ///
    /// Unlike [`compare_val`](Self::compare_val), whose error holds a copy of
    /// `rhs`, this takes constant time regardless of `rhs`'s size.
    pub(crate) fn partial_cmp_val(self, rhs: &dyn Val) -> Option<Ordering> {
        self.partial_cmp(Self::of(rhs)?)
    }

    /// Implements [`Comparer::compare`](crate::common::traits::Comparer::compare)
    /// for `lhs`, reporting [`ExecutionError::values_not_comparable`] when `rhs`
    /// is not a comparable number.
    pub(crate) fn compare_val(
        self,
        lhs: &dyn Val,
        rhs: &dyn Val,
    ) -> Result<Ordering, ExecutionError> {
        self.partial_cmp_val(rhs)
            .ok_or_else(|| ExecutionError::values_not_comparable(lhs, rhs))
    }
}

fn cmp_int_uint(i: i64, u: u64) -> Ordering {
    // If `i` doesn't fit in `u64`, it is negative and therefore less than any `u64`.
    u64::try_from(i).map_or(Ordering::Less, |i| i.cmp(&u))
}

#[cfg(test)]
mod tests {
    use super::Number;
    use crate::common::types::{CelDouble, CelInt, CelString, CelUInt};
    use crate::common::value::Val;
    use std::cmp::Ordering;

    #[test]
    fn cross_type_ordering_is_antisymmetric() {
        let samples: Vec<Box<dyn Val>> = vec![
            Box::new(CelInt::from(i64::MIN)),
            Box::new(CelInt::from(-1)),
            Box::new(CelInt::from(0)),
            Box::new(CelInt::from(1)),
            Box::new(CelInt::from(i64::MAX)),
            Box::new(CelUInt::from(0)),
            Box::new(CelUInt::from(1)),
            Box::new(CelUInt::from(i64::MAX as u64)),
            Box::new(CelUInt::from(i64::MAX as u64 + 1)),
            Box::new(CelUInt::from(u64::MAX)),
            Box::new(CelDouble::from(f64::NEG_INFINITY)),
            Box::new(CelDouble::from(-1.5)),
            Box::new(CelDouble::from(-0.0)),
            Box::new(CelDouble::from(0.0)),
            Box::new(CelDouble::from(1.0)),
            Box::new(CelDouble::from(1.5)),
            Box::new(CelDouble::from(f64::INFINITY)),
            Box::new(CelDouble::from(f64::NAN)),
        ];
        for a in &samples {
            for b in &samples {
                let na = Number::of(a.as_ref()).unwrap();
                let nb = Number::of(b.as_ref()).unwrap();
                assert_eq!(
                    na.partial_cmp(nb),
                    nb.partial_cmp(na).map(Ordering::reverse),
                    "{a:?} vs {b:?}"
                );
                assert_eq!(a.equals(b.as_ref()), b.equals(a.as_ref()), "{a:?} vs {b:?}");
            }
        }
    }

    #[test]
    fn non_numeric_values_return_none() {
        let text = CelString::from("1");
        assert!(Number::of(&text).is_none());
        assert_eq!(Number::Int(1).partial_cmp_val(&text), None);
        assert_eq!(Number::UInt(1).partial_cmp_val(&text), None);
        assert_eq!(Number::Double(1.0).partial_cmp_val(&text), None);
    }
}
