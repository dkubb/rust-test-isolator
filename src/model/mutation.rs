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
