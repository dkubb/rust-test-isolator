//! Deterministic Rust source fixtures for the source-mapping spike.
//!
//! Every snippet is a complete top-level chunk with no leading or
//! trailing trivia, so an assembled file has fully predictable byte
//! offsets: the assembly joins snippets with one blank line and ends
//! with one newline. Tests derive expected owned byte spans from the
//! assembly's reported snippet offsets instead of hand-counted
//! literals (PLAN Stage 0.4).

#![expect(
    clippy::implicit_return,
    reason = "the harness uses expression tails for readability"
)]
#![expect(
    clippy::question_mark_used,
    reason = "fallible offset arithmetic is intentionally expressed with `?` for readability"
)]
#![expect(
    clippy::arbitrary_source_item_ordering,
    reason = "items follow the assembly lifecycle from construction to inspection"
)]

use core::ops::Range;

/// A documented, attributed free function.
pub const FREE_FUNCTION: &str = "/// Doubles the value.\n\
     #[must_use]\n\
     pub fn double(value: u64) -> u64 {\n\
     \x20   value * 2\n\
     }";

/// A generic free function with an attribute and a where clause.
pub const GENERIC_FUNCTION: &str = "/// Describes any debuggable item.\n\
     #[inline]\n\
     pub fn describe<T>(item: &T) -> String\n\
     where\n\
     \x20   T: core::fmt::Debug,\n\
     {\n\
     \x20   format!(\"{item:?}\")\n\
     }";

/// Module-level type definitions: two structs and a trait.
pub const TYPE_ITEMS: &str = "pub struct Alpha;\n\
     \n\
     pub struct Beta;\n\
     \n\
     pub trait Speak {\n\
     \x20   fn speak(&self) -> String;\n\
     }";

/// An inherent impl with a documented public method and a private
/// helper method.
pub const ALPHA_IMPL: &str = "impl Alpha {\n\
     \x20   /// Names the alpha.\n\
     \x20   #[must_use]\n\
     \x20   pub fn name(&self) -> &'static str {\n\
     \x20       \"alpha\"\n\
     \x20   }\n\
     \n\
     \x20   fn helper(&self) -> u8 {\n\
     \x20       1\n\
     \x20   }\n\
     }";

/// A second inherent impl whose method name collides with
/// [`ALPHA_IMPL`]'s method.
pub const BETA_IMPL: &str = "impl Beta {\n\
     \x20   /// Names the beta.\n\
     \x20   pub fn name(&self) -> &'static str {\n\
     \x20       \"beta\"\n\
     \x20   }\n\
     }";

/// A trait implementation carrying one method.
pub const SPEAK_IMPL: &str = "impl Speak for Alpha {\n\
     \x20   fn speak(&self) -> String {\n\
     \x20       String::from(\"alpha\")\n\
     \x20   }\n\
     }";

/// A doubly nested module holding one function.
pub const NESTED_MODULE: &str = "pub mod outer {\n\
     \x20   pub mod inner {\n\
     \x20       /// Waves from deep inside.\n\
     \x20       pub fn deep() -> u8 {\n\
     \x20           3\n\
     \x20       }\n\
     \x20   }\n\
     }";

/// A macro definition whose expansion would contain a function.
pub const MACRO_DEFINITION: &str = "macro_rules! make_answer {\n\
     \x20   () => {\n\
     \x20       fn answer() -> u8 {\n\
     \x20           42\n\
     \x20       }\n\
     \x20   };\n\
     }";

/// The invocation of [`MACRO_DEFINITION`]; the generated `answer`
/// function exists only after expansion.
pub const MACRO_INVOCATION: &str = "make_answer!();";

/// Module-level production items: a constant, a type alias, and an
/// import.
pub const MODULE_ITEMS: &str = "pub const LIMIT: u8 = 8;\n\
     \n\
     pub type Pair = (u8, u8);\n\
     \n\
     use core::fmt;";

/// File-level inner attributes; must be the first snippet of a file.
pub const INNER_ATTRIBUTES: &str = "//! Fixture crate documentation.\n\
     #![allow(dead_code)]";

/// A non-documentation line comment: semantically inert trivia.
pub const LINE_COMMENT: &str = "// An inert navigation note.";

/// A function gated on the built-in `unix` configuration name.
pub const CFG_UNIX_FUNCTION: &str = "#[cfg(unix)]\n\
     fn when_unix() -> u8 {\n\
     \x20   1\n\
     }";

/// A function gated on the built-in `windows` configuration name.
pub const CFG_WINDOWS_FUNCTION: &str = "#[cfg(windows)]\n\
     fn when_windows() -> u8 {\n\
     \x20   2\n\
     }";

/// A function gated on a Cargo feature.
pub const CFG_FEATURE_FUNCTION: &str = "#[cfg(feature = \"extra\")]\n\
     fn when_extra() -> u8 {\n\
     \x20   3\n\
     }";

/// A function gated on a custom build-script configuration name that
/// no built-in universe contains.
pub const CFG_CUSTOM_FUNCTION: &str = "#[cfg(has_vendored_ssl)]\n\
     fn when_custom() -> u8 {\n\
     \x20   4\n\
     }";

/// A function gated on a nested `all`/`not` predicate tree.
pub const CFG_TREE_FUNCTION: &str = "#[cfg(all(unix, not(target_os = \"windows\")))]\n\
     fn when_tree() -> u8 {\n\
     \x20   5\n\
     }";

/// A function whose `any` predicate mixes a decisive built-in atom
/// with an unknown custom atom.
pub const CFG_ANY_UNKNOWN_FUNCTION: &str = "#[cfg(any(unix, has_vendored_ssl))]\n\
     fn when_any() -> u8 {\n\
     \x20   6\n\
     }";

/// A function whose `cfg_attr` predicate is a built-in name.
pub const CFG_ATTR_FUNCTION: &str = "#[cfg_attr(unix, must_use)]\n\
     fn when_attr() -> u8 {\n\
     \x20   7\n\
     }";

/// A function whose `cfg_attr` predicate is an unknown custom name.
pub const CFG_ATTR_CUSTOM_FUNCTION: &str = "#[cfg_attr(has_vendored_ssl, must_use)]\n\
     fn when_attr_custom() -> u8 {\n\
     \x20   8\n\
     }";

/// A configuration-gated module whose gate the inner function
/// inherits.
pub const CFG_MODULE: &str = "#[cfg(unix)]\n\
     pub mod gated {\n\
     \x20   /// Reports from inside the gate.\n\
     \x20   pub fn inside() -> u8 {\n\
     \x20       9\n\
     \x20   }\n\
     }";

/// A module gated on a custom configuration name that no built-in
/// universe contains; its inner function inherits the unknown gate.
pub const CFG_CUSTOM_MODULE: &str = "#[cfg(has_vendored_ssl)]\n\
     pub mod vendored {\n\
     \x20   pub fn inside_custom() -> u8 {\n\
     \x20       10\n\
     \x20   }\n\
     }";

/// Two same-named free functions distinguished only by exclusive
/// configuration gates.
pub const CFG_TWINS: &str = "#[cfg(unix)]\n\
     fn twin() -> u8 {\n\
     \x20   1\n\
     }\n\
     \n\
     #[cfg(windows)]\n\
     fn twin() -> u8 {\n\
     \x20   2\n\
     }";

/// Two same-named free functions where one gate is unknown, so
/// neither is provably excluded.
pub const CFG_UNKNOWN_TWINS: &str = "#[cfg(unix)]\n\
     fn spare() -> u8 {\n\
     \x20   1\n\
     }\n\
     \n\
     #[cfg(has_vendored_ssl)]\n\
     fn spare() -> u8 {\n\
     \x20   2\n\
     }";

/// The historical side of a module rename: `api` holds the function.
pub const API_MODULE: &str = "pub mod api {\n\
     \x20   /// Runs the request.\n\
     \x20   pub fn run() -> u8 {\n\
     \x20       11\n\
     \x20   }\n\
     }";

/// The current side of a module rename: `service` holds the same
/// function.
pub const SERVICE_MODULE: &str = "pub mod service {\n\
     \x20   /// Runs the request.\n\
     \x20   pub fn run() -> u8 {\n\
     \x20       11\n\
     \x20   }\n\
     }";

/// Two impl blocks distinguished only by their generic arguments; the
/// rendered owner ignores generics, so their same-named methods carry
/// colliding identities.
pub const GENERIC_ONLY_IMPLS: &str = "pub struct Holder<T> {\n\
     \x20   value: T,\n\
     }\n\
     \n\
     impl Holder<u8> {\n\
     \x20   fn get(&self) -> u8 {\n\
     \x20       12\n\
     \x20   }\n\
     }\n\
     \n\
     impl Holder<u16> {\n\
     \x20   fn get(&self) -> u16 {\n\
     \x20       13\n\
     \x20   }\n\
     }";

/// A conventional gated unit-test module.
pub const TEST_MODULE: &str = "#[cfg(test)]\n\
     mod tests {\n\
     \x20   #[test]\n\
     \x20   fn double_doubles() {\n\
     \x20       assert_eq!(super::double(2), 4);\n\
     \x20   }\n\
     }";

/// An ordered assembly of source snippets with predictable offsets.
///
/// The rendered text joins the snippets with one blank line and ends
/// with one newline, so every snippet's byte offset is a pure function
/// of the snippets before it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Assembly {
    /// The snippets in file order.
    snippets: Vec<&'static str>,
}

impl Assembly {
    /// Creates an empty assembly.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self {
            snippets: Vec::new(),
        }
    }

    /// Appends one snippet and returns the extended assembly.
    #[inline]
    #[must_use]
    pub fn with(mut self, snippet: &'static str) -> Self {
        self.snippets.push(snippet);
        self
    }

    /// Renders the assembled source text.
    #[inline]
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = self.snippets.join("\n\n");
        text.push('\n');
        text
    }

    /// The byte offset where the indexed snippet starts, or `None`
    /// when the index is out of range or the total length overflows.
    #[inline]
    #[must_use]
    pub fn start_of(&self, index: usize) -> Option<usize> {
        let head = self.snippets.get(..index)?;
        head.iter().try_fold(0, |offset: usize, snippet| {
            let advanced = offset.checked_add(snippet.len())?;
            advanced.checked_add(2)
        })
    }

    /// The exact byte span the indexed snippet occupies, or `None`
    /// when the index is out of range or the total length overflows.
    #[inline]
    #[must_use]
    pub fn span_of(&self, index: usize) -> Option<Range<usize>> {
        let start = self.start_of(index)?;
        let snippet = self.snippets.get(index)?;
        let end = start.checked_add(snippet.len())?;
        Some(start..end)
    }
}

#[cfg(test)]
/// Assembly tests: rendered layout and offset arithmetic, grouped by
/// the contract function they exercise.
#[expect(
    clippy::expect_used,
    reason = "tests fail by panicking; the harness reports the message"
)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "tests group by contract function in the order the builder documents them"
)]
#[expect(
    clippy::inline_modules,
    reason = "unit tests live inline with the code under test"
)]
mod tests {
    use super::Assembly;

    mod text {
        use super::Assembly;
        use crate::source::{FREE_FUNCTION, LINE_COMMENT};

        #[test]
        fn joins_snippets_with_one_blank_line_and_a_final_newline() {
            let assembly = Assembly::new().with(LINE_COMMENT).with(FREE_FUNCTION);
            let expected = format!("{LINE_COMMENT}\n\n{FREE_FUNCTION}\n");
            assert_eq!(assembly.text(), expected);
        }

        #[test]
        fn renders_an_empty_assembly_as_one_newline() {
            assert_eq!(Assembly::new().text(), "\n");
        }
    }

    mod start_of {
        use super::Assembly;
        use crate::source::{FREE_FUNCTION, GENERIC_FUNCTION, LINE_COMMENT};

        #[test]
        fn locates_every_snippet_at_its_rendered_position() {
            let assembly = Assembly::new()
                .with(LINE_COMMENT)
                .with(FREE_FUNCTION)
                .with(GENERIC_FUNCTION);
            let text = assembly.text();
            for (index, snippet) in [LINE_COMMENT, FREE_FUNCTION, GENERIC_FUNCTION]
                .iter()
                .enumerate()
            {
                let start = assembly.start_of(index).expect("index must be in range");
                let found = text.find(snippet).expect("snippet must appear");
                assert_eq!(start, found, "offset mismatch for snippet {index}");
            }
        }

        #[test]
        fn refuses_an_out_of_range_index() {
            let assembly = Assembly::new().with(LINE_COMMENT);
            assert_eq!(assembly.start_of(2), None);
        }
    }

    mod span_of {
        use super::Assembly;
        use crate::source::{FREE_FUNCTION, LINE_COMMENT};

        #[test]
        fn covers_exactly_the_snippet_bytes() {
            let assembly = Assembly::new().with(LINE_COMMENT).with(FREE_FUNCTION);
            let text = assembly.text();
            let span = assembly.span_of(1).expect("index must be in range");
            assert_eq!(text.get(span), Some(FREE_FUNCTION));
        }

        #[test]
        fn refuses_an_out_of_range_index() {
            let assembly = Assembly::new();
            assert_eq!(assembly.span_of(0), None);
        }
    }
}
