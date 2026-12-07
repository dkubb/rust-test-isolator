//! Canonical Git tree and blob object identifiers.

use vs::{HexFixedLower, Or, StringError, refinement};

/// Canonical Git object ID rule accepting 40-char SHA-1 or 64-char SHA-256 lowercase hex.
type GitObjectIdRule = Or<HexFixedLower<40>, HexFixedLower<64>>;

refinement! {
    /// A full lowercase Git tree object ID in either supported repository format.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub GitTreeId: String, GitObjectIdRule;
    impl Display;

    /// Rejection when an input is not a canonical 40- or 64-character lowercase hex Git tree ID.
    #[derive(Clone, Copy)]
    #[expect(
        clippy::exhaustive_enums,
        reason = "canonical Git tree ID rejections are closed over BadLength and BadChar"
    )]
    error [StringError; 2] => pub GitTreeIdError {
        /// Input length is neither 40 (SHA-1) nor 64 (SHA-256) bytes.
        [StringError::BadHexLength { actual }, StringError::BadHexLength { .. }] => BadLength {
            /// Observed UTF-8 byte length.
            actual: usize,
        }: "invalid Git tree ID length {actual}",
        /// Input has a valid length but contains a non-lowercase-hex character.
        [StringError::BadChar { offset }, StringError::BadHexLength { .. }]
        | [StringError::BadHexLength { .. }, StringError::BadChar { offset }] => BadChar {
            /// UTF-8 byte offset of the offending character.
            offset: usize,
        }: "invalid Git tree ID character at byte offset {offset}",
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

refinement! {
    /// A full lowercase Git blob object ID in either supported repository format.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub GitBlobId: String, GitObjectIdRule;
    impl Display;

    /// Rejection when an input is not a canonical 40- or 64-character lowercase hex Git blob ID.
    #[derive(Clone, Copy)]
    #[expect(
        clippy::exhaustive_enums,
        reason = "canonical Git blob ID rejections are closed over BadLength and BadChar"
    )]
    error [StringError; 2] => pub GitBlobIdError {
        /// Input length is neither 40 (SHA-1) nor 64 (SHA-256) bytes.
        [StringError::BadHexLength { actual }, StringError::BadHexLength { .. }] => BadLength {
            /// Observed UTF-8 byte length.
            actual: usize,
        }: "invalid Git blob ID length {actual}",
        /// Input has a valid length but contains a non-lowercase-hex character.
        [StringError::BadChar { offset }, StringError::BadHexLength { .. }]
        | [StringError::BadHexLength { .. }, StringError::BadChar { offset }] => BadChar {
            /// UTF-8 byte offset of the offending character.
            offset: usize,
        }: "invalid Git blob ID character at byte offset {offset}",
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

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "fixture IDs must round-trip through JSON and Display"
    )]
    use super::{GitBlobId, GitBlobIdError, GitTreeId, GitTreeIdError};
    use serde_json::{from_value, json, to_value};

    /// Exercise canonical tree-ID parsing, deserialization, and projection.
    pub(super) fn check_tree_id(valid: &str) {
        let parsed = GitTreeId::try_new(valid.to_owned()).expect("valid tree ID");
        assert_eq!(parsed.as_inner(), valid);
        assert_eq!(parsed.to_string(), valid);
        assert_eq!(to_value(&parsed).expect("serialize tree ID"), json!(valid));
        let decoded: GitTreeId = from_value(json!(valid)).expect("deserialize tree ID");
        assert_eq!(decoded, parsed);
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

    /// Exercise canonical blob-ID parsing, deserialization, and projection.
    pub(super) fn check_blob_id(valid: &str) {
        let parsed = GitBlobId::try_new(valid.to_owned()).expect("valid blob ID");
        assert_eq!(parsed.as_inner(), valid);
        assert_eq!(parsed.to_string(), valid);
        assert_eq!(to_value(&parsed).expect("serialize blob ID"), json!(valid));
        let decoded: GitBlobId = from_value(json!(valid)).expect("deserialize blob ID");
        assert_eq!(decoded, parsed);
        for (invalid, expected) in [
            (
                "wrong-blob".to_owned(),
                GitBlobIdError::BadLength { actual: 10 },
            ),
            ("A".repeat(40), GitBlobIdError::BadChar { offset: 0 }),
            ("g".repeat(64), GitBlobIdError::BadChar { offset: 0 }),
            ("a".repeat(39), GitBlobIdError::BadLength { actual: 39 }),
            ("0".repeat(41), GitBlobIdError::BadLength { actual: 41 }),
            ("f".repeat(65), GitBlobIdError::BadLength { actual: 65 }),
        ] {
            assert_eq!(
                GitBlobId::try_new(invalid.clone()).expect_err("invalid blob ID"),
                expected
            );
            assert_eq!(
                from_value::<GitBlobId>(json!(invalid))
                    .expect_err("invalid JSON blob ID")
                    .to_string(),
                expected.to_string()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    mod git_oids {
        use super::super::test_support::{check_blob_id, check_tree_id};

        #[test]
        fn accepts_only_canonical_sha1_and_sha256_ids() {
            for valid in ["0".repeat(40), "f".repeat(64)] {
                check_tree_id(&valid);
                check_blob_id(&valid);
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod git_oids {
        use super::super::test_support::{check_blob_id, check_tree_id};
        use super::super::{GitBlobId, GitTreeId};
        use crate::checkout::test_support::cases;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(cases(8))]
            #[test]
            fn accepts_only_generated_canonical_ids(
                tree in any::<GitTreeId>(),
                blob in any::<GitBlobId>(),
                sha1 in "[0-9a-f]{40}",
                sha256 in "[0-9a-f]{64}",
            ) {
                check_tree_id(tree.as_inner());
                check_blob_id(blob.as_inner());
                check_tree_id(&sha1);
                check_tree_id(&sha256);
                check_blob_id(&sha1);
                check_blob_id(&sha256);
            }
        }
    }
}
