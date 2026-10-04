//! Repository, snapshot, build-configuration, and tool-version
//! identity (ARCHITECTURE Section 4.1).
//!
//! The invariants here are carried by shape wherever a shape exists.
//! A Git object ID is twenty bytes, so every inhabitant is a valid ID
//! and only the hexadecimal boundary parser can fail. A repository
//! path is a head segment plus a tail, so emptiness is unrepresentable
//! and each segment already excludes separators, traversal, and
//! control bytes. An absolute path is exactly a repository path read
//! from the filesystem root, so the two share one grammar and one
//! prefix test. The effective build configuration of IDEA Section 3
//! admits no overrides, so its profile and feature selection are
//! single-inhabitant enumerations rather than fields a later stage
//! could disagree about.
//!
//! Two invariants have no constructive shape and are therefore checked
//! by private constructors, with the failing audit condition recorded
//! at the type: bounded lengths (an upper bound is a predicate, not a
//! shape) and the requirement that invocation-owned output roots lie
//! outside the repository (a cross-field relation between two
//! independently valid paths).

#![expect(
    clippy::implicit_return,
    reason = "the model uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible parsing is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the composition order from primitive identity to repository snapshot"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "enum patterns bind by reference; the paired ref-patterns lint forbids the alternative"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "the crate always links std; declaring an alloc dependency for two imports adds no value"
)]
#![expect(
    clippy::module_name_repetitions,
    reason = "ARCHITECTURE Section 4.1 names these types; the model keeps the documented spelling"
)]

use crate::model::digest::Digest;
use core::error;
use core::fmt;
use core::iter;
use std::collections::{BTreeMap, BTreeSet};

/// The greatest accepted length of one path segment, in bytes.
/// Estimated from the POSIX `NAME_MAX` every supported platform
/// enforces; widen it only when a real repository is refused.
pub const MAX_SEGMENT_BYTES: usize = 255;

/// The greatest accepted length of one whole path, in bytes.
/// Estimated from the POSIX `PATH_MAX` every supported platform
/// enforces; widen it only when a real repository is refused.
pub const MAX_PATH_BYTES: usize = 4096;

/// The greatest accepted length of one target triple, in bytes.
/// Estimated: the longest triple rustc publishes is well under half
/// this bound.
pub const MAX_TRIPLE_BYTES: usize = 64;

/// The greatest accepted length of one pre-release token, in bytes.
/// Estimated from the pinned toolchain channel names.
pub const MAX_PRE_RELEASE_BYTES: usize = 64;

/// The greatest accepted length of one tool's build metadata, in
/// bytes. Estimated from the pinned hash-and-date renderings, with
/// room for external tools to add another short identity token.
pub const MAX_TOOL_BUILD_BYTES: usize = 128;

/// The number of bytes in a Git SHA-1 object ID.
pub const OBJECT_ID_BYTES: usize = 20;

/// One failure while parsing or composing repository identity.
#[expect(
    clippy::error_impl_error,
    reason = "the repository convention is one error enum named Error per module"
)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the repository-identity refusal set is closed by this module's contract: adding a refusal must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A value was empty where the domain requires content.
    Empty {
        /// The domain that requires content.
        domain: &'static str,
    },
    /// A value exceeded its recorded upper bound.
    TooLong {
        /// The domain that carries the bound.
        domain: &'static str,
        /// The bound in bytes.
        limit: usize,
        /// The rejected length in bytes.
        length: usize,
    },
    /// A value's characters lie outside its grammar.
    Malformed {
        /// The domain that carries the grammar.
        domain: &'static str,
        /// The rendered reason the value is outside the grammar.
        detail: String,
    },
    /// An invocation-owned output root lies inside the repository, so
    /// child build artifacts would enter source discovery.
    OutputRootInsideRepository {
        /// The refused output root.
        root: AbsolutePath,
    },
    /// The pinned tool table names one tool twice.
    DuplicateTool {
        /// The repeated tool.
        tool: ToolName,
    },
    /// The pinned tool table omits a tool every mode needs.
    MissingTool {
        /// The absent tool.
        tool: ToolName,
    },
}

impl fmt::Display for Error {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty { domain } => write!(f, "{domain} must not be empty"),
            Self::TooLong {
                domain,
                limit,
                length,
            } => write!(
                f,
                "{domain} is {length} bytes, above the {limit}-byte limit"
            ),
            Self::Malformed { domain, detail } => {
                write!(f, "{domain} is malformed: {detail}")
            }
            Self::OutputRootInsideRepository { root } => write!(
                f,
                "invocation-owned output root {root} lies inside the repository"
            ),
            Self::DuplicateTool { tool } => {
                write!(f, "tool {tool} is pinned more than once")
            }
            Self::MissingTool { tool } => {
                write!(f, "tool {tool} is not pinned")
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the provided defaults for the remaining methods are correct for this error"
)]
impl error::Error for Error {}

/// One Git object ID.
///
/// The carrier is the decoded digest rather than its rendering, so
/// every inhabitant is a well-formed ID: mixed case, short IDs, and
/// non-hexadecimal text are refused once at the boundary parser and
/// can never reappear downstream. Only SHA-1 repositories are
/// supported; a SHA-256 repository is refused by length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId([u8; OBJECT_ID_BYTES]);

impl ObjectId {
    /// Builds an object ID from its decoded digest bytes.
    ///
    /// Every twenty-byte digest is a valid SHA-1 object ID; only its
    /// textual rendering needs boundary validation.
    #[cfg_attr(
        not(test),
        expect(
            clippy::single_call_fn,
            reason = "the trusted-byte seam keeps the private carrier closed while one pinned Git constant uses it"
        )
    )]
    #[inline]
    #[must_use]
    pub(crate) const fn from_bytes(bytes: [u8; OBJECT_ID_BYTES]) -> Self {
        Self(bytes)
    }

    /// Parses the canonical rendering: exactly forty lowercase
    /// hexadecimal digits.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is not exactly forty lowercase
    /// hexadecimal digits. Uppercase is refused rather than folded so
    /// that rendering is the exact inverse of parsing.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        let mut digest = [0; OBJECT_ID_BYTES];
        let mut digits = text.chars();
        for slot in &mut digest {
            let (Some(high), Some(low)) = (digits.next(), digits.next()) else {
                return Err(Error::Malformed {
                    domain: "object ID",
                    detail: format!(
                        "expected {} hexadecimal digits",
                        OBJECT_ID_BYTES.wrapping_mul(2)
                    ),
                });
            };
            let (Some(upper), Some(lower)) = (hex_digit(high), hex_digit(low)) else {
                return Err(Error::Malformed {
                    domain: "object ID",
                    detail: "only lowercase hexadecimal digits are accepted".to_owned(),
                });
            };
            *slot = upper.wrapping_mul(16).wrapping_add(lower);
        }
        if digits.next().is_some() {
            return Err(Error::Malformed {
                domain: "object ID",
                detail: format!(
                    "expected {} hexadecimal digits",
                    OBJECT_ID_BYTES.wrapping_mul(2)
                ),
            });
        }
        Ok(Self(digest))
    }

    /// The decoded digest bytes.
    #[inline]
    #[must_use]
    pub const fn bytes(&self) -> &[u8; OBJECT_ID_BYTES] {
        &self.0
    }
}

impl fmt::Display for ObjectId {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in &self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// The value of one lowercase hexadecimal digit, or `None`.
fn hex_digit(character: char) -> Option<u8> {
    if character.is_ascii_uppercase() {
        return None;
    }
    u8::try_from(character.to_digit(16)?).ok()
}

/// One path component.
///
/// The grammar excludes both separators, the two traversal names, the
/// null byte, and every ASCII control byte, so a sequence of segments
/// cannot encode an absolute path, escape its root, or smuggle a
/// terminator into a child process argument.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathSegment(String);

impl PathSegment {
    /// Parses one path component.
    ///
    /// # Errors
    ///
    /// Returns an error when the component is empty, longer than
    /// [`MAX_SEGMENT_BYTES`], a traversal name, or contains a
    /// separator or control byte.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "path segment",
            });
        }
        if text.len() > MAX_SEGMENT_BYTES {
            return Err(Error::TooLong {
                domain: "path segment",
                limit: MAX_SEGMENT_BYTES,
                length: text.len(),
            });
        }
        if text == "." || text == ".." {
            return Err(Error::Malformed {
                domain: "path segment",
                detail: "traversal components are not part of a canonical path".to_owned(),
            });
        }
        if let Some(refused) = text
            .chars()
            .find(|character| matches!(*character, '/' | '\\') || character.is_control())
        {
            return Err(Error::Malformed {
                domain: "path segment",
                detail: format!("character {refused:?} is not allowed in a component"),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The component text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PathSegment {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One canonical repository-relative path to a file or directory.
///
/// The head-plus-tail shape makes the empty path unrepresentable, and
/// [`PathSegment`]'s grammar makes a leading separator, a trailing
/// separator, a doubled separator, and a traversal component
/// unrepresentable. Ordering is by component rather than by the
/// rendered bytes so that a directory sorts immediately before its
/// contents; that ordering is the canonical order of ARCHITECTURE
/// Section 4.1's change set.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepositoryPath {
    /// The first component, which always exists.
    head: PathSegment,
    /// The remaining components in order.
    tail: Vec<PathSegment>,
}

/// One closed invocation artifact whose canonical path is total by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvocationArtifactPath {
    /// The complete initial cargo-mutants listing.
    InitialMutationListing,
    /// The complete global cargo-mutants proof listing.
    GlobalMutationListing,
    /// One target-specific cargo-mutants proof listing.
    TargetMutationListing(u64),
    /// The exact global function-span projection.
    GlobalMutationProjection,
    /// One target's exact function-span projection.
    TargetMutationProjection(u64),
    /// One task's complete cargo-mutants outcome document.
    MutationOutcome(Digest),
    /// The zero-byte input admitting one private dependency-copy parent.
    MutationDependencySeed(Digest),
}

impl RepositoryPath {
    /// Constructs one closed invocation artifact without reparsing text that
    /// the type itself renders.
    #[inline]
    #[must_use]
    pub(crate) fn invocation_artifact(artifact: InvocationArtifactPath) -> Self {
        let segment = |text: String| PathSegment(text);
        let (head, tail) = match artifact {
            InvocationArtifactPath::InitialMutationListing => (
                segment("mutation".to_owned()),
                vec![
                    segment("listings".to_owned()),
                    segment("initial.json".to_owned()),
                ],
            ),
            InvocationArtifactPath::GlobalMutationListing => (
                segment("mutation".to_owned()),
                vec![
                    segment("listings".to_owned()),
                    segment("global.json".to_owned()),
                ],
            ),
            InvocationArtifactPath::TargetMutationListing(index) => (
                segment("mutation".to_owned()),
                vec![
                    segment("listings".to_owned()),
                    segment(format!("target-{index}.json")),
                ],
            ),
            InvocationArtifactPath::GlobalMutationProjection => (
                segment("mutation-projection-global.diff".to_owned()),
                Vec::new(),
            ),
            InvocationArtifactPath::MutationOutcome(digest) => (
                segment(format!("task-{digest}")),
                vec![
                    segment("output".to_owned()),
                    segment("mutants.out".to_owned()),
                    segment("outcomes.json".to_owned()),
                ],
            ),
            InvocationArtifactPath::MutationDependencySeed(digest) => (
                segment(format!("task-{digest}")),
                vec![segment("dependency-seed".to_owned())],
            ),
            InvocationArtifactPath::TargetMutationProjection(index) => (
                segment(format!("mutation-projection-target-{index}.diff")),
                Vec::new(),
            ),
        };
        Self { head, tail }
    }

    /// Parses a separator-joined relative path.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is empty, longer than
    /// [`MAX_PATH_BYTES`], or holds a component outside
    /// [`PathSegment`]'s grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.len() > MAX_PATH_BYTES {
            return Err(Error::TooLong {
                domain: "path",
                limit: MAX_PATH_BYTES,
                length: text.len(),
            });
        }
        // Splitting at the first separator keeps the head total: text
        // carrying no separator is its own head, so there is no empty
        // component sequence left for the head to refuse.
        let (first, rest) = text
            .split_once('/')
            .map_or((text, None), |(before, after)| (before, Some(after)));
        let head = PathSegment::parse(first)?;
        let tail = rest
            .into_iter()
            .flat_map(|remainder| remainder.split('/'))
            .map(PathSegment::parse)
            .collect::<Result<Vec<PathSegment>, Error>>()?;
        Ok(Self { head, tail })
    }

    /// The components in order, starting with the head.
    #[inline]
    pub fn segments(&self) -> impl Iterator<Item = &PathSegment> {
        iter::once(&self.head).chain(self.tail.iter())
    }

    /// The final path component.
    #[inline]
    #[must_use]
    pub(crate) fn last_segment(&self) -> &PathSegment {
        self.tail.last().unwrap_or(&self.head)
    }

    /// The canonical parent directory, or repository root for a single
    /// component path.
    #[inline]
    #[must_use]
    pub(crate) fn parent(&self) -> Option<Self> {
        let mut tail = self.tail.clone();
        let _last = tail.pop()?;
        Some(Self {
            head: self.head.clone(),
            tail,
        })
    }

    /// Whether every component of `prefix` starts this path.
    #[inline]
    #[must_use]
    pub fn starts_with(&self, prefix: &Self) -> bool {
        let mut own = self.segments();
        prefix
            .segments()
            .all(|expected| own.next() == Some(expected))
    }
}

impl fmt::Display for RepositoryPath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.head)?;
        for segment in &self.tail {
            write!(f, "/{segment}")?;
        }
        Ok(())
    }
}

/// One canonical absolute path.
///
/// An absolute path is exactly the filesystem root followed by a
/// relative path, so it reuses that grammar rather than repeating it
/// and inherits the same non-empty, traversal-free guarantee. The
/// filesystem root itself is therefore not an inhabitant, which is
/// deliberate: neither a repository root nor an invocation-owned
/// output root may be the root directory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AbsolutePath(RepositoryPath);

impl AbsolutePath {
    /// Roots an already validated relative path at the filesystem root.
    #[inline]
    #[must_use]
    pub const fn from_relative(relative: RepositoryPath) -> Self {
        Self(relative)
    }

    /// Parses a separator-joined absolute path.
    ///
    /// # Errors
    ///
    /// Returns an error when the text does not begin at the
    /// filesystem root or its remainder is outside
    /// [`RepositoryPath`]'s grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        let relative = text.strip_prefix('/').ok_or_else(|| Error::Malformed {
            domain: "absolute path",
            detail: "an absolute path begins at the filesystem root".to_owned(),
        })?;
        RepositoryPath::parse(relative).map(Self)
    }

    /// The path below the filesystem root.
    #[inline]
    #[must_use]
    pub const fn relative(&self) -> &RepositoryPath {
        &self.0
    }

    /// Appends one validated relative path without reparsing lexical text.
    ///
    /// # Errors
    ///
    /// Returns an error when the composed path is longer than
    /// [`MAX_PATH_BYTES`].
    #[inline]
    pub(crate) fn join(&self, relative: &RepositoryPath) -> Result<Self, Error> {
        let root_length = self.0.to_string().len();
        let relative_length = relative.to_string().len();
        let length = root_length
            .checked_add(1)
            .and_then(|length| length.checked_add(relative_length))
            .unwrap_or(usize::MAX);
        if length > MAX_PATH_BYTES {
            return Err(Error::TooLong {
                domain: "path",
                limit: MAX_PATH_BYTES,
                length,
            });
        }
        let mut tail = self.0.tail.clone();
        tail.push(relative.head.clone());
        tail.extend(relative.tail.iter().cloned());
        Ok(Self(RepositoryPath {
            head: self.0.head.clone(),
            tail,
        }))
    }

    /// Whether this path lies at or below `prefix`.
    #[inline]
    #[must_use]
    pub fn starts_with(&self, prefix: &Self) -> bool {
        self.0.starts_with(&prefix.0)
    }
}

impl fmt::Display for AbsolutePath {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "/{}", self.0)
    }
}

/// One directory identified relative to a root.
///
/// The root itself has no components, so it cannot be spelled as a
/// [`RepositoryPath`]; naming it as its own case keeps the empty path
/// unrepresentable while still allowing a Cargo workspace whose root
/// is the repository root.
#[expect(
    clippy::exhaustive_enums,
    reason = "a directory relative to a root is either the root or below it: a third case must break every match"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Subdirectory {
    /// The root directory itself.
    Root,
    /// A directory below the root.
    Under(RepositoryPath),
}

impl fmt::Display for Subdirectory {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => f.write_str("."),
            Self::Under(path) => write!(f, "{path}"),
        }
    }
}

/// One Rust target triple.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetTriple(String);

impl TargetTriple {
    /// Parses one target triple.
    ///
    /// # Errors
    ///
    /// Returns an error when the text is empty, longer than
    /// [`MAX_TRIPLE_BYTES`], holds a character outside the lowercase
    /// alphanumeric grammar rustc uses, or carries fewer than two
    /// non-empty dash-separated components.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "target triple",
            });
        }
        if text.len() > MAX_TRIPLE_BYTES {
            return Err(Error::TooLong {
                domain: "target triple",
                limit: MAX_TRIPLE_BYTES,
                length: text.len(),
            });
        }
        if let Some(refused) = text.chars().find(|character| {
            !character.is_ascii_lowercase()
                && !character.is_ascii_digit()
                && !matches!(*character, '-' | '_' | '.')
        }) {
            return Err(Error::Malformed {
                domain: "target triple",
                detail: format!("character {refused:?} is not allowed in a triple"),
            });
        }
        let components: Vec<&str> = text.split('-').collect();
        if components.len() < 2 || components.iter().any(|part| part.is_empty()) {
            return Err(Error::Malformed {
                domain: "target triple",
                detail: "a triple has at least two non-empty dash-separated components".to_owned(),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The triple text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TargetTriple {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The Cargo profile the initial product compiles under.
///
/// IDEA Section 3 accepts no profile override, so the profile has one
/// inhabitant. Keeping it a named type rather than an implicit
/// assumption means a later profile arrives as a new variant that
/// breaks every match instead of as a silently ignored field.
#[expect(
    clippy::exhaustive_enums,
    reason = "IDEA Section 3 fixes the test profile: adding a profile must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Profile {
    /// Cargo's test profile.
    Test,
}

impl Profile {
    /// The stable lowercase name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Test => "test",
        }
    }
}

impl fmt::Display for Profile {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The Cargo feature selection the initial product resolves under.
///
/// IDEA Section 3 accepts no feature override, so the selection has
/// one inhabitant for the same reason [`Profile`] does.
#[expect(
    clippy::exhaustive_enums,
    reason = "IDEA Section 3 fixes the default feature selection: adding a selection must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FeatureSelection {
    /// Each package's default features and nothing else.
    Default,
}

impl FeatureSelection {
    /// The stable lowercase name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
        }
    }
}

impl fmt::Display for FeatureSelection {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The one effective build configuration that governs source
/// discovery, test inventory, and verification alike (IDEA Section 3).
///
/// The three components are independent, and every combination of
/// their inhabitants is valid, so the product type needs no checked
/// constructor: fixing the profile and feature selection to single
/// inhabitants already removes every configuration the initial product
/// refuses to accept.
#[expect(
    clippy::exhaustive_structs,
    reason = "the effective configuration is closed by IDEA Section 3: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BuildConfiguration {
    /// The host target the tool builds and runs for.
    pub target: TargetTriple,
    /// The Cargo profile.
    pub profile: Profile,
    /// The Cargo feature selection.
    pub features: FeatureSelection,
}

/// The canonical fingerprint of every Cargo configuration source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigurationGraphFingerprint(Digest);

impl ConfigurationGraphFingerprint {
    /// Names one already-domain-separated configuration graph digest.
    #[inline]
    #[must_use]
    pub const fn new(digest: Digest) -> Self {
        Self(digest)
    }
}

impl fmt::Display for ConfigurationGraphFingerprint {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The canonical fingerprint of the caller workspace lock state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceLockFingerprint(Digest);

impl SourceLockFingerprint {
    /// Names one already-domain-separated source-lock digest.
    #[inline]
    #[must_use]
    pub const fn new(digest: Digest) -> Self {
        Self(digest)
    }
}

impl fmt::Display for SourceLockFingerprint {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The canonical fingerprint of the ambient environment children inherit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InheritedEnvironmentFingerprint(Digest);

impl InheritedEnvironmentFingerprint {
    /// Names one already-domain-separated inherited-environment digest.
    #[inline]
    #[must_use]
    pub const fn new(digest: Digest) -> Self {
        Self(digest)
    }
}

impl fmt::Display for InheritedEnvironmentFingerprint {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The complete non-secret identity of Cargo's ignored and ambient inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CargoExecutionInputs {
    /// Every Cargo configuration path, state, and byte.
    configuration_graph: ConfigurationGraphFingerprint,
    /// The caller workspace lock path, state, and bytes.
    source_lock: SourceLockFingerprint,
    /// The ambient environment after the child scrub policy.
    inherited_environment: InheritedEnvironmentFingerprint,
}

impl CargoExecutionInputs {
    /// Composes the three independently domain-separated input identities.
    #[inline]
    #[must_use]
    pub const fn new(
        configuration_graph: ConfigurationGraphFingerprint,
        source_lock: SourceLockFingerprint,
        inherited_environment: InheritedEnvironmentFingerprint,
    ) -> Self {
        Self {
            configuration_graph,
            source_lock,
            inherited_environment,
        }
    }

    /// The Cargo configuration graph identity.
    #[inline]
    #[must_use]
    pub const fn configuration_graph(self) -> ConfigurationGraphFingerprint {
        self.configuration_graph
    }

    /// The caller workspace lock identity.
    #[inline]
    #[must_use]
    pub const fn source_lock(self) -> SourceLockFingerprint {
        self.source_lock
    }

    /// The inherited child-environment identity.
    #[inline]
    #[must_use]
    pub const fn inherited_environment(self) -> InheritedEnvironmentFingerprint {
        self.inherited_environment
    }
}

/// One external tool whose version is part of the correctness
/// contract (IDEA Section 7).
#[expect(
    clippy::exhaustive_enums,
    reason = "the pinned tool set is closed by ARCHITECTURE Section 10: adding a tool must break every match"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolName {
    /// Cargo, whose resolver and configuration interfaces every mode trusts.
    Cargo,
    /// The Cargo selected by the pinned branch-coverage toolchain.
    CargoBranchCoverage,
    /// The Rust compiler that builds every package under test.
    Rustc,
    /// The nightly Rust compiler that provides the unstable
    /// branch-coverage interface of IDEA Section 5.5.
    RustcBranchCoverage,
    /// The test runner that supplies inventory and execution.
    CargoNextest,
    /// The coverage driver.
    CargoLlvmCov,
    /// The mutation driver.
    CargoMutants,
}

impl ToolName {
    /// The stable name used in diagnostics and evidence.
    #[inline]
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::CargoBranchCoverage => "cargo-branch-coverage",
            Self::Rustc => "rustc",
            Self::RustcBranchCoverage => "rustc-branch-coverage",
            Self::CargoNextest => "cargo-nextest",
            Self::CargoLlvmCov => "cargo-llvm-cov",
            Self::CargoMutants => "cargo-mutants",
        }
    }

    /// The name the tool reports as the first token of `--version`.
    #[inline]
    const fn reported_name(self) -> &'static str {
        match self {
            Self::Cargo | Self::CargoBranchCoverage => "cargo",
            Self::Rustc | Self::RustcBranchCoverage => "rustc",
            Self::CargoNextest => "cargo-nextest",
            Self::CargoLlvmCov => "cargo-llvm-cov",
            Self::CargoMutants => "cargo-mutants",
        }
    }
}

impl fmt::Display for ToolName {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One pre-release token, such as the `nightly` of `1.100.0-nightly`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PreRelease(String);

impl PreRelease {
    /// Parses one pre-release token.
    ///
    /// # Errors
    ///
    /// Returns an error when the token is empty, longer than
    /// [`MAX_PRE_RELEASE_BYTES`], or holds a character outside the
    /// alphanumeric, dot, and dash grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.is_empty() {
            return Err(Error::Empty {
                domain: "pre-release",
            });
        }
        if text.len() > MAX_PRE_RELEASE_BYTES {
            return Err(Error::TooLong {
                domain: "pre-release",
                limit: MAX_PRE_RELEASE_BYTES,
                length: text.len(),
            });
        }
        if let Some(refused) = text.chars().find(|character| {
            !character.is_ascii_alphanumeric() && !matches!(*character, '.' | '-')
        }) {
            return Err(Error::Malformed {
                domain: "pre-release",
                detail: format!("character {refused:?} is not allowed in a pre-release"),
            });
        }
        Ok(Self(text.to_owned()))
    }

    /// The token text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PreRelease {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One tool version.
///
/// The three release numbers are decoded rather than retained as text,
/// so `1.02.0` and `1.2.0` cannot both exist as distinct values that
/// compare unequal while naming one release. Ordering is the derived
/// component order, which is release order for every version this
/// product pins.
#[expect(
    clippy::exhaustive_structs,
    reason = "a version is exactly its release numbers and pre-release: a new component must break every constructor"
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// The major release number.
    pub major: u16,
    /// The minor release number.
    pub minor: u16,
    /// The patch release number.
    pub patch: u16,
    /// The pre-release token, when the release carries one.
    pub pre_release: Option<PreRelease>,
}

impl Version {
    /// Parses the canonical `major.minor.patch[-pre]` rendering.
    ///
    /// # Errors
    ///
    /// Returns an error when the text does not carry exactly three
    /// release numbers, a number carries a redundant leading zero or
    /// exceeds a `u16`, or the pre-release is outside
    /// [`PreRelease`]'s grammar.
    #[inline]
    pub fn parse(text: &str) -> Result<Self, Error> {
        let (release, pre_release) = match text.split_once('-') {
            Some((head, tail)) => (head, Some(PreRelease::parse(tail)?)),
            None => (text, None),
        };
        let mut numbers = release.split('.');
        let (Some(major), Some(minor), Some(patch), None) = (
            numbers.next(),
            numbers.next(),
            numbers.next(),
            numbers.next(),
        ) else {
            return Err(Error::Malformed {
                domain: "version",
                detail: "a version carries exactly three dot-separated release numbers".to_owned(),
            });
        };
        Ok(Self {
            major: release_number(major)?,
            minor: release_number(minor)?,
            patch: release_number(patch)?,
            pre_release,
        })
    }
}

impl fmt::Display for Version {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            major,
            minor,
            patch,
            pre_release,
        } = self;
        write!(f, "{major}.{minor}.{patch}")?;
        pre_release
            .as_ref()
            .map_or(Ok(()), |token| write!(f, "-{token}"))
    }
}

/// The exact first-line identity reported by one tool probe.
///
/// Callers cannot assert a tool name, semantic version, and build
/// independently: the only constructor accepts the raw `--version`
/// output together with the logical tool that was probed. It checks
/// the reported name at that boundary and retains the remaining build
/// metadata so later policy can compare the whole identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProbe {
    /// The logical tool whose report was parsed.
    tool: ToolName,
    /// The parsed semantic version token.
    version: Version,
    /// The normalized remainder after the version token.
    build: Option<String>,
}

impl ToolProbe {
    /// Parses the first line of one tool's raw `--version` output.
    ///
    /// # Errors
    ///
    /// Returns an error when the line has no name and version, the
    /// reported name does not identify `tool`, the semantic version is
    /// malformed, or the optional build metadata exceeds
    /// [`MAX_TOOL_BUILD_BYTES`].
    #[inline]
    pub fn parse(tool: ToolName, output: &str) -> Result<Self, Error> {
        let line = output.lines().next().unwrap_or_default();
        let mut tokens = line.split_whitespace();
        let (Some(reported), Some(version)) = (tokens.next(), tokens.next()) else {
            return Err(Error::Malformed {
                domain: "tool version probe",
                detail: format!("{line:?} has no tool name and version"),
            });
        };
        if reported != tool.reported_name() {
            return Err(Error::Malformed {
                domain: "tool version probe",
                detail: format!(
                    "expected {} to report name {:?}, found {reported:?}",
                    tool,
                    tool.reported_name()
                ),
            });
        }
        let remainder: Vec<&str> = tokens.collect();
        let build = if remainder.is_empty() {
            None
        } else {
            let found = remainder.join(" ");
            if found.len() > MAX_TOOL_BUILD_BYTES {
                return Err(Error::TooLong {
                    domain: "tool build metadata",
                    limit: MAX_TOOL_BUILD_BYTES,
                    length: found.len(),
                });
            }
            Some(found)
        };
        Ok(Self {
            tool,
            version: Version::parse(version)?,
            build,
        })
    }

    /// The logical tool whose raw report was parsed.
    #[inline]
    #[must_use]
    pub const fn tool(&self) -> ToolName {
        self.tool
    }

    /// The canonical name validated against the raw report.
    #[inline]
    #[must_use]
    pub const fn reported_name(&self) -> &'static str {
        self.tool.reported_name()
    }

    /// The semantic version carried by the report.
    #[inline]
    #[must_use]
    pub const fn version(&self) -> &Version {
        &self.version
    }

    /// The normalized metadata following the version token, when any.
    #[inline]
    #[must_use]
    pub fn build(&self) -> Option<&str> {
        self.build.as_deref()
    }
}

/// One release number in its canonical spelling.
fn release_number(text: &str) -> Result<u16, Error> {
    if text.is_empty() {
        return Err(Error::Empty {
            domain: "release number",
        });
    }
    if text.len() > 1 && text.starts_with('0') {
        return Err(Error::Malformed {
            domain: "release number",
            detail: "a release number carries no redundant leading zero".to_owned(),
        });
    }
    text.parse().map_err(|_ignored| Error::Malformed {
        domain: "release number",
        detail: format!("{text:?} is not a release number below 65536"),
    })
}

/// The pinned versions of every external tool an invocation trusts
/// (IDEA Section 7).
///
/// The keyed carrier makes two versions of one tool unrepresentable,
/// and keying also fixes the canonical order the run digest reads.
/// The constructor additionally requires the compiler pin, because
/// every mode compiles the packages under test and an unpinned
/// compiler would leave the verdict resting on an unverified
/// interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolVersions(BTreeMap<ToolName, ToolIdentity>);

/// The evidence available for one tool version.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ToolIdentity {
    /// A semantic version declared without retaining its raw probe.
    Declared(Version),
    /// An exact identity constructed from a raw probe line.
    Probed(ToolProbe),
}

impl ToolVersions {
    /// Builds the pinned table.
    ///
    /// # Errors
    ///
    /// Returns an error when a tool is named twice or the compiler is
    /// not pinned.
    #[inline]
    pub fn new(pins: Vec<(ToolName, Version)>) -> Result<Self, Error> {
        let mut table: BTreeMap<ToolName, ToolIdentity> = BTreeMap::new();
        for (tool, version) in pins {
            if table
                .insert(tool, ToolIdentity::Declared(version))
                .is_some()
            {
                return Err(Error::DuplicateTool { tool });
            }
        }
        Self::finish(table)
    }

    /// Builds a pinned table exclusively from exact raw probes.
    ///
    /// # Errors
    ///
    /// Returns an error when two probes identify the same logical tool
    /// or the stable compiler probe is absent.
    #[inline]
    pub fn from_probes(probes: Vec<ToolProbe>) -> Result<Self, Error> {
        let mut table: BTreeMap<ToolName, ToolIdentity> = BTreeMap::new();
        for probe in probes {
            let tool = probe.tool();
            if table.insert(tool, ToolIdentity::Probed(probe)).is_some() {
                return Err(Error::DuplicateTool { tool });
            }
        }
        Self::finish(table)
    }

    /// Checks the invariants shared by both construction boundaries.
    fn finish(table: BTreeMap<ToolName, ToolIdentity>) -> Result<Self, Error> {
        if !table.contains_key(&ToolName::Rustc) {
            return Err(Error::MissingTool {
                tool: ToolName::Rustc,
            });
        }
        Ok(Self(table))
    }

    /// The pinned version of one tool.
    #[inline]
    #[must_use]
    pub fn version(&self, tool: ToolName) -> Option<&Version> {
        self.0.get(&tool).map(|identity| match identity {
            ToolIdentity::Declared(version) => version,
            ToolIdentity::Probed(probe) => probe.version(),
        })
    }

    /// The exact parsed probe for one tool, when its raw report was
    /// retained at construction.
    #[inline]
    #[must_use]
    pub fn exact(&self, tool: ToolName) -> Option<&ToolProbe> {
        match self.0.get(&tool) {
            Some(ToolIdentity::Probed(probe)) => Some(probe),
            Some(ToolIdentity::Declared(_)) | None => None,
        }
    }

    /// Every pin in canonical tool order.
    #[inline]
    pub fn pins(&self) -> impl Iterator<Item = (ToolName, &Version)> {
        self.0.iter().map(|(tool, identity)| {
            let version = match identity {
                ToolIdentity::Declared(version) => version,
                ToolIdentity::Probed(probe) => probe.version(),
            };
            (*tool, version)
        })
    }
}

/// The recorded repository state one invocation reads and verifies
/// (ARCHITECTURE Section 4.1).
///
/// The checkout tree is recorded for every dispatch, including an
/// explicit range, because it is the executed bytes and therefore the
/// input postflight must find unchanged (ARCHITECTURE Section 6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositorySnapshot {
    /// The canonical repository root.
    root: AbsolutePath,
    /// The recorded initial `HEAD` commit.
    head: ObjectId,
    /// The captured current-checkout tree.
    checkout: ObjectId,
    /// The Cargo workspace root, relative to the repository root.
    workspace_root: Subdirectory,
    /// The effective build configuration.
    build_configuration: BuildConfiguration,
    /// The ignored, external, and ambient Cargo execution identity.
    cargo_execution_inputs: CargoExecutionInputs,
    /// The invocation-owned output roots excluded from discovery.
    excluded_roots: BTreeSet<AbsolutePath>,
    /// The pinned external-tool versions.
    tool_versions: ToolVersions,
}

impl RepositorySnapshot {
    /// Records one repository state.
    ///
    /// # Errors
    ///
    /// Returns an error when an invocation-owned output root lies at
    /// or below the repository root: IDEA Section 5.1 requires child
    /// build and verification artifacts to land outside the
    /// repository, so a root inside it would let generated files enter
    /// source discovery.
    #[inline]
    #[expect(
        clippy::too_many_arguments,
        reason = "the repository snapshot is one closed product whose required inputs remain explicit"
    )]
    pub fn new(
        root: AbsolutePath,
        head: ObjectId,
        checkout: ObjectId,
        workspace_root: Subdirectory,
        build_configuration: BuildConfiguration,
        cargo_execution_inputs: CargoExecutionInputs,
        excluded_roots: BTreeSet<AbsolutePath>,
        tool_versions: ToolVersions,
    ) -> Result<Self, Error> {
        if let Some(inside) = excluded_roots.iter().find(|path| path.starts_with(&root)) {
            return Err(Error::OutputRootInsideRepository {
                root: inside.clone(),
            });
        }
        Ok(Self {
            root,
            head,
            checkout,
            workspace_root,
            build_configuration,
            cargo_execution_inputs,
            excluded_roots,
            tool_versions,
        })
    }

    /// The canonical repository root.
    #[inline]
    #[must_use]
    pub const fn root(&self) -> &AbsolutePath {
        &self.root
    }

    /// The recorded initial `HEAD` commit.
    #[inline]
    #[must_use]
    pub const fn head(&self) -> ObjectId {
        self.head
    }

    /// The captured current-checkout tree.
    #[inline]
    #[must_use]
    pub const fn checkout(&self) -> ObjectId {
        self.checkout
    }

    /// The Cargo workspace root, relative to the repository root.
    #[inline]
    #[must_use]
    pub const fn workspace_root(&self) -> &Subdirectory {
        &self.workspace_root
    }

    /// The effective build configuration.
    #[inline]
    #[must_use]
    pub const fn build_configuration(&self) -> &BuildConfiguration {
        &self.build_configuration
    }

    /// The ignored, external, and ambient Cargo execution identity.
    #[inline]
    #[must_use]
    pub const fn cargo_execution_inputs(&self) -> CargoExecutionInputs {
        self.cargo_execution_inputs
    }

    /// The invocation-owned output roots excluded from discovery, in
    /// canonical order.
    #[inline]
    pub fn excluded_roots(&self) -> impl Iterator<Item = &AbsolutePath> {
        self.excluded_roots.iter()
    }

    /// The pinned external-tool versions.
    #[inline]
    #[must_use]
    pub const fn tool_versions(&self) -> &ToolVersions {
        &self.tool_versions
    }
}

/// Stable Cargo execution-input identity for owner-local fixtures.
#[cfg(test)]
#[must_use]
pub(crate) fn fixture_cargo_execution_inputs() -> CargoExecutionInputs {
    CargoExecutionInputs::new(
        ConfigurationGraphFingerprint::new(Digest::of_bytes(b"fixture-configuration")),
        SourceLockFingerprint::new(Digest::of_bytes(b"fixture-lock")),
        InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"fixture-environment")),
    )
}

/// Repository-identity tests grouped by contract function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
mod tests {
    use core::fmt;

    mod configuration_graph_fingerprint {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::digest::Digest;
                    use crate::model::repository::ConfigurationGraphFingerprint;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_the_supplied_digest() {
                        let digest = Digest::of_bytes(b"configuration graph");
                        let fingerprint = ConfigurationGraphFingerprint::new(digest);
                        assert_eq!(fingerprint.to_string(), digest.to_string());
                    }

                    #[test]
                    fn propagates_a_refused_write() {
                        let fingerprint = ConfigurationGraphFingerprint::new(Digest::of_bytes(
                            b"configuration graph",
                        ));
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{fingerprint}"), Err(fmt::Error));
                    }
                }
            }
        }

        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::ConfigurationGraphFingerprint;

            #[test]
            fn retains_the_supplied_configuration_digest() {
                let digest = Digest::of_bytes(b"configuration graph");
                let fingerprint = ConfigurationGraphFingerprint::new(digest);

                assert_eq!(fingerprint.to_string(), digest.to_string());
            }
        }
    }

    mod source_lock_fingerprint {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::digest::Digest;
                    use crate::model::repository::SourceLockFingerprint;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_the_supplied_digest() {
                        let digest = Digest::of_bytes(b"source lock");
                        let fingerprint = SourceLockFingerprint::new(digest);
                        assert_eq!(fingerprint.to_string(), digest.to_string());
                    }

                    #[test]
                    fn propagates_a_refused_write() {
                        let fingerprint =
                            SourceLockFingerprint::new(Digest::of_bytes(b"source lock"));
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{fingerprint}"), Err(fmt::Error));
                    }
                }
            }
        }

        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::SourceLockFingerprint;

            #[test]
            fn retains_the_supplied_source_lock_digest() {
                let digest = Digest::of_bytes(b"source lock");
                let fingerprint = SourceLockFingerprint::new(digest);

                assert_eq!(fingerprint.to_string(), digest.to_string());
            }
        }
    }

    mod inherited_environment_fingerprint {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::digest::Digest;
                    use crate::model::repository::InheritedEnvironmentFingerprint;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_the_supplied_digest() {
                        let digest = Digest::of_bytes(b"inherited environment");
                        let fingerprint = InheritedEnvironmentFingerprint::new(digest);
                        assert_eq!(fingerprint.to_string(), digest.to_string());
                    }

                    #[test]
                    fn propagates_a_refused_write() {
                        let fingerprint = InheritedEnvironmentFingerprint::new(Digest::of_bytes(
                            b"inherited environment",
                        ));
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{fingerprint}"), Err(fmt::Error));
                    }
                }
            }
        }

        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::InheritedEnvironmentFingerprint;

            #[test]
            fn retains_the_supplied_environment_digest() {
                let digest = Digest::of_bytes(b"inherited environment");
                let fingerprint = InheritedEnvironmentFingerprint::new(digest);

                assert_eq!(fingerprint.to_string(), digest.to_string());
            }
        }
    }

    mod cargo_execution_inputs {
        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };

            #[test]
            fn preserves_each_distinct_input_identity() {
                let configuration =
                    ConfigurationGraphFingerprint::new(Digest::of_bytes(b"configuration"));
                let lock = SourceLockFingerprint::new(Digest::of_bytes(b"lock"));
                let environment =
                    InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"environment"));

                let inputs = CargoExecutionInputs::new(configuration, lock, environment);

                assert_eq!(inputs.configuration_graph(), configuration);
                assert_eq!(inputs.source_lock(), lock);
                assert_eq!(inputs.inherited_environment(), environment);
            }
        }

        mod configuration_graph {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };

            #[test]
            fn returns_the_configuration_identity() {
                let configuration =
                    ConfigurationGraphFingerprint::new(Digest::of_bytes(b"configuration"));
                let inputs = CargoExecutionInputs::new(
                    configuration,
                    SourceLockFingerprint::new(Digest::of_bytes(b"lock")),
                    InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"environment")),
                );

                assert_eq!(inputs.configuration_graph(), configuration);
            }
        }

        mod source_lock {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };

            #[test]
            fn returns_the_source_lock_identity() {
                let lock = SourceLockFingerprint::new(Digest::of_bytes(b"lock"));
                let inputs = CargoExecutionInputs::new(
                    ConfigurationGraphFingerprint::new(Digest::of_bytes(b"configuration")),
                    lock,
                    InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"environment")),
                );

                assert_eq!(inputs.source_lock(), lock);
            }
        }

        mod inherited_environment {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };

            #[test]
            fn returns_the_environment_identity() {
                let environment =
                    InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"environment"));
                let inputs = CargoExecutionInputs::new(
                    ConfigurationGraphFingerprint::new(Digest::of_bytes(b"configuration")),
                    SourceLockFingerprint::new(Digest::of_bytes(b"lock")),
                    environment,
                );

                assert_eq!(inputs.inherited_environment(), environment);
            }
        }
    }

    mod object_id {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::{RefusingWriter, SAMPLE_OID};
                    use crate::model::repository::ObjectId;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_a_canonical_digest() {
                        let id = ObjectId::parse(SAMPLE_OID).expect("a canonical ID must parse");
                        assert_eq!(id.to_string(), SAMPLE_OID);
                    }

                    #[test]
                    fn refuses_to_render_past_a_refused_write() {
                        let id = ObjectId::parse(SAMPLE_OID).expect("a canonical ID must parse");
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{id}"), Err(fmt::Error));
                    }
                }
            }
        }

        mod from_bytes {
            use crate::model::repository::{OBJECT_ID_BYTES, ObjectId};

            #[test]
            fn admits_the_all_zero_digest() {
                let digest = [0; OBJECT_ID_BYTES];

                let object = ObjectId::from_bytes(digest);

                assert_eq!(object.bytes(), &digest);
            }

            #[test]
            fn admits_the_all_one_digest() {
                let digest = [u8::MAX; OBJECT_ID_BYTES];

                let object = ObjectId::from_bytes(digest);

                assert_eq!(object.bytes(), &digest);
            }
        }

        mod bytes {
            use crate::model::repository::ObjectId;

            #[test]
            fn exposes_the_exact_decoded_sha1_bytes() {
                let object = ObjectId::parse("0123456789abcdef0123456789abcdef01234567")
                    .expect("the fixture object ID must parse");
                let expected = [
                    0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89,
                    0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67,
                ];

                assert_eq!(object.bytes(), &expected);
            }
        }

        /// The `ObjectId::parse` contract.
        mod parse {
            use super::super::SAMPLE_OID;
            use crate::model::repository::{Error, ObjectId};

            /// The refusal every wrong-length rendering carries.
            fn wrong_length() -> Error {
                Error::Malformed {
                    domain: "object ID",
                    detail: "expected 40 hexadecimal digits".to_owned(),
                }
            }

            #[test]
            fn accepts_forty_lowercase_hexadecimal_digits() {
                let parsed = ObjectId::parse(SAMPLE_OID).expect("a canonical ID must parse");
                assert_eq!(parsed.to_string(), SAMPLE_OID);
            }

            #[test]
            fn decodes_every_byte() {
                let parsed = ObjectId::parse(SAMPLE_OID).expect("a canonical ID must parse");
                assert_eq!(
                    *parsed.bytes(),
                    [
                        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67,
                        0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67
                    ]
                );
            }

            #[test]
            fn rejects_uppercase_so_rendering_inverts_parsing() {
                assert_eq!(
                    ObjectId::parse("0123456789ABCDEF0123456789abcdef01234567"),
                    Err(Error::Malformed {
                        domain: "object ID",
                        detail: "only lowercase hexadecimal digits are accepted".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_a_non_hexadecimal_digit() {
                assert_eq!(
                    ObjectId::parse("g123456789abcdef0123456789abcdef01234567"),
                    Err(Error::Malformed {
                        domain: "object ID",
                        detail: "only lowercase hexadecimal digits are accepted".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_one_digit_short_of_the_boundary() {
                let short: String = SAMPLE_OID.chars().take(39).collect();
                assert_eq!(ObjectId::parse(&short), Err(wrong_length()));
            }

            #[test]
            fn rejects_one_digit_past_the_boundary() {
                assert_eq!(
                    ObjectId::parse(&format!("{SAMPLE_OID}0")),
                    Err(wrong_length())
                );
            }

            #[test]
            fn rejects_a_sha256_length_identifier() {
                assert_eq!(
                    ObjectId::parse(&format!("{SAMPLE_OID}{SAMPLE_OID}")),
                    Err(wrong_length())
                );
            }

            #[test]
            fn rejects_an_empty_rendering() {
                assert_eq!(ObjectId::parse(""), Err(wrong_length()));
            }
        }
    }

    /// A valid object ID rendering used across the groups.
    const SAMPLE_OID: &str = "0123456789abcdef0123456789abcdef01234567";

    /// A sink that accepts a fixed number of writes and refuses every
    /// later one, so a rendering failure lands at a chosen write and
    /// the propagation of that failure becomes observable.
    struct RefusingWriter {
        /// The number of writes still accepted.
        accepted: usize,
    }

    #[expect(
        clippy::missing_trait_methods,
        reason = "the provided defaults for the remaining methods route through write_str"
    )]
    impl fmt::Write for RefusingWriter {
        fn write_str(&mut self, _text: &str) -> fmt::Result {
            match self.accepted.checked_sub(1) {
                Some(remaining) => {
                    self.accepted = remaining;
                    Ok(())
                }
                None => Err(fmt::Error),
            }
        }
    }

    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::repository::{AbsolutePath, Error, ToolName};
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_an_empty_value() {
                        assert_eq!(
                            Error::Empty {
                                domain: "path segment",
                            }
                            .to_string(),
                            "path segment must not be empty"
                        );
                    }

                    #[test]
                    fn renders_a_value_above_its_bound() {
                        assert_eq!(
                            Error::TooLong {
                                domain: "path",
                                limit: 4096,
                                length: 4097,
                            }
                            .to_string(),
                            "path is 4097 bytes, above the 4096-byte limit"
                        );
                    }

                    #[test]
                    fn renders_a_value_outside_its_grammar() {
                        assert_eq!(
                            Error::Malformed {
                                domain: "object ID",
                                detail: "only lowercase hexadecimal digits are accepted".to_owned(),
                            }
                            .to_string(),
                            "object ID is malformed: only lowercase hexadecimal digits are accepted"
                        );
                    }

                    #[test]
                    fn renders_an_output_root_inside_the_repository() {
                        let root = AbsolutePath::parse("/home/user/repo/target")
                            .expect("the fixture path must parse");
                        assert_eq!(
                            Error::OutputRootInsideRepository { root }.to_string(),
                            "invocation-owned output root /home/user/repo/target lies inside the repository"
                        );
                    }

                    #[test]
                    fn renders_a_repeated_tool() {
                        assert_eq!(
                            Error::DuplicateTool {
                                tool: ToolName::Rustc,
                            }
                            .to_string(),
                            "tool rustc is pinned more than once"
                        );
                    }

                    #[test]
                    fn renders_an_absent_tool() {
                        assert_eq!(
                            Error::MissingTool {
                                tool: ToolName::CargoNextest,
                            }
                            .to_string(),
                            "tool cargo-nextest is not pinned"
                        );
                    }

                    #[test]
                    fn propagates_a_refused_write() {
                        let mut sink = RefusingWriter { accepted: 0 };
                        let error = Error::Empty { domain: "path" };
                        assert_eq!(write!(sink, "{error}"), Err(fmt::Error));
                    }
                }
            }
        }
    }

    mod subdirectory {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::{RepositoryPath, Subdirectory};

                    #[test]
                    fn renders_the_root_as_the_current_directory() {
                        assert_eq!(Subdirectory::Root.to_string(), ".");
                    }

                    #[test]
                    fn renders_a_directory_below_the_root_as_its_path() {
                        let path = RepositoryPath::parse("crates/core")
                            .expect("the fixture path must parse");
                        assert_eq!(Subdirectory::Under(path).to_string(), "crates/core");
                    }
                }
            }
        }
    }

    mod profile {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::Profile;

                    #[test]
                    fn renders_the_test_profile_as_its_name() {
                        assert_eq!(Profile::Test.to_string(), "test");
                    }
                }
            }
        }

        mod name {
            use crate::model::repository::Profile;

            #[test]
            fn names_the_only_allowed_profile() {
                assert_eq!(Profile::Test.name(), "test");
            }
        }
    }

    mod feature_selection {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::FeatureSelection;

                    #[test]
                    fn renders_the_default_selection_as_its_name() {
                        assert_eq!(FeatureSelection::Default.to_string(), "default");
                    }
                }
            }
        }

        mod name {
            use crate::model::repository::FeatureSelection;

            #[test]
            fn names_the_only_allowed_feature_selection() {
                assert_eq!(FeatureSelection::Default.name(), "default");
            }
        }
    }

    mod tool_name {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::ToolName;

                    #[test]
                    fn renders_every_pinned_tool_as_its_name() {
                        assert_eq!(
                            [
                                ToolName::Cargo,
                                ToolName::CargoBranchCoverage,
                                ToolName::Rustc,
                                ToolName::RustcBranchCoverage,
                                ToolName::CargoNextest,
                                ToolName::CargoLlvmCov,
                                ToolName::CargoMutants,
                            ]
                            .map(|tool| tool.to_string()),
                            [
                                "cargo",
                                "cargo-branch-coverage",
                                "rustc",
                                "rustc-branch-coverage",
                                "cargo-nextest",
                                "cargo-llvm-cov",
                                "cargo-mutants",
                            ]
                        );
                    }
                }
            }
        }

        mod name {
            use crate::model::repository::ToolName;

            #[test]
            fn names_every_pinned_tool() {
                assert_eq!(
                    [
                        ToolName::Cargo,
                        ToolName::CargoBranchCoverage,
                        ToolName::Rustc,
                        ToolName::RustcBranchCoverage,
                        ToolName::CargoNextest,
                        ToolName::CargoLlvmCov,
                        ToolName::CargoMutants,
                    ]
                    .map(ToolName::name),
                    [
                        "cargo",
                        "cargo-branch-coverage",
                        "rustc",
                        "rustc-branch-coverage",
                        "cargo-nextest",
                        "cargo-llvm-cov",
                        "cargo-mutants",
                    ]
                );
            }
        }
    }

    mod pre_release {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::PreRelease;

                    #[test]
                    fn renders_back_to_the_parsed_text() {
                        let token =
                            PreRelease::parse("nightly").expect("the fixture token must parse");
                        assert_eq!(token.to_string(), "nightly");
                    }
                }
            }
        }

        /// The `PreRelease::parse` contract.
        mod parse {
            use crate::model::repository::{Error, MAX_PRE_RELEASE_BYTES, PreRelease};

            #[test]
            fn accepts_a_token_carrying_a_dot_and_a_dash() {
                let token = PreRelease::parse("rc.1-2").expect("a dotted token must parse");
                assert_eq!(token.text(), "rc.1-2");
            }

            #[test]
            fn accepts_the_longest_token() {
                let longest = "a".repeat(MAX_PRE_RELEASE_BYTES);
                let token = PreRelease::parse(&longest).expect("the longest token must parse");
                assert_eq!(token.text(), longest);
            }

            #[test]
            fn rejects_one_byte_past_the_longest_token() {
                let length = MAX_PRE_RELEASE_BYTES.wrapping_add(1);
                assert_eq!(
                    PreRelease::parse(&"a".repeat(length)),
                    Err(Error::TooLong {
                        domain: "pre-release",
                        limit: MAX_PRE_RELEASE_BYTES,
                        length,
                    })
                );
            }

            #[test]
            fn rejects_a_character_outside_the_grammar() {
                assert_eq!(
                    PreRelease::parse("night_ly"),
                    Err(Error::Malformed {
                        domain: "pre-release",
                        detail: "character '_' is not allowed in a pre-release".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_an_empty_token() {
                assert_eq!(
                    PreRelease::parse(""),
                    Err(Error::Empty {
                        domain: "pre-release",
                    })
                );
            }
        }

        mod text {
            use crate::model::repository::PreRelease;

            #[test]
            fn returns_the_exact_parsed_token() {
                let token =
                    PreRelease::parse("rc.1-2").expect("the fixture pre-release token must parse");

                assert_eq!(token.text(), "rc.1-2");
            }
        }
    }

    /// The `PathSegment::parse` contract.
    mod path_segment {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::PathSegment;

                    #[test]
                    fn renders_the_exact_parsed_component() {
                        let segment = PathSegment::parse("r\u{e9}sum\u{e9}.txt")
                            .expect("the fixture component must parse");
                        assert_eq!(segment.to_string(), "r\u{e9}sum\u{e9}.txt");
                    }
                }
            }
        }

        mod parse {
            use crate::model::repository::{Error, MAX_SEGMENT_BYTES, PathSegment};

            /// The refusal a character outside the grammar carries.
            fn refused(character: char) -> Error {
                Error::Malformed {
                    domain: "path segment",
                    detail: format!("character {character:?} is not allowed in a component"),
                }
            }

            #[test]
            fn accepts_an_ordinary_component() {
                let segment =
                    PathSegment::parse("lib.rs").expect("an ordinary component must parse");
                assert_eq!(segment.text(), "lib.rs");
            }

            #[test]
            fn accepts_a_leading_dot_that_is_not_a_traversal() {
                let segment = PathSegment::parse(".gitignore").expect("a dotfile must parse");
                assert_eq!(segment.text(), ".gitignore");
            }

            #[test]
            fn accepts_the_longest_component() {
                let longest = "a".repeat(MAX_SEGMENT_BYTES);
                let segment =
                    PathSegment::parse(&longest).expect("the longest component must parse");
                assert_eq!(segment.text(), longest);
            }

            #[test]
            fn rejects_one_byte_past_the_longest_component() {
                let length = MAX_SEGMENT_BYTES.wrapping_add(1);
                assert_eq!(
                    PathSegment::parse(&"a".repeat(length)),
                    Err(Error::TooLong {
                        domain: "path segment",
                        limit: MAX_SEGMENT_BYTES,
                        length,
                    })
                );
            }

            #[test]
            fn rejects_an_empty_component() {
                assert_eq!(
                    PathSegment::parse(""),
                    Err(Error::Empty {
                        domain: "path segment"
                    })
                );
            }

            #[test]
            fn rejects_the_current_directory_component() {
                assert_eq!(
                    PathSegment::parse("."),
                    Err(Error::Malformed {
                        domain: "path segment",
                        detail: "traversal components are not part of a canonical path".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_the_parent_directory_component() {
                assert_eq!(
                    PathSegment::parse(".."),
                    Err(Error::Malformed {
                        domain: "path segment",
                        detail: "traversal components are not part of a canonical path".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_an_embedded_separator() {
                assert_eq!(PathSegment::parse("src/lib.rs"), Err(refused('/')));
            }

            #[test]
            fn rejects_an_embedded_backslash() {
                assert_eq!(PathSegment::parse("src\\lib.rs"), Err(refused('\\')));
            }

            #[test]
            fn rejects_an_embedded_null_byte() {
                assert_eq!(PathSegment::parse("lib\u{0}.rs"), Err(refused('\u{0}')));
            }

            #[test]
            fn rejects_an_embedded_newline() {
                assert_eq!(PathSegment::parse("lib\n.rs"), Err(refused('\n')));
            }
        }

        mod text {
            use crate::model::repository::PathSegment;

            #[test]
            fn returns_the_exact_parsed_component() {
                let ordinary =
                    PathSegment::parse("lib.rs").expect("the fixture component must parse");
                let unicode = PathSegment::parse("r\u{e9}sum\u{e9}.txt")
                    .expect("the fixture component must parse");
                assert_eq!(ordinary.text(), "lib.rs");
                assert_eq!(unicode.text(), "r\u{e9}sum\u{e9}.txt");
            }
        }
    }

    /// Contracts owned by `RepositoryPath`.
    mod repository_path {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::repository::RepositoryPath;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn refuses_to_render_past_a_refused_head_write() {
                        let path = RepositoryPath::parse("src/lib.rs")
                            .expect("the fixture path must parse");
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                    }

                    #[test]
                    fn refuses_to_render_past_a_refused_tail_write() {
                        let path = RepositoryPath::parse("src/lib.rs")
                            .expect("the fixture path must parse");
                        let mut sink = RefusingWriter { accepted: 1 };
                        assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                    }

                    #[test]
                    fn renders_a_single_and_nested_path() {
                        let single = RepositoryPath::parse("Cargo.toml")
                            .expect("the fixture path must parse");
                        let nested = RepositoryPath::parse("src/model/repository.rs")
                            .expect("the fixture path must parse");
                        assert_eq!(single.to_string(), "Cargo.toml");
                        assert_eq!(nested.to_string(), "src/model/repository.rs");
                    }
                }
            }
        }

        /// The `RepositoryPath::parse` contract.
        mod parse {
            use crate::model::repository::{Error, MAX_PATH_BYTES, RepositoryPath};

            /// The refusal an empty component carries.
            fn empty_component() -> Error {
                Error::Empty {
                    domain: "path segment",
                }
            }

            #[test]
            fn accepts_a_nested_path_and_renders_it_back() {
                let path = RepositoryPath::parse("src/model/repository.rs")
                    .expect("a nested path must parse");
                assert_eq!(path.to_string(), "src/model/repository.rs");
            }

            #[test]
            fn accepts_a_single_component_path() {
                let path = RepositoryPath::parse("Cargo.toml").expect("a root file must parse");
                assert_eq!(path.to_string(), "Cargo.toml");
            }

            #[test]
            fn rejects_an_empty_path() {
                assert_eq!(RepositoryPath::parse(""), Err(empty_component()));
            }

            #[test]
            fn rejects_an_absolute_path() {
                assert_eq!(RepositoryPath::parse("/src/lib.rs"), Err(empty_component()));
            }

            #[test]
            fn rejects_a_trailing_separator() {
                assert_eq!(RepositoryPath::parse("src/"), Err(empty_component()));
            }

            #[test]
            fn rejects_a_doubled_separator() {
                assert_eq!(RepositoryPath::parse("src//lib.rs"), Err(empty_component()));
            }

            #[test]
            fn rejects_a_traversal_component() {
                assert_eq!(
                    RepositoryPath::parse("src/../lib.rs"),
                    Err(Error::Malformed {
                        domain: "path segment",
                        detail: "traversal components are not part of a canonical path".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_one_byte_past_the_longest_path() {
                let length = MAX_PATH_BYTES.wrapping_add(1);
                assert_eq!(
                    RepositoryPath::parse(&"a".repeat(length)),
                    Err(Error::TooLong {
                        domain: "path",
                        limit: MAX_PATH_BYTES,
                        length,
                    })
                );
            }
        }

        mod starts_with {
            use crate::model::repository::RepositoryPath;

            #[test]
            fn compares_whole_components_not_character_prefixes() {
                let path = RepositoryPath::parse("src/model/repository.rs")
                    .expect("the fixture path must parse");
                let directory =
                    RepositoryPath::parse("src/model").expect("the fixture prefix must parse");
                let partial =
                    RepositoryPath::parse("src/mod").expect("the fixture near-prefix must parse");
                assert!(path.starts_with(&directory));
                assert!(!path.starts_with(&partial));
            }
        }

        mod parent {
            use crate::model::repository::RepositoryPath;

            #[test]
            fn root_level_paths_have_no_parent() {
                let path =
                    RepositoryPath::parse("Cargo.toml").expect("the fixture path must parse");
                assert_eq!(path.parent(), None);
            }

            #[test]
            fn nested_paths_return_the_immediate_directory() {
                let path = RepositoryPath::parse("src/model/repository.rs")
                    .expect("the fixture path must parse");
                assert_eq!(
                    path.parent().map(|parent| parent.to_string()),
                    Some("src/model".to_owned())
                );
                assert_eq!(path.to_string(), "src/model/repository.rs");
            }
        }

        mod last_segment {
            use crate::model::repository::RepositoryPath;

            #[test]
            fn returns_the_head_for_a_single_component() {
                let path =
                    RepositoryPath::parse("Cargo.toml").expect("the fixture path must parse");
                assert_eq!(path.last_segment().text(), "Cargo.toml");
            }

            #[test]
            fn returns_the_final_component_of_a_nested_path() {
                let path = RepositoryPath::parse("src/model/repository.rs")
                    .expect("the fixture path must parse");
                assert_eq!(path.last_segment().text(), "repository.rs");
            }
        }

        mod segments {
            use crate::model::repository::{PathSegment, RepositoryPath};

            #[test]
            fn yields_every_component_in_order() {
                let path = RepositoryPath::parse("src/model/repository.rs")
                    .expect("the fixture path must parse");
                let segments: Vec<&str> = path.segments().map(PathSegment::text).collect();
                assert_eq!(segments, ["src", "model", "repository.rs"]);
            }
        }

        /// The `RepositoryPath::invocation_artifact` contract.
        mod invocation_artifact {
            use crate::model::digest::Digest;
            use crate::model::repository::{InvocationArtifactPath, RepositoryPath};

            #[test]
            fn renders_every_closed_invocation_artifact() {
                let digest = Digest::of_bytes(b"task");
                let cases = [
                    (
                        InvocationArtifactPath::InitialMutationListing,
                        "mutation/listings/initial.json".to_owned(),
                    ),
                    (
                        InvocationArtifactPath::GlobalMutationListing,
                        "mutation/listings/global.json".to_owned(),
                    ),
                    (
                        InvocationArtifactPath::TargetMutationListing(7),
                        "mutation/listings/target-7.json".to_owned(),
                    ),
                    (
                        InvocationArtifactPath::GlobalMutationProjection,
                        "mutation-projection-global.diff".to_owned(),
                    ),
                    (
                        InvocationArtifactPath::TargetMutationProjection(7),
                        "mutation-projection-target-7.diff".to_owned(),
                    ),
                    (
                        InvocationArtifactPath::MutationOutcome(digest),
                        format!("task-{digest}/output/mutants.out/outcomes.json"),
                    ),
                    (
                        InvocationArtifactPath::MutationDependencySeed(digest),
                        format!("task-{digest}/dependency-seed"),
                    ),
                ];

                for (artifact, expected) in cases {
                    assert_eq!(
                        RepositoryPath::invocation_artifact(artifact).to_string(),
                        expected
                    );
                }
            }
        }
    }

    /// The `RepositoryPath::starts_with` contract.
    mod repository_path_starts_with {
        use crate::model::repository::RepositoryPath;

        /// Parses a path the fixture requires to be valid.
        fn path(text: &str) -> RepositoryPath {
            RepositoryPath::parse(text).expect("the fixture path must parse")
        }

        #[test]
        fn a_path_starts_with_itself() {
            assert!(path("src/lib.rs").starts_with(&path("src/lib.rs")));
        }

        #[test]
        fn a_nested_path_starts_with_its_directory() {
            assert!(path("src/model/repository.rs").starts_with(&path("src/model")));
        }

        #[test]
        fn a_shared_character_prefix_is_not_a_component_prefix() {
            assert!(!path("srcs/lib.rs").starts_with(&path("src")));
        }

        #[test]
        fn a_longer_prefix_never_matches() {
            assert!(!path("src").starts_with(&path("src/lib.rs")));
        }
    }

    /// The `AbsolutePath` contracts.
    mod absolute_path {
        mod starts_with {
            use crate::model::repository::AbsolutePath;

            fn path(text: &str) -> AbsolutePath {
                AbsolutePath::parse(text).expect("the fixture path must parse")
            }

            #[test]
            fn compares_whole_components_below_the_root() {
                let absolute = path("/src/model/repository.rs");
                assert!(absolute.starts_with(&path("/src/model")));
                assert!(absolute.starts_with(&absolute));
                assert!(!absolute.starts_with(&path("/src/mod")));
                assert!(!path("/src").starts_with(&absolute));
            }
        }

        mod relative {
            use crate::model::repository::{AbsolutePath, RepositoryPath};

            #[test]
            fn reports_the_path_below_the_filesystem_root() {
                let absolute =
                    AbsolutePath::parse("/home/user/repo").expect("the fixture path must parse");
                assert_eq!(
                    *absolute.relative(),
                    RepositoryPath::parse("home/user/repo").expect("the fixture path must parse")
                );
            }
        }

        mod from_relative {
            use crate::model::repository::{AbsolutePath, RepositoryPath};

            #[test]
            fn roots_a_validated_relative_path() {
                let relative =
                    RepositoryPath::parse("home/user/repo").expect("the relative path must parse");

                let path = AbsolutePath::from_relative(relative);

                assert_eq!(path.to_string(), "/home/user/repo");
            }
        }

        mod parse {
            use crate::model::repository::{AbsolutePath, Error};

            fn not_absolute() -> Error {
                Error::Malformed {
                    domain: "absolute path",
                    detail: "an absolute path begins at the filesystem root".to_owned(),
                }
            }

            #[test]
            fn accepts_an_absolute_path_and_renders_it_back() {
                let path =
                    AbsolutePath::parse("/home/user/repo").expect("an absolute path must parse");
                assert_eq!(path.to_string(), "/home/user/repo");
            }

            #[test]
            fn rejects_a_relative_path() {
                assert_eq!(AbsolutePath::parse("home/user/repo"), Err(not_absolute()));
            }

            #[test]
            fn rejects_an_empty_path() {
                assert_eq!(AbsolutePath::parse(""), Err(not_absolute()));
            }

            #[test]
            fn rejects_the_filesystem_root_itself() {
                assert_eq!(
                    AbsolutePath::parse("/"),
                    Err(Error::Empty {
                        domain: "path segment"
                    })
                );
            }

            #[test]
            fn rejects_a_traversal_component() {
                assert_eq!(
                    AbsolutePath::parse("/home/../etc"),
                    Err(Error::Malformed {
                        domain: "path segment",
                        detail: "traversal components are not part of a canonical path".to_owned(),
                    })
                );
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::repository::AbsolutePath;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_a_root_prefixed_path() {
                        let path = AbsolutePath::parse("/home/user/repo")
                            .expect("the fixture path must parse");
                        assert_eq!(path.to_string(), "/home/user/repo");
                    }

                    #[test]
                    fn propagates_a_refused_write() {
                        let path = AbsolutePath::parse("/home/user/repo")
                            .expect("the fixture path must parse");
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                    }
                }
            }
        }

        /// The `AbsolutePath::join` contract.
        mod join {
            use crate::model::repository::{AbsolutePath, Error, MAX_PATH_BYTES, RepositoryPath};

            /// Builds one canonical path with sixteen full fixture components.
            fn relative(final_length: usize) -> RepositoryPath {
                let mut components = vec!["a".repeat(254); 16];
                components.push("a".repeat(final_length));
                RepositoryPath::parse(&components.join("/"))
                    .expect("the bounded fixture path must parse")
            }

            #[test]
            fn accepts_an_aggregate_path_at_the_exact_limit() {
                let root = AbsolutePath::parse("/a").expect("the root must parse");
                let relative = relative(14);

                let joined = root
                    .join(&relative)
                    .expect("the exact aggregate path limit must compose");

                assert_eq!(joined.relative().to_string().len(), MAX_PATH_BYTES);
            }

            #[test]
            fn rejects_an_aggregate_path_one_byte_past_the_limit() {
                let root = AbsolutePath::parse("/a").expect("the root must parse");
                let relative = relative(15);

                let result = root.join(&relative);

                assert_eq!(
                    result,
                    Err(Error::TooLong {
                        domain: "path",
                        limit: MAX_PATH_BYTES,
                        length: MAX_PATH_BYTES + 1,
                    })
                );
            }
        }
    }

    mod target_triple {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::TargetTriple;

                    #[test]
                    fn renders_back_to_the_parsed_text() {
                        let triple = TargetTriple::parse("aarch64-apple-darwin")
                            .expect("the fixture triple must parse");
                        assert_eq!(triple.to_string(), "aarch64-apple-darwin");
                    }
                }
            }
        }

        /// The `TargetTriple::parse` contract.
        mod parse {
            use crate::model::repository::{Error, MAX_TRIPLE_BYTES, TargetTriple};

            /// The refusal a malformed component layout carries.
            fn bad_components() -> Error {
                Error::Malformed {
                    domain: "target triple",
                    detail: "a triple has at least two non-empty dash-separated components"
                        .to_owned(),
                }
            }

            #[test]
            fn accepts_a_four_component_triple() {
                let triple = TargetTriple::parse("aarch64-unknown-linux-gnu")
                    .expect("a four-component triple must parse");
                assert_eq!(triple.text(), "aarch64-unknown-linux-gnu");
            }

            #[test]
            fn accepts_the_shortest_two_component_triple() {
                let triple =
                    TargetTriple::parse("wasm32-wasi").expect("a two-component triple parses");
                assert_eq!(triple.text(), "wasm32-wasi");
            }

            #[test]
            fn accepts_the_longest_triple() {
                let longest = format!("a-{}", "b".repeat(MAX_TRIPLE_BYTES.wrapping_sub(2)));
                let triple = TargetTriple::parse(&longest).expect("the longest triple must parse");
                assert_eq!(triple.text(), longest);
            }

            #[test]
            fn rejects_one_byte_past_the_longest_triple() {
                let length = MAX_TRIPLE_BYTES.wrapping_add(1);
                assert_eq!(
                    TargetTriple::parse(&format!("a-{}", "b".repeat(length.wrapping_sub(2)))),
                    Err(Error::TooLong {
                        domain: "target triple",
                        limit: MAX_TRIPLE_BYTES,
                        length,
                    })
                );
            }

            #[test]
            fn rejects_a_single_component() {
                assert_eq!(TargetTriple::parse("wasm32"), Err(bad_components()));
            }

            #[test]
            fn rejects_an_empty_component() {
                assert_eq!(TargetTriple::parse("x86_64--linux"), Err(bad_components()));
            }

            #[test]
            fn rejects_uppercase() {
                assert_eq!(
                    TargetTriple::parse("X86_64-apple-darwin"),
                    Err(Error::Malformed {
                        domain: "target triple",
                        detail: "character 'X' is not allowed in a triple".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_an_empty_triple() {
                assert_eq!(
                    TargetTriple::parse(""),
                    Err(Error::Empty {
                        domain: "target triple"
                    })
                );
            }
        }

        mod text {
            use crate::model::repository::TargetTriple;

            #[test]
            fn returns_the_exact_parsed_triple() {
                let triple = TargetTriple::parse("x86_64-unknown.linux-gnu")
                    .expect("the fixture triple must parse");
                assert_eq!(triple.text(), "x86_64-unknown.linux-gnu");
            }
        }
    }

    mod version {
        mod fmt {
            mod display {
                mod fmt {
                    use super::super::super::super::RefusingWriter;
                    use crate::model::repository::Version;
                    use core::fmt::{self, Write as _};

                    #[test]
                    fn renders_back_to_the_parsed_text() {
                        let text = "1.100.0-nightly";
                        let version =
                            Version::parse(text).expect("a pre-release version must parse");
                        assert_eq!(version.to_string(), text);
                    }

                    #[test]
                    fn refuses_to_render_past_a_refused_write() {
                        let version =
                            Version::parse("1.97.0").expect("the fixture version must parse");
                        let mut sink = RefusingWriter { accepted: 0 };
                        assert_eq!(write!(sink, "{version}"), Err(fmt::Error));
                    }
                }
            }
        }

        /// The `Version::parse` contract.
        mod parse {
            use crate::model::repository::{Error, PreRelease, Version};

            /// The refusal a wrong release-number count carries.
            fn wrong_count() -> Error {
                Error::Malformed {
                    domain: "version",
                    detail: "a version carries exactly three dot-separated release numbers"
                        .to_owned(),
                }
            }

            #[test]
            fn accepts_a_release_version() {
                assert_eq!(
                    Version::parse("1.97.0").expect("a release version must parse"),
                    Version {
                        major: 1,
                        minor: 97,
                        patch: 0,
                        pre_release: None,
                    }
                );
            }

            #[test]
            fn accepts_a_pre_release_version() {
                assert_eq!(
                    Version::parse("1.100.0-nightly").expect("a pre-release version must parse"),
                    Version {
                        major: 1,
                        minor: 100,
                        patch: 0,
                        pre_release: Some(
                            PreRelease::parse("nightly").expect("the token must parse")
                        ),
                    }
                );
            }

            #[test]
            fn accepts_a_lone_zero_component() {
                assert_eq!(
                    Version::parse("0.9.122").expect("a zero major version must parse"),
                    Version {
                        major: 0,
                        minor: 9,
                        patch: 122,
                        pre_release: None,
                    }
                );
            }

            #[test]
            fn rejects_two_release_numbers() {
                assert_eq!(Version::parse("1.97"), Err(wrong_count()));
            }

            #[test]
            fn rejects_four_release_numbers() {
                assert_eq!(Version::parse("1.97.0.1"), Err(wrong_count()));
            }

            #[test]
            fn rejects_a_redundant_leading_zero() {
                assert_eq!(
                    Version::parse("1.07.0"),
                    Err(Error::Malformed {
                        domain: "release number",
                        detail: "a release number carries no redundant leading zero".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_a_release_number_above_the_carrier() {
                assert_eq!(
                    Version::parse("1.65536.0"),
                    Err(Error::Malformed {
                        domain: "release number",
                        detail: "\"65536\" is not a release number below 65536".to_owned(),
                    })
                );
            }

            #[test]
            fn accepts_the_greatest_release_number() {
                assert_eq!(
                    Version::parse("1.65535.0").expect("the greatest number must parse"),
                    Version {
                        major: 1,
                        minor: 0xFFFF,
                        patch: 0,
                        pre_release: None,
                    }
                );
            }

            #[test]
            fn rejects_an_empty_pre_release() {
                assert_eq!(
                    Version::parse("1.97.0-"),
                    Err(Error::Empty {
                        domain: "pre-release"
                    })
                );
            }

            #[test]
            fn rejects_a_malformed_major_number() {
                assert_eq!(
                    Version::parse("01.97.0"),
                    Err(Error::Malformed {
                        domain: "release number",
                        detail: "a release number carries no redundant leading zero".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_a_malformed_patch_number() {
                assert_eq!(
                    Version::parse("1.97.00"),
                    Err(Error::Malformed {
                        domain: "release number",
                        detail: "a release number carries no redundant leading zero".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_an_empty_release_number() {
                assert_eq!(
                    Version::parse("1..0"),
                    Err(Error::Empty {
                        domain: "release number"
                    })
                );
            }
        }
    }

    mod tool_probe {
        /// The `ToolProbe::parse` contract.
        mod parse {
            use crate::model::repository::{Error, MAX_TOOL_BUILD_BYTES, ToolName, ToolProbe};

            #[test]
            fn accepts_the_nextest_reported_name() {
                let probe = ToolProbe::parse(ToolName::CargoNextest, "cargo-nextest 0.9.122")
                    .expect("the pinned test-runner report must parse");

                assert_eq!(probe.tool(), ToolName::CargoNextest);
            }

            #[test]
            fn accepts_the_mutation_driver_reported_name() {
                let probe = ToolProbe::parse(ToolName::CargoMutants, "cargo-mutants 25.3.1")
                    .expect("the pinned mutation-driver report must parse");

                assert_eq!(probe.tool(), ToolName::CargoMutants);
            }

            #[test]
            fn retains_the_exact_branch_nightly_identity() {
                let probe = ToolProbe::parse(
                    ToolName::RustcBranchCoverage,
                    "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
                )
                .expect("the pinned nightly report must parse");

                assert_eq!(probe.tool(), ToolName::RustcBranchCoverage);
                assert_eq!(probe.version().to_string(), "1.100.0-nightly");
                assert_eq!(probe.build(), Some("(2e2b193f8 2026-09-02)"));
            }

            #[test]
            fn retains_an_absent_build_as_a_distinct_state() {
                let probe = ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                    .expect("the pinned coverage-driver report must parse");

                assert_eq!(probe.version().to_string(), "0.8.7");
                assert_eq!(probe.build(), None);
            }

            #[test]
            fn retains_unexpected_build_metadata_for_policy_to_refuse() {
                let probe = ToolProbe::parse(
                    ToolName::CargoLlvmCov,
                    "cargo-llvm-cov 0.8.7 (unexpected build)",
                )
                .expect("a well-shaped report remains inspectable");

                assert_eq!(probe.build(), Some("(unexpected build)"));
            }

            #[test]
            fn rejects_a_different_reported_tool_name() {
                let error = ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov-fork 0.8.7")
                    .expect_err("a differently named executable must be refused");

                assert_eq!(
                    error,
                    Error::Malformed {
                        domain: "tool version probe",
                        detail: concat!(
                            "expected cargo-llvm-cov to report name ",
                            "\"cargo-llvm-cov\", found \"cargo-llvm-cov-fork\""
                        )
                        .to_owned(),
                    }
                );
            }

            #[test]
            fn rejects_a_line_without_a_version_token() {
                assert!(
                    ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov").is_err(),
                    "a name alone does not prove a version"
                );
            }

            #[test]
            fn rejects_an_empty_report() {
                assert_eq!(
                    ToolProbe::parse(ToolName::CargoLlvmCov, ""),
                    Err(Error::Malformed {
                        domain: "tool version probe",
                        detail: "\"\" has no tool name and version".to_owned(),
                    })
                );
            }

            #[test]
            fn rejects_build_metadata_above_the_bound() {
                let build = "x".repeat(MAX_TOOL_BUILD_BYTES + 1);
                let report = format!("cargo-llvm-cov 0.8.7 {build}");

                assert_eq!(
                    ToolProbe::parse(ToolName::CargoLlvmCov, &report),
                    Err(Error::TooLong {
                        domain: "tool build metadata",
                        limit: MAX_TOOL_BUILD_BYTES,
                        length: MAX_TOOL_BUILD_BYTES + 1,
                    })
                );
            }

            #[test]
            fn rejects_a_malformed_version() {
                assert!(
                    ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov not-a-version")
                        .is_err(),
                    "a tool report must carry a semantic version"
                );
            }
        }

        mod tool {
            use crate::model::repository::{ToolName, ToolProbe};

            #[test]
            fn returns_the_logical_tool_for_shared_reported_names() {
                let stable = ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1")
                    .expect("the stable compiler report must parse");
                let branch = ToolProbe::parse(ToolName::RustcBranchCoverage, "rustc 1.100.0")
                    .expect("the branch compiler report must parse");

                assert_eq!(stable.tool(), ToolName::Rustc);
                assert_eq!(branch.tool(), ToolName::RustcBranchCoverage);
            }
        }

        mod reported_name {
            use crate::model::repository::{ToolName, ToolProbe};

            #[test]
            fn returns_shared_compiler_name_for_distinct_logical_tools() {
                let stable = ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1")
                    .expect("the stable compiler report must parse");
                let branch = ToolProbe::parse(ToolName::RustcBranchCoverage, "rustc 1.100.0")
                    .expect("the branch compiler report must parse");

                assert_eq!(stable.reported_name(), "rustc");
                assert_eq!(branch.reported_name(), "rustc");
                assert_ne!(stable.tool(), branch.tool());
            }
        }

        mod version {
            use crate::model::repository::{ToolName, ToolProbe, Version};

            #[test]
            fn returns_the_parsed_pre_release_version() {
                let probe = ToolProbe::parse(
                    ToolName::RustcBranchCoverage,
                    "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
                )
                .expect("the nightly compiler report must parse");
                let expected =
                    Version::parse("1.100.0-nightly").expect("the fixture version must parse");

                assert_eq!(probe.version(), &expected);
            }
        }

        mod build {
            use crate::model::repository::{ToolName, ToolProbe};

            #[test]
            fn distinguishes_absent_from_normalized_build_metadata() {
                let without = ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                    .expect("a report without build metadata must parse");
                let with = ToolProbe::parse(
                    ToolName::CargoLlvmCov,
                    "cargo-llvm-cov 0.8.7 (custom   build)",
                )
                .expect("a report with build metadata must parse");

                assert_eq!(without.build(), None);
                assert_eq!(with.build(), Some("(custom build)"));
            }
        }
    }

    mod tool_versions {
        /// The `ToolVersions::new` contract.
        mod new {
            use crate::model::repository::{Error, ToolName, ToolVersions, Version};

            /// Parses a version the fixture requires to be valid.
            fn version(text: &str) -> Version {
                Version::parse(text).expect("the fixture version must parse")
            }

            #[test]
            fn accepts_the_compiler_pin_alone() {
                let pins = ToolVersions::new(vec![(ToolName::Rustc, version("1.97.0"))])
                    .expect("the compiler pin alone must build");
                assert_eq!(pins.version(ToolName::Rustc), Some(&version("1.97.0")));
            }

            #[test]
            fn reports_no_version_for_an_unpinned_tool() {
                let pins = ToolVersions::new(vec![(ToolName::Rustc, version("1.97.0"))])
                    .expect("the compiler pin alone must build");
                assert_eq!(pins.version(ToolName::CargoMutants), None);
            }

            #[test]
            fn orders_pins_canonically_regardless_of_input_order() {
                let ordered = ToolVersions::new(vec![
                    (ToolName::Rustc, version("1.97.0")),
                    (ToolName::CargoNextest, version("0.9.122")),
                ])
                .expect("both pins must build");
                let reversed = ToolVersions::new(vec![
                    (ToolName::CargoNextest, version("0.9.122")),
                    (ToolName::Rustc, version("1.97.0")),
                ])
                .expect("both pins must build");
                assert_eq!(
                    ordered.pins().collect::<Vec<(ToolName, &Version)>>(),
                    reversed.pins().collect::<Vec<(ToolName, &Version)>>()
                );
            }

            #[test]
            fn rejects_a_repeated_tool() {
                assert_eq!(
                    ToolVersions::new(vec![
                        (ToolName::Rustc, version("1.97.0")),
                        (ToolName::Rustc, version("1.98.1")),
                    ]),
                    Err(Error::DuplicateTool {
                        tool: ToolName::Rustc
                    })
                );
            }

            #[test]
            fn rejects_a_table_without_the_compiler() {
                assert_eq!(
                    ToolVersions::new(vec![(ToolName::CargoNextest, version("0.9.122"))]),
                    Err(Error::MissingTool {
                        tool: ToolName::Rustc
                    })
                );
            }

            #[test]
            fn rejects_an_empty_table() {
                assert_eq!(
                    ToolVersions::new(Vec::new()),
                    Err(Error::MissingTool {
                        tool: ToolName::Rustc
                    })
                );
            }
        }

        /// The `ToolVersions::from_probes` contract.
        mod from_probes {
            use crate::model::repository::{Error, ToolName, ToolProbe, ToolVersions, Version};

            /// Parses one exact report the fixture requires to be valid.
            fn probe(tool: ToolName, report: &str) -> ToolProbe {
                ToolProbe::parse(tool, report).expect("the fixture report must parse")
            }

            /// The exact stable compiler report required by every table.
            fn compiler() -> ToolProbe {
                probe(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
            }

            #[test]
            fn exposes_only_raw_line_probes_as_exact() {
                let exact = ToolVersions::from_probes(vec![compiler()])
                    .expect("the exact compiler table must build");
                let declared = ToolVersions::new(vec![(
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("the version must parse"),
                )])
                .expect("the declared compiler table must build");

                assert!(exact.exact(ToolName::Rustc).is_some());
                assert_eq!(
                    declared.version(ToolName::Rustc),
                    exact.version(ToolName::Rustc)
                );
                assert_eq!(
                    exact.pins().collect::<Vec<(ToolName, &Version)>>(),
                    vec![(
                        ToolName::Rustc,
                        exact
                            .version(ToolName::Rustc)
                            .expect("the exact table must contain rustc"),
                    )]
                );
                assert_eq!(declared.exact(ToolName::Rustc), None);
            }

            #[test]
            fn keeps_stable_and_branch_compilers_distinct() {
                let pins = ToolVersions::from_probes(vec![
                    compiler(),
                    probe(
                        ToolName::RustcBranchCoverage,
                        "rustc 1.100.0-nightly (2e2b193f8 2026-09-02)",
                    ),
                ])
                .expect("two logical rustc probes must coexist");

                assert!(pins.exact(ToolName::Rustc).is_some());
                assert!(pins.exact(ToolName::RustcBranchCoverage).is_some());
            }

            #[test]
            fn rejects_contradictory_probes_for_one_logical_tool() {
                assert_eq!(
                    ToolVersions::from_probes(vec![
                        compiler(),
                        probe(ToolName::Rustc, "rustc 1.98.1 (aaaaaaaaa 2026-08-01)"),
                    ]),
                    Err(Error::DuplicateTool {
                        tool: ToolName::Rustc
                    })
                );
            }

            #[test]
            fn rejects_an_exact_table_without_the_stable_compiler() {
                assert_eq!(
                    ToolVersions::from_probes(vec![probe(
                        ToolName::CargoLlvmCov,
                        "cargo-llvm-cov 0.8.7",
                    )]),
                    Err(Error::MissingTool {
                        tool: ToolName::Rustc
                    })
                );
            }
        }

        mod version {
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};

            #[test]
            fn distinguishes_declared_probed_and_unpinned_versions() {
                let stable = Version::parse("1.98.1").expect("the stable version must parse");
                let declared = ToolVersions::new(vec![(ToolName::Rustc, stable.clone())])
                    .expect("a declared compiler pin must build");
                let probe = ToolProbe::parse(ToolName::Rustc, "rustc 1.100.0-nightly")
                    .expect("the exact compiler report must parse");
                let exact = ToolVersions::from_probes(vec![probe])
                    .expect("an exact compiler pin must build");

                assert_eq!(declared.version(ToolName::Rustc), Some(&stable));
                assert_eq!(
                    exact.version(ToolName::Rustc).map(ToString::to_string),
                    Some("1.100.0-nightly".to_owned())
                );
                assert_eq!(declared.version(ToolName::CargoMutants), None);
                assert_eq!(exact.version(ToolName::CargoMutants), None);
            }
        }

        mod exact {
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};

            #[test]
            fn returns_only_the_retained_raw_probe() {
                let probe =
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1 (48a229cea 2026-09-01)")
                        .expect("the exact compiler report must parse");
                let exact = ToolVersions::from_probes(vec![probe.clone()])
                    .expect("an exact compiler pin must build");
                let declared = ToolVersions::new(vec![(
                    ToolName::Rustc,
                    Version::parse("1.98.1").expect("the declared version must parse"),
                )])
                .expect("a declared compiler pin must build");

                assert_eq!(exact.exact(ToolName::Rustc), Some(&probe));
                assert_eq!(declared.exact(ToolName::Rustc), None);
                assert_eq!(exact.exact(ToolName::CargoMutants), None);
            }
        }

        mod pins {
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};

            #[test]
            fn yields_declared_and_probed_pins_in_canonical_order() {
                let declared = ToolVersions::new(vec![
                    (
                        ToolName::CargoLlvmCov,
                        Version::parse("0.8.7").expect("the coverage version must parse"),
                    ),
                    (
                        ToolName::Rustc,
                        Version::parse("1.98.1").expect("the compiler version must parse"),
                    ),
                ])
                .expect("the declared pins must build");
                let probed = ToolVersions::from_probes(vec![
                    ToolProbe::parse(ToolName::CargoLlvmCov, "cargo-llvm-cov 0.8.7")
                        .expect("the coverage report must parse"),
                    ToolProbe::parse(ToolName::Rustc, "rustc 1.98.1")
                        .expect("the compiler report must parse"),
                ])
                .expect("the exact pins must build");
                let expected = vec![
                    (ToolName::Rustc, "1.98.1".to_owned()),
                    (ToolName::CargoLlvmCov, "0.8.7".to_owned()),
                ];

                assert_eq!(
                    declared
                        .pins()
                        .map(|(tool, version)| (tool, version.to_string()))
                        .collect::<Vec<_>>(),
                    expected
                );
                assert_eq!(
                    probed
                        .pins()
                        .map(|(tool, version)| (tool, version.to_string()))
                        .collect::<Vec<_>>(),
                    expected
                );
            }
        }
    }

    /// The `RepositorySnapshot::new` contract.
    #[expect(
        clippy::single_call_fn,
        reason = "each fixture helper names one snapshot component so the constructor call reads as its contract"
    )]
    mod repository_snapshot_new {
        use crate::model::repository::{
            AbsolutePath, BuildConfiguration, Error, FeatureSelection, ObjectId, Profile,
            RepositorySnapshot, Subdirectory, TargetTriple, ToolName, ToolVersions, Version,
            fixture_cargo_execution_inputs,
        };
        use std::collections::BTreeSet;

        /// Parses an absolute path the fixture requires to be valid.
        fn absolute(text: &str) -> AbsolutePath {
            AbsolutePath::parse(text).expect("the fixture path must parse")
        }

        /// The fixture object ID.
        fn object_id() -> ObjectId {
            ObjectId::parse("0123456789abcdef0123456789abcdef01234567")
                .expect("the fixture ID must parse")
        }

        /// The fixture build configuration.
        fn configuration() -> BuildConfiguration {
            BuildConfiguration {
                target: TargetTriple::parse("aarch64-apple-darwin")
                    .expect("the fixture triple must parse"),
                profile: Profile::Test,
                features: FeatureSelection::Default,
            }
        }

        /// The fixture tool pins.
        fn pins() -> ToolVersions {
            ToolVersions::new(vec![(
                ToolName::Rustc,
                Version::parse("1.97.0").expect("the fixture version must parse"),
            )])
            .expect("the fixture pins must build")
        }

        /// Records a snapshot with the given excluded output roots.
        fn snapshot(excluded: BTreeSet<AbsolutePath>) -> Result<RepositorySnapshot, Error> {
            RepositorySnapshot::new(
                absolute("/home/user/repo"),
                object_id(),
                object_id(),
                Subdirectory::Root,
                configuration(),
                fixture_cargo_execution_inputs(),
                excluded,
                pins(),
            )
        }

        #[test]
        fn accepts_an_output_root_outside_the_repository() {
            let recorded = snapshot(BTreeSet::from([absolute("/tmp/isolator/build")]))
                .expect("an outside output root must record");
            assert_eq!(
                recorded.excluded_roots().collect::<Vec<&AbsolutePath>>(),
                vec![&absolute("/tmp/isolator/build")]
            );
        }

        #[test]
        fn accepts_no_output_roots() {
            let recorded = snapshot(BTreeSet::new()).expect("an empty exclusion set must record");
            assert_eq!(recorded.excluded_roots().next(), None);
        }

        #[test]
        fn exposes_every_recorded_component() {
            let recorded = snapshot(BTreeSet::new()).expect("the fixture snapshot must record");

            assert_eq!(recorded.root().to_string(), "/home/user/repo");
            assert_eq!(recorded.head().to_string(), super::SAMPLE_OID);
            assert_eq!(recorded.checkout().to_string(), super::SAMPLE_OID);
            assert_eq!(recorded.workspace_root(), &Subdirectory::Root);
            assert_eq!(
                recorded.build_configuration().target.to_string(),
                "aarch64-apple-darwin"
            );
            assert_eq!(recorded.build_configuration().profile, Profile::Test);
            assert_eq!(
                recorded.build_configuration().features,
                FeatureSelection::Default
            );
            assert_eq!(
                recorded
                    .tool_versions()
                    .version(ToolName::Rustc)
                    .map(ToString::to_string)
                    .as_deref(),
                Some("1.97.0")
            );
        }

        #[test]
        fn accepts_a_sibling_that_only_shares_a_component_prefix() {
            let recorded = snapshot(BTreeSet::from([absolute("/home/user/repository")]))
                .expect("a sibling directory must record");
            assert_eq!(
                recorded.excluded_roots().collect::<Vec<&AbsolutePath>>(),
                vec![&absolute("/home/user/repository")]
            );
        }

        #[test]
        fn rejects_an_output_root_below_the_repository_root() {
            assert_eq!(
                snapshot(BTreeSet::from([absolute("/home/user/repo/target")])),
                Err(Error::OutputRootInsideRepository {
                    root: absolute("/home/user/repo/target")
                })
            );
        }

        #[test]
        fn rejects_an_output_root_equal_to_the_repository_root() {
            assert_eq!(
                snapshot(BTreeSet::from([absolute("/home/user/repo")])),
                Err(Error::OutputRootInsideRepository {
                    root: absolute("/home/user/repo")
                })
            );
        }
    }
}

/// Property tests for repository identity, grouped by contract
/// function.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "property tests fail by panicking; the harness reports the message"
)]
mod proptests {
    mod error {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::{AbsolutePath, Error, ToolName};
                    use proptest::prelude::*;

                    const DOMAINS: [&str; 3] = ["path segment", "object ID", "version"];
                    const TOOLS: [(ToolName, &str); 7] = [
                        (ToolName::Cargo, "cargo"),
                        (ToolName::CargoBranchCoverage, "cargo-branch-coverage"),
                        (ToolName::Rustc, "rustc"),
                        (ToolName::RustcBranchCoverage, "rustc-branch-coverage"),
                        (ToolName::CargoNextest, "cargo-nextest"),
                        (ToolName::CargoLlvmCov, "cargo-llvm-cov"),
                        (ToolName::CargoMutants, "cargo-mutants"),
                    ];

                    proptest! {
                        #[test]
                        fn renders_generated_empty_errors(
                            domain in prop::sample::select(&DOMAINS),
                        ) {
                            prop_assert_eq!(
                                Error::Empty { domain }.to_string(),
                                format!("{domain} must not be empty"),
                            );
                        }

                        #[test]
                        #[expect(
                            clippy::separated_literal_suffix,
                            reason = "generated length ranges require usize strategies"
                        )]
                        fn renders_generated_length_errors(
                            domain in prop::sample::select(&DOMAINS),
                            limit in 0_usize..4096,
                            extra in 1_usize..32,
                        ) {
                            let length = limit.checked_add(extra)
                                .expect("bounded generated lengths must fit");
                            prop_assert_eq!(
                                Error::TooLong { domain, limit, length }.to_string(),
                                format!("{domain} is {length} bytes, above the {limit}-byte limit"),
                            );
                        }

                        #[test]
                        fn renders_generated_malformed_errors(
                            domain in prop::sample::select(&DOMAINS),
                            detail in "[a-z ]{1,16}",
                        ) {
                            prop_assert_eq!(
                                Error::Malformed {
                                    domain,
                                    detail: detail.clone(),
                                }.to_string(),
                                format!("{domain} is malformed: {detail}"),
                            );
                        }

                        #[test]
                        fn renders_generated_output_root_errors(
                            first in "[a-z]{1,8}",
                            second in "[a-z]{1,8}",
                        ) {
                            let text = format!("/{first}/{second}");
                            let root = AbsolutePath::parse(&text)
                                .expect("generated components must form an absolute path");
                            prop_assert_eq!(
                                Error::OutputRootInsideRepository { root }.to_string(),
                                format!("invocation-owned output root {text} lies inside the repository"),
                            );
                        }

                        #[test]
                        fn renders_generated_duplicate_tool_errors(
                            (tool, expected) in prop::sample::select(&TOOLS),
                        ) {
                            prop_assert_eq!(
                                Error::DuplicateTool { tool }.to_string(),
                                format!("tool {expected} is pinned more than once"),
                            );
                        }

                        #[test]
                        fn renders_generated_missing_tool_errors(
                            (tool, expected) in prop::sample::select(&TOOLS),
                        ) {
                            prop_assert_eq!(
                                Error::MissingTool { tool }.to_string(),
                                format!("tool {expected} is not pinned"),
                            );
                        }
                    }
                }
            }
        }
    }

    mod subdirectory {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::{RepositoryPath, Subdirectory};
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_the_singleton_root(directory in Just(Subdirectory::Root)) {
                            prop_assert_eq!(directory.to_string(), ".");
                        }

                        #[test]
                        fn renders_generated_under_paths(
                            first in "[a-z]{1,8}",
                            second in "[a-z]{1,8}",
                        ) {
                            let text = format!("{first}/{second}");
                            let path = RepositoryPath::parse(&text)
                                .expect("generated components must form a path");
                            prop_assert_eq!(Subdirectory::Under(path).to_string(), text);
                        }
                    }
                }
            }
        }
    }

    mod profile {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::Profile;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_the_singleton_profile(profile in Just(Profile::Test)) {
                            prop_assert_eq!(profile.to_string(), "test");
                        }
                    }
                }
            }
        }

        mod name {
            use crate::model::repository::Profile;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_the_singleton_profile_name(profile in Just(Profile::Test)) {
                    prop_assert_eq!(profile.name(), "test");
                }
            }
        }
    }

    mod feature_selection {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::FeatureSelection;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_the_singleton_selection(
                            selection in Just(FeatureSelection::Default),
                        ) {
                            prop_assert_eq!(selection.to_string(), "default");
                        }
                    }
                }
            }
        }

        mod name {
            use crate::model::repository::FeatureSelection;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_the_singleton_selection_name(
                    selection in Just(FeatureSelection::Default),
                ) {
                    prop_assert_eq!(selection.name(), "default");
                }
            }
        }
    }

    mod pre_release {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::PreRelease;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_valid_tokens(text in "[A-Za-z0-9.-]{1,32}") {
                            let token = PreRelease::parse(&text)
                                .expect("generated token text must parse");
                            prop_assert_eq!(token.to_string(), text);
                        }
                    }
                }
            }
        }

        mod parse {
            use crate::model::repository::{Error, MAX_PRE_RELEASE_BYTES, PreRelease};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated tokens are valid")]
                fn preserves_generated_valid_tokens(
                    text in "[A-Za-z0-9.-]{1,32}",
                ) {
                    let token = PreRelease::parse(&text)
                        .expect("generated token text must parse");
                    prop_assert_eq!(token.text(), text);
                }

                #[test]
                fn rejects_generated_forbidden_characters_and_empty_tokens(
                    prefix in "[A-Za-z0-9.-]{0,16}",
                    suffix in "[A-Za-z0-9.-]{0,16}",
                    refused in prop_oneof![
                        Just('_'), Just('/'), Just('\0'), Just('\u{e9}')
                    ],
                ) {
                    let text = format!("{prefix}{refused}{suffix}");
                    prop_assert_eq!(
                        PreRelease::parse(&text),
                        Err(Error::Malformed {
                            domain: "pre-release",
                            detail: format!(
                                "character {refused:?} is not allowed in a pre-release"
                            ),
                        })
                    );
                    prop_assert_eq!(
                        PreRelease::parse(""),
                        Err(Error::Empty {
                            domain: "pre-release",
                        })
                    );
                }

                #[test]
                #[expect(
                    clippy::separated_literal_suffix,
                    reason = "the generated range needs a usize strategy"
                )]
                fn rejects_generated_overlong_tokens(
                    extra in 1_usize..=16,
                ) {
                    let length = MAX_PRE_RELEASE_BYTES.wrapping_add(extra);
                    prop_assert_eq!(
                        PreRelease::parse(&"a".repeat(length)),
                        Err(Error::TooLong {
                            domain: "pre-release",
                            limit: MAX_PRE_RELEASE_BYTES,
                            length,
                        })
                    );
                }
            }
        }

        mod text {
            use crate::model::repository::PreRelease;
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated tokens are valid")]
                fn preserves_generated_token_text(
                    text in "[A-Za-z0-9.-]{1,32}",
                ) {
                    let token = PreRelease::parse(&text)
                        .expect("generated token text must parse");

                    prop_assert_eq!(token.text(), text);
                }
            }
        }
    }

    mod tool_versions {
        mod new {
            use crate::model::repository::{Error, ToolName, ToolVersions, Version};
            use proptest::prelude::*;

            const OPTIONAL_TOOLS: [ToolName; 6] = [
                ToolName::Cargo,
                ToolName::CargoBranchCoverage,
                ToolName::RustcBranchCoverage,
                ToolName::CargoNextest,
                ToolName::CargoLlvmCov,
                ToolName::CargoMutants,
            ];
            const ALL_TOOLS: [ToolName; 7] = [
                ToolName::Cargo,
                ToolName::CargoBranchCoverage,
                ToolName::Rustc,
                ToolName::RustcBranchCoverage,
                ToolName::CargoNextest,
                ToolName::CargoLlvmCov,
                ToolName::CargoMutants,
            ];

            fn version(major: u16) -> Version {
                Version::parse(&format!("{major}.0.0"))
                    .expect("generated release numbers must form versions")
            }

            proptest! {
                #[test]
                fn preserves_generated_pins_in_canonical_order(
                    tool in prop::sample::select(&OPTIONAL_TOOLS),
                    compiler_major in any::<u16>(),
                    other_major in any::<u16>(),
                ) {
                    let compiler = version(compiler_major);
                    let other = version(other_major);
                    let ordered = ToolVersions::new(vec![
                        (ToolName::Rustc, compiler.clone()),
                        (tool, other.clone()),
                    ])
                    .expect("the generated distinct pins must build");
                    let reversed = ToolVersions::new(vec![
                        (tool, other),
                        (ToolName::Rustc, compiler),
                    ])
                    .expect("reversing distinct pins must build");

                    prop_assert_eq!(
                        ordered.pins().collect::<Vec<_>>(),
                        reversed.pins().collect::<Vec<_>>()
                    );
                    prop_assert!(ordered.version(ToolName::Rustc).is_some());
                    prop_assert!(ordered.version(tool).is_some());
                }

                #[test]
                fn rejects_generated_duplicate_tools(
                    tool in prop::sample::select(&ALL_TOOLS),
                    first_major in any::<u16>(),
                    second_major in any::<u16>(),
                ) {
                    prop_assert_eq!(
                        ToolVersions::new(vec![
                            (tool, version(first_major)),
                            (tool, version(second_major)),
                        ]),
                        Err(Error::DuplicateTool { tool })
                    );
                }

                #[test]
                fn rejects_generated_tables_without_rustc(
                    tool in prop::sample::select(&OPTIONAL_TOOLS),
                    major in any::<u16>(),
                ) {
                    prop_assert_eq!(
                        ToolVersions::new(vec![(tool, version(major))]),
                        Err(Error::MissingTool {
                            tool: ToolName::Rustc,
                        })
                    );
                }
            }
        }

        mod from_probes {
            use crate::model::repository::{Error, ToolName, ToolProbe, ToolVersions};
            use proptest::prelude::*;

            const OPTIONAL_TOOLS: [ToolName; 6] = [
                ToolName::Cargo,
                ToolName::CargoBranchCoverage,
                ToolName::RustcBranchCoverage,
                ToolName::CargoNextest,
                ToolName::CargoLlvmCov,
                ToolName::CargoMutants,
            ];
            const ALL_TOOLS: [ToolName; 7] = [
                ToolName::Cargo,
                ToolName::CargoBranchCoverage,
                ToolName::Rustc,
                ToolName::RustcBranchCoverage,
                ToolName::CargoNextest,
                ToolName::CargoLlvmCov,
                ToolName::CargoMutants,
            ];

            fn probe(tool: ToolName, major: u16) -> ToolProbe {
                let output = format!("{} {major}.0.0", tool.reported_name());
                ToolProbe::parse(tool, &output).expect("generated tool reports must parse")
            }

            proptest! {
                #[test]
                fn preserves_generated_exact_probes_in_canonical_order(
                    tool in prop::sample::select(&OPTIONAL_TOOLS),
                    compiler_major in any::<u16>(),
                    other_major in any::<u16>(),
                ) {
                    let compiler = probe(ToolName::Rustc, compiler_major);
                    let other = probe(tool, other_major);
                    let ordered = ToolVersions::from_probes(vec![
                        compiler.clone(),
                        other.clone(),
                    ])
                    .expect("the generated distinct probes must build");
                    let reversed = ToolVersions::from_probes(vec![other, compiler])
                        .expect("reversing distinct probes must build");

                    prop_assert_eq!(
                        ordered.pins().collect::<Vec<_>>(),
                        reversed.pins().collect::<Vec<_>>()
                    );
                    prop_assert!(ordered.exact(ToolName::Rustc).is_some());
                    prop_assert!(ordered.exact(tool).is_some());
                }

                #[test]
                fn rejects_generated_duplicate_probes(
                    tool in prop::sample::select(&ALL_TOOLS),
                    first_major in any::<u16>(),
                    second_major in any::<u16>(),
                ) {
                    prop_assert_eq!(
                        ToolVersions::from_probes(vec![
                            probe(tool, first_major),
                            probe(tool, second_major),
                        ]),
                        Err(Error::DuplicateTool { tool })
                    );
                }

                #[test]
                fn rejects_generated_probe_tables_without_rustc(
                    tool in prop::sample::select(&OPTIONAL_TOOLS),
                    major in any::<u16>(),
                ) {
                    prop_assert_eq!(
                        ToolVersions::from_probes(vec![probe(tool, major)]),
                        Err(Error::MissingTool {
                            tool: ToolName::Rustc,
                        })
                    );
                }
            }
        }

        mod version {
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated versions are valid")]
                fn returns_generated_declared_and_probed_versions(
                    declared_major in any::<u16>(),
                    probed_major in any::<u16>(),
                ) {
                    let declared_text = format!("{declared_major}.0.0");
                    let declared_version = Version::parse(&declared_text)
                        .expect("the generated declared version must parse");
                    let declared = ToolVersions::new(vec![
                        (ToolName::Rustc, declared_version),
                    ])
                    .expect("the declared compiler pin must build");

                    let probed_text = format!("{probed_major}.0.0");
                    let probe = ToolProbe::parse(
                        ToolName::Rustc,
                        &format!("rustc {probed_text}"),
                    )
                    .expect("the generated compiler report must parse");
                    let exact = ToolVersions::from_probes(vec![probe])
                        .expect("the exact compiler pin must build");

                    prop_assert_eq!(
                        declared.version(ToolName::Rustc).map(ToString::to_string),
                        Some(declared_text)
                    );
                    prop_assert_eq!(
                        exact.version(ToolName::Rustc).map(ToString::to_string),
                        Some(probed_text)
                    );
                    prop_assert_eq!(declared.version(ToolName::CargoMutants), None);
                    prop_assert_eq!(exact.version(ToolName::CargoMutants), None);
                }
            }
        }

        mod exact {
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated reports are valid")]
                fn retains_generated_exact_probes_only(
                    probed_major in any::<u16>(),
                    declared_major in any::<u16>(),
                    build in "[a-z]{1,8}",
                ) {
                    let output = format!("rustc {probed_major}.0.0 (build-{build})");
                    let probe = ToolProbe::parse(ToolName::Rustc, &output)
                        .expect("the generated exact report must parse");
                    let exact = ToolVersions::from_probes(vec![probe.clone()])
                        .expect("the exact compiler pin must build");
                    let declared_version = Version::parse(&format!("{declared_major}.0.0"))
                        .expect("the generated declared version must parse");
                    let declared = ToolVersions::new(vec![
                        (ToolName::Rustc, declared_version),
                    ])
                    .expect("the declared compiler pin must build");

                    prop_assert_eq!(exact.exact(ToolName::Rustc), Some(&probe));
                    prop_assert_eq!(declared.exact(ToolName::Rustc), None);
                    prop_assert_eq!(exact.exact(ToolName::CargoMutants), None);
                }
            }
        }

        mod pins {
            use crate::model::repository::{ToolName, ToolProbe, ToolVersions, Version};
            use proptest::prelude::*;

            const OPTIONAL_TOOLS: [ToolName; 6] = [
                ToolName::Cargo,
                ToolName::CargoBranchCoverage,
                ToolName::RustcBranchCoverage,
                ToolName::CargoNextest,
                ToolName::CargoLlvmCov,
                ToolName::CargoMutants,
            ];

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated pins are valid")]
                fn yields_generated_declared_and_probed_pins_in_order(
                    tool in prop::sample::select(&OPTIONAL_TOOLS),
                    compiler_major in any::<u16>(),
                    other_major in any::<u16>(),
                ) {
                    let compiler_text = format!("{compiler_major}.0.0");
                    let other_text = format!("{other_major}.0.0");
                    let declared = ToolVersions::new(vec![
                        (tool, Version::parse(&other_text)
                            .expect("the generated optional version must parse")),
                        (ToolName::Rustc, Version::parse(&compiler_text)
                            .expect("the generated compiler version must parse")),
                    ])
                    .expect("the generated declared pins must build");
                    let probed = ToolVersions::from_probes(vec![
                        ToolProbe::parse(
                            tool,
                            &format!("{} {other_text}", tool.reported_name()),
                        )
                        .expect("the generated optional report must parse"),
                        ToolProbe::parse(
                            ToolName::Rustc,
                            &format!("rustc {compiler_text}"),
                        )
                        .expect("the generated compiler report must parse"),
                    ])
                    .expect("the generated exact pins must build");
                    let mut expected = vec![
                        (ToolName::Rustc, compiler_text),
                        (tool, other_text),
                    ];
                    expected.sort_by_key(|(pin_tool, _)| *pin_tool);

                    prop_assert_eq!(
                        declared.pins()
                            .map(|(pin_tool, version)| (pin_tool, version.to_string()))
                            .collect::<Vec<_>>(),
                        expected.clone()
                    );
                    prop_assert_eq!(
                        probed.pins()
                            .map(|(pin_tool, version)| (pin_tool, version.to_string()))
                            .collect::<Vec<_>>(),
                        expected
                    );
                }
            }
        }
    }

    mod tool_probe {
        mod parse {
            use crate::model::repository::{Error, MAX_TOOL_BUILD_BYTES, ToolName, ToolProbe};
            use proptest::prelude::*;

            const MIN_VERSION_COMPONENT: u8 = 0;
            const MAX_VERSION_COMPONENT: u8 = 100;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated versions are valid")]
                fn accepts_generated_versions_without_build(
                    major in MIN_VERSION_COMPONENT..=MAX_VERSION_COMPONENT,
                    minor in MIN_VERSION_COMPONENT..=MAX_VERSION_COMPONENT,
                    patch in MIN_VERSION_COMPONENT..=MAX_VERSION_COMPONENT,
                ) {
                    let version = format!("{major}.{minor}.{patch}");
                    let output = format!("cargo-llvm-cov {version}");
                    let probe = ToolProbe::parse(ToolName::CargoLlvmCov, &output)
                        .expect("generated version reports must parse");

                    prop_assert_eq!(probe.tool(), ToolName::CargoLlvmCov);
                    prop_assert_eq!(probe.version().to_string(), version);
                    prop_assert_eq!(probe.build(), None);
                }

                #[test]
                #[expect(clippy::expect_used, reason = "generated build metadata is valid")]
                fn normalizes_generated_build_metadata(
                    build in "[a-z]{1,16}( +[a-z]{1,16}){0,2}",
                ) {
                    let output = format!("cargo-llvm-cov 0.8.7 {build}");
                    let probe = ToolProbe::parse(ToolName::CargoLlvmCov, &output)
                        .expect("generated build metadata must parse");
                    let normalized = build.split_whitespace().collect::<Vec<&str>>().join(" ");

                    prop_assert_eq!(probe.build(), Some(normalized.as_str()));
                }

                #[test]
                fn rejects_generated_missing_versions(
                    name in "[a-z]{1,8}",
                ) {
                    prop_assert_eq!(
                        ToolProbe::parse(ToolName::CargoLlvmCov, &name),
                        Err(Error::Malformed {
                            domain: "tool version probe",
                            detail: format!("{name:?} has no tool name and version"),
                        })
                    );
                    prop_assert_eq!(
                        ToolProbe::parse(ToolName::CargoLlvmCov, ""),
                        Err(Error::Malformed {
                            domain: "tool version probe",
                            detail: "\"\" has no tool name and version".to_owned(),
                        })
                    );
                }

                #[test]
                fn rejects_generated_wrong_names(
                    name in "[a-z]{1,8}",
                ) {
                    let output = format!("{name} 0.8.7");
                    prop_assert_eq!(
                        ToolProbe::parse(ToolName::CargoLlvmCov, &output),
                        Err(Error::Malformed {
                            domain: "tool version probe",
                            detail: format!(
                                "expected cargo-llvm-cov to report name \
                                 \"cargo-llvm-cov\", found {name:?}"
                            ),
                        })
                    );
                }

                #[test]
                fn rejects_generated_malformed_versions(
                    invalid in "[a-z]{1,8}",
                ) {
                    let output = format!("cargo-llvm-cov {invalid}");
                    prop_assert_eq!(
                        ToolProbe::parse(ToolName::CargoLlvmCov, &output),
                        Err(Error::Malformed {
                            domain: "version",
                            detail: "a version carries exactly three dot-separated release numbers"
                                .to_owned(),
                        })
                    );
                }

                #[test]
                #[expect(
                    clippy::separated_literal_suffix,
                    reason = "the generated range needs a usize strategy"
                )]
                fn rejects_generated_overlong_build_metadata(
                    extra in 1_usize..=16,
                ) {
                    let length = MAX_TOOL_BUILD_BYTES.wrapping_add(extra);
                    let output = format!("cargo-llvm-cov 0.8.7 {}", "x".repeat(length));
                    prop_assert_eq!(
                        ToolProbe::parse(ToolName::CargoLlvmCov, &output),
                        Err(Error::TooLong {
                            domain: "tool build metadata",
                            limit: MAX_TOOL_BUILD_BYTES,
                            length,
                        })
                    );
                }
            }
        }

        mod tool {
            use crate::model::repository::{ToolName, ToolProbe};
            use proptest::prelude::*;

            const TOOLS: [ToolName; 7] = [
                ToolName::Cargo,
                ToolName::CargoBranchCoverage,
                ToolName::Rustc,
                ToolName::RustcBranchCoverage,
                ToolName::CargoNextest,
                ToolName::CargoLlvmCov,
                ToolName::CargoMutants,
            ];

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated reports are valid")]
                fn returns_generated_logical_tool(
                    tool in prop::sample::select(&TOOLS),
                ) {
                    let output = format!("{} 1.2.3", tool.reported_name());
                    let probe = ToolProbe::parse(tool, &output)
                        .expect("the generated tool report must parse");

                    prop_assert_eq!(probe.tool(), tool);
                }
            }
        }

        mod reported_name {
            use crate::model::repository::{ToolName, ToolProbe};
            use proptest::prelude::*;

            const CASES: [(ToolName, &str); 7] = [
                (ToolName::Cargo, "cargo"),
                (ToolName::CargoBranchCoverage, "cargo"),
                (ToolName::Rustc, "rustc"),
                (ToolName::RustcBranchCoverage, "rustc"),
                (ToolName::CargoNextest, "cargo-nextest"),
                (ToolName::CargoLlvmCov, "cargo-llvm-cov"),
                (ToolName::CargoMutants, "cargo-mutants"),
            ];

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "selected reports are valid")]
                fn returns_the_selected_reported_name(
                    (tool, expected) in prop::sample::select(&CASES),
                ) {
                    let output = format!("{expected} 1.2.3");
                    let probe = ToolProbe::parse(tool, &output)
                        .expect("the selected tool report must parse");

                    prop_assert_eq!(probe.reported_name(), expected);
                }
            }
        }

        mod version {
            use crate::model::repository::{ToolName, ToolProbe};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated u16 versions are valid")]
                fn returns_generated_version_components(
                    major in any::<u16>(),
                    minor in any::<u16>(),
                    patch in any::<u16>(),
                ) {
                    let expected = format!("{major}.{minor}.{patch}");
                    let output = format!("cargo-llvm-cov {expected}");
                    let probe = ToolProbe::parse(ToolName::CargoLlvmCov, &output)
                        .expect("generated version reports must parse");

                    prop_assert_eq!(probe.version().to_string(), expected);
                }
            }
        }

        mod build {
            use crate::model::repository::{ToolName, ToolProbe};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated build reports are valid")]
                fn returns_generated_normalized_build_metadata(
                    build in "[a-z]{1,16}( +[a-z]{1,16}){0,3}",
                ) {
                    let output = format!("cargo-llvm-cov 0.8.7 {build}");
                    let probe = ToolProbe::parse(ToolName::CargoLlvmCov, &output)
                        .expect("generated build reports must parse");
                    let expected = build.split_whitespace().collect::<Vec<&str>>().join(" ");

                    prop_assert_eq!(probe.build(), Some(expected.as_str()));
                }

                #[test]
                #[expect(clippy::expect_used, reason = "generated versions are valid")]
                fn preserves_absent_build_metadata(
                    major in any::<u16>(),
                ) {
                    let output = format!("cargo-llvm-cov {major}.0.0");
                    let probe = ToolProbe::parse(ToolName::CargoLlvmCov, &output)
                        .expect("generated version reports must parse");

                    prop_assert_eq!(probe.build(), None);
                }
            }
        }
    }

    mod configuration_graph_fingerprint {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::digest::Digest;
                    use crate::model::repository::ConfigurationGraphFingerprint;
                    use core::fmt::{self, Write as _};
                    use proptest::prelude::*;

                    struct RefusingWriter;

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults route through the refusing write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _: &str) -> fmt::Result {
                            Err(fmt::Error)
                        }
                    }

                    proptest! {
                        #[test]
                        fn renders_generated_digests(bytes in any::<[u8; 16]>()) {
                            let digest = Digest::of_bytes(&bytes);
                            let fingerprint = ConfigurationGraphFingerprint::new(digest);
                            prop_assert_eq!(fingerprint.to_string(), digest.to_string());
                        }

                        #[test]
                        fn propagates_generated_writer_failures(bytes in any::<[u8; 16]>()) {
                            let fingerprint = ConfigurationGraphFingerprint::new(
                                Digest::of_bytes(&bytes),
                            );
                            let mut sink = RefusingWriter;
                            prop_assert_eq!(write!(sink, "{fingerprint}"), Err(fmt::Error));
                        }
                    }
                }
            }
        }

        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::ConfigurationGraphFingerprint;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_configuration_digests(
                    bytes in any::<[u8; 16]>(),
                ) {
                    let digest = Digest::of_bytes(&bytes);
                    let fingerprint = ConfigurationGraphFingerprint::new(digest);

                    prop_assert_eq!(fingerprint.to_string(), digest.to_string());
                }
            }
        }
    }

    mod source_lock_fingerprint {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::digest::Digest;
                    use crate::model::repository::SourceLockFingerprint;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_digests(bytes in any::<[u8; 16]>()) {
                            let digest = Digest::of_bytes(&bytes);
                            let fingerprint = SourceLockFingerprint::new(digest);
                            prop_assert_eq!(fingerprint.to_string(), digest.to_string());
                        }
                    }
                }
            }
        }

        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::SourceLockFingerprint;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_source_lock_digests(
                    bytes in any::<[u8; 16]>(),
                ) {
                    let digest = Digest::of_bytes(&bytes);
                    let fingerprint = SourceLockFingerprint::new(digest);

                    prop_assert_eq!(fingerprint.to_string(), digest.to_string());
                }
            }
        }
    }

    mod inherited_environment_fingerprint {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::digest::Digest;
                    use crate::model::repository::InheritedEnvironmentFingerprint;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_digests(bytes in any::<[u8; 16]>()) {
                            let digest = Digest::of_bytes(&bytes);
                            let fingerprint = InheritedEnvironmentFingerprint::new(digest);
                            prop_assert_eq!(fingerprint.to_string(), digest.to_string());
                        }
                    }
                }
            }
        }

        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::InheritedEnvironmentFingerprint;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn retains_generated_environment_digests(
                    bytes in any::<[u8; 16]>(),
                ) {
                    let digest = Digest::of_bytes(&bytes);
                    let fingerprint = InheritedEnvironmentFingerprint::new(digest);

                    prop_assert_eq!(fingerprint.to_string(), digest.to_string());
                }
            }
        }
    }

    mod cargo_execution_inputs {
        mod new {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_generated_independent_identities(
                    configuration_bytes in any::<[u8; 16]>(),
                    lock_bytes in any::<[u8; 16]>(),
                    environment_bytes in any::<[u8; 16]>(),
                ) {
                    let configuration = ConfigurationGraphFingerprint::new(
                        Digest::of_bytes(&configuration_bytes)
                    );
                    let lock = SourceLockFingerprint::new(Digest::of_bytes(&lock_bytes));
                    let environment = InheritedEnvironmentFingerprint::new(
                        Digest::of_bytes(&environment_bytes)
                    );

                    let inputs = CargoExecutionInputs::new(configuration, lock, environment);

                    prop_assert_eq!(inputs.configuration_graph(), configuration);
                    prop_assert_eq!(inputs.source_lock(), lock);
                    prop_assert_eq!(inputs.inherited_environment(), environment);
                }
            }
        }

        mod configuration_graph {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_configuration_identities(
                    bytes in any::<[u8; 16]>(),
                ) {
                    let configuration = ConfigurationGraphFingerprint::new(
                        Digest::of_bytes(&bytes)
                    );
                    let inputs = CargoExecutionInputs::new(
                        configuration,
                        SourceLockFingerprint::new(Digest::of_bytes(b"lock")),
                        InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"environment")),
                    );

                    prop_assert_eq!(inputs.configuration_graph(), configuration);
                }
            }
        }

        mod source_lock {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_source_lock_identities(
                    bytes in any::<[u8; 16]>(),
                ) {
                    let lock = SourceLockFingerprint::new(Digest::of_bytes(&bytes));
                    let inputs = CargoExecutionInputs::new(
                        ConfigurationGraphFingerprint::new(Digest::of_bytes(b"configuration")),
                        lock,
                        InheritedEnvironmentFingerprint::new(Digest::of_bytes(b"environment")),
                    );

                    prop_assert_eq!(inputs.source_lock(), lock);
                }
            }
        }

        mod inherited_environment {
            use crate::model::digest::Digest;
            use crate::model::repository::{
                CargoExecutionInputs, ConfigurationGraphFingerprint,
                InheritedEnvironmentFingerprint, SourceLockFingerprint,
            };
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_generated_environment_identities(
                    bytes in any::<[u8; 16]>(),
                ) {
                    let environment = InheritedEnvironmentFingerprint::new(
                        Digest::of_bytes(&bytes)
                    );
                    let inputs = CargoExecutionInputs::new(
                        ConfigurationGraphFingerprint::new(Digest::of_bytes(b"configuration")),
                        SourceLockFingerprint::new(Digest::of_bytes(b"lock")),
                        environment,
                    );

                    prop_assert_eq!(inputs.inherited_environment(), environment);
                }
            }
        }
    }

    mod tool_name {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::ToolName;
                    use proptest::prelude::*;

                    const CASES: [(ToolName, &str); 7] = [
                        (ToolName::Cargo, "cargo"),
                        (ToolName::CargoBranchCoverage, "cargo-branch-coverage"),
                        (ToolName::Rustc, "rustc"),
                        (ToolName::RustcBranchCoverage, "rustc-branch-coverage"),
                        (ToolName::CargoNextest, "cargo-nextest"),
                        (ToolName::CargoLlvmCov, "cargo-llvm-cov"),
                        (ToolName::CargoMutants, "cargo-mutants"),
                    ];

                    proptest! {
                        #[test]
                        fn renders_selected_tool_exactly(
                            (tool, expected) in prop::sample::select(&CASES),
                        ) {
                            prop_assert_eq!(tool.to_string(), expected);
                        }
                    }
                }
            }
        }

        mod name {
            use crate::model::repository::ToolName;
            use proptest::prelude::*;

            const CASES: [(ToolName, &str); 7] = [
                (ToolName::Cargo, "cargo"),
                (ToolName::CargoBranchCoverage, "cargo-branch-coverage"),
                (ToolName::Rustc, "rustc"),
                (ToolName::RustcBranchCoverage, "rustc-branch-coverage"),
                (ToolName::CargoNextest, "cargo-nextest"),
                (ToolName::CargoLlvmCov, "cargo-llvm-cov"),
                (ToolName::CargoMutants, "cargo-mutants"),
            ];

            proptest! {
                #[test]
                fn names_selected_tools_exactly(
                    (tool, expected) in prop::sample::select(&CASES),
                ) {
                    prop_assert_eq!(tool.name(), expected);
                }

                #[test]
                fn distinct_tools_have_distinct_names(
                    (first, _) in prop::sample::select(&CASES),
                    (second, _) in prop::sample::select(&CASES),
                ) {
                    if first != second {
                        prop_assert_ne!(first.name(), second.name());
                    }
                }
            }
        }
    }

    mod target_triple {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::TargetTriple;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_valid_triples(
                            first in "[a-z0-9_.]{1,12}",
                            second in "[a-z0-9_.]{1,12}",
                            third in "[a-z0-9_.]{1,12}",
                        ) {
                            let text = format!("{first}-{second}-{third}");
                            let triple = TargetTriple::parse(&text)
                                .expect("generated triple must parse");
                            prop_assert_eq!(triple.to_string(), text);
                        }
                    }
                }
            }
        }

        mod parse {
            use crate::model::repository::{Error, MAX_TRIPLE_BYTES, TargetTriple};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated triples are valid")]
                fn accepts_generated_components(
                    first in "[a-z0-9_.]{1,12}",
                    second in "[a-z0-9_.]{1,12}",
                    third in "[a-z0-9_.]{1,12}",
                ) {
                    let text = format!("{first}-{second}-{third}");
                    let triple = TargetTriple::parse(&text)
                        .expect("generated components must form a triple");
                    prop_assert_eq!(triple.text(), text);
                }

                #[test]
                fn rejects_generated_invalid_characters(
                    first in "[a-z]{1,8}",
                    second in "[a-z]{1,8}",
                    refused in prop_oneof![Just('A'), Just('/'), Just(' '), Just('\u{e9}')],
                ) {
                    let text = format!("{first}{refused}-{second}");
                    prop_assert_eq!(
                        TargetTriple::parse(&text),
                        Err(Error::Malformed {
                            domain: "target triple",
                            detail: format!(
                                "character {refused:?} is not allowed in a triple"
                            ),
                        })
                    );
                }

                #[test]
                fn rejects_generated_invalid_layouts(
                    component in "[a-z]{1,8}",
                ) {
                    let error = Error::Malformed {
                        domain: "target triple",
                        detail: "a triple has at least two non-empty dash-separated components"
                            .to_owned(),
                    };
                    prop_assert_eq!(TargetTriple::parse(&component), Err(error.clone()));
                    prop_assert_eq!(
                        TargetTriple::parse(&format!("{component}--{component}")),
                        Err(error)
                    );
                    prop_assert_eq!(
                        TargetTriple::parse(""),
                        Err(Error::Empty {
                            domain: "target triple",
                        })
                    );
                }

                #[test]
                #[expect(
                    clippy::separated_literal_suffix,
                    reason = "the generated range needs a usize strategy"
                )]
                fn rejects_generated_overlong_triples(
                    extra in 1_usize..=16,
                ) {
                    let length = MAX_TRIPLE_BYTES.wrapping_add(extra);
                    let text = format!("a-{}", "b".repeat(length.wrapping_sub(2)));
                    prop_assert_eq!(
                        TargetTriple::parse(&text),
                        Err(Error::TooLong {
                            domain: "target triple",
                            limit: MAX_TRIPLE_BYTES,
                            length,
                        })
                    );
                }
            }
        }

        mod text {
            use crate::model::repository::TargetTriple;
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated triples are valid")]
                fn preserves_generated_triple_text(
                    first in "[a-z0-9_.]{1,12}",
                    second in "[a-z0-9_.]{1,12}",
                ) {
                    let text = format!("{first}-{second}");
                    let triple = TargetTriple::parse(&text)
                        .expect("generated components must form a triple");
                    prop_assert_eq!(triple.text(), text);
                }
            }
        }
    }

    mod object_id {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::{OBJECT_ID_BYTES, ObjectId};
                    use core::fmt::{self, Write as _};
                    use proptest::prelude::*;

                    struct RefusingWriter;

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults route through the refusing write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _: &str) -> fmt::Result {
                            Err(fmt::Error)
                        }
                    }

                    proptest! {
                        #[test]
                        fn renders_generated_digest_bytes(
                            digest in any::<[u8; OBJECT_ID_BYTES]>(),
                        ) {
                            let id = ObjectId::from_bytes(digest);
                            let mut expected = String::new();
                            for byte in digest {
                                write!(expected, "{byte:02x}")
                                    .expect("writing to a string must succeed");
                            }
                            prop_assert_eq!(id.to_string(), expected);
                        }

                        #[test]
                        fn propagates_generated_writer_failures(
                            digest in any::<[u8; OBJECT_ID_BYTES]>(),
                        ) {
                            let id = ObjectId::from_bytes(digest);
                            let mut sink = RefusingWriter;
                            prop_assert_eq!(write!(sink, "{id}"), Err(fmt::Error));
                        }
                    }
                }
            }
        }

        mod from_bytes {
            use crate::model::repository::{OBJECT_ID_BYTES, ObjectId};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn preserves_every_generated_digest(
                    digest in any::<[u8; OBJECT_ID_BYTES]>(),
                ) {
                    let object = ObjectId::from_bytes(digest);

                    prop_assert_eq!(object.bytes(), &digest);
                }
            }
        }

        mod bytes {
            use crate::model::repository::{OBJECT_ID_BYTES, ObjectId};
            use core::fmt::Write as _;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_every_generated_digest_byte(
                    digest in any::<[u8; OBJECT_ID_BYTES]>(),
                ) {
                    let mut rendered = String::new();
                    for byte in digest {
                        write!(rendered, "{byte:02x}")
                            .expect("writing to a string must succeed");
                    }
                    let object = ObjectId::parse(&rendered)
                        .expect("generated SHA-1 bytes must render as a valid object ID");
                    prop_assert_eq!(object.bytes(), &digest);
                }
            }
        }

        /// The `ObjectId::parse` contract.
        mod parse {
            use crate::model::repository::{Error, OBJECT_ID_BYTES, ObjectId};
            use core::fmt::Write as _;
            use proptest::array::uniform20;
            use proptest::num::u8;
            use proptest::prelude::{Just, prop_assert_eq, prop_oneof, proptest};
            use proptest::string::string_regex;

            const DIGITS: usize = 40;

            fn wrong_length() -> Error {
                Error::Malformed {
                    domain: "object ID",
                    detail: "expected 40 hexadecimal digits".to_owned(),
                }
            }

            proptest! {
                #[test]
                fn rendering_inverts_parsing(
                    text in string_regex("[0-9a-f]{40}").expect("the pattern must compile")
                ) {
                    let parsed = ObjectId::parse(&text).expect("a canonical ID must parse");
                    prop_assert_eq!(parsed.to_string(), text);
                }

                #[test]
                fn parsing_inverts_rendering(digest in uniform20(u8::ANY)) {
                    let mut rendered = String::with_capacity(OBJECT_ID_BYTES);
                    for byte in &digest {
                        write!(&mut rendered, "{byte:02x}")
                            .expect("writing to a string cannot fail");
                    }
                    let parsed = ObjectId::parse(&rendered).expect("a rendered ID must parse");
                    prop_assert_eq!(*parsed.bytes(), digest);
                }

                #[test]
                fn rejects_an_invalid_digit_at_any_generated_position(
                    text in string_regex("[0-9a-f]{40}").expect("the pattern must compile"),
                    position in 0..DIGITS,
                    invalid in prop_oneof![Just('g'), Just('A'), Just('/')],
                ) {
                    let mut characters = text.chars().collect::<Vec<_>>();
                    *characters.get_mut(position).expect("the generated position must exist") = invalid;
                    let malformed = characters.into_iter().collect::<String>();

                    prop_assert_eq!(
                        ObjectId::parse(&malformed),
                        Err(Error::Malformed {
                            domain: "object ID",
                            detail: "only lowercase hexadecimal digits are accepted".to_owned(),
                        }),
                    );
                }

                #[test]
                fn rejects_generated_wrong_lengths(
                    short in "[0-9a-f]{0,39}",
                    long in "[0-9a-f]{41,80}",
                ) {
                    prop_assert_eq!(ObjectId::parse(&short), Err(wrong_length()));
                    prop_assert_eq!(ObjectId::parse(&long), Err(wrong_length()));
                }
            }
        }
    }

    mod path_segment {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::PathSegment;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_valid_components(
                            text in "[a-z][a-z0-9._-]{0,31}",
                        ) {
                            let segment = PathSegment::parse(&text)
                                .expect("generated component must parse");
                            prop_assert_eq!(segment.to_string(), text);
                        }
                    }
                }
            }
        }

        mod parse {
            use crate::model::repository::{Error, MAX_SEGMENT_BYTES, PathSegment};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated components are valid")]
                fn accepts_generated_valid_components(
                    text in "[a-z][a-z0-9._-]{0,31}",
                ) {
                    let segment = PathSegment::parse(&text)
                        .expect("generated text must be a valid component");
                    prop_assert_eq!(segment.text(), text);
                }

                #[test]
                fn rejects_empty_and_traversal_components(
                    text in prop_oneof![Just(""), Just("."), Just("..")],
                ) {
                    let expected = if text.is_empty() {
                        Error::Empty {
                            domain: "path segment",
                        }
                    } else {
                        Error::Malformed {
                            domain: "path segment",
                            detail: "traversal components are not part of a canonical path"
                                .to_owned(),
                        }
                    };
                    prop_assert_eq!(PathSegment::parse(text), Err(expected));
                }

                #[test]
                fn rejects_generated_forbidden_characters(
                    prefix in "[a-z]{0,16}",
                    suffix in "[a-z]{0,16}",
                    forbidden in prop_oneof![Just('/'), Just('\\'), Just('\0'), Just('\n')],
                ) {
                    let text = format!("{prefix}{forbidden}{suffix}");
                    prop_assert_eq!(
                        PathSegment::parse(&text),
                        Err(Error::Malformed {
                            domain: "path segment",
                            detail: format!(
                                "character {forbidden:?} is not allowed in a component"
                            ),
                        })
                    );
                }

                #[test]
                #[expect(
                    clippy::separated_literal_suffix,
                    reason = "the generated range needs a usize strategy"
                )]
                fn rejects_generated_overlong_components(
                    extra in 1_usize..=32,
                ) {
                    let length = MAX_SEGMENT_BYTES.wrapping_add(extra);
                    let text = "a".repeat(length);
                    prop_assert_eq!(
                        PathSegment::parse(&text),
                        Err(Error::TooLong {
                            domain: "path segment",
                            limit: MAX_SEGMENT_BYTES,
                            length,
                        })
                    );
                }
            }
        }

        mod text {
            use crate::model::repository::PathSegment;
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated components are valid")]
                fn preserves_generated_valid_component_text(
                    text in "[a-z][a-z0-9._-]{0,31}",
                ) {
                    let segment = PathSegment::parse(&text)
                        .expect("generated text must be a valid component");
                    prop_assert_eq!(segment.text(), text);
                }
            }
        }
    }

    /// The `AbsolutePath` contracts.
    mod absolute_path {
        mod starts_with {
            use crate::model::repository::AbsolutePath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_generated_component_prefixes_only(
                    first in "[a-z]{1,8}",
                    second in "[a-z]{1,8}",
                    third in "[a-z]{1,8}",
                ) {
                    let path = AbsolutePath::parse(&format!("/{first}/{second}/{third}"))
                        .expect("generated components must form an absolute path");
                    let prefix = AbsolutePath::parse(&format!("/{first}/{second}"))
                        .expect("generated components must form a prefix");
                    let near_prefix = AbsolutePath::parse(&format!("/{first}/{second}x"))
                        .expect("generated components must form a near-prefix");
                    let longer = AbsolutePath::parse(&format!("/{first}/{second}/{third}/extra"))
                        .expect("generated components must form a longer path");

                    prop_assert!(path.starts_with(&prefix));
                    prop_assert!(path.starts_with(&path));
                    prop_assert!(!path.starts_with(&near_prefix));
                    prop_assert!(!path.starts_with(&longer));
                }
            }
        }

        mod relative {
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn returns_the_validated_relative_path(
                    relative in "[a-z]{1,8}(/[a-z]{1,8}){0,3}",
                ) {
                    let expected = RepositoryPath::parse(&relative)
                        .expect("generated components must form a relative path");
                    let absolute = AbsolutePath::parse(&format!("/{relative}"))
                        .expect("generated components must form an absolute path");

                    prop_assert_eq!(absolute.relative(), &expected);
                }
            }
        }

        mod from_relative {
            use crate::model::repository::{AbsolutePath, RepositoryPath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn roots_every_generated_relative_path(
                    relative in "[a-z]{1,8}(/[a-z]{1,8}){0,3}",
                ) {
                    let path = RepositoryPath::parse(&relative)
                        .expect("generated components must form a relative path");
                    let absolute = AbsolutePath::from_relative(path.clone());

                    prop_assert_eq!(absolute.relative(), &path);
                    prop_assert_eq!(absolute.to_string(), format!("/{relative}"));
                }
            }
        }

        mod parse {
            use crate::model::repository::{AbsolutePath, Error};
            use proptest::prelude::*;

            proptest! {
                #[test]
                fn accepts_generated_absolute_paths(
                    first in "[a-z]{1,8}",
                    second in "[a-z]{1,8}",
                    third in "[a-z]{1,8}",
                ) {
                    let text = format!("/{first}/{second}/{third}");
                    let path = AbsolutePath::parse(&text)
                        .expect("generated components must form an absolute path");
                    prop_assert_eq!(path.to_string(), text);
                }

                #[test]
                fn rejects_generated_relative_paths(
                    first in "[a-z]{1,8}",
                    second in "[a-z]{1,8}",
                ) {
                    let text = format!("{first}/{second}");
                    prop_assert_eq!(
                        AbsolutePath::parse(&text),
                        Err(Error::Malformed {
                            domain: "absolute path",
                            detail: "an absolute path begins at the filesystem root".to_owned(),
                        }),
                    );
                }

                #[test]
                fn rejects_generated_traversal_paths(
                    first in "[a-z]{1,8}",
                    second in "[a-z]{1,8}",
                ) {
                    let text = format!("/{first}/../{second}");
                    prop_assert_eq!(
                        AbsolutePath::parse(&text),
                        Err(Error::Malformed {
                            domain: "path segment",
                            detail: "traversal components are not part of a canonical path"
                                .to_owned(),
                        }),
                    );
                }

                #[test]
                fn rejects_the_uninhabited_root(
                    component in "[a-z]{1,8}",
                ) {
                    prop_assert_eq!(
                        AbsolutePath::parse("/"),
                        Err(Error::Empty { domain: "path segment" }),
                    );
                    let text = format!("/{component}");
                    prop_assert!(AbsolutePath::parse(&text).is_ok());
                }
            }
        }

        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::AbsolutePath;
                    use proptest::prelude::*;

                    proptest! {
                        #[test]
                        fn renders_generated_root_prefixed_paths(
                            first in "[a-z]{1,8}",
                            second in "[a-z]{1,8}",
                            third in "[a-z]{1,8}",
                        ) {
                            let text = format!("/{first}/{second}/{third}");
                            let path = AbsolutePath::parse(&text)
                                .expect("generated components must form an absolute path");
                            prop_assert_eq!(path.to_string(), text);
                        }
                    }
                }
            }
        }

        /// The `AbsolutePath::join` contract.
        mod join {
            use crate::model::repository::{AbsolutePath, Error, MAX_PATH_BYTES, RepositoryPath};
            use proptest::prelude::{prop_assert_eq, proptest};

            /// Builds one canonical path with sixteen full fixture components.
            fn boundary_relative(final_length: usize) -> RepositoryPath {
                let mut components = vec!["a".repeat(254); 16];
                components.push("a".repeat(final_length));
                RepositoryPath::parse(&components.join("/"))
                    .expect("the bounded fixture path must parse")
            }

            proptest! {
                #[test]
                fn appends_every_bounded_relative_path(
                    root in "[a-z]{1,8}",
                    relative in "[a-z]{1,8}(/[a-z]{1,8}){0,3}",
                ) {
                    let absolute = AbsolutePath::parse(&format!("/{root}"))
                        .expect("the generated root must parse");
                    let relative_path = RepositoryPath::parse(&relative)
                        .expect("the generated relative path must parse");

                    let joined = absolute
                        .join(&relative_path)
                        .expect("the bounded generated path must compose");

                    prop_assert_eq!(joined.to_string(), format!("/{root}/{relative}"));

                    let boundary_root = AbsolutePath::parse("/a")
                        .expect("the boundary root must parse");
                    let exact = boundary_root
                        .join(&boundary_relative(14))
                        .expect("the exact aggregate path limit must compose");
                    prop_assert_eq!(exact.relative().to_string().len(), MAX_PATH_BYTES);
                    prop_assert_eq!(
                        boundary_root.join(&boundary_relative(15)),
                        Err(Error::TooLong {
                            domain: "path",
                            limit: MAX_PATH_BYTES,
                            length: MAX_PATH_BYTES + 1,
                        })
                    );
                }
            }
        }
    }

    /// The `RepositoryPath::parse` contract.
    mod repository_path_parse {
        use crate::model::repository::RepositoryPath;
        use proptest::collection::vec;
        use proptest::prelude::{prop_assert, proptest};
        use proptest::string::string_regex;

        /// The greatest component count the generators build.
        const MAX_COMPONENTS: usize = 5;

        proptest! {
            #[test]
            fn every_component_prefix_is_a_path_prefix(
                components in vec(
                    string_regex("[a-z]{1,8}").expect("the pattern must compile"),
                    1..=MAX_COMPONENTS,
                ),
                requested in 1..=MAX_COMPONENTS,
            ) {
                let full = RepositoryPath::parse(&components.join("/"))
                    .expect("a canonical path must parse");
                let taken = requested.min(components.len());
                let head: Vec<String> = components.into_iter().take(taken).collect();
                let prefix = RepositoryPath::parse(&head.join("/"))
                    .expect("a canonical prefix must parse");
                prop_assert!(full.starts_with(&prefix));
            }
        }
    }

    /// Contracts owned by `RepositoryPath`.
    mod repository_path {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::RepositoryPath;
                    use core::fmt::{self, Write as _};
                    use proptest::prelude::*;

                    struct RefusingWriter {
                        accepted: usize,
                    }

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults route through write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _: &str) -> fmt::Result {
                            match self.accepted.checked_sub(1) {
                                Some(remaining) => {
                                    self.accepted = remaining;
                                    Ok(())
                                }
                                None => Err(fmt::Error),
                            }
                        }
                    }

                    proptest! {
                        #[test]
                        fn renders_generated_single_paths(
                            component in "[a-z]{1,8}",
                        ) {
                            let path = RepositoryPath::parse(&component)
                                .expect("generated component must form a path");
                            prop_assert_eq!(path.to_string(), component);
                        }

                        #[test]
                        fn renders_generated_nested_paths(
                            first in "[a-z]{1,8}",
                            second in "[a-z]{1,8}",
                            third in "[a-z]{1,8}",
                        ) {
                            let text = format!("{first}/{second}/{third}");
                            let path = RepositoryPath::parse(&text)
                                .expect("generated components must form a path");
                            prop_assert_eq!(path.to_string(), text);
                        }

                        #[test]
                        fn propagates_generated_head_write_failures(
                            first in "[a-z]{1,8}",
                            second in "[a-z]{1,8}",
                        ) {
                            let path = RepositoryPath::parse(&format!("{first}/{second}"))
                                .expect("generated components must form a path");
                            let mut sink = RefusingWriter { accepted: 0 };
                            prop_assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                        }

                        #[test]
                        fn propagates_generated_tail_write_failures(
                            first in "[a-z]{1,8}",
                            second in "[a-z]{1,8}",
                        ) {
                            let path = RepositoryPath::parse(&format!("{first}/{second}"))
                                .expect("generated components must form a path");
                            let mut sink = RefusingWriter { accepted: 1 };
                            prop_assert_eq!(write!(sink, "{path}"), Err(fmt::Error));
                        }
                    }
                }
            }
        }

        mod parse {
            use crate::model::repository::{Error, MAX_PATH_BYTES, RepositoryPath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated paths are valid")]
                fn round_trips_generated_single_components(
                    text in "[a-z]{1,8}",
                ) {
                    let path = RepositoryPath::parse(&text)
                        .expect("generated component must form a path");
                    prop_assert_eq!(path.to_string(), text);
                }

                #[test]
                #[expect(clippy::expect_used, reason = "generated paths are valid")]
                fn round_trips_generated_nested_paths(
                    text in "[a-z]{1,8}(/[a-z]{1,8}){1,4}",
                ) {
                    let path = RepositoryPath::parse(&text)
                        .expect("generated components must form a path");
                    prop_assert_eq!(path.to_string(), text);
                }

                #[test]
                fn rejects_generated_empty_components_and_traversal(
                    component in "[a-z]{1,8}",
                ) {
                    let empty = Error::Empty {
                        domain: "path segment",
                    };
                    prop_assert_eq!(RepositoryPath::parse(""), Err(empty.clone()));
                    prop_assert_eq!(
                        RepositoryPath::parse(&format!("/{component}")),
                        Err(empty.clone())
                    );
                    prop_assert_eq!(
                        RepositoryPath::parse(&format!("{component}/")),
                        Err(empty.clone())
                    );
                    prop_assert_eq!(
                        RepositoryPath::parse(&format!("{component}//{component}")),
                        Err(empty)
                    );
                    prop_assert_eq!(
                        RepositoryPath::parse(&format!("{component}/../{component}")),
                        Err(Error::Malformed {
                            domain: "path segment",
                            detail: "traversal components are not part of a canonical path"
                                .to_owned(),
                        })
                    );
                }

                #[test]
                #[expect(
                    clippy::separated_literal_suffix,
                    reason = "the generated range needs a usize strategy"
                )]
                fn rejects_generated_overlong_paths(
                    extra in 1_usize..=32,
                ) {
                    let length = MAX_PATH_BYTES.wrapping_add(extra);
                    prop_assert_eq!(
                        RepositoryPath::parse(&"a".repeat(length)),
                        Err(Error::TooLong {
                            domain: "path",
                            limit: MAX_PATH_BYTES,
                            length,
                        })
                    );
                }
            }
        }

        mod starts_with {
            use crate::model::repository::RepositoryPath;
            use proptest::prelude::*;

            const FIRST_COMPONENT: usize = 1;
            const LIMIT_COMPONENTS: usize = 8;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated paths are valid")]
                fn accepts_generated_component_prefixes_only(
                    components in prop::collection::vec("[a-z]{1,8}", 1..8),
                    requested in FIRST_COMPONENT..LIMIT_COMPONENTS,
                ) {
                    let path = RepositoryPath::parse(&components.join("/"))
                        .expect("generated components must form a path");
                    let prefix_parts: Vec<&str> = components
                        .iter()
                        .take(requested)
                        .map(String::as_str)
                        .collect();
                    let prefix = RepositoryPath::parse(&prefix_parts.join("/"))
                        .expect("generated prefix must form a path");
                    let partial = format!("{}x", prefix_parts.first().expect("prefix is nonempty"));
                    let near_prefix = RepositoryPath::parse(&partial)
                        .expect("generated near-prefix must form a path");

                    prop_assert!(path.starts_with(&prefix));
                    prop_assert!(!path.starts_with(&near_prefix));
                }
            }
        }

        mod parent {
            use crate::model::repository::RepositoryPath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated paths are valid")]
                fn removes_exactly_the_final_generated_component(
                    components in prop::collection::vec("[a-z]{1,8}", 1..8),
                ) {
                    let path = RepositoryPath::parse(&components.join("/"))
                        .expect("generated components must form a path");
                    let expected = components
                        .split_last()
                        .and_then(|(_, ancestors)| (!ancestors.is_empty()).then(|| ancestors.join("/")));
                    prop_assert_eq!(path.parent().map(|parent| parent.to_string()), expected);
                }
            }
        }

        mod last_segment {
            use crate::model::repository::RepositoryPath;
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated paths are valid")]
                fn returns_the_last_generated_component(
                    components in prop::collection::vec("[a-z]{1,8}", 1..8),
                ) {
                    let path = RepositoryPath::parse(&components.join("/"))
                        .expect("generated components must form a path");
                    prop_assert_eq!(
                        path.last_segment().text(),
                        components.last().expect("the strategy generates nonempty paths"),
                    );
                }
            }
        }

        mod segments {
            use crate::model::repository::{PathSegment, RepositoryPath};
            use proptest::prelude::*;

            proptest! {
                #[test]
                #[expect(clippy::expect_used, reason = "generated paths are valid")]
                fn yields_generated_components_in_order(
                    components in prop::collection::vec("[a-z]{1,8}", 1..8),
                ) {
                    let path = RepositoryPath::parse(&components.join("/"))
                        .expect("generated components must form a path");
                    let observed: Vec<&str> = path.segments().map(PathSegment::text).collect();
                    prop_assert_eq!(observed, components);
                }
            }
        }

        /// The `RepositoryPath::invocation_artifact` contract.
        mod invocation_artifact {
            use crate::model::digest::Digest;
            use crate::model::repository::{InvocationArtifactPath, RepositoryPath};
            use proptest::prelude::{any, prop_assert_eq, proptest};

            proptest! {
                #[test]
                fn renders_every_generated_index_and_task_digest(
                    index in any::<u64>(),
                    seed in any::<u128>(),
                ) {
                    let seed_text = seed.to_string();
                    let digest = Digest::of_bytes(seed_text.as_bytes());

                    prop_assert_eq!(
                        RepositoryPath::invocation_artifact(
                            InvocationArtifactPath::InitialMutationListing
                        ).to_string(),
                        "mutation/listings/initial.json",
                    );
                    prop_assert_eq!(
                        RepositoryPath::invocation_artifact(
                            InvocationArtifactPath::GlobalMutationListing
                        ).to_string(),
                        "mutation/listings/global.json",
                    );
                    prop_assert_eq!(
                        RepositoryPath::invocation_artifact(
                            InvocationArtifactPath::GlobalMutationProjection
                        ).to_string(),
                        "mutation-projection-global.diff",
                    );
                    prop_assert_eq!(
                        RepositoryPath::invocation_artifact(
                            InvocationArtifactPath::TargetMutationProjection(index)
                        ).to_string(),
                        format!("mutation-projection-target-{index}.diff"),
                    );
                    prop_assert_eq!(
                        RepositoryPath::invocation_artifact(
                            InvocationArtifactPath::TargetMutationListing(index)
                        ).to_string(),
                        format!("mutation/listings/target-{index}.json"),
                    );
                    prop_assert_eq!(
                        RepositoryPath::invocation_artifact(
                            InvocationArtifactPath::MutationOutcome(digest)
                        ).to_string(),
                        format!("task-{digest}/output/mutants.out/outcomes.json"),
                    );
                    prop_assert_eq!(
                        RepositoryPath::invocation_artifact(
                            InvocationArtifactPath::MutationDependencySeed(digest)
                        ).to_string(),
                        format!("task-{digest}/dependency-seed"),
                    );
                }
            }
        }
    }

    /// The `Version::parse` contract.
    mod version {
        mod fmt {
            mod display {
                mod fmt {
                    use crate::model::repository::{PreRelease, Version};
                    use core::fmt::{self, Write as _};
                    use proptest::prelude::*;

                    struct RefusingWriter;

                    #[expect(
                        clippy::missing_trait_methods,
                        reason = "the provided defaults route through the refusing write_str"
                    )]
                    impl fmt::Write for RefusingWriter {
                        fn write_str(&mut self, _: &str) -> fmt::Result {
                            Err(fmt::Error)
                        }
                    }

                    proptest! {
                        #[test]
                        fn renders_generated_release_numbers(
                            major in any::<u16>(),
                            minor in any::<u16>(),
                            patch in any::<u16>(),
                        ) {
                            let version = Version {
                                major,
                                minor,
                                patch,
                                pre_release: None,
                            };
                            prop_assert_eq!(
                                version.to_string(),
                                format!("{major}.{minor}.{patch}"),
                            );
                        }

                        #[test]
                        fn renders_generated_pre_release_tokens(
                            major in any::<u16>(),
                            minor in any::<u16>(),
                            patch in any::<u16>(),
                            token in "[A-Za-z0-9.-]{1,16}",
                        ) {
                            let version = Version {
                                major,
                                minor,
                                patch,
                                pre_release: Some(
                                    PreRelease::parse(&token)
                                        .expect("generated token must parse"),
                                ),
                            };
                            prop_assert_eq!(
                                version.to_string(),
                                format!("{major}.{minor}.{patch}-{token}"),
                            );
                        }

                        #[test]
                        fn propagates_generated_writer_failures(
                            major in any::<u16>(),
                            minor in any::<u16>(),
                            patch in any::<u16>(),
                        ) {
                            let version = Version {
                                major,
                                minor,
                                patch,
                                pre_release: None,
                            };
                            let mut sink = RefusingWriter;
                            prop_assert_eq!(
                                write!(sink, "{version}"),
                                Err(fmt::Error),
                            );
                        }
                    }
                }
            }
        }

        mod parse {
            use crate::model::repository::{Error, Version};
            use proptest::prelude::*;

            /// The greatest release number the generators build.
            const MAX_NUMBER: u16 = 1000;

            proptest! {
                #[test]
                fn rendering_inverts_parsing(
                    major in 0..MAX_NUMBER,
                    minor in 0..MAX_NUMBER,
                    patch in 0..MAX_NUMBER,
                ) {
                    let text = format!("{major}.{minor}.{patch}");
                    let parsed = Version::parse(&text).expect("a canonical version must parse");
                    prop_assert_eq!(parsed.to_string(), text);
                }

                #[test]
                fn generated_pre_releases_round_trip(
                    major in 0..MAX_NUMBER,
                    minor in 0..MAX_NUMBER,
                    patch in 0..MAX_NUMBER,
                    token in "[A-Za-z0-9.-]{1,16}",
                ) {
                    let text = format!("{major}.{minor}.{patch}-{token}");
                    let parsed = Version::parse(&text)
                        .expect("a generated pre-release version must parse");
                    prop_assert_eq!(parsed.to_string(), text);
                }

                #[test]
                fn rejects_generated_wrong_release_counts(
                    major in 0..MAX_NUMBER,
                    minor in 0..MAX_NUMBER,
                    patch in 0..MAX_NUMBER,
                    extra in 0..MAX_NUMBER,
                ) {
                    let wrong = Error::Malformed {
                        domain: "version",
                        detail: "a version carries exactly three dot-separated release numbers"
                            .to_owned(),
                    };
                    prop_assert_eq!(
                        Version::parse(&format!("{major}.{minor}")),
                        Err(wrong.clone())
                    );
                    prop_assert_eq!(
                        Version::parse(&format!("{major}.{minor}.{patch}.{extra}")),
                        Err(wrong)
                    );
                }

                #[test]
                fn rejects_generated_redundant_zeroes(
                    redundant in "0[0-9]{1,3}",
                    other in 0..MAX_NUMBER,
                ) {
                    let wrong = Error::Malformed {
                        domain: "release number",
                        detail: "a release number carries no redundant leading zero".to_owned(),
                    };
                    prop_assert_eq!(
                        Version::parse(&format!("{redundant}.{other}.0")),
                        Err(wrong.clone())
                    );
                    prop_assert_eq!(
                        Version::parse(&format!("{other}.{redundant}.0")),
                        Err(wrong.clone())
                    );
                    prop_assert_eq!(
                        Version::parse(&format!("{other}.0.{redundant}")),
                        Err(wrong)
                    );
                }

                #[test]
                fn rejects_generated_empty_components_and_pre_releases(
                    major in 0..MAX_NUMBER,
                ) {
                    prop_assert_eq!(
                        Version::parse(&format!("{major}..0")),
                        Err(Error::Empty {
                            domain: "release number",
                        })
                    );
                    prop_assert_eq!(
                        Version::parse(&format!("{major}.0.0-")),
                        Err(Error::Empty {
                            domain: "pre-release",
                        })
                    );
                }
            }
        }
    }
}
