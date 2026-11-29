//! Canonical Git object names for compiler evidence.

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};

/// A full lowercase Git tree object ID in either supported repository format.
#[derive(Serialize)]
pub(super) struct GitTreeId(String);

impl GitTreeId {
    /// Parse a full lowercase Git tree object ID in either supported repository format.
    pub(super) fn parse(value: String) -> Result<Self, &'static str> {
        if valid_object_id(&value) {
            Ok(Self(value))
        } else {
            Err("invalid parent evidence tree ID")
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "use Serde's default deserialize_in_place implementation"
)]
impl<'de> Deserialize<'de> for GitTreeId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(value).map_err(D::Error::custom)
    }
}

/// Validate the full lowercase hex spelling shared by SHA-1 and SHA-256 Git objects.
pub(super) fn valid_object_id(identity: &str) -> bool {
    matches!(identity.len(), 40 | 64)
        && identity
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

impl AsRef<str> for GitTreeId {
    /// View the canonical object ID without exposing the stored string.
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "fixture IDs must round-trip through JSON and AsRef"
    )]
    use super::GitTreeId;
    use serde_json::{from_value, json, to_value};

    /// Exercise canonical tree-ID parsing, deserialization, and reference projection.
    pub(super) fn check_tree_id(valid: &str) {
        let parsed = GitTreeId::parse(valid.to_owned()).expect("valid tree ID");
        assert_eq!(parsed.as_ref(), valid);
        assert_eq!(to_value(&parsed).expect("serialize tree ID"), json!(valid));
        let decoded: GitTreeId = from_value(json!(valid)).expect("deserialize tree ID");
        assert_eq!(decoded.as_ref(), valid);
        for invalid in [
            "wrong-tree".to_owned(),
            "A".repeat(40),
            "g".repeat(64),
            "a".repeat(39),
            "0".repeat(41),
            "f".repeat(65),
        ] {
            assert!(GitTreeId::parse(invalid.clone()).is_err());
            assert!(from_value::<GitTreeId>(json!(invalid)).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    mod git_tree_id {
        use super::super::test_support::check_tree_id;

        mod as_ref {
            mod str {
                use super::super::check_tree_id;
                #[test]
                fn projects_sha1_and_sha256_ids() {
                    check_tree_id(&"0".repeat(40));
                    check_tree_id(&"f".repeat(64));
                }
            }
        }
        mod deserialize {
            use super::check_tree_id;
            #[test]
            fn accepts_only_canonical_lowercase_hex_ids() {
                check_tree_id(&"0".repeat(40));
                check_tree_id(&"f".repeat(64));
            }
        }
        mod parse {
            use super::check_tree_id;
            #[test]
            fn accepts_only_canonical_lowercase_hex_ids() {
                check_tree_id(&"0".repeat(40));
                check_tree_id(&"f".repeat(64));
            }
        }
    }
    mod valid_object_id {
        use super::super::valid_object_id;
        #[test]
        fn accepts_only_canonical_sha1_and_sha256_ids() {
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
    mod git_tree_id {
        use super::super::test_support::check_tree_id;
        use crate::nominal::test_support::cases;

        mod as_ref {
            mod str {
                use super::super::{cases, check_tree_id};
                use proptest::prelude::*;
                proptest! {
                    #![proptest_config(cases())]
                    #[test]
                    fn projects_generated_ids(sha1 in "[0-9a-f]{40}", sha256 in "[0-9a-f]{64}") {
                        check_tree_id(&sha1);
                        check_tree_id(&sha256);
                    }
                }
            }
        }
        mod deserialize {
            use super::{cases, check_tree_id};
            use proptest::prelude::*;
            proptest! {
                #![proptest_config(cases())]
                #[test]
                fn accepts_only_generated_canonical_ids(sha1 in "[0-9a-f]{40}", sha256 in "[0-9a-f]{64}") {
                    check_tree_id(&sha1);
                    check_tree_id(&sha256);
                }
            }
        }
        mod parse {
            use super::{cases, check_tree_id};
            use proptest::prelude::*;
            proptest! {
                #![proptest_config(cases())]
                #[test]
                fn accepts_only_generated_canonical_ids(sha1 in "[0-9a-f]{40}", sha256 in "[0-9a-f]{64}") {
                    check_tree_id(&sha1);
                    check_tree_id(&sha256);
                }
            }
        }
    }
    mod valid_object_id {
        use super::super::valid_object_id;
        use crate::nominal::test_support::cases;
        use proptest::prelude::*;
        proptest! {
            #![proptest_config(cases())]
            #[test]
            fn accepts_only_generated_canonical_ids(sha1 in "[0-9a-f]{40}", sha256 in "[0-9a-f]{64}") {
                let oversized = format!("{sha1}0");
                let upper = format!("A{}", sha1.get(1..).unwrap_or(""));
                let non_hex = format!("g{}", sha256.get(1..).unwrap_or(""));
                prop_assert!(valid_object_id(&sha1));
                prop_assert!(valid_object_id(&sha256));
                prop_assert!(!valid_object_id(&oversized));
                prop_assert!(!valid_object_id(&upper));
                prop_assert!(!valid_object_id(&non_hex));
            }
        }
    }
}
