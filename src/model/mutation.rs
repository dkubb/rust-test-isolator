//! Structured mutation identity shared by planning and task evidence.

#![expect(
    clippy::arbitrary_source_item_ordering,
    clippy::implicit_return,
    clippy::module_name_repetitions,
    reason = "the model follows validation order and expression-tail conventions"
)]

use crate::model::function::{Identifier, PackageName, TargetFunction};
use crate::model::repository::RepositoryPath;
use crate::model::task::SourceLocation;

/// Every cargo-mutants field shared by list and outcome documents.
///
/// The exact name is retained as a checked projection, never as a
/// substitute for the structured package, file, function, and spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationCandidate {
    /// The source file containing the candidate.
    file: RepositoryPath,
    /// The structured function name.
    function: Identifier,
    /// The complete owning function span.
    function_span: SourceLocation,
    /// The cargo-mutants operator genre.
    genre: String,
    /// The exact source span changed by this candidate.
    mutation_span: SourceLocation,
    /// The checked cargo-mutants selection projection.
    name: String,
    /// The owning Cargo package.
    package: PackageName,
    /// The candidate replacement text.
    replacement: String,
    /// The owning function's return type rendering.
    return_type: String,
}

impl MutationCandidate {
    /// Builds an identity from fields validated at the pinned schema boundary.
    #[inline]
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "all structured schema fields form one indivisible mutant identity"
    )]
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the schema boundary is the sole builder"
        )
    )]
    pub(crate) const fn new(
        file: RepositoryPath,
        function: Identifier,
        function_span: SourceLocation,
        genre: String,
        mutation_span: SourceLocation,
        name: String,
        package: PackageName,
        replacement: String,
        return_type: String,
    ) -> Self {
        Self {
            file,
            function,
            function_span,
            genre,
            mutation_span,
            name,
            package,
            replacement,
            return_type,
        }
    }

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

    /// The non-identity evidence shared by both schemas.
    #[inline]
    #[must_use]
    pub fn evidence(&self) -> (&str, &str, &str) {
        (&self.return_type, &self.replacement, &self.genre)
    }

    /// The exact mutated source span.
    #[inline]
    #[must_use]
    pub const fn mutation_span(&self) -> SourceLocation {
        self.mutation_span
    }

    /// The exact checked name accepted by cargo-mutants selection.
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

#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "the fixture must fail loudly if its valid source identity stops parsing"
)]
mod fixture {
    use super::MutationCandidate;
    use crate::model::function::{
        CargoTarget, CfgActivity, ExplicitInputs, FunctionId, FunctionKey, Identifier, ModulePath,
        Owner, PackageName, SourceRange, TargetFunction, TargetKind, TargetName, Visibility,
    };
    use crate::model::repository::RepositoryPath;
    use crate::model::task::{SourceLocation, SourcePosition};

    pub(super) fn candidate(name: &str) -> MutationCandidate {
        let function_start = SourcePosition::new(1, 1).expect("function start must build");
        let function_end = SourcePosition::new(8, 1).expect("function end must build");
        let mutation_start = SourcePosition::new(4, 5).expect("mutation start must build");
        let mutation_end = SourcePosition::new(4, 6).expect("mutation end must build");
        MutationCandidate::new(
            RepositoryPath::parse("src/lib.rs").expect("candidate path must parse"),
            Identifier::parse("double").expect("candidate function must parse"),
            SourceLocation::new(function_start, function_end)
                .expect("function location must build"),
            "FnValue".to_owned(),
            SourceLocation::new(mutation_start, mutation_end)
                .expect("mutation location must build"),
            name.to_owned(),
            PackageName::parse("rust-test-isolator").expect("candidate package must parse"),
            "0".to_owned(),
            "-> u64".to_owned(),
        )
    }

    pub(super) fn candidate_with_span(
        name: &str,
        mutation_span: SourceLocation,
    ) -> MutationCandidate {
        let mut candidate = candidate(name);
        candidate.mutation_span = mutation_span;
        candidate
    }

    pub(super) fn candidate_with_evidence(
        return_type: &str,
        replacement: &str,
        genre: &str,
    ) -> MutationCandidate {
        let mut candidate = candidate("replace double");
        candidate.return_type = return_type.to_owned();
        candidate.replacement = replacement.to_owned();
        candidate.genre = genre.to_owned();
        candidate
    }

    pub(super) fn candidate_with_attribution(
        package: PackageName,
        file: RepositoryPath,
        function: Identifier,
        function_span: SourceLocation,
    ) -> MutationCandidate {
        let mut candidate = candidate("replace double");
        candidate.package = package;
        candidate.file = file;
        candidate.function = function;
        candidate.function_span = function_span;
        candidate
    }

    pub(super) fn target(package: &str, file: &str, function: &str) -> TargetFunction {
        let key = FunctionKey {
            target: CargoTarget {
                package: PackageName::parse(package).expect("package must parse"),
                name: TargetName::parse("example").expect("target name must parse"),
                kind: TargetKind::Library,
            },
            module_path: ModulePath::default(),
            owner: Owner::Free,
            name: Identifier::parse(function).expect("function must parse"),
        };
        let id = FunctionId {
            key,
            file: RepositoryPath::parse(file).expect("path must parse"),
            span: SourceRange::new(0, 32).expect("source range must build"),
        };
        TargetFunction::new(
            id,
            Visibility::PublicContract,
            ExplicitInputs::Present,
            &CfgActivity::Active,
        )
        .expect("active function must be a target")
    }
}

#[cfg(test)]
mod tests {
    mod mutation_candidate {
        mod matches {
            use crate::model::mutation::fixture::{candidate, target};
            use crate::model::task::{SourceLocation, SourcePosition};

            #[test]
            #[expect(clippy::expect_used, reason = "the differing span is valid")]
            fn requires_every_structured_attribution_field_to_match() {
                let candidate = candidate("replace double");
                let location = candidate.attribution().3;
                let same = target("rust-test-isolator", "src/lib.rs", "double");
                assert!(candidate.matches(&same, location));
                assert!(!candidate.matches(&target("other", "src/lib.rs", "double"), location));
                assert!(!candidate.matches(
                    &target("rust-test-isolator", "src/other.rs", "double"),
                    location,
                ));
                assert!(!candidate.matches(
                    &target("rust-test-isolator", "src/lib.rs", "other"),
                    location,
                ));
                let start = SourcePosition::new(2, 1).expect("start must build");
                let end = SourcePosition::new(9, 1).expect("end must build");
                let different = SourceLocation::new(start, end).expect("span must build");
                assert!(!candidate.matches(&same, different));
            }
        }

        mod new {
            use crate::model::function::{Identifier, PackageName};
            use crate::model::mutation::MutationCandidate;
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{SourceLocation, SourcePosition};

            #[test]
            #[expect(clippy::expect_used, reason = "all constructor fields are valid")]
            fn stores_every_structured_identity_and_evidence_field() {
                let file = RepositoryPath::parse("src/lib.rs").expect("path must parse");
                let function = Identifier::parse("double").expect("function must parse");
                let package = PackageName::parse("example-core").expect("package must parse");
                let function_start = SourcePosition::new(1, 1).expect("start must build");
                let function_end = SourcePosition::new(8, 1).expect("end must build");
                let function_span = SourceLocation::new(function_start, function_end)
                    .expect("function span must build");
                let mutation_start = SourcePosition::new(4, 5).expect("start must build");
                let mutation_end = SourcePosition::new(4, 6).expect("end must build");
                let mutation_span = SourceLocation::new(mutation_start, mutation_end)
                    .expect("mutation span must build");
                let candidate = MutationCandidate::new(
                    file.clone(),
                    function.clone(),
                    function_span,
                    "FnValue".to_owned(),
                    mutation_span,
                    "checked mutant name".to_owned(),
                    package.clone(),
                    "0".to_owned(),
                    "-> u64".to_owned(),
                );
                assert_eq!(
                    candidate.attribution(),
                    (&package, &file, &function, function_span)
                );
                assert_eq!(candidate.mutation_span(), mutation_span);
                assert_eq!(candidate.name(), "checked mutant name");
                assert_eq!(candidate.evidence(), ("-> u64", "0", "FnValue"));
            }
        }

        mod attribution {
            use crate::model::function::{Identifier, PackageName};
            use crate::model::mutation::fixture::candidate_with_attribution;
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{SourceLocation, SourcePosition};

            #[test]
            #[expect(clippy::expect_used, reason = "the fixture fields are valid")]
            fn returns_the_owning_identity_and_full_function_span() {
                let package = PackageName::parse("example-core").expect("package must parse");
                let file = RepositoryPath::parse("src/example.rs").expect("path must parse");
                let function = Identifier::parse("calculate").expect("function must parse");
                let start = SourcePosition::new(2, 1).expect("start must build");
                let end = SourcePosition::new(9, 1).expect("end must build");
                let span = SourceLocation::new(start, end).expect("span must build");
                let mutation = candidate_with_attribution(
                    package.clone(),
                    file.clone(),
                    function.clone(),
                    span,
                );
                assert_eq!(mutation.attribution(), (&package, &file, &function, span));
                assert_ne!(mutation.attribution().3, mutation.mutation_span());
            }
        }

        mod evidence {
            use crate::model::mutation::fixture::candidate_with_evidence;

            #[test]
            fn returns_each_non_identity_evidence_field_in_schema_order() {
                let mutation = candidate_with_evidence("-> bool", "true", "FnValue");
                assert_eq!(mutation.evidence(), ("-> bool", "true", "FnValue"));
            }
        }

        mod mutation_span {
            use crate::model::mutation::fixture::candidate_with_span;
            use crate::model::task::{SourceLocation, SourcePosition};

            #[test]
            #[expect(
                clippy::expect_used,
                reason = "the fixture uses valid source positions"
            )]
            fn returns_the_exact_mutated_span_not_the_function_span() {
                let start = SourcePosition::new(5, 3).expect("start must build");
                let end = SourcePosition::new(5, 7).expect("end must build");
                let span = SourceLocation::new(start, end).expect("span must build");
                let mutation = candidate_with_span("replace double", span);
                assert_eq!(mutation.mutation_span(), span);
                assert_ne!(mutation.mutation_span(), mutation.attribution().3);
            }
        }

        mod name {
            use crate::model::mutation::fixture::candidate;

            #[test]
            fn returns_the_exact_checked_selector_name() {
                let first = candidate("src/lib.rs:4: replace double with 0");
                let second = candidate("src/lib.rs:4: replace double with 1");
                assert_eq!(first.name(), "src/lib.rs:4: replace double with 0");
                assert_eq!(second.name(), "src/lib.rs:4: replace double with 1");
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod mutation_candidate {
        mod matches {
            use crate::model::function::{Identifier, PackageName};
            use crate::model::mutation::fixture::{candidate, candidate_with_attribution, target};
            use crate::model::repository::RepositoryPath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated identity fields are valid")]
                fn accepts_only_the_generated_identity(
                    package_name in "[a-z]{1,8}",
                    file_stem in "[a-z]{1,8}",
                    function_name in "[a-z]{1,8}",
                ) {
                    let file_name = format!("src/{file_stem}.rs");
                    let location = candidate("baseline").attribution().3;
                    let mutation = candidate_with_attribution(
                        PackageName::parse(&package_name).expect("package must parse"),
                        RepositoryPath::parse(&file_name).expect("path must parse"),
                        Identifier::parse(&function_name).expect("function must parse"),
                        location,
                    );
                    let same = target(&package_name, &file_name, &function_name);
                    let other_package = format!("{package_name}x");
                    let other_file = format!("src/{file_stem}x.rs");
                    let other_function = format!("{function_name}x");
                    prop_assert!(mutation.matches(&same, location));
                    prop_assert!(!mutation.matches(
                        &target(&other_package, &file_name, &function_name),
                        location,
                    ));
                    prop_assert!(!mutation.matches(
                        &target(&package_name, &other_file, &function_name),
                        location,
                    ));
                    prop_assert!(!mutation.matches(
                        &target(&package_name, &file_name, &other_function),
                        location,
                    ));
                }
            }
        }

        mod new {
            use crate::model::mutation::{MutationCandidate, fixture::candidate};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_name_and_evidence(
                    name in "[a-z]{0,16}",
                    genre in "[A-Z]{0,16}",
                    replacement in "[0-9]{0,16}",
                    return_type in "[a-z]{0,16}",
                ) {
                    let baseline = candidate("baseline");
                    let mutation = MutationCandidate::new(
                        baseline.file.clone(),
                        baseline.function.clone(),
                        baseline.function_span,
                        genre.clone(),
                        baseline.mutation_span,
                        name.clone(),
                        baseline.package.clone(),
                        replacement.clone(),
                        return_type.clone(),
                    );
                    prop_assert_eq!(mutation.attribution(), baseline.attribution());
                    prop_assert_eq!(mutation.mutation_span(), baseline.mutation_span());
                    prop_assert_eq!(mutation.name(), name);
                    prop_assert_eq!(mutation.evidence(), (
                        return_type.as_str(),
                        replacement.as_str(),
                        genre.as_str(),
                    ));
                }
            }
        }

        mod attribution {
            use crate::model::function::{Identifier, PackageName};
            use crate::model::mutation::fixture::candidate_with_attribution;
            use crate::model::repository::RepositoryPath;
            use crate::model::task::{SourceLocation, SourcePosition};
            use proptest::prelude::*;

            const FIRST_LINE: u64 = 1;
            const LAST_LINE: u64 = 9;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated identity fields are valid")]
                fn preserves_generated_attribution(
                    package_name in "[a-z]{1,12}",
                    file_stem in "[a-z]{1,12}",
                    function_name in "[a-z]{1,12}",
                    line in FIRST_LINE..LAST_LINE,
                ) {
                    let package = PackageName::parse(&package_name).expect("package must parse");
                    let file = RepositoryPath::parse(&format!("src/{file_stem}.rs"))
                        .expect("path must parse");
                    let function = Identifier::parse(&function_name).expect("function must parse");
                    let start = SourcePosition::new(line, 1).expect("start must build");
                    let end = SourcePosition::new(9, 1).expect("end must build");
                    let span = SourceLocation::new(start, end).expect("span must build");
                    let mutation = candidate_with_attribution(
                        package.clone(),
                        file.clone(),
                        function.clone(),
                        span,
                    );
                    prop_assert_eq!(mutation.attribution(), (&package, &file, &function, span));
                }
            }
        }

        mod evidence {
            use crate::model::mutation::fixture::candidate_with_evidence;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_evidence_fields(
                    return_type in "[a-z]{0,16}",
                    replacement in "[0-9]{0,16}",
                    genre in "[A-Z]{0,16}",
                ) {
                    let mutation = candidate_with_evidence(
                        &return_type,
                        &replacement,
                        &genre,
                    );
                    prop_assert_eq!(
                        mutation.evidence(),
                        (return_type.as_str(), replacement.as_str(), genre.as_str()),
                    );
                }
            }
        }

        mod mutation_span {
            use crate::model::mutation::fixture::candidate_with_span;
            use crate::model::task::{SourceLocation, SourcePosition};
            use proptest::prelude::*;

            const FIRST_LINE: u64 = 2;
            const LAST_LINE: u64 = 8;
            const FIRST_COLUMN: u64 = 1;
            const LAST_COLUMN: u64 = 20;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated positions are valid")]
                fn preserves_generated_mutation_spans(
                    line in FIRST_LINE..LAST_LINE,
                    column in FIRST_COLUMN..LAST_COLUMN,
                ) {
                    let start = SourcePosition::new(line, column).expect("start must build");
                    let end = SourcePosition::new(line, 20).expect("end must build");
                    let span = SourceLocation::new(start, end).expect("span must build");
                    let mutation = candidate_with_span("replace double", span);
                    prop_assert_eq!(mutation.mutation_span(), span);
                }
            }
        }

        mod name {
            use crate::model::mutation::fixture::candidate;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_checked_names(name in "[a-z0-9 :./-]{0,32}") {
                    let mutation = candidate(&name);
                    prop_assert_eq!(mutation.name(), name);
                }
            }
        }
    }
}
