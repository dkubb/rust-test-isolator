//! Decision rules for Rust Test Isolator.
#![expect(
    clippy::pub_use,
    reason = "re-export ParseError and Status at the crate root for public modules and the CLI"
)]

pub mod artifacts;
pub mod checkout;
mod coverage;
mod declaration;
mod diagnostic_span;
pub mod discovery;
pub mod driver;
pub mod equivalent;
mod events;
pub mod execution;
pub mod foundation;
#[cfg(test)]
mod hygiene;
pub mod mutation;
pub mod nominal;
mod parser;

/// Source and named test selection.
pub mod selection;

/// Cargo target ownership for Rust source files.
pub mod workspace;

use core::{error::Error, ops::Range};
pub use events::{
    ActivityKind, ActivityKindError, BadActivityKind, JournalEvent, Status, ValidActivityKind,
};
pub use parser::ParseError;
use verin::Predicate;

/// A single run's append-only JSON Lines journal.
#[derive(Clone)]
pub struct Journal {
    /// Identity validated when the journal is created or opened.
    identity: events::Identity,
}

/// Independent test suite class executed against each target or mutant.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum SuiteClass {
    /// Property-based test suite.
    #[verin(wire = "property")]
    Property,
    /// Boundary unit test suite.
    #[verin(wire = "unit")]
    Unit,
}

/// The outcome of a completed unit test run against one mutant.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum UnitOutcome {
    /// The suite killed the mutant.
    #[verin(wire = "killed")]
    Killed,
    /// The mutant survived the suite.
    #[verin(wire = "survived")]
    Survived,
}

/// The outcome of a completed property test run against one mutant.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum PropertyOutcome {
    /// The suite killed the mutant.
    #[verin(wire = "killed")]
    Killed,
    /// The mutant survived the suite.
    #[verin(wire = "survived")]
    Survived,
}

/// Evidence collected against one mutation on one source tree.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckEvidence {
    /// A configured lint rejected an equivalent mutation.
    EquivalentByLint,
    /// There is no conclusive evidence for this mutation.
    Open,
    /// Verus rejected a proof obligation introduced by the mutation.
    Proof,
    /// The mutation violates a type constraint.
    Structure,
    /// Independent, completed boundary-unit and property checks.
    Suites(UnitOutcome, PropertyOutcome),
}

/// Non-empty half-open byte span (`lo < hi`) of a compiler diagnostic.
#[verin::model]
#[verin::check(
    EmptyOrInverted,
    "diagnostic span must satisfy lo < hi",
    exec = Self::check_nonempty,
    spec = Self::spec_nonempty
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "span fields stay in (lo, hi) order for derived Ord and try_new"
)]
pub struct DiagnosticSpan {
    /// First byte offset reported by the diagnostic.
    lo: u64,
    /// Exclusive end byte offset reported by the diagnostic.
    hi: u64,
}

/// Ordered half-open byte range (`start <= end`) of an edit or point deletion.
#[verin::model]
#[verin::check(
    Inverted,
    "edit range must satisfy start <= end",
    exec = Self::check_ordered,
    spec = Self::spec_ordered
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "range fields stay in (start, end) order for derived Ord and try_new"
)]
pub struct EditRange {
    /// First byte offset of the edit or point deletion.
    start: u64,
    /// Exclusive end byte offset (`end == start` for a point deletion).
    end: u64,
}

/// Half-open byte range replaced by a mutation in its source file.
#[verin::model]
#[verin::check(
    EmptyOrInverted,
    "edit span must satisfy start < end",
    exec = Self::check_nonempty,
    spec = Self::spec_nonempty
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "span fields stay in (start, end) order for derived Ord and try_new"
)]
pub struct EditSpan {
    /// First byte replaced by the mutation.
    start: usize,
    /// First byte after the mutation.
    end: usize,
}

/// Half-open byte range of a selected function in its source file.
#[verin::model]
#[verin::check(
    EmptyOrInverted,
    "function span must satisfy start < end",
    exec = Self::check_nonempty,
    spec = Self::spec_nonempty
)]
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "span fields stay in (start, end) order for derived Ord and try_new"
)]
pub struct FunctionSpan {
    /// First byte of the function.
    start: usize,
    /// First byte after the function.
    end: usize,
}

/// Rejection returned when text contains only Unicode whitespace or is empty.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
#[error("text must contain at least one non-whitespace character")]
pub struct BadNonBlankText;

/// Non-blank UTF-8 text containing at least one non-whitespace Unicode scalar value.
///
/// Enforced at runtime via [`verin::Predicate`] ([`ValidNonBlankText`]) on construction and
/// serde deserialization rather than via a Verus SMT proof. Unlike [`workspace::TargetName`],
/// multiline text and non-whitespace control characters are permitted because this type models
/// general human-readable prose such as equivalence justifications.
#[verin::domain(predicate(ValidNonBlankText), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NonBlankText(String);

/// Pure runtime predicate enforcing at least one non-whitespace Unicode scalar value.
#[derive(Clone, Copy, Debug)]
pub struct ValidNonBlankText;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidNonBlankText {
    type Error = BadNonBlankText;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        if value.trim().is_empty() {
            Err(BadNonBlankText)
        } else {
            Ok(())
        }
    }
}

/// Non-empty, non-trivial UTF-8 substitution (`end - start == original.len()` and `original != replacement`).
#[verin::model]
#[verin::check(
    Unchanged,
    "substitution leaves source unchanged",
    exec = Self::check_changed,
    spec = Self::spec_changed
)]
#[verin::check(
    WidthMismatch,
    "substitution original byte length disagrees with edit span width",
    exec = Self::check_width,
    spec = Self::spec_width
)]
#[derive(Debug, Eq, PartialEq)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "substitution fields stay in (span, original, replacement) order for try_new"
)]
pub struct SourceSubstitution {
    /// Half-open byte range replaced in the source file.
    span: EditSpan,
    /// Exact original UTF-8 text expected across `span`.
    original: String,
    /// Replacement UTF-8 text differing from `original`.
    replacement: String,
}

verin::verus! {
    impl DiagnosticSpan {
        /// Specification predicate enforcing `lo < hi`.
        pub open spec fn spec_nonempty(lo: u64, hi: u64) -> bool {
            vstd::prelude::SpecOrd::spec_lt(lo, hi)
        }

        /// Enforce `lo < hi`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_nonempty(lo: &u64, hi: &u64) -> (out: bool)
            ensures
                out == Self::spec_nonempty(*lo, *hi),
        {
            *lo < *hi
        }
    }

    impl EditRange {
        /// Specification predicate enforcing `start <= end`.
        pub open spec fn spec_ordered(start: u64, end: u64) -> bool {
            vstd::prelude::SpecOrd::spec_le(start, end)
        }

        /// Enforce `start <= end`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_ordered(start: &u64, end: &u64) -> (out: bool)
            ensures
                out == Self::spec_ordered(*start, *end),
        {
            *start <= *end
        }
    }

    impl SourceSubstitution {
        /// Specification predicate enforcing UTF-8 byte inequality between `original` and `replacement`.
        pub open spec fn spec_changed(
            _span: EditSpan,
            original: String,
            replacement: String,
        ) -> bool {
            vstd::utf8::encode_utf8(vstd::prelude::View::view(&original))
                != vstd::utf8::encode_utf8(vstd::prelude::View::view(&replacement))
        }

        /// Enforce `original != replacement` via Verus-verified [`verin::bytes_eq`].
        fn check_changed(
            _span: &EditSpan,
            original: &str,
            replacement: &str,
        ) -> (out: bool)
            ensures
                out == (vstd::utf8::encode_utf8(vstd::prelude::View::view(original))
                    != vstd::utf8::encode_utf8(vstd::prelude::View::view(replacement))),
        {
            !verin::bytes_eq(original.as_bytes(), replacement.as_bytes())
        }

        /// Specification predicate enforcing `span.end - span.start == original.len()`.
        pub open spec fn spec_width(
            span: EditSpan,
            original: String,
            _replacement: String,
        ) -> bool {
            vstd::prelude::SpecSub::spec_sub(span.bounds().1, span.bounds().0)
                == vstd::utf8::encode_utf8(vstd::prelude::View::view(&original)).len()
        }

        /// Enforce `span.end - span.start == original.len()`.
        #[expect(
            clippy::needless_as_bytes,
            reason = "Verus proves exact byte length through slice::len without usize truncation"
        )]
        fn check_width(
            span: &EditSpan,
            original: &str,
            _replacement: &str,
        ) -> (out: bool)
            ensures
                out == (vstd::prelude::SpecSub::spec_sub(span.bounds().1, span.bounds().0)
                    == vstd::utf8::encode_utf8(vstd::prelude::View::view(original)).len()),
        {
            span.end().checked_sub(*span.start()) == Some(original.as_bytes().len())
        }

        /// Construct a verified UTF-8 substitution when the span width matches `original` and text changes.
        ///
        /// # Errors
        /// Returns [`SourceSubstitutionError::Unchanged`] if `original == replacement` or
        /// [`SourceSubstitutionError::WidthMismatch`] if `span.end - span.start != original.len()`.
        #[inline]
        pub fn new(
            span: EditSpan,
            original: String,
            replacement: String,
        ) -> (result: Result<Self, SourceSubstitutionError>)
            ensures
                result.is_ok()
                    == (Self::spec_changed(span, original, replacement)
                        && Self::spec_width(span, original, replacement)),
        {
            Self::try_new(span, original, replacement)
        }
    }

    impl EditSpan {
        /// Specification predicate enforcing `start < end`.
        pub open spec fn spec_nonempty(start: usize, end: usize) -> bool {
            vstd::prelude::SpecOrd::spec_lt(start, end)
        }

        /// Enforce `start < end`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_nonempty(start: &usize, end: &usize) -> (out: bool)
            ensures
                out == Self::spec_nonempty(*start, *end),
        {
            *start < *end
        }

        /// Byte offsets of the range, in inclusive-start, exclusive-end order.
        pub open spec fn bounds(self) -> (vstd::prelude::int, vstd::prelude::int) {
            (self.spec_start() as vstd::prelude::int, self.spec_end() as vstd::prelude::int)
        }

        /// Construct the range only when it names at least one source byte.
        #[inline]
        #[must_use]
        pub fn new(start: usize, end: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start as vstd::prelude::int, end as vstd::prelude::int)
                        && vstd::prelude::SpecOrd::spec_lt(start, end),
                    None => !vstd::prelude::SpecOrd::spec_lt(start, end),
                },
        {
            Self::try_new(start, end).ok()
        }

        /// Return the half-open byte range covered by this edit.
        #[inline]
        #[must_use]
        pub const fn range(self) -> Range<usize> {
            *self.start()..*self.end()
        }
    }

    impl FunctionSpan {
        /// Specification predicate enforcing `start < end`.
        pub open spec fn spec_nonempty(start: usize, end: usize) -> bool {
            vstd::prelude::SpecOrd::spec_lt(start, end)
        }

        /// Enforce `start < end`.
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::model invariant check passes fields by reference"
        )]
        const fn check_nonempty(start: &usize, end: &usize) -> (out: bool)
            ensures
                out == Self::spec_nonempty(*start, *end),
        {
            *start < *end
        }

        /// Byte offsets of the range, in inclusive-start, exclusive-end order.
        pub open spec fn bounds(self) -> (vstd::prelude::int, vstd::prelude::int) {
            (self.spec_start() as vstd::prelude::int, self.spec_end() as vstd::prelude::int)
        }

        /// Construct the range only when it names at least one source byte.
        #[inline]
        #[must_use]
        pub fn new(start: usize, end: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(span) => span.bounds() == (start as vstd::prelude::int, end as vstd::prelude::int)
                        && vstd::prelude::SpecOrd::spec_lt(start, end),
                    None => !vstd::prelude::SpecOrd::spec_lt(start, end),
                },
        {
            Self::try_new(start, end).ok()
        }

        /// Return the half-open byte range covered by this function.
        #[inline]
        #[must_use]
        pub const fn range(self) -> Range<usize> {
            *self.start()..*self.end()
        }

        /// Translate both endpoints by `offset` bytes, preserving `start < end` without overflow.
        #[inline]
        #[must_use]
        pub(crate) fn shift(self, offset: usize) -> (result: Option<Self>)
            ensures
                match result {
                    Some(shifted) => shifted.bounds() == (
                        vstd::prelude::SpecAdd::spec_add(self.bounds().0, offset as vstd::prelude::int),
                        vstd::prelude::SpecAdd::spec_add(self.bounds().1, offset as vstd::prelude::int),
                    ),
                    None => vstd::prelude::SpecOrd::spec_gt(
                        vstd::prelude::SpecAdd::spec_add(self.bounds().1, offset as vstd::prelude::int),
                        usize::MAX as vstd::prelude::int,
                    ),
                },
        {
            let lo = *self.start();
            let hi = *self.end();
            match (lo.checked_add(offset), hi.checked_add(offset)) {
                (Some(start), Some(end)) => Self::new(start, end),
                _ => None,
            }
        }
    }
}

::vstd::prelude::verus! {

    /// Exposes the runtime `CheckEvidence` variants to the proof.
    #[expect(dead_code, missing_copy_implementations, missing_debug_implementations, reason = "Verus requires a public proxy and disallows runtime trait implementations on it")]
    #[verifier::external_type_specification]
    #[doc(hidden)]
    pub struct ExCheckEvidence(CheckEvidence);

    impl CheckEvidence {
        /// Whether this evidence closes the mutant after confirmed restoration.
        #[inline]
        #[must_use]
        pub const fn closed(self) -> (closed: bool)
            ensures
                closed == match self {
                    Self::Proof | Self::Structure | Self::EquivalentByLint => true,
                    Self::Suites(unit, property) => unit is Killed && property is Killed,
                    Self::Open => false,
                },
        {
            match self {
                Self::Proof | Self::Structure | Self::EquivalentByLint => true,
                Self::Suites(unit, property) => killed_by_both_suites(unit, property),
                Self::Open => false,
            }
        }

        /// The public outcome name and suite results are projections of the same oracle observation.
        #[inline]
        #[must_use]
        pub const fn report_labels(self) -> (labels: (&'static str, Option<(UnitOutcome, PropertyOutcome)>))
            ensures
                match self {
                    Self::EquivalentByLint => labels == ("equivalent_by_lint", None),
                    Self::Open => labels == ("open", None),
                    Self::Proof => labels == ("proof", None),
                    Self::Structure => labels == ("structure", None),
                    Self::Suites(unit, property) => labels == ("suites", Some((unit, property))),
                },
        {
            match self {
                Self::EquivalentByLint => ("equivalent_by_lint", None),
                Self::Open => ("open", None),
                Self::Proof => ("proof", None),
                Self::Structure => ("structure", None),
                Self::Suites(unit, property) => ("suites", Some((unit, property))),
            }
        }
    }

    /// Returns whether both suites killed the mutant.
    ///
    /// The caller supplies completed, independent boundary unit and property
    /// test outcomes for the same mutant.
    #[inline]
    #[must_use]
    pub const fn killed_by_both_suites(unit: UnitOutcome, property: PropertyOutcome) -> (killed: bool)
        ensures
            killed == (unit is Killed && property is Killed),
    {
        matches!(unit, UnitOutcome::Killed) && matches!(property, PropertyOutcome::Killed)
    }

    /// Whether a nonempty mutation span fits entirely within a function.
    ///
    /// All offsets are measured in bytes from the start of the same source file.
    #[inline]
    #[must_use]
    pub const fn contains_edit(
        function: FunctionSpan,
        edit: EditSpan,
    ) -> (inside: bool)
        ensures
            inside == (vstd::prelude::SpecOrd::spec_le(function.bounds().0, edit.bounds().0)
                && vstd::prelude::SpecOrd::spec_le(edit.bounds().1, function.bounds().1)),
    {
        *function.start() <= *edit.start() && *edit.end() <= *function.end()
    }
} // verus!

/// Render an error and its full `.source()` chain as a single `": "`-delimited string.
#[inline]
#[must_use]
pub fn format_error_chain(error: &dyn Error) -> String {
    let mut rendered = error.to_string();
    let mut current = error.source();
    while let Some(source) = current {
        rendered.push_str(": ");
        rendered.push_str(&source.to_string());
        current = source.source();
    }
    rendered
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Cross-module test helpers shared across unit and property suites.
    #![expect(
        clippy::redundant_pub_crate,
        reason = "crate-visible test helper shared across sibling test modules while satisfying unreachable_pub"
    )]

    mod tests {
        #![expect(
            clippy::expect_used,
            reason = "fixture helper regressions must fail immediately on setup or command error"
        )]
        use super::{write_test_executable, write_test_executable_in};
        use std::fs::{self, OpenOptions};
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;
        use std::process::Command;

        #[test]
        fn writes_executable_with_owner_only_mode_and_streams_body() {
            let dir = tempfile::tempdir().expect("tempdir");
            let script = dir.path().join("hello");
            write_test_executable(&script, "#!/bin/sh\nprintf 'ok %s\\n' \"$1\"\n")
                .expect("write fixture");
            let mode = fs::metadata(&script)
                .expect("script metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
            let out = Command::new(&script)
                .arg("world")
                .output()
                .expect("run script");
            assert!(out.status.success());
            assert_eq!(out.stdout, b"ok world\n");
        }

        #[test]
        fn handles_leading_hyphen_relative_path() {
            let dir = tempfile::tempdir().expect("tempdir");
            write_test_executable_in(
                Some(dir.path()),
                Path::new("-lead-hyphen"),
                "#!/bin/sh\necho hyphen-ok\n",
            )
            .expect("write leading-hyphen relative fixture");
            let script = dir.path().join("-lead-hyphen");
            let mode = fs::metadata(&script)
                .expect("script metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
            let out = Command::new(&script).output().expect("run hyphen script");
            assert!(out.status.success());
            assert_eq!(out.stdout, b"hyphen-ok\n");
        }

        #[test]
        fn reports_stderr_when_parent_directory_is_missing() {
            let dir = tempfile::tempdir().expect("tempdir");
            let missing = dir.path().join("no-such-parent/tool");
            let err = write_test_executable(&missing, "#!/bin/sh\n")
                .expect_err("missing parent must fail");
            let message = err.to_string();
            assert!(message.contains("no-such-parent/tool"), "{message}");
            let (_, after_status) = message
                .split_once("exit status:")
                .expect("expected formatted exit status in error");
            let (_, stderr_detail) = after_status
                .split_once(": ")
                .expect("expected shell stderr diagnostic after exit status");
            assert!(
                !stderr_detail.trim().is_empty(),
                "expected non-empty shell stderr detail in error: {message}"
            );
        }

        #[test]
        fn replaces_open_writable_fixture_without_busy_inode() {
            let dir = tempfile::tempdir().expect("tempdir");
            let script = dir.path().join("busy-tool");
            let open_writer = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&script)
                .expect("hold open writable descriptor on prior inode");
            write_test_executable(&script, "#!/bin/sh\necho fresh-inode\n")
                .expect("replace fixture with fresh inode");
            let out = Command::new(&script)
                .output()
                .expect("execute replaced fixture while old inode remains open");
            assert!(out.status.success());
            assert_eq!(out.stdout, b"fresh-inode\n");
            drop(open_writer);
        }
    }

    use std::io::{self, Write as _};
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// Return an independent `git` command sanitized against ambient repository/hash/signing overrides.
    pub(crate) fn plain_git() -> Command {
        let mut cmd = Command::new("git");
        for var in [
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_DEFAULT_HASH",
        ] {
            cmd.env_remove(var);
        }
        cmd.args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultObjectFormat=sha1",
        ]);
        cmd
    }

    /// Write a disposable executable fixture in a short-lived child process so concurrent test
    /// `fork()` calls cannot inherit a writable descriptor and trigger Linux `ETXTBSY`.
    pub(crate) fn write_test_executable(path: &Path, body: &str) -> io::Result<()> {
        write_test_executable_in(None, path, body)
    }

    /// Execute the child-process fixture writer, optionally rooted in `cwd` for relative paths.
    fn write_test_executable_in(cwd: Option<&Path>, path: &Path, body: &str) -> io::Result<()> {
        let mut command = Command::new("/bin/sh");
        if let Some(dir) = cwd {
            command.current_dir(dir);
        }
        let mut child = match command
            .args([
                "-c",
                "case \"$1\" in -*) target=\"./$1\" ;; *) target=\"$1\" ;; esac; rm -f -- \"$target\" && umask 077 && cat > \"$target\" && chmod -- 0700 \"$target\"",
                "_",
            ])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => return Err(err),
        };
        let write_result = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing piped stdin for test executable helper"))
            .and_then(|mut stdin| stdin.write_all(body.as_bytes()));
        let output = match child.wait_with_output() {
            Ok(output) => output,
            Err(err) => return Err(err),
        };
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim();
            return Err(io::Error::other(if detail.is_empty() {
                format!(
                    "write executable fixture {}: {}",
                    path.display(),
                    output.status
                )
            } else {
                format!(
                    "write executable fixture {}: {}: {detail}",
                    path.display(),
                    output.status
                )
            }));
        }
        write_result
    }
}

#[cfg(test)]
mod format_error_chain_fixture {
    #![expect(
        clippy::question_mark_used,
        reason = "thiserror::Error derive generates `?` when unwrapping Option<Box<Self>> source"
    )]
    #![expect(
        clippy::redundant_pub_crate,
        reason = "fixture shared only between root unit and property test modules"
    )]

    /// Synthetic nested error node used by `format_error_chain` unit and property tests.
    #[derive(Debug, thiserror::Error)]
    #[error("{message}")]
    pub(super) struct ChainNode {
        /// Display text for this node.
        message: String,
        /// Optional nested cause.
        #[source]
        source: Option<Box<Self>>,
    }

    /// Construct a nested error chain from outer-most to inner-most message.
    pub(super) fn build_chain<S>(parts: &[S]) -> ChainNode
    where
        S: AsRef<str>,
    {
        let mut iter = parts.iter().rev();
        let mut node = ChainNode {
            message: iter.next().map_or_default(|part| part.as_ref().to_owned()),
            source: None,
        };
        for part in iter {
            node = ChainNode {
                message: part.as_ref().to_owned(),
                source: Some(Box::new(node)),
            };
        }
        node
    }
}

#[cfg(test)]
mod tests {
    mod format_error_chain {
        use super::super::format_error_chain;
        use super::super::format_error_chain_fixture::build_chain;

        #[test]
        fn formats_zero_one_and_multiple_causes_including_adjacent_identical_text() {
            assert_eq!(format_error_chain(&build_chain(&["leaf"])), "leaf");
            assert_eq!(
                format_error_chain(&build_chain(&["outer", "inner"])),
                "outer: inner"
            );
            assert_eq!(
                format_error_chain(&build_chain(&["same", "same", "leaf"])),
                "same: same: leaf"
            );
        }
    }

    mod check_evidence {
        mod closed {
            use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};

            #[test]
            fn closes_only_on_non_suite_proofs_or_double_kill() {
                assert!(CheckEvidence::Proof.closed());
                assert!(CheckEvidence::Structure.closed());
                assert!(CheckEvidence::EquivalentByLint.closed());
                assert!(!CheckEvidence::Open.closed());
                assert!(
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed).closed()
                );
                assert!(
                    !CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived).closed()
                );
                assert!(
                    !CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed).closed()
                );
                assert!(
                    !CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived)
                        .closed()
                );
            }
        }

        mod report_labels {
            use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};

            #[test]
            fn projects_exact_outcome_and_optional_suite_pair_for_each_variant() {
                assert_eq!(
                    CheckEvidence::EquivalentByLint.report_labels(),
                    ("equivalent_by_lint", None)
                );
                assert_eq!(CheckEvidence::Open.report_labels(), ("open", None));
                assert_eq!(CheckEvidence::Proof.report_labels(), ("proof", None));
                assert_eq!(
                    CheckEvidence::Structure.report_labels(),
                    ("structure", None)
                );
                assert_eq!(
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed)
                        .report_labels(),
                    (
                        "suites",
                        Some((UnitOutcome::Killed, PropertyOutcome::Killed))
                    )
                );
                assert_eq!(
                    CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived)
                        .report_labels(),
                    (
                        "suites",
                        Some((UnitOutcome::Killed, PropertyOutcome::Survived))
                    )
                );
                assert_eq!(
                    CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed)
                        .report_labels(),
                    (
                        "suites",
                        Some((UnitOutcome::Survived, PropertyOutcome::Killed))
                    )
                );
                assert_eq!(
                    CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived)
                        .report_labels(),
                    (
                        "suites",
                        Some((UnitOutcome::Survived, PropertyOutcome::Survived))
                    )
                );
            }
        }
    }

    mod contains_edit {
        #![expect(clippy::expect_used, reason = "fixed test spans satisfy start < end")]
        use super::super::{EditSpan, FunctionSpan, contains_edit};

        #[test]
        fn requires_edit_within_function_endpoints() {
            let func = FunctionSpan::new(10, 20).expect("valid function span");
            assert!(contains_edit(func, EditSpan::new(10, 20).expect("exact")));
            assert!(contains_edit(func, EditSpan::new(12, 18).expect("inner")));
            assert!(!contains_edit(
                func,
                EditSpan::new(9, 20).expect("left out")
            ));
            assert!(!contains_edit(
                func,
                EditSpan::new(10, 21).expect("right out")
            ));
            assert!(!contains_edit(
                func,
                EditSpan::new(20, 25).expect("disjoint")
            ));
        }
    }

    mod edit_span {
        mod new {
            #![expect(
                clippy::expect_used,
                reason = "fixed strictly ordered bounds construct a valid EditSpan"
            )]
            use crate::EditSpan;

            #[test]
            fn accepts_strictly_ordered_bounds() {
                let span = EditSpan::new(2, 9).expect("valid edit span");
                assert_eq!((*span.start(), *span.end()), (2, 9));
            }

            #[test]
            fn rejects_empty_and_inverted_bounds() {
                assert_eq!(EditSpan::new(0, 0), None);
                assert_eq!(EditSpan::new(5, 5), None);
                assert_eq!(EditSpan::new(6, 5), None);
            }
        }

        mod range {
            #![expect(clippy::expect_used, reason = "fixed test span satisfies start < end")]
            use crate::EditSpan;

            #[test]
            fn returns_half_open_byte_range() {
                let span = EditSpan::new(4, 11).expect("valid edit span");
                assert_eq!(span.range(), 4..11);
            }
        }
    }

    mod function_span {
        mod new {
            #![expect(
                clippy::expect_used,
                reason = "fixed strictly ordered bounds construct a valid FunctionSpan"
            )]
            use crate::FunctionSpan;

            #[test]
            fn accepts_strictly_ordered_bounds() {
                let span = FunctionSpan::new(1, 7).expect("valid function span");
                assert_eq!((*span.start(), *span.end()), (1, 7));
            }

            #[test]
            fn rejects_empty_and_inverted_bounds() {
                assert_eq!(FunctionSpan::new(0, 0), None);
                assert_eq!(FunctionSpan::new(8, 8), None);
                assert_eq!(FunctionSpan::new(9, 8), None);
            }
        }

        mod range {
            #![expect(clippy::expect_used, reason = "fixed test span satisfies start < end")]
            use crate::FunctionSpan;

            #[test]
            fn returns_half_open_byte_range() {
                let span = FunctionSpan::new(3, 15).expect("valid function span");
                assert_eq!(span.range(), 3..15);
            }
        }
    }

    mod killed_by_both_suites {
        use super::super::{PropertyOutcome, UnitOutcome, killed_by_both_suites};

        #[test]
        fn returns_true_only_when_both_suites_killed() {
            assert!(killed_by_both_suites(
                UnitOutcome::Killed,
                PropertyOutcome::Killed
            ));
            assert!(!killed_by_both_suites(
                UnitOutcome::Killed,
                PropertyOutcome::Survived
            ));
            assert!(!killed_by_both_suites(
                UnitOutcome::Survived,
                PropertyOutcome::Killed
            ));
            assert!(!killed_by_both_suites(
                UnitOutcome::Survived,
                PropertyOutcome::Survived
            ));
        }
    }

    mod source_substitution {
        mod new {
            #![expect(
                clippy::expect_used,
                reason = "valid test spans and substitutions must succeed"
            )]
            use super::super::super::{EditSpan, SourceSubstitution, SourceSubstitutionError};

            #[test]
            fn accepts_matching_multibyte_utf8_substitution() {
                let span = EditSpan::try_new(3, 5).expect("3 < 5");

                let sub = SourceSubstitution::new(span, String::from("\u{e9}"), String::from("e"))
                    .expect("multibyte utf8 width matches 2 bytes");

                assert_eq!(*sub.span(), span);
                assert_eq!(sub.original(), "\u{e9}");
                assert_eq!(sub.replacement(), "e");
            }

            #[test]
            fn rejects_unchanged_utf8_substitution() {
                let span = EditSpan::try_new(3, 5).expect("3 < 5");

                let result =
                    SourceSubstitution::new(span, String::from("\u{e9}"), String::from("\u{e9}"));

                assert_eq!(result, Err(SourceSubstitutionError::Unchanged));
            }

            #[test]
            fn rejects_mismatched_utf8_byte_width() {
                let span = EditSpan::try_new(3, 4).expect("3 < 4");

                let result =
                    SourceSubstitution::new(span, String::from("\u{e9}"), String::from("e"));

                assert_eq!(result, Err(SourceSubstitutionError::WidthMismatch));
            }
        }
    }

    mod valid_non_blank_text {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "valid fixture text must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadNonBlankText, NonBlankText, NonBlankTextError, ValidNonBlankText,
                    };
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    #[test]
                    fn accepts_non_blank_ascii_text() {
                        let raw = "  approved justification  ";

                        let result = ValidNonBlankText::check(raw);

                        assert_eq!(result, Ok(()));
                    }

                    #[test]
                    fn accepts_multiline_and_unicode_non_blank_text() {
                        let raw =
                            String::from("\u{2003}caf\u{e9}\r\nsecond line\t\u{03b1}\u{2014}");

                        let text =
                            NonBlankText::try_new(raw.clone()).expect("non-blank unicode prose");

                        assert_eq!(text.as_inner(), &raw);
                    }

                    #[test]
                    fn rejects_empty_text() {
                        let result = ValidNonBlankText::check("");

                        assert_eq!(result, Err(BadNonBlankText));
                    }

                    #[test]
                    fn rejects_ascii_whitespace_only_text() {
                        let result = NonBlankText::try_new(String::from(" \t\r\n "));

                        assert_eq!(
                            result,
                            Err(NonBlankTextError::ValidNonBlankText(BadNonBlankText))
                        );
                    }

                    #[test]
                    fn rejects_unicode_whitespace_only_text() {
                        let result =
                            NonBlankText::try_new(String::from("\u{00a0}\u{2003}\u{3000}"));

                        assert_eq!(
                            result,
                            Err(NonBlankTextError::ValidNonBlankText(BadNonBlankText))
                        );
                    }

                    #[test]
                    fn round_trips_non_blank_text_as_plain_json_string() {
                        let text = NonBlankText::try_new(String::from("line 1\nline 2"))
                            .expect("non-blank text");

                        let wire = to_value(&text).expect("serialize non-blank text");
                        let decoded: NonBlankText =
                            from_value(wire.clone()).expect("deserialize non-blank text");

                        assert_eq!(wire, json!("line 1\nline 2"));
                        assert_eq!(decoded, text);
                    }

                    #[test]
                    fn rejects_blank_json_string_on_deserialization() {
                        let wire = json!(" \t\r\n\u{2003}");

                        let err = from_value::<NonBlankText>(wire)
                            .expect_err("blank json string must fail");

                        assert!(
                            err.to_string().contains(
                                "text must contain at least one non-whitespace character"
                            ),
                            "unexpected error: {err}"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod format_error_chain {
        use super::super::format_error_chain;
        use super::super::format_error_chain_fixture::build_chain;
        use proptest::collection::vec as prop_vec;
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        proptest! {
            #![proptest_config(Config::with_cases(32))]
            #[test]
            fn matches_colon_space_join_of_messages(parts in prop_vec("[a-z0-9 ]{0,12}", 1..6)) {
                assert_eq!(format_error_chain(&build_chain(&parts)), parts.join(": "));
            }
        }
    }

    mod check_evidence {
        mod closed {
            use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ONE: usize = 1;
            const FOUR: usize = 4;

            proptest! {
                #![proptest_config(Config::with_cases(16))]
                #[test]
                fn agrees_with_closed_decision_table(repeats in ONE..=FOUR) {
                    let cases = [
                        (CheckEvidence::Proof, true),
                        (CheckEvidence::Structure, true),
                        (CheckEvidence::EquivalentByLint, true),
                        (CheckEvidence::Open, false),
                        (
                            CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Killed),
                            true,
                        ),
                        (
                            CheckEvidence::Suites(UnitOutcome::Killed, PropertyOutcome::Survived),
                            false,
                        ),
                        (
                            CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Killed),
                            false,
                        ),
                        (
                            CheckEvidence::Suites(UnitOutcome::Survived, PropertyOutcome::Survived),
                            false,
                        ),
                    ];
                    for _ in 0..repeats {
                        for (evidence, expected) in cases {
                            prop_assert_eq!(evidence.closed(), expected);
                        }
                    }
                }
            }
        }

        mod report_labels {
            use crate::{CheckEvidence, PropertyOutcome, UnitOutcome};
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(16))]
                #[test]
                fn agrees_with_report_labels_projection_table(
                    unit in any::<UnitOutcome>(),
                    property in any::<PropertyOutcome>(),
                ) {
                    let non_suites = [
                        (CheckEvidence::EquivalentByLint, "equivalent_by_lint"),
                        (CheckEvidence::Open, "open"),
                        (CheckEvidence::Proof, "proof"),
                        (CheckEvidence::Structure, "structure"),
                    ];
                    for (evidence, outcome) in non_suites {
                        prop_assert_eq!(evidence.report_labels(), (outcome, None));
                    }
                    prop_assert_eq!(
                        CheckEvidence::Suites(unit, property).report_labels(),
                        ("suites", Some((unit, property)))
                    );
                }
            }
        }
    }

    mod contains_edit {
        #![expect(
            clippy::expect_used,
            reason = "proptest strategies construct strictly ordered spans"
        )]
        use super::super::{EditSpan, FunctionSpan, contains_edit};
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        const ZERO: usize = 0;
        const ONE: usize = 1;

        proptest! {
            #![proptest_config(Config::with_cases(32))]
            #[test]
            fn matches_endpoint_inclusion_predicate(
                f_start in ZERO..1000,
                f_len in ONE..500,
                e_start in ZERO..1500,
                e_len in ONE..500,
            ) {
                let f_end = f_start.checked_add(f_len).expect("bounded");
                let e_end = e_start.checked_add(e_len).expect("bounded");
                let func = FunctionSpan::new(f_start, f_end).expect("valid function span");
                let edit = EditSpan::new(e_start, e_end).expect("valid edit span");
                prop_assert_eq!(contains_edit(func, edit), f_start <= e_start && e_end <= f_end);
            }
        }
    }

    mod edit_span {
        mod new {
            #![expect(
                clippy::expect_used,
                reason = "bounded proptest lengths construct valid ordered spans"
            )]
            use crate::EditSpan;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ZERO: usize = 0;
            const ONE: usize = 1;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn accepts_strictly_ordered_bounds(start in ZERO..1000, len in ONE..500) {
                    let end = start.checked_add(len).expect("bounded");
                    let span = EditSpan::new(start, end).expect("strictly ordered span");
                    prop_assert_eq!((*span.start(), *span.end()), (start, end));
                }

                #[test]
                fn rejects_empty_and_inverted_bounds(end in ZERO..1000, delta in ZERO..500) {
                    let start = end.checked_add(delta).expect("bounded");
                    prop_assert_eq!(EditSpan::new(start, end), None);
                }
            }
        }

        mod range {
            #![expect(
                clippy::expect_used,
                reason = "proptest strategies construct strictly ordered spans"
            )]
            use crate::EditSpan;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ZERO: usize = 0;
            const ONE: usize = 1;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_constructed_start_and_end(start in ZERO..1000, len in ONE..500) {
                    let end = start.checked_add(len).expect("bounded");
                    let span = EditSpan::new(start, end).expect("valid edit span");
                    prop_assert_eq!(span.range(), start..end);
                }
            }
        }
    }

    mod function_span {
        mod new {
            #![expect(
                clippy::expect_used,
                reason = "bounded proptest lengths construct valid ordered spans"
            )]
            use crate::FunctionSpan;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ZERO: usize = 0;
            const ONE: usize = 1;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn accepts_strictly_ordered_bounds(start in ZERO..1000, len in ONE..500) {
                    let end = start.checked_add(len).expect("bounded");
                    let span = FunctionSpan::new(start, end).expect("strictly ordered span");
                    prop_assert_eq!((*span.start(), *span.end()), (start, end));
                }

                #[test]
                fn rejects_empty_and_inverted_bounds(end in ZERO..1000, delta in ZERO..500) {
                    let start = end.checked_add(delta).expect("bounded");
                    prop_assert_eq!(FunctionSpan::new(start, end), None);
                }
            }
        }

        mod range {
            #![expect(
                clippy::expect_used,
                reason = "proptest strategies construct strictly ordered spans"
            )]
            use crate::FunctionSpan;
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            const ZERO: usize = 0;
            const ONE: usize = 1;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn matches_constructed_start_and_end(start in ZERO..1000, len in ONE..500) {
                    let end = start.checked_add(len).expect("bounded");
                    let span = FunctionSpan::new(start, end).expect("valid function span");
                    prop_assert_eq!(span.range(), start..end);
                }
            }
        }
    }

    mod killed_by_both_suites {
        use super::super::{PropertyOutcome, UnitOutcome, killed_by_both_suites};
        use proptest::prelude::*;
        use proptest::test_runner::Config;

        const ONE: usize = 1;
        const FOUR: usize = 4;

        proptest! {
            #![proptest_config(Config::with_cases(16))]
            #[test]
            fn equals_logical_conjunction_of_kills(repeats in ONE..=FOUR) {
                let cases = [
                    (UnitOutcome::Killed, PropertyOutcome::Killed, true),
                    (UnitOutcome::Killed, PropertyOutcome::Survived, false),
                    (UnitOutcome::Survived, PropertyOutcome::Killed, false),
                    (UnitOutcome::Survived, PropertyOutcome::Survived, false),
                ];
                for _ in 0..repeats {
                    for (unit, property, expected) in cases {
                        prop_assert_eq!(killed_by_both_suites(unit, property), expected);
                    }
                }
            }
        }
    }

    mod source_substitution {
        mod new {
            #![expect(
                clippy::expect_used,
                reason = "bounded offsets and non-empty UTF-8 strings construct valid spans"
            )]
            use super::super::super::{EditSpan, SourceSubstitution, SourceSubstitutionError};
            use proptest::prelude::*;
            use proptest::test_runner::Config;

            proptest! {
                #![proptest_config(Config::with_cases(32))]
                #[test]
                fn preserves_valid_utf8_text(
                    offset in 0..=u16::MAX,
                    original in ".{1,12}",
                ) {
                    let start = usize::from(offset);
                    let end = start.checked_add(original.len()).expect("bounded end");
                    let span = EditSpan::try_new(start, end).expect("nonempty span");
                    let replacement = format!("{original}!");

                    let sub = SourceSubstitution::new(span, original.clone(), replacement.clone())
                        .expect("valid substitution");

                    prop_assert_eq!(*sub.span(), span);
                    prop_assert_eq!(sub.original(), &original);
                    prop_assert_eq!(sub.replacement(), &replacement);
                }

                #[test]
                fn rejects_unchanged_utf8_text(
                    offset in 0..=u16::MAX,
                    original in ".{1,12}",
                ) {
                    let start = usize::from(offset);
                    let end = start.checked_add(original.len()).expect("bounded end");
                    let span = EditSpan::try_new(start, end).expect("nonempty span");

                    let result = SourceSubstitution::new(span, original.clone(), original);

                    prop_assert_eq!(result, Err(SourceSubstitutionError::Unchanged));
                }

                #[test]
                fn rejects_mismatched_span_width(
                    offset in 0..=u16::MAX,
                    original in ".{1,12}",
                ) {
                    let start = usize::from(offset);
                    let wider_end = start
                        .checked_add(original.len())
                        .and_then(|end| end.checked_add(1))
                        .expect("bounded wider end");
                    let wider = EditSpan::try_new(start, wider_end).expect("wider span");
                    let replacement = format!("{original}!");

                    let result = SourceSubstitution::new(wider, original, replacement);

                    prop_assert_eq!(result, Err(SourceSubstitutionError::WidthMismatch));
                }
            }
        }
    }

    mod valid_non_blank_text {
        mod predicate {
            mod check {
                mod str {
                    #![expect(
                        clippy::expect_used,
                        reason = "oracle-valid text must construct and round-trip cleanly"
                    )]
                    use super::super::super::super::super::{
                        BadNonBlankText, NonBlankText, NonBlankTextError, ValidNonBlankText,
                    };
                    use proptest::collection::vec as prop_vec;
                    use proptest::prelude::*;
                    use proptest::test_runner::Config;
                    use serde_json::{from_value, json, to_value};
                    use verin::Predicate as _;

                    proptest! {
                        #![proptest_config(Config::with_cases(64))]
                        #[test]
                        fn agrees_with_independent_char_whitespace_oracle(
                            chars in prop_vec(
                                prop_oneof![
                                    Just(' '),
                                    Just('\t'),
                                    Just('\r'),
                                    Just('\n'),
                                    Just('\u{00a0}'),
                                    Just('\u{2003}'),
                                    Just('a'),
                                    Just('Z'),
                                    Just('0'),
                                    Just('\u{00e9}'),
                                    Just('\u{03b1}'),
                                    Just('\u{2014}'),
                                    Just('\u{0007}'),
                                ],
                                0..16,
                            ),
                        ) {
                            let raw: String = chars.into_iter().collect();
                            let expected_valid = raw.chars().any(|ch| !ch.is_whitespace());
                            if expected_valid {
                                prop_assert_eq!(ValidNonBlankText::check(&raw), Ok(()));
                                let text = NonBlankText::try_new(raw.clone())
                                    .expect("non-blank string");
                                prop_assert_eq!(text.as_inner(), &raw);
                                prop_assert_eq!(to_value(&text).expect("serialize"), json!(raw));
                                let decoded: NonBlankText =
                                    from_value(json!(raw)).expect("deserialize");
                                prop_assert_eq!(decoded, text);
                            } else {
                                prop_assert_eq!(ValidNonBlankText::check(&raw), Err(BadNonBlankText));
                                prop_assert_eq!(
                                    NonBlankText::try_new(raw.clone()),
                                    Err(NonBlankTextError::ValidNonBlankText(BadNonBlankText))
                                );
                                prop_assert!(from_value::<NonBlankText>(json!(raw)).is_err());
                            }
                        }
                    }
                }
            }
        }
    }
}
