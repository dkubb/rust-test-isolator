//! Canonical dot-free workspace-relative UTF-8 source paths.

use core::error::Error;
use core::fmt::{self, Display, Formatter};
use std::path::Path;
use vs::{Check, Filter, Model, PathError, PathErrorModel, RelativePath, Rule, StableModel};

/// Rejection when a string is not a canonical dot-free workspace-relative path.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "source-path rejections are closed over relative-path violations and dot segments"
)]
#[::vstd::prelude::verus_verify]
pub enum SourcePathError {
    /// Path contains a `.` segment (not normalized to `Component::Normal` segments).
    DotSegment,
    /// Path violates portable sandbox-relative path rules.
    InvalidRelative(PathError),
}

impl Display for SourcePathError {
    #[inline]
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::DotSegment => f.write_str("source path must not contain `.` segments"),
            Self::InvalidRelative(err) => Display::fmt(err, f),
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "SourcePathError uses core::error::Error default methods"
)]
impl Error for SourcePathError {}

/// Logical specification model of [`SourcePathError`].
#[expect(
    clippy::exhaustive_enums,
    missing_debug_implementations,
    reason = "spec-only ghost model wrapping vs::PathErrorModel"
)]
#[::vstd::prelude::verus_verify]
pub enum SourcePathErrorModel {
    /// Path contains a `.` segment.
    DotSegment,
    /// Path violates [`RelativePath`].
    InvalidRelative(PathErrorModel),
}

/// Custom check enforcing [`RelativePath`] with no `.` segments.
#[derive(Clone, Copy, Debug)]
#[expect(
    clippy::exhaustive_structs,
    reason = "unit rule marker for canonical workspace-relative paths"
)]
#[::vstd::prelude::verus_verify]
pub struct NormalRelativePath;

/// 3-state DFA classifying the current `/`-separated segment during left-to-right scan.
#[derive(Clone, Copy)]
#[::vstd::prelude::verus_verify]
enum DotSegState {
    /// At the start of a segment (index 0 or immediately after `/`).
    AtStart,
    /// Inside a segment that cannot be `.`.
    Other,
    /// Saw a single `.` at the start of the current segment.
    SingleDot,
}

::vstd::prelude::verus! {
    impl Model for SourcePathError {
        type M = SourcePathErrorModel;

        open spec fn model(&self) -> SourcePathErrorModel {
            match *self {
                Self::DotSegment => SourcePathErrorModel::DotSegment,
                Self::InvalidRelative(err) => SourcePathErrorModel::InvalidRelative(err.model()),
            }
        }
    }

    impl StableModel for SourcePathError {}

    impl Check<String> for NormalRelativePath {
        type Error = SourcePathError;

        open spec fn rule_wf() -> bool {
            true
        }

        open spec fn spec_admits(raw: vstd::seq::Seq<char>) -> bool {
            <RelativePath as vs::SpecRule<String>>::spec_admits(raw)
                && !Self::spec_has_dot_segment(raw)
        }

        open spec fn spec_error(raw: vstd::seq::Seq<char>) -> SourcePathErrorModel {
            if !<RelativePath as vs::SpecRule<String>>::spec_admits(raw) {
                SourcePathErrorModel::InvalidRelative(
                    <RelativePath as vs::SpecRule<String>>::spec_error(raw),
                )
            } else {
                SourcePathErrorModel::DotSegment
            }
        }

        #[inline]
        fn check(v: &String) -> (res: Result<(), SourcePathError>) {
            match <RelativePath as Rule<&str>>::refine(v.as_str()) {
                Err(err) => Err(SourcePathError::InvalidRelative(err)),
                Ok(_) => {
                    if has_dot_segment(v.as_str()) {
                        Err(SourcePathError::DotSegment)
                    } else {
                        Ok(())
                    }
                }
            }
        }
    }
}

vs::refinement! {
    /// Canonical dot-free workspace-relative UTF-8 source path (`Component::Normal` segments only).
    #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
    pub SourcePath: String, Filter<NormalRelativePath>;
    impl Display;
    no_proptest;
}

impl SourcePath {
    /// Borrow the underlying validated path as a filesystem [`Path`].
    #[inline]
    #[must_use]
    pub fn as_path(&self) -> &Path {
        Path::new(self.as_inner())
    }

    /// Validate a filesystem [`Path`] as a canonical UTF-8 workspace-relative path.
    ///
    /// # Errors
    /// Returns an error if `path` is non-UTF-8 or violates canonical dot-free relative-path rules.
    #[inline]
    pub fn try_from_path(path: &Path) -> Result<Self, String> {
        let Some(text) = path.to_str() else {
            return Err(format!("non-UTF8 workspace path {}", path.display()));
        };
        Self::try_new(text.to_owned()).map_err(|err| format!("{err}: {}", path.display()))
    }
}

impl AsRef<Path> for SourcePath {
    #[inline]
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

::vstd::prelude::verus! {
    impl NormalRelativePath {
        /// True iff `chars` contains a `/`-delimited segment equal to `"."`.
        pub open spec fn spec_has_dot_segment(chars: vstd::seq::Seq<char>) -> bool {
            exists|i: vstd::prelude::int|
                vstd::prelude::SpecOrd::spec_le(0int, i)
                    && vstd::prelude::SpecOrd::spec_lt(i, chars.len() as vstd::prelude::int)
                    && (#[trigger] chars[i]) == '.'
                    && (i == 0 || chars[vstd::prelude::SpecSub::spec_sub(i, 1int)] == '/')
                    && (vstd::prelude::SpecAdd::spec_add(i, 1int) == chars.len() as vstd::prelude::int
                        || chars[vstd::prelude::SpecAdd::spec_add(i, 1int)] == '/')
        }
    }

    /// True iff `chars` has a dot segment completed within `chars.take(n)`.
    spec fn spec_has_completed_dot_before(chars: vstd::seq::Seq<char>, n: vstd::prelude::int) -> bool {
        exists|i: vstd::prelude::int|
            vstd::prelude::SpecOrd::spec_le(0int, i)
                && vstd::prelude::SpecOrd::spec_lt(i, n)
                && (#[trigger] chars[i]) == '.'
                && (i == 0 || chars[vstd::prelude::SpecSub::spec_sub(i, 1int)] == '/')
                && vstd::prelude::SpecOrd::spec_lt(vstd::prelude::SpecAdd::spec_add(i, 1int), n)
                && chars[vstd::prelude::SpecAdd::spec_add(i, 1int)] == '/'
    }

    /// Prove that reaching end-of-string without `SingleDot` implies no dot segment exists.
    proof fn lemma_end_dot_segment(chars: vstd::seq::Seq<char>, state: DotSegState)
        requires
            !spec_has_completed_dot_before(chars, chars.len() as vstd::prelude::int),
            match state {
                DotSegState::AtStart => chars.len() == 0 || chars[vstd::prelude::SpecSub::spec_sub(chars.len() as vstd::prelude::int, 1int)] == '/',
                DotSegState::SingleDot => vstd::prelude::SpecOrd::spec_gt(chars.len() as vstd::prelude::int, 0int)
                    && chars[vstd::prelude::SpecSub::spec_sub(chars.len() as vstd::prelude::int, 1int)] == '.'
                    && (chars.len() == 1 || chars[vstd::prelude::SpecSub::spec_sub(chars.len() as vstd::prelude::int, 2int)] == '/'),
                DotSegState::Other => vstd::prelude::SpecOrd::spec_gt(chars.len() as vstd::prelude::int, 0int)
                    && chars[vstd::prelude::SpecSub::spec_sub(chars.len() as vstd::prelude::int, 1int)] != '/'
                    && !(chars[vstd::prelude::SpecSub::spec_sub(chars.len() as vstd::prelude::int, 1int)] == '.'
                        && (chars.len() == 1 || chars[vstd::prelude::SpecSub::spec_sub(chars.len() as vstd::prelude::int, 2int)] == '/')),
            },
        ensures
            matches!(state, DotSegState::SingleDot) == NormalRelativePath::spec_has_dot_segment(chars),
    {
        use vstd::prelude::*;
        if matches!(state, DotSegState::SingleDot) {
            let idx = chars.len() - 1;
            assert(0 <= idx < chars.len() && chars[idx] == '.');
            assert(idx == 0 || chars[idx - 1] == '/');
            assert(idx + 1 == chars.len());
            assert(NormalRelativePath::spec_has_dot_segment(chars));
        } else if NormalRelativePath::spec_has_dot_segment(chars) {
            let i = choose|i: int|
                0 <= i < chars.len()
                    && (#[trigger] chars[i]) == '.'
                    && (i == 0 || chars[i - 1] == '/')
                    && (i + 1 == chars.len() || chars[i + 1] == '/');
            if i + 1 < chars.len() {
                assert(spec_has_completed_dot_before(chars, chars.len() as int));
            } else {
                assert(i == chars.len() - 1);
                assert(false);
            }
        }
    }

    /// Scan `text` once to detect any `/`-delimited `"."` segment.
    fn has_dot_segment(text: &str) -> (found: bool)
        ensures
            found == NormalRelativePath::spec_has_dot_segment(vstd::prelude::View::view(text)),
    {
        let mut iter = text.chars();
        let mut state = DotSegState::AtStart;
        let ghost mut pos: vstd::prelude::int = 0;
        loop
            invariant
                vstd::prelude::SpecOrd::spec_le(0int, pos),
                vstd::prelude::SpecOrd::spec_le(pos, vstd::prelude::View::view(text).len() as vstd::prelude::int),
                vstd::std_specs::iter::IteratorSpec::obeys_prophetic_iter_laws(&iter),
                vstd::std_specs::iter::IteratorSpec::remaining(&iter)
                    == vstd::prelude::View::view(text).subrange(pos, vstd::prelude::View::view(text).len() as vstd::prelude::int),
                !spec_has_completed_dot_before(vstd::prelude::View::view(text), pos),
                match state {
                    DotSegState::AtStart => pos == 0 || vstd::prelude::View::view(text)[vstd::prelude::SpecSub::spec_sub(pos, 1int)] == '/',
                    DotSegState::SingleDot => vstd::prelude::SpecOrd::spec_gt(pos, 0int)
                        && vstd::prelude::View::view(text)[vstd::prelude::SpecSub::spec_sub(pos, 1int)] == '.'
                        && (pos == 1 || vstd::prelude::View::view(text)[vstd::prelude::SpecSub::spec_sub(pos, 2int)] == '/'),
                    DotSegState::Other => vstd::prelude::SpecOrd::spec_gt(pos, 0int)
                        && vstd::prelude::View::view(text)[vstd::prelude::SpecSub::spec_sub(pos, 1int)] != '/'
                        && !(vstd::prelude::View::view(text)[vstd::prelude::SpecSub::spec_sub(pos, 1int)] == '.'
                            && (pos == 1 || vstd::prelude::View::view(text)[vstd::prelude::SpecSub::spec_sub(pos, 2int)] == '/')),
                },
            decreases vstd::prelude::SpecSub::spec_sub(vstd::prelude::View::view(text).len() as vstd::prelude::int, pos),
        {
            let ghost prev_pos = pos;
            match iter.next() {
                None => {
                    proof {
                        lemma_end_dot_segment(vstd::prelude::View::view(text), state);
                    }
                    return matches!(state, DotSegState::SingleDot);
                }
                Some(ch) => {
                    proof {
                        use vstd::prelude::*;
                        assert(ch == text@[prev_pos]);
                        pos = prev_pos + 1;
                    }
                    match (state, ch) {
                        (DotSegState::SingleDot, '/') => {
                            proof {
                                use vstd::prelude::*;
                                let idx = prev_pos - 1;
                                assert(0 <= idx < text@.len() && text@[idx] == '.');
                                assert(idx == 0 || text@[idx - 1] == '/');
                                assert(idx + 1 == prev_pos && text@[idx + 1] == '/');
                                assert(NormalRelativePath::spec_has_dot_segment(text@));
                            }
                            return true;
                        }
                        (DotSegState::AtStart, '.') => {
                            state = DotSegState::SingleDot;
                        }
                        (DotSegState::AtStart | DotSegState::Other, '/') => {
                            state = DotSegState::AtStart;
                        }
                        (DotSegState::AtStart | DotSegState::SingleDot | DotSegState::Other, _) => {
                            state = DotSegState::Other;
                        }
                    }
                    proof {
                        use vstd::prelude::*;
                        assert(!spec_has_completed_dot_before(text@, pos)) by {
                            if spec_has_completed_dot_before(text@, pos) {
                                let i = choose|i: int|
                                    0 <= i < pos
                                        && (#[trigger] text@[i]) == '.'
                                        && (i == 0 || text@[i - 1] == '/')
                                        && i + 1 < pos
                                        && text@[i + 1] == '/';
                                if i + 1 < prev_pos {
                                    assert(spec_has_completed_dot_before(text@, prev_pos));
                                } else {
                                    assert(i == prev_pos - 1);
                                    assert(text@[prev_pos] == '/');
                                    assert(false);
                                }
                            }
                        };
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    mod source_path {
        #![expect(
            clippy::expect_used,
            reason = "test assertions require valid fixture paths and JSON round-trips"
        )]
        use super::super::{SourcePath, SourcePathError};
        use serde_json::{from_value, json, to_value};
        use vs::PathError;

        #[test]
        fn admits_only_canonical_dot_free_relative_paths() {
            for valid in [
                "src/lib.rs",
                "input",
                ".rti-equivalents.toml",
                "a/b..c/d.rs",
            ] {
                let parsed = SourcePath::try_new(valid.to_owned()).expect("valid path");
                assert_eq!(parsed.as_inner(), valid);
                assert_eq!(parsed.as_path().to_str(), Some(valid));
                assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                let decoded: SourcePath = from_value(json!(valid)).expect("deserialize");
                assert_eq!(decoded, parsed);
            }
            for (invalid, expected) in [
                ("", SourcePathError::InvalidRelative(PathError::Empty)),
                (
                    "/src/lib.rs",
                    SourcePathError::InvalidRelative(PathError::Absolute),
                ),
                (
                    "../input",
                    SourcePathError::InvalidRelative(PathError::ParentTraversal { index: 0 }),
                ),
                (
                    "src//lib.rs",
                    SourcePathError::InvalidRelative(PathError::EmptySegment { index: 1 }),
                ),
                (
                    "src/lib.rs/",
                    SourcePathError::InvalidRelative(PathError::EmptySegment { index: 2 }),
                ),
                (
                    "src\\lib.rs",
                    SourcePathError::InvalidRelative(PathError::Backslash { offset: 3 }),
                ),
                (".", SourcePathError::DotSegment),
                ("./src/lib.rs", SourcePathError::DotSegment),
                ("src/./lib.rs", SourcePathError::DotSegment),
                ("src/.", SourcePathError::DotSegment),
            ] {
                assert_eq!(
                    SourcePath::try_new(invalid.to_owned()),
                    Err(expected),
                    "{invalid}"
                );
                let _err = from_value::<SourcePath>(json!(invalid)).expect_err("invalid JSON path");
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod source_path {
        #![expect(
            clippy::expect_used,
            reason = "generated normal segments must construct a valid SourcePath"
        )]
        use super::super::{SourcePath, SourcePathError};
        use proptest::collection::vec;
        use proptest::prelude::*;
        use std::path::{Component, Path};

        proptest! {
            #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
            #[test]
            fn agrees_with_normal_posix_components(
                segments in vec("[a-z0-9_-]{1,6}", 1..=4),
            ) {
                let joined = segments.join("/");
                let parsed = SourcePath::try_new(joined.clone()).expect("normal segments valid");
                prop_assert!(
                    Path::new(parsed.as_inner())
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                );
                let dot_prefix = format!("./{joined}");
                let dot_suffix = format!("{joined}/.");
                let parent_prefix = format!("../{joined}");
                let abs_prefix = format!("/{joined}");
                prop_assert_eq!(
                    SourcePath::try_new(dot_prefix),
                    Err(SourcePathError::DotSegment)
                );
                prop_assert_eq!(
                    SourcePath::try_new(dot_suffix),
                    Err(SourcePathError::DotSegment)
                );
                prop_assert!(SourcePath::try_new(parent_prefix).is_err());
                prop_assert!(SourcePath::try_new(abs_prefix).is_err());
            }
        }
    }
}
