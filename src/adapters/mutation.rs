//! Exact cargo-mutants listing projection.

#![expect(clippy::implicit_return, reason = "the adapter uses expression tails")]
#![expect(clippy::question_mark_used, reason = "fallible model construction")]
#![allow(clippy::missing_docs_in_private_items, reason = "raw pinned schema")]
#![expect(
    clippy::arbitrary_source_item_ordering,
    clippy::pattern_type_mismatch,
    reason = "items follow the pinned schema; private raw names are self-describing"
)]

use crate::model::function::{Identifier, PackageName, TargetFunction};
use crate::model::repository::RepositoryPath;
use crate::model::task::{FailedExit, Observation, SourceLocation, SourcePosition};
use crate::process::{self, ChildRequest, ChildResult, Completion, Executor, StdoutCapture};
use core::error;
use core::fmt;
use serde::Deserialize;
use std::path::Path;

/// One refusal while projecting a machine-readable mutant list.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// One candidate could not enter the validated model.
    Candidate {
        /// The candidate name, when the document supplied one.
        name: String,
        /// The violated model invariant.
        detail: String,
    },
    /// The listing child exited unsuccessfully.
    Failed {
        /// The unsuccessful exit.
        exit: FailedExit,
        /// Both bounded child streams.
        observation: Box<Observation>,
        /// The exact listing request.
        request: Box<ChildRequest>,
    },
    /// Standard output did not match the pinned listing schema.
    Parse {
        /// The rendered schema failure.
        detail: String,
    },
    /// The listing child could not run.
    Process {
        /// The typed process-boundary failure.
        source: process::Error,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Candidate { name, detail } => {
                write!(f, "cargo-mutants candidate `{name}` is invalid: {detail}")
            }
            Self::Failed { exit, request, .. } => {
                write!(f, "{} exited with {exit}", request.rendered())
            }
            Self::Parse { detail } => write!(f, "cargo-mutants listing is invalid: {detail}"),
            Self::Process { source } => write!(f, "cargo-mutants listing could not run: {source}"),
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
            Self::Process { source } => Some(source),
            Self::Candidate { .. } | Self::Failed { .. } | Self::Parse { .. } => None,
        }
    }
}

/// One validated candidate reported by cargo-mutants 27.1.0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    diff: String,
    file: RepositoryPath,
    function: Identifier,
    function_span: SourceLocation,
    genre: String,
    mutation_span: SourceLocation,
    name: String,
    package: PackageName,
    replacement: String,
    return_type: String,
}

impl Candidate {
    /// The owning package, file, function, and full source span.
    #[inline]
    #[must_use]
    pub const fn attribution(
        &self,
    ) -> (&PackageName, &RepositoryPath, &Identifier, SourceLocation) {
        (
            &self.package,
            &self.file,
            &self.function,
            self.function_span,
        )
    }

    /// The remaining pinned-schema evidence.
    #[inline]
    #[must_use]
    pub fn evidence(&self) -> (&str, &str, &str, &str) {
        (
            &self.return_type,
            &self.replacement,
            &self.genre,
            &self.diff,
        )
    }

    /// The exact mutated source span.
    #[inline]
    #[must_use]
    pub const fn mutation_span(&self) -> SourceLocation {
        self.mutation_span
    }

    /// The exact candidate name accepted by cargo-mutants selection.
    #[inline]
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether every structured attribution field names this target.
    #[inline]
    #[must_use]
    pub fn matches(&self, target: &TargetFunction, location: SourceLocation) -> bool {
        self.package == target.key().target.package
            && self.file == target.id().file
            && self.function == target.key().name
            && self.function_span == location
    }
}

/// One successful exact listing with its complete child evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    candidates: Vec<Candidate>,
    request: ChildRequest,
    result: ChildResult,
}

impl Listing {
    /// Candidates in cargo-mutants' reported order.
    #[inline]
    #[must_use]
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// The exact listing request.
    #[inline]
    #[must_use]
    pub const fn request(&self) -> &ChildRequest {
        &self.request
    }

    /// The complete successful child result.
    #[inline]
    #[must_use]
    pub const fn result(&self) -> &ChildResult {
        &self.result
    }
}

/// Runs the pinned machine-readable cargo-mutants listing command.
///
/// # Errors
///
/// Returns an error when the child cannot run, exits unsuccessfully,
/// or reports a listing outside the pinned schema.
#[inline]
pub fn list(executor: &dyn Executor, directory: &Path) -> Result<Listing, Error> {
    let request = ChildRequest {
        program: "cargo".to_owned(),
        arguments: vec![
            "mutants".to_owned(),
            "--list".to_owned(),
            "--json".to_owned(),
        ],
        directory: directory.to_path_buf(),
        environment: Vec::new(),
        stdout_capture: StdoutCapture::Diagnostic,
    };
    let result = executor
        .execute(&request)
        .map_err(|source| Error::Process { source })?;
    if let Completion::Failed { exit } = result.completion {
        return Err(Error::Failed {
            exit,
            observation: Box::new(result.observation),
            request: Box::new(request),
        });
    }
    let candidates = parse(result.observation.stdout().retained())?;
    Ok(Listing {
        candidates,
        request,
        result,
    })
}

/// Parses one complete cargo-mutants 27.1.0 list document.
///
/// # Errors
///
/// Returns an error when the JSON differs from the pinned schema or
/// any candidate violates the validated source model.
#[inline]
pub fn parse(json: &str) -> Result<Vec<Candidate>, Error> {
    serde_json::from_str::<Vec<RawCandidate>>(json)
        .map_err(|source| Error::Parse {
            detail: source.to_string(),
        })?
        .into_iter()
        .map(Candidate::try_from)
        .collect()
}

impl TryFrom<RawCandidate> for Candidate {
    type Error = Error;

    #[inline]
    fn try_from(raw: RawCandidate) -> Result<Self, Self::Error> {
        let invalid = |detail: String| Error::Candidate {
            name: raw.name.clone(),
            detail,
        };
        let function_span = raw.function.span.validated().map_err(&invalid)?;
        let mutation_span = raw.span.validated().map_err(&invalid)?;
        if function_span.start() > mutation_span.start()
            || mutation_span.end() > function_span.end()
        {
            return Err(invalid(
                "mutation span lies outside its function".to_owned(),
            ));
        }
        Ok(Self {
            diff: raw.diff,
            file: RepositoryPath::parse(&raw.file).map_err(|error| invalid(error.to_string()))?,
            function: Identifier::parse(&raw.function.function_name)
                .map_err(|error| invalid(error.to_string()))?,
            function_span,
            genre: raw.genre,
            mutation_span,
            package: PackageName::parse(&raw.package)
                .map_err(|error| invalid(error.to_string()))?,
            replacement: raw.replacement,
            return_type: raw.function.return_type,
            name: raw.name,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCandidate {
    diff: String,
    file: String,
    function: RawFunction,
    genre: String,
    name: String,
    package: String,
    replacement: String,
    span: RawSpan,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFunction {
    function_name: String,
    return_type: String,
    span: RawSpan,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSpan {
    end: RawPosition,
    start: RawPosition,
}

impl RawSpan {
    #[inline]
    fn validated(self) -> Result<SourceLocation, String> {
        let start = SourcePosition::new(self.start.line, self.start.column)
            .map_err(|error| error.to_string())?;
        let end = SourcePosition::new(self.end.line, self.end.column)
            .map_err(|error| error.to_string())?;
        SourceLocation::new(start, end).map_err(|error| error.to_string())
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPosition {
    column: u64,
    line: u64,
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::single_call_fn,
    clippy::unwrap_in_result,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use super::{
        Candidate, Error as MutationError, RawCandidate, RawFunction, RawPosition, RawSpan, list,
        parse,
    };
    use crate::model::function::{
        CargoTarget, CfgActivity, FunctionId, FunctionKey, Identifier, ModulePath, Owner,
        PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::RepositoryPath;
    use crate::model::task::{Capture, Observation};
    use crate::process::{ChildRequest, ChildResult, Completion, Error, Executor};
    use core::cell::RefCell;

    const ATTRIBUTION_JSON: &str = r#"[{"diff":"patch","file":"alpha/src/lib.rs","function":{"function_name":"double_until","return_type":"-> u64","span":{"start":{"line":1,"column":1},"end":{"line":3,"column":2}}},"genre":"FnValue","name":"alpha/src/lib.rs:2:5: replace double_until -> u64 with 0","package":"alpha","replacement":"0","span":{"start":{"line":2,"column":5},"end":{"line":2,"column":6}}}]"#;
    const JSON: &str = r#"[{"diff":"patch","file":"alpha/src/lib.rs","function":{"function_name":"double_until","return_type":"-> u64","span":{"start":{"line":4,"column":1},"end":{"line":10,"column":2}}},"genre":"FnValue","name":"alpha/src/lib.rs:6:5: replace double_until -> u64 with 0","package":"alpha","replacement":"0","span":{"start":{"line":6,"column":5},"end":{"line":9,"column":10}}}]"#;
    const SOURCE: &str = "pub fn double_until() -> u64 {\n    0\n}\n";

    fn raw_candidate() -> RawCandidate {
        RawCandidate {
            diff: "patch".to_owned(),
            file: "alpha/src/lib.rs".to_owned(),
            function: RawFunction {
                function_name: "double_until".to_owned(),
                return_type: "-> u64".to_owned(),
                span: RawSpan {
                    start: RawPosition { line: 4, column: 1 },
                    end: RawPosition {
                        line: 10,
                        column: 2,
                    },
                },
            },
            genre: "FnValue".to_owned(),
            name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
            package: "alpha".to_owned(),
            replacement: "0".to_owned(),
            span: RawSpan {
                start: RawPosition { line: 6, column: 5 },
                end: RawPosition {
                    line: 9,
                    column: 10,
                },
            },
        }
    }

    mod error_display {
        use super::MutationError;
        use crate::model::task::{FailedExit, Observation};
        use crate::process::{ChildRequest, Error as ProcessError, StdoutCapture};
        use core::num::NonZeroU8;
        use std::path::PathBuf;

        #[test]
        fn renders_an_invalid_candidate() {
            let error = MutationError::Candidate {
                name: "candidate".to_owned(),
                detail: "reason".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo-mutants candidate `candidate` is invalid: reason"
            );
        }

        #[test]
        fn renders_an_invalid_listing() {
            let error = MutationError::Parse {
                detail: "reason".to_owned(),
            };

            let rendered = error.to_string();

            assert_eq!(rendered, "cargo-mutants listing is invalid: reason");
        }

        #[test]
        fn renders_an_unsuccessful_listing() {
            let error = MutationError::Failed {
                exit: FailedExit::Code {
                    code: NonZeroU8::new(2).expect("the exit must be non-zero"),
                },
                observation: Box::new(Observation::blank()),
                request: Box::new(ChildRequest {
                    program: "cargo".to_owned(),
                    arguments: vec!["mutants".to_owned(), "--list".to_owned()],
                    directory: PathBuf::from("/workspace"),
                    environment: Vec::new(),
                    stdout_capture: StdoutCapture::Diagnostic,
                }),
            };

            let rendered = error.to_string();

            assert_eq!(rendered, "cargo mutants --list exited with exit code 2");
        }

        #[test]
        fn renders_a_process_failure() {
            let error = MutationError::Process {
                source: ProcessError::Spawn {
                    command: "cargo mutants --list --json".to_owned(),
                    detail: "missing".to_owned(),
                },
            };

            let rendered = error.to_string();

            assert_eq!(
                rendered,
                "cargo-mutants listing could not run: cargo mutants --list --json could not run: missing"
            );
        }
    }

    mod error_source {
        use super::MutationError;
        use crate::process::Error as ProcessError;
        use core::error::Error as _;

        #[test]
        fn exposes_the_process_failure() {
            let error = MutationError::Process {
                source: ProcessError::Spawn {
                    command: "cargo mutants --list --json".to_owned(),
                    detail: "missing".to_owned(),
                },
            };

            let source = error.source().map(ToString::to_string);

            assert_eq!(
                source,
                Some("cargo mutants --list --json could not run: missing".to_owned())
            );
        }

        #[test]
        fn rejects_a_non_source_variant() {
            let error = MutationError::Parse {
                detail: "invalid".to_owned(),
            };

            let source = error.source();

            assert!(source.is_none());
        }
    }

    #[derive(Debug)]
    struct Fake {
        output: &'static str,
        requests: RefCell<Vec<ChildRequest>>,
    }

    impl Executor for Fake {
        fn execute(&self, request: &ChildRequest) -> Result<ChildResult, Error> {
            self.requests.borrow_mut().push(request.clone());
            let total = self
                .output
                .len()
                .try_into()
                .expect("the fixture length must fit");
            Ok(ChildResult {
                completion: Completion::Succeeded,
                observation: Observation::captured(
                    Capture::new(self.output, total).expect("the fixture capture must build"),
                    Capture::empty(),
                ),
            })
        }
    }

    #[derive(Debug)]
    struct RefusingFake {
        result: Result<ChildResult, Error>,
    }

    impl Executor for RefusingFake {
        fn execute(&self, _request: &ChildRequest) -> Result<ChildResult, Error> {
            self.result.clone()
        }
    }

    mod list {
        use super::{Fake, JSON, MutationError, RefusingFake, list};
        use crate::model::task::{Capture, FailedExit, Observation};
        use crate::process::{
            ChildRequest, ChildResult, Completion, Error as ProcessError, StdoutCapture,
        };
        use core::cell::RefCell;
        use core::num::NonZeroU8;
        use std::path::PathBuf;

        #[test]
        fn retains_the_exact_listing_request_and_child_result() {
            let directory = PathBuf::from("/workspace");
            let executor = Fake {
                output: JSON,
                requests: RefCell::new(Vec::new()),
            };
            let expected = ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec![
                    "mutants".to_owned(),
                    "--list".to_owned(),
                    "--json".to_owned(),
                ],
                directory,
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };

            let listing =
                list(&executor, &expected.directory).expect("the pinned document must list");

            assert_eq!(listing.request().rendered(), "cargo mutants --list --json");
            assert_eq!(executor.requests.into_inner(), vec![expected.clone()]);
            assert_eq!(listing.request(), &expected);
            assert_eq!(listing.result().observation.stdout().retained(), JSON);
            assert_eq!(listing.candidates().len(), 1);
        }

        #[test]
        fn retains_an_unsuccessful_exit_and_both_streams() {
            let exit = FailedExit::Code {
                code: NonZeroU8::new(2).expect("the exit must be non-zero"),
            };
            let observation = Observation::captured(
                Capture::new("out", 3).expect("stdout must build"),
                Capture::new("err", 3).expect("stderr must build"),
            );
            let executor = RefusingFake {
                result: Ok(ChildResult {
                    completion: Completion::Failed { exit },
                    observation: observation.clone(),
                }),
            };
            let directory = PathBuf::from("/workspace");
            let request = ChildRequest {
                program: "cargo".to_owned(),
                arguments: vec![
                    "mutants".to_owned(),
                    "--list".to_owned(),
                    "--json".to_owned(),
                ],
                directory: directory.clone(),
                environment: Vec::new(),
                stdout_capture: StdoutCapture::Diagnostic,
            };

            let result = list(&executor, &directory);

            assert_eq!(
                result,
                Err(MutationError::Failed {
                    exit,
                    observation: Box::new(observation),
                    request: Box::new(request),
                })
            );
        }

        #[test]
        fn retains_a_process_failure() {
            let source = ProcessError::Spawn {
                command: "cargo mutants --list --json".to_owned(),
                detail: "missing".to_owned(),
            };
            let executor = RefusingFake {
                result: Err(source.clone()),
            };

            let result = list(&executor, PathBuf::from("/workspace").as_path());

            assert_eq!(result, Err(MutationError::Process { source }));
        }

        #[test]
        fn refuses_invalid_successful_output() {
            let executor = Fake {
                output: "{",
                requests: RefCell::new(Vec::new()),
            };

            let result = list(&executor, PathBuf::from("/workspace").as_path());

            assert_eq!(
                result,
                Err(MutationError::Parse {
                    detail: "invalid type: map, expected a sequence at line 1 column 0".to_owned(),
                })
            );
        }
    }

    mod parse {
        use super::{Candidate, JSON, MutationError, parse};
        use crate::model::task::SourcePosition;

        #[test]
        fn validates_every_pinned_listing_field() {
            let candidates = parse(JSON).expect("the pinned document must parse");

            let candidate: &Candidate = candidates.first().expect("one candidate must exist");
            assert_eq!(candidates.len(), 1);
            assert_eq!(
                candidate.name(),
                "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0"
            );
            assert_eq!(candidate.attribution().0.text(), "alpha");
            assert_eq!(candidate.attribution().1.to_string(), "alpha/src/lib.rs");
            assert_eq!(candidate.attribution().2.text(), "double_until");
            assert_eq!(
                candidate.mutation_span().start(),
                SourcePosition::new(6, 5).expect("the expected position must build")
            );
            assert_eq!(candidate.evidence(), ("-> u64", "0", "FnValue", "patch"));
        }

        #[test]
        fn refuses_malformed_json() {
            let result = parse("{");

            assert_eq!(
                result,
                Err(MutationError::Parse {
                    detail: "invalid type: map, expected a sequence at line 1 column 0".to_owned(),
                })
            );
        }
    }

    mod candidate_try_from {
        use super::{Candidate, MutationError, raw_candidate};

        #[test]
        fn refuses_an_invalid_function_span_start() {
            let mut raw = raw_candidate();
            raw.function.span.start.line = 0;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "source position 0:1 is outside one through 4294967295".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_mutation_span_end() {
            let mut raw = raw_candidate();
            raw.span.end.column = 0;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "source position 9:0 is outside one through 4294967295".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_a_reversed_span() {
            let mut raw = raw_candidate();
            raw.span.start.line = 9;
            raw.span.start.column = 10;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "source location 9:10-9:10 must have its start before its end"
                        .to_owned(),
                })
            );
        }

        #[test]
        fn refuses_a_mutation_outside_its_function() {
            let mut raw = raw_candidate();
            raw.span.end.line = 11;

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "mutation span lies outside its function".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_file() {
            let mut raw = raw_candidate();
            raw.file.clear();

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "path segment must not be empty".to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_function_name() {
            let mut raw = raw_candidate();
            raw.function.function_name = "1st".to_owned();

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "identifier is malformed: an identifier does not start with a digit"
                        .to_owned(),
                })
            );
        }

        #[test]
        fn refuses_an_invalid_package_name() {
            let mut raw = raw_candidate();
            raw.package = "1pkg".to_owned();

            let result = Candidate::try_from(raw);

            assert_eq!(
                result,
                Err(MutationError::Candidate {
                    name: "alpha/src/lib.rs:6:5: replace double_until -> u64 with 0".to_owned(),
                    detail: "package name is malformed: a name starts with an ASCII letter"
                        .to_owned(),
                })
            );
        }
    }

    fn target() -> TargetFunction {
        let key = FunctionKey {
            target: CargoTarget {
                package: PackageName::parse("alpha").expect("the package must parse"),
                name: TargetName::parse("alpha").expect("the target must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse("double_until").expect("the name must parse"),
        };
        let length = SOURCE
            .len()
            .wrapping_sub(1)
            .try_into()
            .expect("the source length must fit");
        let id = FunctionId {
            key,
            file: RepositoryPath::parse("alpha/src/lib.rs").expect("the path must parse"),
            span: SourceRange::new(0, length).expect("the span must build"),
        };
        TargetFunction::new(id, Visibility::PublicContract, &CfgActivity::Active)
            .expect("the active target must build")
    }

    mod candidate_matches {
        use super::{ATTRIBUTION_JSON, parse, target};
        use crate::model::task::{SourceLocation, SourcePosition};

        #[test]
        fn matches_every_structured_target_field() {
            let candidates = parse(ATTRIBUTION_JSON).expect("the attribution fixture must parse");
            let candidate = candidates.first().expect("one candidate must exist");
            let target = target();
            let location = SourceLocation::new(
                SourcePosition::new(1, 1).expect("the start must build"),
                SourcePosition::new(3, 2).expect("the end must build"),
            )
            .expect("the location must build");

            let matches = candidate.matches(&target, location);

            assert!(matches);
        }
    }
}
