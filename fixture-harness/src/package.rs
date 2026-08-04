//! Deterministic minimal Cargo package fixtures.
//!
//! The generated package adopts the exact test convention of IDEA
//! Section 3: unit tests below `mod tests`, grouped by the contract
//! function they exercise. The bytes are fixed so installing and
//! committing the same package always reproduces the same tree and
//! commit object IDs. Proof-spike stages extend this module with richer
//! source forms and a `proptests` class as they need them.

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible fixture installation is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the fixture lifecycle from description to installation"
)]

use crate::scratch::{Error, Repo};

/// The fixed manifest bytes of the minimal package.
const MANIFEST: &str = "[package]\n\
     name = \"fixture-package\"\n\
     version = \"0.1.0\"\n\
     edition = \"2021\"\n\
     \n\
     [lib]\n\
     path = \"src/lib.rs\"\n";

/// The fixed library bytes: one contract function with its
/// convention-shaped unit-test module.
const LIBRARY: &str = "//! Fixture library following the adopted test convention.\n\
     \n\
     /// Doubles a value.\n\
     #[must_use]\n\
     pub fn double(value: u64) -> u64 {\n\
     \x20   value * 2\n\
     }\n\
     \n\
     #[cfg(test)]\n\
     mod tests {\n\
     \x20   mod double {\n\
     \x20       #[test]\n\
     \x20       fn doubles_two() {\n\
     \x20           assert_eq!(crate::double(2), 4);\n\
     \x20       }\n\
     \x20   }\n\
     }\n";

/// The deterministic minimal Cargo package fixture.
#[expect(
    clippy::exhaustive_structs,
    reason = "the fixture description is workspace-internal test support: a new field must break every constructor"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Minimal;

impl Minimal {
    /// Creates the fixture description.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// The fixed file set, as repository-relative path and contents
    /// pairs in install order.
    #[inline]
    #[must_use]
    pub fn files(&self) -> Vec<(&'static str, &'static str)> {
        vec![("Cargo.toml", MANIFEST), ("src/lib.rs", LIBRARY)]
    }

    /// Writes every fixture file into the repository's working tree.
    ///
    /// # Errors
    ///
    /// Returns an error when a fixture file cannot be written.
    #[inline]
    pub fn install(&self, repo: &Repo) -> Result<(), Error> {
        for (relative, contents) in self.files() {
            repo.write_file(relative, contents)?;
        }
        Ok(())
    }
}

impl Default for Minimal {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
/// Minimal-package tests: convention shape and byte-level determinism,
/// grouped by the function under test.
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
mod tests {
    use super::Minimal;
    use crate::scratch::Repo;

    /// The pinned object ID of the committed minimal package; any drift
    /// means the fixture bytes or the harness stopped being deterministic.
    const PACKAGE_OID: &str = "6d82ba3b496363416e1c5a17faf3e0330141bca8";

    mod files {
        use super::Minimal;

        #[test]
        fn emits_the_convention_shaped_package() {
            let files = Minimal::new().files();
            let paths: Vec<&str> = files.iter().map(|&(path, _)| path).collect();
            assert_eq!(paths, ["Cargo.toml", "src/lib.rs"]);
            let &(_, library) = files.last().expect("the file set must not be empty");
            assert_eq!(
                library,
                "//! Fixture library following the adopted test convention.\n\
                 \n\
                 /// Doubles a value.\n\
                 #[must_use]\n\
                 pub fn double(value: u64) -> u64 {\n\
                 \x20   value * 2\n\
                 }\n\
                 \n\
                 #[cfg(test)]\n\
                 mod tests {\n\
                 \x20   mod double {\n\
                 \x20       #[test]\n\
                 \x20       fn doubles_two() {\n\
                 \x20           assert_eq!(crate::double(2), 4);\n\
                 \x20       }\n\
                 \x20   }\n\
                 }\n"
            );
        }
    }

    mod install {
        use super::{Minimal, PACKAGE_OID, Repo};

        #[test]
        fn committed_fixture_reproduces_the_pinned_object_id() {
            let repo = Repo::init().expect("the repository must initialize");
            Minimal::new()
                .install(&repo)
                .expect("the fixture package must install");
            assert_eq!(
                repo.commit_all("Add the fixture package")
                    .expect("the fixture commit must succeed"),
                PACKAGE_OID
            );
        }
    }
}
