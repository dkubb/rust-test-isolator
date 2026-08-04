//! Beta fixture library duplicating alpha's contract names to force
//! package-scoped selection.

/// Classifies magnitude with a lower threshold than alpha's.
pub fn describe(value: u64) -> &'static str {
    if value > 10 {
        "large"
    } else {
        "small"
    }
}

#[cfg(test)]
mod tests {
    mod describe {
        #[test]
        fn one_is_small() {
            assert_eq!(crate::describe(1), "small");
        }
    }
}

#[cfg(test)]
mod proptests {
    mod describe {
        #[test]
        fn classification_is_total() {
            for value in 0..32_u64 {
                assert!(matches!(crate::describe(value), "small" | "large"));
            }
        }
    }
}
