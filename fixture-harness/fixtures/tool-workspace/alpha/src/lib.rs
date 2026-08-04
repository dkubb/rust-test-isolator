//! Alpha fixture library exercising the tests/proptests convention
//! with deliberate gaps.

/// Doubles `value` until it reaches `limit`.
pub fn double_until(mut value: u64, limit: u64) -> u64 {
    while value < limit {
        value = value * 2;
    }
    value
}

/// Classifies magnitude through the private helper.
pub fn describe(value: u64) -> &'static str {
    if is_large(value) {
        "large"
    } else {
        "small"
    }
}

/// A token without `Default` so body-replacement mutants are unviable.
pub struct Token {
    /// The wrapped value.
    pub value: u64,
}

/// Issues a token for the value.
pub fn issue_token(value: u64) -> Token {
    Token { value }
}

fn is_large(value: u64) -> bool {
    value > 100
}

#[cfg(test)]
mod tests {
    mod double_until {
        #[test]
        fn doubles_three_past_one_hundred() {
            assert_eq!(crate::double_until(3, 100), 192);
        }

        #[test]
        #[ignore = "deliberate ignored fixture test"]
        fn ignored_probe() {
            assert_eq!(crate::double_until(1, 1), 1);
        }
    }

    mod describe {
        #[test]
        fn one_is_small() {
            assert_eq!(crate::describe(1), "small");
        }
    }

    mod issue_token {
        #[test]
        fn preserves_value() {
            assert_eq!(crate::issue_token(7).value, 7);
        }
    }
}

#[cfg(test)]
mod proptests {
    mod double_until {
        #[test]
        fn result_reaches_limit_for_small_inputs() {
            for value in 1..8_u64 {
                assert!(crate::double_until(value, 100) >= 100);
            }
        }
    }
}
