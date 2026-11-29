//! Identify declaration-only changes and run the actual Cargo project checks.

#![expect(
    clippy::question_mark_used,
    reason = "propagate failed checks to the incomplete verdict"
)]
#![expect(
    clippy::single_call_fn,
    reason = "the CLI calls these phase boundaries directly"
)]

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet};
use quote::ToTokens as _;
use std::path::Path;
use verus_syn::{
    Attribute, Expr, File, Item, Lit, Meta, Token, punctuated::Punctuated, visit::Visit,
};

/// A nominal type may also occupy the value namespace through its constructor.
#[derive(Clone, Copy, Eq, PartialEq)]
enum NominalNamespace {
    /// A tuple struct adds a function in the value namespace.
    TupleConstructor,
    /// A declaration with a type name only.
    Type,
    /// A unit struct adds a value of its own type.
    UnitConstructor,
}

/// Namespaces indexed by module path and nominal name.
type NominalBindings = BTreeMap<(Vec<String>, String), NominalNamespace>;

/// Retain syntax that needs an executable owner or explicit support.
/// A declaration is eligible only if its fields contain no executable expression or macro.
#[derive(Default)]
struct Declaration {
    /// Whether the declaration contains syntax requiring a separate owner.
    unsupported: bool,
}

/// Context for additions whose executable owners were independently selected in this diff.
struct Routing<'source> {
    /// Where the Cargo-resolved parent module looks up external children.
    directory: &'source Path,
    /// Whether the current source owns independently selected executable code.
    file_selected: bool,
    /// Whether the complete file was newly introduced with checked functions.
    new_executables: bool,
    /// Independently selected source paths and their captured contents.
    selected: &'source [(&'source Path, &'source str)],
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the default visitor traverses every other syntax node"
)]
impl<'ast> Visit<'ast> for Declaration {
    fn visit_attribute(&mut self, i: &'ast Attribute) {
        self.unsupported |= !declaration_attribute(i);
    }

    fn visit_expr(&mut self, _: &'ast Expr) {
        self.unsupported = true;
    }

    fn visit_macro(&mut self, _: &'ast verus_syn::Macro) {
        self.unsupported = true;
    }

    fn visit_type_array(&mut self, i: &'ast verus_syn::TypeArray) {
        self.unsupported |= !matches!(&i.len, Expr::Lit(length) if length.attrs.is_empty() && matches!(&length.lit, Lit::Int(_)));
        self.visit_type(&i.elem);
    }
}

#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "present module lookup before its coverage check"
)]
impl Routing<'_> {
    /// Resolve a standard module mount to an independently selected source file.
    fn module_selected(&self, name: &str) -> bool {
        let plain = self.directory.join(format!("{name}.rs"));
        let nested = self.directory.join(name).join("mod.rs");
        self.selected
            .iter()
            .any(|entry| entry.0 == plain || entry.0 == nested)
    }

    /// Recognize inert declarations whose owners are covered by the same comparison.
    #[expect(
        clippy::wildcard_enum_match_arm,
        clippy::pattern_type_mismatch,
        reason = "accept only the listed borrowed AST variants"
    )]
    fn covered(&self, item: &Item) -> bool {
        match item {
            Item::Mod(module) => {
                module.content.is_none()
                    && module.attrs.iter().all(declaration_attribute)
                    && self.module_selected(&module.ident.to_string())
            }
            Item::Use(import) if import.attrs.iter().all(declaration_attribute) => {
                self.new_executables
            }
            Item::ExternCrate(extern_crate) => {
                self.new_executables
                    && extern_crate.attrs.is_empty()
                    && matches!(extern_crate.vis, verus_syn::Visibility::Inherited)
                    && extern_crate.rename.is_none()
                    && extern_crate.ident == "alloc"
            }
            Item::Const(constant) => {
                let mut declaration = Declaration::default();
                declaration.visit_generics(&constant.generics);
                declaration.visit_type(&constant.ty);
                !declaration.unsupported
                    && constant.ensures.is_none()
                    && self.new_executables
                    && constant.attrs.iter().all(declaration_attribute)
                    && constant.expr.as_deref().is_some_and(literal)
                    && constant.block.is_none()
            }
            Item::Impl(block) => {
                self.file_selected && block.trait_.is_none() && covered_impl_header(block)
            }
            _ => false,
        }
    }
}

/// Restrict declaration expectations to naming, layout and unused-item diagnostics.
fn declaration_lint(path: &verus_syn::Path) -> bool {
    matches!(
        path.to_token_stream().to_string().as_str(),
        "dead_code"
            | "unused"
            | "missing_copy_implementations"
            | "missing_debug_implementations"
            | "clippy :: absolute_paths"
            | "clippy :: arbitrary_source_item_ordering"
            | "clippy :: exhaustive_enums"
            | "clippy :: exhaustive_structs"
            | "clippy :: field_scoped_visibility_modifiers"
            | "clippy :: missing_inline_in_public_items"
            | "clippy :: missing_trait_methods"
            | "clippy :: module_name_repetitions"
            | "clippy :: partial_pub_fields"
            | "clippy :: pattern_type_mismatch"
            | "clippy :: pub_use"
            | "clippy :: question_mark_used"
            | "clippy :: redundant_pub_crate"
            | "clippy :: self_named_module_files"
            | "clippy :: single_call_fn"
            | "clippy :: std_instead_of_alloc"
            | "clippy :: std_instead_of_core"
    )
}

/// Recognize syntax-only attributes and the built-in derives used on data declarations.
fn declaration_attribute(attr: &Attribute) -> bool {
    let path = attr.path();
    if path.is_ident("doc") {
        return matches!(&attr.meta, Meta::NameValue(value)
            if matches!(&value.value, Expr::Lit(lit) if matches!(&lit.lit, Lit::Str(_))));
    }
    if path.is_ident("derive") {
        return attr
            .parse_args_with(Punctuated::<verus_syn::Path, Token![,]>::parse_terminated)
            .is_ok_and(|derives| {
                derives.iter().all(|name| {
                    matches!(
                        name.to_token_stream().to_string().as_str(),
                        "Clone"
                            | "Copy"
                            | "Debug"
                            | "Default"
                            | "Eq"
                            | "Hash"
                            | "Ord"
                            | "PartialEq"
                            | "PartialOrd"
                            | "Serialize"
                            | "Deserialize"
                            | "serde :: Serialize"
                            | "serde :: Deserialize"
                    )
                })
            });
    }
    if path.is_ident("serde") {
        return attr
            .parse_nested_meta(|meta| {
                if meta.path.is_ident("rename_all") || meta.path.is_ident("rename") {
                    drop(meta.value()?.parse::<verus_syn::LitStr>()?);
                    Ok(())
                } else if meta.path.is_ident("deny_unknown_fields") {
                    Ok(())
                } else {
                    Err(meta.error("unsupported Serde behavior"))
                }
            })
            .is_ok();
    }
    if path.is_ident("expect") {
        let Ok(arguments) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        else {
            return false;
        };
        let mut entries = arguments.into_iter();
        if !matches!(entries.next(), Some(Meta::Path(lint)) if declaration_lint(&lint)) {
            return false;
        }
        let last_valid = match entries.next_back() {
            None => true,
            Some(Meta::Path(lint)) => declaration_lint(&lint),
            Some(Meta::NameValue(arg)) => {
                arg.path.is_ident("reason")
                    && matches!(&arg.value, Expr::Lit(lit) if lit.attrs.is_empty() && matches!(lit.lit, Lit::Str(_)))
            }
            _ => false,
        };
        return last_valid
            && entries
                .all(|argument| matches!(argument, Meta::Path(lint) if declaration_lint(&lint)));
    }
    if path.is_ident("must_use") {
        return matches!(&attr.meta, Meta::Path(_))
            || matches!(&attr.meta, Meta::NameValue(value)
            if matches!(&value.value, Expr::Lit(lit) if lit.attrs.is_empty() && matches!(lit.lit, Lit::Str(_))));
    }
    path.is_ident("non_exhaustive") && matches!(&attr.meta, Meta::Path(_))
}

/// Collect explicit Serde names with the declaration member that owns each directive.
#[expect(
    clippy::wildcard_enum_match_arm,
    clippy::pattern_type_mismatch,
    reason = "only borrowed struct and enum declarations have wire members"
)]
fn serde_names(item: &Item) -> Option<(String, Vec<(String, String)>)> {
    use verus_syn::ext::IdentExt as _;
    let mut names = Vec::new();
    let mut record = |owner: &str, attrs: &[Attribute]| {
        for attr in attrs.iter().filter(|attr| attr.path().is_ident("serde")) {
            if let Ok(rules) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            {
                for rule in rules {
                    if rule.path().is_ident("rename")
                        || rule.path().is_ident("rename_all")
                        || rule.path().is_ident("deny_unknown_fields")
                    {
                        names.push((owner.to_owned(), rule.to_token_stream().to_string()));
                    }
                }
            }
        }
    };
    let (ident, attrs, fields) = match item {
        Item::Struct(model) => (
            &model.ident,
            &model.attrs,
            vec![(String::new(), &model.fields)],
        ),
        Item::Enum(model) => {
            let members: Vec<_> = model
                .variants
                .iter()
                .map(|variant| {
                    let name = variant.ident.unraw().to_string();
                    record(&name, &variant.attrs);
                    (name, &variant.fields)
                })
                .collect();
            (&model.ident, &model.attrs, members)
        }
        _ => return None,
    };
    record("", attrs);
    for (variant, members) in fields {
        for (ordinal, field) in members.iter().enumerate() {
            let name = field
                .ident
                .as_ref()
                .map_or_else(|| ordinal.to_string(), |id| id.unraw().to_string());
            record(&format!("{variant}.{name}"), &field.attrs);
        }
    }
    names.sort_unstable();
    Some((ident.unraw().to_string(), names))
}

/// Check a stripped impl header for executable syntax, unsafe claims, and unaccounted members.
/// The caller supplies provenance for the methods stripped from a positive trait impl.
#[inline]
pub(crate) fn covered_impl_header(block: &verus_syn::ItemImpl) -> bool {
    let mut syntax = Declaration::default();
    syntax.visit_item_impl(block);
    block.items.is_empty()
        && block.unsafety.is_none()
        && block.defaultness.is_none()
        && block.constness.is_none()
        && block
            .trait_
            .as_ref()
            .is_none_or(|implemented| implemented.0.is_none())
        && !syntax.unsupported
}

/// Literal constants in a newly scoped source may describe the inputs of its selected functions.
#[expect(
    clippy::wildcard_enum_match_arm,
    clippy::pattern_type_mismatch,
    reason = "all other borrowed expressions require mutation evidence"
)]
fn literal(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(value) => value.attrs.is_empty(),
        Expr::Array(array) => array.attrs.is_empty() && array.elems.iter().all(literal),
        _ => false,
    }
}

/// Reordering the variants of a previously ordered enum changes its derived comparison.
fn derives_order(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("derive")
            && attr
                .parse_args_with(Punctuated::<verus_syn::Path, Token![,]>::parse_terminated)
                .is_ok_and(|paths| {
                    paths
                        .iter()
                        .any(|path| path.is_ident("Ord") || path.is_ident("PartialOrd"))
                })
    })
}

/// Check the relative order of names shared by both declarations.
fn preserves_names<'name>(
    original: impl Iterator<Item = &'name verus_syn::Ident>,
    current: impl Iterator<Item = &'name verus_syn::Ident>,
) -> bool {
    use alloc::collections::BTreeMap;
    use verus_syn::ext::IdentExt as _;
    let positions: BTreeMap<_, _> = original
        .enumerate()
        .map(|(position, name)| (name.unraw(), position))
        .collect();
    current
        .filter_map(|name| positions.get(&name.unraw()))
        .is_sorted()
}

/// Index castable variants whose discriminant is derived from source position.
fn implicit_ordinals(item: &verus_syn::ItemEnum) -> Option<BTreeMap<String, usize>> {
    use verus_syn::ext::IdentExt as _;

    let mut declaration = Declaration::default();
    declaration.visit_item_enum(item);
    if declaration.unsupported {
        return None;
    }

    item.variants
        .iter()
        .all(|variant| variant.fields.is_empty())
        .then(|| {
            item.variants
                .iter()
                .enumerate()
                .map(|(position, variant)| (variant.ident.unraw().to_string(), position))
                .collect()
        })
}

/// Check field shape, retained field types, and comparison order.
fn preserves_fields(original: &verus_syn::Fields, current: &verus_syn::Fields) -> bool {
    use core::mem::discriminant;

    use verus_syn::ext::IdentExt as _;

    if discriminant(original) != discriminant(current) {
        return false;
    }
    if !matches!(original, &verus_syn::Fields::Named(_)) && original.len() != current.len() {
        return false;
    }

    let comparison_field = |field: &verus_syn::Field| {
        (
            field.ident.as_ref().map(verus_syn::Ident::unraw),
            field.ty.to_token_stream().to_string(),
        )
    };
    original
        .iter()
        .map(comparison_field)
        .eq(current.iter().take(original.len()).map(comparison_field))
}

/// Check that generic arguments still bind to the same parameters.
fn preserves_parameters(original: &verus_syn::Generics, current: &verus_syn::Generics) -> bool {
    let parameter = |param: &verus_syn::GenericParam| param.to_token_stream().to_string();
    original
        .params
        .iter()
        .map(parameter)
        .eq(current.params.iter().map(parameter))
}

/// Compare both variant order and the fields of each retained variant.
fn preserves_order(original: &verus_syn::ItemEnum, current: &verus_syn::ItemEnum) -> bool {
    use alloc::collections::BTreeMap;
    use verus_syn::ext::IdentExt as _;
    let variants: BTreeMap<_, _> = original
        .variants
        .iter()
        .map(|variant| (variant.ident.unraw(), &variant.fields))
        .collect();
    preserves_parameters(&original.generics, &current.generics)
        && preserves_names(
            original.variants.iter().map(|variant| &variant.ident),
            current.variants.iter().map(|variant| &variant.ident),
        )
        && current.variants.iter().all(|variant| {
            variants
                .get(&variant.ident.unraw())
                .is_none_or(|fields| preserves_fields(fields, &variant.fields))
        })
}

/// Pair each fieldless enum name with its implicit discriminants.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "inspect the borrowed enum variant"
)]
fn ordinal_entry(item: &Item) -> Option<(String, BTreeMap<String, usize>)> {
    use verus_syn::ext::IdentExt as _;

    let Item::Enum(declared) = item else {
        return None;
    };
    implicit_ordinals(declared).map(|positions| (declared.ident.unraw().to_string(), positions))
}

/// Retain executable or unsupported items in declaration order, pairing old items within their own wrapper.
#[expect(
    clippy::pattern_type_mismatch,
    clippy::wildcard_enum_match_arm,
    reason = "only borrowed enum declarations have derived variant ordering"
)]
fn residual(
    file: &File,
    previous: Option<&File>,
    routing: Option<&Routing<'_>>,
) -> Result<Vec<String>, String> {
    use alloc::collections::BTreeMap;

    use verus_syn::ext::IdentExt as _;
    let old_items = previous.into_iter().flat_map(|scope| &scope.items);
    let ordinals: BTreeMap<_, _> = old_items.clone().filter_map(ordinal_entry).collect();
    let names: BTreeMap<_, _> = old_items.clone().filter_map(serde_names).collect();
    let ordered: BTreeMap<_, _> = old_items
        .clone()
        .filter_map(|item| match item {
            Item::Enum(declared) if derives_order(&declared.attrs) => {
                Some((declared.ident.unraw(), item))
            }
            Item::Struct(declared) if derives_order(&declared.attrs) => {
                Some((declared.ident.unraw(), item))
            }
            _ => None,
        })
        .collect();
    let mut existing = BTreeMap::<_, Vec<_>>::new();
    for item in old_items {
        existing
            .entry(item.to_token_stream().to_string())
            .or_default()
            .push(item);
    }
    let mut retained: Vec<String> = file.shebang.iter().cloned().collect();
    retained.extend(
        file.attrs
            .iter()
            .filter(|attr| !(attr.path().is_ident("doc") && declaration_attribute(attr)))
            .map(|attr| attr.to_token_stream().to_string()),
    );
    for item in &file.items {
        if let Some((name, _)) = serde_names(item).filter(|(name, current)| {
            names
                .get(name)
                .is_some_and(|prior_rules| prior_rules != current)
        }) {
            return Err(format!("Serde naming rules changed for {name}"));
        }
        let changed_order = match item {
            Item::Enum(current) => match ordered.get(&current.ident.unraw()) {
                Some(Item::Enum(original)) if !preserves_order(original, current) => {
                    Some(("enum", &current.ident))
                }
                Some(Item::Struct(_)) => Some(("enum", &current.ident)),
                _ => None,
            },
            Item::Struct(current) => match ordered.get(&current.ident.unraw()) {
                Some(Item::Struct(original))
                    if !preserves_parameters(&original.generics, &current.generics)
                        || !preserves_fields(&original.fields, &current.fields) =>
                {
                    Some(("struct", &current.ident))
                }
                Some(Item::Enum(_)) => Some(("struct", &current.ident)),
                _ => None,
            },
            _ => None,
        };
        if let Some((kind, name)) = changed_order {
            return Err(format!("derived ordering changed for {kind} {name}"));
        }
        let shifted = ordinal_entry(item).and_then(|(name, positions)| {
            ordinals
                .get(&name)
                .is_some_and(|prior| {
                    positions.iter().any(|(variant, position)| {
                        prior.get(variant).is_some_and(|old| old != position)
                    })
                })
                .then_some(name)
        });
        if let Some(name) = shifted {
            return Err(format!("implicit discriminant changed for enum {name}"));
        }
        let tokens = item.to_token_stream().to_string();
        let prior = existing.get_mut(&tokens).and_then(Vec::pop);
        if prior.is_none() && routing.is_some_and(|scope| scope.covered(item)) {
            continue;
        }
        // Aliases can redirect calls from unchanged functions and have no runtime body of their own.
        let new_owned_alias =
            matches!(item, Item::Type(_)) && routing.is_some_and(|scope| scope.new_executables);
        if matches!(item, Item::Enum(_) | Item::Struct(_)) || new_owned_alias {
            let mut declaration = Declaration::default();
            declaration.visit_item(item);
            if !declaration.unsupported {
                continue;
            }
        }
        retained.push(tokens);
    }
    Ok(retained)
}

/// Return nominal bindings introduced into an existing Rust module.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only nominal declarations and their module owners introduce the bindings compared here"
)]
fn introduced_nominal_syntax(before: File, after: File) -> Result<BTreeSet<String>, String> {
    use core::iter::once;
    use verus_syn::Fields;
    use verus_syn::ext::IdentExt as _;
    let collected = |root: File| -> Result<NominalBindings, String> {
        let mut remaining = vec![(Vec::new(), root.items)];
        let mut result = BTreeMap::new();
        while let Some((scope, items)) = remaining.pop() {
            for item in items {
                {
                    let (name, namespace) = match item {
                        Item::Struct(model) if matches!(model.fields, Fields::Unit) => {
                            (model.ident, NominalNamespace::UnitConstructor)
                        }
                        Item::Struct(model) if matches!(model.fields, Fields::Unnamed(_)) => {
                            (model.ident, NominalNamespace::TupleConstructor)
                        }
                        Item::Struct(model) => (model.ident, NominalNamespace::Type),
                        Item::Enum(model) => (model.ident, NominalNamespace::Type),
                        Item::Mod(module) => {
                            if let Some((_, children)) = module.content {
                                let mut nested = scope.clone();
                                nested.push(module.ident.unraw().to_string());
                                remaining.push((nested, children));
                            }
                            continue;
                        }
                        _ => continue,
                    };
                    result.insert((scope.clone(), name.unraw().to_string()), namespace);
                }
            }
        }
        Ok(result)
    };
    let previous = collected(before)?;
    let current = collected(after)?;
    for (name, namespace) in &previous {
        if current.get(name) != Some(namespace) {
            return Err(format!(
                "nominal binding changed for {}",
                name.0
                    .iter()
                    .chain(once(&name.1))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("::")
            ));
        }
    }

    Ok(current
        .into_keys()
        .filter(|name| !previous.contains_key(name))
        .map(|entry| entry.1)
        .collect())
}

/// A file-only caller cannot establish package-wide freshness for a new type in an existing module.
fn require_parent_names(before: Option<&str>, after: Option<&str>) -> Result<(), String> {
    if let (Some(left), Some(right)) = (before, after) {
        use crate::parser::parse_file;
        let names = introduced_nominal_syntax(parse_file(left)?, parse_file(right)?)?;
        if !names.is_empty() {
            return Err(format!(
                "new nominal declarations {names:?} require parent name-resolution evidence"
            ));
        }
    }
    Ok(())
}

/// Classify Rust declarations left after the selector has accounted for every changed function.
///
/// # Errors
///
/// Returns a diagnostic if either declaration projection cannot be parsed or the change lacks a qualified owner.
#[inline]
pub fn classify_rust(
    path: &Path,
    module_directory: &Path,
    before: Option<&str>,
    after: Option<&str>,
    selected: &[(&Path, &str)],
) -> Result<(), String> {
    use crate::parser::parse_file;
    let old = parse_file(before.unwrap_or_default())?;
    let new = parse_file(after.unwrap_or_default())?;
    let file_selected = selected.iter().any(|entry| entry.0 == path);
    let routing = Routing {
        file_selected,
        directory: module_directory,
        selected,
        new_executables: before.is_none() && file_selected,
    };
    let original = residual(&old, None, None)?;
    let current = residual(&new, Some(&old), Some(&routing))?;
    if original == current {
        require_parent_names(before, after)
    } else {
        Err(format!(
            "unsupported changed declaration or unowned executable in {}",
            path.display()
        ))
    }
}

#[cfg(test)]
mod test_support {
    use proptest::test_runner::{Config, FileFailurePersistence};
    use std::path::Path;

    /// Supply a captured child source to the independent declaration checks.
    fn fixture_rust(
        path: &Path,
        directory: &Path,
        old: Option<&str>,
        new: Option<&str>,
        files: &[&Path],
    ) -> Result<(), String> {
        let paired: Vec<_> = files
            .iter()
            .map(|file| (*file, "pub struct Value; pub struct Product;"))
            .collect();
        super::classify_rust(path, directory, old, new, &paired)
    }

    /// Persist failing property cases under RTI's single optional source-tree output.
    pub(super) fn property_config(cases: u32) -> Config {
        Config {
            cases,
            failure_persistence: Some(Box::new(FileFailurePersistence::Direct(
                "proptest-regressions/lib.txt",
            ))),
            ..Config::default()
        }
    }

    /// A nested preexisting impl retains its source owner during unrelated module registration.
    fn nested_impl_rule(path: &Path, ident: &str, selected: &[&Path]) {
        let shell = format!("impl {ident} {{}}");
        let twice = format!("{shell} {shell}");
        for (targets, allowed) in [([path], true), ([Path::new("src/unrelated.rs")], false)] {
            assert_eq!(
                fixture_rust(path, Path::new("src"), Some(""), Some(&shell), &targets).is_ok(),
                allowed
            );
        }
        assert_eq!(
            fixture_rust(path, Path::new("src"), Some(&shell), Some(&twice), selected),
            Ok(())
        );
        assert!(
            fixture_rust(path, Path::new("src"), Some(&twice), Some(&shell), selected).is_err()
        );
    }

    /// Only the Cargo-resolved module directory identifies a child's source.
    fn actual_module_directory(name: &str) {
        let sub = Path::new("src/sub/main.rs");
        let declaration = format!("mod {name};");
        let joined = Path::new("src/sub/main").join(format!("{name}.rs"));
        let sibling = Path::new("src/sub").join(format!("{name}.rs"));
        let check = |child: &Path| {
            fixture_rust(
                sub,
                Path::new("src/sub/main"),
                Some(""),
                Some(&declaration),
                &[child],
            )
        };
        assert_eq!(check(&joined), Ok(()));
        assert!(check(&sibling).is_err());
    }

    /// Mutations in the relative order of shared variants change an existing generated contract.
    fn ordered_variants(path: &Path, name: &str) {
        let check =
            |old: &str, new: &str| fixture_rust(path, Path::new("src"), Some(old), Some(new), &[]);
        let model = format!(
            r#"#[derive(serde::Serialize)] #[serde(rename_all = "snake_case")] enum {name} {{ First, Second }}"#
        );
        let no_rule = model.replace(r#"#[serde(rename_all = "snake_case")] "#, "");
        let renamed = model.replace("snake_case", "kebab-case");
        let field = format!(
            r#"#[derive(serde::Serialize)] struct {name} {{ #[serde(rename = "key")] first: u8, last: u8 }}"#
        );
        let moved = format!(
            r#"#[derive(serde::Serialize)] struct {name} {{ first: u8, #[serde(rename = "key")] last: u8 }}"#
        );
        let variant = format!(
            r#"#[derive(serde::Serialize)] enum {name} {{ #[serde(rename = "key")] A, B }}"#
        );
        for (old, new) in [
            (&model, &no_rule),
            (&no_rule, &model),
            (&model, &renamed),
            (&field, &moved),
            (&variant, &variant.replace(r#""key""#, r#""other""#)),
        ] {
            assert_eq!(
                check(old, new),
                Err(format!("Serde naming rules changed for {name}"))
            );
        }
        assert_eq!(
            check(&model, &format!("/// Domain outcomes\n{model}")),
            Ok(())
        );
        for derive in ["Ord", "PartialOrd"] {
            let initial = format!("#[derive({derive})] enum {name} {{ Low, Middle, High }}");
            let swapped = initial.replace("Low, Middle, High", "High, Low, Middle");
            assert_eq!(
                check(&initial, &swapped),
                Err(format!("derived ordering changed for enum {name}"))
            );
            assert_eq!(
                check(&initial, &initial.replace("High", "High, Added")),
                Ok(())
            );
            for shifted in [
                initial.replace("Middle", "Added, Middle"),
                initial.replace("Middle, ", ""),
            ] {
                assert_eq!(
                    check(&initial, &shifted),
                    Err(format!("implicit discriminant changed for enum {name}"))
                );
            }
            let raw_name = format!("r#{name}");
            assert_eq!(
                check(&initial, &swapped.replace(name, &raw_name)),
                Err(format!("derived ordering changed for enum {raw_name}"))
            );

            for (old, new) in [
                (&initial.replace("Low", "r#Low"), &swapped),
                (&initial, &swapped.replace("Low", "r#Low")),
            ] {
                assert_eq!(
                    check(old, new),
                    Err(format!("derived ordering changed for enum {name}"))
                );
            }
        }
        let unrelated = format!("#[derive(Eq, PartialEq)] enum {name} {{ Low, High }}");
        assert_eq!(
            check(&unrelated, &unrelated.replace("Low, High", "High, Low")),
            Err(format!("implicit discriminant changed for enum {name}"))
        );
    }

    /// An added public import can change existing callers, including macros and other modules.
    fn public_exports(path: &Path) {
        let child = Path::new("src/worker.rs");
        let owned = [
            (path, ""),
            (child, "pub fn helper() {} pub trait helper {}"),
        ];
        for prior in [
            "",
            "mod worker;",
            "mod worker; mod consumer;",
            "mod worker; fn caller() { names::hidden!(); }",
            "#[path=\"elsewhere.rs\"] mod worker;",
        ] {
            let added = format!("{prior} pub use worker::helper;");
            assert!(
                super::classify_rust(path, Path::new("src"), Some(prior), Some(&added), &owned)
                    .is_err()
            );
        }
        assert_eq!(
            super::classify_rust(
                path,
                Path::new("src"),
                None,
                Some("mod worker; pub use worker::helper;"),
                &owned
            ),
            Ok(())
        );
        assert!(
            super::classify_rust(
                path,
                Path::new("src"),
                None,
                Some("pub use worker::helper;"),
                &owned[1..]
            )
            .is_err()
        );
        let old = "type Backend = First; fn unchanged()->u8 { Backend::value() }";
        let redirected = old.replace("= First", "= Second");
        assert!(
            super::classify_rust(path, Path::new("src"), Some(old), Some(&redirected), &[])
                .is_err()
        );
        assert_eq!(
            super::classify_rust(path, Path::new("src"), Some(old), Some(old), &[]),
            Ok(())
        );
        assert!(
            super::classify_rust(
                path,
                Path::new("src"),
                None,
                Some("type Backend = First;"),
                &[]
            )
            .is_err()
        );
        assert_eq!(
            super::classify_rust(
                path,
                Path::new("src"),
                None,
                Some("type Backend = First;"),
                &[(path, "")]
            ),
            Ok(())
        );
    }

    /// Only the admitted declaration grammar can be erased from a selected source.
    fn attribute_controls(path: &Path) {
        for allowed in [
            r#"#[must_use = "used by the caller"] struct S;"#,
            "#[expect(dead_code)] struct S;",
            "#[expect(dead_code, unused)] struct S;",
            r#"#[expect(dead_code, unused, reason = "fixture")] struct S;"#,
        ] {
            assert!(
                super::classify_rust(path, Path::new("src"), None, Some(allowed), &[]).is_ok(),
                "{allowed}"
            );
        }
        for forbidden in [
            r#"#[expect(reason = "no lint")] struct S;"#,
            r#"#[expect(dead_code, wrong = "fixture")] struct S;"#,
            r#"#[expect(dead_code, reason = "middle", unused)] struct S;"#,
            "#[expect(dead_code, any(lint))] struct S;",
            r#"#[expect(dead_code, reason = #[custom] "text")] struct S;"#,
            r#"#[must_use = #[custom] "text"] struct S;"#,
            "pub extern crate alloc;",
            "extern crate alloc as std;",
            "const A:u8 = #[arbitrary] 1;",
            "const B:[u8;1]=[#[custom] 1, 2];",
            "struct S([u8; #[custom] 4]);",
            "#[must_use = make!()] struct S;",
            "#[non_exhaustive(any)] struct S;",
            "#[expect(dead_code, reason = make!())] struct S;",
            "#[expect(reason = \"bad\", dead_code)] struct S;",
            "#[expect()] struct S;",
            "#[expect(unsafe_code)] struct S;",
            "#[expect(dead_code, clippy::arithmetic_side_effects)] struct S;",
            r#"#[expect(dead_code, unsafe_code, unused, reason = "fixture")] struct S;"#,
            "vstd::prelude::verus!{#[verifier::external_type_specification] struct Wrap(Target) where [u8; call()]: Sized;}",
            "vstd::prelude::verus!{#[derive(Debug)] #[verifier::external_type_specification] struct Wrap(Target);}",
        ] {
            assert!(
                fixture_rust(path, Path::new("src"), None, Some(forbidden), &[path]).is_err(),
                "{forbidden}"
            );
        }
    }

    /// A file-level check can accept a new source and must request parent evidence for an existing one.
    #[expect(clippy::expect_used, reason = "generated fixture syntax must parse")]
    pub(super) fn nominal_controls(ident: &str) {
        use core::iter::once;
        let check = |before, after| {
            super::classify_rust(
                Path::new("src/lib.rs"),
                Path::new("src"),
                before,
                Some(after),
                &[],
            )
        };
        let prior = format!("pub fn observed() -> usize {{ core::mem::size_of::<{ident}>() }}");
        let declaration = format!("pub struct {ident};");
        let current = format!("{prior} {declaration}");
        assert_eq!(
            check(Some(&prior), &current),
            Err(format!(
                "new nominal declarations {{\"{ident}\"}} require parent name-resolution evidence"
            ))
        );
        let nested = format!("mod scope {{ pub enum {ident} {{ A }} }}");
        let before = verus_syn::parse_file("mod scope {}").expect("valid parent");
        let after = verus_syn::parse_file(&nested).expect("valid child");
        assert_eq!(
            super::introduced_nominal_syntax(before, after),
            Ok(once(ident.to_owned()).collect())
        );
        let declarations = [
            format!("pub struct {ident};"),
            format!("pub struct {ident}(u8);"),
            format!("pub struct {ident} {{ value: u8 }}"),
        ];
        for (index, original) in declarations.iter().enumerate() {
            for (other, revised) in declarations.iter().enumerate() {
                let result = super::introduced_nominal_syntax(
                    verus_syn::parse_file(original).expect("valid original constructor"),
                    verus_syn::parse_file(revised).expect("valid revised constructor"),
                );
                if index == other {
                    assert!(result.is_ok_and(|bindings| bindings.is_empty()));
                } else {
                    assert_eq!(result, Err(format!("nominal binding changed for {ident}")));
                }
            }
        }
        assert_eq!(check(Some(&current), &current), Ok(()));
        assert_eq!(check(None, &declaration), Ok(()));
        let contextual = "pub fn read() -> u8 { let tracked = 2; tracked }";
        assert_eq!(
            check(Some(contextual), &format!("{contextual} {declaration}")),
            Err(format!(
                "new nominal declarations {{\"{ident}\"}} require parent name-resolution evidence"
            ))
        );
    }

    /// Reordering named fields changes derived comparison for structs and enum variants.
    fn ordered_named_fields(ident: &str, check: impl Fn(Option<&str>, &str) -> bool) {
        for declaration in [
            format!("struct {ident} {{ a: u8, b: u8 }}"),
            format!("enum {ident} {{ V {{ a: u8, b: u8 }} }}"),
        ] {
            let reordered = declaration.replace("a: u8, b: u8", "b: u8, a: u8");
            assert!(check(Some(&declaration), &reordered), "{reordered}");
            let derive = "#[derive(Ord, PartialOrd, Eq, PartialEq)]";
            let original = format!("{derive} {declaration}");
            let ordered_replacement = format!("{derive} {reordered}");
            assert!(check(Some(&original), &original), "{original}");
            let prepended = original.replace("a: u8, b: u8", "z: u8, a: u8, b: u8");
            let shortened = original.replace("a: u8, b: u8", "b: u8");
            let appended = original.replace("a: u8, b: u8", "a: u8, b: u8, z: u8");
            assert!(!check(Some(&original), &prepended));
            assert!(!check(Some(&original), &shortened));
            assert!(check(Some(&original), &appended));
            assert!(
                !check(Some(&original), &ordered_replacement),
                "{ordered_replacement}"
            );
        }
    }

    /// Tuple members have positional identity in a derived comparison.
    fn ordered_tuple_fields(ident: &str, check: impl Fn(Option<&str>, &str) -> bool) {
        for tuple in [
            format!("struct {ident}(u8, u16);"),
            format!("enum {ident} {{ V(u8, u16) }}"),
        ] {
            let prior = format!("#[derive(Ord, PartialOrd, Eq, PartialEq)] {tuple}");
            let reordered = prior.replace("u8, u16", "u16, u8");
            assert!(check(Some(&prior), &prior));
            assert!(!check(Some(&prior), &reordered));
            let unit = prior.replace("(u8, u16)", "");
            assert!(!check(Some(&prior), &unit));
            assert!(!check(Some(&unit), &prior));
        }
        for generic in [
            format!("pub struct {ident}<A, B>(A, B);"),
            format!("pub enum {ident}<A, B> {{ Entry(A, B) }}"),
        ] {
            let prior = format!("#[derive(Ord, PartialOrd, Eq, PartialEq)] {generic}");
            let reordered = prior.replace("<A, B>", "<B, A>");
            assert!(check(Some(&prior), &prior));
            assert!(!check(Some(&prior), &reordered));
        }
    }

    /// Reject changes to file lint policy and Serde admission on existing declarations.
    fn retained_attributes(path: &Path, ident: &str, check: impl Fn(Option<&str>, &str) -> bool) {
        ordered_tuple_fields(ident, &check);
        let derive = "#[derive(Ord, PartialOrd, Eq, PartialEq)]";
        let structure = format!("{derive} struct {ident} {{ field: u8 }}");
        let variants = format!("{derive} enum {ident} {{ A, B }}");
        assert!(!check(Some(&structure), &variants));
        assert!(!check(Some(&variants), &structure));
        ordered_named_fields(ident, &check);
        attribute_controls(path);
        let prior = "fn work() {}";
        let suppressed = "#![expect(dead_code, reason = \"fixture\")]\nfn work() {}";
        assert!(!check(Some(prior), suppressed));
        let permissive = format!("struct {ident} {{ value: u8 }}");
        let strict = format!("#[serde(deny_unknown_fields)] {permissive}");
        assert!(!check(Some(&strict), &permissive));
        assert!(!check(Some(&permissive), &strict));
    }

    /// Exercise ordinary Rust, Verus contents and checked module routing with generated identifiers.
    pub(super) fn rust_rules(ident: &str, number: u8) {
        let file = Path::new("src/main.rs");
        let worker = format!("src/{ident}.rs");
        let nested = format!("src/{ident}/mod.rs");
        let selected = [file, Path::new(&worker)];
        let check = |old: Option<&str>, text: &str, inputs: &[&Path]| {
            fixture_rust(file, Path::new("src"), old, Some(text), inputs).is_ok()
        };
        public_exports(file);
        ordered_variants(file, ident);
        retained_attributes(file, ident, |old, text| check(old, text, &[]));
        let data = format!("enum {ident} {{ A, B }}");
        let executable = format!("fn {ident}()->u8 {{ {number} }}");
        for text in [
            data.clone(),
            format!("#[derive(Clone, Copy)] #[must_use] #[non_exhaustive] {data}"),
            format!(r#"#[derive(serde::Serialize)] #[serde(rename_all = "snake_case")] {data}"#),
            format!(r#"#[serde(rename = "{ident}")] {data}"#),
        ] {
            assert!(check(None, &text, &[]), "{text}");
        }
        for text in [
            executable.clone(),
            format!("#![cfg_attr(test, cfg(any()))] {data}"),
            format!("#![cfg_attr(test, expect(dead_code), cfg(any()))] {data}"),
            format!("#![cfg_attr(not(test), expect(dead_code))] {data}"),
            format!("vstd::prelude::verus!{{{executable}}}"),
            format!("enum {ident} {{ A = call() }}"),
            format!("struct {ident}(make!());"),
            format!("struct {ident}([u8; {number}+1]);"),
            format!("#[unknown] {data}"),
            format!("#[serde(with = \"custom\")] {data}"),
            format!("other::verus!{{{data}}}"),
            format!("#[verifier::external_type_specification] struct Proxy({ident});"),
            "vstd::prelude::verus!{ #[verifier::external_type_specification] struct Proxy([u8; compute()]); }".to_owned(),
        ] {
            assert!(!check(None, &text, &[]), "{text}");
        }
        assert!(!check(Some(&executable), &data, &[]));
        let registered = format!("mod {ident};");
        nested_impl_rule(file, ident, &selected);
        for connection in [&[Path::new(&worker)][..], &[Path::new(&nested)][..]] {
            assert!(check(None, &registered, connection));
            assert!(!check(
                None,
                &format!("pub use {ident}::Product;"),
                connection
            ));
        }
        actual_module_directory(ident);
        assert!(!check(None, &registered, &[file]));
        assert!(!check(
            None,
            &format!("#[path=\"else.rs\"] {registered}"),
            &selected
        ));
        assert!(!check(
            None,
            &format!("mod {ident} {{ {executable} }}"),
            &selected
        ));
        assert!(!check(Some("use original::x;"), "use other::x;", &selected));
        for allowed in [
            "use other::x;",
            "extern crate alloc;",
            "const PHASE: &str = \"run\";",
            "const PHASES: [&str; 1] = [\"run\"];",
            "impl Thing {}",
        ] {
            assert!(check(None, allowed, &selected), "{allowed}");
            assert!(!check(None, allowed, &[]), "{allowed}");
        }
        for rejected in [
            "#[unknown] use other::x;",
            "#[unknown] extern crate alloc;",
            "extern crate other;",
            "const N: u8 = call();",
            "const N: [u8; call()] = [];",
            "impl Thing { fn new() {} }",
            "impl Thing<{call()}> {}",
            "#[unknown] impl Thing {}",
            "impl Mark for Thing {}",
            "unsafe impl Send for Thing {}",
            "impl !Send for Thing {}",
            "unsafe impl Thing {}",
            "default impl Thing {}",
            "const impl Thing {}",
        ] {
            assert!(!check(None, rejected, &selected), "{rejected}");
        }
        assert!(!check(Some(""), "impl Mark for Thing {}", &selected));
        assert!(check(Some(""), "impl Thing {}", &selected));
        assert!(!check(Some(""), "const VALUE:u8=1;", &selected));
        assert!(!check(Some(""), "#![unknown]", &[]));
        assert!(!check(None, "#[unknown] vstd::prelude::verus!{}", &[]));
    }
}

#[cfg(test)]
#[expect(
    clippy::absolute_paths,
    reason = "test namespaces identify distinct owners and use explicit paths to their shared adapter"
)]
mod tests {

    /// The selected method provenance is accepted only for a checked implementation header.
    mod covered_impl_header {
        #[test]
        #[expect(
            clippy::expect_used,
            reason = "every header fixture must be valid syntax"
        )]
        fn qualifies_only_plain_headers() {
            use super::super::covered_impl_header;
            let eligible = |text| {
                covered_impl_header(&verus_syn::parse_str(text).expect("valid source header"))
            };
            for header in ["impl Value {}", "impl Contract for Value {}"] {
                assert!(eligible(header), "{header}");
            }
            for header in [
                "impl Value { fn retained() {} }",
                "unsafe impl Send for Value {}",
                "impl !Send for Value {}",
                "const impl Value {}",
                "default impl Value {}",
                "#[cfg(any())] impl Value {}",
                "impl Value<{input()}> {}",
            ] {
                assert!(!eligible(header), "{header}");
            }
        }
    }

    /// Trait callbacks identify executable syntax inside a nominal data declaration.
    mod declaration {
        /// Syntax traversal callbacks checked through the public owner classifier.
        mod visit {
            /// Rejection is observable through the owner classifier.
            mod visit_macro {
                #[test]
                fn rejects_unowned_syntax() {
                    let text = "struct DATA(make!());";
                    assert!(
                        super::super::super::super::classify_rust(
                            std::path::Path::new("src/lib.rs"),
                            std::path::Path::new("src"),
                            None,
                            Some(text),
                            &[],
                        )
                        .is_err()
                    );
                }
            }
            /// Rejection is observable through the owner classifier.
            mod visit_expr {
                #[test]
                fn rejects_unowned_syntax() {
                    let text = "enum DATA { A = call() }";
                    assert!(
                        super::super::super::super::classify_rust(
                            std::path::Path::new("src/lib.rs"),
                            std::path::Path::new("src"),
                            None,
                            Some(text),
                            &[],
                        )
                        .is_err()
                    );
                }
            }
            /// Rejection is observable through the owner classifier.
            mod visit_attribute {
                #[test]
                fn rejects_unowned_syntax() {
                    let text = "#[custom] struct DATA;";
                    assert!(
                        super::super::super::super::classify_rust(
                            std::path::Path::new("src/lib.rs"),
                            std::path::Path::new("src"),
                            None,
                            Some(text),
                            &[],
                        )
                        .is_err()
                    );
                }
            }
            /// Rejection is observable through the owner classifier.
            mod visit_type_array {
                #[test]
                fn rejects_unowned_syntax() {
                    let text = "struct DATA([u8; call()]);";
                    assert!(
                        super::super::super::super::classify_rust(
                            std::path::Path::new("src/lib.rs"),
                            std::path::Path::new("src"),
                            None,
                            Some(text),
                            &[],
                        )
                        .is_err()
                    );
                }
            }
        }
    }
    /// Data-only and executable syntax.
    mod classify_rust {
        #[test]
        fn separates_shapes_from_expressions_and_module_redirects() {
            super::super::test_support::nominal_controls("Widget");
            super::super::test_support::rust_rules("Widget", 0);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::absolute_paths,
    reason = "test namespaces identify distinct owners and use explicit paths to their shared adapter"
)]
mod proptests {

    /// Generated owner identities all preserve the boundary between admissible and forbidden headers.
    mod covered_impl_header {
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(super::super::test_support::property_config(4))]
            #[test]
            #[expect(clippy::expect_used, reason="generated header fixtures must be valid syntax")]
            fn signature_restrictions_hold_for_every_owner(name in "[A-Z][a-z]{1,8}") {
                let allowed = |text: &str| super::super::covered_impl_header(&verus_syn::parse_str(text).expect("valid generated header"));
                let plain = format!("impl {name} {{}}");
                let positive = format!("impl Contract for {name} {{}}");
                prop_assert!(allowed(&plain));
                prop_assert!(allowed(&positive));
                for forbidden in [format!("impl {name} {{ const N:u8=1; }}"),
                    format!("unsafe impl Contract for {name} {{}}"), format!("impl !Contract for {name} {{}}"),
                    format!("default impl {name} {{}}"), format!("const impl {name} {{}}"),
                    format!("#[custom] impl {name} {{}}"), format!("impl {name}<{{call()}}> {{}}")]{
                    prop_assert!(!allowed(&forbidden), "{}", forbidden);
                }
            }
        }
    }

    /// Trait callbacks identify executable syntax inside a nominal data declaration.
    mod declaration {
        /// Syntax traversal callbacks checked through the public owner classifier.
        mod visit {
            /// Rejection is observable through the owner classifier.
            mod visit_macro {
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::property_config(24))]
                    #[test]
                    fn rejects_unowned_syntax(name in "Type[A-Z]{0,8}") {
                        let text = "struct DATA(make!());".replace("DATA", &name);
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"), None, Some(&text), &[],).is_err());
                    }
                }
            }
            /// Rejection is observable through the owner classifier.
            mod visit_expr {
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::property_config(24))]
                    #[test]
                    fn rejects_unowned_syntax(name in "Type[A-Z]{0,8}") {
                        let text = "enum DATA { A = call() }".replace("DATA", &name);
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"), None, Some(&text), &[],).is_err());
                    }
                }
            }
            /// Rejection is observable through the owner classifier.
            mod visit_attribute {
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::property_config(24))]
                    #[test]
                    fn rejects_unowned_syntax(name in "Type[A-Z]{0,8}") {
                        let text = "#[custom] struct DATA;".replace("DATA", &name);
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"), None, Some(&text), &[],).is_err());
                    }
                }
            }
            /// Rejection is observable through the owner classifier.
            mod visit_type_array {
                proptest::proptest! {
                    #![proptest_config(super::super::super::super::test_support::property_config(24))]
                    #[test]
                    fn rejects_unowned_syntax(name in "Type[A-Z]{0,8}") {
                        let text = "struct DATA([u8; call()]);".replace("DATA", &name);
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"), None, Some(&text), &[],).is_err());
                    }
                }
            }
        }
    }
    /// Qualification is invariant under consistent renaming and literal substitution.
    mod classify_rust {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(24))]
            #[test]
            fn syntax_and_routing(ident in "T[a-z]{1,8}", number in proptest::num::u8::ANY) {
                super::super::test_support::nominal_controls(&ident);
                super::super::test_support::rust_rules(&ident, number);
            }
        }
    }
}
