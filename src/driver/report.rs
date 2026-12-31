//! Typed run-report primitives and models produced by foreground verification.

use crate::workspace::NonProductionReason;
use core::fmt::{self, Display};
use core::num::NonZeroUsize;
use std::path::PathBuf;

/// Closed classification explaining why diff scoping skipped a non-production file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipReason {
    /// Non-Rust auxiliary file outside strict Cargo/toolchain configuration.
    AuxiliaryNonRustFile,
    /// Non-production, ineligible, or non-workspace Rust source file.
    NonProduction(NonProductionReason),
    /// Standalone `Cargo.toml` outside the active workspace member set.
    NonWorkspaceCargoManifest,
}

impl SkipReason {
    /// Stable human-readable label emitted in JSON and journal `skipped` entries.
    #[inline]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuxiliaryNonRustFile => "auxiliary non-Rust file",
            Self::NonProduction(reason) => reason.as_str(),
            Self::NonWorkspaceCargoManifest => "non-workspace Cargo manifest",
        }
    }
}

impl Display for SkipReason {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A changed path outside testable workspace production targets that diff scoping skipped cleanly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SkippedFile {
    /// Workspace-relative path of the skipped change.
    pub path: PathBuf,
    /// Classification explaining why RTI skipped this file.
    pub reason: SkipReason,
}

/// 1-based line and character column computed from a UTF-8 byte offset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceLocation {
    /// 1-based character column within `line`.
    pub column: NonZeroUsize,
    /// 1-based line number within the source file.
    pub line: NonZeroUsize,
}

#[cfg(test)]
mod tests {
    mod skip_reason {
        use super::super::SkipReason;
        use crate::workspace::NonProductionReason;

        const ALL: [(SkipReason, &str); 5] = [
            (SkipReason::AuxiliaryNonRustFile, "auxiliary non-Rust file"),
            (
                SkipReason::NonProduction(NonProductionReason::IneligibleCargoTarget),
                "ineligible Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonProductionCargoTarget),
                "non-production Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonWorkspaceCargoPackage),
                "non-workspace Cargo package",
            ),
            (
                SkipReason::NonWorkspaceCargoManifest,
                "non-workspace Cargo manifest",
            ),
        ];

        mod as_str {
            use super::ALL;

            #[test]
            fn returns_exact_stable_label_for_every_variant() {
                for (reason, expected) in ALL {
                    assert_eq!(reason.as_str(), expected);
                }
            }
        }

        mod display {
            mod fmt {
                use super::super::ALL;

                #[test]
                fn formats_each_variant_with_its_stable_label() {
                    for (reason, expected) in ALL {
                        assert_eq!(reason.to_string(), expected);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod skip_reason {
        use super::super::SkipReason;
        use crate::workspace::NonProductionReason;
        use proptest::test_runner::{Config, FileFailurePersistence};

        const ALL: [(SkipReason, &str); 5] = [
            (SkipReason::AuxiliaryNonRustFile, "auxiliary non-Rust file"),
            (
                SkipReason::NonProduction(NonProductionReason::IneligibleCargoTarget),
                "ineligible Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonProductionCargoTarget),
                "non-production Cargo target",
            ),
            (
                SkipReason::NonProduction(NonProductionReason::NonWorkspaceCargoPackage),
                "non-workspace Cargo package",
            ),
            (
                SkipReason::NonWorkspaceCargoManifest,
                "non-workspace Cargo manifest",
            ),
        ];

        fn config() -> Config {
            Config {
                cases: 16,
                failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                    "proptest-regressions/lib.txt",
                ))),
                ..Config::default()
            }
        }

        mod as_str {
            use super::{ALL, config};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(config())]
                #[test]
                fn maps_every_variant_to_distinct_nonblank_label(prefix in "[a-z]{1,8}") {
                    for (reason, expected) in ALL {
                        prop_assert_eq!(reason.as_str(), expected);
                        prop_assert!(!reason.as_str().trim().is_empty());
                        prop_assert_eq!(
                            format!("{prefix}:{}", reason.as_str()),
                            format!("{prefix}:{expected}")
                        );
                    }
                }
            }
        }

        mod display {
            mod fmt {
                use super::super::{ALL, config};
                use proptest::prelude::*;

                proptest! {
                    #![proptest_config(config())]
                    #[test]
                    fn matches_as_str_for_every_variant(prefix in "[a-z]{1,8}") {
                        for (reason, expected) in ALL {
                            prop_assert_eq!(reason.to_string(), expected);
                            prop_assert_eq!(
                                format!("{prefix}:{reason}"),
                                format!("{prefix}:{expected}")
                            );
                        }
                    }
                }
            }
        }
    }
}
