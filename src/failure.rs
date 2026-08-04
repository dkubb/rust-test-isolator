//! The failure taxonomy of ARCHITECTURE Section 11.2.
//!
//! Only the scaffold's typed not-implemented refusal exists so far.
//! The exact numeric exit-code table is fixed with the first evidence
//! schema version; until then the codes here are provisional, with
//! only two commitments: exit zero means success, and clap's usage
//! errors exit 2.

#![expect(
    clippy::implicit_return,
    reason = "the taxonomy uses expression tails for readability"
)]

use crate::cli::Mode;
use core::fmt;

/// One typed, user-visible refusal.
#[expect(
    clippy::exhaustive_enums,
    reason = "the taxonomy of ARCHITECTURE Section 11.2 is closed per schema version: adding a refusal must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The requested mode is specified but not yet implemented; nothing
    /// was inspected and nothing ran (PLAN Stage 0.2 acceptance).
    NotImplemented {
        /// The verification mode the invocation requested.
        mode: Mode,
    },
}

impl Failure {
    /// The process exit code this refusal carries. Provisional until
    /// the first schema version fixes the table; `70` mirrors the BSD
    /// `EX_SOFTWARE` convention for internal, not-user-caused failure.
    #[inline]
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::NotImplemented { .. } => 70,
        }
    }
}

impl fmt::Display for Failure {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NotImplemented { mode } => write!(
                f,
                "rust-test-isolator: {} mode is not implemented yet; \
                 no repository state was read and no task ran",
                mode.name()
            ),
        }
    }
}

#[cfg(test)]
/// Failure-taxonomy tests: exit-code pinning and message shape,
/// grouped by the function under test.
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use crate::cli::Mode;
    use crate::failure::Failure;

    mod exit_code {
        use super::{Failure, Mode};

        #[test]
        fn not_implemented_exits_seventy_for_every_mode() {
            for mode in [Mode::Test, Mode::Coverage, Mode::Mutation] {
                assert_eq!(
                    Failure::NotImplemented { mode }.exit_code(),
                    70,
                    "exit code mismatch for {mode:?}"
                );
            }
        }

        #[test]
        fn no_refusal_reuses_success_or_the_usage_code() {
            let refusal = Failure::NotImplemented { mode: Mode::Test };
            assert_ne!(refusal.exit_code(), 0, "exit zero is reserved for success");
            assert_ne!(
                refusal.exit_code(),
                2,
                "exit two is reserved for usage errors"
            );
        }
    }

    mod display {
        use super::{Failure, Mode};

        #[test]
        fn names_the_requested_mode_and_declares_nothing_ran() {
            let message = Failure::NotImplemented {
                mode: Mode::Coverage,
            }
            .to_string();
            assert_eq!(
                message,
                "rust-test-isolator: coverage mode is not implemented yet; \
                 no repository state was read and no task ran"
            );
        }
    }
}
