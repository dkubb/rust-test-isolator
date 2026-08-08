//! The command-line surface of ARCHITECTURE Section 3.
//!
//! One positional `SELECTOR` is required; its meaning belongs to the
//! Git adapter, so clap preserves the value without interpreting it.
//! `--coverage` and `--mutate` conflict; with neither present the mode
//! is the default test mode. `--jobs` is a non-zero integer and
//! `--fail-fast` changes scheduling, not the definition of a passing
//! task. `--verbose` renders skipped-construct diagnostics without
//! changing structured output or the verdict.

#![expect(
    clippy::implicit_return,
    reason = "the surface code uses expression tails for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the documented command-surface order of ARCHITECTURE Section 3"
)]

use clap::Parser;
use core::num::NonZeroUsize;

/// The raw command surface clap collects.
#[expect(
    clippy::exhaustive_structs,
    reason = "the surface is the closed CLI contract of ARCHITECTURE Section 3"
)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap flags preserve the documented command surface; mode validation constrains their combinations"
)]
#[derive(Debug, Parser)]
#[command(name = "rust-test-isolator", disable_help_subcommand = true)]
pub struct Cli {
    /// Run unit and property tests in separate isolated coverage tasks
    /// and require zero uncovered target functions, lines, regions,
    /// and branches.
    #[arg(long, conflicts_with = "mutate")]
    pub coverage: bool,

    /// Run target-scoped mutation testing against unit tests.
    #[arg(long)]
    pub mutate: bool,

    /// Maximum concurrent verification tasks; defaults to the
    /// platform's available CPU count.
    #[arg(long, value_name = "N")]
    pub jobs: Option<NonZeroUsize>,

    /// Cancel outstanding tasks after the first failing task.
    #[arg(long)]
    pub fail_fast: bool,

    /// render deterministic skipped-construct diagnostics to standard
    /// error.
    #[arg(long)]
    pub verbose: bool,

    /// The change selector: `HEAD`, `<start>..<end>`, or `<start>..`.
    /// Selector meaning belongs to the Git adapter, not the shell.
    #[arg(value_name = "SELECTOR")]
    pub selector: String,
}

impl Cli {
    /// The mutually exclusive verification mode the flags select.
    #[inline]
    #[must_use]
    pub const fn mode(&self) -> Mode {
        if self.coverage {
            Mode::Coverage
        } else if self.mutate {
            Mode::Mutation
        } else {
            Mode::Test
        }
    }
}

/// One of the three mutually exclusive verification modes of IDEA
/// Section 3.
#[expect(
    clippy::exhaustive_enums,
    reason = "the mode set is closed by IDEA Section 3: adding a mode must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Run the scoped unit and property tests for each target function.
    Test,
    /// Run isolated per-class coverage tasks for each target function.
    Coverage,
    /// Run target-scoped mutation testing against unit tests.
    Mutation,
}

impl Mode {
    /// The stable lowercase name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Test => "test",
            Self::Coverage => "coverage",
            Self::Mutation => "mutation",
        }
    }
}

#[cfg(test)]
/// Command-surface tests: the happy path per flag plus the
/// design-defining refusals, grouped by the function under test.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the surface documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use super::Cli;
    use clap::Parser as _;

    /// Parses argv through the real clap surface.
    fn parse(arguments: &[&str]) -> Result<Cli, clap::Error> {
        let mut argv = vec!["rust-test-isolator"];
        argv.extend_from_slice(arguments);
        Cli::try_parse_from(argv)
    }

    mod try_parse_from {
        use super::parse;
        use clap::error::ErrorKind;
        use core::num::NonZeroUsize;

        #[test]
        fn accepts_a_bare_selector_with_default_flags() {
            let cli = parse(&["HEAD"]).expect("a bare selector must parse");
            assert_eq!(cli.selector, "HEAD");
            assert!(!cli.coverage);
            assert!(!cli.mutate);
            assert!(!cli.fail_fast);
            assert!(!cli.verbose);
            assert_eq!(cli.jobs, None);
        }

        #[test]
        fn preserves_a_range_selector_verbatim() {
            let cli = parse(&["main..HEAD"]).expect("a range selector must parse");
            assert_eq!(cli.selector, "main..HEAD");
        }

        #[test]
        fn accepts_jobs_and_fail_fast() {
            let cli = parse(&["--jobs", "2", "--fail-fast", "HEAD"]).expect("the flags must parse");
            assert_eq!(cli.jobs, NonZeroUsize::new(2));
            assert!(cli.fail_fast);
        }

        #[test]
        fn accepts_verbose_diagnostics() {
            let cli = parse(&["--verbose", "HEAD"]).expect("the flag must parse");
            assert!(cli.verbose);
        }

        #[test]
        fn requires_the_selector() {
            let error = parse(&[]).expect_err("a missing selector must refuse");
            assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
        }

        #[test]
        fn refuses_coverage_with_mutate() {
            let error =
                parse(&["--coverage", "--mutate", "HEAD"]).expect_err("the modes must conflict");
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict);
        }

        #[test]
        fn refuses_zero_jobs() {
            let error = parse(&["--jobs", "0", "HEAD"]).expect_err("zero jobs must refuse");
            assert_eq!(error.kind(), ErrorKind::ValueValidation);
        }

        #[test]
        fn renders_help() {
            let error = parse(&["--help"]).expect_err("help is delivered as a typed clap error");
            assert_eq!(error.kind(), ErrorKind::DisplayHelp);
        }
    }

    mod mode {
        use super::super::Mode;
        use super::parse;

        #[test]
        fn defaults_to_test() {
            let cli = parse(&["HEAD"]).expect("the flags must parse");
            assert_eq!(cli.mode(), Mode::Test);
        }

        #[test]
        fn selects_coverage() {
            let cli = parse(&["--coverage", "HEAD"]).expect("the flags must parse");
            assert_eq!(cli.mode(), Mode::Coverage);
        }

        #[test]
        fn selects_mutation() {
            let cli = parse(&["--mutate", "HEAD"]).expect("the flags must parse");
            assert_eq!(cli.mode(), Mode::Mutation);
        }
    }

    mod name {
        use super::super::Mode;

        #[test]
        fn every_mode_carries_its_stable_lowercase_name() {
            let expected = [
                (Mode::Test, "test"),
                (Mode::Coverage, "coverage"),
                (Mode::Mutation, "mutation"),
            ];
            for (mode, name) in expected {
                assert_eq!(mode.name(), name, "name mismatch for {mode:?}");
            }
        }
    }
}
