//! The supported verification-tool version table and preflight probe
//! (ARCHITECTURE Section 9.1; IDEA Section 5.5's pin requirement).
//!
//! Every external schema proven by this spike is pinned to the tool
//! version it was captured from, because none of the documents carry a
//! usable schema version of their own: the nextest list document has
//! no version field, the LLVM export version rides on the toolchain,
//! and the mutants documents identify only the writing tool. The
//! preflight probe therefore runs each tool's `--version`, parses the
//! first line, and compares name, version, and pinned build metadata
//! against this table before any contract is trusted. A mismatch is a
//! refusal, not a warning.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the probe lifecycle from table to verification"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]

use crate::coverage::BRANCH_COVERAGE_TOOLCHAIN;
use crate::workspace::{REMOVED_VARIABLES, STABLE_TOOLCHAIN};
use core::error;
use core::fmt;
use std::process::Command;

/// One pinned tool: how to probe it and exactly what it must report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pin {
    /// The tool name the version line must start with.
    pub tool: &'static str,

    /// The version token the version line must carry.
    pub version: &'static str,

    /// The pinned build metadata after the version token, when the
    /// tool reports any; `None` accepts an absent remainder only.
    pub build: Option<&'static str>,

    /// The rustup toolchain the probe pins explicitly.
    pub toolchain: &'static str,

    /// The probed program.
    pub program: &'static str,

    /// The probe arguments.
    pub arguments: &'static [&'static str],
}

/// The supported verification tools, exactly as proven by this spike.
pub const SUPPORTED: [Pin; 6] = [
    Pin {
        tool: "cargo",
        version: "1.98.1",
        build: Some("(797e8a9bc 2026-08-05)"),
        toolchain: STABLE_TOOLCHAIN,
        program: "cargo",
        arguments: &["--version"],
    },
    Pin {
        tool: "cargo-nextest",
        version: "0.9.122",
        build: Some("(14513ce84 2026-01-14)"),
        toolchain: STABLE_TOOLCHAIN,
        program: "cargo",
        arguments: &["nextest", "--version"],
    },
    Pin {
        tool: "cargo-llvm-cov",
        version: "0.8.7",
        build: None,
        toolchain: STABLE_TOOLCHAIN,
        program: "cargo",
        arguments: &["llvm-cov", "--version"],
    },
    Pin {
        tool: "cargo-mutants",
        version: "27.1.0",
        build: None,
        toolchain: STABLE_TOOLCHAIN,
        program: "cargo",
        arguments: &["mutants", "--version"],
    },
    Pin {
        tool: "rustc",
        version: "1.98.1",
        build: Some("(48a229cea 2026-09-01)"),
        toolchain: STABLE_TOOLCHAIN,
        program: "rustc",
        arguments: &["--version"],
    },
    Pin {
        tool: "rustc",
        version: "1.100.0-nightly",
        build: Some("(2e2b193f8 2026-09-02)"),
        toolchain: BRANCH_COVERAGE_TOOLCHAIN,
        program: "rustc",
        arguments: &["--version"],
    },
];

/// One failure while probing or verifying a tool version.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug)]
pub enum Error {
    /// The probe process could not run or exited non-zero.
    Probe {
        /// The rendered probe failure.
        detail: String,
    },
    /// The version output's first line did not carry a tool name and
    /// version token.
    Parse {
        /// The rejected first line.
        line: String,
    },
    /// The probed tool is not the pinned tool at the pinned version.
    Unsupported {
        /// The pinned expectation, rendered.
        expected: String,
        /// The probed reality, rendered.
        found: String,
    },
}

impl fmt::Display for Error {
    #[inline]
    #[expect(
        clippy::use_debug,
        reason = "a rejected version line is untrusted tool output; Debug formatting escapes it"
    )]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Probe { detail } => write!(f, "version probe failed: {detail}"),
            Self::Parse { line } => {
                write!(f, "version line {line:?} has no tool name and version")
            }
            Self::Unsupported { expected, found } => {
                write!(
                    f,
                    "unsupported tool version: expected {expected}, found {found}"
                )
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {
    #[inline]
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Probe { .. } | Self::Parse { .. } | Self::Unsupported { .. } => None,
        }
    }
}

/// One parsed version line.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// The reported tool name.
    pub tool: String,

    /// The reported version token.
    pub version: String,

    /// The remainder of the line, when present.
    pub build: Option<String>,
}

/// Parses the first line of a `--version` output into its tool name,
/// version token, and optional build remainder.
///
/// # Errors
///
/// Returns an error when the first line has fewer than two tokens.
#[inline]
pub fn parse_first_line(output: &str) -> Result<Report, Error> {
    let line = output.lines().next().unwrap_or_default();
    let mut tokens = line.split_whitespace();
    let (Some(tool), Some(version)) = (tokens.next(), tokens.next()) else {
        return Err(Error::Parse {
            line: line.to_owned(),
        });
    };
    let remainder: Vec<&str> = tokens.collect();
    let build = if remainder.is_empty() {
        None
    } else {
        Some(remainder.join(" "))
    };
    Ok(Report {
        tool: tool.to_owned(),
        version: version.to_owned(),
        build,
    })
}

impl Pin {
    /// Verifies one probed `--version` output against this pin.
    ///
    /// # Errors
    ///
    /// Returns an error when the output does not parse or any pinned
    /// component differs.
    #[inline]
    pub fn verify(&self, output: &str) -> Result<(), Error> {
        let report = parse_first_line(output)?;
        let expected_build = self.build.map(str::to_owned);
        if report.tool == self.tool
            && report.version == self.version
            && report.build == expected_build
        {
            Ok(())
        } else {
            Err(Error::Unsupported {
                expected: format!(
                    "{} {} {}",
                    self.tool,
                    self.version,
                    self.build.unwrap_or("(no build metadata)")
                ),
                found: format!(
                    "{} {} {}",
                    report.tool,
                    report.version,
                    report.build.as_deref().unwrap_or("(no build metadata)")
                ),
            })
        }
    }

    /// Runs this pin's probe with a scrubbed environment and the
    /// pinned toolchain, and verifies the reported version.
    ///
    /// # Errors
    ///
    /// Returns an error when the probe cannot run, exits non-zero, or
    /// reports anything but the pinned version.
    #[inline]
    pub fn probe(&self) -> Result<(), Error> {
        let mut command = Command::new(self.program);
        for variable in REMOVED_VARIABLES {
            command.env_remove(variable);
        }
        command.env("RUSTUP_TOOLCHAIN", self.toolchain);
        command.args(self.arguments);
        let output = command.output().map_err(|source| Error::Probe {
            detail: format!(
                "{} {:?} could not run: {source}",
                self.program, self.arguments
            ),
        })?;
        if !output.status.success() {
            return Err(Error::Probe {
                detail: format!(
                    "{} {:?} exited {}: {}",
                    self.program,
                    self.arguments,
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                ),
            });
        }
        let stdout = String::from_utf8(output.stdout).map_err(|_error| Error::Probe {
            detail: format!(
                "{} {:?} produced non-UTF-8 output",
                self.program, self.arguments
            ),
        })?;
        self.verify(&stdout)
    }
}

#[cfg(test)]
/// Version-pin tests, grouped by contract function: checked-in
/// captures pin the parsed line shapes, and the real preflight probe
/// verifies every installed tool against the supported table.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the module documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
#[expect(
    clippy::module_inception,
    reason = "RTI's exact Error trait contract repeats the trait and type names"
)]
mod tests {
    use super::{Pin, SUPPORTED, parse_first_line};

    /// The checked-in pinned-stable Cargo version output.
    const CARGO_VERSION: &str = include_str!("../fixtures/versions/cargo-stable.txt");

    /// The checked-in multi-line cargo-nextest version output.
    const NEXTEST_VERSION: &str = include_str!("../fixtures/versions/cargo-nextest.txt");

    /// The checked-in cargo-llvm-cov version output.
    const LLVM_COV_VERSION: &str = include_str!("../fixtures/versions/cargo-llvm-cov.txt");

    /// The checked-in cargo-mutants version output.
    const MUTANTS_VERSION: &str = include_str!("../fixtures/versions/cargo-mutants.txt");

    /// The checked-in pinned-stable rustc version output.
    const RUSTC_STABLE_VERSION: &str = include_str!("../fixtures/versions/rustc-stable.txt");

    /// The checked-in branch-coverage-nightly rustc version output.
    const RUSTC_NIGHTLY_VERSION: &str = include_str!("../fixtures/versions/rustc-nightly.txt");

    /// The captured outputs, in the same order as the supported table.
    const CAPTURES: [&str; 6] = [
        CARGO_VERSION,
        NEXTEST_VERSION,
        LLVM_COV_VERSION,
        MUTANTS_VERSION,
        RUSTC_STABLE_VERSION,
        RUSTC_NIGHTLY_VERSION,
    ];

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::versions::Error;

                    #[test]
                    fn renders_each_version_failure_with_its_context() {
                        let probe = Error::Probe {
                            detail: "process exited 7".to_owned(),
                        };
                        assert_eq!(probe.to_string(), "version probe failed: process exited 7");

                        let parse = Error::Parse {
                            line: "bad\nline".to_owned(),
                        };
                        assert_eq!(
                            parse.to_string(),
                            "version line \"bad\\nline\" has no tool name and version"
                        );

                        let unsupported = Error::Unsupported {
                            expected: "cargo 1".to_owned(),
                            found: "cargo 2".to_owned(),
                        };
                        assert_eq!(
                            unsupported.to_string(),
                            "unsupported tool version: expected cargo 1, found cargo 2"
                        );
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::versions::Error;
                    use core::error::Error as _;

                    #[test]
                    fn none_of_the_version_errors_has_a_nested_source() {
                        let failures = [
                            Error::Probe {
                                detail: "could not run".to_owned(),
                            },
                            Error::Parse {
                                line: "cargo".to_owned(),
                            },
                            Error::Unsupported {
                                expected: "cargo 1".to_owned(),
                                found: "cargo 2".to_owned(),
                            },
                        ];
                        for failure in failures {
                            assert!(failure.source().is_none());
                        }
                    }
                }
            }
        }
    }

    mod parse_first_line {
        use super::{NEXTEST_VERSION, RUSTC_NIGHTLY_VERSION, parse_first_line};

        #[test]
        fn parses_a_version_without_build_metadata() {
            let report = parse_first_line("cargo 1.98.1")
                .expect("a tool and version must form a complete report");

            assert_eq!(report.tool, "cargo");
            assert_eq!(report.version, "1.98.1");
            assert_eq!(report.build, None);
        }

        #[test]
        fn parses_a_multi_line_output_from_its_first_line() {
            let report = parse_first_line(NEXTEST_VERSION).expect("the capture must parse");
            assert_eq!(report.tool, "cargo-nextest");
            assert_eq!(report.version, "0.9.122");
            assert_eq!(report.build.as_deref(), Some("(14513ce84 2026-01-14)"));
        }

        #[test]
        fn parses_the_nightly_build_metadata_that_disambiguates_the_date() {
            let report = parse_first_line(RUSTC_NIGHTLY_VERSION).expect("the capture must parse");
            assert_eq!(report.version, "1.100.0-nightly");
            assert_eq!(report.build.as_deref(), Some("(2e2b193f8 2026-09-02)"));
        }

        #[test]
        fn rejects_a_line_without_a_version_token() {
            assert!(
                parse_first_line("cargo-nextest").is_err(),
                "a line with only a tool name must be rejected"
            );
            assert!(
                parse_first_line("").is_err(),
                "an empty line must be rejected"
            );
        }
    }

    mod pin {
        mod verify {
            use super::super::{CAPTURES, SUPPORTED};
            use crate::versions::Error;

            #[test]
            fn accepts_every_captured_output_against_its_pin() {
                for (pin, capture) in SUPPORTED.iter().zip(CAPTURES) {
                    pin.verify(capture)
                        .expect("every captured output must satisfy its pin");
                }
            }

            #[test]
            fn rejects_a_patch_version_drift() {
                let (pin, capture) = (
                    SUPPORTED.first().expect("the table is non-empty"),
                    CAPTURES.first().expect("the captures are non-empty"),
                );
                let drifted = capture.replace("1.98.1", "1.97.0");
                assert!(pin.verify(&drifted).is_err());
            }

            #[test]
            fn rejects_a_build_metadata_drift_on_the_pinned_nightly() {
                let pin = SUPPORTED.last().expect("the table is non-empty");
                assert!(
                    pin.verify("rustc 1.100.0-nightly (aaaaaaaaa 2026-05-01)")
                        .is_err(),
                    "a different nightly of the same semver must be refused"
                );
            }

            #[test]
            fn rejects_a_different_tool_name() {
                let pin = SUPPORTED.first().expect("the table is non-empty");
                assert!(
                    pin.verify("cargo-nextest-fork 0.9.122 (14513ce84 2026-01-14)")
                        .is_err()
                );
            }

            #[test]
            fn rejects_unexpected_build_metadata_when_none_is_pinned() {
                let llvm_cov = SUPPORTED.get(2).expect("the table has the coverage pin");
                assert!(llvm_cov.verify("cargo-llvm-cov 0.8.7 (deadbeef)").is_err());
            }

            #[test]
            fn rejects_an_output_without_a_version() {
                assert!(matches!(
                    SUPPORTED[0].verify("cargo"),
                    Err(Error::Parse { .. })
                ));
            }
        }

        mod probe {
            use super::super::{Pin, SUPPORTED};
            use crate::versions::Error;

            #[test]
            fn every_installed_tool_matches_the_supported_table() {
                for pin in &SUPPORTED {
                    pin.probe().expect("the installed tool must match its pin");
                }
            }

            #[test]
            fn a_missing_program_is_a_probe_failure() {
                let pin = Pin {
                    program: "rust-test-isolator-no-such-probe",
                    ..*SUPPORTED.first().expect("the table is non-empty")
                };
                assert!(pin.probe().is_err());
            }

            #[cfg(unix)]
            #[test]
            fn a_nonzero_exit_is_a_probe_failure() {
                let pin = Pin {
                    program: "sh",
                    arguments: &["-c", "exit 7"],
                    ..SUPPORTED[0]
                };
                assert!(
                    matches!(pin.probe(), Err(Error::Probe { detail }) if detail.contains("exited"))
                );
            }

            #[cfg(unix)]
            #[test]
            fn non_utf8_output_is_a_probe_failure() {
                let pin = Pin {
                    program: "sh",
                    arguments: &["-c", "printf '\\377'"],
                    ..SUPPORTED[0]
                };
                assert!(
                    matches!(pin.probe(), Err(Error::Probe { detail }) if detail.contains("non-UTF-8"))
                );
            }

            #[cfg(unix)]
            #[test]
            fn a_successful_process_still_must_match_its_pin() {
                let pin = Pin {
                    program: "sh",
                    arguments: &["-c", "printf 'cargo 0.0.0'"],
                    ..SUPPORTED[0]
                };
                assert!(matches!(pin.probe(), Err(Error::Unsupported { .. })));
            }
        }
    }
}

#[cfg(test)]
/// Version-line property tests: bounded-exhaustive sweeps over line
/// shapes, grouped by contract function.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::inline_modules,
    reason = "property tests live inline with the code under test"
)]
#[expect(
    clippy::module_inception,
    reason = "RTI's exact Error trait contract repeats the trait and type names"
)]
mod proptests {
    use super::parse_first_line;

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::versions::Error;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_failure_payloads(
                            detail in "[a-z\\n]{0,16}",
                            expected in "[a-z]{0,16}",
                            found in "[a-z]{0,16}",
                        ) {
                            let probe = Error::Probe { detail: detail.clone() };
                            prop_assert_eq!(probe.to_string(), format!("version probe failed: {detail}"));

                            let parse = Error::Parse { line: detail.clone() };
                            prop_assert_eq!(
                                parse.to_string(),
                                format!("version line {detail:?} has no tool name and version")
                            );

                            let unsupported = Error::Unsupported {
                                expected: expected.clone(),
                                found: found.clone(),
                            };
                            prop_assert_eq!(
                                unsupported.to_string(),
                                format!("unsupported tool version: expected {expected}, found {found}")
                            );
                        }
                    }
                }
            }
        }

        mod error {
            mod error {
                mod source {
                    use crate::versions::Error;
                    use core::error::Error as _;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn generated_version_errors_have_no_nested_source(detail in "[a-z]{0,16}") {
                            let failures = [
                                Error::Probe { detail: detail.clone() },
                                Error::Parse { line: detail.clone() },
                                Error::Unsupported {
                                    expected: detail.clone(),
                                    found: detail,
                                },
                            ];
                            for failure in failures {
                                prop_assert!(failure.source().is_none());
                            }
                        }
                    }
                }
            }
        }
    }

    mod pin {
        mod verify {
            use super::super::super::{Error, SUPPORTED};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_each_pin_with_generated_trailing_lines(index in 0..SUPPORTED.len(), tail in "[a-z]{0,12}") {
                    let pin = SUPPORTED.get(index).expect("generated index is in bounds");
                    let build = pin.build.map(|value| format!(" {value}")).unwrap_or_default();
                    let output = format!("{} {}{build}\n{tail}", pin.tool, pin.version);
                    prop_assert!(pin.verify(&output).is_ok());
                }

                #[test]
                fn rejects_a_generated_component_mismatch(index in 0..SUPPORTED.len(), change_tool in any::<bool>(), change_version in any::<bool>()) {
                    let pin = SUPPORTED.get(index).expect("generated index is in bounds");
                    let tool = if change_tool { "other-tool" } else { pin.tool };
                    let version = if !change_tool && change_version { "0.0.0" } else { pin.version };
                    let build = if !change_tool && !change_version { "other-build" } else { pin.build.unwrap_or("") };
                    let output = format!("{tool} {version} {build}");
                    let refused = matches!(pin.verify(&output), Err(Error::Unsupported { .. }));
                    prop_assert!(refused);
                }

                #[test]
                fn rejects_generated_missing_version(tool in "[a-z]{0,12}") {
                    let refused = matches!(SUPPORTED[0].verify(&tool), Err(Error::Parse { .. }));
                    prop_assert!(refused);
                }
            }
        }

        mod probe {
            use super::super::super::{Error, Pin, SUPPORTED};
            use proptest::prelude::*;

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(2))]

                #[test]
                fn verifies_all_supported_probes_in_generated_order(reverse in any::<bool>()) {
                    let mut pins = SUPPORTED;
                    if reverse {
                        pins.reverse();
                    }
                    for pin in pins {
                        prop_assert!(pin.probe().is_ok());
                    }
                }
            }

            #[cfg(unix)]
            proptest! {
                #![proptest_config(ProptestConfig::with_cases(2))]

                #[test]
                fn distinguishes_generated_probe_failures(use_alternate_missing in any::<bool>()) {
                    let missing = Pin {
                        program: if use_alternate_missing {
                            "rust-test-isolator-no-such-probe-a"
                        } else {
                            "rust-test-isolator-no-such-probe-b"
                        },
                        ..SUPPORTED[0]
                    };
                    let missing_refused = matches!(missing.probe(), Err(Error::Probe { .. }));
                    prop_assert!(missing_refused);

                    let nonzero = Pin {
                        program: "sh",
                        arguments: &["-c", "exit 7"],
                        ..SUPPORTED[0]
                    };
                    let nonzero_refused = matches!(nonzero.probe(), Err(Error::Probe { detail }) if detail.contains("exited"));
                    prop_assert!(nonzero_refused);

                    let invalid_utf8 = Pin {
                        program: "sh",
                        arguments: &["-c", "printf '\\377'"],
                        ..SUPPORTED[0]
                    };
                    let invalid_utf8_refused = matches!(invalid_utf8.probe(), Err(Error::Probe { detail }) if detail.contains("non-UTF-8"));
                    prop_assert!(invalid_utf8_refused);

                    let unsupported = Pin {
                        program: "sh",
                        arguments: &["-c", "printf 'cargo 0.0.0'"],
                        ..SUPPORTED[0]
                    };
                    let unsupported_refused = matches!(unsupported.probe(), Err(Error::Unsupported { .. }));
                    prop_assert!(unsupported_refused);
                }
            }
        }
    }

    mod parse_first_line {
        use super::parse_first_line;

        #[test]
        fn two_or_more_tokens_always_round_trip() {
            let names = ["cargo-nextest", "rustc", "x"];
            let versions = ["0.9.122", "1.100.0-nightly", "27.1.0"];
            let builds = [None, Some("(hash date)"), Some("(a b c)")];
            for name in names {
                for version in versions {
                    for build in builds {
                        let line = build.map_or_else(
                            || format!("{name} {version}"),
                            |metadata| format!("{name} {version} {metadata}"),
                        );
                        let report = parse_first_line(&line).expect("two tokens must parse");
                        assert_eq!(report.tool, name);
                        assert_eq!(report.version, version);
                        assert_eq!(report.build.as_deref(), build);
                    }
                }
            }
        }

        #[test]
        fn one_or_zero_tokens_never_parse() {
            for line in ["", " ", "\n", "lonely", "lonely\nsecond line"] {
                assert!(
                    parse_first_line(line).is_err(),
                    "line {line:?} must be rejected"
                );
            }
        }

        #[test]
        fn only_the_first_line_decides_the_report() {
            let report = parse_first_line("tool 1.0.0\ngarbage everywhere")
                .expect("the first line must decide");
            assert_eq!(report.build, None);
        }
    }
}
