//! Qualified declaration paths with external test-file provenance preserved from diff scoping.

use serde::Serialize;
use std::path::PathBuf;

/// One changed file requiring foundation qualification, carrying external test provenance.
#[derive(Debug, Eq, PartialEq)]
#[expect(
    clippy::field_scoped_visibility_modifiers,
    clippy::redundant_pub_crate,
    reason = "crate-private declaration provenance type avoids exposing internal driver state"
)]
pub(crate) struct QualifiedDeclaration {
    /// Whether this path resolved to an external `#[cfg(test)]` file owned by a production source.
    pub(crate) external_test: bool,
    /// Workspace-relative path of the changed file.
    pub(crate) path: PathBuf,
}

impl Serialize for QualifiedDeclaration {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.path.serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    mod qualified_declaration {
        mod serialize {
            use super::super::super::QualifiedDeclaration;
            use serde_json::json;
            use std::path::PathBuf;

            #[test]
            fn serializes_only_the_workspace_relative_path() {
                let inline = QualifiedDeclaration {
                    external_test: false,
                    path: PathBuf::from("src/lib.rs"),
                };
                let external = QualifiedDeclaration {
                    external_test: true,
                    path: PathBuf::from("src/tests.rs"),
                };
                assert_eq!(
                    serde_json::to_value(&inline).ok(),
                    Some(json!("src/lib.rs"))
                );
                assert_eq!(
                    serde_json::to_value(&external).ok(),
                    Some(json!("src/tests.rs"))
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod qualified_declaration {
        mod serialize {
            use super::super::super::QualifiedDeclaration;
            use proptest::prelude::*;
            use proptest::test_runner::FileFailurePersistence;
            use serde_json::json;
            use std::path::PathBuf;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 8, failure_persistence: Some(Box::new(FileFailurePersistence::Direct("proptest-regressions/lib.txt"))), ..ProptestConfig::default() })]

                #[test]
                fn serializes_generated_declaration_paths(
                    name in "[a-z][a-z0-9_]{0,10}",
                    external_test in any::<bool>(),
                ) {
                    let rel = format!("src/{name}.rs");
                    let declaration = QualifiedDeclaration {
                        external_test,
                        path: PathBuf::from(&rel),
                    };
                    prop_assert_eq!(serde_json::to_value(&declaration).ok(), Some(json!(rel)));
                }
            }
        }
    }
}
