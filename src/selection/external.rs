//! Resolve separately stored test modules through the owning production file.

use super::{SelectionError, index::Index};
use crate::{
    foundation::is_verus_wrapper,
    parser::parse_file,
    workspace::graph::{ModuleFile, explicit_module_path, is_test_module, resolve_module_path},
};
use quote::ToTokens as _;
use std::{
    fs,
    path::{Path, PathBuf},
};
use verus_syn::{Item, token::Brace};

/// Index the production owner and referenced test modules using only one revision's bytes.
pub(super) fn parse(
    owner: &ModuleFile,
    root: &Path,
    wanted: &Path,
    read: &(impl Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError> + ?Sized),
) -> Result<Index, SelectionError> {
    use core::str::from_utf8;
    let file = owner.file().strip_prefix(root)?;
    let requested_exists = read(wanted)?.is_some();
    let code = read(file)?.unwrap_or_default();
    let source = from_utf8(&code).map_err(|source| SelectionError::Utf8AtPath {
        path: file.to_path_buf(),
        source,
    })?;
    let mut syntax = parse_file(source)?;
    let directory = owner.directory().strip_prefix(root)?;
    let attribute_base = file.parent().unwrap_or_else(|| Path::new(""));
    let mut found = wanted == file;
    let mut chain = vec![file.to_owned()];
    expand(
        &mut syntax.items,
        directory,
        attribute_base,
        false,
        wanted,
        &mut found,
        &mut chain,
        read,
    )?;
    if requested_exists && !found {
        return Err(SelectionError::OutsideDeclaredTestModules {
            owner: file.to_path_buf(),
            wanted: wanted.to_path_buf(),
        });
    }
    Index::from_source(owner.module(), source, syntax).map_err(|err| SelectionError::FileContext {
        path: file.to_path_buf(),
        source: Box::new(err),
    })
}

/// Read the captured working bytes and rooted regular files for a policy edit.
pub(super) fn working_file(
    root: &Path,
    supplied: &Path,
    source: &str,
    requested: &Path,
) -> Result<Option<Vec<u8>>, SelectionError> {
    use std::io::ErrorKind;
    if supplied == requested {
        return Ok(Some(source.as_bytes().to_vec()));
    }
    let path: PathBuf = root.join(requested);
    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
        return Err(SelectionError::NonRegularSourcePath { path });
    }
    match path.canonicalize() {
        Ok(real) if real == path => Ok(Some(fs::read(real)?)),
        Ok(_) => Err(SelectionError::NonRegularSourcePath { path }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SelectionError::IoAtPath {
            path,
            source: error,
        }),
    }
}

/// Resolve a relative explicit `#[path = "..."]` inside the captured repository.
fn relative_custom_path(
    attribute_base: &Path,
    name: &str,
    path: &str,
) -> Result<PathBuf, SelectionError> {
    if Path::new(path).is_absolute() {
        return Err(SelectionError::AbsoluteModulePath {
            name: name.to_owned(),
        });
    }
    Ok(resolve_module_path(attribute_base, path)?)
}

/// Load an out-of-line test module file along with its child and attribute directories.
#[expect(
    clippy::single_call_fn,
    reason = "keep explicit and default external test-file resolution separate from AST recursion"
)]
fn external_test_file(
    child: PathBuf,
    attribute_base: &Path,
    name: &str,
    custom: Option<&str>,
    read: &(impl Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError> + ?Sized),
) -> Result<(PathBuf, Vec<u8>, PathBuf, PathBuf), SelectionError> {
    if let Some(path) = custom {
        let route = relative_custom_path(attribute_base, name, path)?;
        let bytes = read(&route)?.ok_or_else(|| SelectionError::ExpectedOneExternalTestFile {
            path: route.clone(),
        })?;
        let base = route.parent().map_or_else(PathBuf::new, Path::to_path_buf);
        return Ok((route, bytes, base.clone(), base));
    }
    let flat = child.with_extension("rs");
    let nested = child.join("mod.rs");
    let (file, bytes) = match (read(&flat)?, read(&nested)?) {
        (Some(bytes), None) => (flat, bytes),
        (None, Some(bytes)) => (nested, bytes),
        _ => {
            return Err(SelectionError::ExpectedOneExternalTestFile { path: child });
        }
    };
    let attr_base = file.parent().map_or_else(PathBuf::new, Path::to_path_buf);
    Ok((file, bytes, child, attr_base))
}

/// Expand test modules through the same repository tree as their production owner.
#[expect(
    clippy::too_many_arguments,
    reason = "module expansion carries child and attribute directories alongside cycle and target tracking"
)]
fn expand(
    items: &mut [Item],
    directory: &Path,
    attribute_base: &Path,
    in_suite: bool,
    wanted: &Path,
    found: &mut bool,
    chain: &mut Vec<PathBuf>,
    read: &(impl Fn(&Path) -> Result<Option<Vec<u8>>, SelectionError> + ?Sized),
) -> Result<(), SelectionError> {
    use core::str::from_utf8;
    use verus_syn::ext::IdentExt as _;
    for item in items {
        if let Item::Macro(mac) = item {
            if is_verus_wrapper(mac) {
                let mut file = verus_syn::parse2::<verus_syn::File>(mac.mac.tokens.clone())
                    .map_err(SelectionError::VerusMacroParse)?;
                expand(
                    &mut file.items,
                    directory,
                    attribute_base,
                    in_suite,
                    wanted,
                    found,
                    chain,
                    read,
                )?;
                mac.mac.tokens = file.to_token_stream();
            }
            continue;
        }
        let Item::Mod(module) = item else { continue };
        let name = module.ident.unraw().to_string();
        let child = directory.join(&name);
        let test = in_suite || is_test_module(module);
        if !test && module.content.is_none() {
            continue;
        }
        let custom = explicit_module_path(&module.attrs, &name)?;
        if let Some((_, body)) = &mut module.content {
            let inline_dir = match custom.as_deref() {
                Some(path) => relative_custom_path(attribute_base, &name, path)?,
                None => child,
            };
            expand(
                body,
                &inline_dir,
                &inline_dir,
                test,
                wanted,
                found,
                chain,
                read,
            )?;
            continue;
        }
        let (file, bytes, next_dir, next_attr_base) =
            external_test_file(child, attribute_base, &name, custom.as_deref(), read)?;
        if chain.contains(&file) {
            return Err(SelectionError::RecursiveModule { path: file });
        }
        *found |= file == wanted;
        let content = from_utf8(&bytes).map_err(|source| SelectionError::Utf8AtPath {
            path: file.clone(),
            source,
        })?;
        let mut parsed = parse_file(content).map_err(|source| SelectionError::ParseAtPath {
            path: file.clone(),
            source,
        })?;
        chain.push(file);
        expand(
            &mut parsed.items,
            &next_dir,
            &next_attr_base,
            test,
            wanted,
            found,
            chain,
            read,
        )?;
        chain.pop();
        module.attrs.extend(parsed.attrs);
        module.content = Some((Brace::default(), parsed.items));
        module.semi = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    mod working_file {
        #[test]
        fn reads_only_the_supplied_source_and_regular_files() {
            super::super::test_support::current_source("main");
        }
    }

    mod parse {
        #[test]
        fn loads_each_declared_test_file_in_the_owning_module() {
            super::super::test_support::load_modules("value");
        }
    }
}

#[cfg(test)]
mod proptests {
    mod working_file {
        use crate::selection::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases())]
            #[test] fn reads_the_supplied_image_for_each_generated_name(name in "item_[a-z]{1,6}") {
                super::super::test_support::current_source(&name);
            }
        }
    }

    mod parse {
        use crate::selection::test_support::cases;
        proptest::proptest! {
                #![proptest_config(cases())]
            #[test]
            fn associates_historical_bytes_with_only_the_named_file(name in "value_[a-z]{1,6}") {
                super::super::test_support::load_modules(&name);
            }
        }
    }
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "report which test-module fixture failed"
    )]
    extern crate alloc;
    use super::parse;
    use crate::{
        selection::source_targets_at,
        workspace::{WorkspaceError, graph::ModuleFile},
    };
    use alloc::collections::BTreeMap;
    use serde_json::json;
    use std::path::{Path, PathBuf};

    /// Distinguish supplied bytes, disk bytes, missing files, and symbolic links.
    pub(super) fn current_source(name: &str) {
        use super::{fs, working_file};
        let tmp = tempfile::tempdir().expect("files");
        let root = tmp.path().canonicalize().expect("root");
        let file = PathBuf::from(format!("{name}.rs"));
        let other = Path::new("other.rs");
        fs::write(root.join(&file), "disk").expect("file");
        fs::write(root.join(other), "other").expect("other");
        assert_eq!(
            working_file(&root, &file, "captured", &file).expect("captured"),
            Some(b"captured".to_vec())
        );
        assert_eq!(
            working_file(&root, &file, "captured", other).expect("disk"),
            Some(b"other".to_vec())
        );
        assert_eq!(
            working_file(&root, &file, "captured", Path::new("missing.rs")).expect("missing"),
            None
        );
        assert!(matches!(
            working_file(&root, &file, "captured", Path::new("")).expect_err("directory read"),
            super::SelectionError::Io(_)
        ));
        let beneath_file = other.join(&file);
        let error = working_file(&root, &file, "captured", &beneath_file)
            .expect_err("a regular file cannot contain a source file");
        assert!(matches!(
            error,
            super::SelectionError::IoAtPath { path, source }
                if path == root.join(&beneath_file) && !source.to_string().is_empty()
        ));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alias = Path::new("link.rs");
            symlink(root.join(other), root.join(alias)).expect("link");
            assert!(matches!(
                working_file(&root, &file, "captured", alias).expect_err("symlink"),
                super::SelectionError::NonRegularSourcePath { path } if path == root.join(alias)
            ));
            let dangling = Path::new("dangling.rs");
            symlink("missing.rs", root.join(dangling)).expect("dangling link");
            assert!(matches!(
                working_file(&root, &file, "captured", dangling).expect_err("dangling symlink"),
                super::SelectionError::NonRegularSourcePath { path } if path == root.join(dangling)
            ));
            fs::create_dir_all(root.join("real_sub")).expect("real subdir");
            fs::write(root.join("real_sub/mod.rs"), "sub").expect("real subdir mod");
            symlink("real_sub", root.join("sub_link")).expect("symlinked subdir");
            assert!(matches!(
                working_file(&root, &file, "captured", Path::new("sub_link/mod.rs"))
                    .expect_err("file inside symlinked directory"),
                super::SelectionError::NonRegularSourcePath { path }
                    if path == root.join("sub_link/mod.rs")
            ));
        }
    }

    /// Read independently captured source images without consulting the checkout.
    pub(super) fn load_modules(name: &str) {
        let root = Path::new("/captured");
        let lib = Path::new("lib.rs");
        let suite = PathBuf::from(format!("tests/{name}/mod.rs"));
        let mut image = BTreeMap::from([
            (
                lib.to_owned(),
                format!("pub fn {name}() {{}} mod unrelated; #[cfg(test)] mod tests;"),
            ),
            (PathBuf::from("tests.rs"), format!("mod {name};")),
            (suite.clone(), "#[test] fn original(){}".to_owned()),
        ]);
        let metadata = json!({"workspace_members":["p"],"packages":[{"id":"p","name":"p","targets":[{"name":"p","kind":["lib"],"src_path":root.join(lib)}]}]});
        let read_from = |files: &BTreeMap<PathBuf, String>, requested: &Path| {
            Ok(files
                .get(requested)
                .map(|source| source.as_bytes().to_vec()))
        };
        let targets = source_targets_at(root, lib, &metadata, &|requested| {
            read_from(&image, requested).map_err(WorkspaceError::source_read)
        })
        .expect("captured library target");
        let owner = targets.first().expect("one owner").source();
        let snapshot = |files: &BTreeMap<PathBuf, String>, wanted: &Path| {
            parse(owner, root, wanted, &|requested| {
                read_from(files, requested)
            })
        };
        let loaded = snapshot(&image, lib).expect("file suite");
        assert_eq!(loaded.functions.len(), 1);
        assert!(loaded.suites.values().any(|body| body.contains("original")));
        let mut verus_image = image.clone();
        verus_image.insert(
            lib.to_owned(),
            format!("vstd::prelude::verus! {{ pub fn {name}() {{}} #[cfg(test)] mod tests; }}"),
        );
        let verus_loaded = snapshot(&verus_image, &suite).expect("verus external suite");
        assert_eq!(verus_loaded.functions.len(), 1);
        assert!(verus_loaded.functions.values().all(|item| item.verus));
        assert!(
            verus_loaded
                .suites
                .values()
                .any(|body| body.contains("original"))
        );
        verus_image.insert(lib.to_owned(), "::vstd::prelude::verus! { fn }".into());
        assert!(matches!(
            snapshot(&verus_image, lib).expect_err("malformed verus block"),
            super::SelectionError::VerusMacroParse(_)
        ));
        image.insert(suite.clone(), "#[test] fn historical(){}".into());
        let old = snapshot(&image, &suite).expect("historical image");
        assert!(old.suites.values().any(|body| body.contains("historical")));
        assert!(old.suites.values().all(|body| !body.contains("original")));
        image.insert(PathBuf::from("outside.rs"), String::new());
        assert!(matches!(
            snapshot(&image, Path::new("outside.rs")).expect_err("outside"),
            super::SelectionError::OutsideDeclaredTestModules {
                owner: found_owner,
                wanted,
            } if found_owner == lib && wanted == Path::new("outside.rs")
        ));
        reject_invalid_path_attributes(root, lib, owner, &image);
        load_explicit_path_modules(name, root, lib, &metadata, owner);
        image.insert(PathBuf::from("tests/mod.rs"), String::new());
        assert!(matches!(
            snapshot(&image, lib).expect_err("ambiguous modules"),
            super::SelectionError::ExpectedOneExternalTestFile { path }
                if path == Path::new("tests")
        ));
    }

    /// Reject conditional and absolute `#[path]` attributes on external and inline test modules.
    #[expect(
        clippy::single_call_fn,
        reason = "keep invalid path rejection fixtures separate from valid explicit-path fixtures"
    )]
    fn reject_invalid_path_attributes(
        root: &Path,
        lib: &Path,
        owner: &ModuleFile,
        image: &BTreeMap<PathBuf, String>,
    ) {
        let read_from = |files: &BTreeMap<PathBuf, String>, requested: &Path| {
            Ok(files
                .get(requested)
                .map(|source| source.as_bytes().to_vec()))
        };
        for source in [
            "#[cfg_attr(test,path=\"alias.rs\")] #[cfg(test)] mod tests;",
            "#[cfg_attr(test,path=\"alias.rs\")] mod inline { #[cfg(test)] mod tests; }",
        ] {
            let mut custom = image.clone();
            custom.insert(lib.to_owned(), source.into());
            assert!(
                matches!(
                    parse(owner, root, lib, &|requested| {
                        read_from(&custom, requested)
                    })
                    .expect_err(source),
                    super::SelectionError::Workspace(WorkspaceError::ConditionalModulePath {
                        name,
                    }) if !name.is_empty()
                ),
                "{source}"
            );
        }
        for source in [
            "#[path=\"/abs.rs\"] #[cfg(test)] mod tests;",
            "#[path=\"/abs\"] mod inline { #[cfg(test)] mod tests; }",
        ] {
            let mut custom = image.clone();
            custom.insert(lib.to_owned(), source.into());
            assert!(
                matches!(
                    parse(owner, root, lib, &|requested| {
                        read_from(&custom, requested)
                    })
                    .expect_err(source),
                    super::SelectionError::AbsoluteModulePath { name } if !name.is_empty()
                ),
                "{source}"
            );
        }
    }

    /// Exercise explicit `#[path]` external test modules, inline `#[path]`, missing files, and cycles.
    #[expect(
        clippy::single_call_fn,
        reason = "keep explicit path fixtures separate from base external-module cases"
    )]
    fn load_explicit_path_modules(
        name: &str,
        root: &Path,
        lib: &Path,
        metadata: &serde_json::Value,
        owner: &ModuleFile,
    ) {
        let read_from = |files: &BTreeMap<PathBuf, String>, requested: &Path| {
            Ok(files
                .get(requested)
                .map(|source| source.as_bytes().to_vec()))
        };
        let nested_owner = PathBuf::from("client/generate.rs");
        let nested_test = PathBuf::from("client/generate_test.rs");
        let nested_sub = PathBuf::from("client/sub.rs");
        let mut sibling_image = BTreeMap::from([
            (lib.to_owned(), "mod client;".into()),
            (PathBuf::from("client/mod.rs"), "pub mod generate;".into()),
            (
                nested_owner.clone(),
                format!(
                    "pub fn {name}() {{}} #[cfg(test)] #[path = \"generate_test.rs\"] mod tests;"
                ),
            ),
            (
                nested_test.clone(),
                format!("mod sub; #[test] fn checks_{name}() {{}}"),
            ),
            (nested_sub, "#[test] fn nested_helper_test() {}".into()),
        ]);
        let sibling_targets = source_targets_at(root, &nested_test, metadata, &|requested| {
            read_from(&sibling_image, requested).map_err(WorkspaceError::source_read)
        })
        .expect("target for explicit #[path] test file");
        let sibling_owner = sibling_targets
            .first()
            .expect("one sibling owner")
            .owner()
            .expect("external test owner");
        let sibling_loaded = parse(sibling_owner, root, &nested_test, &|requested| {
            read_from(&sibling_image, requested)
        })
        .expect("explicit #[path] external test module");
        assert_eq!(sibling_loaded.functions.len(), 1);
        assert!(
            sibling_loaded
                .suites
                .values()
                .any(|body| body.contains(&format!("checks_{name}")))
        );
        sibling_image.remove(&nested_test);
        assert!(matches!(
            parse(sibling_owner, root, &nested_owner, &|requested| {
                read_from(&sibling_image, requested)
            })
            .expect_err("missing explicit test file"),
            super::SelectionError::ExpectedOneExternalTestFile { path }
                if path == Path::new("client/generate_test.rs")
        ));
        sibling_image.insert(
            nested_test,
            "#[path = \"generate_test.rs\"] mod loop_back;".into(),
        );
        assert!(matches!(
            parse(sibling_owner, root, &nested_owner, &|requested| {
                read_from(&sibling_image, requested)
            })
            .expect_err("recursive explicit test module"),
            super::SelectionError::RecursiveModule { path }
                if path == Path::new("client/generate_test.rs")
        ));
        let inline_test = PathBuf::from("custom/tests.rs");
        let inline_image = BTreeMap::from([
            (
                lib.to_owned(),
                format!(
                    "#[path = \"custom\"] mod inner {{ pub fn {name}() {{}} #[cfg(test)] mod tests; }}"
                ),
            ),
            (
                inline_test.clone(),
                format!("#[test] fn inline_{name}() {{}}"),
            ),
        ]);
        let inline_loaded = parse(owner, root, &inline_test, &|requested| {
            read_from(&inline_image, requested)
        })
        .expect("inline #[path] external test module");
        assert!(
            inline_loaded
                .suites
                .values()
                .any(|body| body.contains(&format!("inline_{name}")))
        );
    }
}
