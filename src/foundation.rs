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

use crate::ParseError;
use crate::artifacts::ArtifactsError;
use crate::workspace::{WorkspaceError, graph::workspace_member_packages};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
};
use core::error::Error;
use quote::ToTokens as _;
use std::path::{Path, PathBuf};
use toml::de::Error as TomlError;
use verus_syn::{
    Attribute, Expr, File, Item, Lit, Meta, Token, punctuated::Punctuated, spanned::Spanned as _,
    visit::Visit,
};

/// Imported origin of bare `verus!` in the current module scope.
#[derive(Clone, Copy, Eq, PartialEq)]
enum BareVerusImport {
    /// No recognized `verus!` import is active.
    None,
    /// Bare `verus!` is shadowed or ambiguously imported from both `vstd` and `verin`.
    Shadowed,
    /// Unambiguously imported from `verin`.
    Verin,
    /// Unambiguously imported from `vstd::prelude`.
    Vstd,
}

/// Whether the current source file owns selected executable functions in this diff.
#[derive(Clone, Copy, Eq, PartialEq)]
enum FileSelection {
    /// Existing file with independently selected executable owners.
    Existing {
        /// Whether the owning package runs Verus verification.
        verified: bool,
    },
    /// Newly introduced file with independently selected executable owners.
    New {
        /// Whether the owning package runs Verus verification.
        verified: bool,
    },
    /// File has no directly selected executable owners in this diff.
    Unselected,
}

/// Failure classifying declarations or running project qualification checks.
#[derive(Debug, thiserror::Error)]
#[expect(
    clippy::module_name_repetitions,
    reason = "FoundationError is the public module error type"
)]
pub enum FoundationError {
    /// Cargo target or cached artifact validation failed.
    #[error(transparent)]
    Artifacts(#[from] ArtifactsError),
    /// A Cargo qualification command exited with a non-zero status.
    #[error("cargo {args} failed ({status})\n{stdout}\n{stderr}")]
    CargoCommandFailed {
        /// Space-joined Cargo arguments.
        args: String,
        /// Formatted process exit status.
        status: String,
        /// Captured standard error output.
        stderr: String,
        /// Captured standard output.
        stdout: String,
    },
    /// Command runner port failed to execute or complete a Cargo invocation.
    #[error(transparent)]
    CargoRunner(Box<dyn Error + Send + Sync>),
    /// Parsing a Cargo Clippy JSON artifact record failed.
    #[error("invalid Cargo Clippy artifact record")]
    ClippyArtifactInvalid(#[source] serde_json::Error),
    /// External environment variable could override compiler lint levels.
    #[error("{variable} can override compiler lints during project qualification")]
    CompilerLintOverride {
        /// Environment variable name carrying lint overrides.
        variable: String,
    },
    /// Derived `Ord` or `PartialOrd` field/variant ordering changed for a prior nominal type.
    #[error("derived ordering changed for {kind} {name}")]
    DerivedOrderingChanged {
        /// Nominal declaration kind (`enum` or `struct`).
        kind: NominalDeclKind,
        /// Type identifier whose ordering changed.
        name: String,
    },
    /// Implicit enum discriminant assignment changed for a prior enum.
    #[error("implicit discriminant changed for enum {name}")]
    ImplicitDiscriminantChanged {
        /// Enum identifier whose discriminants shifted.
        name: String,
    },
    /// Parsing JSON returned by `cargo metadata` failed.
    #[error("invalid cargo metadata for {}", root.display())]
    InvalidCargoMetadata {
        /// Checkout root directory queried.
        root: PathBuf,
        /// Underlying JSON deserialization error.
        #[source]
        source: serde_json::Error,
    },
    /// Package `metadata.verus` table had an invalid shape or non-boolean `verify`.
    #[error("invalid Verus metadata for {name}: expected boolean package.metadata.verus.verify")]
    InvalidVerusMetadata {
        /// Workspace package name (or `<unnamed>`).
        name: String,
    },
    /// Manifest disabled Verus verification that was previously enabled.
    #[error("Cargo manifest disabled Verus verification")]
    ManifestDisabledVerus,
    /// Manifest added or removed a `[workspace]` table, shifting package boundaries.
    #[error("changed Cargo manifest moves the package boundary")]
    ManifestMovesPackageBoundary,
    /// Parsing a `Cargo.toml` manifest failed.
    #[error(transparent)]
    ManifestParse(#[from] TomlError),
    /// Changed `Cargo.toml` manifest was deleted.
    #[error("changed Cargo manifest was removed")]
    ManifestRemoved,
    /// Changed compiler, lint, or dependency settings require separate qualification.
    #[error("changed compiler, lint or dependency settings require separate qualification")]
    ManifestSettingsChanged,
    /// Manifest contained unsupported changes to Cargo target routing or build settings.
    #[error("unsupported changes to Cargo target routing or build configuration")]
    ManifestUnsupportedTargetOrBuild,
    /// Cargo metadata omitted a required field.
    #[error("Cargo metadata omitted {field}")]
    MetadataMissingField {
        /// Human-readable description of the omitted field.
        field: &'static str,
    },
    /// Cargo metadata contained no packages to verify.
    #[error("Cargo metadata has no packages to check")]
    MetadataNoPackages,
    /// Newly introduced nominal declarations require parent name-resolution evidence.
    #[error("new nominal declarations {names:?} require parent name-resolution evidence")]
    NewNominalDeclarations {
        /// Nominal identifiers introduced in the revised file.
        names: BTreeSet<String>,
    },
    /// An existing nominal type changed its constructor namespace or was removed.
    #[error("nominal binding changed for {name}")]
    NominalBindingChanged {
        /// Qualified nominal identifier whose binding changed.
        name: String,
    },
    /// Parsing Rust or Verus source failed.
    #[error(transparent)]
    Parse(#[from] ParseError),
    /// Rustdoc option before a lint flag could not be unambiguously parsed.
    #[error("cannot disambiguate {argument} before a Rustdoc lint option in {variable}")]
    RustdocAmbiguousOption {
        /// Preceding flag token.
        argument: String,
        /// Rustdoc environment variable name.
        variable: String,
    },
    /// Rustdoc environment variable used grouped short lint flags (such as `-vvA...`).
    #[error("cannot establish project lint levels for grouped Rustdoc switches in {variable}")]
    RustdocGroupedSwitches {
        /// Rustdoc environment variable name.
        variable: String,
    },
    /// Rustdoc lint switch lacked its required operand.
    #[error("missing Rustdoc lint operand in {variable}")]
    RustdocMissingLintOperand {
        /// Rustdoc environment variable name.
        variable: String,
    },
    /// Rustdoc environment variable contained non-UTF-8 bytes.
    #[error("non-UTF-8 Rustdoc setting {variable}")]
    RustdocNonUtf8Setting {
        /// Rustdoc environment variable name.
        variable: String,
    },
    /// Rustdoc environment variable referenced `@` response files.
    #[error("cannot establish project lint levels for Rustdoc response files in {variable}")]
    RustdocResponseFiles {
        /// Rustdoc environment variable name.
        variable: String,
    },
    /// Serde wire naming attributes changed on a prior nominal type.
    #[error("Serde naming rules changed for {name}")]
    SerdeNamingChanged {
        /// Type identifier whose Serde naming rules changed.
        name: String,
    },
    /// Changed file path has no qualification rule.
    #[error("no qualification for the changed syntax or configuration in {}", path.display())]
    UnqualifiedChange {
        /// Path of the changed file.
        path: PathBuf,
    },
    /// Residual declaration or executable syntax lacked a qualified owner.
    #[error("unsupported changed declaration or unowned executable in {}: {details}", path.display())]
    UnsupportedDeclaration {
        /// Summary of residual items that differed.
        details: String,
        /// Source file path.
        path: PathBuf,
    },
    /// Parsing the tokens inside a `verus!` wrapper macro failed.
    #[error("Verus macro parse failed")]
    VerusMacroParse(#[source] verus_syn::Error),
    /// Workspace package or target graph lookup failed.
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
}

impl FoundationError {
    /// Wrap a subprocess or supervision error from the command runner port.
    #[inline]
    pub fn runner<E>(error: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::CargoRunner(Box::new(error))
    }
}

/// Nominal declaration kind whose derived ordering changed.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum NominalDeclKind {
    /// Nominal `enum` declaration.
    #[verin(wire = "enum")]
    Enum,
    /// Nominal `struct` declaration.
    #[verin(wire = "struct")]
    Struct,
}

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

/// Namespace shadowing inherited from enclosing modules for `verus!`, `verin`, and `vstd`.
#[derive(Clone, Copy)]
enum ParentShadow {
    /// Bare `verus!` is shadowed (which also shadows `verin` and `vstd` for child modules).
    AllShadowed,
    /// Bare `verus!` is not shadowed; individual crate roots may still be shadowed.
    Namespaces {
        /// Whether `verin` may be shadowed in the module namespace.
        verin: bool,
        /// Whether `vstd` may be shadowed in the module namespace.
        vstd: bool,
    },
}

impl ParentShadow {
    /// Initial unshadowed namespace state at a module root.
    const fn unshadowed() -> Self {
        Self::Namespaces {
            verin: false,
            vstd: false,
        }
    }
}

/// Namespaces indexed by module path and nominal name.
type NominalBindings = BTreeMap<(Vec<String>, String), NominalNamespace>;

/// Retain syntax that needs an executable owner or explicit support.
/// A declaration is eligible only if its fields contain no executable expression or macro.
#[derive(Default)]
struct Declaration {
    /// Whether pure feature-only `#[cfg(...)]` attributes are admissible on this declaration.
    allow_feature_cfg: bool,
    /// Whether the declaration contains syntax requiring a separate owner.
    unsupported: bool,
}

/// Previous items that can be matched once while traversing the current module.
#[derive(Default)]
#[expect(
    clippy::absolute_paths,
    reason = "keep history map types scoped to their owner"
)]
struct PreviousDeclarations {
    /// Identical syntax must retain its ordinary or verified classification.
    items: alloc::collections::BTreeMap<(bool, String), Vec<Item>>,
    /// Derived comparisons use type identity across plain Rust and expanded Verus.
    ordered: alloc::collections::BTreeMap<String, Item>,
    /// Position of each implicit discriminant in a fieldless enum.
    ordinals: BTreeMap<String, BTreeMap<String, usize>>,
    /// Explicit wire names for existing declarations.
    serde_names: alloc::collections::BTreeMap<String, Vec<(String, String)>>,
}

/// Retained syntax entry pairing its canonical token key with a human-readable diagnostic label.
struct ResidualEntry {
    /// Human-readable label (kind, identifier, and 1-based line number) for diagnostics.
    label: String,
    /// Canonical token stream string used for equality comparison.
    tokens: String,
}

/// Outcome of scanning a source file for residual syntax not covered by selected owners.
struct ResidualScan {
    /// Residual syntax entries retained in source order.
    entries: Vec<ResidualEntry>,
    /// Whether any covered external `mod` declaration was encountered.
    mounted: bool,
}

/// Context for additions whose executable owners were independently selected in this diff.
struct Routing<'source> {
    /// Where the Cargo-resolved parent module looks up external children.
    directory: &'source Path,
    /// Selected executable source paths and newly qualified router modules reaching them.
    routed: &'source [&'source Path],
    /// Whether this source file owns selected executable code and Verus verification.
    selection: FileSelection,
}

/// Module-level import and shadow state for `vstd::prelude::verus!` and `verin::verus!`.
#[derive(Clone, Copy)]
struct WrapperBindings {
    /// Resolved origin (or shadow state) of bare `verus!` in this module.
    bare_import: BareVerusImport,
    /// Whether `verin` may be shadowed in the module namespace.
    verin_shadow: bool,
    /// Whether `vstd` may be shadowed in the module namespace.
    vstd_shadow: bool,
}

impl WrapperBindings {
    /// Walk a `use` tree recursively so grouped imports resolve `verin::verus` and `vstd::prelude::verus`.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow each part of the parsed Rust import tree"
    )]
    fn observe_tree(
        &mut self,
        tree: &verus_syn::UseTree,
        prefix: &mut Vec<String>,
        unconditional: bool,
    ) {
        use verus_syn::{UseTree, ext::IdentExt as _};
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.unraw().to_string());
                self.observe_tree(&path.tree, prefix, unconditional);
                let _popped = prefix.pop();
            }
            UseTree::Group(group) => {
                for item in &group.items {
                    self.observe_tree(item, prefix, unconditional);
                }
            }
            UseTree::Name(import) => {
                let leaf = import.ident.unraw().to_string();
                let bound = if leaf == "self" {
                    prefix.last().map(String::as_str)
                } else {
                    Some(leaf.as_str())
                };
                let segments: Vec<&str> = prefix.iter().map(String::as_str).collect();
                match (segments.as_slice(), leaf.as_str()) {
                    (["vstd", "prelude"], "verus") => {
                        if unconditional {
                            self.bare_import = self.bare_import.observe_vstd();
                        }
                    }
                    (["verin"], "verus") => {
                        if unconditional {
                            self.bare_import = self.bare_import.observe_verin();
                        }
                    }
                    _ => {
                        self.vstd_shadow |= bound == Some("vstd");
                        self.verin_shadow |= bound == Some("verin");
                        if bound == Some("verus") {
                            self.bare_import = BareVerusImport::Shadowed;
                        }
                    }
                }
            }
            UseTree::Rename(import) => {
                let alias = import.rename.unraw().to_string();
                self.vstd_shadow |= alias == "vstd";
                self.verin_shadow |= alias == "verin";
                if alias == "verus" {
                    self.bare_import = BareVerusImport::Shadowed;
                }
            }
            UseTree::Glob(_) => {
                let segments: Vec<&str> = prefix.iter().map(String::as_str).collect();
                match segments.as_slice() {
                    ["vstd", "prelude"] => {
                        if unconditional {
                            self.bare_import = self.bare_import.observe_vstd();
                        }
                    }
                    ["verin"] => {
                        if unconditional {
                            self.bare_import = self.bare_import.observe_verin();
                        }
                    }
                    _ => {
                        self.vstd_shadow = true;
                        self.verin_shadow = true;
                        self.bare_import = BareVerusImport::Shadowed;
                    }
                }
            }
        }
    }

    /// Update import and crate-shadow state from one `use` item.
    fn observe_use(&mut self, import: &verus_syn::ItemUse) {
        let mut prefix = Vec::new();
        self.observe_tree(&import.tree, &mut prefix, import.attrs.is_empty());
    }
}

impl FileSelection {
    /// Whether the file was newly introduced with checked executable functions.
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "only the file-introduction variant matters here"
    )]
    const fn has_new_executables(self) -> bool {
        matches!(self, Self::New { .. })
    }

    /// Whether the file has directly selected executable owners in this diff.
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "both existing and new selected files own executables"
    )]
    const fn is_selected(self) -> bool {
        matches!(self, Self::Existing { .. } | Self::New { .. })
    }

    /// Whether the file has selected executable owners in a Verus-verified package.
    const fn is_verified_selected(self) -> bool {
        matches!(
            self,
            Self::Existing { verified: true } | Self::New { verified: true }
        )
    }
}

impl BareVerusImport {
    /// Record an explicit `verin::verus` or `verin::*` import.
    const fn observe_verin(self) -> Self {
        match self {
            Self::None | Self::Verin => Self::Verin,
            Self::Vstd | Self::Shadowed => Self::Shadowed,
        }
    }

    /// Record an explicit `vstd::prelude::verus` or `vstd::prelude::*` import.
    const fn observe_vstd(self) -> Self {
        match self {
            Self::None | Self::Vstd => Self::Vstd,
            Self::Verin | Self::Shadowed => Self::Shadowed,
        }
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the default visitor traverses every other syntax node"
)]
impl<'ast> Visit<'ast> for Declaration {
    fn visit_attribute(&mut self, i: &'ast Attribute) {
        self.unsupported |=
            !(declaration_attribute(i) || (self.allow_feature_cfg && feature_cfg_attribute(i)));
    }

    fn visit_expr(&mut self, _: &'ast Expr) {
        self.unsupported = true;
    }

    fn visit_macro(&mut self, _: &'ast verus_syn::Macro) {
        self.unsupported = true;
    }

    fn visit_type_array(&mut self, i: &'ast verus_syn::TypeArray) {
        let valid_length = matches!(
            &i.len,
            Expr::Lit(length) if length.attrs.is_empty() && matches!(&length.lit, Lit::Int(_))
        ) || matches!(
            &i.len,
            Expr::Path(path)
                if path.attrs.is_empty()
                    && path.qself.is_none()
                    && path.path.get_ident().is_some()
        );
        self.unsupported |= !valid_length;
        self.visit_type(&i.elem);
    }
}

impl PreviousDeclarations {
    /// Record ordinary and wrapped declarations in their enclosing Rust module.
    #[expect(
        clippy::pattern_type_mismatch,
        clippy::wildcard_enum_match_arm,
        reason = "record only borrowed nominal declarations with derived ordering"
    )]
    fn collect(&mut self, items: Vec<Item>, verus: bool) -> Result<(), FoundationError> {
        use verus_syn::ext::IdentExt as _;
        for item in items {
            if let Some(wrapper) = verus_macro(&item) {
                let inner = verus_syn::parse2::<File>(wrapper.tokens.clone())
                    .map_err(FoundationError::VerusMacroParse)?;
                self.collect(inner.items, true)?;
            } else {
                let ordered_name = match &item {
                    Item::Enum(declared) if derives_order(&declared.attrs) => Some(&declared.ident),
                    Item::Struct(declared) if derives_order(&declared.attrs) => {
                        Some(&declared.ident)
                    }
                    _ => None,
                };
                if let Some(name) = ordered_name {
                    self.ordered.insert(name.unraw().to_string(), item.clone());
                }
                if let Some((name, positions)) = ordinal_entry(&item) {
                    self.ordinals.insert(name, positions);
                }
                if let Some((name, rules)) = serde_names(&item) {
                    self.serde_names.insert(name, rules);
                }
                self.items
                    .entry((verus, item.to_token_stream().to_string()))
                    .or_default()
                    .push(item);
            }
        }
        Ok(())
    }
}

#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "present module lookup before its coverage check"
)]
impl Routing<'_> {
    /// Resolve a standard module mount to a selected source file or qualified router module.
    fn module_selected(&self, name: &str) -> bool {
        let plain = self.directory.join(format!("{name}.rs"));
        let nested = self.directory.join(name).join("mod.rs");
        self.routed
            .iter()
            .any(|entry| *entry == plain || *entry == nested)
    }

    /// Recognize inert declarations whose owners are covered by the same comparison.
    #[expect(
        clippy::wildcard_enum_match_arm,
        clippy::pattern_type_mismatch,
        reason = "accept only the listed borrowed AST variants"
    )]
    fn covered(&self, item: &Item, verus: bool) -> bool {
        match item {
            Item::Mod(module) => {
                module.content.is_none()
                    && module.attrs.iter().all(declaration_attribute)
                    && self.module_selected(&module.ident.to_string())
            }
            Item::Use(import) if import.attrs.iter().all(declaration_attribute) => {
                !verus && self.selection.has_new_executables()
            }
            Item::ExternCrate(extern_crate) => {
                self.selection.has_new_executables()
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
                    && self.selection.has_new_executables()
                    && constant.attrs.iter().all(declaration_attribute)
                    && constant.expr.as_deref().is_some_and(literal)
                    && constant.block.is_none()
            }
            Item::Trait(contract) => {
                self.selection.has_new_executables() && required_signatures(contract)
            }
            Item::Impl(block) => {
                self.selection.is_selected() && block.trait_.is_none() && covered_impl_header(block)
            }
            _ => false,
        }
    }
}

/// A newly selected source may declare a required interface without introducing default behavior.
fn required_signatures(contract: &verus_syn::ItemTrait) -> bool {
    let mut declaration = Declaration::default();
    declaration.visit_item_trait(contract);
    !declaration.unsupported && contract.unsafety.is_none() && contract.auto_token.is_none()
        && contract.constness.is_none() && contract.restriction.is_none() && contract.supertraits.is_empty()
        && contract.generics.params.is_empty() && contract.generics.where_clause.is_none()
        && !contract.items.is_empty()
        && contract.items.iter().all(|member| matches!(member, verus_syn::TraitItem::Fn(required)
            if required.default.is_none() && required.semi_token.is_some() && required.sig.unsafety.is_none()
                && required.sig.abi.is_none() && matches!(required.sig.mode, verus_syn::FnMode::Default)))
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

/// Return whether a `cfg(...)` predicate depends solely on explicit Cargo feature flags.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "inspect borrowed cfg predicate syntax"
)]
fn feature_cfg_predicate(meta: &Meta) -> bool {
    match meta {
        Meta::NameValue(named) => {
            named.path.is_ident("feature")
                && matches!(
                    &named.value,
                    Expr::Lit(lit) if lit.attrs.is_empty() && matches!(lit.lit, Lit::Str(_))
                )
        }
        Meta::List(list) => {
            let Ok(parts) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            if list.path.is_ident("not") {
                parts.len() == 1 && parts.iter().all(feature_cfg_predicate)
            } else if list.path.is_ident("all") || list.path.is_ident("any") {
                !parts.is_empty() && parts.iter().all(feature_cfg_predicate)
            } else {
                false
            }
        }
        Meta::Path(_) => false,
    }
}

/// Return whether an attribute is a pure Cargo feature gate (`#[cfg(feature = "...")]`).
fn feature_cfg_attribute(attr: &Attribute) -> bool {
    attr.path().is_ident("cfg")
        && attr
            .parse_args::<Meta>()
            .is_ok_and(|meta| feature_cfg_predicate(&meta))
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

/// Permit only style expectations on a new file whose executable owners will run.
#[expect(
    clippy::pattern_type_mismatch,
    clippy::wildcard_enum_match_arm,
    reason = "inspect only lint paths after checking the expectation syntax"
)]
fn new_file_style_lint(attr: &Attribute) -> bool {
    if !attr.path().is_ident("expect") || !declaration_attribute(attr) {
        return false;
    }
    attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .is_ok_and(|arguments| {
            arguments.iter().all(|argument| match argument {
                Meta::Path(path) => matches!(
                    path.to_token_stream().to_string().as_str(),
                    "clippy :: arbitrary_source_item_ordering"
                        | "clippy :: pattern_type_mismatch"
                        | "clippy :: pub_use"
                        | "clippy :: question_mark_used"
                        | "clippy :: self_named_module_files"
                        | "clippy :: single_call_fn"
                        | "clippy :: std_instead_of_alloc"
                        | "clippy :: std_instead_of_core"
                ),
                _ => true,
            })
        })
}

/// Recognize the file-layout lint on a newly mounted test module.
fn test_module_lint(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg_attr") {
        return false;
    }
    let parse = Punctuated::<Meta, Token![,]>::parse_terminated;
    let Ok(components) = attr.parse_args_with(parse) else {
        return false;
    };
    let mut parts = components.into_iter();
    let (Some(Meta::Path(test)), Some(Meta::List(expect)), None) =
        (parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    if !test.is_ident("test") || !expect.path.is_ident("expect") {
        return false;
    }
    let Ok(arguments) = expect.parse_args_with(parse) else {
        return false;
    };
    let mut args = arguments.into_iter();
    let layout = matches!(args.next(), Some(Meta::Path(path)) if path.to_token_stream().to_string() == "clippy :: self_named_module_files");
    let reason = match args.next() {
        None => true,
        Some(Meta::NameValue(arg)) => {
            arg.path.is_ident("reason")
                && matches!(&arg.value, Expr::Lit(lit) if lit.attrs.is_empty() && matches!(&lit.lit, Lit::Str(_)))
        }
        Some(_) => false,
    };
    layout && reason && args.next().is_none()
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

/// A Verus proxy declaration binds a runtime type to its verified representation.
fn proxy(declaration: &Item) -> bool {
    let external_type = |attr: &Attribute| matches!(&attr.meta, Meta::Path(path) if path.to_token_stream().to_string() == "verifier :: external_type_specification");
    let allowed_attribute = |attr: &Attribute| {
        external_type(attr)
            || ((attr.path().is_ident("doc") || attr.path().is_ident("expect"))
                && declaration_attribute(attr))
            || matches!(&attr.meta, Meta::List(list) if list.path.is_ident("doc")
                && matches!(list.delimiter, verus_syn::MacroDelimiter::Paren(_))
                && list.parse_args::<verus_syn::Ident>().is_ok_and(|ident| ident == "hidden"))
    };
    matches!(declaration, Item::Struct(item) if item.attrs.iter().any(external_type)
        && item.attrs.iter().all(allowed_attribute)
        && matches!(item.mode, verus_syn::DataMode::Default) && item.generics.params.is_empty() && item.generics.where_clause.is_none()
        && matches!(&item.fields, verus_syn::Fields::Unnamed(fields) if fields.unnamed.len() == 1
            && fields.unnamed.iter().all(|field| field.attrs.is_empty() && matches!(&field.ty, verus_syn::Type::Path(ty)
                if ty.qself.is_none() && ty.path.get_ident().is_some()))))
}

/// Bind conventional Verus macro invocations before interpreting their token trees.
/// Unknown macro expansion and explicit shadowing leave an unqualified invocation opaque.
#[inline]
pub(crate) fn bind_verus_wrappers(items: &mut [Item]) {
    bind_wrappers(items, ParentShadow::unshadowed());
}

/// Recognized Verus macro wrapper path before or after canonical crate binding.
#[inline]
pub(crate) fn is_known_verus_wrapper_path(path: &verus_syn::Path) -> bool {
    matches!(
        path.to_token_stream().to_string().as_str(),
        "verus"
            | "r#verus"
            | "vstd :: prelude :: verus"
            | ":: vstd :: prelude :: verus"
            | "verin :: verus"
            | ":: verin :: verus"
    )
}

/// A bare name needs an explicit Verus import in this module and a known macro origin.
#[expect(
    clippy::wildcard_enum_match_arm,
    clippy::pattern_type_mismatch,
    reason = "only module namespace and macro bindings affect wrapper resolution"
)]
fn bind_wrappers(items: &mut [Item], parent_shadow: ParentShadow) {
    use verus_syn::ext::IdentExt as _;
    let bindings = wrapper_bindings(items, parent_shadow);
    let child_shadow = if bindings.bare_import == BareVerusImport::Shadowed {
        ParentShadow::AllShadowed
    } else {
        ParentShadow::Namespaces {
            verin: bindings.verin_shadow,
            vstd: bindings.vstd_shadow,
        }
    };
    for item in items {
        match item {
            Item::Mod(module) => {
                if let Some((_, nested)) = &mut module.content {
                    bind_wrappers(nested, child_shadow);
                }
            }
            Item::Macro(wrapper) if wrapper.attrs.is_empty() && wrapper.ident.is_none() => {
                let path = &wrapper.mac.path;
                let spelling = path.to_token_stream().to_string();
                let bare = path.get_ident().is_some_and(|name| name.unraw() == "verus");
                let bind_vstd = !bindings.vstd_shadow
                    && (spelling == "vstd :: prelude :: verus"
                        || (bare && bindings.bare_import == BareVerusImport::Vstd));
                let bind_verin = !bindings.verin_shadow
                    && (spelling == "verin :: verus"
                        || (bare && bindings.bare_import == BareVerusImport::Verin));
                if bind_vstd {
                    wrapper.mac.path = verus_syn::parse_quote!(::vstd::prelude::verus);
                } else if bind_verin {
                    wrapper.mac.path = verus_syn::parse_quote!(::verin::verus);
                } else {
                    // Leave shadowed or unrecognized macros unbound so selection fails closed.
                }
            }
            _ => {}
        }
    }
}

/// Collect same-module `macro_rules!` definitions keyed by unraw identifier.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow local macro_rules definitions without cloning items"
)]
fn local_macro_definitions(items: &[Item]) -> BTreeMap<String, proc_macro2::TokenStream> {
    use verus_syn::ext::IdentExt as _;
    let mut macros = BTreeMap::new();
    for item in items {
        let Item::Macro(mac) = item else {
            continue;
        };
        if let (true, Some(ident)) = (mac.mac.path.is_ident("macro_rules"), &mac.ident) {
            macros.insert(ident.unraw().to_string(), mac.mac.tokens.clone());
        }
    }
    macros
}

/// Return whether a local macro definition or invocation can emit a module-level `vstd`/`verus` binding.
fn macro_can_shadow(
    stream: &proc_macro2::TokenStream,
    local_macros: &BTreeMap<String, proc_macro2::TokenStream>,
    visited: &mut BTreeSet<String>,
) -> bool {
    use proc_macro2::{Delimiter, TokenTree};
    let mut tokens = stream.clone().into_iter().peekable();
    let mut next_brace_is_body = false;
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Ident(ident) => {
                let raw = ident.to_string();
                let name = raw.trim_start_matches("r#");
                if matches!(name, "macro_rules" | "mod" | "extern" | "use" | "macro_use") {
                    return true;
                }
                if matches!(name, "impl" | "fn") {
                    next_brace_is_body = true;
                    continue;
                }
                if tokens
                    .next_if(|next| matches!(next, TokenTree::Punct(mark) if mark.as_char() == '!'))
                    .is_some()
                {
                    let Some(TokenTree::Group(group)) = tokens.next() else {
                        return true;
                    };
                    if name == "verus" {
                        if macro_can_shadow(&group.stream(), local_macros, visited) {
                            return true;
                        }
                    } else if let Some(body) = local_macros.get(name) {
                        if (visited.insert(name.to_owned())
                            && macro_can_shadow(body, local_macros, visited))
                            || macro_can_shadow(&group.stream(), local_macros, visited)
                        {
                            return true;
                        }
                    } else {
                        return true;
                    }
                }
            }
            TokenTree::Punct(mark) if mark.as_char() == ';' => next_brace_is_body = false,
            TokenTree::Group(group) => {
                if group.delimiter() == Delimiter::Brace && next_brace_is_body {
                    next_brace_is_body = false;
                    continue;
                }
                if macro_can_shadow(&group.stream(), local_macros, visited) {
                    return true;
                }
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
    false
}

/// Check whether a local `macro_rules!` invocation is provably free of namespace shadowing.
fn is_safe_local_macro(
    mac: &verus_syn::ItemMacro,
    local_macros: &BTreeMap<String, proc_macro2::TokenStream>,
) -> bool {
    use verus_syn::ext::IdentExt as _;
    mac.mac
        .path
        .get_ident()
        .map(|ident| ident.unraw().to_string())
        .and_then(|name| {
            let body = local_macros.get(&name)?;
            let mut visited = BTreeSet::from([name]);
            Some(
                !macro_can_shadow(body, local_macros, &mut visited)
                    && !macro_can_shadow(&mac.mac.tokens, local_macros, &mut visited),
            )
        })
        .unwrap_or(false)
}

/// Inspect possible crate or textual macro bindings introduced at this exact module level.
#[expect(
    clippy::wildcard_enum_match_arm,
    clippy::pattern_type_mismatch,
    reason = "only module or macro bindings affect the Verus path"
)]
fn wrapper_bindings(items: &[Item], parent_shadow: ParentShadow) -> WrapperBindings {
    use verus_syn::ext::IdentExt as _;
    let local_macros = local_macro_definitions(items);
    let mut state = match parent_shadow {
        ParentShadow::AllShadowed => WrapperBindings {
            bare_import: BareVerusImport::Shadowed,
            verin_shadow: true,
            vstd_shadow: true,
        },
        ParentShadow::Namespaces { verin, vstd } => WrapperBindings {
            bare_import: BareVerusImport::None,
            verin_shadow: verin,
            vstd_shadow: vstd,
        },
    };
    let mut bare = false;
    let has_macro_attr = |attrs: &[Attribute]| {
        attrs
            .iter()
            .any(|attr| attr.path().is_ident("macro_use") || attr.path().is_ident("cfg_attr"))
    };
    for item in items {
        match item {
            Item::Use(import) => state.observe_use(import),
            Item::Mod(module) => {
                state.vstd_shadow |= module.ident.unraw() == "vstd";
                state.verin_shadow |= module.ident.unraw() == "verin";
                if has_macro_attr(&module.attrs) {
                    state.bare_import = BareVerusImport::Shadowed;
                }
            }
            Item::ExternCrate(external) => {
                state.vstd_shadow |= external
                    .rename
                    .as_ref()
                    .is_some_and(|(_, name)| name.unraw() == "vstd");
                state.verin_shadow |= external
                    .rename
                    .as_ref()
                    .is_some_and(|(_, name)| name.unraw() == "verin");
                if has_macro_attr(&external.attrs) {
                    state.bare_import = BareVerusImport::Shadowed;
                }
            }
            Item::Macro(mac) if mac.ident.is_some() => {
                if mac
                    .ident
                    .as_ref()
                    .is_some_and(|name| name.unraw() == "verus")
                {
                    state.bare_import = BareVerusImport::Shadowed;
                }
            }
            Item::Macro(mac) => {
                bare |= mac
                    .mac
                    .path
                    .get_ident()
                    .is_some_and(|name| name.unraw() == "verus");
                let parsed = is_known_verus_wrapper_path(&mac.mac.path)
                    .then(|| verus_syn::parse2::<File>(mac.mac.tokens.clone()))
                    .and_then(Result::ok);
                if let Some(body) = parsed {
                    let inner = wrapper_bindings(&body.items, ParentShadow::unshadowed());
                    if inner.bare_import == BareVerusImport::Shadowed {
                        state.bare_import = BareVerusImport::Shadowed;
                    }
                    state.vstd_shadow |= inner.vstd_shadow;
                    state.verin_shadow |= inner.verin_shadow;
                } else if !is_safe_local_macro(mac, &local_macros) {
                    // The expansion may introduce both a macro and a Rust type-namespace binding.
                    state.bare_import = BareVerusImport::Shadowed;
                    state.vstd_shadow = true;
                    state.verin_shadow = true;
                } else {
                    // Safe local macro expansion cannot shadow `vstd`, `verin`, or `verus`.
                }
            }
            _ => {}
        }
    }
    let opaque_bare = bare
        && matches!(
            state.bare_import,
            BareVerusImport::None | BareVerusImport::Shadowed
        );
    // An opaque bare `verus!` may itself emit a module or an import named `vstd` or `verin`.
    state.verin_shadow |= opaque_bare;
    state.vstd_shadow |= opaque_bare;
    state
}

/// Both declaration qualification and executable selection use the same resolved wrapper.
#[inline]
pub(crate) fn is_verus_wrapper(wrapper: &verus_syn::ItemMacro) -> bool {
    wrapper.attrs.is_empty()
        && wrapper.ident.is_none()
        && matches!(
            wrapper.mac.path.to_token_stream().to_string().as_str(),
            ":: vstd :: prelude :: verus" | ":: verin :: verus"
        )
}

/// Collect scoped nominal bindings from a Rust module and its transparent Verus wrappers.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only nominal declarations and their module owners introduce the bindings compared here"
)]
#[expect(
    clippy::pattern_type_mismatch,
    reason = "read test attributes without moving the nominal item before processing it"
)]
fn nominal_namespaces(root: File) -> Result<NominalBindings, FoundationError> {
    use crate::workspace::graph::{configured_for_tests, configured_inactive_on_host};
    use verus_syn::Fields;
    use verus_syn::ext::IdentExt as _;
    let mut remaining = vec![(Vec::new(), root.items)];
    let mut result = BTreeMap::new();
    while let Some((scope, items)) = remaining.pop() {
        for item in items {
            let attributes = match &item {
                Item::Struct(model) => &model.attrs,
                Item::Enum(model) => &model.attrs,
                Item::Mod(module) => &module.attrs,
                Item::Macro(wrapper) => &wrapper.attrs,
                _ => continue,
            };
            if attributes
                .iter()
                .any(|attr| configured_for_tests(attr) || configured_inactive_on_host(attr))
            {
                continue;
            }
            if let Some(wrapper) = verus_macro(&item) {
                let inner = verus_syn::parse2::<File>(wrapper.tokens.clone())
                    .map_err(FoundationError::VerusMacroParse)?;
                remaining.push((scope.clone(), inner.items));
            } else {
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
}

/// Return scoped nominal names for selection and working-tree comparison.
pub(crate) fn nominal_bindings(
    root: File,
) -> Result<BTreeSet<(Vec<String>, String)>, FoundationError> {
    Ok(nominal_namespaces(root)?.into_keys().collect())
}

/// Return introduced names and require preserved bindings for prior declarations.
pub(crate) fn introduced_nominal_syntax(
    before: File,
    after: File,
) -> Result<BTreeSet<String>, FoundationError> {
    use core::iter::once;

    let previous = nominal_namespaces(before)?;
    let current = nominal_namespaces(after)?;
    for (name, namespace) in &previous {
        if current.get(name) != Some(namespace) {
            return Err(FoundationError::NominalBindingChanged {
                name: name
                    .0
                    .iter()
                    .chain(once(&name.1))
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("::"),
            });
        }
    }

    Ok(current
        .into_keys()
        .filter(|name| !previous.contains_key(name))
        .map(|entry| entry.1)
        .collect())
}

/// Identify the Verus wrapper whose contents own nested declarations.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow the syntax beneath the macro item"
)]
fn verus_macro(item: &Item) -> Option<&verus_syn::Macro> {
    let Item::Macro(wrapper) = item else {
        return None;
    };
    is_verus_wrapper(wrapper).then_some(&wrapper.mac)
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

/// Summarize a single residual syntax item with its kind, identifier, and 1-based line number.
#[expect(
    clippy::pattern_type_mismatch,
    clippy::wildcard_enum_match_arm,
    reason = "match borrowed syntax items to render concise diagnostic labels"
)]
fn residual_item_label(item: &Item) -> String {
    let line = item.span().start().line;
    let summary = match item {
        Item::Fn(function) => format!("fn {}", function.sig.ident),
        Item::Struct(declared) => format!("struct {}", declared.ident),
        Item::Enum(declared) => format!("enum {}", declared.ident),
        Item::Type(alias) => format!("type {}", alias.ident),
        Item::Const(constant) => format!("const {}", constant.ident),
        Item::Static(declared) => format!("static {}", declared.ident),
        Item::Mod(module) => format!("mod {}", module.ident),
        Item::Trait(declared) => format!("trait {}", declared.ident),
        Item::Impl(block) => format!("impl {}", block.self_ty.to_token_stream()),
        Item::Use(_) => "use".to_owned(),
        Item::Macro(mac) => mac.ident.as_ref().map_or_else(
            || format!("{}!", mac.mac.path.to_token_stream()),
            |ident| format!("macro_rules! {ident}"),
        ),
        Item::ExternCrate(declared) => format!("extern crate {}", declared.ident),
        Item::Union(declared) => format!("union {}", declared.ident),
        Item::ForeignMod(_) => "extern block".to_owned(),
        _ => "item".to_owned(),
    };
    format!("{summary} (line {line})")
}

/// Summarize the mismatched residual entries between the prior and current snapshots.
fn summarize_residual_diff(original: &[ResidualEntry], current: &[ResidualEntry]) -> String {
    const LIMIT: usize = 5;
    let mut remaining_prior: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in original {
        let count = remaining_prior.entry(entry.tokens.as_str()).or_insert(0);
        *count = count.wrapping_add(1);
    }
    let mut remaining_current: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in current {
        let count = remaining_current.entry(entry.tokens.as_str()).or_insert(0);
        *count = count.wrapping_add(1);
    }
    let mut details = Vec::new();
    for entry in current {
        if let Some(count) = remaining_prior.get_mut(entry.tokens.as_str())
            && let Some(next) = count.checked_sub(1)
        {
            *count = next;
            continue;
        }
        details.push(entry.label.clone());
    }
    for entry in original {
        if let Some(count) = remaining_current.get_mut(entry.tokens.as_str())
            && let Some(next) = count.checked_sub(1)
        {
            *count = next;
            continue;
        }
        details.push(format!("removed {}", entry.label));
    }
    if details.is_empty() {
        return "reordered declarations".to_owned();
    }
    let total = details.len();
    let shown: Vec<&str> = details.iter().take(LIMIT).map(String::as_str).collect();
    total
        .checked_sub(LIMIT)
        .filter(|&count| count > 0)
        .map_or_else(
            || shown.join(", "),
            |extra| format!("{} (+{extra} more)", shown.join(", ")),
        )
}

/// Format a retained file-level inner attribute as a residual entry.
fn residual_file_attr(attr: &Attribute) -> ResidualEntry {
    ResidualEntry {
        label: format!(
            "#![{}] (line {})",
            attr.path().to_token_stream(),
            attr.span().start().line
        ),
        tokens: attr.to_token_stream().to_string(),
    }
}

/// Collapse retained items inside a `verus!` wrapper into one residual entry.
fn residual_verus_entry(nested: &[ResidualEntry]) -> ResidualEntry {
    let nested_tokens: Vec<&str> = nested.iter().map(|entry| entry.tokens.as_str()).collect();
    let nested_labels: Vec<&str> = nested.iter().map(|entry| entry.label.as_str()).collect();
    ResidualEntry {
        label: format!("verus! {{ {} }}", nested_labels.join(", ")),
        tokens: format!("verus!{nested_tokens:?}"),
    }
}

/// Reject Serde naming, derived-order, or implicit-discriminant drift against prior declarations.
#[expect(
    clippy::pattern_type_mismatch,
    clippy::wildcard_enum_match_arm,
    reason = "compare only borrowed nominal declarations with their recorded ordering"
)]
fn check_prior_invariants(
    item: &Item,
    previous: &PreviousDeclarations,
) -> Result<(), FoundationError> {
    use verus_syn::ext::IdentExt as _;
    if let Some((name, _)) = serde_names(item).filter(|(name, current)| {
        previous
            .serde_names
            .get(name)
            .is_some_and(|prior_rules| prior_rules != current)
    }) {
        return Err(FoundationError::SerdeNamingChanged { name });
    }
    let changed_order = match item {
        Item::Enum(current) => match previous.ordered.get(&current.ident.unraw().to_string()) {
            Some(Item::Enum(original)) if !preserves_order(original, current) => {
                Some((NominalDeclKind::Enum, &current.ident))
            }
            Some(Item::Struct(_)) => Some((NominalDeclKind::Enum, &current.ident)),
            _ => None,
        },
        Item::Struct(current) => match previous.ordered.get(&current.ident.unraw().to_string()) {
            Some(Item::Struct(original))
                if !preserves_parameters(&original.generics, &current.generics)
                    || !preserves_fields(&original.fields, &current.fields) =>
            {
                Some((NominalDeclKind::Struct, &current.ident))
            }
            Some(Item::Enum(_)) => Some((NominalDeclKind::Struct, &current.ident)),
            _ => None,
        },
        _ => None,
    };
    if let Some((kind, name)) = changed_order {
        return Err(FoundationError::DerivedOrderingChanged {
            kind,
            name: name.to_string(),
        });
    }
    if let Some(name) = ordinal_entry(item).and_then(|(name, positions)| {
        previous
            .ordinals
            .get(&name)
            .is_some_and(|prior| {
                positions.iter().any(|(variant, position)| {
                    prior.get(variant).is_some_and(|old| old != position)
                })
            })
            .then_some(name)
    }) {
        return Err(FoundationError::ImplicitDiscriminantChanged { name });
    }
    Ok(())
}

/// Retain unsupported items in source order and consume each previous item only once.
fn residual(
    file: &File,
    previous: &mut PreviousDeclarations,
    routing: Option<&Routing<'_>>,
    verus: bool,
) -> Result<ResidualScan, FoundationError> {
    let mut mounted = false;
    let mut entries: Vec<ResidualEntry> = file
        .shebang
        .iter()
        .map(|shebang| ResidualEntry {
            label: "shebang".to_owned(),
            tokens: shebang.clone(),
        })
        .collect();
    entries.extend(
        file.attrs
            .iter()
            .filter(|attr| {
                !((attr.path().is_ident("doc") && declaration_attribute(attr))
                    || (!verus
                        && routing.is_some_and(|scope| scope.selection.has_new_executables())
                        && (test_module_lint(attr) || new_file_style_lint(attr))))
            })
            .map(residual_file_attr),
    );
    for item in &file.items {
        if let Some(wrapper) = verus_macro(item) {
            let inner = verus_syn::parse2::<File>(wrapper.tokens.clone())
                .map_err(FoundationError::VerusMacroParse)?;
            let nested = residual(&inner, previous, routing, true)?;
            mounted |= nested.mounted;
            if !nested.entries.is_empty() {
                entries.push(residual_verus_entry(&nested.entries));
            }
            continue;
        }
        check_prior_invariants(item, previous)?;
        if verus && proxy(item) {
            continue;
        }
        let tokens = item.to_token_stream().to_string();
        let prior = previous
            .items
            .get_mut(&(verus, tokens.clone()))
            .and_then(Vec::pop);
        if prior.is_none()
            && routing.is_some_and(|scope| {
                scope.covered(item, verus)
                    || (verus && scope.selection.is_verified_selected() && checked_spec_impl(item))
            })
        {
            if matches!(item, Item::Mod(_)) {
                mounted = true;
            }
            continue;
        }
        // Aliases can redirect calls from unchanged functions and have no runtime body of their own.
        let new_owned_alias = matches!(item, Item::Type(_))
            && routing.is_some_and(|scope| scope.selection.has_new_executables());
        if matches!(item, Item::Enum(_) | Item::Struct(_)) || new_owned_alias {
            let mut declaration = Declaration {
                allow_feature_cfg: matches!(item, Item::Enum(_) | Item::Struct(_)),
                unsupported: false,
            };
            declaration.visit_item(item);
            if !declaration.unsupported {
                continue;
            }
        }
        entries.push(ResidualEntry {
            label: residual_item_label(item),
            tokens,
        });
    }
    Ok(ResidualScan { entries, mounted })
}

/// A ghost view may read fields from its receiver without introducing a hidden computation.
fn receiver_field(expr: &Expr) -> bool {
    matches!(expr, Expr::Field(field) if field.attrs.is_empty() &&
        matches!(field.base.as_ref(), Expr::Path(value) if value.attrs.is_empty() && value.qself.is_none() && value.path.is_ident("self")))
}

/// Permit a field view or a standard comparison over those fields in a verified pure specification.
#[expect(
    clippy::wildcard_enum_match_arm,
    clippy::pattern_type_mismatch,
    reason = "every other borrowed expression requires its own qualification"
)]
fn checked_spec_value(expr: &Expr) -> bool {
    match expr {
        Expr::Tuple(tuple) => {
            tuple.attrs.is_empty()
                && !tuple.elems.is_empty()
                && tuple.elems.iter().all(receiver_field)
        }
        Expr::Call(call) => {
            call.attrs.is_empty()
                && call.args.len() == 2
                && call.args.iter().all(receiver_field)
                && matches!(call.func.as_ref(), Expr::Path(name) if name.attrs.is_empty() && name.qself.is_none() &&
                 matches!(name.path.to_token_stream().to_string().as_str(), "vstd :: prelude :: SpecOrd :: spec_lt" | "vstd :: prelude :: SpecOrd :: spec_le"))
        }
        _ => receiver_field(expr),
    }
}

/// Only new inherent, pure specification bodies are eligible alongside a selected verified owner.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "inspect borrowed impl members and expressions"
)]
fn checked_spec_impl(item: &Item) -> bool {
    let Item::Impl(block) = item else {
        return false;
    };
    if block.trait_.is_some() {
        return false;
    }
    let mut header = block.clone();
    header.items.clear();
    if !covered_impl_header(&header) {
        return false;
    }
    block.items.iter().all(|member| {
        let verus_syn::ImplItem::Fn(method) = member else { return false; };
        let signature = &method.sig;
        let mut syntax = Declaration::default();
        syntax.visit_signature(signature);
        !syntax.unsupported
            && matches!(signature.mode, verus_syn::FnMode::Spec(_))
            && matches!(signature.publish, verus_syn::Publish::Closed(_) | verus_syn::Publish::Default)
            && method.attrs.iter().all(|attr| (attr.path().is_ident("doc") && declaration_attribute(attr))
                || matches!(&attr.meta, Meta::Path(qualified) if qualified.to_token_stream().to_string() == "verifier :: type_invariant"))
            && matches!(method.block.stmts.as_slice(), [verus_syn::Stmt::Expr(expr, None)] if checked_spec_value(expr))
    })
}

/// Collect named standard-library imports while retaining the full path of each binding.
#[expect(
    clippy::wildcard_enum_match_arm,
    clippy::pattern_type_mismatch,
    reason = "admit only named imports and groups in the borrowed syntax tree"
)]
#[expect(
    clippy::absolute_paths,
    reason = "keep the compiler and collection types with their owner"
)]
fn import_paths(
    tree: &verus_syn::UseTree,
    prefix: &str,
    paths: &mut alloc::collections::BTreeSet<String>,
) -> Option<()> {
    use verus_syn::UseTree;
    match tree {
        UseTree::Path(segment) => {
            let name = segment.ident.to_string();
            if prefix.is_empty() && !matches!(name.as_str(), "std" | "core" | "alloc") {
                return None;
            }
            import_paths(&segment.tree, &format!("{prefix}{name}::"), paths)
        }
        UseTree::Name(name) if !prefix.is_empty() && name.ident != "self" => {
            paths.insert(format!("{prefix}{}", name.ident));
            Some(())
        }
        UseTree::Group(group) if !prefix.is_empty() => {
            for member in &group.items {
                if matches!(member, UseTree::Name(name) if name.ident == "self") {
                    paths.insert(prefix.trim_end_matches("::").to_owned());
                } else {
                    import_paths(member, prefix, paths)?;
                }
            }
            Some(())
        }
        _ => None,
    }
}

/// Import additions can only affect the selected functions when nothing else can see those bindings.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow the import declaration without cloning its syntax tree"
)]
fn extends_private_imports(original: &File, revised: &File) -> bool {
    use alloc::collections::BTreeSet;
    let imports = |file: &File| {
        if file.shebang.is_some()
            || !file
                .attrs
                .iter()
                .all(|attr| attr.path().is_ident("doc") && declaration_attribute(attr))
        {
            return None;
        }
        let mut paths = BTreeSet::new();
        for item in &file.items {
            let Item::Use(import) = item else {
                return None;
            };
            if !matches!(import.vis, verus_syn::Visibility::Inherited) || !import.attrs.is_empty() {
                return None;
            }
            let mut names = BTreeSet::new();
            import_paths(&import.tree, "", &mut names)?;
            paths.extend(
                names
                    .into_iter()
                    .map(|name| (import.leading_colon.is_some(), name)),
            );
        }
        Some(paths)
    };
    imports(original)
        .zip(imports(revised))
        .is_some_and(|(before, after)| before.is_subset(&after))
}

/// A file-only caller cannot establish package-wide freshness for a new type in an existing module.
fn require_parent_names(before: Option<&str>, after: Option<&str>) -> Result<(), FoundationError> {
    if let (Some(left), Some(right)) = (before, after) {
        use crate::parser::parse_file;
        let names = introduced_nominal_syntax(parse_file(left)?, parse_file(right)?)?;
        if !names.is_empty() {
            return Err(FoundationError::NewNominalDeclarations { names });
        }
    }
    Ok(())
}

/// Classify Rust declarations left after the selector has accounted for every changed function.
///
/// # Errors
///
/// Returns [`FoundationError`] if either declaration projection cannot be parsed or the change lacks a qualified owner.
#[inline]
pub fn classify_rust(
    path: &Path,
    module_directory: &Path,
    before: Option<&str>,
    after: Option<&str>,
    selected: &[&Path],
    all_functions_selected: bool,
) -> Result<(), FoundationError> {
    classify_source(
        path,
        module_directory,
        before,
        after,
        selected,
        selected,
        all_functions_selected,
        false,
    )?;
    require_parent_names(before, after)
}

/// Classify a source whose selected executable owners and package will be verified by Verus.
///
/// # Errors
///
/// Returns [`FoundationError`] when syntax falls outside the verified declaration rules.
#[inline]
pub fn classify_verified_rust(
    path: &Path,
    module_directory: &Path,
    before: Option<&str>,
    after: Option<&str>,
    selected: &[&Path],
    all_functions_selected: bool,
) -> Result<(), FoundationError> {
    classify_source(
        path,
        module_directory,
        before,
        after,
        selected,
        selected,
        all_functions_selected,
        true,
    )?;
    require_parent_names(before, after)
}

/// Compare declarations under the verification mode promised by the owning project.
/// Returns whether the revised source added a covered external module mount.
#[expect(
    clippy::too_many_arguments,
    reason = "keep the single-file classification boundary explicit between selected owners and routed children"
)]
pub(crate) fn classify_source(
    path: &Path,
    module_directory: &Path,
    before: Option<&str>,
    after: Option<&str>,
    selected: &[&Path],
    routed: &[&Path],
    all_functions_selected: bool,
    verified: bool,
) -> Result<bool, FoundationError> {
    use crate::parser::parse_file;
    let old = parse_file(before.unwrap_or_default())?;
    let new = parse_file(after.unwrap_or_default())?;
    let attributes = |file: &File| {
        file.attrs
            .iter()
            .map(|attr| attr.to_token_stream().to_string())
            .collect::<Vec<_>>()
    };
    let file_selected = selected.contains(&path);
    if all_functions_selected
        && file_selected
        && attributes(&old) == attributes(&new)
        && extends_private_imports(&old, &new)
    {
        return Ok(false);
    }
    let selection = if !file_selected {
        FileSelection::Unselected
    } else if before.is_none() {
        FileSelection::New { verified }
    } else {
        FileSelection::Existing { verified }
    };
    let routing = Routing {
        directory: module_directory,
        routed,
        selection,
    };
    let mut previous = PreviousDeclarations::default();
    let original = residual(&old, &mut previous, None, false)?;
    previous.collect(old.items, false)?;
    let current = residual(&new, &mut previous, Some(&routing), false)?;
    if original
        .entries
        .iter()
        .map(|entry| &entry.tokens)
        .eq(current.entries.iter().map(|entry| &entry.tokens))
    {
        Ok(current.mounted)
    } else {
        let details = summarize_residual_diff(&original.entries, &current.entries);
        Err(FoundationError::UnsupportedDeclaration {
            details,
            path: path.to_path_buf(),
        })
    }
}

/// Parse a package manifest or the absence of one at project creation.
fn manifest(source: Option<&str>) -> Result<toml::Table, FoundationError> {
    Ok(source.unwrap_or_default().parse::<toml::Table>()?)
}

/// Leave Cargo target routing and build behavior visible when ordinary package metadata changes.
fn manifest_residual(mut manifest: toml::Table) -> toml::Table {
    for key in ["dependencies", "dev-dependencies", "lints"] {
        manifest.remove(key);
    }
    if let Some(package) = manifest
        .get_mut("package")
        .and_then(toml::Value::as_table_mut)
    {
        for key in [
            "name",
            "version",
            "edition",
            "rust-version",
            "description",
            "authors",
            "license",
            "publish",
            "categories",
            "keywords",
            "readme",
            "repository",
            "homepage",
            "documentation",
        ] {
            package.remove(key);
        }
        if let Some(metadata) = package
            .get_mut("metadata")
            .and_then(toml::Value::as_table_mut)
        {
            if let Some(verus) = metadata
                .get_mut("verus")
                .and_then(toml::Value::as_table_mut)
            {
                if verus.get("verify").and_then(toml::Value::as_bool) == Some(true) {
                    verus.remove("verify");
                }
                if verus.is_empty() {
                    metadata.remove("verus");
                }
            }
            if metadata.is_empty() {
                package.remove("metadata");
            }
        }
        if package.is_empty() {
            manifest.remove("package");
        }
    }
    if let Some(workspace) = manifest
        .get_mut("workspace")
        .and_then(toml::Value::as_table_mut)
    {
        workspace.remove("lints");
        if workspace.is_empty() {
            manifest.remove("workspace");
        }
    }
    manifest
}

/// Admit additive features on an existing dependency without changing its other settings.
fn adds_dependency_features(prior: &toml::Value, current: &toml::Value) -> bool {
    let (Some(prior_table), Some(current_table)) = (prior.as_table(), current.as_table()) else {
        return false;
    };
    let Some(features) = current_table
        .get("features")
        .and_then(toml::Value::as_array)
    else {
        return false;
    };
    let retains_features = prior_table
        .get("features")
        .map_or(!features.is_empty(), |value| {
            value.as_array().is_some_and(|old| {
                features.len() > old.len() && old.iter().all(|feature| features.contains(feature))
            })
        });
    retains_features
        && features.iter().enumerate().all(|(index, feature)| {
            feature.as_str().is_some_and(|name| !name.is_empty())
                && !features
                    .iter()
                    .take(index)
                    .any(|earlier| earlier == feature)
        })
        && prior_table
            .iter()
            .all(|(key, value)| key == "features" || current_table.get(key) == Some(value))
        && current_table
            .keys()
            .all(|key| key == "features" || prior_table.contains_key(key))
}

/// Preserve compiler, lint and dependency settings while allowing owned feature additions.
fn preserves_manifest(old: &toml::Table, new: &toml::Table, selected: &[&Path]) -> bool {
    let lookup = |manifest: &toml::Table, section: &str, key: &str| {
        manifest
            .get(section)
            .and_then(|value| value.get(key))
            .cloned()
    };
    let identity = ["name", "edition", "rust-version"]
        .iter()
        .all(|key| lookup(old, "package", key) == lookup(new, "package", key));
    let lints = old.get("lints") == new.get("lints")
        && lookup(old, "workspace", "lints") == lookup(new, "workspace", "lints");
    let dependencies = ["dependencies", "dev-dependencies"].iter().all(|section| {
        old.get(*section)
            .and_then(toml::Value::as_table)
            .is_none_or(|prior| {
                prior.iter().all(|(key, value)| {
                    new.get(*section)
                        .and_then(|table| table.get(key))
                        .is_some_and(|current| {
                            value == current
                                || (*section == "dependencies"
                                    && !selected.is_empty()
                                    && adds_dependency_features(value, current))
                        })
                        || (*section == "dev-dependencies"
                            && new.get(*section).and_then(|table| table.get(key)).is_none()
                            && new.get("dependencies").and_then(|table| table.get(key))
                                == Some(value))
                })
            })
    });
    identity && lints && dependencies
}

/// Verify explicit executable targets against the files independently selected for mutation.
///
/// # Errors
///
/// Returns a diagnostic for an invalid manifest, disabled verification or unqualified build-target change.
#[inline]
pub fn classify_manifest(
    before: Option<&str>,
    after: Option<&str>,
    selected: &[&Path],
) -> Result<(), FoundationError> {
    if after.is_none() {
        return Err(FoundationError::ManifestRemoved);
    }
    let old = manifest(before)?;
    let mut new = manifest(after)?;
    if before.is_some() && old.contains_key("workspace") != new.contains_key("workspace") {
        return Err(FoundationError::ManifestMovesPackageBoundary);
    }
    if before.is_some() && !preserves_manifest(&old, &new, selected) {
        return Err(FoundationError::ManifestSettingsChanged);
    }
    let verifies = |table: &toml::Table| {
        table
            .get("package")
            .and_then(|package| package.get("metadata"))
            .and_then(|metadata| metadata.get("verus"))
            .and_then(|verus| verus.get("verify"))
            .and_then(toml::Value::as_bool)
            == Some(true)
    };
    if verifies(&old) && !verifies(&new) {
        return Err(FoundationError::ManifestDisabledVerus);
    }
    if let Some(binaries) = new.get_mut("bin").and_then(toml::Value::as_array_mut) {
        let prior = old.get("bin").and_then(toml::Value::as_array);
        binaries.retain(|bin| {
            if prior.is_some_and(|existing| existing.contains(bin)) {
                return true;
            }
            // A new explicit binary may bind only its name to its independently checked source.
            let Some(target) = bin.as_table() else {
                return true;
            };
            let simple = target.len() == 2 && target.get("name").is_some_and(toml::Value::is_str);
            let selected_path = target
                .get("path")
                .and_then(toml::Value::as_str)
                .is_some_and(|source| selected.contains(&Path::new(source)));
            !(simple && selected_path)
        });
        if binaries.is_empty() && prior.is_none() {
            new.remove("bin");
        }
    }
    if manifest_residual(old) == manifest_residual(new) {
        Ok(())
    } else {
        Err(FoundationError::ManifestUnsupportedTargetOrBuild)
    }
}

/// Clippy can add disallowed paths; losing an existing rule would weaken the original gate.
fn retains_clippy_rules(before: Option<&str>, after: &str) -> bool {
    use alloc::collections::BTreeSet;
    let parse = |source: &str| source.parse::<toml::Table>().ok();
    let Some(previous) = parse(before.unwrap_or_default()) else {
        return false;
    };
    let Some(current) = parse(after) else {
        return false;
    };
    let names = ["disallowed-methods", "disallowed-types"];
    if previous
        .keys()
        .chain(current.keys())
        .any(|key| !names.contains(&key.as_str()))
    {
        return false;
    }
    names.iter().all(|key| {
        let entries = |table: &toml::Table| -> Option<BTreeSet<String>> {
            let Some(set) = table.get(*key) else {
                return Some(BTreeSet::new());
            };
            set.as_array()?
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .or_else(|| value.get("path")?.as_str())
                        .map(str::to_owned)
                })
                .collect()
        };
        entries(&previous)
            .zip(entries(&current))
            .is_some_and(|(prior, active)| prior.is_subset(&active))
    })
}

/// Classify an individual changed path. Unrecognized executable syntax remains in both projections.
///
/// # Errors
///
/// Returns a diagnostic for unsupported project files or changes that require an executable owner.
#[inline]
pub fn classify(
    path: &Path,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<(), FoundationError> {
    let accepted = match path.to_str() {
        Some("Cargo.toml") => return classify_manifest(before, after, &[]),
        Some("clippy.toml") => after.is_some_and(|source| retains_clippy_rules(before, source)),
        Some("Cargo.lock" | "rust-toolchain.toml" | "README.md" | "SKILL.md") => after.is_some(),
        Some(".gitignore") => {
            after.is_some()
                && before.iter().chain(after.iter()).all(|source| {
                    source
                        .lines()
                        .all(|line| matches!(line.trim(), "" | "target/" | "/target/"))
                })
        }
        Some(_) if path.extension().is_some_and(|ext| ext == "rs") => {
            return classify_rust(path, path, before, after, &[], false);
        }
        _ => false,
    };
    if accepted {
        Ok(())
    } else {
        Err(FoundationError::UnqualifiedChange {
            path: path.to_path_buf(),
        })
    }
}

/// Capture Cargo diagnostics alongside the exact failed invocation.
#[expect(
    clippy::absolute_paths,
    reason = "keep subprocess types scoped to the command port"
)]
fn cargo(
    root: &Path,
    args: &[&str],
    target: Option<&Path>,
    run: &mut impl FnMut(&mut std::process::Command) -> Result<std::process::Output, FoundationError>,
) -> Result<Vec<u8>, FoundationError> {
    use std::process::Command;

    let mut command = Command::new("cargo");
    command.current_dir(root).args(args);
    if let Some(path) = target {
        command
            .env("CARGO_TARGET_DIR", path)
            .env("CARGO_BUILD_BUILD_DIR", path);
    }
    let output = run(&mut command)?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(FoundationError::CargoCommandFailed {
            args: args.join(" "),
            status: output.status.to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        })
    }
}

/// Read the verification switch for this workspace member without silently dropping malformed metadata.
pub(crate) fn verifier_enabled(package: &serde_json::Value) -> Result<bool, FoundationError> {
    let name = package
        .get("name")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("<unnamed>");
    let invalid = || FoundationError::InvalidVerusMetadata {
        name: name.to_owned(),
    };
    let Some(raw_metadata) = package.get("metadata").filter(|value| !value.is_null()) else {
        return Ok(false);
    };
    let Some(table) = raw_metadata.as_object() else {
        return Err(invalid());
    };
    let Some(metadata) = table.get("verus") else {
        return Ok(false);
    };
    if let Some(value) = metadata.get("verify") {
        return value.as_bool().ok_or_else(invalid);
    }
    let compiler_marker = metadata.as_object().is_some_and(|fields| {
        !fields.is_empty()
            && fields.iter().all(|(key, value)| {
                matches!(
                    key.as_str(),
                    "is-builtin" | "is-builtin-macros" | "fmt-as-rust"
                ) && value.is_boolean()
            })
    });
    if compiler_marker {
        Ok(false)
    } else {
        Err(invalid())
    }
}

/// External lint overrides can suppress Cargo's requested diagnostics.
fn overrides_compiler_lints(name: &str, flags: &str) -> bool {
    let rust_flags = name == "RUSTFLAGS"
        || name == "CARGO_ENCODED_RUSTFLAGS"
        || name == "CARGO_BUILD_RUSTFLAGS"
        || (name.starts_with("CARGO_TARGET_") && name.ends_with("_RUSTFLAGS"));
    rust_flags
        && flags
            .split(|ch: char| ch.is_ascii_whitespace() || ch == '\u{1f}')
            .any(|arg| {
                matches!(arg, "--cap-lints" | "--allow" | "--warn" | "--force-warn")
                    || [
                        "--cap-lints=",
                        "--allow=",
                        "--warn=",
                        "--force-warn=",
                        "-A",
                        "-W",
                        "@",
                    ]
                    .iter()
                    .any(|prefix| arg.starts_with(prefix))
            })
}

/// Cargo accepts documentation flags from the generic, encoded, build and target settings.
fn doc_setting(name: &str) -> bool {
    matches!(
        name,
        "CARGO_ENCODED_RUSTDOCFLAGS" | "RUSTDOCFLAGS" | "CARGO_BUILD_RUSTDOCFLAGS"
    ) || name
        .strip_prefix("CARGO_TARGET_")
        .and_then(|rest| rest.strip_suffix("_RUSTDOCFLAGS"))
        .is_some_and(|triple| !triple.is_empty())
}

/// Recheck external Rustdoc lint overrides at the project's own levels, keeping the other arguments.
fn project_doc_flags(name: &str, flags: &str) -> Result<Option<String>, FoundationError> {
    let encoded = name == "CARGO_ENCODED_RUSTDOCFLAGS";
    let separator = if encoded { "\u{1f}" } else { " " };
    let mut arguments = flags
        .split(|ch: char| {
            if encoded {
                ch == '\u{1f}'
            } else {
                ch.is_ascii_whitespace()
            }
        })
        .filter(|arg| encoded || !arg.is_empty())
        .peekable();
    if arguments.clone().any(|arg| arg.starts_with('@')) {
        return Err(FoundationError::RustdocResponseFiles {
            variable: name.to_owned(),
        });
    }
    let mut revised = false;
    let mut preserved = Vec::new();
    while let Some(argument) = arguments.next() {
        let lint = |arg: &str| {
            matches!(
                arg,
                "-A" | "-W" | "--allow" | "--warn" | "--force-warn" | "--cap-lints"
            ) || arg.starts_with("-A")
                || arg.starts_with("-W")
                || ["--allow=", "--warn=", "--force-warn=", "--cap-lints="]
                    .iter()
                    .any(|prefix| arg.starts_with(prefix))
        };
        if lint(argument) {
            if matches!(
                argument,
                "-A" | "-W" | "--allow" | "--warn" | "--force-warn" | "--cap-lints"
            ) {
                arguments
                    .next()
                    .ok_or_else(|| FoundationError::RustdocMissingLintOperand {
                        variable: name.to_owned(),
                    })?;
            }
            revised = true;
            continue;
        }
        if argument
            .strip_prefix("-v")
            .is_some_and(|rest| rest.trim_start_matches('v').starts_with(['A', 'W']))
        {
            return Err(FoundationError::RustdocGroupedSwitches {
                variable: name.to_owned(),
            });
        }
        preserved.push(argument);
        if argument.starts_with('-')
            && !argument.contains('=')
            && arguments.peek().is_some_and(|next| lint(next))
        {
            match argument {
                // These Rustdoc options accept a separate value, including filenames beginning with a dash.
                "--html-in-header"
                | "--html-before-content"
                | "--html-after-content"
                | "--markdown-before-content"
                | "--markdown-after-content"
                | "--markdown-css"
                | "--crate-version"
                | "--resource-suffix"
                | "--extend-css"
                | "-e"
                | "--theme"
                | "--check-theme"
                | "--test-args"
                | "--test-runtool-arg"
                | "--doctest-build-arg" => preserved.extend(arguments.next()),
                // These forms unambiguously leave the following token as another option.
                "--document-private-items"
                | "--document-hidden-items"
                | "--html-no-source"
                | "--check"
                | "--verbose"
                | "-v" => {}
                arg if arg.len() > 2 && !arg.starts_with("--") => {}
                _ => {
                    return Err(FoundationError::RustdocAmbiguousOption {
                        argument: argument.to_owned(),
                        variable: name.to_owned(),
                    });
                }
            }
        }
    }
    Ok(revised.then(|| preserved.join(separator)))
}

/// Validate external settings before starting Cargo and keep the flags for both project checks.
fn reviewed_doc_flags() -> Result<Vec<(String, Option<String>)>, FoundationError> {
    use std::env;

    let mut flags = Vec::new();
    for (key, setting) in env::vars_os() {
        if let Some(name) = key.to_str().filter(|name| doc_setting(name)) {
            let value = setting
                .to_str()
                .ok_or_else(|| FoundationError::RustdocNonUtf8Setting {
                    variable: name.to_owned(),
                })?;
            flags.push((name.to_owned(), project_doc_flags(name, value)?));
        }
    }
    Ok(flags)
}

/// Exercise the active flags with lint overrides removed and Cargo's repository configuration.
#[expect(
    clippy::absolute_paths,
    reason = "keep the command port local to the baseline"
)]
fn recheck_docs(
    root: &Path,
    target: &Path,
    args: &[&str],
    external: &[(String, Option<String>)],
    run: &mut impl FnMut(&mut std::process::Command) -> Result<std::process::Output, FoundationError>,
    checks: &mut Vec<String>,
) -> Result<(), FoundationError> {
    if external.is_empty() {
        return Ok(());
    }
    // Cargo uses encoded flags before plain flags, and either shadows repository flags.
    let override_flags = ["CARGO_ENCODED_RUSTDOCFLAGS", "RUSTDOCFLAGS"]
        .iter()
        .find_map(|name| external.iter().find(|entry| entry.0 == *name));
    let active = override_flags.map_or(external, core::slice::from_ref);
    if active.iter().any(|entry| entry.1.is_some()) {
        cargo(root, args, Some(target), &mut |command| {
            for entry in active {
                if let Some(flags) = entry.1.as_deref() {
                    // An empty target value falls through to build flags. The maximum lint cap
                    // keeps the target override active without lowering any project lint level.
                    let retained = if flags.is_empty() && entry.0.starts_with("CARGO_TARGET_") {
                        "--cap-lints=forbid"
                    } else {
                        flags
                    };
                    command.env(&entry.0, retained);
                }
            }
            run(command)
        })?;
        checks.push(format!(
            "cargo {} (external lint overrides removed)",
            args.join(" ")
        ));
    }
    cargo(root, args, Some(target), &mut |command| {
        for entry in external {
            command.env_remove(&entry.0);
        }
        run(command)
    })?;
    checks.push(format!("cargo {} (project lint levels)", args.join(" ")));
    Ok(())
}

/// Run positive checks on the actual checkout, including verification for opted-in workspace packages.
///
/// # Errors
///
/// Returns [`FoundationError`] naming the failing tool invocation and its diagnostics when project qualification cannot complete.
#[inline]
pub fn verify(root: &Path) -> Result<Vec<String>, FoundationError> {
    verify_with(root, None, |command| {
        command.output().map_err(FoundationError::runner)
    })
}

/// Qualify the working source using the admitted Cargo metadata when available.
///
/// # Errors
/// Returns [`FoundationError`] for runner interruptions, configuration overrides, or failing Cargo diagnostics.
#[inline]
#[expect(
    clippy::absolute_paths,
    reason = "keep subprocess types scoped to the command port"
)]
pub fn verify_with<Run>(
    root: &Path,
    admitted: Option<&serde_json::Value>,
    mut run: Run,
) -> Result<Vec<String>, FoundationError>
where
    Run: FnMut(&mut std::process::Command) -> Result<std::process::Output, FoundationError>,
{
    use crate::artifacts::{cargo_target, validate_cached_targets};
    use std::env;

    if let Some((key, _)) = env::vars_os().find(|entry| {
        overrides_compiler_lints(&entry.0.to_string_lossy(), &entry.1.to_string_lossy())
    }) {
        return Err(FoundationError::CompilerLintOverride {
            variable: key.to_string_lossy().into_owned(),
        });
    }
    let doc_flags = reviewed_doc_flags()?;
    let metadata_args = ["metadata", "--locked", "--no-deps", "--format-version", "1"];
    let mut checks = Vec::new();
    let queried;
    let project = if let Some(project) = admitted {
        project
    } else {
        let bytes = cargo(root, &metadata_args, None, &mut run)?;
        queried = serde_json::from_slice(&bytes).map_err(|source| {
            FoundationError::InvalidCargoMetadata {
                root: root.to_path_buf(),
                source,
            }
        })?;
        checks.push(format!("cargo {}", metadata_args.join(" ")));
        &queried
    };
    let configured = project
        .get("target_directory")
        .and_then(serde_json::Value::as_str)
        .ok_or(FoundationError::MetadataMissingField {
            field: "target directory",
        })?;
    let target_dirs = cargo_target(root, Path::new(configured))?;
    let target = target_dirs.effective();
    let packages = if project.get("workspace_members").is_some() {
        workspace_member_packages(project)?
    } else {
        project
            .get("packages")
            .and_then(serde_json::Value::as_array)
            .ok_or(FoundationError::MetadataMissingField { field: "packages" })?
            .iter()
            .collect()
    };
    if packages.is_empty() {
        return Err(FoundationError::MetadataNoPackages);
    }
    for args in [
        &["fmt", "--all", "--check"][..],
        &["build", "--workspace", "--locked"],
        &[
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--message-format=json-render-diagnostics",
            "--",
            "-D",
            "warnings",
        ],
        &["doc", "--locked", "--workspace", "--no-deps"],
    ] {
        let output = cargo(root, args, Some(target), &mut run)?;
        if args.first() == Some(&"clippy") {
            let records = serde_json::Deserializer::from_slice(&output)
                .into_iter::<serde_json::Value>()
                .collect::<Result<Vec<_>, _>>()
                .map_err(FoundationError::ClippyArtifactInvalid)?;
            validate_cached_targets(root, &records)?;
        }
        checks.push(format!("cargo {}", args.join(" ")));
        if args.first() == Some(&"doc") {
            recheck_docs(root, target, args, &doc_flags, &mut run, &mut checks)?;
        }
    }
    for package in packages {
        if !verifier_enabled(package)? {
            continue;
        }
        let name = package
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or(FoundationError::MetadataMissingField {
                field: "package name",
            })?;
        cargo(
            root,
            &["verus", "build", "--locked", "--all-features", "-p", name],
            Some(target),
            &mut run,
        )?;
        checks.push(format!(
            "cargo verus build --locked --all-features -p {name}"
        ));
    }
    Ok(checks)
}

#[cfg(test)]
mod test_support {
    #![expect(
        clippy::expect_used,
        reason = "test fixtures assert expected Ok and Err outcomes directly"
    )]
    use proptest::test_runner::{Config, FileFailurePersistence};
    use std::{fs, io, path::Path};

    /// Check the exact Rustdoc flags and phases sent through the Cargo command port.
    pub(super) fn rustdoc_precedence(remaining: &str) {
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::{ExitStatus, Output};

        let encoded = "CARGO_ENCODED_RUSTDOCFLAGS";
        let plain = "RUSTDOCFLAGS";
        let target = "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTDOCFLAGS";
        let build = "CARGO_BUILD_RUSTDOCFLAGS";
        let root = Path::new(".");
        let mut checks = Vec::new();
        let mut commands = Vec::new();
        let plain_flags = remaining.replace('\u{1f}', " ");
        let target_flags = if plain_flags.is_empty() {
            "--cap-lints=forbid"
        } else {
            &plain_flags
        };
        let edited = |flag: &str, value: &str| (flag.to_owned(), Some(value.to_owned()));
        let removed = |flag: &str| (flag.to_owned(), None);
        for (external, expected) in [
            (vec![], vec![]),
            (
                vec![edited(target, &plain_flags)],
                vec![vec![edited(target, target_flags)], vec![removed(target)]],
            ),
            (
                vec![edited(build, "")],
                vec![vec![edited(build, "")], vec![removed(build)]],
            ),
            (
                vec![removed(encoded), edited(plain, &plain_flags)],
                vec![vec![removed(encoded), removed(plain)]],
            ),
            (
                vec![edited(plain, &plain_flags), edited(encoded, remaining)],
                vec![
                    vec![edited(encoded, remaining)],
                    vec![removed(encoded), removed(plain)],
                ],
            ),
            (vec![removed(plain)], vec![vec![removed(plain)]]),
            (
                vec![edited(plain, &plain_flags), edited(build, "--cfg build")],
                vec![
                    vec![edited(plain, &plain_flags)],
                    vec![removed(build), removed(plain)],
                ],
            ),
            (
                vec![edited(target, ""), removed(build)],
                vec![
                    vec![edited(target, "--cap-lints=forbid")],
                    vec![removed(build), removed(target)],
                ],
            ),
        ] {
            checks.clear();
            commands.clear();
            super::recheck_docs(
                root,
                root,
                &["doc"],
                &external,
                &mut |command| {
                    commands.push(
                        command
                            .get_envs()
                            .filter(|&(name, _)| super::doc_setting(&name.to_string_lossy()))
                            .map(|(name, value)| {
                                (
                                    name.to_string_lossy().into_owned(),
                                    value.map(|flags| flags.to_string_lossy().into_owned()),
                                )
                            })
                            .collect::<Vec<_>>(),
                    );
                    Ok(Output {
                        status: ExitStatus::from_raw(0),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                },
                &mut checks,
            )
            .expect("recheck_docs succeeds for configured external flags");
            assert_eq!(commands, expected, "{external:?}");
            let expected_checks = if expected.is_empty() {
                &[][..]
            } else if expected.len() == 1 {
                &["cargo doc (project lint levels)"][..]
            } else {
                &[
                    "cargo doc (external lint overrides removed)",
                    "cargo doc (project lint levels)",
                ][..]
            };
            assert_eq!(checks, expected_checks, "{external:?}");
        }
    }

    /// Supply captured child paths to the independent declaration checks.
    fn fixture_rust(
        path: &Path,
        directory: &Path,
        old: Option<&str>,
        new: Option<&str>,
        files: &[&Path],
        all: bool,
    ) -> Result<(), super::FoundationError> {
        super::classify_rust(path, directory, old, new, files, all)
    }

    /// Run the selected child-path fixture under the Verus-aware boundary.
    fn fixture_verified(
        path: &Path,
        directory: &Path,
        old: Option<&str>,
        new: Option<&str>,
        files: &[&Path],
        all: bool,
    ) -> Result<(), super::FoundationError> {
        super::classify_verified_rust(path, directory, old, new, files, all)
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

    /// Exercise the workspace file rules across file existence, extensions and ignore patterns.
    pub(super) fn file_rules(word: &str) {
        let classify =
            |path: &str, before, after| super::classify(Path::new(path), before, after).is_ok();
        for path in ["README.md", "Cargo.lock", "rust-toolchain.toml"] {
            assert!(classify(path, None, Some(word)));
            assert!(!classify(path, Some(word), None));
        }
        let ban = format!("disallowed-methods=['{word}']");
        assert!(classify("clippy.toml", None, Some(&ban)));
        let extended =
            format!("disallowed-methods=[{{path='{word}',reason='explain'}}, 'another']");
        assert!(classify("clippy.toml", Some(&ban), Some(&extended)));
        assert!(!classify(
            "clippy.toml",
            Some(&ban),
            Some("disallowed-methods=[]")
        ));
        assert!(!classify("clippy.toml", Some(&ban), None));
        for invalid in [
            "disallowed-types=false",
            "threshold=3",
            "disallowed-methods=[{reason='no path'}]",
            "[broken",
        ] {
            assert!(!classify("clippy.toml", None, Some(invalid)));
        }
        assert!(classify(".gitignore", Some("target/"), Some("/target/")));
        assert!(!classify(".gitignore", Some("src/"), Some("target/")));
        assert!(!classify(".gitignore", None, Some(word)));
        assert!(!classify(".gitignore", Some("target/"), None));
        assert!(classify("Cargo.toml", None, Some("[workspace]")));
        assert!(!classify("Cargo.toml", None, Some("[[not_terminated")));
        assert!(classify("src/lib.rs", None, Some("struct Empty;")));
        assert!(!classify("src/lib.rs", None, Some("fn f() {}")));
        assert!(!classify("src/file.RS", None, Some("struct Empty;")));
        assert!(!classify(word, None, Some("")));
    }

    /// A retained configuration flag exposes a link error only after removing the caller's lint suppression.
    pub(super) fn hidden_doc_link(name: &str) {
        use std::{env, process::Command, thread};
        if let Some(path) = env::var_os("RTI_TEST_HIDDEN_DOC_LINK") {
            let error = super::verify(Path::new(&path))
                .expect_err("project lint must reject the active conditional link");
            assert!(matches!(
                error,
                super::FoundationError::CargoCommandFailed {
                    args,
                    status,
                    stderr,
                    stdout,
                } if args.contains("doc")
                    && !status.is_empty()
                    && format!("{stdout}\n{stderr}").contains("unresolved link")
                    && format!("{stdout}\n{stderr}").contains("MissingContractTarget")
            ));
            return;
        }
        let temp = tempfile::tempdir().expect("scratch package");
        let root = temp.path();
        fs::create_dir_all(root.join("src")).expect("src");
        fs::write(root.join("Cargo.toml"),format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n[lints.rust]\nunexpected_cfgs={{level='warn',check-cfg=['cfg(expose_broken_link)']}}\n[lints.rustdoc]\nbroken_intra_doc_links='deny'\n")).expect("manifest");
        fs::write(
            root.join("src/lib.rs"),
            "#[cfg(expose_broken_link)]\n/// [MissingContractTarget]\npub struct Visible;\n",
        )
        .expect("library");
        assert!(
            Command::new("cargo")
                .args(["generate-lockfile", "--offline"])
                .current_dir(root)
                .status()
                .expect("Cargo")
                .success()
        );
        let current = thread::current();
        let check = current.name().expect("named test");
        let outcome = Command::new(env::current_exe().expect("current test binary"))
            .args(["--exact", check, "--nocapture"])
            .env("RTI_TEST_HIDDEN_DOC_LINK", root)
            .env(
                "RUSTDOCFLAGS",
                "--cfg expose_broken_link -A rustdoc::broken_intra_doc_links",
            )
            .env_remove("CARGO_ENCODED_RUSTDOCFLAGS")
            .output()
            .expect("observed public verification");
        assert!(
            outcome.status.success(),
            "{}{}",
            String::from_utf8_lossy(&outcome.stdout),
            String::from_utf8_lossy(&outcome.stderr)
        );
    }

    /// Run the real baseline on a tiny plain crate, counting every applicable positive check.
    pub(super) fn verify_plain_package(name: &str) {
        let dir = tempfile::tempdir().expect("temporary Cargo project");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("source directory");
        fs::write(
            root.join("Cargo.toml"),
            format!("[package]\nname='{name}'\nversion='0.1.0'\nedition='2024'\n[workspace]\n"),
        )
        .expect("manifest");
        fs::write(
            root.join("Cargo.lock"),
            format!("version = 4\n[[package]]\nname = '{name}'\nversion = '0.1.0'\n"),
        )
        .expect("lockfile");
        fs::write(root.join("src/lib.rs"), "//! Fresh project.\n").expect("source");
        let checks = super::verify(root).expect("plain package passes its checks");
        assert_eq!(
            checks,
            [
                "cargo metadata --locked --no-deps --format-version 1",
                "cargo fmt --all --check",
                "cargo build --workspace --locked",
                "cargo clippy --locked --workspace --all-targets --all-features --message-format=json-render-diagnostics -- -D warnings",
                "cargo doc --locked --workspace --no-deps"
            ]
        );
    }

    /// An injected interruption stops at every boundary, including the optional Verus build.
    pub(super) fn scoped_commands(name: &str) {
        use core::iter::once;
        use std::fs::write;
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::{ExitStatus, Output};
        let directory = tempfile::tempdir().expect("temporary checkout");
        let root = directory.path().canonicalize().expect("canonical checkout");
        write(root.join("Cargo.toml"), "[workspace]\n").expect("physical fixture manifest");
        let project = serde_json::json!({
            "target_directory": root.join("target"), "workspace_root": root,
            "workspace_members": ["plain", name],
            "packages": [
                {"id":"plain","name":"plain","metadata":{}},
                {"id":name,"name":name,"metadata":{"verus":{"verify":true}}},
                {"id":"dep","name":"external_dep","metadata":{"verus":{"verify":true}}}
            ]
        });
        let phases = [
            String::from("cargo metadata --locked --no-deps --format-version 1"),
            String::from("cargo fmt --all --check"),
            String::from("cargo build --workspace --locked"),
            String::from(
                "cargo clippy --locked --workspace --all-targets --all-features --message-format=json-render-diagnostics -- -D warnings",
            ),
            String::from("cargo doc --locked --workspace --no-deps"),
            format!("cargo verus build --locked --all-features -p {name}"),
        ];
        for (admitted, expected) in [(None, phases.as_slice()), (Some(&project), &phases[1..])] {
            for stop in 0..=expected.len() {
                let mut invoked = Vec::new();
                let result = super::verify_with(&root, admitted, |command| {
                    assert_eq!(command.get_current_dir(), Some(root.as_path()));
                    let invocation = once(command.get_program())
                        .chain(command.get_args())
                        .map(|arg| arg.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(" ");
                    let index = invoked.len();
                    let effective = root.join("target");
                    let target = (command
                        .get_args()
                        .next()
                        .is_some_and(|phase| phase != "metadata"))
                    .then_some(effective.as_os_str());
                    for key in ["CARGO_TARGET_DIR", "CARGO_BUILD_BUILD_DIR"] {
                        let configured = command
                            .get_envs()
                            .find(|&(variable, _)| variable == key)
                            .and_then(|(_, value)| value);
                        assert_eq!(configured, target);
                    }
                    assert_eq!(expected.get(index), Some(&invocation));
                    invoked.push(invocation);
                    if index == stop {
                        return Err(super::FoundationError::runner(io::Error::other(
                            "superseded: source saved during Cargo",
                        )));
                    }
                    let clippy = command.get_args().next() == Some("clippy".as_ref());
                    let artifact = serde_json::json!({"reason":"compiler-artifact","manifest_path":root.join("Cargo.toml"),"fresh":false});
                    let finished = serde_json::json!({"reason":"build-finished","success":true});
                    let stdout = if clippy {
                        format!("{artifact}\n{finished}\n").into_bytes()
                    } else {
                        project.to_string().into_bytes()
                    };
                    Ok(Output {
                        status: ExitStatus::from_raw(0),
                        stdout,
                        stderr: Vec::new(),
                    })
                });
                if stop == expected.len() {
                    assert_eq!(result.expect("all phases passed"), expected);
                } else {
                    assert!(matches!(
                        result.expect_err("run interrupted"),
                        super::FoundationError::CargoRunner(error)
                            if error.to_string() == "superseded: source saved during Cargo"
                    ));
                    assert_eq!(Some(invoked.as_slice()), expected.get(..=stop));
                }
            }
        }
        clippy_provenance_errors(&root, &project);
    }

    /// Reject malformed, empty, or filename-omitting Cargo Clippy JSON artifact streams.
    fn clippy_provenance_errors(root: &Path, project: &serde_json::Value) {
        use crate::artifacts::ArtifactsError;
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::{ExitStatus, Output};

        let check_records = |records: String| {
            super::verify_with(root, Some(project), |command| {
                assert_ne!(
                    command.get_args().next().and_then(|arg| arg.to_str()),
                    Some("metadata")
                );
                let clippy = command
                    .get_args()
                    .next()
                    .is_some_and(|action| action == "clippy");
                Ok(Output {
                    status: ExitStatus::from_raw(0),
                    stdout: if clippy {
                        records.as_bytes().to_vec()
                    } else {
                        project.to_string().into_bytes()
                    },
                    stderr: Vec::new(),
                })
            })
            .expect_err("Clippy output failed provenance")
        };
        assert!(matches!(
            check_records(String::from("invalid")),
            super::FoundationError::ClippyArtifactInvalid(_)
        ));
        assert!(matches!(
            check_records(serde_json::json!({"reason":"build-finished"}).to_string()),
            super::FoundationError::Artifacts(ArtifactsError::NoCompiledLocalTarget)
        ));
        assert!(matches!(
            check_records(
                serde_json::json!({
                    "reason":"compiler-artifact",
                    "manifest_path":root.join("Cargo.toml"),
                    "fresh":true
                })
                .to_string()
            ),
            super::FoundationError::Artifacts(ArtifactsError::CachedFilenamesMissing)
        ));
    }

    /// Check actual Rustdoc subprocess requests through the foreground public port under a private environment.
    pub(super) fn doc_requests(test: &str) {
        use std::env;
        use std::fs::write;
        use std::os::unix::process::ExitStatusExt as _;
        use std::process::{Command, ExitStatus, Output};

        #[derive(Clone, Copy)]
        enum Expected {
            Reject,
            Revised(&'static str),
            Unchanged,
        }

        const CASE: &str = "RTI_TEST_RUSTDOC_CASE";
        const CASES: &[(&str, Expected)] = &[
            ("-Awarnings", Expected::Revised("")),
            ("   ", Expected::Unchanged),
            ("--cfg rti_doc", Expected::Unchanged),
            ("@missing", Expected::Reject),
            (
                "--cfg rti_doc -Wrustdoc::all",
                Expected::Revised("--cfg rti_doc"),
            ),
        ];
        let Some(index) = env::var_os(CASE) else {
            for (index, &(original, _)) in CASES.iter().enumerate() {
                let output = Command::new(env::current_exe().expect("test executable"))
                    .args(["--exact", test, "--test-threads=1"])
                    .env("RUSTDOCFLAGS", original)
                    .env(CASE, index.to_string())
                    .output()
                    .expect("child test");
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && stdout.contains("1 passed"),
                    "{stdout}"
                );
            }
            return;
        };
        let directory = tempfile::tempdir().expect("temporary checkout");
        let root = directory.path().canonicalize().expect("canonical path");
        write(root.join("Cargo.toml"), "[workspace]\n").expect("physical fixture manifest");
        let project = serde_json::json!({"target_directory":root.join("target"),"packages":[{"name":"p","metadata":{}}]});
        let case_index = index.to_str().expect("UTF-8 case index");
        let &(original, expected) = CASES
            .get(case_index.parse::<usize>().expect("numeric case index"))
            .expect("known Rustdoc case");
        assert_eq!(env::var("RUSTDOCFLAGS").as_deref(), Ok(original));
        if matches!(expected, Expected::Reject) {
            let result = super::verify_with(&root, Some(&project), |_| {
                Err(super::FoundationError::runner(io::Error::other(
                    "unexpected Cargo invocation",
                )))
            });
            assert!(matches!(
                result,
                Err(super::FoundationError::RustdocResponseFiles { variable })
                    if variable == "RUSTDOCFLAGS"
            ));
            return;
        }
        let mut observed = Vec::new();
        let result = super::verify_with(&root, Some(&project), |command| {
            let phase = command.get_args().next().and_then(|arg| arg.to_str());
            let stdout = if phase == Some("clippy") {
                let artifact = serde_json::json!({"reason":"compiler-artifact","manifest_path":root.join("Cargo.toml"),"fresh":false});
                let finished = serde_json::json!({"reason":"build-finished","success":true});
                format!("{artifact}\n{finished}\n").into_bytes()
            } else { Vec::new() };
            if phase == Some("doc") {
                observed.push(command.get_envs().find(|&(key, _)| key == "RUSTDOCFLAGS")
                    .map(|(_,value)| value.map(|flags|flags.to_string_lossy().into_owned())));
            }
            Ok(Output { status: ExitStatus::from_raw(0),stdout,stderr:Vec::new() })
        }).expect("both documentation builds");
        let mut expected_calls = vec![None];
        if let Expected::Revised(flags) = expected {
            expected_calls.push(Some(Some(flags.to_owned())));
        }
        expected_calls.push(Some(None));
        assert_eq!(observed, expected_calls);
        assert_eq!(
            result.last().map(String::as_str),
            Some("cargo doc --locked --workspace --no-deps (project lint levels)")
        );
    }

    /// Keep Rustdoc path operands intact when their names resemble command-line options.
    fn doc_operands(key: &str, sep: &str) {
        assert_eq!(super::project_doc_flags(key, "").ok(), Some(None));
        for indirect in ["@args", "--html-in-header @args"] {
            assert!(matches!(
                super::project_doc_flags(key, &indirect.replace(' ', sep)),
                Err(super::FoundationError::RustdocResponseFiles { variable }) if variable == key
            ));
        }
        assert!(matches!(
            super::project_doc_flags(key, "--allow"),
            Err(super::FoundationError::RustdocMissingLintOperand { variable }) if variable == key
        ));
        assert!(matches!(
            super::project_doc_flags(key, "-vvArustdoc::broken_intra_doc_links"),
            Err(super::FoundationError::RustdocGroupedSwitches { variable }) if variable == key
        ));
        // The separate output-directory operand can itself look like a lint override.
        for setting in ["-o", "--unknown-option"] {
            assert!(matches!(
                super::project_doc_flags(key, &[setting, "-Awarnings"].join(sep)),
                Err(super::FoundationError::RustdocAmbiguousOption { argument, variable })
                    if argument == setting && variable == key
            ));
        }
        // Repeated verbosity switches have no following operand.
        assert_eq!(
            super::project_doc_flags(key, &["-vv", "-Awarnings"].join(sep)).ok(),
            Some(Some(String::from("-vv")))
        );
        let header = ["--html-in-header", "-Awarnings"].join(sep);
        assert_eq!(super::project_doc_flags(key, &header).ok(), Some(None));
        let mixed = [
            header.as_str(),
            "--document-private-items",
            "-Wrustdoc::broken_intra_doc_links",
        ]
        .join(sep);
        assert_eq!(
            super::project_doc_flags(key, &mixed).ok(),
            Some(Some(
                [header.as_str(), "--document-private-items"].join(sep)
            ))
        );
    }

    /// Rustdoc configuration retains all arguments unrelated to lint levels.
    fn doc_flags() {
        for key in [
            "RUSTDOCFLAGS",
            "CARGO_ENCODED_RUSTDOCFLAGS",
            "CARGO_BUILD_RUSTDOCFLAGS",
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTDOCFLAGS",
        ] {
            let sep = if key == "CARGO_ENCODED_RUSTDOCFLAGS" {
                "\u{1f}"
            } else {
                " "
            };
            doc_operands(key, sep);
            for setting in [
                "-A",
                "-W",
                "--allow",
                "--warn",
                "--force-warn",
                "--cap-lints",
            ] {
                let flags = ["--cfg", "first", setting, "warnings", "--cfg", "second"].join(sep);
                assert_eq!(
                    super::project_doc_flags(key, &flags).ok(),
                    Some(Some(["--cfg", "first", "--cfg", "second"].join(sep)))
                );
            }
            for setting in [
                "-Awarnings",
                "-Wwarnings",
                "--allow=warnings",
                "--warn=warnings",
                "--force-warn=warnings",
                "--cap-lints=allow",
            ] {
                assert_eq!(
                    super::project_doc_flags(key, setting).ok(),
                    Some(Some(String::new()))
                );
            }
            assert_eq!(
                super::project_doc_flags(key, "--allow-other-option").ok(),
                Some(None)
            );
        }
        assert!(!super::doc_setting("RUSTFLAGS"));
        assert!(!super::doc_setting("CARGO_TARGET_RUSTDOCFLAGS"));
        assert!(!super::doc_setting("CARGO_TARGET__RUSTDOCFLAGS"));
        assert!(super::doc_setting(
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTDOCFLAGS"
        ));
        assert_eq!(
            super::project_doc_flags(
                "CARGO_ENCODED_RUSTDOCFLAGS",
                "--cfg=title=\"a b\"\u{1f}-Abad"
            )
            .ok(),
            Some(Some(String::from("--cfg=title=\"a b\"")))
        );
        assert_eq!(
            super::project_doc_flags("RUSTDOCFLAGS", "-A  unused --cfg one").ok(),
            Some(Some(String::from("--cfg one")))
        );
    }

    /// A Verus table with the wrong field or type cannot demote the package to plain Rust.
    pub(super) fn verify_metadata(name: &str) {
        for key in [
            "RUSTFLAGS",
            "CARGO_BUILD_RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS",
        ] {
            assert!(super::overrides_compiler_lints(
                key,
                "--cfg example --cap-lints allow"
            ));
            assert!(super::overrides_compiler_lints(
                key,
                "--cfg\u{1f}example\u{1f}--cap-lints=allow"
            ));
            for override_flag in [
                "-A clippy::all",
                "-Awarnings",
                "--allow=dead_code",
                "-W dead_code",
                "--force-warn=dead_code",
                "@/tmp/compiler-flags",
            ] {
                assert!(super::overrides_compiler_lints(key, override_flag));
            }
            assert!(!super::overrides_compiler_lints(key, "--cfg example"));
            assert!(!super::overrides_compiler_lints(key, "--cap-lints-other"));
        }
        doc_flags();
        for unrelated in [
            "UNRELATED",
            "CARGO_TARGET_DIR",
            "OTHER_RUSTFLAGS",
            "OTHER_RUSTDOCFLAGS",
        ] {
            assert!(!super::overrides_compiler_lints(
                unrelated,
                "--cap-lints allow"
            ));
        }
        let package = |config| serde_json::json!({"name":name,"metadata":{"verus":config}});
        for bad in [
            serde_json::json!({"verfy":true}),
            serde_json::json!({"verify":"true"}),
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"is-builtin":"true"}),
            serde_json::json!({"is-builtin":true,"verfy":true}),
        ] {
            assert!(matches!(
                super::verifier_enabled(&package(bad)),
                Err(super::FoundationError::InvalidVerusMetadata { name: found }) if found == name
            ));
        }
        assert_eq!(
            super::verifier_enabled(&package(serde_json::json!({"verify":true}))).ok(),
            Some(true)
        );
        assert_eq!(
            super::verifier_enabled(&package(serde_json::json!({"verify":false}))).ok(),
            Some(false)
        );
        assert_eq!(
            super::verifier_enabled(&serde_json::json!({"name":name})).ok(),
            Some(false)
        );
        assert_eq!(
            super::verifier_enabled(&serde_json::json!({"name":name,"metadata":null})).ok(),
            Some(false)
        );
        for bad_metadata in [serde_json::json!([]), serde_json::json!(true)] {
            assert!(matches!(
                super::verifier_enabled(&serde_json::json!({"name":name,"metadata":bad_metadata})),
                Err(super::FoundationError::InvalidVerusMetadata { name: found }) if found == name
            ));
        }
        assert_eq!(
            super::verifier_enabled(&package(serde_json::json!({"is-builtin":true}))).ok(),
            Some(false)
        );
        assert_eq!(
            super::verifier_enabled(&package(
                serde_json::json!({"fmt-as-rust":true,"is-builtin-macros":true})
            ))
            .ok(),
            Some(false)
        );
    }

    /// Check the complete-owner condition and the precise names a new import can introduce.
    fn import_rules(file: &Path, ident: &str) {
        public_exports(file);
        let old_import = format!("use std::io::{ident};");
        let extension = format!("use std::io::{{Write, {ident}}};");
        let all = |old: &str, new: &str, files: &[&Path], exhaustive| {
            fixture_rust(
                file,
                Path::new("src"),
                Some(old),
                Some(new),
                files,
                exhaustive,
            )
            .is_ok()
        };
        assert!(all(&old_import, &extension, &[file], true));
        assert!(!all(&old_import, &extension, &[file], false));
        assert!(!all(&old_import, &extension, &[], true));
        for denied in [
            "use std::io::Write;",
            "use std::io::*;",
            "pub use std::io::Write;",
            "use external::io::Write;",
            "use std::io::Write as _;",
            "#[cfg(test)] use std::io::Write;",
            "use std::io::self;",
            "use {std::io::Write};",
        ] {
            assert!(!all(&old_import, denied, &[file], true), "{denied}");
        }
        for extra in [
            "use std::io::*;",
            "use std::io::Write as Writer;",
            "use external::io::Write;",
            "use value;",
            "use std::io::self;",
            "use {std::io::Write};",
            "pub use std::io::Write;",
            "#[cfg(test)] use std::io::Write;",
        ] {
            assert!(
                !all(&old_import, &format!("{extension} {extra}"), &[file], true),
                "{extra}"
            );
        }
        assert!(all(
            "use std::io;",
            "use std::io::{self, Write};",
            &[file],
            true
        ));
        let absolute = format!("use ::std::io::{{Write, {ident}}};");
        assert!(!all(&old_import, &absolute, &[file], true));
        assert!(all(
            &format!("use ::std::io::{ident};"),
            &absolute,
            &[file],
            true
        ));
        let docs = "#![doc = \"A module with a doctest.\"]";
        assert!(all(
            &format!("{docs}\n{old_import}"),
            &format!("{docs}\n{extension}"),
            &[file],
            true
        ));
        assert!(!all(
            &old_import,
            &format!("{docs}\n{extension}"),
            &[file],
            true
        ));
        for header in [
            "#!/bin/script",
            "#![must_use]",
            "#![doc = include_str!(\"x\")]",
        ] {
            let old = format!("{header}\n{old_import}");
            let new = format!("{header}\n{extension}");
            assert!(!all(&old, &new, &[file], true), "{header}");
        }
        for retained in [
            "mod child;",
            "const N: u8 = 1;",
            "type Data = usize;",
            "foreign!();",
            "fn unchecked() {}",
        ] {
            assert!(
                !all(
                    &format!("{old_import} {retained}"),
                    &format!("{extension} {retained}"),
                    &[file],
                    true
                ),
                "{retained}"
            );
        }
    }

    /// A nested preexisting impl retains its source owner during unrelated module registration.
    fn nested_impl_rule(path: &Path, ident: &str, selected: &[&Path]) {
        let inside = format!("vstd::prelude::verus!{{ impl {ident} {{}} }}");
        let shell = format!("impl {ident} {{}}");
        let twice = format!("{shell} {shell}");
        for (targets, allowed) in [([path], true), ([Path::new("src/unrelated.rs")], false)] {
            assert_eq!(
                fixture_rust(
                    path,
                    Path::new("src"),
                    Some(""),
                    Some(&shell),
                    &targets,
                    false
                )
                .is_ok(),
                allowed
            );
        }
        fixture_rust(
            path,
            Path::new("src"),
            Some(&shell),
            Some(&twice),
            selected,
            false,
        )
        .expect("repeated owned shell fixture");
        assert!(
            fixture_rust(
                path,
                Path::new("src"),
                Some(&twice),
                Some(&shell),
                selected,
                false
            )
            .is_err()
        );
        fixture_rust(
            path,
            Path::new("src"),
            Some(&inside),
            Some(&format!("{inside} {inside}")),
            selected,
            false,
        )
        .expect("repeated owned inside fixture");
        for (new, allowed) in [
            (format!("mod {ident}; {inside}"), true),
            (
                format!("mod {ident}; pub use {ident}::Value; {inside}"),
                false,
            ),
            (format!("{inside} impl {ident} {{}}"), true),
            (format!("mod {ident}; impl {ident} {{}}"), false),
        ] {
            assert_eq!(
                fixture_rust(
                    path,
                    Path::new("src"),
                    Some(&inside),
                    Some(&new),
                    selected,
                    true
                )
                .is_ok(),
                allowed
            );
        }
    }

    /// Exercise the exact owned file-layout exception and its rejected neighbors.
    fn test_lint_rules(file: &Path, data: &str, selected: &[&Path]) {
        let check = |old: Option<&str>, current: &str, inputs: &[&Path]| {
            fixture_rust(file, Path::new("src"), old, Some(current), inputs, false).is_ok()
        };
        let style = "#![expect(clippy::question_mark_used, clippy::single_call_fn)]";
        assert!(check(None, &format!("{style} {data}"), selected));
        assert!(!check(None, &format!("{style} {data}"), &[]));
        assert!(!check(Some(data), &format!("{style} {data}"), selected));
        let layout = "#![cfg_attr(test, expect(clippy::self_named_module_files, reason=\"fixture module\"))]";
        assert!(check(None, &format!("{layout} {data}"), selected));
        assert!(check(
            None,
            &format!("#![cfg_attr(test, expect(clippy::self_named_module_files))] {data}"),
            selected
        ));
        assert!(!check(None, &format!("{layout} {data}"), &[]));
        assert!(!check(Some(data), &format!("{layout} {data}"), selected));
        for invalid in [
            "#[cfg_attr(test, expect(clippy::self_named_module_files))]",
            "#![other(test, expect(clippy::self_named_module_files))]",
            "#![cfg_attr(test, expect(clippy::disallowed_methods))]",
            "#![expect(clippy::question_mark_used, clippy::disallowed_methods)]",
            "#![expect(clippy::question_mark_used, dead_code)]",
            "#![expect(clippy::question_mark_used, reason=3)]",
            "#![cfg_attr(test, expect(arbitrary + tokens))]",
            "#![cfg_attr(test, expect(clippy::self_named_module_files, unexpected=\"x\"))]",
            "#![cfg_attr(test, expect(clippy::self_named_module_files, reason=3))]",
            r#"#![cfg_attr(test, expect(clippy::self_named_module_files, reason=#[custom] "fixture"))]"#,
            "#![cfg_attr(test, expect(clippy::self_named_module_files, reason=\"x\", dead_code))]",
            "#![cfg_attr(test, expect(clippy::self_named_module_files, dead_code))]",
            "#![cfg_attr(test, expect(clippy::self_named_module_files), cfg(test))]",
            "#![cfg_attr(unix, expect(clippy::self_named_module_files))]",
            "#![cfg_attr(test, allow(clippy::self_named_module_files))]",
        ] {
            assert!(
                !check(None, &format!("{invalid} {data}"), selected),
                "{invalid}"
            );
        }
    }

    /// Challenge executable, ordinary and trusted alternatives to the two pure specification forms.
    pub(super) fn verified_rules(name: &str) {
        let file = Path::new("src/owned.rs");
        let inside =
            |method: &str| format!("vstd::prelude::verus!{{ impl {name} {{ {method} }} }}");
        let check = |method: &str| {
            fixture_verified(
                file,
                Path::new("src"),
                Some(""),
                Some(&inside(method)),
                &[file],
                false,
            )
            .is_ok()
        };
        let trait_association = format!(
            "vstd::prelude::verus!{{ impl Trait for {name} {{ spec fn first(self) -> usize {{ self.low }} }} }}"
        );
        assert!(
            fixture_verified(
                file,
                Path::new("src"),
                Some(""),
                Some(&trait_association),
                &[file],
                false
            )
            .is_err()
        );
        for method in [
            "pub closed spec fn view(self) -> (usize,usize) { (self.low,self.high) }",
            "spec fn first(self) -> usize { self.low }",
            "#[verifier::type_invariant] spec fn valid(self) -> bool { vstd::prelude::SpecOrd::spec_lt(self.low,self.high) }",
        ] {
            assert!(check(method), "{method}");
            assert!(
                fixture_rust(
                    file,
                    Path::new("src"),
                    Some(""),
                    Some(&inside(method)),
                    &[file],
                    false
                )
                .is_err()
            );
            assert!(
                fixture_verified(
                    file,
                    Path::new("src"),
                    Some(""),
                    Some(&inside(method)),
                    &[],
                    false
                )
                .is_err()
            );
            assert!(
                fixture_verified(
                    file,
                    Path::new("src"),
                    Some(""),
                    Some(&format!("impl {name} {{ {method} }}")),
                    &[file],
                    false
                )
                .is_err()
            );
        }
        for method in [
            "fn first(self) -> usize { self.low }",
            "proof fn first(self) { self.low }",
            "#[must_use] spec fn first(self) -> usize { self.low }",
            "#[doc = make!()] spec fn first(self) -> usize { self.low }",
            "#[verifier::external_body] spec fn first(self) -> usize { self.low }",
            "spec fn first(self) -> usize { other.low }",
            "spec fn first(self) -> usize { make!() }",
            "spec fn view(self) -> (usize,usize) { (self.low,42) }",
            "spec fn ok(self) -> bool { forged::spec_lt(self.low,self.high) }",
            "spec fn ok(self) -> bool { vstd::prelude::SpecOrd::spec_lt(self.low,42) }",
            "const N: usize = 1;",
        ] {
            assert!(!check(method), "{method}");
        }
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
                false,
            )
        };
        check(&joined).expect("joined child path accepted");
        assert!(check(&sibling).is_err());
    }

    /// Compare explicit wire names separately from derived ordering.
    fn serde_naming_rules(
        check: impl Fn(&str, &str) -> Result<(), super::FoundationError>,
        name: &str,
    ) {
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
            (&model, &format!("::vstd::prelude::verus!{{ {renamed} }}")),
            (&format!("::vstd::prelude::verus!{{ {model} }}"), &renamed),
            (&field, &moved),
            (&variant, &variant.replace(r#""key""#, r#""other""#)),
        ] {
            assert!(matches!(
                check(old, new),
                Err(super::FoundationError::SerdeNamingChanged { name: found }) if found == name
            ));
        }
        check(&model, &format!("/// Domain outcomes\n{model}"))
            .expect("doc comment addition accepted");
    }

    /// Mutations in the relative order of shared variants change an existing generated contract.
    fn ordered_variants(path: &Path, name: &str) {
        use super::{FoundationError, NominalDeclKind};
        use core::iter::once;
        let check = |old: &str, new: &str| {
            fixture_rust(path, Path::new("src"), Some(old), Some(new), &[], false)
        };
        let expect_ordering =
            |res: Result<(), FoundationError>, kind: NominalDeclKind, exp: &str| {
                let err = res.expect_err("derived ordering drift must fail");
                let kind_word = match kind {
                    NominalDeclKind::Enum => "enum",
                    NominalDeclKind::Struct => "struct",
                };
                assert_eq!(
                    err.to_string(),
                    format!("derived ordering changed for {kind_word} {exp}")
                );
                assert!(matches!(
                    err,
                    FoundationError::DerivedOrderingChanged { kind: got, name: found }
                        if got == kind && found == exp
                ));
            };
        serde_naming_rules(check, name);
        for derive in ["Ord", "PartialOrd"] {
            let initial = format!("#[derive({derive})] enum {name} {{ Low, Middle, High }}");
            let swapped = initial.replace("Low, Middle, High", "High, Low, Middle");
            expect_ordering(check(&initial, &swapped), NominalDeclKind::Enum, name);
            let s_old = format!("#[derive({derive})] struct {name} {{ first: u8, second: u16 }}");
            let s_new = s_old.replace("first: u8, second: u16", "second: u16, first: u8");
            expect_ordering(check(&s_old, &s_new), NominalDeclKind::Struct, name);
            check(&initial, &initial.replace("High", "High, Added"))
                .expect("appended variant accepted");
            for shifted in [
                initial.replace("Middle", "Added, Middle"),
                initial.replace("Middle, ", ""),
            ] {
                assert!(matches!(
                    check(&initial, &shifted),
                    Err(FoundationError::ImplicitDiscriminantChanged { name: found }) if found == name
                ));
            }
            for (old, new) in [
                (&initial.replace("Low", "r#Low"), &swapped),
                (&initial, &swapped.replace("Low", "r#Low")),
            ] {
                expect_ordering(check(old, new), NominalDeclKind::Enum, name);
            }
            expect_ordering(
                check(
                    &format!("vstd::prelude::verus!{{ {initial} }}"),
                    &format!("vstd::prelude::verus!{{ {swapped} }}"),
                ),
                NominalDeclKind::Enum,
                name,
            );
            let raw_name = format!("r#{name}");
            expect_ordering(
                check(&initial, &swapped.replace(name, &raw_name)),
                NominalDeclKind::Enum,
                &raw_name,
            );
            let wrapped_original = format!("vstd::prelude::verus!{{{initial}}}");
            let wrapped_reversal = format!("vstd::prelude::verus!{{{swapped}}}");
            for (old, new) in [(&initial, &wrapped_reversal), (&wrapped_original, &swapped)] {
                expect_ordering(check(old, new), NominalDeclKind::Enum, name);
            }
            for extra in [
                "vstd::prelude::verus!{}",
                "vstd::prelude::verus!{pub struct Marker;}",
            ] {
                let old = format!("vstd::prelude::verus!{{{initial}}}");
                let reversed = format!("vstd::prelude::verus!{{{swapped}}}");
                let added = check(&old, &format!("{extra} {old}"));
                if extra.contains("Marker") {
                    assert!(matches!(
                        added,
                        Err(FoundationError::NewNominalDeclarations { names })
                            if names == once(String::from("Marker")).collect()
                    ));
                } else {
                    added.expect("added marker accepted");
                }
                expect_ordering(
                    check(&old, &format!("{extra} {reversed}")),
                    NominalDeclKind::Enum,
                    name,
                );
                expect_ordering(
                    check(&format!("{old} {extra}"), &format!("{extra} {reversed}")),
                    NominalDeclKind::Enum,
                    name,
                );
            }
        }
        let unrelated = format!("#[derive(Eq, PartialEq)] enum {name} {{ Low, High }}");
        assert!(matches!(
            check(&unrelated, &unrelated.replace("Low, High", "High, Low")),
            Err(FoundationError::ImplicitDiscriminantChanged { name: found }) if found == name
        ));
    }

    /// An added public import can change existing callers, including macros and other modules.
    fn public_exports(path: &Path) {
        let child = Path::new("src/worker.rs");
        let owned = [path, child];
        for prior in [
            "",
            "mod worker;",
            "mod worker; mod consumer;",
            "mod worker; fn caller() { names::hidden!(); }",
            "#[path=\"elsewhere.rs\"] mod worker;",
        ] {
            let added = format!("{prior} pub use worker::helper;");
            for complete in [false, true] {
                assert!(
                    super::classify_rust(
                        path,
                        Path::new("src"),
                        Some(prior),
                        Some(&added),
                        &owned,
                        complete
                    )
                    .is_err()
                );
            }
        }
        super::classify_rust(
            path,
            Path::new("src"),
            None,
            Some("mod worker; pub use worker::helper;"),
            &owned,
            true,
        )
        .expect("owned re-export accepted");
        assert!(
            super::classify_rust(
                path,
                Path::new("src"),
                None,
                Some("pub use worker::helper;"),
                &owned[1..],
                false
            )
            .is_err()
        );
        let old = "type Backend = First; fn unchanged()->u8 { Backend::value() }";
        let redirected = old.replace("= First", "= Second");
        assert!(
            super::classify_rust(
                path,
                Path::new("src"),
                Some(old),
                Some(&redirected),
                &[],
                false
            )
            .is_err()
        );
        super::classify_rust(path, Path::new("src"), Some(old), Some(old), &[], false)
            .expect("unchanged type alias accepted");
        assert!(
            super::classify_rust(
                path,
                Path::new("src"),
                None,
                Some("type Backend = First;"),
                &[],
                false
            )
            .is_err()
        );
        super::classify_rust(
            path,
            Path::new("src"),
            None,
            Some("type Backend = First;"),
            &[path],
            true,
        )
        .expect("owned type alias accepted");
    }

    /// A required method signature can describe a selected implementation, unlike a default body.
    fn required_contract_controls(path: &Path, name: &str) {
        public_exports(path);
        ordered_variants(path, name);
        let check = |decl: &str, selected: &[&Path]| {
            fixture_rust(path, Path::new("src"), None, Some(decl), selected, false)
        };
        let positive = format!(
            "pub trait {name} {{ fn root(&self) -> &Path; fn run(&self, cmd:&mut Command) -> Result<Output,String>; }}"
        );
        check(&positive, &[path]).expect("owned required trait accepted");
        assert!(check(&positive, &[]).is_err());
        for declaration in [
            "trait T {}",
            "unsafe trait T { fn root(&self); }",
            "trait T { unsafe fn root(&self); }",
            "trait T { fn root(&self) {} }",
            "trait T { const INITIAL:u8; }",
            "trait T { type Name; }",
            "trait T { bind!(); }",
            "trait T<X> { fn root(&self); }",
            "trait T: Other { fn root(&self); }",
            "trait T { #[cfg(any())] fn root(&self); }",
            "trait T { fn root(&self) -> [u8; constant()]; }",
        ] {
            assert!(check(declaration, &[path]).is_err(), "{declaration}");
        }
    }

    /// Only the admitted declaration grammar can be erased from a selected source.
    fn attribute_controls(path: &Path) {
        for allowed in [
            r#"#[must_use = "used by the caller"] struct S;"#,
            "#[expect(dead_code)] struct S;",
            "#[expect(dead_code, unused)] struct S;",
            r#"#[expect(dead_code, unused, reason = "fixture")] struct S;"#,
            "vstd::prelude::verus!{#[doc(hidden)] #[verifier::external_type_specification] struct Proxy(Target);}",
            r#"vstd::prelude::verus!{#[doc = "Proxy documentation"] #[verifier::external_type_specification] struct Proxy(Target);}"#,
            "vstd::prelude::verus!{#[expect(dead_code)] #[verifier::external_type_specification] struct Proxy(Target);}",
        ] {
            assert!(
                super::classify_rust(path, Path::new("src"), None, Some(allowed), &[], false)
                    .is_ok(),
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
            "vstd::prelude::verus!{#[doc(alias = \"other\")] #[verifier::external_type_specification] struct Wrap(Target);}",
            "vstd::prelude::verus!{#[doc[hidden]] #[verifier::external_type_specification] struct Wrap(Target);}",
            "vstd::prelude::verus!{#[doc{hidden}] #[verifier::external_type_specification] struct Wrap(Target);}",
            "vstd::prelude::verus!{#[doc(r#hidden)] #[verifier::external_type_specification] struct Wrap(Target);}",
        ] {
            assert!(
                fixture_rust(
                    path,
                    Path::new("src"),
                    None,
                    Some(forbidden),
                    &[path],
                    false
                )
                .is_err(),
                "{forbidden}"
            );
        }
    }

    #[expect(clippy::expect_used, reason = "fixture syntax must parse")]
    fn nested_macro_origins(name: &str) {
        use super::{bind_verus_wrappers, verus_macro};
        use verus_syn::Item;

        for (context, bound) in [
            ("", true),
            ("macro_rules! unrelated { () => {} }", true),
            ("use other::unrelated;", true),
            ("mod vstd {}", false),
            ("macro_rules! verus { () => {} }", false),
        ] {
            let source = format!(
                "{context} mod child {{ vstd::prelude::verus! {{ enum {name} {{ A, B }} }} }}"
            );
            let mut parsed = verus_syn::parse_file(&source).expect("fixture syntax");
            bind_verus_wrappers(&mut parsed.items);
            let child = match parsed.items.pop() {
                Some(Item::Mod(child)) => child.content,
                _ => None,
            };
            let (_, items) = child.expect("inline child");
            assert_eq!(
                items.iter().any(|item| verus_macro(item).is_some()),
                bound,
                "{source}"
            );
        }
    }

    /// Run both declaration qualification and direct syntax resolution against real parsed items.
    #[expect(
        clippy::too_many_lines,
        reason = "table-driven import and shadow matrix for Verus wrapper resolution"
    )]
    pub(super) fn macro_origin(name: &str) {
        nested_macro_origins(name);
        for (context, call, bound) in [
            ("", "vstd::prelude::verus", true),
            ("", "::vstd::prelude::verus", true),
            ("", "verin::verus", true),
            ("", "::verin::verus", true),
            ("use vstd::prelude::verus;", "verus", true),
            ("use vstd::prelude::*;", "verus", true),
            ("use vstd::prelude::{verus, Seq};", "verus", true),
            ("use verin::verus;", "verus", true),
            ("use verin::*;", "verus", true),
            ("use verin::{verus, closed_set};", "verus", true),
            ("use ::verin::{verus, closed_set};", "verus", true),
            (
                "use vstd::prelude::{verus, Seq}; use verin::{verus, closed_set};",
                "verus",
                false,
            ),
            ("use other::{verus, Foo};", "verus", false),
            (
                "use vstd::prelude::verus; use verin::verus;",
                "verus",
                false,
            ),
            ("", "verus", false),
            ("", "other::verus", false),
            ("mod verin {}", "verin::verus", false),
            ("mod verin {}", "vstd::prelude::verus", true),
            ("mod vstd {}", "verin::verus", true),
            ("use other::verin;", "verin::verus", false),
            ("extern crate other as r#verin;", "verin::verus", false),
            ("foreign!();", "verin::verus", false),
            ("foreign!();", "::verin::verus", true),
            (
                "verin::verus! { use other::r#verin; }",
                "verin::verus",
                false,
            ),
            (
                "use vstd::prelude::verus; macro_rules! verus { () => {} }",
                "verus",
                false,
            ),
            (
                "#[macro_use] mod foreign; use vstd::prelude::verus;",
                "verus",
                false,
            ),
            ("mod vstd {}", "vstd::prelude::verus", false),
            ("mod r#vstd {}", "vstd::prelude::verus", false),
            ("use other::r#vstd;", "vstd::prelude::verus", false),
            ("use other::vstd::{self};", "vstd::prelude::verus", false),
            ("use other::r#vstd::{self};", "vstd::prelude::verus", false),
            (
                "use other::vstd::{nested::{self}};",
                "vstd::prelude::verus",
                true,
            ),
            (
                "use other::vstd::{self as alternate};",
                "vstd::prelude::verus",
                true,
            ),
            ("use other::value as r#vstd;", "vstd::prelude::verus", false),
            (
                "extern crate other as r#vstd;",
                "vstd::prelude::verus",
                false,
            ),
            (
                "use vstd::prelude::verus; macro_rules! r#verus { () => {} }",
                "verus",
                false,
            ),
            (
                "use vstd::prelude::verus; #[cfg_attr(all(),macro_use)] mod foreign;",
                "verus",
                false,
            ),
            (
                "use vstd::prelude::verus; #[cfg_attr(all(),macro_use)] extern crate foreign;",
                "verus",
                false,
            ),
            ("foreign!();", "vstd::prelude::verus", false),
            (
                "vstd::prelude::verus! { use other::r#vstd; }",
                "vstd::prelude::verus",
                false,
            ),
            (
                "vstd::prelude::verus! { use other::r#verus; } use vstd::prelude::verus;",
                "verus",
                false,
            ),
            ("foreign!();", "::vstd::prelude::verus", true),
            ("use vstd::prelude::verus;", "r#verus", true),
            ("use other::vstd;", "vstd::prelude::verus", false),
        ] {
            assert_macro_origin(name, context, call, bound);
        }
        local_macro_origins(name);
    }

    /// Separate provably non-shadowing local `macro_rules!` helpers from shadowing expansions.
    fn local_macro_origins(name: &str) {
        for (context, call, bound) in [
            (
                "macro_rules! emit { () => { mod vstd {} } } emit!();",
                "vstd::prelude::verus",
                false,
            ),
            (
                "macro_rules! emit { () => { foreign!(); } } emit!();",
                "vstd::prelude::verus",
                false,
            ),
            (
                "macro_rules! emit { () => { verus! { mod vstd {} } } } emit!();",
                "vstd::prelude::verus",
                false,
            ),
            (
                "macro_rules! inner { () => { mod vstd {} } } macro_rules! emit { () => { inner!(); } } emit!();",
                "vstd::prelude::verus",
                false,
            ),
            (
                "macro_rules! inner { ($($t:tt)*) => {} } macro_rules! emit { ($($t:tt)*) => { inner!($($t)*); } } emit!(mod vstd {});",
                "vstd::prelude::verus",
                false,
            ),
            (
                "macro_rules! emit { () => { impl Foo {} mod vstd {} } } emit!();",
                "vstd::prelude::verus",
                false,
            ),
            (
                "macro_rules! emit { () => { fn f(); { mod vstd {} } } } emit!();",
                "vstd::prelude::verus",
                false,
            ),
            (
                "macro_rules! inner { () => { impl Bar { fn g() -> u8 { vec![1]; 0 } } } } macro_rules! emit { ($t:ty) => { verus! { impl Foo for $t { fn f() -> u8 { vec![1]; 0 } } } inner!(); } } use vstd::prelude::*; emit!(u8);",
                "verus",
                true,
            ),
        ] {
            assert_macro_origin(name, context, call, bound);
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "every generated example supplies syntactically valid Rust"
    )]
    fn assert_macro_origin(name: &str, context: &str, call: &str, bound: bool) {
        use super::{bind_verus_wrappers, verus_macro};
        let body = format!("{context} {call}!{{enum {name} {{A,B}}}}");
        let mut parsed = verus_syn::parse_file(&body).expect("fixture syntax");
        bind_verus_wrappers(&mut parsed.items);
        assert_eq!(
            parsed.items.iter().any(|item| verus_macro(item).is_some()),
            bound,
            "{body}"
        );
        let path = Path::new("src/lib.rs");
        let classified = fixture_rust(
            path,
            Path::new("src"),
            Some(context),
            Some(&body),
            &[],
            false,
        );
        if bound {
            let expected = super::BTreeSet::from([name.to_owned()]);
            assert!(
                matches!(
                    classified,
                    Err(super::FoundationError::NewNominalDeclarations { names })
                        if names == expected
                ),
                "{body}"
            );
        } else {
            assert!(
                matches!(
                    classified,
                    Err(super::FoundationError::UnsupportedDeclaration {
                        details,
                        path: found_path,
                    }) if found_path == path && !details.is_empty()
                ),
                "{body}"
            );
        }
    }

    /// Exercise parent-evidence requirements for newly introduced nominal names.
    #[expect(clippy::expect_used, reason = "generated fixture syntax must parse")]
    pub(super) fn nominal_controls(ident: &str) {
        use super::FoundationError;
        use core::iter::once;
        let check = |before, after| {
            super::classify_rust(
                Path::new("src/lib.rs"),
                Path::new("src"),
                before,
                Some(after),
                &[],
                false,
            )
        };
        let prior = format!("pub fn observed() -> usize {{ core::mem::size_of::<{ident}>() }}");
        let declaration = format!("pub struct {ident};");
        let current = format!("{prior} {declaration}");
        assert!(matches!(
            check(Some(&prior), &current),
            Err(FoundationError::NewNominalDeclarations { names })
                if names == once(ident.to_owned()).collect()
        ));
        let nested = format!("mod scope {{ pub enum {ident} {{ A }} }}");
        let before = verus_syn::parse_file("mod scope {}").expect("valid parent");
        let after = verus_syn::parse_file(&nested).expect("valid child");
        assert_eq!(
            super::introduced_nominal_syntax(before, after).ok(),
            Some(once(ident.to_owned()).collect())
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
                    assert!(matches!(
                        result,
                        Err(FoundationError::NominalBindingChanged { name }) if name == ident
                    ));
                }
            }
        }
        check(Some(&current), &current).expect("unchanged nominal accepted");
        check(None, &declaration).expect("new owned declaration accepted");
        let contextual = "pub fn read() -> u8 { let tracked = 2; tracked }";
        assert!(matches!(
            check(Some(contextual), &format!("{contextual} {declaration}")),
            Err(FoundationError::NewNominalDeclarations { names })
                if names == once(ident.to_owned()).collect()
        ));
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
            fixture_rust(file, Path::new("src"), old, Some(text), inputs, false).is_ok()
        };
        required_contract_controls(file, ident);
        retained_attributes(file, ident, |old, text| check(old, text, &[]));
        import_rules(file, ident);
        let data = format!("enum {ident} {{ A, B }}");
        let executable = format!("fn {ident}()->u8 {{ {number} }}");
        let proxy = format!(
            "vstd::prelude::verus!{{ #[verifier::external_type_specification] struct Proxy({ident}); }}"
        );
        test_lint_rules(file, &data, &selected);
        for text in [
            data.clone(),
            format!("vstd::prelude::verus!{{{data}}}"),
            proxy,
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

    /// A feature addition must preserve the existing dependency and have an owner.
    fn manifest_feature_rules(manifest: impl Fn(&str) -> String) {
        let featured = manifest("[dependencies]\nbackend={version='1',features=['old']}");
        let extended = featured.replace("['old']", "['old','new']");
        let owner = [Path::new("src/lib.rs")];
        super::classify_manifest(Some(&featured), Some(&extended), &owner)
            .expect("extending dependency features accepted");
        assert!(matches!(
            super::classify_manifest(Some(&featured), Some(&extended), &[]),
            Err(super::FoundationError::ManifestSettingsChanged)
        ));
        for rejected in [
            extended.replace("'old',", ""),
            extended.replace("'old'", "'extra'"),
            extended.replace("version='1'", "version='2'"),
            extended.replace("'new'", "true"),
            extended.replace("'new'", "''"),
            extended.replace("'new'", "'old'"),
            extended.replace("features=", "default-features=false,features="),
        ] {
            assert!(matches!(
                super::classify_manifest(Some(&featured), Some(&rejected), &owner),
                Err(super::FoundationError::ManifestSettingsChanged)
            ));
        }
        let plain = manifest("[dependencies]\nbackend={version='1'}");
        let enabled = manifest("[dependencies]\nbackend={features=['new'],version='1'}");
        super::classify_manifest(Some(&plain), Some(&enabled), &owner)
            .expect("enabling dependency features accepted");
        let empty = enabled.replace("['new']", "[]");
        let reordered = extended.replace("['old','new']", "['new','old']");
        let shorthand = manifest("[dependencies]\nbackend='1'");
        let dev_featured = featured.replace("[dependencies]", "[dev-dependencies]");
        for (before, after) in [
            (&plain, &empty),
            (&extended, &reordered),
            (&shorthand, &enabled),
            (&dev_featured, &extended),
            (
                &dev_featured,
                &extended.replace("[dependencies]", "[dev-dependencies]"),
            ),
        ] {
            assert!(matches!(
                super::classify_manifest(Some(before), Some(after), &owner),
                Err(super::FoundationError::ManifestSettingsChanged)
            ));
        }
    }

    /// Check Cargo's explicit target bindings and verifier opt-in across independent source lists.
    pub(super) fn manifest_rules(name: &str) {
        let manifest = |tail: &str| {
            format!("[package]\nname='example'\nedition='2024'\nrust-version='1.99'\n{tail}")
        };
        let old = manifest(
            "[dependencies]\nbackend={package='original',path='original'}\n[lints.rust]\nunsafe_code='forbid'",
        );
        for changed in [
            old.replace("edition='2024'", "edition='2021'"),
            old.replace("name='example'", "name='other'"),
            old.replace("1.99", "1.98"),
            old.replace("original", "different"),
            old.replace("backend={package='original',path='original'}", ""),
            old.replace("'forbid'", "'allow'"),
            old.replace("[lints.rust]\nunsafe_code='forbid'", ""),
        ] {
            assert!(super::classify_manifest(Some(&old), Some(&changed), &[]).is_err());
        }
        let added = format!("{old}\n[dev-dependencies]\nchecked='1'");
        super::classify_manifest(Some(&old), Some(&added), &[])
            .expect("adding dev dependency accepted");
        manifest_feature_rules(manifest);
        let selected_path = format!("src/{name}.rs");
        let selected = [Path::new(&selected_path)];
        let binary = format!("[[bin]]\nname='{name}'\npath='{selected_path}'");
        let project = "[package.metadata.verus]\nverify=true";
        let dev = manifest("[dev-dependencies]\nbackend='1'");
        super::classify_manifest(
            Some(&dev),
            Some(&manifest("[dependencies]\nbackend='1'")),
            &[],
        )
        .expect("promoting matching dev dependency accepted");
        assert!(
            super::classify_manifest(
                Some(&dev),
                Some(&manifest("[dependencies]\nbackend='2'")),
                &[]
            )
            .is_err()
        );
        let check = |previous: Option<&str>, new: Option<&str>, paths: &[&Path]| {
            super::classify_manifest(previous, new, paths).is_ok()
        };
        assert!(check(None, Some(project), &[]));
        let plain = format!("[package]\nname='{name}'");
        assert!(!check(Some(&plain), None, &[]));
        assert!(!check(
            Some(&plain),
            Some(&format!("{plain}\n[workspace]")),
            &[]
        ));
        assert!(!check(Some("[workspace]"), Some(&plain), &[]));
        assert!(check(Some(project), Some(project), &[]));
        assert!(!check(Some(project), None, &[]));
        assert!(!check(
            None,
            Some("[package.metadata.verus]\nverify=false"),
            &[]
        ));
        assert!(check(None, Some(&binary), &selected));
        assert!(check(Some(&binary), Some(&binary), &[]));
        assert!(!check(None, Some(&binary), &[]));
        assert!(!check(Some(&binary), None, &selected));
        for other in [
            format!("{binary}\ntest=false"),
            format!("[[bin]]\nname='{name}'"),
            format!("[[bin]]\npath='{selected_path}'"),
            format!("[[bin]]\nname=3\npath='{selected_path}'"),
            format!("[lib]\npath='{selected_path}'"),
            "[package]\nbuild='build.rs'".to_owned(),
        ] {
            assert!(!check(None, Some(&other), &selected), "{other}");
        }
    }

    /// Routed children qualify module mounts without granting executable-file privileges.
    pub(super) fn routed_module_rules(ident: &str) {
        let router = Path::new("src/outer.rs");
        let directory = Path::new("src/outer");
        let plain = directory.join(format!("{ident}.rs"));
        let nested = directory.join(ident).join("mod.rs");
        let declaration = format!("pub mod {ident};");
        for child in [plain.as_path(), nested.as_path()] {
            assert_eq!(
                super::classify_source(
                    router,
                    directory,
                    None,
                    Some(&declaration),
                    &[],
                    &[child],
                    false,
                    false
                )
                .ok(),
                Some(true)
            );
        }
        assert!(matches!(
            super::classify_source(
                router,
                directory,
                None,
                Some(&declaration),
                &[],
                &[],
                false,
                false
            ),
            Err(super::FoundationError::UnsupportedDeclaration { details, path })
                if path == router && details == format!("mod {ident} (line 1)")
        ));
        assert_eq!(
            super::classify_source(
                router,
                directory,
                None,
                Some(&format!("pub struct {ident};")),
                &[],
                &[plain.as_path()],
                false,
                false
            )
            .ok(),
            Some(false)
        );
        assert_eq!(
            super::classify_source(
                router,
                directory,
                Some("use core::fmt;"),
                Some("use core::fmt; use core::cmp;"),
                &[router],
                &[router],
                true,
                false
            )
            .ok(),
            Some(false)
        );
        for (executable_only, detail) in [
            ("use other::x;", "use (line 1)"),
            ("const LIMIT: u8 = 1;", "const LIMIT (line 1)"),
            ("impl Marker {}", "impl Marker (line 1)"),
        ] {
            assert!(
                matches!(
                    super::classify_source(
                        router,
                        directory,
                        None,
                        Some(executable_only),
                        &[],
                        &[router, plain.as_path()],
                        false,
                        false
                    ),
                    Err(super::FoundationError::UnsupportedDeclaration { details, path })
                        if path == router && details == detail
                ),
                "{executable_only}"
            );
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::absolute_paths,
    reason = "test namespaces identify distinct owners and use explicit paths to their shared adapter"
)]
mod tests {

    mod nominal_bindings {
        use super::super::{BTreeSet, nominal_bindings};

        #[test]
        #[expect(clippy::expect_used, reason = "the declaration fixture is valid Rust")]
        fn binds_root_and_nested_declarations() {
            let input = "struct Outer; mod inner { enum Choice { One } }
                #[cfg(test)] struct Fixture;
                #[cfg(test)] mod tests { struct Hidden; }
                #[cfg(all(test, feature = \"extra\"))] mod proptests { enum Probe {} }
                #[cfg(any(test, feature = \"extra\"))] struct Conditional;";
            let file = verus_syn::parse_str(input).expect("parse declaration fixture");
            let bindings = nominal_bindings(file).expect("parse nominal bindings");
            assert_eq!(
                bindings,
                BTreeSet::from([
                    (Vec::new(), "Outer".into()),
                    (Vec::new(), "Conditional".into()),
                    (vec!["inner".into()], "Choice".into()),
                ]),
            );
        }
    }

    mod introduced_nominal_syntax {
        #[test]
        fn rejects_binding_changes_and_reports_additions() {
            super::super::test_support::nominal_controls("Sample");
        }
    }

    mod bind_verus_wrappers {
        #[test]
        fn binds_the_imported_macro_origin() {
            super::super::test_support::macro_origin("Example");
        }
    }

    mod is_verus_wrapper {
        #[test]
        fn rejects_foreign_macros() {
            super::super::test_support::macro_origin("Observed");
        }
    }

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
            for header in [
                "impl Value {}",
                "impl Contract for Value {}",
                "impl<T, const N: usize> Contract for [T; N] {}",
            ] {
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
                "impl<T> Contract for [T; input()] {}",
            ] {
                assert!(!eligible(header), "{header}");
            }
        }
    }

    /// Each Cargo invocation obeys the same external command authority.
    mod verify_with {
        #[test]
        fn checks_inherited_docs_with_project_lint_levels() {
            super::super::test_support::doc_requests(
                "foundation::tests::verify_with::checks_inherited_docs_with_project_lint_levels",
            );
        }

        #[test]
        fn stops_at_every_command_boundary() {
            super::super::test_support::scoped_commands("one-package");
        }
    }

    /// An admitted package has one known verification mode.
    mod verifier_enabled {
        #[test]
        fn requires_an_explicit_valid_verus_setting() {
            super::super::test_support::verify_metadata("fixture");
        }
    }

    /// Check the applicable toolchain phases on a fresh Cargo package.
    mod verify {
        #[test]
        fn preserves_rustdoc_flag_precedence() {
            for flags in ["", "--cfg\u{1f}active"] {
                super::super::test_support::rustdoc_precedence(flags);
            }
        }

        #[test]
        fn rejects_the_conditionally_hidden_broken_link() {
            super::super::test_support::hidden_doc_link("hidden_doc");
        }
        #[test]
        fn verifies_a_plain_package() {
            super::super::test_support::verify_metadata("example");
            super::super::test_support::verify_plain_package("example");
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
                            false,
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
                            false,
                        )
                        .is_err()
                    );
                }
            }

            /// Rejection is observable through the owner classifier.
            mod visit_attribute {
                #[test]
                fn rejects_unowned_syntax() {
                    for text in [
                        "#[custom] struct DATA;",
                        "#[cfg(any())] struct DATA;",
                        "#[cfg(test)] struct DATA;",
                        "#[cfg(custom_flag)] struct DATA;",
                    ] {
                        assert!(
                            super::super::super::super::classify_rust(
                                std::path::Path::new("src/lib.rs"),
                                std::path::Path::new("src"),
                                None,
                                Some(text),
                                &[],
                                false,
                            )
                            .is_err(),
                            "{text}"
                        );
                    }
                    for allowed in [
                        "struct DATA { #[cfg(feature = \"unicode\")] runs: Option<(char, char)> }",
                        "#[cfg(not(feature = \"verus\"))] struct DATA(u8);",
                    ] {
                        assert!(
                            super::super::super::super::classify_rust(
                                std::path::Path::new("src/lib.rs"),
                                std::path::Path::new("src"),
                                None,
                                Some(allowed),
                                &[],
                                false,
                            )
                            .is_ok(),
                            "{allowed}"
                        );
                    }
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
                            false,
                        )
                        .is_err()
                    );
                }
            }
        }
    }

    /// Recognized project inputs.
    mod classify {
        #[test]
        #[expect(clippy::expect_used, reason = "valid SKILL.md addition must succeed")]
        fn file_kinds_and_deletions() {
            super::super::test_support::file_rules("unregistered-file");
            let skill = std::path::Path::new("SKILL.md");
            super::super::classify(skill, None, Some("unregistered-file"))
                .expect("SKILL.md addition accepted");
            assert!(super::super::classify(skill, Some("unregistered-file"), None).is_err());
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

    /// Ownership of the shared verified/ordinary declaration classifier.
    mod classify_source {
        #[test]
        fn enforces_ordinary_and_verified_declaration_rules() {
            super::super::test_support::nominal_controls("Widget");
            super::super::test_support::rust_rules("Widget", 0);
            super::super::test_support::verified_rules("Range");
            super::super::test_support::routed_module_rules("worker");
        }
    }

    /// Ownership of the verification-only specification path.
    mod classify_verified_rust {
        #[test]
        fn checks_both_ghost_shapes() {
            super::super::test_support::verified_rules("Range");
        }
    }

    /// Cargo target registration.
    mod classify_manifest {
        #[test]
        fn checks_the_target_source_and_verifier() {
            super::super::test_support::manifest_rules("rti");
        }
    }

    /// Formatting, source preservation, and `{:#}` chain rendering for `FoundationError`.
    mod foundation_error {
        mod runner {
            use crate::foundation::FoundationError;
            use std::io;

            #[test]
            fn wraps_error_in_cargo_runner_preserving_message_and_downcast() {
                let err = FoundationError::runner(io::Error::other("cargo failed"));
                assert_eq!(err.to_string(), "cargo failed");
                assert!(matches!(
                    err,
                    FoundationError::CargoRunner(inner)
                        if inner.downcast_ref::<io::Error>().is_some()
                ));
            }
        }

        use super::super::{FoundationError, ParseError};
        use crate::artifacts::ArtifactsError;
        use core::error::Error as _;
        use proc_macro2::Span;
        use std::{io, path::PathBuf};

        #[test]
        #[expect(clippy::expect_used, reason = "malformed fixture must fail parsing")]
        fn preserves_sources_without_duplicating_inner_errors() {
            let toml_err = toml::from_str::<toml::Value>("not = [valid").expect_err("bad toml");
            let expected_toml = toml_err.to_string();
            let manifest_err = FoundationError::from(toml_err);
            assert_eq!(manifest_err.to_string(), expected_toml);
            let manifest_chain = crate::format_error_chain(&manifest_err);
            assert_eq!(manifest_chain, expected_toml);

            let runner_err = FoundationError::runner(io::Error::other("runner halted"));
            assert_eq!(runner_err.to_string(), "runner halted");
            assert!(matches!(
                runner_err,
                FoundationError::CargoRunner(inner)
                    if inner.downcast_ref::<io::Error>().is_some()
            ));

            let meta_source =
                serde_json::from_str::<serde_json::Value>("{").expect_err("bad metadata json");
            let meta_msg = meta_source.to_string();
            let meta_err = FoundationError::InvalidCargoMetadata {
                root: PathBuf::from("repo"),
                source: meta_source,
            };
            assert_eq!(meta_err.to_string(), "invalid cargo metadata for repo");
            assert!(meta_err.source().is_some());
            let meta_chain = crate::format_error_chain(&meta_err);
            assert_eq!(meta_chain.matches(&meta_msg).count(), 1);

            let parse_err = FoundationError::from(ParseError::Conversion(verus_syn::Error::new(
                Span::call_site(),
                "bad verus token",
            )));
            let parse_chain = crate::format_error_chain(&parse_err);
            assert_eq!(
                parse_chain,
                "ordinary Rust conversion failed: bad verus token"
            );
            assert_eq!(parse_chain.matches("bad verus token").count(), 1);

            let artifact_err = FoundationError::from(ArtifactsError::NoCompiledLocalTarget);
            assert_eq!(
                artifact_err.to_string(),
                "Cargo reported no compiled target for this checkout"
            );
        }
    }

    mod is_known_verus_wrapper_path {
        #![expect(
            clippy::expect_used,
            reason = "fixture macro paths are valid Rust paths"
        )]
        use super::super::is_known_verus_wrapper_path;

        #[test]
        fn accepts_all_recognized_verus_wrapper_spellings() {
            for accepted in [
                "verus",
                "r#verus",
                "vstd::prelude::verus",
                "::vstd::prelude::verus",
                "verin::verus",
                "::verin::verus",
            ] {
                let path: verus_syn::Path = verus_syn::parse_str(accepted).expect("parse path");
                assert!(is_known_verus_wrapper_path(&path), "{accepted}");
            }
        }

        #[test]
        fn rejects_unrecognized_macro_paths() {
            for rejected in [
                "verus_other",
                "vstd::verus",
                "crate::verus",
                "super::verus",
                "verin::prelude::verus",
            ] {
                let path: verus_syn::Path = verus_syn::parse_str(rejected).expect("parse path");
                assert!(!is_known_verus_wrapper_path(&path), "{rejected}");
            }
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::absolute_paths,
    reason = "test namespaces identify distinct owners and use explicit paths to their shared adapter"
)]
mod proptests {

    mod nominal_bindings {
        use super::super::{BTreeSet, nominal_bindings};
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(super::super::test_support::property_config(4))]
            #[test]
            #[expect(clippy::expect_used, reason = "generated names always form valid Rust")]
            fn preserves_module_and_declaration_identity(module in "module_[a-z]{1,6}", name in "Item[A-Z]{1,6}") {
                let input = format!("mod {module} {{ struct {name}; enum Choice {{ One }} }}");
                let file = verus_syn::parse_str(&input).expect("parse generated declaration fixture");
                let bindings = nominal_bindings(file).expect("parse nominal bindings");
                prop_assert_eq!(
                    bindings,
                    BTreeSet::from([(vec![module.clone()], name), (vec![module], "Choice".into())]),
                );
            }
        }
    }

    mod introduced_nominal_syntax {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(4))]
            #[test]
            fn preserves_nominal_bindings_and_additions(ident in "Item[A-Z]{1,6}") {
                super::super::test_support::nominal_controls(&ident);
            }
        }
    }

    mod bind_verus_wrappers {
        proptest::proptest! { #![proptest_config(super::super::test_support::property_config(4))] #[test] fn binds_generated_imports(name in "Type[A-Z]{1,6}") {super::super::test_support::macro_origin(&name);} }
    }

    mod is_verus_wrapper {
        proptest::proptest! { #![proptest_config(super::super::test_support::property_config(4))] #[test] fn matches_resolved_origins(name in "Item[A-Z]{1,6}") {super::super::test_support::macro_origin(&name);} }
    }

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
                let const_array = format!("impl<const N: usize> Contract for [{name}; N] {{}}");
                prop_assert!(allowed(&plain));
                prop_assert!(allowed(&positive));
                prop_assert!(allowed(&const_array));
                for forbidden in [format!("impl {name} {{ const N:u8=1; }}"),
                    format!("unsafe impl Contract for {name} {{}}"), format!("impl !Contract for {name} {{}}"),
                    format!("default impl {name} {{}}"), format!("const impl {name} {{}}"),
                    format!("#[custom] impl {name} {{}}"), format!("impl {name}<{{call()}}> {{}}"),
                    format!("impl Contract for [{name}; call()] {{}}")]{
                    prop_assert!(!allowed(&forbidden), "{}", forbidden);
                }
            }
        }
    }

    /// Generated package names must reach the same supervised sequence.
    mod verify_with {
        #[test]
        fn checks_inherited_docs_with_project_lint_levels() {
            super::super::test_support::doc_requests(
                "foundation::proptests::verify_with::checks_inherited_docs_with_project_lint_levels",
            );
        }

        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(3))]
            #[test]
            fn honors_each_command_for_any_package(name in "probe[a-z]{1,9}") {
                super::super::test_support::scoped_commands(&name);
            }
        }
    }

    /// The package name is diagnostic context, independent of its verification mode.
    mod verifier_enabled {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(2))]
            #[test]
            fn flags_invalid_metadata_for_any_package(name in "[a-z]{1,8}") {
                super::super::test_support::verify_metadata(&name);
            }
        }
    }

    /// Check the applicable toolchain phases on a fresh Cargo package.
    mod verify {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(8))]
            #[test]
            fn keeps_encoded_flags_authoritative(name in "[a-z]{1,8}") {
                let flags = if name.len() == 1 { String::new() } else { format!("--cfg\u{1f}{name}") };
                super::super::test_support::rustdoc_precedence(&flags);
            }
        }
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(2))]
            #[test]
            fn keeps_the_project_lint_on_generated_library_sources(name in "hidden[a-z]{1,7}") {
                super::super::test_support::hidden_doc_link(&name);
            }
        }
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(2))]
            #[test]
            fn phases_are_independent_of_package_name(name in "probe[a-z]{1,9}") {
                super::super::test_support::verify_metadata(&name);
                super::super::test_support::verify_plain_package(&name);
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
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"),None,Some(&text),&[],false).is_err());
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
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"),None,Some(&text),&[],false).is_err());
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
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"),None,Some(&text),&[],false).is_err());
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
                        assert!(super::super::super::super::classify_rust(std::path::Path::new("src/lib.rs"), std::path::Path::new("src"),None,Some(&text),&[],false).is_err());
                    }
                }
            }
        }
    }

    /// Registered paths are independent of nearby file names.
    mod classify {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(24))]
            #[test]
            #[expect(clippy::expect_used, reason = "valid SKILL.md addition must succeed")]
            fn file_identity(word in "other[a-z]{1,10}") {
                super::super::test_support::file_rules(&word);
                let skill = std::path::Path::new("SKILL.md");
                super::super::classify(skill, None, Some(&word))
                    .expect("SKILL.md addition accepted");
                assert!(super::super::classify(skill, Some(&word), None).is_err());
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

    /// Shared declaration classification preserves both ordinary and verified rules.
    mod classify_source {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(16))]
            #[test]
            fn preserves_ordinary_and_verified_rules(ident in "T[a-z]{1,8}", number in proptest::num::u8::ANY) {
                super::super::test_support::nominal_controls(&ident);
                super::super::test_support::rust_rules(&ident, number);
                super::super::test_support::verified_rules(&ident);
                super::super::test_support::routed_module_rules(&ident);
            }
        }
    }

    /// Renamed verified owners obey the same specification scope.
    mod classify_verified_rust {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(16))]
            #[test]
            fn preserves_the_owner(name in "Owner[a-z]{0,8}") {
                super::super::test_support::verified_rules(&name);
            }
        }
    }

    /// Only the matching selected path may register a new Cargo binary.
    mod classify_manifest {
        proptest::proptest! {
            #![proptest_config(super::super::test_support::property_config(24))]
            #[test]
            fn target_identity(name in "tool[a-z]{1,10}") {
                super::super::test_support::manifest_rules(&name);
            }
        }
    }

    mod foundation_error {
        mod runner {
            use crate::foundation::FoundationError;
            use proptest::prelude::*;
            use std::io;

            proptest! {
                #![proptest_config(crate::foundation::test_support::property_config(16))]
                #[test]
                fn preserves_arbitrary_error_messages(message in "[a-z0-9 _:-]{1,32}") {
                    let err = FoundationError::runner(io::Error::other(message.clone()));
                    prop_assert_eq!(err.to_string(), message);
                    prop_assert!(matches!(
                        err,
                        FoundationError::CargoRunner(inner)
                            if inner.downcast_ref::<io::Error>().is_some()
                    ));
                }
            }
        }
    }

    mod is_known_verus_wrapper_path {
        #![expect(
            clippy::expect_used,
            reason = "prefixed lowercase segments never collide with Rust keywords"
        )]
        use crate::foundation::is_known_verus_wrapper_path;
        use proptest::prelude::*;

        proptest! {
            #![proptest_config(crate::foundation::test_support::property_config(24))]
            #[test]
            fn accepts_every_recognized_wrapper_and_rejects_prefixed_unrecognized_paths(
                prefix in "m_[a-z]{1,8}",
                leaf in "n_[a-z]{1,8}",
            ) {
                for known in [
                    "verus",
                    "r#verus",
                    "vstd::prelude::verus",
                    "::vstd::prelude::verus",
                    "verin::verus",
                    "::verin::verus",
                ] {
                    let valid_path: verus_syn::Path =
                        verus_syn::parse_str(known).expect("known wrapper path");
                    prop_assert!(is_known_verus_wrapper_path(&valid_path));
                }

                let unknown_qualified = format!("{prefix}::{leaf}");
                let unknown_path: verus_syn::Path =
                    verus_syn::parse_str(&unknown_qualified).expect("valid non-keyword path");
                prop_assert!(!is_known_verus_wrapper_path(&unknown_path));
            }
        }
    }
}
