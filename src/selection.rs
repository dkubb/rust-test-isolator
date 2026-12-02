//! Resolve the production functions and named suites in a requested source change.

#![expect(
    clippy::question_mark_used,
    reason = "discovery propagates source and metadata errors to the caller"
)]
#![expect(
    clippy::pattern_type_mismatch,
    reason = "matching borrowed syntax trees uses Rust match ergonomics"
)]
#![expect(
    clippy::single_call_fn,
    reason = "named helpers isolate scope resolution, syntax projection and namespace formatting"
)]
#![expect(
    clippy::self_named_module_files,
    reason = "the binary uses the source-named module layout"
)]
#![expect(
    clippy::pub_use,
    reason = "preserve the public source selection interface"
)]

extern crate alloc;

mod index;
mod visibility;

use alloc::collections::BTreeSet;
use core::ops::Range;
use std::path::{Path, PathBuf};

use crate::workspace::regular_relative_path;
pub use crate::workspace::{Target, source_targets, source_targets_at};
use index::{Definition, Index};

/// An executable declaration anchored in the working source under test.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Function {
    /// Workspace-relative source file.
    pub file: PathBuf,
    /// Source-level qualified name, including any impl owner.
    pub identity: String,
    /// Local function or method identifier reported by mutation discovery.
    pub name: String,
    /// Prefixes immediately above the selected property test names.
    pub property_prefixes: Vec<String>,
    /// Half-open UTF-8 byte range in the working source.
    pub span: Range<usize>,
    /// Prefixes immediately above the selected unit test names.
    pub unit_prefixes: Vec<String>,
    /// Whether the declaration came from a Verus macro.
    pub verus: bool,
}

/// Scope selected by this file comparison.
#[derive(Debug)]
#[non_exhaustive]
pub struct Selection {
    /// Corresponding projection of the requested postimage.
    pub declarations_after: String,
    /// Parseable baseline source with selected executable definitions removed.
    pub declarations_before: String,
    /// Additional changes independently requiring declaration qualification.
    pub declarations_changed: bool,
    /// Added or changed functions, including owners of changed named tests.
    pub functions: Vec<Function>,
}

/// Select on the requested diff and resolve its identities against current source.
///
/// # Errors
///
/// Returns an error for ambiguous, deleted or unsupported function and test owners.
#[inline]
pub fn changed_functions(
    path: &Path,
    module: &[String],
    before: &str,
    after: &str,
    working: &str,
) -> Result<Selection, String> {
    let old = Index::parse(module, before)?;
    let new = Index::parse(module, after)?;
    let current = Index::parse(module, working)?;
    select(path, old, new, &current)
}

/// Resolve one concrete edit from a policy against the actual source byte range.
///
/// # Errors
///
/// Rejects empty, out-of-file or cross-function edits and ambiguous or non-production owners.
#[inline]
pub fn resolve_edit(
    root: &Path,
    path: &Path,
    target: &Target,
    working: &str,
    span: Range<usize>,
) -> Result<Function, String> {
    let (canonical, relative) = regular_relative_path(root, path)?;
    let absolute = canonical.join(relative);
    if target.source().file() != absolute
        || target.owner().is_some()
        || span.is_empty()
        || working.get(span.clone()).is_none()
    {
        return Err(format!(
            "invalid production edit span {}..{} for {}",
            span.start,
            span.end,
            path.display()
        ));
    }
    let index = Index::parse(&target.module, working)?;
    let owners: Vec<_> = index
        .functions
        .iter()
        .filter(|(_, function)| function.span.start <= span.start && function.span.end >= span.end)
        .collect();
    let [(name, owner)] = owners.as_slice() else {
        return Err(format!(
            "expected exactly one executable containing the policy edit in {}",
            path.display()
        ));
    };
    resolve(path, name, owner, &index)
}

/// Compare indexed revisions and project selected identities onto the working source.
fn select(path: &Path, old: Index, new: Index, current: &Index) -> Result<Selection, String> {
    let mut selected = BTreeSet::new();
    for name in old.functions.keys() {
        if !new.functions.contains_key(name) {
            return Err(format!(
                "deleted or renamed function {name} has no executable postimage"
            ));
        }
    }
    for (name, function) in &new.functions {
        if old
            .functions
            .get(name)
            .is_none_or(|prior| prior.fingerprint != function.fingerprint)
        {
            selected.insert(name.clone());
        }
    }
    for key in old.suites.keys().chain(
        new.suites
            .keys()
            .filter(|key| !old.suites.contains_key(*key)),
    ) {
        if old.suites.get(key) == new.suites.get(key) {
            continue;
        }
        let mut owners = new
            .functions
            .iter()
            .filter(|(_, definition)| {
                definition.public
                    && definition.module == key.module
                    && definition.contract.starts_with(&key.owner)
            })
            .peekable();
        if owners.peek().is_none() {
            return Err(format!(
                "changed test module {} has no public owner",
                key.label()
            ));
        }
        selected.extend(owners.map(|(name, _)| name.clone()));
    }
    let mut functions = Vec::with_capacity(selected.len());
    for identity in selected {
        let definition = current
            .functions
            .get(&identity)
            .ok_or_else(|| format!("{identity} is missing in the current source"))?;
        functions.push(resolve(path, &identity, definition, current)?);
    }
    Ok(Selection {
        functions,
        declarations_changed: old.declarations != new.declarations,
        declarations_before: old.declarations,
        declarations_after: new.declarations,
    })
}

/// Resolve direct public contracts or widen a private helper to its module’s public contracts.
fn resolve(
    path: &Path,
    identity: &str,
    function: &Definition,
    current: &Index,
) -> Result<Function, String> {
    if !function.public
        && current.suites.keys().any(|key| {
            (key.module.as_slice(), key.owner.as_slice())
                == (function.module.as_slice(), function.contract.as_slice())
        })
    {
        return Err(format!(
            "private function {identity} has a directly named test module"
        ));
    }
    let mut unit_prefixes = Vec::new();
    let mut property_prefixes = Vec::new();
    for (id, owner) in &current.functions {
        if !owner.public || owner.module != function.module || (function.public && id != identity) {
            continue;
        }
        if current.functions.iter().any(|(other_id, other)| {
            other_id != id
                && other.module == owner.module
                && (other.contract == owner.contract
                    || (other.public
                        && (other.contract.starts_with(&owner.contract)
                            || owner.contract.starts_with(&other.contract))))
        }) {
            return Err(format!("ambiguous test owner for {id}"));
        }
        unit_prefixes.push(owner.prefix("tests"));
        property_prefixes.push(owner.prefix("proptests"));
    }
    // A private function can still be killed by proof; no direct suites may
    // be invented for it. The caller must reject an empty suite on a survivor.
    Ok(Function {
        file: path.to_owned(),
        identity: identity.to_owned(),
        name: function.name.clone(),
        span: function.span.clone(),
        unit_prefixes,
        property_prefixes,
        verus: function.verus,
    })
}

#[cfg(test)]
mod tests {
    mod resolve_edit {
        #[test]
        fn resolves_only_an_edit_entirely_inside_its_declared_function() {
            super::super::test_support::policy_edits("one");
        }
    }
    /// Scope derived from a requested before/after source comparison.
    mod changed_functions {
        #[test]
        fn selects_only_affected_owners_and_relocates_the_working_span() {
            super::super::test_support::check_selection("reader", "writer", 7, 11);
        }

        #[test]
        #[expect(clippy::expect_used, reason = "both valid Rust revisions must parse")]
        fn keeps_untouched_owners_when_ordinary_rust_requires_parser_escapes() {
            use super::super::changed_functions;
            use std::path::Path;

            let before = "use crate::group::Item; pub fn a() -> u8 { let open = 1; open } pub fn b() -> u8 { 1 }";
            let after = before.replace("b() -> u8 { 1 }", "b() -> u8 { assert() }");
            let selected = changed_functions(Path::new("src/lib.rs"), &[], before, &after, &after)
                .expect("valid sources");
            assert!(!selected.declarations_changed);
            let mut names = selected.functions.iter().map(|item| item.identity.as_str());
            assert_eq!(names.next(), Some("b"));
            assert_eq!(names.next(), None);
        }
    }
}

#[cfg(test)]
mod proptests {
    mod resolve_edit {
        use crate::selection::test_support::cases;
        proptest::proptest! {
        #![proptest_config(cases())] #[test] fn bounds_each_policy_edit_within_one_function(name in "item_[a-z]{1,6}"){ super::super::test_support::policy_edits(&name); } }
    }
    /// Owner, namespace and span properties across generated edits.
    mod changed_functions {
        use crate::selection::test_support::cases;
        proptest::proptest! {
                #![proptest_config(cases())]
            #[test]
            fn preserves_qualified_identity(
                left in "alpha_[a-z]{0,6}", right in "zeta_[a-z]{0,6}", value in u16::MIN..u16::MAX
            ) {
                super::super::test_support::check_selection(&left, &right, value, value.wrapping_add(1));
            }
        }
    }
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "fixture failures should identify the broken discovery expectation"
    )]
    #![expect(
        clippy::assertions_on_result_states,
        reason = "these scenarios assert rejection or acceptance of input"
    )]
    use super::changed_functions;
    use proptest::test_runner::{Config, FileFailurePersistence};
    use std::path::Path;

    /// Keep replay seeds under the checkout's declared regression output.
    pub(super) fn cases() -> Config {
        Config {
            cases: 8,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                "proptest-regressions/lib.txt",
            ))),
            ..Config::default()
        }
    }

    /// Exercise real policy-owner boundaries and historical suite changes against the same target.
    pub(super) fn policy_edits(name: &str) {
        use super::resolve_edit;
        use crate::selection::source_targets;
        use serde_json::json;
        use std::fs;
        let temporary = tempfile::tempdir().expect("test package");
        let root = temporary.path();
        fs::create_dir_all(root.join("src")).expect("package directory");
        let source = format!("pub fn {name}() {{}} pub fn other() {{}} fn helper(){{}}");
        let file = Path::new("src/lib.rs");
        fs::write(root.join(file), &source).expect("source");
        let test_file = Path::new("src/tests.rs");
        let tests =
            format!("mod {name}{{#[test]fn case(){{let _=1;}}}} mod other{{#[test]fn case(){{}}}}");
        fs::write(root.join(test_file), &tests).expect("tests");
        let metadata = json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","manifest_path":root.join("Cargo.toml"),"targets":[{"name":"pkg","kind":["lib"],"src_path":root.join(file)}]}]});
        let production_targets = source_targets(root, file, &metadata).expect("declared source");
        let prod = production_targets.first().expect("one production target");
        let location = source.find(name).expect("function identifier");
        let end = location.checked_add(name.len()).expect("bounded fixture");
        let function =
            resolve_edit(root, file, prod, &source, location..end).expect("contained edit");
        assert_eq!(function.name, name);
        assert!(resolve_edit(root, file, prod, &source, location..location).is_err());
        assert!(resolve_edit(root, file, prod, &source, source.len()..usize::MAX).is_err());
        assert!(resolve_edit(root, file, prod, &source, location..source.len()).is_err());
        assert!(resolve_edit(root, test_file, prod, &source, location..end).is_err());
        fs::write(root.join(file), format!("{source} #[cfg(test)] mod tests;"))
            .expect("test declaration");
        let test_targets = source_targets(root, test_file, &metadata).expect("test owners");
        let test = test_targets.first().expect("one test target");
        assert!(resolve_edit(root, test_file, test, &tests, 1..4).is_err());
        let fixture = format!("pub fn {name}() -> bool {{ true }}");
        fs::write(root.join(test_file), &fixture).expect("external fixture helper");
        let offset = fixture.find("true").expect("fixture expression");
        let fixture_end = offset.checked_add(4).expect("bounded fixture expression");
        assert!(
            resolve_edit(root, test_file, test, &fixture, offset..fixture_end)
                .expect_err("a test fixture helper cannot own an equivalent policy")
                .contains("invalid production edit span")
        );
        assert!(
            resolve_edit(
                root,
                Path::new("../outside.rs"),
                prod,
                &source,
                location..end
            )
            .is_err()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alias = Path::new("src/alias.rs");
            symlink(root.join(file), root.join(alias)).expect("source symlink");
            assert!(resolve_edit(root, alias, prod, &source, location..end).is_err());
        }
    }

    /// Identify nested suite namespaces, attributes, and public prefix overlaps.
    fn nested_owners(first: &str) {
        let compare = |before: &str, after: &str, current: &str| {
            changed_functions(Path::new("src/lib.rs"), &[], before, after, current)
        };
        let inner = format!("mod inner{{#![cfg(old)] pub fn {first}(){{}}}}");
        let new_inner = inner.replace("cfg(old)", "cfg(new)");
        assert_eq!(
            compare(&inner, &new_inner, &new_inner)
                .expect("changed inline cfg")
                .functions
                .len(),
            1
        );
        for class in ["tests", "proptests"] {
            let suite = format!(
                "pub fn {first}(){{}} #[cfg(test)] mod {class}{{mod {first}{{#![cfg(any())] #[test] fn case(){{}}}}}}"
            );
            let active = suite.replace("#![cfg(any())]", "");
            assert_eq!(
                compare(&suite, &active, &active)
                    .expect("enabled suite")
                    .functions
                    .len(),
                1
            );
            let namespace = format!(
                "struct Foo; impl Foo{{pub fn {first}(){{}}}} fn foo()->u8{{1}} #[cfg(test)] mod {class}{{mod foo{{mod {first}{{#[test]fn case(){{}}}}}}}}"
            );
            let edited = namespace.replace("{1}", "{2}");
            let result = compare(&namespace, &edited, &edited)
                .expect("namespace has no direct private test");
            assert_eq!(
                result
                    .functions
                    .first()
                    .expect("one private helper")
                    .unit_prefixes,
                [format!("tests::foo::{first}::")]
            );
        }
        let overlap = format!("pub fn foo()->u8{{1}} struct Foo; impl Foo{{pub fn {first}(){{}}}}");
        let overlapping_edit = overlap.replace("{1}", "{2}");
        assert!(
            compare(&overlap, &overlapping_edit, &overlapping_edit)
                .expect_err("test prefix collision")
                .contains("ambiguous")
        );
        let fixtures = format!(
            "pub fn {first}(){{}} #[cfg(test)] mod test_support{{mod nested{{pub fn fixture()->u8{{1}}}}}}"
        );
        let edited = fixtures.replace("{1}", "{2}");
        let suites = compare(&fixtures, &edited, &edited).expect("shared fixture scope");
        assert_eq!(
            suites.functions.first().expect("fixture owner").identity,
            first
        );
    }

    /// Check the expected scope, target and types of edits for independent generated names.
    pub(super) fn check_selection(first: &str, second: &str, old: u16, new: u16) {
        let code = |value, helper, variant: &str| {
            format!(
            "mod inner {{ pub fn {first}() -> u16 {{ {value} }} pub(crate) fn {second}() {{}} fn helper()->u16{{{helper}}} pub enum State {{{variant}}} }}
             mod other {{ pub fn {first}() {{}} }}"
        )
        };
        let baseline = code(old, old, "A");
        let changed = code(new, old, "A");
        let working = format!("// a fresh offset for 🍒\n{changed}");
        let compare = |before: &str, after: &str, current: &str| {
            changed_functions(Path::new("src/input.rs"), &[], before, after, current)
        };
        let result = compare(&baseline, &changed, &working).expect("public change is selectable");
        assert!(!result.declarations_changed);
        assert_eq!(result.functions.len(), 1);
        let function = result.functions.first().expect("one function");
        assert_eq!(function.identity, format!("inner::{first}"));
        assert_eq!(function.unit_prefixes, [format!("inner::tests::{first}::")]);
        assert_eq!(
            function.property_prefixes,
            [format!("inner::proptests::{first}::")]
        );
        assert_eq!(
            working.get(function.span.clone()),
            Some(format!("pub fn {first}() -> u16 {{ {new} }}").as_str())
        );
        let private_scope = compare(&baseline, &code(old, new, "B"), &code(old, new, "B"))
            .expect("private change under public contracts");
        assert!(private_scope.declarations_changed);
        assert_eq!(private_scope.functions.len(), 1);
        let helper = private_scope.functions.first().expect("selected helper");
        assert_eq!(helper.identity, "inner::helper");
        assert_eq!(
            helper.unit_prefixes,
            [
                format!("inner::tests::{first}::"),
                format!("inner::tests::{second}::")
            ]
        );
        assert_eq!(
            helper.property_prefixes,
            [
                format!("inner::proptests::{first}::"),
                format!("inner::proptests::{second}::")
            ]
        );
        assert!(compare(&baseline, "", "").is_err());
        assert!(compare(&baseline, &changed, "").is_err());
        for class in ["tests", "proptests"] {
            let private = format!(
                "pub fn {first}() {{}} fn helper()->u16{{{old}}} #[cfg(test)] mod {class} {{mod helper {{}}}}"
            );
            let valid = private.replace("mod helper {", &format!("mod {first} {{"));
            let edited_valid = valid.replace(&format!("{{{old}}}"), &format!("{{{new}}}"));
            assert!(compare(&valid, &edited_valid, &edited_valid).is_ok());
            let mutant = private.replace(&format!("{{{old}}}"), &format!("{{{new}}}"));
            assert!(
                compare(&private, &mutant, &mutant)
                    .expect_err("private test module")
                    .contains("private function helper")
            );
            let named = format!(
                "pub fn {first}(){{}} pub fn {second}(){{}} #[cfg(test)] mod {class} {{mod {first} {{#[test] fn case(){{let _={old};}}}}}}"
            );
            let edited = named.replace(&format!("={old};"), &format!("={new};"));
            let scoped = compare(&named, &edited, &edited).expect("test edit");
            assert_eq!(scoped.functions.len(), 1);
            assert_eq!(scoped.functions.first().expect("owner").name, first);
            let extra = format!("{named} mod foreign {{ pub fn {first}() {{}} }}");
            let orphan = extra.replace(&format!("mod {first} {{#[test]"), "mod orphan {#[test]");
            assert!(compare(&extra, &orphan, &orphan).is_err());
            let add = format!("pub fn {first}(){{}}");
            let with_test = format!(
                "{add} #[cfg(test)] mod {class} {{mod {first} {{#[test] fn new_test(){{}}}}}}"
            );
            assert_eq!(
                compare(&add, &with_test, &with_test)
                    .expect("added test")
                    .functions
                    .len(),
                1
            );
        }
        nested_owners(first);
        let aliases = format!(
            "impl<A> Foo<A>{{ pub fn {first}()->u16{{{old}}} }} impl<B> Foo<B>{{pub fn {first}() {{}}}}"
        );
        let new_aliases = aliases.replace(&format!("{{{old}}}"), &format!("{{{new}}}"));
        assert!(
            compare(&aliases, &new_aliases, &new_aliases)
                .expect_err("ambiguous prefix")
                .contains("ambiguous test owner")
        );
    }
}
