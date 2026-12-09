//! Canonical Git tree and blob object identifiers.

/// A full lowercase Git tree object ID in either supported repository format.
#[verin::domain(bytes(40 | 64), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitTreeId(String);

/// A full lowercase Git blob object ID in either supported repository format.
#[verin::domain(bytes(40 | 64), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitBlobId(String);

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
                GitTreeIdError::ByteLen { actual: 10 },
            ),
            (
                "A".repeat(40),
                GitTreeIdError::InvalidChar {
                    byte_offset: 0,
                    ch: 'A',
                },
            ),
            (
                "g".repeat(64),
                GitTreeIdError::InvalidChar {
                    byte_offset: 0,
                    ch: 'g',
                },
            ),
            ("a".repeat(39), GitTreeIdError::ByteLen { actual: 39 }),
            ("0".repeat(41), GitTreeIdError::ByteLen { actual: 41 }),
            ("f".repeat(65), GitTreeIdError::ByteLen { actual: 65 }),
        ] {
            assert_eq!(
                GitTreeId::try_new(invalid.clone()).expect_err("invalid tree ID"),
                expected
            );
            let _err = from_value::<GitTreeId>(json!(invalid)).expect_err("invalid JSON tree ID");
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
                GitBlobIdError::ByteLen { actual: 10 },
            ),
            (
                "A".repeat(40),
                GitBlobIdError::InvalidChar {
                    byte_offset: 0,
                    ch: 'A',
                },
            ),
            (
                "g".repeat(64),
                GitBlobIdError::InvalidChar {
                    byte_offset: 0,
                    ch: 'g',
                },
            ),
            ("a".repeat(39), GitBlobIdError::ByteLen { actual: 39 }),
            ("0".repeat(41), GitBlobIdError::ByteLen { actual: 41 }),
            ("f".repeat(65), GitBlobIdError::ByteLen { actual: 65 }),
        ] {
            assert_eq!(
                GitBlobId::try_new(invalid.clone()).expect_err("invalid blob ID"),
                expected
            );
            let _err = from_value::<GitBlobId>(json!(invalid)).expect_err("invalid JSON blob ID");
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
            #![proptest_config(cases(256))]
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
