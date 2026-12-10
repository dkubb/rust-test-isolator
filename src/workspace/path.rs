//! Canonical dot-free workspace-relative UTF-8 source paths.

use std::path::Path;

/// Canonical dot-free workspace-relative UTF-8 source path (`Component::Normal` segments only).
#[verin::domain(normal_relative_path)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SourcePath(String);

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

#[cfg(test)]
mod tests {
    mod source_path {
        mod as_path {
            #![expect(
                clippy::expect_used,
                reason = "test assertions require valid fixture paths and JSON round-trips"
            )]
            use super::super::super::SourcePath;
            use serde_json::{from_value, json, to_value};
            use std::path::Path;

            #[test]
            fn returns_canonical_path_slice() {
                for valid in [
                    "src/lib.rs",
                    "input",
                    ".rti-equivalents.toml",
                    "a/b..c/d.rs",
                ] {
                    let parsed = SourcePath::try_new(valid.to_owned()).expect("valid path");
                    assert_eq!(parsed.as_path(), Path::new(valid));
                    assert_eq!(parsed.as_inner(), valid);
                    assert_eq!(to_value(&parsed).expect("serialize"), json!(valid));
                    let decoded: SourcePath = from_value(json!(valid)).expect("deserialize");
                    assert_eq!(decoded, parsed);
                }
            }
        }

        mod try_from_path {
            #![expect(
                clippy::expect_used,
                reason = "test assertions require valid fixture paths"
            )]
            use super::super::super::{SourcePath, SourcePathError};
            use serde_json::{from_value, json};
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt as _;
            use std::path::Path;

            #[test]
            fn admits_only_canonical_dot_free_utf8_relative_paths() {
                for valid in [
                    "src/lib.rs",
                    "input",
                    ".rti-equivalents.toml",
                    "a/b..c/d.rs",
                ] {
                    let parsed = SourcePath::try_from_path(Path::new(valid)).expect("valid path");
                    assert_eq!(parsed.as_inner(), valid);
                }
                for (invalid, expected) in [
                    ("", SourcePathError::Empty),
                    ("/src/lib.rs", SourcePathError::AbsoluteRoot),
                    ("../input", SourcePathError::ParentSegment),
                    ("src//lib.rs", SourcePathError::EmptySegment),
                    ("src/lib.rs/", SourcePathError::EmptySegment),
                    (
                        "src\\lib.rs",
                        SourcePathError::ForbiddenByte {
                            byte_offset: 3,
                            byte: b'\\',
                        },
                    ),
                    (".", SourcePathError::CurrentSegment),
                    ("./src/lib.rs", SourcePathError::CurrentSegment),
                    ("src/./lib.rs", SourcePathError::CurrentSegment),
                    ("src/.", SourcePathError::CurrentSegment),
                ] {
                    assert_eq!(
                        SourcePath::try_new(invalid.to_owned()),
                        Err(expected),
                        "{invalid}"
                    );
                    let _err =
                        SourcePath::try_from_path(Path::new(invalid)).expect_err("invalid path");
                    let _json_err =
                        from_value::<SourcePath>(json!(invalid)).expect_err("invalid JSON path");
                }
                let non_utf8 = Path::new(OsStr::from_bytes(&[b'a', 0xff, b'b']));
                let err = SourcePath::try_from_path(non_utf8).expect_err("non-utf8 path");
                assert!(err.contains("non-UTF8 workspace path"));
            }
        }

        mod as_ref {
            mod path {
                #![expect(
                    clippy::expect_used,
                    reason = "test assertions require valid fixture paths"
                )]
                use super::super::super::super::SourcePath;
                use std::path::Path;

                #[test]
                fn matches_as_path() {
                    let parsed = SourcePath::try_new("src/lib.rs".to_owned()).expect("valid");
                    let borrowed: &Path = parsed.as_ref();
                    assert_eq!(borrowed, Path::new("src/lib.rs"));
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod source_path {
        mod as_path {
            #![expect(
                clippy::expect_used,
                reason = "generated normal segments must construct a valid SourcePath"
            )]
            use super::super::super::SourcePath;
            use proptest::collection::vec;
            use proptest::prelude::*;
            use std::path::Path;

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn matches_inner_str_path(segments in vec("[a-z0-9_-]{1,6}", 1..=4)) {
                    let joined = segments.join("/");
                    let parsed = SourcePath::try_new(joined.clone()).expect("valid");
                    prop_assert_eq!(parsed.as_path(), Path::new(&joined));
                }
            }
        }

        mod try_from_path {
            #![expect(
                clippy::expect_used,
                reason = "generated normal segments must construct a valid SourcePath"
            )]
            use super::super::super::{SourcePath, SourcePathError};
            use proptest::collection::vec;
            use proptest::prelude::*;
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt as _;
            use std::path::{Component, Path};

            proptest! {
                #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                #[test]
                fn agrees_with_normal_posix_components(
                    segments in vec("[a-z0-9_-]{1,6}", 1..=4),
                ) {
                    let joined = segments.join("/");
                    let parsed = SourcePath::try_from_path(Path::new(&joined)).expect("normal segments valid");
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
                        SourcePath::try_new(dot_prefix.clone()),
                        Err(SourcePathError::CurrentSegment)
                    );
                    prop_assert!(SourcePath::try_from_path(Path::new(&dot_prefix)).is_err());
                    prop_assert!(SourcePath::try_from_path(Path::new(&dot_suffix)).is_err());
                    prop_assert!(SourcePath::try_from_path(Path::new(&parent_prefix)).is_err());
                    prop_assert!(SourcePath::try_from_path(Path::new(&abs_prefix)).is_err());
                    let mut bad_bytes = joined.into_bytes();
                    bad_bytes.push(0xff);
                    let non_utf8 = Path::new(OsStr::from_bytes(&bad_bytes));
                    prop_assert!(SourcePath::try_from_path(non_utf8).is_err());
                }
            }
        }

        mod as_ref {
            mod path {
                #![expect(
                    clippy::expect_used,
                    reason = "generated normal segments must construct a valid SourcePath"
                )]
                use super::super::super::super::SourcePath;
                use proptest::collection::vec;
                use proptest::prelude::*;
                use std::path::Path;

                proptest! {
                    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]
                    #[test]
                    fn matches_as_path_for_generated_paths(segments in vec("[a-z0-9_-]{1,6}", 1..=4)) {
                        let joined = segments.join("/");
                        let parsed = SourcePath::try_new(joined).expect("valid");
                        let borrowed: &Path = parsed.as_ref();
                        prop_assert_eq!(borrowed, parsed.as_path());
                    }
                }
            }
        }
    }
}
