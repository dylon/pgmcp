//! Closed Fibonacci work-estimate domain.
//!
//! `0` is not a duration. It means explicitly unweighted/unknown and is
//! converted to a positive empirical prior only inside scheduler arithmetic.

use serde::{Deserialize, Serialize};

pub const FIBONACCI_WEIGHTS: [u8; 11] = [0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FibonacciWeight(u8);

impl FibonacciWeight {
    pub const UNWEIGHTED: Self = Self(0);
    pub const MAX: Self = Self(89);

    pub fn new(value: u8) -> Option<Self> {
        FIBONACCI_WEIGHTS.contains(&value).then_some(Self(value))
    }

    pub fn from_f32(value: f32) -> Option<Self> {
        if !value.is_finite() || value.fract() != 0.0 || !(0.0..=89.0).contains(&value) {
            return None;
        }
        Self::new(value as u8)
    }

    pub const fn get(self) -> u8 {
        self.0
    }

    pub const fn requires_decomposition(self) -> bool {
        self.0 > 1
    }

    /// Round an increased raw estimate upward to the closed scale. Values over
    /// the planning cap remain 89 and therefore demand decomposition rather
    /// than silently inventing another scale value.
    pub fn ceiling(raw: u32) -> Self {
        FIBONACCI_WEIGHTS
            .iter()
            .copied()
            .find(|candidate| u32::from(*candidate) >= raw)
            .and_then(Self::new)
            .unwrap_or(Self::MAX)
    }
}

impl Default for FibonacciWeight {
    fn default() -> Self {
        Self::UNWEIGHTED
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary_is_closed_and_pinned() {
        assert_eq!(FIBONACCI_WEIGHTS, [0, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89]);
        for value in 0..=89 {
            assert_eq!(
                FibonacciWeight::new(value).is_some(),
                FIBONACCI_WEIGHTS.contains(&value)
            );
        }
    }

    #[test]
    fn ceiling_is_monotone_and_capped() {
        let mut prior = 0;
        for raw in 0..=256 {
            let next = FibonacciWeight::ceiling(raw).get();
            assert!(next >= prior);
            assert!(FIBONACCI_WEIGHTS.contains(&next));
            prior = next;
        }
        assert_eq!(FibonacciWeight::ceiling(256).get(), 89);
    }
}
