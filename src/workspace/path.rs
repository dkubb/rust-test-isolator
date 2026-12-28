//! Canonical dot-free workspace-relative UTF-8 source paths.

use std::path::{Path, PathBuf};

/// Failure converting a filesystem [`Path`] into a canonical [`SourcePath`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[expect(
    clippy::exhaustive_enums,
    reason = "converting a filesystem Path can only fail UTF-8 decoding or SourcePath validation"
)]
pub enum PathError {
    /// Path violated canonical dot-free workspace-relative path rules.
    #[error("invalid workspace path {}", path.display())]
    Invalid {
        /// Original filesystem path rejected by validation.
        path: PathBuf,
        /// Underlying [`SourcePathError`] explaining the violation.
        #[source]
        source: SourcePathError,
    },
    /// Path contained non-UTF-8 bytes.
    #[error("non-UTF8 workspace path {}", path.display())]
    NonUtf8 {
        /// Original non-UTF-8 filesystem path.
        path: PathBuf,
    },
}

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
    /// Returns [`PathError::NonUtf8`] if `path` is non-UTF-8 or [`PathError::Invalid`] if it
    /// violates canonical dot-free relative-path rules.
    #[inline]
    pub fn try_from_path(path: &Path) -> Result<Self, PathError> {
        let Some(text) = path.to_str() else {
            return Err(PathError::NonUtf8 {
                path: path.to_path_buf(),
            });
        };
        Self::try_new(text.to_owned()).map_err(|source| PathError::Invalid {
            path: path.to_path_buf(),
            source,
        })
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
            use super::super::super::{PathError, SourcePath, SourcePathError};
            use serde_json::{from_value, json};
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt as _;
            use std::path::{Path, PathBuf};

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
                    assert_eq!(
                        SourcePath::try_from_path(Path::new(invalid)),
                        Err(PathError::Invalid {
                            path: PathBuf::from(invalid),
                            source: expected,
                        }),
                        "{invalid}"
                    );
                    let _json_err =
                        from_value::<SourcePath>(json!(invalid)).expect_err("invalid JSON path");
                }
                let invalid_err =
                    SourcePath::try_from_path(Path::new("../outside")).expect_err("parent path");
                assert_eq!(invalid_err.to_string(), "invalid workspace path ../outside");
                let invalid_chain = format!("{:#}", anyhow::Error::from(invalid_err));
                let cause_text = SourcePathError::ParentSegment.to_string();
                assert_eq!(invalid_chain.matches(&cause_text).count(), 1);
                let non_utf8 = Path::new(OsStr::from_bytes(&[b'a', 0xff, b'b']));
                let err = SourcePath::try_from_path(non_utf8).expect_err("non-utf8 path");
                assert_eq!(
                    err,
                    PathError::NonUtf8 {
                        path: non_utf8.to_path_buf(),
                    }
                );
                assert!(err.to_string().contains("non-UTF8 workspace path"));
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
            use super::super::super::{PathError, SourcePath, SourcePathError};
            use proptest::collection::vec;
            use proptest::prelude::*;
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt as _;
            use std::path::{Component, Path, PathBuf};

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
                    prop_assert_eq!(
                        SourcePath::try_from_path(Path::new(&dot_prefix)),
                        Err(PathError::Invalid {
                            path: PathBuf::from(&dot_prefix),
                            source: SourcePathError::CurrentSegment,
                        })
                    );
                    prop_assert_eq!(
                        SourcePath::try_from_path(Path::new(&dot_suffix)),
                        Err(PathError::Invalid {
                            path: PathBuf::from(&dot_suffix),
                            source: SourcePathError::CurrentSegment,
                        })
                    );
                    prop_assert_eq!(
                        SourcePath::try_from_path(Path::new(&parent_prefix)),
                        Err(PathError::Invalid {
                            path: PathBuf::from(&parent_prefix),
                            source: SourcePathError::ParentSegment,
                        })
                    );
                    prop_assert_eq!(
                        SourcePath::try_from_path(Path::new(&abs_prefix)),
                        Err(PathError::Invalid {
                            path: PathBuf::from(&abs_prefix),
                            source: SourcePathError::AbsoluteRoot,
                        })
                    );
                    let mut bad_bytes = joined.into_bytes();
                    bad_bytes.push(0xff);
                    let non_utf8 = Path::new(OsStr::from_bytes(&bad_bytes));
                    prop_assert_eq!(
                        SourcePath::try_from_path(non_utf8),
                        Err(PathError::NonUtf8 {
                            path: non_utf8.to_path_buf(),
                        })
                    );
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
