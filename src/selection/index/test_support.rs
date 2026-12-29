#![expect(
    clippy::expect_used,
    reason = "fixture failures should identify the broken syntax expectation"
)]
#![expect(
    clippy::assertions_on_result_states,
    reason = "the corpus includes both supported and unsupported syntax"
)]
use super::Index;
use crate::selection::SelectionError;
use crate::workspace::SourcePath;

/// Extract the validated unit-test prefix string for one indexed function identity.
fn unit_prefix_of(index: &Index, identity: &str) -> String {
    index
        .functions
        .get(identity)
        .expect("indexed function")
        .prefix("tests")
        .expect("unit prefix")
        .into_inner()
}

/// Exercise canonical, imported, opaque and shadowed spellings through the real selector.
pub(super) fn macro_paths(prefix: &str) {
    for (bindings, name, expected) in [
        (String::new(), "vstd::prelude::verus".to_owned(), true),
        (String::new(), "::vstd::prelude::verus".to_owned(), true),
        ("use vstd::prelude::verus;".into(), "verus".into(), true),
        ("use vstd::prelude::*;".into(), "verus".into(), true),
        (String::new(), "verus".into(), false),
        (String::new(), format!("{prefix}::verus"), false),
        (
            "use vstd::prelude::verus; macro_rules! verus { () => {} }".into(),
            "verus".into(),
            false,
        ),
        ("mod vstd {}".into(), "vstd::prelude::verus".into(), false),
    ] {
        let source = format!("{bindings} {name}!{{pub fn {prefix}(){{}}}}");
        let index = Index::parse(&[], &source).expect("source index");
        assert_eq!(index.functions.contains_key(prefix), expected, "{source}");
    }
}

/// A method owner and its original class must survive each namespace projection.
pub(super) fn prefixes(scope: &str) {
    let index = Index::parse(&[scope.to_owned()], "impl Holder { pub fn fetch() {} }")
        .expect("inherent method");
    assert!(
        index
            .functions
            .contains_key(format!("{scope}::Holder::fetch").as_str())
    );
    let function = index.functions.values().next().expect("one method");
    assert_eq!(
        function.prefix("tests").expect("unit prefix").as_inner(),
        &format!("{scope}::tests::holder::fetch::")
    );
    assert_eq!(
        function
            .prefix("proptests")
            .expect("property prefix")
            .as_inner(),
        &format!("{scope}::proptests::holder::fetch::")
    );
}

/// Check diagnostic names independently from the declaration contents.
pub(super) fn labels(scope: &str) {
    let index = Index::parse(
        &[scope.to_owned()],
        "#[cfg(test)] mod tests {mod root {mod leaf {}}}",
    )
    .expect("test modules");
    let labels: Vec<_> = index.suites.keys().map(super::SuiteKey::label).collect();
    assert_eq!(labels, [format!("{scope}::tests::root::leaf")]);
}

/// Exercise pure Rust and Verus syntax that have different ownership and declaration treatment.
pub(super) fn index_contract(scope: &str, owner: &str, snake: &str, value: u16) {
    let signature = format!(
        "impl From<{scope}::Error> for {owner} {{fn from(x:{scope}::Error)->Self {{ Self }} }}"
    );
    let source = format!(
        "#![allow(dead_code)] mod inner {{
           pub fn plain() -> u16 {{{value}}}
           #[test] fn uncategorized() {{}}
           ::vstd::prelude::verus! {{ pub fn executable() -> (x:u16) ensures x=={value} {{{value}}}
             pub proof fn lemma() {{}}
             pub open spec fn spec_value()->u16 {{{value}}} }}
           {signature}
           opaque! {{pub fn hidden() {{}}}}
           #[cfg(test)] mod tests {{mod plain {{ #[test] fn case() {{}} }} }}
           #[cfg(test)] mod proptests {{mod plain {{}}}}
           mod external;
        }}"
    );
    let index = Index::parse(&[], &source).expect("mixed source");
    assert_eq!(index.functions.len(), 3);
    let plain = index.functions.get("inner::plain").expect("ordinary code");
    assert!(plain.public);
    assert!(!plain.verus);
    assert!(
        index
            .functions
            .get("inner::executable")
            .expect("Verus code")
            .verus
    );
    let method = index
        .functions
        .values()
        .find(|function| function.name == "from")
        .expect("trait impl");
    assert!(method.public);
    assert!(
        index
            .functions
            .keys()
            .any(|key| key.as_inner().contains(&format!("<{owner} as From")))
    );
    assert_eq!(
        method.prefix("tests").expect("unit prefix").as_inner(),
        &format!("inner::tests::{snake}::from::{scope}::error::")
    );
    assert!(index.declarations.contains("uncategorized"));
    assert!(index.declarations.contains("lemma"));
    assert!(index.declarations.contains("spec_value"));
    assert!(index.declarations.contains("mod external"));
    assert!(index.declarations.contains("opaque"));
    assert!(index.declarations.contains("allow"));
    assert!(!index.declarations.contains("fn plain"));
    assert!(!index.declarations.contains("fn executable"));
    assert!(!index.declarations.contains("fn from"));
    assert!(!index.declarations.contains("mod tests"));
    assert!(!index.declarations.contains("mod proptests"));
    fixture_modules();
    context_sensitive_source();
    trait_and_proof_owners(owner);
    impl_owners_and_wrappers(owner);
}

/// Resolve a parsed source tree exactly as a linked owner.
pub(super) fn source_graph(name: &str) {
    let before = format!("#![warn(dead_code)]\npub fn {name}() {{}}");
    let after = before.replace("warn", "deny");
    let changed = super::super::changed_functions(
        &SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path"),
        &[],
        &before,
        &after,
        &after,
    )
    .expect("changed crate attributes");
    let owners: Vec<_> = changed
        .functions
        .iter()
        .map(|function| function.identity.as_inner().as_str())
        .collect();
    assert_eq!(owners, [name]);
    let declaration = format!("pub fn {name}() {{ stringify!(run); }}");
    for prefix in [
        "",
        "\u{feff}",
        "#!/usr/bin/env rust\n",
        "\u{feff}#!/usr/bin/\u{e9}\r\n",
    ] {
        let source = format!("{prefix}{declaration} pub struct Other;");
        let syntax = super::parse_file(&source).expect("Rust source");
        let index = Index::from_source(&[], &source, syntax).expect("linked index");
        let function = index.functions.get(name).expect("function owner");
        assert_eq!(
            source.get(function.span.range()),
            Some(declaration.as_str())
        );
        assert!(function.fingerprint.contains(&declaration));
        assert!(index.declarations.contains("struct Other"));
    }
}

/// Recognize named test modules separately from ordinary source.
pub(super) fn module_roles(name: &str) {
    use crate::selection::changed_functions;
    let code = format!(
        "pub fn {name}(){{}} #[cfg(test)] fn private_fixture(){{}} #[cfg(test)] mod fixtures{{pub fn make(){{}}}} #[core::prelude::v1::test] fn sample(){{}} #[r#test] fn raw_sample(){{}} #[cfg(test)] impl Fixture {{fn support_method(){{}}}} #[cfg(test)] verus!{{fn support_macro(){{}}}}"
    );
    for suite in ["tests", "proptests", "test_support"] {
        let before =
            format!("pub mod {suite} {{pub fn {name}(x:bool)->bool{{x}}}} pub fn unrelated(){{}}");
        let after = before.replace("{x}", "{!x}");
        let changes = changed_functions(
            &SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path"),
            &[],
            &before,
            &after,
            &after,
        )
        .expect("select production code in a module named like a test suite");
        assert_eq!(changes.functions.len(), 1);
        let function = changes.functions.first().expect("edited function");
        assert_eq!(function.identity.as_inner(), &format!("{suite}::{name}"));
    }
    let selected = Index::parse(&[], &code).expect("valid test-only forms");
    assert_eq!(selected.functions.len(), 1);
    assert!(selected.declarations.contains("private_fixture"));
    assert!(selected.declarations.contains("make"));
    assert!(selected.declarations.contains("sample"));
    assert!(selected.declarations.contains("raw_sample"));
    assert!(selected.declarations.contains("support_method"));
    assert!(selected.declarations.contains("support_macro"));
    for (declaration, expected) in [
        ("mod tests;".to_owned(), false),
        ("#[cfg(test)] mod tests;".into(), true),
        ("mod proptests;".into(), false),
        ("#[cfg(test)] mod proptests;".into(), true),
        ("#[cfg(test)] mod test_support;".into(), true),
        ("mod test_support;".into(), false),
        (format!("#[cfg(test)] mod {name};"), false),
        ("#[cfg_attr(test,test)] mod test_support;".into(), false),
        ("#[cfg(r#test)] mod tests;".into(), true),
        ("#[cfg(all(test, unix))] mod tests;".into(), true),
        ("#[cfg(any(all(test, unix), test))] mod tests;".into(), true),
        ("#[cfg(any(unix, test))] mod tests;".into(), false),
        ("#[cfg(any())] mod tests;".into(), false),
        ("#[cfg(not(test))] mod tests;".into(), false),
        ("#[cfg(debug_assertions)] mod test_support;".into(), false),
        ("#[attribute(test)] mod test_support;".into(), false),
    ] {
        let module = verus_syn::parse_str(&declaration).expect("module declaration");
        assert_eq!(super::is_test_module(&module), expected);
    }
}

/// Ordinary Rust bindings named tracked retain their original byte positions.
pub(super) fn keyword_source(name: &str) {
    use crate::selection::changed_functions;
    macro_paths(name);
    let plain = "mod open {pub fn first(){}} pub fn edited(){let input=0;}";
    let fallback = plain.replace("let input", "let tracked");
    let change = changed_functions(
        &SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path"),
        &[],
        plain,
        &fallback,
        &fallback,
    )
    .expect("same declaration identities");
    assert!(!change.declarations_changed);
    assert_eq!(change.functions.len(), 1);
    assert_eq!(
        change.functions.first().expect("only edited body").name,
        "edited"
    );
    let private = "fn r#match()->u8{1} #[cfg(test)] mod tests {mod r#match {}} pub fn exposed(){}";
    let edited = private.replace("{1}", "{2}");
    assert!(matches!(
        changed_functions(&SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path"), &[], private, &edited, &edited)
            .expect_err("direct private owner"),
        SelectionError::PrivateDirectTestModule { identity }
            if identity == "match"
    ));
    let raw_module = format!("mod r#type {{pub fn {name}(){{let tracked=1;}}}}");
    let raw_index = Index::parse(&[], &raw_module).expect("raw module");
    assert!(
        raw_index
            .functions
            .contains_key(format!("type::{name}").as_str())
    );
    assert!(
        raw_index.declarations.contains("r#type"),
        "the declaration projection must preserve the explicit raw identifier"
    );
    let source = format!("pub fn {name}() {{ let tracked = 0; let _ = tracked; }}");
    let syntax = super::parse_file(&source).expect("ordinary Rust with a contextual identifier");
    let index = Index::from_source(&[], &source, syntax).expect("index");
    assert_eq!(
        index.functions.get(name).expect("owner").span.range(),
        0..source.len()
    );
}

/// A source-only helper with this name is still production code without a test-only guard.
fn fixture_modules() {
    for (attrs, fixture) in [
        ("#[cfg(test)]", true),
        ("#[cfg(debug_assertions)]", false),
        ("", false),
        ("#[something(test)]", false),
    ] {
        let support = Index::parse(&[], &format!("{attrs} mod test_support {{pub fn a(){{}}}}"))
            .expect("fixture source");
        assert_eq!(support.functions.is_empty(), fixture);
        assert_eq!(support.declarations.contains("test_support"), !fixture);
    }
}

/// Moving a callee changes its observed location. Whitespace after its name preserves that value.
pub(super) fn call_locations(name: &str, padding: &str) {
    use crate::selection::{Function, changed_functions};
    let file = SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path");
    for (original, moved) in [
        (format!("{name}()"), format!("{padding}{name}()")),
        (format!("obj.{name}()"), format!("obj.{padding}{name}()")),
        (
            format!("outer({name}())"),
            format!("outer({padding}{name}())"),
        ),
    ] {
        let before = format!("pub fn read() {{ {original} }}");
        let after = format!("pub fn read() {{ {moved} }}");
        let changed = changed_functions(&file, &[], &before, &after, &after).expect("call source");
        assert_eq!(changed.functions.len(), 1);
        assert_eq!(
            changed
                .functions
                .first()
                .expect("caller")
                .identity
                .as_inner(),
            "read"
        );
        let unchanged = before.replace(&format!("{name}()"), &format!("{name}{padding}()"));
        let stable = changed_functions(&file, &[], &before, &unchanged, &unchanged)
            .expect("fixed call position");
        let empty: [Function; 0] = [];
        assert_eq!(stable.functions, empty);
    }
    // Operators can be overloaded. Returning a plain identifier can invoke Deref implicitly.
    for expression in [format!("{name} + 0"), name.to_owned(), format!("{name}[0]")] {
        let before = format!("pub fn read() {{ {expression} }}");
        let after = before.replace(&expression, &format!("{padding}{expression}"));
        let changed =
            changed_functions(&file, &[], &before, &after, &after).expect("implicit call");
        assert_eq!(changed.functions.len(), 1);
    }
    let before = format!("pub fn read(_: [u8; {name}()]) {{}}");
    let after = before.replace(&format!("{name}()"), &format!("{padding}{name}()"));
    let changed = changed_functions(&file, &[], &before, &after, &after).expect("const call");
    assert_eq!(changed.functions.len(), 1);
    let literal = "pub fn read()->u8{14}";
    let moved = format!("{padding}{literal}");
    let stable = changed_functions(&file, &[], literal, &moved, &moved).expect("literal result");
    let empty: [Function; 0] = [];
    assert_eq!(stable.functions, empty);

    // Inserting lines above an unchanged function that uses calls and location-independent
    // macros (such as `matches!`, `format!`, or `Token!`) must not falsely select it.
    let before_shifted = format!(
        "//! Original file doc.\n\
         pub fn top() -> u8 {{ 1 }}\n\
         fn untouched(x: u8) -> bool {{ if !(x == 0) {{ let _ = {name}(x + 1); }} return !(matches!(x, 1..=9)); }}\n\
         /// Original test module doc.\n\
         #[cfg(test)] mod tests {{ mod untouched {{ #[test] fn legacy() {{}} }} }}\n"
    );
    let after_shifted = format!(
        "//! Updated file doc.\n\
         pub fn top() -> u8 {{\n    // added lines above\n    2\n}}\n\
         fn untouched(x: u8) -> bool {{ if !(x == 0) {{ let _ = {name}(x + 1); }} return !(matches!(x, 1..=9)); }}\n\
         /// Updated test module doc.\n\
         #[cfg(test)] mod tests {{ mod untouched {{ #[test] fn legacy() {{}} }} }}\n"
    );
    let scoped = changed_functions(&file, &[], &before_shifted, &after_shifted, &after_shifted)
        .expect("untouched private helper with legacy test module is not falsely selected");
    assert_eq!(scoped.functions.len(), 1);
    assert_eq!(
        scoped
            .functions
            .first()
            .expect("only modified top")
            .identity
            .as_inner(),
        "top"
    );
}

/// Changing macro locations or enclosing attributes changes the selection fingerprint.
fn context_sensitive_source() {
    use crate::selection::{Function, changed_functions};
    for tag in ["line", "column", "project::here"] {
        let source = format!("pub fn place()->u32{{ {tag}!() }}");
        let first = Index::parse(&[], &source).expect("source");
        let later = Index::parse(&[], &format!("\n{source}")).expect("located source");
        assert_ne!(
            first
                .functions
                .first_key_value()
                .expect("declared function in the fixture")
                .1
                .fingerprint,
            later
                .functions
                .first_key_value()
                .expect("declared function in the fixture")
                .1
                .fingerprint
        );
    }
    for ordinary in [
        "pub fn test()->bool{false}",
        "pub fn test()->char{'!'}",
        "pub fn test()->&'static str{\"here!()\"}",
    ] {
        let moved = format!("\n{ordinary}");
        let result = changed_functions(
            &SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path"),
            &[],
            ordinary,
            &moved,
            &moved,
        )
        .expect("moving ordinary expressions preserves their meaning");
        let no_owners: [Function; 0] = [];
        assert_eq!(result.functions, no_owners);
    }
    let attributed =
        Index::parse(&[], "#[cold] mod inner { pub fn a(){} }").expect("module attribute");
    let plain = Index::parse(&[], "mod inner { pub fn a(){} }").expect("plain module");
    assert_ne!(
        attributed
            .functions
            .first_key_value()
            .expect("declared function in the fixture")
            .1
            .fingerprint,
        plain
            .functions
            .first_key_value()
            .expect("declared function in the fixture")
            .1
            .fingerprint
    );
    let wrapped = Index::parse(&[], "#[cold] vstd::prelude::verus!{ pub fn a(){} }")
        .expect("Verus attribute");
    let unwrapped =
        Index::parse(&[], "vstd::prelude::verus!{ pub fn a(){} }").expect("plain Verus");
    assert!(wrapped.functions.is_empty());
    assert!(unwrapped.functions.contains_key("a"));
    assert!(wrapped.declarations.contains("verus"));
    assert!(!unwrapped.declarations.contains("verus"));
    assert!(
        Index::parse(
            &[],
            "vstd::prelude::verus!{#![allow(dead_code)] pub fn a(){}}"
        )
        .expect("file attribute")
        .declarations
        .contains("allow")
    );
    assert!(
        Index::parse(&[], "vstd::prelude::verus!{pub struct X;}")
            .expect("Verus type")
            .declarations
            .contains("struct X")
    );
}

/// Roles for ghost methods, trait carriers and unsupported test modules.
fn trait_and_proof_owners(owner: &str) {
    use crate::{foundation::classify_rust, selection::changed_functions};
    use std::path::Path;
    let source_path = SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path");
    let path = source_path.as_path();
    let before = format!("pub struct {owner}; pub fn anchor() -> u8 {{ 1 }}");
    for (implementation, accepted) in [
        (format!("impl External for {owner} {{}}"), false),
        (
            format!("impl External for {owner} {{ fn check(&self) {{}} }}"),
            true,
        ),
        (
            format!(
                "impl<'a> From<&{owner}> for {owner} {{ fn from(_: &{owner}) -> Self {{ Self }} }}"
            ),
            true,
        ),
        (
            format!("impl AsRef<[u8]> for {owner} {{ fn as_ref(&self) -> &[u8] {{ &[] }} }}"),
            true,
        ),
        (
            format!(
                "impl From<(u8, u8)> for {owner} {{ fn from(_: (u8, u8)) -> Self {{ Self }} }}"
            ),
            true,
        ),
        (
            format!("unsafe impl External for {owner} {{ fn check(&self) {{}} }}"),
            false,
        ),
        (
            format!("impl External for {owner} {{ type Item = u8; fn check(&self) {{}} }}"),
            false,
        ),
        (
            format!("impl External<{{ compute() }}> for {owner} {{ fn check(&self) {{}} }}"),
            false,
        ),
    ] {
        let after = format!("{} {implementation}", before.replace("{ 1 }", "{ 2 }"));
        let result = changed_functions(&source_path, &[], &before, &after, &after);
        let eligible = result.is_ok_and(|selection| {
            !selection.declarations_changed
                || classify_rust(
                    path,
                    Path::new("src"),
                    Some(&selection.declarations_before),
                    Some(&selection.declarations_after),
                    &[(path, after.as_str())],
                    selection.all_functions_selected,
                )
                .is_ok()
        });
        assert_eq!(eligible, accepted, "{implementation}");
    }

    for class in ["tests", "proptests"] {
        assert!(Index::parse(&[], &format!("#[cfg(test)] mod {class};")).is_err());
        assert!(Index::parse(&[], &format!("#[cfg(test)] mod {class} {{mod nested;}}")).is_err());
    }
    assert!(Index::parse(&[], "mod regular;").is_ok());
    assert!(
        Index::parse(
            &[],
            &format!("impl Convert<<{owner} as Trait>::Type> for Outer {{ fn from(){{}} }}")
        )
        .is_err()
    );
    let lifetimes = "impl<'a> Visit<'a> for State { fn visit_item(){} }";
    let visitor = Index::parse(&[], lifetimes).expect("lifetime trait implementation");
    assert_eq!(
        visitor
            .functions
            .values()
            .next()
            .expect("visitor")
            .prefix("tests")
            .expect("unit prefix")
            .as_inner(),
        "tests::state::visit::visit_item::"
    );
    let verb = Index::parse(&[], "impl OtherTrait for HTTPServer {fn handle(){}}")
        .expect("declared function in the fixture");
    assert_eq!(
        unit_prefix_of(&verb, "<HTTPServer as OtherTrait>::handle"),
        "tests::http_server::other_trait::handle::"
    );
    let ghost = Index::parse(
        &[],
        "vstd::prelude::verus!{impl Owner{proof fn lemma(){} pub fn checked(){}}}",
    )
    .expect("mixed methods");
    assert_eq!(ghost.functions.len(), 1);
    assert!(ghost.declarations.contains("fn lemma"));
    assert!(!ghost.declarations.contains("fn checked"));
}

/// Accept borrowed, array, slice, unit, and tuple impl targets while rejecting qualified targets.
fn reference_impl_owners(owner: &str) {
    let borrowed = Index::parse(
        &[],
        &format!(
            "impl<'map, K, V> IntoIterator for &'map {owner}<K, V> {{ fn into_iter(self) {{}} }}
             impl<T> DescribeOpaque for &mut {owner}<T> {{ fn describe(&self) {{}} }}
             impl<T, const N: usize> DeserializeLabeled for [T; N] {{ fn deserialize_labeled() {{}} }}
             impl<T> SliceTrait for [T] {{ fn inspect(&self) {{}} }}
             impl UnitTrait for () {{ fn unit_op(&self) {{}} }}
             impl External for ({owner}, {owner}) {{ fn f() {{}} }}
             impl<T> core::ops::Index<()> for {owner}<T> {{ fn index(&self, _: ()) {{}} }}
             impl syn::visit_mut::VisitMut for {owner} {{ fn visit_expr_mut(&mut self) {{}} }}"
        ),
    )
    .expect("reference, array, slice, unit, and tuple impl owners");
    assert!(
        borrowed.functions.contains_key(
            format!("<& 'map {owner} < K , V > as IntoIterator>::into_iter").as_str()
        )
    );
    assert!(
        borrowed
            .functions
            .contains_key(format!("<& mut {owner} < T > as DescribeOpaque>::describe").as_str())
    );
    assert_eq!(
        unit_prefix_of(
            &borrowed,
            "<[T ; N] as DeserializeLabeled>::deserialize_labeled"
        ),
        "tests::array::deserialize_labeled::"
    );
    assert_eq!(
        unit_prefix_of(&borrowed, "<[T] as SliceTrait>::inspect"),
        "tests::slice::slice_trait::inspect::"
    );
    assert_eq!(
        unit_prefix_of(&borrowed, "<() as UnitTrait>::unit_op"),
        "tests::unit::unit_trait::unit_op::"
    );
    assert_eq!(
        borrowed
            .functions
            .get(format!("<({owner} , {owner}) as External>::f").as_str())
            .expect("tuple impl")
            .contract
            .first()
            .map(String::as_str),
        Some("tuple_2")
    );
    assert!(
        borrowed
            .functions
            .get(format!("<{owner} < T > as core :: ops :: Index < () >>::index").as_str())
            .expect("unit trait carrier")
            .prefix("tests")
            .expect("unit prefix")
            .as_inner()
            .ends_with("::core::ops::index::unit::")
    );
    assert!(
        borrowed
            .functions
            .get(format!("<{owner} as syn :: visit_mut :: VisitMut>::visit_expr_mut").as_str())
            .expect("deduplicated trait module path")
            .prefix("tests")
            .expect("unit prefix")
            .as_inner()
            .ends_with("::syn::visit_mut::visit_expr_mut::")
    );
    let qualified_err = Index::parse(
        &[],
        &format!("impl External for <{owner} as Trait>::Type {{ fn f() {{}} }}"),
    )
    .expect_err("qualified impl target must fail closed");
    assert!(matches!(
        qualified_err,
        SelectionError::UnsupportedImplOwner { line: 1, tokens }
            if tokens.contains(owner)
    ));
}

/// Exercise reference impl targets, concrete `Self` specializations, keyword-stripped trait paths,
/// and fail-closed unbound Verus wrappers.
fn impl_owners_and_wrappers(owner: &str) {
    use crate::selection::changed_functions;

    reference_impl_owners(owner);
    let specialized_source = format!(
        "fn helper() -> u8 {{ 1 }}
         impl<K, V> {owner}<K, V> {{ pub fn generic(&self) {{}} }}
         impl<const N: usize, K, V, KR, VR> ArbitraryRule<BTreeMap<K, V>>
             for AllMap<(LenEntries<N>, AllKeys<KR>, AllValues<VR>)>
         {{ fn arbitrary_strategy() {{}} }}
         impl<const N: usize, K, V, KR> ArbitraryRule<BTreeMap<K, V>>
             for AllMap<(LenEntries<N>, AllKeys<KR>)>
         {{ fn arbitrary_strategy() {{}} }}
         impl<T> Boxed<&[&str]> {{ pub fn slice() {{}} }}
         impl<T> Boxed<Option<u8>> {{ pub fn nested() {{}} }}"
    );
    let specialized = Index::parse(&[], &specialized_source).expect("specialized impls");
    assert_eq!(
        unit_prefix_of(&specialized, &format!("{owner} < K , V >::generic")),
        format!("tests::{}::generic::", super::snake(owner))
    );
    assert_eq!(
        unit_prefix_of(
            &specialized,
            "<AllMap < (LenEntries < N > , AllKeys < KR > , AllValues < VR >) > as ArbitraryRule < BTreeMap < K , V > >>::arbitrary_strategy",
        ),
        "tests::all_map::len_entries::all_keys::all_values::arbitrary_rule::arbitrary_strategy::b_tree_map::"
    );
    assert_eq!(
        unit_prefix_of(
            &specialized,
            "<AllMap < (LenEntries < N > , AllKeys < KR >) > as ArbitraryRule < BTreeMap < K , V > >>::arbitrary_strategy",
        ),
        "tests::all_map::len_entries::all_keys::arbitrary_rule::arbitrary_strategy::b_tree_map::"
    );
    assert_eq!(
        unit_prefix_of(&specialized, "Boxed < & [& str] >::slice"),
        "tests::boxed::str::slice::"
    );
    assert_eq!(
        unit_prefix_of(&specialized, "Boxed < Option < u8 > >::nested"),
        "tests::boxed::option::u8::nested::"
    );
    let edited = specialized_source.replace("{ 1 }", "{ 2 }");
    let resolved = changed_functions(
        &SourcePath::try_new(String::from("src/lib.rs")).expect("valid source path"),
        &[],
        &specialized_source,
        &edited,
        &edited,
    )
    .expect("private helper resolves alongside distinct AllMap specializations");
    assert_eq!(resolved.functions.len(), 1);
    assert!(Index::parse(&[], "impl Boxed<fn()> { pub fn bad() {} }").is_err());
    assert!(
        Index::parse(
            &[],
            &format!("impl Boxed<<{owner} as Trait>::Type> {{ pub fn bad() {{}} }}")
        )
        .is_err()
    );
    keyword_and_wrapper_rules(owner);
}

/// Strip keyword path segments and reject unbound or malformed Verus wrappers loudly.
fn keyword_and_wrapper_rules(owner: &str) {
    let keywords = Index::parse(
        &[],
        &format!(
            "impl<S, P> crate::boundary::proptest::ArbitraryRule<S> for {owner}<P> {{ fn arbitrary_strategy() {{}} }}
             impl super::Rule for {owner} {{ fn check() {{}} }}
             impl self::LocalRule for {owner} {{ fn verify() {{}} }}"
        ),
    )
    .expect("keyword-prefixed trait paths");
    let snake_owner = super::snake(owner);
    assert_eq!(
        unit_prefix_of(
            &keywords,
            &format!(
                "<{owner} < P > as crate :: boundary :: proptest :: ArbitraryRule < S >>::arbitrary_strategy"
            ),
        ),
        format!(
            "tests::{snake_owner}::boundary::proptest::arbitrary_rule::arbitrary_strategy::s::"
        )
    );
    assert_eq!(
        unit_prefix_of(&keywords, &format!("<{owner} as super :: Rule>::check")),
        format!("tests::{snake_owner}::rule::check::")
    );
    assert_eq!(
        unit_prefix_of(
            &keywords,
            &format!("<{owner} as self :: LocalRule>::verify"),
        ),
        format!("tests::{snake_owner}::local_rule::verify::")
    );

    for bad_wrapper in [
        "use vstd::prelude::*; foreign!(); verus! { pub fn f() {} }",
        "use verin::verus; foreign!(); verus! { pub fn f() {} }",
        "use vstd::prelude::*; foreign!(); r#verus! { pub fn f() {} }",
        "foreign!(); vstd::prelude::verus! { pub fn f() {} }",
        "foreign!(); verin::verus! { pub fn f() {} }",
    ] {
        let error = Index::parse(&[], bad_wrapper).expect_err("unbound Verus wrapper must fail");
        assert!(
            matches!(
                error,
                SelectionError::UnboundVerusWrapper { path } if !path.is_empty()
            ),
            "{bad_wrapper}"
        );
    }
    let broken =
        Index::parse(&[], "use vstd::prelude::*; verus! { fn }").expect_err("broken Verus syntax");
    assert!(matches!(broken, SelectionError::VerusMacroParse(_)));
    assert!(Index::parse(&[], "foreign!(); #[cold] vstd::prelude::verus! { fn }").is_ok());
    assert!(Index::parse(&[], "verus! named { fn }").is_ok());
    let local_safe = Index::parse(
        &[],
        "use vstd::prelude::*; macro_rules! helper { ($t:ty) => { impl Foo for $t {} } } helper!(u8); verus! { pub fn visible() {} }",
    )
    .expect("safe local macro_rules! does not block bare verus!");
    assert!(local_safe.functions.contains_key("visible"));
    let verin_indexed = Index::parse(
        &[],
        "verin::verus! { pub open spec fn s() -> bool { true } pub fn visible() {} }",
    )
    .expect("verin::verus! indexes executable functions and skips spec functions");
    assert!(verin_indexed.functions.contains_key("visible"));
    assert!(!verin_indexed.functions.contains_key("s"));
    for qualified_src in [
        "foreign!(); ::vstd::prelude::verus! { pub fn visible() {} }",
        "foreign!(); ::verin::verus! { pub fn visible() {} }",
    ] {
        let qualified =
            Index::parse(&[], qualified_src).expect("absolute Verus wrapper alongside macro");
        assert!(
            qualified.functions.contains_key("visible"),
            "{qualified_src}"
        );
    }

    // Mutually exclusive host-platform cfg declarations must not collide as ambiguous.
    let dual_platform = format!(
        "#[cfg(unix)] pub fn {owner}_platform() -> u8 {{ 1 }}\n\
         #[cfg(not(unix))] pub fn {owner}_platform() -> u8 {{ 2 }}\n\
         #[cfg(target_os = \"linux\")] pub fn {owner}_os() -> u8 {{ 1 }}\n\
         #[cfg(not(target_os = \"linux\"))] pub fn {owner}_os() -> u8 {{ 2 }}\n"
    );
    let platform_idx =
        Index::parse(&[], &dual_platform).expect("dual-platform cfg declarations resolve cleanly");
    assert!(
        platform_idx
            .functions
            .contains_key(format!("{owner}_platform").as_str())
    );
    assert!(
        platform_idx
            .functions
            .contains_key(format!("{owner}_os").as_str())
    );
}
