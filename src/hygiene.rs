//! `verus_syn`-based structural hygiene guards over workspace Rust and Verus sources.
#![expect(
    clippy::expect_used,
    reason = "hygiene guards fail the test immediately when workspace sources cannot be read or parsed"
)]

use crate::parser::parse_file;
use std::fs;
use std::path::{Path, PathBuf};
use verus_syn::ext::IdentExt as _;
use verus_syn::parse::Parser as _;
use verus_syn::punctuated::Punctuated;
use verus_syn::spanned::Spanned as _;
use verus_syn::visit::{self, Visit};
use verus_syn::{Attribute, Block, File, Item, ItemMacro, ItemMod, Meta, Stmt, StmtMacro, Token};

/// Visitor recording one-based line numbers of any `#[non_exhaustive]` attribute.
struct NonExhaustiveFinder {
    /// One-based line numbers where a forbidden attribute was found.
    lines: Vec<usize>,
}

impl NonExhaustiveFinder {
    /// Check whether a parsed attribute metadata tree names `non_exhaustive`,
    /// directly or inside nested `cfg_attr(...)` lists.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "matching borrowed syn Meta trees uses Rust match ergonomics"
    )]
    fn meta_forbids_exhaustive(meta: &Meta) -> bool {
        let is_ident = |path: &verus_syn::Path, expected: &str| {
            path.segments
                .last()
                .is_some_and(|segment| segment.ident.unraw() == expected)
        };
        match meta {
            Meta::Path(path) => is_ident(path, "non_exhaustive"),
            Meta::List(list) if is_ident(&list.path, "non_exhaustive") => true,
            Meta::List(list) if is_ident(&list.path, "cfg_attr") => {
                let parser = Punctuated::<Meta, Token![,]>::parse_terminated;
                parser
                    .parse2(list.tokens.clone())
                    .is_ok_and(|entries| entries.iter().skip(1).any(Self::meta_forbids_exhaustive))
            }
            Meta::List(_) | Meta::NameValue(_) => false,
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "only attribute and verus macro nodes require custom traversal"
)]
impl<'ast> Visit<'ast> for NonExhaustiveFinder {
    fn visit_attribute(&mut self, i: &'ast Attribute) {
        if Self::meta_forbids_exhaustive(&i.meta) {
            self.lines.push(i.span().start().line);
        }
        visit::visit_attribute(self, i);
    }

    fn visit_item_macro(&mut self, i: &'ast ItemMacro) {
        if is_verus_macro_path(&i.mac.path)
            && let Ok(inner) = verus_syn::parse2::<File>(i.mac.tokens.clone())
        {
            self.visit_file(&inner);
        }
        visit::visit_item_macro(self, i);
    }
}

/// Visitor recording one-based start lines of sibling inline `mod` blocks
/// that are not separated from the preceding sibling inline `mod` by at least
/// one blank (whitespace-only) source line outside any block comment.
///
/// The checked gap spans strictly between the closing `}` of the preceding
/// inline `mod` and the earliest start line of the following inline `mod`
/// (`ItemMod::span().start().line`, which includes leading outer attributes,
/// `///`/`/**` doc comments, visibility, `unsafe`, and `mod`, while excluding
/// inner `#![...]`/`//!` attributes). Plain `//` comments and nested
/// `/* ... */` block comments do not satisfy the guard unless at least one
/// blank line appears in the gap at block-comment nesting depth zero.
///
/// Item- and statement-position `verus!` wrappers are intentionally matched by
/// their final path segment (`verus`), including bare and outer-attributed
/// invocations, and fail closed if a matched wrapper body fails to parse.
struct SiblingModSpacingFinder<'src> {
    /// Original source lines indexed zero-based (`line_number - 1`).
    source_lines: Vec<&'src str>,
    /// One-based line numbers where an unseparated sibling inline `mod` begins.
    violations: Vec<usize>,
}

impl SiblingModSpacingFinder<'_> {
    /// Advance Rust's nested `/* ... */` block-comment depth across `chars`,
    /// stopping at a `//` line comment when outside any block comment.
    fn advance_block_comment_depth(chars: impl Iterator<Item = char>, mut depth: usize) -> usize {
        let mut iter = chars.peekable();
        while let Some(current) = iter.next() {
            if depth == 0 && current == '/' && iter.peek() == Some(&'/') {
                break;
            }
            if current == '/' && iter.peek() == Some(&'*') {
                iter.next();
                depth = depth
                    .checked_add(1)
                    .expect("block comment nesting depth overflow");
            } else if depth > 0 && current == '*' && iter.peek() == Some(&'/') {
                iter.next();
                depth = depth
                    .checked_sub(1)
                    .expect("block comment nesting depth underflow");
            } else {
                // Other characters do not change block-comment nesting depth.
            }
        }
        depth
    }

    /// Record a violation if two adjacent sibling inline `mod` items lack a
    /// separating blank line outside block comments between the first closing
    /// `}` and the second start.
    fn check_inline_mod_pair(&mut self, previous: &ItemMod, following: &ItemMod) {
        let (Some(previous_content), Some(_)) =
            (previous.content.as_ref(), following.content.as_ref())
        else {
            return;
        };
        let close_end = previous_content.0.span.close().end();
        let previous_end_line = close_end.line;
        let following_start_line = following.span().start().line;
        let mut depth = previous_end_line
            .checked_sub(1)
            .and_then(|index| self.source_lines.get(index))
            .map_or(0, |line| {
                Self::advance_block_comment_depth(line.chars().skip(close_end.column), 0)
            });
        let mut has_blank_line = false;
        if let Some(gap) = following_start_line
            .checked_sub(1)
            .and_then(|gap_end| self.source_lines.get(previous_end_line..gap_end))
        {
            for line in gap {
                if depth == 0 && line.trim().is_empty() {
                    has_blank_line = true;
                    break;
                }
                depth = Self::advance_block_comment_depth(line.chars(), depth);
            }
        }
        if !has_blank_line {
            self.violations.push(following_start_line);
        }
    }

    /// Check every adjacent pair of sibling items for unseparated inline `mod` blocks.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "matching borrowed Item slices uses Rust match ergonomics"
    )]
    fn check_items(&mut self, items: &[Item]) {
        for pair in items.windows(2) {
            if let [Item::Mod(previous), Item::Mod(following)] = pair {
                self.check_inline_mod_pair(previous, following);
            }
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "only item-bearing containers require sibling inline mod checks"
)]
impl<'ast> Visit<'ast> for SiblingModSpacingFinder<'_> {
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "matching borrowed Stmt slices uses Rust match ergonomics"
    )]
    fn visit_block(&mut self, i: &'ast Block) {
        for pair in i.stmts.windows(2) {
            if let [
                Stmt::Item(Item::Mod(previous)),
                Stmt::Item(Item::Mod(following)),
            ] = pair
            {
                self.check_inline_mod_pair(previous, following);
            }
        }
        visit::visit_block(self, i);
    }

    fn visit_file(&mut self, i: &'ast File) {
        self.check_items(&i.items);
        visit::visit_file(self, i);
    }

    fn visit_item_macro(&mut self, i: &'ast ItemMacro) {
        if i.ident.is_none() && is_verus_macro_path(&i.mac.path) {
            let inner =
                verus_syn::parse2::<File>(i.mac.tokens.clone()).expect("verus! wrapper must parse");
            self.visit_file(&inner);
        }
        visit::visit_item_macro(self, i);
    }

    fn visit_item_mod(&mut self, i: &'ast ItemMod) {
        if let Some(content) = i.content.as_ref() {
            self.check_items(&content.1);
        }
        visit::visit_item_mod(self, i);
    }

    fn visit_stmt_macro(&mut self, i: &'ast StmtMacro) {
        if is_verus_macro_path(&i.mac.path) {
            let inner =
                verus_syn::parse2::<File>(i.mac.tokens.clone()).expect("verus! wrapper must parse");
            self.visit_file(&inner);
        }
        visit::visit_stmt_macro(self, i);
    }
}

/// Recursively collect every `.rs` source file under `dir` in deterministic sorted order.
fn collect_rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read source directory")
        .map(|entry| entry.expect("directory entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rust_sources(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        } else {
            // Non-Rust files are outside syntax hygiene checks.
        }
    }
}

/// Parse `source` (ordinary Rust or Verus) and return one-based line numbers of every
/// `#[non_exhaustive]` or `#[cfg_attr(..., non_exhaustive)]` attribute.
fn find_non_exhaustive_lines(source: &str) -> Vec<usize> {
    let parsed = parse_file(source).expect("workspace source must parse");
    let mut finder = NonExhaustiveFinder { lines: Vec::new() };
    finder.visit_file(&parsed);
    finder.lines
}

/// Parse `source` (ordinary Rust or Verus) and return sorted one-based start
/// line numbers of every sibling inline `mod` block not separated from the
/// preceding sibling inline `mod` by at least one blank line outside block comments.
fn find_unseparated_sibling_mod_lines(source: &str) -> Vec<usize> {
    let parsed = parse_file(source).expect("workspace source must parse");
    let mut finder = SiblingModSpacingFinder {
        source_lines: source.lines().collect(),
        violations: Vec::new(),
    };
    finder.visit_file(&parsed);
    finder.violations.sort_unstable();
    finder.violations
}

/// Return whether a macro path's final segment names `verus`.
fn is_verus_macro_path(path: &verus_syn::Path) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| segment.ident.unraw() == "verus")
}

#[test]
fn accepts_separated_and_non_sibling_inline_mods() {
    let clean = concat!(
        "mod external_a;\n",
        "mod external_b;\n",
        "\n",
        "mod first {\n",
        "    mod nested_a {}\n",
        "\n",
        "    /// Documented nested sibling.\n",
        "    mod nested_b {}\n",
        "}\n",
        "\n",
        "/// Leading doc comment separated by a blank line.\n",
        "#[cfg(test)]\n",
        "pub(crate) mod second {\n",
        "    #![allow(dead_code)]\n",
        "}\n",
        "   \n",
        "// Plain comment preceded by a whitespace-only blank line.\n",
        "mod third {}\n",
        "// Plain comment followed by a blank line.\n",
        "\n",
        "mod fourth {} // /* line comment hides block-comment opener\n",
        "\n",
        "mod fifth {}\n",
        "/* single-line block comment */\n",
        "\n",
        "mod sixth {}\n",
        "\n",
        "/* paragraph 1\n",
        "\n",
        "paragraph 2 */\n",
        "mod seventh {}\n",
        "fn separator() {\n",
        "    vstd::prelude::verus! {\n",
        "        mod stmt_a {}\n",
        "\n",
        "        mod stmt_b {}\n",
        "    }\n",
        "}\n",
        "mod eighth {}\n",
        "mod external_sep;\n",
        "mod ninth {}\n",
        "const FIXTURE: &str = \"mod fake_a {}\\nmod fake_b {}\";\n",
        "vstd::prelude::verus! {\n",
        "    mod verus_a {}\n",
        "\n",
        "    mod verus_b {}\n",
        "}\n",
    );
    assert_eq!(
        find_unseparated_sibling_mod_lines(clean),
        Vec::<usize>::new()
    );

    let crlf_clean = "mod alpha {\r\n}\r\n\r\nmod beta {\r\n}\r\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(crlf_clean),
        Vec::<usize>::new()
    );

    let line_comment_inside_block_comment = "mod alpha {\n}\n/* // */\n\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(line_comment_inside_block_comment),
        Vec::<usize>::new()
    );

    let utf8_before_line_comment =
        "mod a { const S: &str = \"\u{65e5}\u{65e5}\u{65e5}/*\"; } //\n\nmod b {}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(utf8_before_line_comment),
        Vec::<usize>::new()
    );
}

#[test]
fn detects_non_exhaustive_across_ordinary_cfg_attr_and_verus_blocks() {
    let clean = r##"
        pub enum Status { Open, Closed }
        pub struct Config { pub jobs: usize }
        const FIXTURE: &str = "#[non_exhaustive]";
        // #[non_exhaustive]
        vstd::prelude::verus! {
            pub struct Verified { pub low: usize, pub high: usize }
        }
    "##;
    assert_eq!(find_non_exhaustive_lines(clean), Vec::<usize>::new());

    let plain_enum = "\n#[non_exhaustive]\npub enum Status { Open }\n";
    assert_eq!(find_non_exhaustive_lines(plain_enum), vec![2]);

    let plain_struct = "#[non_exhaustive]\npub struct Config { pub jobs: usize }\n";
    assert_eq!(find_non_exhaustive_lines(plain_struct), vec![1]);

    let variant = "pub enum Event {\n    #[non_exhaustive]\n    Updated { id: u64 },\n}\n";
    assert_eq!(find_non_exhaustive_lines(variant), vec![2]);

    let cfg_attr = "#[cfg_attr(all(), non_exhaustive)]\npub enum Cond { One }\n";
    assert_eq!(find_non_exhaustive_lines(cfg_attr), vec![1]);

    let nested_cfg_attr =
        "#[cfg_attr(unix, derive(Debug), cfg_attr(all(), non_exhaustive))]\npub struct S;\n";
    assert_eq!(find_non_exhaustive_lines(nested_cfg_attr), vec![1]);

    let inside_verus = "vstd::prelude::verus! {\n    #[non_exhaustive]\n    pub enum Hidden { A }\n}\nverin::verus! {\n    #[cfg_attr(all(), non_exhaustive)]\n    pub struct Guarded;\n}\n";
    assert_eq!(find_non_exhaustive_lines(inside_verus), vec![2, 6]);
}

#[test]
fn detects_unseparated_sibling_mods_across_bare_crlf_and_visibility_forms() {
    let bare_adjacent = "mod alpha {\n}\nmod beta {\n}\n";
    assert_eq!(find_unseparated_sibling_mod_lines(bare_adjacent), vec![3]);

    let same_line = "mod alpha {} mod beta {}\n";
    assert_eq!(find_unseparated_sibling_mod_lines(same_line), vec![1]);

    let crlf_adjacent = "mod alpha {\r\n}\r\nmod beta {\r\n}\r\n";
    assert_eq!(find_unseparated_sibling_mod_lines(crlf_adjacent), vec![3]);

    let blank_inside_previous = concat!(
        "mod alpha {\n",
        "    fn first() {}\n",
        "\n",
        "    fn second() {}\n",
        "}\n",
        "mod beta {}\n",
    );
    assert_eq!(
        find_unseparated_sibling_mod_lines(blank_inside_previous),
        vec![6]
    );

    let multiline_pub = "mod alpha {}\npub\n\nmod beta {}\n";
    assert_eq!(find_unseparated_sibling_mod_lines(multiline_pub), vec![2]);

    let multiline_pub_crate = "mod alpha {}\npub(crate)\n\nmod beta {}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(multiline_pub_crate),
        vec![2]
    );
}

#[test]
fn detects_unseparated_sibling_mods_in_nested_scopes_and_verus_wrappers() {
    let nested = concat!(
        "mod outer {\n",
        "    mod inner_a {\n",
        "        mod leaf_a {}\n",
        "        mod leaf_b {}\n",
        "    }\n",
        "    #[expect(dead_code, reason = \"fixture\")]\n",
        "    mod inner_b {}\n",
        "}\n",
        "pub(crate) mod sibling {}\n",
    );
    assert_eq!(find_unseparated_sibling_mod_lines(nested), vec![4, 6, 9]);

    let inside_verus_items = concat!(
        "verus! {\n",
        "    mod bare_a {}\n",
        "    mod bare_b {}\n",
        "}\n",
        "#[cfg(test)]\n",
        "::vstd::prelude::verus! {\n",
        "    mod one {}\n",
        "    mod two {}\n",
        "}\n",
        "verin::verus! {\n",
        "    mod three {}\n",
        "    /// Doc inside verin::verus.\n",
        "    mod four {}\n",
        "}\n",
    );
    assert_eq!(
        find_unseparated_sibling_mod_lines(inside_verus_items),
        vec![3, 8, 12]
    );

    let inside_fn_and_contextual_keyword = concat!(
        "fn holder() {\n",
        "    let tracked = 1;\n",
        "    let _ = tracked;\n",
        "    mod local_a {}\n",
        "    mod local_b {}\n",
        "}\n",
    );
    assert_eq!(
        find_unseparated_sibling_mod_lines(inside_fn_and_contextual_keyword),
        vec![5]
    );

    let nested_block = concat!(
        "fn holder() {\n",
        "    {\n",
        "        mod block_a {}\n",
        "        mod block_b {}\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(find_unseparated_sibling_mod_lines(nested_block), vec![4]);

    let stmt_verus = concat!(
        "fn holder() {\n",
        "    #[cfg(test)]\n",
        "    ::vstd::prelude::verus! {\n",
        "        mod stmt_a {}\n",
        "        mod stmt_b {}\n",
        "    }\n",
        "    verus! {\n",
        "        mod stmt_c {}\n",
        "        mod stmt_d {}\n",
        "    }\n",
        "}\n",
    );
    assert_eq!(find_unseparated_sibling_mod_lines(stmt_verus), vec![5, 9]);
}

#[test]
fn detects_unseparated_sibling_mods_with_comments_and_attributes() {
    let doc_commented = "mod alpha {\n}\n/// Doc line 1.\n/// Doc line 2.\nmod beta {\n}\n";
    assert_eq!(find_unseparated_sibling_mod_lines(doc_commented), vec![3]);

    let block_doc = "mod alpha {\n}\n/**\n * Block doc.\n */\nmod beta {\n}\n";
    assert_eq!(find_unseparated_sibling_mod_lines(block_doc), vec![3]);

    let attr_prefixed = concat!(
        "mod alpha {\n",
        "}\n",
        "#[cfg_attr(\n",
        "    all(),\n",
        "    allow(dead_code),\n",
        ")]\n",
        "pub mod beta {\n",
        "    #![allow(unused)]\n",
        "}\n",
    );
    assert_eq!(find_unseparated_sibling_mod_lines(attr_prefixed), vec![3]);

    let blank_after_attr_not_before = "mod alpha {\n}\n#[cfg(test)]\n\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(blank_after_attr_not_before),
        vec![3]
    );

    let plain_comment_without_blank_line =
        "mod alpha {\n}\n// comment without blank line\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(plain_comment_without_blank_line),
        vec![4]
    );

    let single_line_block_comment = "mod alpha {\n}\n/* single-line */\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(single_line_block_comment),
        vec![4]
    );

    let blank_inside_block_comment =
        "mod alpha {\n}\n/* paragraph 1\n\nparagraph 2 */\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(blank_inside_block_comment),
        vec![6]
    );

    let same_line_block_comment = "mod alpha {} /*\n\n*/ mod beta {}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(same_line_block_comment),
        vec![3]
    );

    let nested_block_comment = "mod alpha {\n}\n/* /*\n\n*/ */\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(nested_block_comment),
        vec![6]
    );

    let partial_nested_close = "mod alpha {\n}\n/* /* inner */\n\n*/\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(partial_nested_close),
        vec![6]
    );

    let overlapping_opener = "mod alpha {\n}\n/*/\n\n*/\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(overlapping_opener),
        vec![6]
    );

    let overlapping_closer = "mod alpha {\n}\n/* a *//*\n\n*/\nmod beta {\n}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(overlapping_closer),
        vec![6]
    );

    let utf8_before_block_comment =
        "mod a { /* \u{20ac}\u{20ac}\u{20ac} */ } /*\n\n*/ mod beta {}\n";
    assert_eq!(
        find_unseparated_sibling_mod_lines(utf8_before_block_comment),
        vec![3]
    );
}

#[test]
#[should_panic(expected = "verus! wrapper must parse")]
fn rejects_unparseable_verus_item_wrapper() {
    drop(find_unseparated_sibling_mod_lines(
        "vstd::prelude::verus! { fn }\n",
    ));
}

#[test]
#[should_panic(expected = "verus! wrapper must parse")]
fn rejects_unparseable_verus_stmt_wrapper() {
    drop(find_unseparated_sibling_mod_lines(
        "fn holder() { vstd::prelude::verus! { fn } }\n",
    ));
}

#[test]
fn workspace_sources_forbid_non_exhaustive() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_sources(&root.join("src"), &mut files);
    assert!(!files.is_empty(), "expected workspace Rust sources");

    let mut violations = Vec::new();
    for path in files {
        let source = fs::read_to_string(&path).expect("read Rust source");
        for line in find_non_exhaustive_lines(&source) {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            violations.push(format!("{}:{line}", relative.display()));
        }
    }
    assert!(
        violations.is_empty(),
        "forbidden #[non_exhaustive] attributes found: {}",
        violations.join(", ")
    );
}

#[test]
fn workspace_sources_separate_sibling_inline_mods() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_rust_sources(&root.join("src"), &mut files);
    assert!(!files.is_empty(), "expected workspace Rust sources");

    let mut violations = Vec::new();
    for path in files {
        let source = fs::read_to_string(&path).expect("read Rust source");
        for line in find_unseparated_sibling_mod_lines(&source) {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            violations.push(format!("{}:{line}", relative.display()));
        }
    }
    assert!(
        violations.is_empty(),
        "unseparated sibling inline mod blocks found ({}): {}",
        violations.len(),
        violations.join(", ")
    );
}

#[cfg(test)]
mod tests {
    mod non_exhaustive_finder {
        mod visit {
            mod visit_attribute {
                use crate::hygiene::{NonExhaustiveFinder, find_non_exhaustive_lines};
                use crate::parser::parse_file;
                use verus_syn::visit::Visit as _;

                #[test]
                fn records_path_list_and_nested_cfg_attr_non_exhaustive_lines() {
                    let source = "\
#[derive(Debug)]
#[non_exhaustive]
pub enum Direct { A }
#[non_exhaustive(reason)]
pub struct ListForm;
#[cfg_attr(unix, cfg_attr(all(), r#non_exhaustive))]
pub struct Nested;
#[cfg_attr(all(), derive(Clone))]
pub struct Clean;
";
                    let parsed = parse_file(source).expect("fixture parses");
                    let mut finder = NonExhaustiveFinder { lines: Vec::new() };
                    finder.visit_file(&parsed);
                    assert_eq!(finder.lines, vec![2, 4, 6]);
                    assert_eq!(find_non_exhaustive_lines(source), vec![2, 4, 6]);
                }
            }

            mod visit_item_macro {
                use crate::hygiene::{NonExhaustiveFinder, find_non_exhaustive_lines};
                use crate::parser::parse_file;
                use verus_syn::visit::Visit as _;

                #[test]
                fn inspects_verus_macros_and_ignores_other_or_unparseable_macros() {
                    let source = "\
other_macro! {
    #[non_exhaustive]
    pub struct Ignored;
}
verus! { fn }
verus! {
    #[non_exhaustive]
    pub struct Caught;
}
";
                    let parsed = parse_file(source).expect("fixture parses");
                    let mut finder = NonExhaustiveFinder { lines: Vec::new() };
                    finder.visit_file(&parsed);
                    assert_eq!(finder.lines, vec![7]);
                    assert_eq!(find_non_exhaustive_lines(source), vec![7]);
                }
            }
        }
    }

    mod sibling_mod_spacing_finder {
        mod visit {
            mod visit_block {
                use crate::hygiene::find_unseparated_sibling_mod_lines;

                #[test]
                fn detects_unseparated_and_nested_block_mods_and_ignores_external_or_non_mod_stmts()
                {
                    let source = concat!(
                        "fn holder() {\n",
                        "    mod ext_a;\n",
                        "    mod ext_b;\n",
                        "    mod alpha {}\n",
                        "    let _ = 1;\n",
                        "    mod beta {}\n",
                        "    mod gamma {}\n",
                        "    {\n",
                        "        mod inner_a {}\n",
                        "        mod inner_b {}\n",
                        "    }\n",
                        "}\n",
                    );
                    assert_eq!(find_unseparated_sibling_mod_lines(source), vec![7, 10]);

                    let separated = "fn holder() {\n    mod alpha {}\n\n    mod beta {}\n}\n";
                    assert_eq!(
                        find_unseparated_sibling_mod_lines(separated),
                        Vec::<usize>::new()
                    );
                }
            }

            mod visit_file {
                use crate::hygiene::find_unseparated_sibling_mod_lines;

                #[test]
                fn detects_top_level_and_nested_mods_ignoring_external_and_non_mod_items() {
                    let source = concat!(
                        "mod ext_a;\n",
                        "mod ext_b;\n",
                        "mod alpha {}\n",
                        "fn sep() {}\n",
                        "mod beta {}\n",
                        "/*\n\n*/\n",
                        "mod gamma {\n",
                        "    mod nested_a {}\n",
                        "    mod nested_b {}\n",
                        "}\n",
                    );
                    assert_eq!(find_unseparated_sibling_mod_lines(source), vec![9, 11]);

                    let separated = "mod alpha {}\n\nmod beta {}\n";
                    assert_eq!(
                        find_unseparated_sibling_mod_lines(separated),
                        Vec::<usize>::new()
                    );
                }
            }

            mod visit_item_macro {
                use crate::hygiene::find_unseparated_sibling_mod_lines;

                #[test]
                fn checks_unnamed_verus_item_macros_and_ignores_named_and_other_macros() {
                    let source = concat!(
                        "macro_rules! verus { () => {}; }\n",
                        "verus! named {\n",
                        "    mod named_a {}\n",
                        "    mod named_b {}\n",
                        "}\n",
                        "other! {\n",
                        "    mod ignored_a {}\n",
                        "    mod ignored_b {}\n",
                        "}\n",
                        "verus! {\n",
                        "    mod alpha {}\n",
                        "    mod beta {}\n",
                        "}\n",
                    );
                    assert_eq!(find_unseparated_sibling_mod_lines(source), vec![12]);
                }
            }

            mod visit_item_mod {
                use crate::hygiene::find_unseparated_sibling_mod_lines;

                #[test]
                fn checks_nested_inline_mods_and_ignores_external_and_non_mod_items() {
                    let source = concat!(
                        "mod external_root;\n",
                        "mod outer {\n",
                        "    mod external_child;\n",
                        "    mod first {}\n",
                        "    fn sep() {}\n",
                        "    mod second {}\n",
                        "    mod third {\n",
                        "        mod leaf_a {}\n",
                        "        mod leaf_b {}\n",
                        "    }\n",
                        "}\n",
                    );
                    assert_eq!(find_unseparated_sibling_mod_lines(source), vec![7, 9]);

                    let separated = "mod outer {\n    mod alpha {}\n\n    mod beta {}\n}\n";
                    assert_eq!(
                        find_unseparated_sibling_mod_lines(separated),
                        Vec::<usize>::new()
                    );
                }
            }

            mod visit_stmt_macro {
                use crate::hygiene::find_unseparated_sibling_mod_lines;

                #[test]
                fn checks_verus_stmt_macros_and_ignores_other_stmt_macros() {
                    let source = concat!(
                        "fn holder() {\n",
                        "    println!(\"x\");\n",
                        "    other! {\n",
                        "        mod ignored_a {}\n",
                        "        mod ignored_b {}\n",
                        "    }\n",
                        "    verus! {\n",
                        "        mod alpha {}\n",
                        "        mod beta {}\n",
                        "    }\n",
                        "}\n",
                    );
                    assert_eq!(find_unseparated_sibling_mod_lines(source), vec![9]);

                    let separated = "fn holder() {\n    verus! {\n        mod alpha {}\n\n        mod beta {}\n    }\n}\n";
                    assert_eq!(
                        find_unseparated_sibling_mod_lines(separated),
                        Vec::<usize>::new()
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    mod non_exhaustive_finder {
        mod visit {
            mod visit_attribute {
                use crate::hygiene::find_non_exhaustive_lines;
                use proptest::prelude::*;
                use proptest::sample::select;
                use proptest::test_runner::Config;

                const ZERO: usize = 0;
                const SIX: usize = 6;

                proptest! {
                    #![proptest_config(Config::with_cases(32))]
                    #[test]
                    fn reports_exact_one_based_line_for_generated_prefix_and_attr_form(
                        blank_lines in ZERO..SIX,
                        ident in "Item[a-z]{1,8}",
                        attr in select(&[
                            "#[non_exhaustive]",
                            "#[non_exhaustive(reason)]",
                            "#[cfg_attr(all(), non_exhaustive)]",
                        ]),
                    ) {
                        let prefix = "\n".repeat(blank_lines);
                        let source = format!(
                            "{prefix}#[derive(Debug)]\n{attr}\npub struct {ident};\n#[cfg_attr(all(), derive(Clone))]\npub struct Clean{ident};\n"
                        );
                        let expected_line = blank_lines.checked_add(2).expect("bounded line");
                        prop_assert_eq!(find_non_exhaustive_lines(&source), vec![expected_line]);
                    }
                }
            }

            mod visit_item_macro {
                use crate::hygiene::find_non_exhaustive_lines;
                use proptest::prelude::*;
                use proptest::sample::select;
                use proptest::test_runner::Config;

                const ZERO: usize = 0;
                const SIX: usize = 6;

                proptest! {
                    #![proptest_config(Config::with_cases(32))]
                    #[test]
                    fn detects_non_exhaustive_inside_verus_macros(
                        blank_lines in ZERO..SIX,
                        ident in "Item[a-z]{1,8}",
                        wrapper in select(&["verus", "vstd::prelude::verus", "verin::verus"]),
                    ) {
                        let prefix = "\n".repeat(blank_lines);
                        let source = format!(
                            "{prefix}{wrapper}! {{ fn }}\n{wrapper}! {{\n    #[non_exhaustive]\n    pub struct {ident};\n}}\n"
                        );
                        let expected_line = blank_lines.checked_add(3).expect("bounded line");
                        prop_assert_eq!(find_non_exhaustive_lines(&source), vec![expected_line]);
                    }

                    #[test]
                    fn ignores_non_verus_macros(
                        blank_lines in ZERO..SIX,
                        ident in "Item[a-z]{1,8}",
                        wrapper in "other_[a-z]{1,6}",
                    ) {
                        let prefix = "\n".repeat(blank_lines);
                        let source = format!(
                            "{prefix}{wrapper}! {{\n    #[non_exhaustive]\n    pub struct {ident};\n}}\n"
                        );
                        prop_assert_eq!(find_non_exhaustive_lines(&source), Vec::<usize>::new());
                    }
                }
            }
        }
    }

    mod sibling_mod_spacing_finder {
        mod visit {
            mod visit_block {
                use crate::hygiene::find_unseparated_sibling_mod_lines;
                use proptest::prelude::*;
                use proptest::test_runner::Config;

                const ZERO: usize = 0;
                const FIVE: usize = 5;

                proptest! {
                    #![proptest_config(Config::with_cases(24))]
                    #[test]
                    fn flags_unseparated_and_nested_block_mods_ignoring_non_mod_stmts(
                        lead in ZERO..FIVE,
                        first in "mod_[a-z]{1,6}",
                        second in "mod_[a-z]{1,6}",
                    ) {
                        let prefix = "\n".repeat(lead);
                        let bad = format!(
                            "{prefix}fn holder() {{\n    mod ext;\n    mod {first} {{}}\n    let _ = 1;\n    mod {second} {{}}\n    mod third {{}}\n    {{\n        mod inner_a {{}}\n        mod inner_b {{}}\n    }}\n}}\n"
                        );
                        let first_violation = lead.checked_add(6).expect("bounded line");
                        let nested_violation = lead.checked_add(9).expect("bounded line");
                        prop_assert_eq!(
                            find_unseparated_sibling_mod_lines(&bad),
                            vec![first_violation, nested_violation]
                        );
                        let good = format!(
                            "{prefix}fn holder() {{\n    mod ext;\n    mod {first} {{}}\n\n    mod {second} {{}}\n}}\n"
                        );
                        prop_assert_eq!(find_unseparated_sibling_mod_lines(&good), Vec::<usize>::new());
                    }
                }
            }

            mod visit_file {
                use crate::hygiene::find_unseparated_sibling_mod_lines;
                use proptest::prelude::*;
                use proptest::test_runner::Config;

                const ZERO: usize = 0;
                const FIVE: usize = 5;

                proptest! {
                    #![proptest_config(Config::with_cases(24))]
                    #[test]
                    fn flags_top_level_and_nested_file_mods_ignoring_external_and_non_mod_items(
                        lead in ZERO..FIVE,
                        first in "mod_[a-z]{1,6}",
                        second in "mod_[a-z]{1,6}",
                    ) {
                        let prefix = "\n".repeat(lead);
                        let bad = format!(
                            "{prefix}mod ext;\nmod {first} {{}}\nfn sep() {{}}\nmod {second} {{}}\nmod third {{\n    mod inner_a {{}}\n    mod inner_b {{}}\n}}\n"
                        );
                        let top_violation = lead.checked_add(5).expect("bounded line");
                        let nested_violation = lead.checked_add(7).expect("bounded line");
                        prop_assert_eq!(
                            find_unseparated_sibling_mod_lines(&bad),
                            vec![top_violation, nested_violation]
                        );
                        let good = format!(
                            "{prefix}mod ext;\nmod {first} {{}}\n\nmod {second} {{}}\n"
                        );
                        prop_assert_eq!(find_unseparated_sibling_mod_lines(&good), Vec::<usize>::new());
                    }
                }
            }

            mod visit_item_macro {
                use crate::hygiene::find_unseparated_sibling_mod_lines;
                use proptest::prelude::*;
                use proptest::test_runner::Config;

                const ZERO: usize = 0;
                const FIVE: usize = 5;

                proptest! {
                    #![proptest_config(Config::with_cases(24))]
                    #[test]
                    fn flags_unnamed_verus_item_macros_and_ignores_named_and_other_macros(
                        lead in ZERO..FIVE,
                        first in "mod_[a-z]{1,6}",
                        second in "mod_[a-z]{1,6}",
                        other in "other_[a-z]{1,6}",
                    ) {
                        let prefix = "\n".repeat(lead);
                        let bad = format!(
                            "{prefix}macro_rules! verus {{ () => {{}}; }}\nverus! named {{\n    mod {first} {{}}\n    mod {second} {{}}\n}}\n{other}! {{\n    mod {first} {{}}\n    mod {second} {{}}\n}}\nverus! {{\n    mod {first} {{}}\n    mod {second} {{}}\n}}\n"
                        );
                        let expected = lead.checked_add(12).expect("bounded line");
                        prop_assert_eq!(find_unseparated_sibling_mod_lines(&bad), vec![expected]);
                        let good = format!(
                            "{prefix}verus! {{\n    mod {first} {{}}\n\n    mod {second} {{}}\n}}\n"
                        );
                        prop_assert_eq!(find_unseparated_sibling_mod_lines(&good), Vec::<usize>::new());
                    }
                }
            }

            mod visit_item_mod {
                use crate::hygiene::find_unseparated_sibling_mod_lines;
                use proptest::prelude::*;
                use proptest::test_runner::Config;

                const ZERO: usize = 0;
                const FIVE: usize = 5;

                proptest! {
                    #![proptest_config(Config::with_cases(24))]
                    #[test]
                    fn flags_nested_inline_mods_and_ignores_external_and_non_mod_items(
                        lead in ZERO..FIVE,
                        outer in "outer_[a-z]{1,5}",
                        first in "mod_[a-z]{1,6}",
                        second in "mod_[a-z]{1,6}",
                    ) {
                        let prefix = "\n".repeat(lead);
                        let bad = format!(
                            "{prefix}mod ext_root;\nmod {outer} {{\n    mod ext_child;\n    mod {first} {{}}\n    fn sep() {{}}\n    mod {second} {{}}\n    mod third {{\n        mod leaf_a {{}}\n        mod leaf_b {{}}\n    }}\n}}\n"
                        );
                        let outer_violation = lead.checked_add(7).expect("bounded line");
                        let inner_violation = lead.checked_add(9).expect("bounded line");
                        prop_assert_eq!(
                            find_unseparated_sibling_mod_lines(&bad),
                            vec![outer_violation, inner_violation]
                        );
                        let good = format!(
                            "{prefix}mod ext_root;\nmod {outer} {{\n    mod {first} {{}}\n\n    mod {second} {{}}\n}}\n"
                        );
                        prop_assert_eq!(find_unseparated_sibling_mod_lines(&good), Vec::<usize>::new());
                    }
                }
            }

            mod visit_stmt_macro {
                use crate::hygiene::find_unseparated_sibling_mod_lines;
                use proptest::prelude::*;
                use proptest::test_runner::Config;

                const ZERO: usize = 0;
                const FIVE: usize = 5;

                proptest! {
                    #![proptest_config(Config::with_cases(24))]
                    #[test]
                    fn flags_verus_stmt_macros_and_ignores_other_stmt_macros(
                        lead in ZERO..FIVE,
                        first in "mod_[a-z]{1,6}",
                        second in "mod_[a-z]{1,6}",
                        other in "other_[a-z]{1,6}",
                    ) {
                        let prefix = "\n".repeat(lead);
                        let bad = format!(
                            "{prefix}fn holder() {{\n    println!(\"{first}\");\n    {other}! {{\n        mod {first} {{}}\n        mod {second} {{}}\n    }}\n    verus! {{\n        mod {first} {{}}\n        mod {second} {{}}\n    }}\n}}\n"
                        );
                        let expected = lead.checked_add(9).expect("bounded line");
                        prop_assert_eq!(find_unseparated_sibling_mod_lines(&bad), vec![expected]);
                        let good = format!(
                            "{prefix}fn holder() {{\n    verus! {{\n        mod {first} {{}}\n\n        mod {second} {{}}\n    }}\n}}\n"
                        );
                        prop_assert_eq!(find_unseparated_sibling_mod_lines(&good), Vec::<usize>::new());
                    }
                }
            }
        }
    }
}
