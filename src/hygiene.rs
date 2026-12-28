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
use verus_syn::{Attribute, File, ItemMacro, Meta, Token};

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
        if i.mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident.unraw() == "verus")
            && let Ok(inner) = verus_syn::parse2::<File>(i.mac.tokens.clone())
        {
            self.visit_file(&inner);
        }
        visit::visit_item_macro(self, i);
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
