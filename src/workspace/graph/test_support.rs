//! Shared fixtures for Cargo target and module-graph tests.

#![expect(
    clippy::expect_used,
    reason = "the temporary workspace fixture must be available"
)]
#![expect(
    clippy::assertions_on_result_states,
    reason = "the resolver must report unsupported module graphs"
)]

pub(in crate::workspace) mod path_controls;

use super::super::source_targets;
use super::{source_targets_at, testable_target_sources, workspace_member_packages};
use crate::workspace::WorkspaceError;
use proptest::test_runner::{Config, FileFailurePersistence};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Keep replay seeds under the checkout's declared regression output.
pub(in crate::workspace) fn cases() -> Config {
    Config {
        cases: 8,
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
            "proptest-regressions/lib.txt",
        ))),
        ..Config::default()
    }
}

/// Check both the attribute name and the condition it carries, including raw and Boolean predicates.
pub(super) fn check_test_attribute(other: &str) {
    use super::configured_for_tests;
    use verus_syn::{Attribute, parse::Parser as _};

    for (source, expected) in [
        ("#[cfg(test)]".to_owned(), true),
        ("#[r#cfg(r#test)]".to_owned(), true),
        (format!("#[cfg(all(test, {other}))]"), true),
        ("#[cfg(all(true, test))]".to_owned(), true),
        ("#[cfg(r#all(r#test))]".to_owned(), true),
        ("#[cfg(any(test, false))]".to_owned(), true),
        ("#[cfg(any(test, all(test, unix)))]".to_owned(), true),
        ("#[cfg(any(test, true))]".to_owned(), false),
        ("#[cfg(any(false))]".to_owned(), false),
        ("#[cfg(any())]".to_owned(), false),
        (format!("#[cfg(any(test, {other}))]"), false),
        (format!("#[cfg({other})]"), false),
        ("#[cfg(not(test))]".to_owned(), false),
        ("#[cfg(feature = \"test\")]".to_owned(), false),
        ("#[cfg(true)]".to_owned(), false),
        ("#[cfg(false)]".to_owned(), false),
        ("#[allow(test)]".to_owned(), false),
    ] {
        let attribute = Attribute::parse_outer
            .parse_str(&source)
            .expect("valid attribute")
            .pop()
            .expect("one attribute");
        assert_eq!(configured_for_tests(&attribute), expected, "{source}");
    }
}

/// The module must have a recognized name and require the test configuration.
pub(super) fn check_suite_module(other: &str) {
    use super::is_test_module;
    use verus_syn::ItemMod;

    for (name, suite_name) in [
        ("tests", true),
        ("proptests", true),
        ("r#test_support", true),
        (other, false),
    ] {
        for (attribute, test_only) in [
            ("#[cfg(test)]", true),
            ("#[r#cfg(r#test)]", true),
            ("#[cfg(unix)]", false),
            ("", false),
        ] {
            let source = format!("{attribute} mod {name};");
            let module: ItemMod = verus_syn::parse_str(&source).expect("valid module");
            assert_eq!(is_test_module(&module), suite_name && test_only, "{source}");
        }
    }
}

/// Only active attribute positions can introduce a custom module path.
pub(super) fn attribute_cases(feature: &str) {
    for (meta, redirects) in [
        (
            format!("cfg_attr(feature=\"{feature}\",allow(dead_code))"),
            false,
        ),
        ("cfg_attr(false,allow(dead_code))".into(), false),
        ("cfg_attr(true,allow(dead_code))".into(), false),
        ("cfg_attr(path,allow(dead_code))".into(), false),
        (
            "cfg_attr(test,cfg_attr(unix,path=\"source.rs\"))".into(),
            true,
        ),
        ("r#cfg_attr(true,r#path=\"source.rs\")".into(), true),
        ("path=\"source.rs\"".into(), true),
        ("r#path=\"source.rs\"".into(), true),
        ("path(custom)".into(), true),
        ("allow(path)".into(), false),
        ("cfg_attr(,allow(dead_code))".into(), true),
        ("cfg_attr(test)".into(), true),
        ("cfg_attr(test,path=)".into(), true),
    ] {
        let parsed = verus_syn::parse_str(&meta).expect("opaque attribute");
        assert_eq!(super::module_path(&parsed), redirects, "{meta}");
    }
}

/// Exercise literal, raw, duplicate, non-string, annotated, and conditional `#[path]` attributes.
pub(super) fn explicit_path_cases(name: &str) {
    use crate::parser::parse_file;
    let parse_attrs = |source: &str| {
        let file = parse_file(source).expect("valid module");
        let module = file
            .items
            .iter()
            .find_map(|item| {
                if let verus_syn::Item::Mod(found) = item {
                    Some(found)
                } else {
                    None
                }
            })
            .expect("module item");
        super::explicit_module_path(&module.attrs, name)
    };
    assert_eq!(
        parse_attrs(&format!("#[cfg(test)] mod {name};")).expect("no path"),
        None
    );
    assert_eq!(
        parse_attrs(&format!(
            "#[cfg_attr(test, allow(dead_code))] #[path = \"{name}_test.rs\"] mod {name};"
        ))
        .expect("literal path"),
        Some(format!("{name}_test.rs"))
    );
    assert_eq!(
        parse_attrs(&format!("#[r#path = \"custom/{name}.rs\"] mod {name};")).expect("raw path"),
        Some(format!("custom/{name}.rs"))
    );
    assert!(matches!(
        parse_attrs(&format!("#[path(a)] mod {name};")).expect_err("invalid module path"),
        WorkspaceError::InvalidModulePathAttribute
    ));
    assert!(matches!(
        parse_attrs(&format!("#[path = concat!(\"{name}.rs\")] mod {name};"))
            .expect_err("unsupported module path"),
        WorkspaceError::UnsupportedModulePathAttribute
    ));
    assert!(matches!(
        parse_attrs(&format!("#[path = 1] mod {name};")).expect_err("non-string module path"),
        WorkspaceError::ModulePathNotString
    ));
    assert!(matches!(
        parse_attrs(&format!(
            "#[path = \"{name}.rs\"] #[path = \"other.rs\"] mod {name};"
        ))
        .expect_err("ambiguous module path"),
        WorkspaceError::AmbiguousModulePath { name: found } if found == name
    ));
    assert!(matches!(
        parse_attrs(&format!("#[cfg_attr(test, path = \"{name}.rs\")] mod {name};"))
            .expect_err("conditional module path"),
        WorkspaceError::ConditionalModulePath { name: found } if found == name
    ));
    let mut annotated: verus_syn::ItemMod =
        verus_syn::parse_str(&format!("#[path = \"{name}.rs\"] mod {name};")).expect("annotated");
    let extra: verus_syn::ItemMod =
        verus_syn::parse_str("#[allow(dead_code)] mod stub;").expect("stub");
    if let Some(attr) = annotated.attrs.first_mut()
        && let verus_syn::Meta::NameValue(value) = &mut attr.meta
        && let verus_syn::Expr::Lit(lit) = &mut value.value
    {
        lit.attrs.extend(extra.attrs);
    }
    assert!(matches!(
        super::explicit_module_path(&annotated.attrs, name).expect_err("annotated path literal"),
        WorkspaceError::AmbiguousModulePath { name: found } if found == name
    ));
}

/// Exercise relative path resolution, `.` filtering, leading `..`, mid-path `..`, and root escape.
pub(super) fn resolve_path_cases(name: &str) {
    assert_eq!(
        super::resolve_module_path(Path::new("src/client"), &format!("./{name}_test.rs"))
            .expect("curdir filtered"),
        Path::new(&format!("src/client/{name}_test.rs"))
    );
    assert_eq!(
        super::resolve_module_path(Path::new("src/client"), &format!("../tests/{name}.rs"))
            .expect("leading parent allowed"),
        Path::new(&format!("src/tests/{name}.rs"))
    );
    assert!(matches!(
        super::resolve_module_path(Path::new("src"), &format!("child/../{name}.rs"))
            .expect_err("parent after child rejected"),
        WorkspaceError::ParentThroughChildDir { path } if path == format!("child/../{name}.rs")
    ));
    assert!(matches!(
        super::resolve_module_path(Path::new("src"), &format!("../../{name}.rs"))
            .expect_err("escape rejected"),
        WorkspaceError::ModulePathEscapesRoot
    ));
}

/// Verify depth-1, depth-2 external, nested `#[cfg(test)]`, and inline `#[cfg(test)]` owner provenance.
pub(super) fn owner_provenance(name: &str) {
    let tmp = tempfile::tempdir().expect("workspace");
    let root = tmp.path().canonicalize().expect("root");
    let lib = root.join("lib.rs");
    let meta = json!({"workspace_members":["id"],"packages":[{"id":"id","name":"p","targets":[{"name":"p","kind":["lib"],"src_path":lib}]}]});

    // Ordinary non-cfg(test) test_support has no test owner; mixed cfg(test)/cfg(not(test)) is ambiguous.
    let support = root.join("test_support.rs");
    fs::write(&support, "pub fn production(){}").expect("production helper");
    fs::write(&lib, "mod test_support;").expect("ordinary test_support");
    let prod = source_targets(&root, &support, &meta).expect("ordinary test_support");
    let prod_target = prod.first().expect("one helper");
    assert!(prod_target.owner().is_none());
    assert_eq!(prod_target.source().file(), support.as_path());
    assert_eq!(prod_target.source().directory(), root.join("test_support"));
    assert_eq!(prod_target.source().module(), ["test_support"]);
    assert_eq!(prod_target.module_dir(), root.join("test_support"));
    assert_eq!(prod_target.module(), ["test_support"]);

    fs::write(
        &lib,
        "#[cfg(test)] mod test_support; #[cfg(not(test))] mod test_support;",
    )
    .expect("mixed ownership");
    assert!(matches!(
        source_targets(&root, &support, &meta).expect_err("mixed owner roles are ambiguous"),
        WorkspaceError::MultipleModulePaths { path, target }
            if path == support && target == "p"
    ));

    // Depth-2 external submodule (`tests.rs -> mod child;`) and nested `#[cfg(test)] mod tests;`
    // inside `tests.rs` both retain `lib.rs` as their production owner.
    fs::create_dir_all(root.join("tests/tests")).expect("nested tests dir");
    fs::write(&lib, "#[cfg(test)] mod tests;").expect("root test mod");
    fs::write(
        root.join("tests.rs"),
        format!("mod {name}; #[cfg(test)] mod tests;"),
    )
    .expect("outer tests file");
    let child = root.join("tests").join(format!("{name}.rs"));
    let nested_tests = root.join("tests/tests.rs");
    fs::write(&child, "").expect("depth-2 child");
    fs::write(&nested_tests, "").expect("nested cfg(test) suite");
    for file in [&child, &nested_tests] {
        let targets = source_targets(&root, file, &meta).expect("nested suite target");
        let owner = targets
            .first()
            .and_then(super::Target::owner)
            .expect("production owner");
        assert_eq!(owner.file(), lib.as_path());
    }

    // Inline `#[cfg(test)] mod tests { mod child; }` propagates `lib.rs` to `tests/<name>.rs`.
    fs::write(&lib, format!("#[cfg(test)] mod tests {{ mod {name}; }}")).expect("inline test mod");
    let inline_targets = source_targets(&root, &child, &meta).expect("inline suite child");
    assert_eq!(
        inline_targets
            .first()
            .and_then(super::Target::owner)
            .map(super::ModuleFile::file),
        Some(lib.as_path())
    );
}

/// Resolve both the target root and compiled child files, including raw `mod r#mod;`.
pub(super) fn directory(name: &str) {
    let tmp = tempfile::tempdir().expect("workspace");
    let root = tmp.path().canonicalize().expect("root");
    let lib = root.join("lib.rs");
    fs::write(&lib, format!("mod {name};")).expect("root source");
    let child = root.join(format!("{name}.rs"));
    fs::write(&child, "").expect("child");
    let meta = json!({"workspace_members":["id"],"packages":[{"id":"id","name":"p","targets":[{"name":"p","kind":["lib"],"src_path":lib}]}]});
    let target = source_targets(&root, &child, &meta).expect("scope");
    assert_eq!(
        target.first().expect("child target").module_dir(),
        root.join(name)
    );
    let raw = root.join("type.rs");
    fs::write(&raw, "").expect("raw module");
    let raw_mod = root.join("mod.rs");
    fs::create_dir_all(root.join("mod")).expect("raw mod child dir");
    let raw_mod_leaf = root.join("mod").join(format!("{name}.rs"));
    fs::write(&raw_mod, format!("mod {name};")).expect("flat raw mod");
    fs::write(&raw_mod_leaf, "").expect("nested raw mod leaf");
    let rejected_sibling = root.join(format!("{name}_sibling.rs"));
    fs::write(&rejected_sibling, "").expect("sibling file");
    fs::write(
        &lib,
        format!(
            "#[cfg_attr(feature=\"file_path\",allow(dead_code))] mod {name}; mod r#type; mod r#mod;"
        ),
    )
    .expect("layout");
    let raw_owner = source_targets(&root, &raw, &meta).expect("raw module spelling");
    assert_eq!(raw_owner.first().expect("raw owner").module(), ["type"]);
    let raw_mod_target = source_targets(&root, &raw_mod, &meta).expect("flat mod.rs target");
    assert_eq!(
        raw_mod_target
            .first()
            .expect("flat mod target")
            .module_dir(),
        root.join("mod")
    );
    let raw_leaf_target = source_targets(&root, &raw_mod_leaf, &meta).expect("raw mod child");
    assert_eq!(
        raw_leaf_target.first().expect("raw leaf").module(),
        ["mod", name]
    );
    assert!(source_targets(&root, &rejected_sibling, &meta).is_err());
}

/// Exercise Cargo-matching module layouts, raw attributes, Boolean `cfg_attr` and cycle detection.
pub(super) fn module_routing_controls(name: &str) {
    let tmp = tempfile::tempdir().expect("workspace");
    let root = tmp.path().canonicalize().expect("root");
    fs::create_dir_all(root.join("src/custom")).expect("custom dir");
    fs::create_dir_all(root.join("src/mod")).expect("raw mod dir");
    let lib = root.join("src/lib.rs");
    let meta = json!({"workspace_members":["p"],"packages":[{"id":"p","name":"p","targets":[{"name":"p","kind":["lib"],"src_path":lib}]}]});

    // Mutually exclusive cfg declarations with identical owners succeed.
    fs::write(
        &lib,
        format!(
            "#[cfg(feature=\"public\")] pub mod {name}; #[cfg(not(feature=\"public\"))] mod {name};"
        ),
    )
    .expect("cfg visibility");
    fs::write(root.join(format!("src/{name}.rs")), "").expect("cfg target");
    let cfg_targets = source_targets(&root, Path::new(&format!("src/{name}.rs")), &meta)
        .expect("identical cfg visibility owners");
    assert_eq!(cfg_targets.first().expect("cfg target").module(), [name]);

    // Mutually exclusive cfg declarations with different child directories remain ambiguous.
    fs::write(
        &lib,
        format!(
            "#[cfg(feature=\"a\")] #[path=\"{name}.rs\"] mod {name}; #[cfg(not(feature=\"a\"))] mod {name};"
        ),
    )
    .expect("ambiguous cfg directory");
    assert!(matches!(
        source_targets(&root, Path::new(&format!("src/{name}.rs")), &meta)
            .expect_err("different child dirs refused"),
        WorkspaceError::MultipleModulePaths { path, target }
            if path == Path::new(&format!("src/{name}.rs")) && target == "p"
    ));

    // Plain inline module without #[path] resolves children under directory/<name>/.
    fs::create_dir_all(root.join("src/plain")).expect("plain inline dir");
    fs::write(&lib, format!("mod plain {{ mod {name}; }}")).expect("plain inline decl");
    fs::write(root.join(format!("src/plain/{name}.rs")), "").expect("plain inline leaf");
    let plain_targets = source_targets(&root, Path::new(&format!("src/plain/{name}.rs")), &meta)
        .expect("plain inline target");
    assert_eq!(
        plain_targets.first().expect("plain inline").module(),
        ["plain", name]
    );

    // Malformed #[path] attribute forms are rejected.
    for bad_path in [
        format!("#[path(foo)] mod {name};"),
        format!(r#"#[path = concat!("{name}", ".rs")] mod {name};"#),
        format!("#[path = 1] mod {name};"),
    ] {
        fs::write(&lib, &bad_path).expect("malformed path attr");
        assert!(
            source_targets(&root, Path::new(&format!("src/{name}.rs")), &meta).is_err(),
            "{bad_path}"
        );
    }

    // Inline #[path] resolves relative to attribute_base even inside non-mod.rs files.
    fs::write(&lib, "mod outer;").expect("outer decl");
    fs::write(
        root.join("src/outer.rs"),
        format!(r#"#[path="custom"] mod inner {{ mod {name}; }}"#),
    )
    .expect("inline path in outer");
    fs::write(root.join(format!("src/custom/{name}.rs")), "").expect("inline leaf");
    let inline_targets = source_targets(&root, Path::new(&format!("src/custom/{name}.rs")), &meta)
        .expect("inline path target");
    assert_eq!(
        inline_targets.first().expect("inline target").module(),
        ["outer", "inner", name]
    );

    attribute_and_cycle_controls(&root, &lib, &meta, name);
}

/// Exercise raw attribute names, Boolean `cfg_attr` predicates and queried-file cycle detection.
fn attribute_and_cycle_controls(root: &Path, lib: &Path, meta: &serde_json::Value, name: &str) {
    // Raw attribute names and Boolean cfg_attr predicates match Cargo.
    fs::write(
        lib,
        format!(r#"#[r#path="custom/{name}.rs"] mod raw_leaf;"#),
    )
    .expect("raw path");
    let raw_path_targets = source_targets(root, Path::new(&format!("src/custom/{name}.rs")), meta)
        .expect("raw path target");
    assert_eq!(
        raw_path_targets.first().expect("raw path target").module(),
        ["raw_leaf"]
    );
    fs::write(
        lib,
        format!(
            "#[cfg_attr(false, allow(dead_code))] #[cfg_attr(true, allow(unused))] #[cfg_attr(path, allow(dead_code))] mod {name};"
        ),
    )
    .expect("boolean cfg_attr");
    let bool_targets = source_targets(root, Path::new(&format!("src/{name}.rs")), meta)
        .expect("boolean cfg_attr target");
    assert_eq!(bool_targets.first().expect("bool target").module(), [name]);

    for bad_cfg in [
        format!(r#"#[r#cfg_attr(true, r#path="custom/{name}.rs")] mod {name};"#),
        format!(r#"#[cfg_attr(false, path="custom/{name}.rs")] mod {name};"#),
        format!(r#"#[cfg_attr(test, cfg_attr(unix, path="custom/{name}.rs"))] mod {name};"#),
        format!("#[cfg_attr(, allow(dead_code))] mod {name};"),
        format!("#[cfg_attr(test)] mod {name};"),
        format!("#[cfg_attr(test, path=)] mod {name};"),
    ] {
        fs::write(lib, &bad_cfg).expect("ambiguous cfg_attr");
        assert!(
            matches!(
                source_targets(root, Path::new(&format!("src/{name}.rs")), meta)
                    .expect_err("conditional path refused"),
                WorkspaceError::ConditionalModulePath { name: found } if found == name
            ),
            "{bad_cfg}"
        );
    }

    // Querying a file that participates in a cycle still rejects recursion.
    fs::write(lib, r#"#[path="lib.rs"] mod again;"#).expect("self cycle");
    assert!(matches!(
        source_targets(root, Path::new("src/lib.rs"), meta).expect_err("self cycle on queried file"),
        WorkspaceError::RecursiveModule { path } if path == lib
    ));
    fs::write(lib, "mod a;").expect("two-file cycle root");
    fs::write(root.join("src/a.rs"), "mod b;").expect("cycle a");
    fs::create_dir_all(root.join("src/a")).expect("cycle a dir");
    fs::write(root.join("src/a/b.rs"), r#"#[path="../a.rs"] mod back;"#).expect("cycle b");
    assert!(matches!(
        source_targets(root, Path::new("src/a.rs"), meta)
            .expect_err("two-file cycle on queried file"),
        WorkspaceError::RecursiveModule { path } if path == root.join("src/a.rs")
    ));
}

/// Resolve an edited module exclusively from its pinned tree, including virtual roots.
pub(super) fn captured_target(name: &str) {
    let temp = tempfile::tempdir().expect("checkout");
    let root = temp.path();
    let file = format!("src/{name}.rs");
    let lib = root.join("src/lib.rs");
    fs::create_dir_all(root.join("src")).expect("working tree");
    fs::write(&lib, "mod live;").expect("newer editor save");
    let metadata = |source: &Path| json!({"workspace_members":["p"],"packages":[{"id":"p","name":"p","targets":[{"name":"p","kind":["lib"],"src_path":source}]}]});
    let meta = metadata(&lib.canonicalize().expect("Cargo metadata path"));
    let read = |path: &Path| {
        Ok(if path == Path::new("src/lib.rs") {
            Some(format!(r#"#[path="./{name}.rs"] mod {name};"#).into_bytes())
        } else if path.as_os_str() == Path::new(&file).as_os_str() {
            Some(Vec::new())
        } else {
            None
        })
    };
    let targets = source_targets_at(root, Path::new(&file), &meta, &read).expect("captured source");
    assert_eq!(targets.first().expect("target").module(), [name]);
    let abs_targets =
        source_targets_at(root, &root.join(&file), &meta, &read).expect("absolute captured");
    assert_eq!(abs_targets.first().expect("abs target").module(), [name]);
    assert!(source_targets_at(root, Path::new("src/live.rs"), &meta, &read).is_err());
    let virtual_root = root.join("captured");
    let snapshot = metadata(&virtual_root.join("src/lib.rs"));
    let virtual_targets = source_targets_at(&virtual_root, Path::new(&file), &snapshot, &read)
        .expect("an absolute snapshot root needs no live checkout");
    assert_eq!(
        virtual_targets.first().expect("captured target").module(),
        [name]
    );
    let invalid_root = lib.join(name);
    let reason = invalid_root
        .canonicalize()
        .expect_err("a source file cannot contain a checkout");
    assert!(matches!(
        source_targets_at(&invalid_root, Path::new(&file), &meta, &read).expect_err("invalid root"),
        WorkspaceError::Io(err) if err.kind() == reason.kind()
    ));
}

/// Two workspace packages can each import the same physical source file.
fn shared_source(root: &Path, foreign_source: &Path, metadata: &serde_json::Value) {
    fs::write(foreign_source, "#[path=\"../../src/child.rs\"] mod shared;")
        .expect("cross-package declaration");
    assert_eq!(
        source_targets(root, Path::new("src/child.rs"), metadata)
            .expect("two targets share source")
            .len(),
        2
    );
    fs::write(foreign_source, "").expect("restore second target");
}

/// Reject a symlinked module source file on Unix hosts.
#[cfg(unix)]
fn reject_symlink_module(root: &Path, library: &Path, metadata: &serde_json::Value, owner: &str) {
    use std::os::unix::fs::symlink;
    let alias = root.join("src/alias.rs");
    symlink("child.rs", &alias).expect("source alias");
    fs::write(library, format!(r#"#[path="alias.rs"] mod {owner};"#)).expect("module declaration");
    let error = source_targets(root, Path::new("src/child.rs"), metadata)
        .expect_err("reading an aliased source would misattribute its owner");
    assert!(matches!(
        error,
        WorkspaceError::NonRegularPath { path }
            if path == root.canonicalize().expect("canonical root").join("src/alias.rs")
    ));
}

/// Reject aliased sources, unreadable paths, and ambiguous path attributes.
fn ambiguous_paths(root: &Path, library: &Path, metadata: &serde_json::Value, owner: &str) {
    #[cfg(unix)]
    reject_symlink_module(root, library, metadata, owner);
    let invalid = root.join("src/child.rs/inner.rs");
    let reason = invalid
        .canonicalize()
        .expect_err("source is not a directory");
    fs::write(
        library,
        format!(r#"#[path="child.rs/inner.rs"] mod {owner};"#),
    )
    .expect("write inaccessible module declaration");
    assert!(matches!(
        source_targets(root, Path::new("src/child.rs"), metadata)
            .expect_err("propagate the unreadable path"),
        WorkspaceError::Io(err) if err.kind() == reason.kind()
    ));
    for paths in [
        r#"#[path="alias/../child.rs"]"#,
        r#"#[path="child.rs"] #[path="orphan.rs"]"#,
        r#"#[path=#[attribute] "child.rs"]"#,
    ] {
        fs::write(library, format!("{paths} mod {owner};")).expect("module declaration");
        assert!(
            source_targets(root, Path::new("src/child.rs"), metadata).is_err(),
            "{paths}"
        );
    }
}

/// Construct a real package graph with ambiguous, unrelated and explicitly declared modules.
pub(in crate::workspace) fn target_graph(owner: &str) {
    let temporary = tempfile::tempdir().expect("temporary package");
    let root = temporary.path();
    fs::create_dir_all(root.join("src/sub")).expect("nested module");
    fs::create_dir_all(root.join("other/src")).expect("external crate");
    let foreign_source = root.join("other/src/lib.rs");
    fs::write(&foreign_source, "").expect("second workspace target");
    let package = |directory: &Path, id: &str| {
        json!({"id":id, "name":id,
        "manifest_path":directory.join("Cargo.toml"),"targets":[{"name":id,"kind":["lib"],"src_path":directory.join("src/lib.rs")}]})
    };
    let metadata = json!({"workspace_members":["pkg","other"],"packages":[package(root,"pkg"),package(&root.join("other"),"other"),package(root,"excluded")]});
    let library = root.join("src/lib.rs");
    let module = root.join("src/child.rs");
    fs::write(
        &library,
        format!("vstd::prelude::verus!{{ #[path=\"child.rs\"] mod {owner}; }} mod sub;"),
    )
    .expect("temporary workspace fixture");
    fs::write(&module, "").expect("temporary workspace fixture");
    fs::write(root.join("src/sub/mod.rs"), "mod deep;").expect("temporary workspace fixture");
    fs::write(root.join("src/sub/deep.rs"), "").expect("temporary workspace fixture");
    let resolve = |name: &str| source_targets(root, Path::new(name), &metadata);
    let root_target = resolve("src/lib.rs").expect("target root");
    assert_eq!(root_target.len(), 1);
    let target = root_target.first().expect("temporary workspace fixture");
    assert_eq!(
        (
            target.package.as_inner().as_str(),
            target.name.as_inner().as_str(),
            target.kind.as_str()
        ),
        ("pkg", "pkg", "lib")
    );
    assert_eq!(target.module(), Vec::<String>::new().as_slice());
    let child = resolve("src/child.rs").expect("path alias");
    assert_eq!(child.len(), 1);
    assert_eq!(
        child.first().expect("temporary workspace fixture").module(),
        [owner]
    );
    assert_eq!(
        resolve("src/sub/deep.rs")
            .expect("temporary workspace fixture")
            .first()
            .expect("temporary workspace fixture")
            .module(),
        ["sub", "deep"]
    );
    shared_source(root, &foreign_source, &metadata);
    ambiguous_paths(root, &library, &metadata, owner);
    fs::write(root.join("src/orphan.rs"), "").expect("temporary workspace fixture");
    assert!(resolve("src/orphan.rs").is_err());
    fs::write(
        &library,
        format!("#[path=\"child.rs\"] mod {owner}; #[path=\"child.rs\"] mod second;"),
    )
    .expect("temporary workspace fixture");
    assert!(matches!(
        resolve("src/child.rs").expect_err("ambiguous or unsupported source scope"),
        WorkspaceError::MultipleModulePaths {
            path,
            target: found_target
        } if path.ends_with("src/child.rs") && found_target == "pkg"
    ));
    fs::write(&library, "mod sub;").expect("temporary workspace fixture");
    fs::write(root.join("src/sub.rs"), "").expect("temporary workspace fixture");
    assert!(matches!(
        resolve("src/sub/deep.rs").expect_err("ambiguous or unsupported source scope"),
        WorkspaceError::MultipleModuleSources {
            module: found_module
        } if found_module == "sub"
    ));
    fs::write(
        &library,
        format!("#[cfg_attr(thing, path=\"child.rs\")] mod {owner};"),
    )
    .expect("temporary workspace fixture");
    assert!(matches!(
        resolve("src/child.rs").expect_err("ambiguous or unsupported source scope"),
        WorkspaceError::ConditionalModulePath { name } if name == owner
    ));
    fs::write(
        &library,
        format!("#[cfg_attr(thing, cold)] #[path=\"child.rs\"] mod {owner};"),
    )
    .expect("temporary workspace fixture");
    assert!(resolve("src/child.rs").is_ok());
    fs::write(&library, "other!{ nonsense code } mod untouched;")
        .expect("temporary workspace fixture");
    assert!(matches!(
        resolve("src/child.rs").expect_err("ambiguous or unsupported source scope"),
        WorkspaceError::UnownedSource { path } if path == Path::new("src/child.rs")
    ));
}

/// Exercise `required-features`, `features.default` closure, and `test = false` target eligibility.
pub(in crate::workspace) fn target_eligibility_controls(feature: &str) {
    let (temporary, metadata) = eligibility_fixture(feature);
    let root = temporary.path();

    // 1. Inactive feature-gated target with conditional path must not poison unrelated lib files.
    let router = source_targets(root, Path::new("src/router.rs"), &metadata)
        .expect("inactive fuzz target must not poison unrelated lib file");
    assert_eq!(router.len(), 1);
    assert_eq!(router.first().expect("lib").name.as_inner(), "pkg");

    // 2. Shared file included by an inactive feature-gated bin must not cause false ambiguity.
    let shared = source_targets(root, Path::new("src/wire_input_invariants.rs"), &metadata)
        .expect("inactive fuzz target must not cause false ambiguity");
    assert_eq!(shared.len(), 1);
    assert_eq!(shared.first().expect("lib").name.as_inner(), "pkg");

    // 3. Querying the inactive feature-gated target root itself must fail closed clearly,
    //    while an undeclared orphan file must not be misattributed to an inactive target.
    let inactive_err = source_targets(root, Path::new("fuzz/wire_input.rs"), &metadata)
        .expect_err("inactive feature-gated target must fail closed");
    assert!(matches!(
        inactive_err,
        WorkspaceError::TargetRequiresNonDefaultFeatures { name }
            if name == "wire-input"
    ));
    let orphan_err = source_targets(root, Path::new("src/orphan.rs"), &metadata)
        .expect_err("undeclared orphan must fail closed");
    assert!(matches!(
        orphan_err,
        WorkspaceError::UnownedSource { path }
            if path == Path::new("src/orphan.rs")
    ));

    // 4. Weak dep? syntax must not activate a feature; transitive default + non-weak dep/feat must.
    let enabled = source_targets(root, Path::new("src/bin/enabled_cli.rs"), &metadata)
        .expect("default-enabled required-features target");
    assert_eq!(enabled.len(), 1);
    assert_eq!(enabled.first().expect("cli").name.as_inner(), "enabled-cli");
    let weak_err = source_targets(root, Path::new("src/bin/weak_only.rs"), &metadata)
        .expect_err("weak feature syntax must not enable required-features");
    assert!(matches!(
        weak_err,
        WorkspaceError::TargetRequiresNonDefaultFeatures { name } if name == "weak-only"
    ));
    let ext_err = source_targets(root, Path::new("src/bin/ext_only.rs"), &metadata)
        .expect_err("external crate dep/feat must not enable a local feature");
    assert!(matches!(
        ext_err,
        WorkspaceError::TargetRequiresNonDefaultFeatures { name } if name == "ext-only"
    ));

    // 5. Active target with test = false must fail closed when selected, naming the target.
    let untestable_err = source_targets(root, Path::new("src/bin/no_tests.rs"), &metadata)
        .expect_err("test = false target must fail closed");
    assert!(matches!(
        untestable_err,
        WorkspaceError::TargetDisablesTests { name }
            if name == "no-tests"
    ));

    malformed_target_metadata(root);
}

/// Build a temporary workspace and Cargo metadata covering feature-gated and `test = false` targets.
fn eligibility_fixture(feature: &str) -> (tempfile::TempDir, serde_json::Value) {
    let temporary = tempfile::tempdir().expect("eligibility fixture");
    let root = temporary.path();
    fs::create_dir_all(root.join("src/bin")).expect("src dirs");
    fs::create_dir_all(root.join("fuzz")).expect("fuzz dir");
    fs::write(
        root.join("src/lib.rs"),
        "mod router; mod wire_input_invariants;",
    )
    .expect("lib");
    for file in [
        "src/router.rs",
        "src/wire_input_invariants.rs",
        "src/orphan.rs",
        "src/bin/enabled_cli.rs",
        "src/bin/weak_only.rs",
        "src/bin/ext_only.rs",
    ] {
        fs::write(root.join(file), "").expect("source fixture");
    }
    // Active test = false binaries with conditional path and shared file include must not poison lib.
    fs::write(
        root.join("src/bin/no_tests.rs"),
        "#[cfg_attr(fuzzing, path = \"../wire_input_invariants.rs\")] mod wire_input_invariants;",
    )
    .expect("no tests");
    fs::write(
        root.join("src/bin/no_tests_shared.rs"),
        "#[path = \"../wire_input_invariants.rs\"] mod wire_input_invariants;",
    )
    .expect("no tests shared");
    fs::write(
        root.join("fuzz/wire_input.rs"),
        "#[cfg_attr(fuzzing, path = \"../src/wire_input_invariants.rs\")] mod wire_input_invariants;",
    )
    .expect("fuzz");
    fs::write(
        root.join("fuzz/wire_input_shared.rs"),
        "#[path = \"../src/wire_input_invariants.rs\"] mod wire_input_invariants;",
    )
    .expect("fuzz shared");
    let fuzz_feature = format!("{feature}_fuzz");
    let weak_feature = format!("{feature}_weak");
    let metadata = json!({
        "workspace_members": ["pkg"],
        "packages": [{
            "id": "pkg",
            "name": "pkg",
            "manifest_path": root.join("Cargo.toml"),
            "features": {
                "default": ["tier_a", "cyc_a"],
                "tier_a": ["tier_b", format!("{weak_feature}?/sub"), "dep:hidden_dep", "ext_dep/sub"],
                "tier_b": ["opt_dep/sub"],
                "opt_dep": ["dep:opt_dep"],
                "cyc_a": ["cyc_b"],
                "cyc_b": ["cyc_a"],
                fuzz_feature.clone(): [],
                weak_feature.clone(): [],
            },
            "targets": [
                {"name": "pkg", "kind": ["lib"], "src_path": root.join("src/lib.rs"), "test": true},
                {"name": "wire-input", "kind": ["bin"], "src_path": root.join("fuzz/wire_input.rs"), "required-features": [fuzz_feature], "test": false},
                {"name": "wire-input-shared", "kind": ["bin"], "src_path": root.join("fuzz/wire_input_shared.rs"), "required-features": [fuzz_feature], "test": false},
                {"name": "enabled-cli", "kind": ["bin"], "src_path": root.join("src/bin/enabled_cli.rs"), "required-features": ["default", "tier_b", "opt_dep"], "test": true},
                {"name": "weak-only", "kind": ["bin"], "src_path": root.join("src/bin/weak_only.rs"), "required-features": [weak_feature], "test": true},
                {"name": "ext-only", "kind": ["bin"], "src_path": root.join("src/bin/ext_only.rs"), "required-features": ["ext_dep"], "test": true},
                {"name": "no-tests", "kind": ["bin"], "src_path": root.join("src/bin/no_tests.rs"), "test": false},
                {"name": "no-tests-shared", "kind": ["bin"], "src_path": root.join("src/bin/no_tests_shared.rs"), "test": false}
            ]
        }]
    });
    (temporary, metadata)
}

/// Verify malformed `features`, `required-features`, and `test` metadata fields fail closed.
fn malformed_target_metadata(root: &Path) {
    for (label, bad_metadata) in [
        (
            "bad required-features type",
            json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[
                {"name":"pkg","kind":["lib"],"src_path":root.join("src/lib.rs"),"required-features":"fuzz"}
            ]}]}),
        ),
        (
            "bad required-features entry",
            json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[
                {"name":"pkg","kind":["lib"],"src_path":root.join("src/lib.rs"),"required-features":["missing", true]}
            ]}]}),
        ),
        (
            "bad test flag",
            json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[
                {"name":"pkg","kind":["lib"],"src_path":root.join("src/lib.rs"),"test":"yes"}
            ]}]}),
        ),
        (
            "bad features table",
            json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","features":["bad"],"targets":[
                {"name":"pkg","kind":["lib"],"src_path":root.join("src/lib.rs")}
            ]}]}),
        ),
        (
            "bad features entry",
            json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","features":{"a":[false]},"targets":[
                {"name":"pkg","kind":["lib"],"src_path":root.join("src/lib.rs")}
            ]}]}),
        ),
        (
            "null workspace member",
            json!({"workspace_members":[null],"packages":[{"name":"pkg","targets":[
                {"name":"pkg","kind":["lib"],"src_path":root.join("src/lib.rs")}
            ]}]}),
        ),
        (
            "bad target kind entry",
            json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[
                {"name":"pkg","kind":["lib", true],"src_path":root.join("src/lib.rs")}
            ]}]}),
        ),
        (
            "bad inactive target src_path",
            json!({"workspace_members":["pkg"],"packages":[{"id":"pkg","name":"pkg","targets":[
                {"name":"pkg","kind":["lib"],"src_path":root.join("src/lib.rs")},
                {"name":"wire-input","kind":["bin"],"src_path":true,"required-features":["fuzz"]}
            ]}]}),
        ),
    ] {
        assert!(
            source_targets(root, Path::new("src/router.rs"), &bad_metadata).is_err(),
            "{label}"
        );
    }
}

/// Exercise `workspace_member_packages` filtering and fail-closed validation.
pub(in crate::workspace) fn member_packages_controls(member: &str) {
    let other = format!("{member}_dep");
    let metadata = json!({
        "workspace_members": [member],
        "packages": [
            {"id": member, "name": member},
            {"id": other, "name": other},
        ]
    });
    let members = workspace_member_packages(&metadata).expect("workspace members");
    assert_eq!(members.len(), 1);
    assert_eq!(
        members.first().and_then(|pkg| pkg["name"].as_str()),
        Some(member)
    );
    for bad in [
        json!({"workspace_members": [member]}),
        json!({"packages": []}),
        json!({"workspace_members": [null], "packages": [{"name": member}]}),
    ] {
        assert!(workspace_member_packages(&bad).is_err(), "{bad}");
    }
}

/// Exercise `testable_target_sources` filtering, normalization, and fail-closed validation.
pub(in crate::workspace) fn testable_sources_controls(feature: &str) {
    let root = Path::new("/virtual-workspace");
    let pkg = json!({
        "id": "app",
        "name": "app",
        "features": {"default": [], feature: []},
        "targets": [
            {"name": "app", "kind": ["lib"], "src_path": root.join("crates/app/src/../custom/lib.rs"), "test": true},
            {"name": "wire-input", "kind": ["bin"], "src_path": root.join("fuzz/wire_input.rs"), "required-features": [feature], "test": false},
            {"name": "no-tests", "kind": ["bin"], "src_path": root.join("src/bin/no_tests.rs"), "test": false},
            {"name": "demo", "kind": ["example"], "src_path": root.join("demo.rs"), "test": false},
            {"name": "build", "kind": ["custom-build"], "src_path": root.join("build.rs"), "test": false}
        ]
    });
    let sources = testable_target_sources(root, root, &pkg).expect("testable sources");
    assert_eq!(sources, [PathBuf::from("crates/app/custom/lib.rs")]);
    for bad in [
        json!({"id": "app", "name": "app"}),
        json!({"id": "app", "targets": [{"name": "a", "kind": [true], "src_path": root.join("src/lib.rs")}]}),
        json!({"id": "app", "targets": [{"name": "a", "kind": ["bin"], "src_path": true, "test": false}]}),
    ] {
        assert!(testable_target_sources(root, root, &bad).is_err(), "{bad}");
    }
}
