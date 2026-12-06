//! Canonical Git object names for compiler evidence.

use vs::{HexFixedLower, Or, Rule as _, StringError, refinement};

/// Canonical Git object ID rule accepting 40-char SHA-1 or 64-char SHA-256 lowercase hex.
type GitObjectIdRule = Or<HexFixedLower<40>, HexFixedLower<64>>;

refinement! {
    /// A full lowercase Git tree object ID in either supported repository format.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub(super) GitTreeId: String, GitObjectIdRule;

    /// Rejection when an input is not a canonical 40- or 64-character lowercase hex Git object ID.
    #[derive(Clone, Copy)]
    error [StringError; 2] => pub(super) GitTreeIdError {
        /// Input length is neither 40 (SHA-1) nor 64 (SHA-256) bytes.
        [StringError::BadHexLength { actual }, StringError::BadHexLength { .. }] => BadLength {
            /// Observed UTF-8 byte length.
            actual: usize,
        }: "invalid parent evidence tree ID length {actual}",
        /// Input has a valid length but contains a non-lowercase-hex character.
        [StringError::BadChar { offset }, StringError::BadHexLength { .. }]
        | [StringError::BadHexLength { .. }, StringError::BadChar { offset }] => BadChar {
            /// UTF-8 byte offset of the offending character.
            offset: usize,
        }: "invalid parent evidence tree ID character at byte offset {offset}",
        unreachable [StringError::BadChar { .. }, StringError::BadChar { .. }]
            | [
                StringError::ByteLenOutOfRange { .. }
                | StringError::CharCountOutOfRange { .. }
                | StringError::Empty
                | StringError::BadFirstChar,
                _,
            ]
            | [
                _,
                StringError::ByteLenOutOfRange { .. }
                | StringError::CharCountOutOfRange { .. }
                | StringError::Empty
                | StringError::BadFirstChar,
            ],
    }
}

/// Validate the full lowercase hex spelling shared by SHA-1 and SHA-256 Git objects.
pub(super) fn valid_object_id(identity: &str) -> bool {
    GitObjectIdRule::accepts(identity)
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "fixture IDs must round-trip through JSON and AsRef"
    )]
    use super::{GitTreeId, GitTreeIdError};
    use serde_json::{from_value, json, to_value};

    /// Exercise canonical tree-ID parsing, deserialization, and reference projection.
    pub(super) fn check_tree_id(valid: &str) {
        let parsed = GitTreeId::try_new(valid.to_owned()).expect("valid tree ID");
        assert_eq!(parsed.as_inner(), valid);
        assert_eq!(to_value(&parsed).expect("serialize tree ID"), json!(valid));
        let decoded: GitTreeId = from_value(json!(valid)).expect("deserialize tree ID");
        assert_eq!(decoded.as_inner(), valid);
        for (invalid, expected) in [
            (
                "wrong-tree".to_owned(),
                GitTreeIdError::BadLength { actual: 10 },
            ),
            ("A".repeat(40), GitTreeIdError::BadChar { offset: 0 }),
            ("g".repeat(64), GitTreeIdError::BadChar { offset: 0 }),
            ("a".repeat(39), GitTreeIdError::BadLength { actual: 39 }),
            ("0".repeat(41), GitTreeIdError::BadLength { actual: 41 }),
            ("f".repeat(65), GitTreeIdError::BadLength { actual: 65 }),
        ] {
            assert_eq!(
                GitTreeId::try_new(invalid.clone()).expect_err("invalid tree ID"),
                expected
            );
            assert_eq!(
                from_value::<GitTreeId>(json!(invalid))
                    .expect_err("invalid JSON tree ID")
                    .to_string(),
                expected.to_string()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    mod valid_object_id {
        use super::super::test_support::check_tree_id;
        use super::super::valid_object_id;
        #[test]
        fn accepts_only_canonical_sha1_and_sha256_ids() {
            check_tree_id(&"0".repeat(40));
            check_tree_id(&"f".repeat(64));
            assert!(valid_object_id(&"0".repeat(40)));
            assert!(valid_object_id(&"f".repeat(64)));
            assert!(!valid_object_id(&"A".repeat(40)));
            assert!(!valid_object_id(&"g".repeat(64)));
            assert!(!valid_object_id(&"0".repeat(39)));
        }
    }
}

#[cfg(test)]
mod proptests {
    mod valid_object_id {
        use super::super::test_support::check_tree_id;
        use super::super::{GitTreeId, valid_object_id};
        use crate::nominal::test_support::cases;
        use proptest::prelude::*;
        proptest! {
            #![proptest_config(cases())]
            #[test]
            fn accepts_only_generated_canonical_ids(generated in any::<GitTreeId>(), sha1 in "[0-9a-f]{40}", sha256 in "[0-9a-f]{64}") {
                let oversized = format!("{sha1}0");
                let upper = format!("A{}", sha1.get(1..).unwrap_or(""));
                let non_hex = format!("g{}", sha256.get(1..).unwrap_or(""));
                check_tree_id(generated.as_inner());
                check_tree_id(&sha1);
                check_tree_id(&sha256);
                prop_assert!(valid_object_id(generated.as_inner()));
                prop_assert!(valid_object_id(&sha1));
                prop_assert!(valid_object_id(&sha256));
                prop_assert!(!valid_object_id(&oversized));
                prop_assert!(!valid_object_id(&upper));
                prop_assert!(!valid_object_id(&non_hex));
            }
        }
    }
}
