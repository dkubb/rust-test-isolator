//! Index executable definitions, named suites and declaration-only projections.

use super::alloc::collections::{BTreeMap, BTreeSet};
use super::{FunctionIdentity, SelectionError, TestPrefix, TestPrefixError};
use crate::FunctionSpan;
use crate::foundation::is_verus_wrapper;
use crate::parser::parse_file;
use crate::workspace::graph::{configured_for_tests, configured_inactive_on_host, is_test_module};
use core::{fmt::Write as _, mem};

use proc_macro2::Span;
use quote::ToTokens;
use verus_syn::visit::{Visit, visit_expr};
use verus_syn::{
    Attribute, FnMode, GenericArgument, ImplItem, Item, ItemImpl, ItemTrait, Path, PathArguments,
    Signature, TraitItem, Type, TypePath, Visibility, spanned::Spanned as _,
};

/// Parsed function together with the source and test ownership needed for selection.
#[derive(Debug)]
#[expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "only the parent selector consumes these fields"
)]
pub(super) struct Definition {
    /// Owner components inside the unit or property test namespace.
    pub(super) contract: Vec<String>,
    /// Source representation compared between revisions.
    pub(super) fingerprint: String,
    /// Path of the production module from the target root.
    pub(super) module: Vec<String>,
    /// Identifier reported by mutation tools.
    pub(super) name: String,
    /// Whether this function is a compiler-only `#[proc_macro*]` entry shim.
    pub(super) proc_macro: bool,
    /// Whether this function may own named test modules.
    pub(super) public: bool,
    /// Byte range at which the complete declaration appears.
    pub(super) span: FunctionSpan,
    /// Whether the function was declared inside a Verus macro.
    pub(super) verus: bool,
}

/// An existing test module and its production namespace.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SuiteKey {
    /// Unit or property module identifier.
    class: String,
    /// Path of the production module from the target root.
    module: Vec<String>,
    /// Nested path inside the test class.
    owner: Vec<String>,
}

/// Parsed inventory for one revision of one source file.
#[derive(Debug, Default)]
#[expect(
    clippy::field_scoped_visibility_modifiers,
    reason = "only the parent selector consumes these fields"
)]
pub(super) struct Index {
    /// Parseable source remaining after executable and suite removal.
    pub(super) declarations: String,
    /// Executable definitions keyed by qualified identity.
    pub(super) functions: BTreeMap<FunctionIdentity, Definition>,
    /// Existing suite modules, including empty ones, and their direct content.
    pub(super) suites: BTreeMap<SuiteKey, String>,
}

/// Unwrapped impl target used to derive canonical test-namespace components.
enum SelfTarget {
    /// Fixed-size array `[T; N]`.
    Array(Box<Type>),
    /// Nominal path `Foo<...>` (possibly behind `&` / `&mut`).
    Path(Path),
    /// Dynamically sized slice `[T]`.
    Slice(Box<Type>),
    /// Tuple `(A, B, ...)` or unit `()`.
    Tuple(Vec<Type>),
}

/// The actual syntax supplying an associated method's identity and test namespace.
struct Owner {
    /// Type parameter identifiers declared on the enclosing impl header.
    impl_params: BTreeSet<String>,
    /// The unwrapped target of `self_ty` used for test-namespace projection.
    self_target: SelfTarget,
    /// The exact target type written after for, or after impl for an inherent method.
    self_ty: Type,
    /// The implemented trait, absent for inherent methods.
    trait_path: Option<Path>,
}

impl Definition {
    /// Render the validated namespace immediately above this owner's concrete test names.
    pub(super) fn prefix(&self, suite: &str) -> Result<TestPrefix, TestPrefixError> {
        let mut path = self.module.clone();
        path.push(suite.to_owned());
        path.extend(self.contract.iter().cloned());
        TestPrefix::from_segments(&path)
    }
}

impl SuiteKey {
    /// Return the unit or property test module identifier for this suite.
    #[must_use]
    #[inline]
    pub const fn class(&self) -> &str {
        self.class.as_str()
    }

    /// Render a full module name for discovery diagnostics.
    pub(super) fn label(&self) -> String {
        let mut path = self.module.clone();
        path.push(self.class.clone());
        path.extend(self.owner.iter().cloned());
        path.join("::")
    }

    /// Return the production module path from the target root.
    #[must_use]
    #[inline]
    pub fn module(&self) -> &[String] {
        &self.module
    }

    /// Construct a test suite key from its production module path, suite class, and nested owner path.
    #[must_use]
    #[inline]
    pub const fn new(module: Vec<String>, class: String, owner: Vec<String>) -> Self {
        Self {
            class,
            module,
            owner,
        }
    }

    /// Return the nested owner path inside the test suite class.
    #[must_use]
    #[inline]
    pub fn owner(&self) -> &[String] {
        &self.owner
    }
}

impl Owner {
    /// Extract namespace components from a trait carrier type, supporting paths, references, slices, arrays, and tuples.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unsupported type syntax has no test owner"
    )]
    fn carrier_components(ty: &Type) -> Option<Vec<String>> {
        match ty {
            Type::Path(carrier) if carrier.qself.is_none() => Some(path_components(&carrier.path)),
            Type::Reference(reference) => Self::carrier_components(&reference.elem),
            Type::Group(group) => Self::carrier_components(&group.elem),
            Type::Paren(paren) => Self::carrier_components(&paren.elem),
            Type::Slice(slice) => Self::carrier_components(&slice.elem),
            Type::Array(array) => {
                let mut parts = vec!["array".to_owned()];
                parts.extend(Self::carrier_components(&array.elem)?);
                Some(parts)
            }
            Type::Tuple(tuple) => {
                if tuple.elems.is_empty() {
                    return Some(vec!["unit".to_owned()]);
                }
                let mut parts = vec![format!("tuple_{}", tuple.elems.len())];
                for elem in &tuple.elems {
                    parts.extend(Self::carrier_components(elem)?);
                }
                Some(parts)
            }
            _ => None,
        }
    }

    /// Project every namespace component from the same type and trait used in the identity.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unsupported type syntax has no test owner"
    )]
    fn contract(&self, name: &str) -> Result<Vec<String>, SelectionError> {
        let mut contract = self.self_contract_components()?;
        let Some(path) = &self.trait_path else {
            contract.push(name.to_owned());
            return Ok(contract);
        };
        let components = path_components(path);
        let prefix = components
            .split_last()
            .filter(|(last, _)| *last == name)
            .map_or(components.as_slice(), |(_, earlier)| earlier);
        contract.extend_from_slice(prefix);
        contract.push(name.to_owned());
        for segment in &path.segments {
            match &segment.arguments {
                PathArguments::None => {}
                PathArguments::AngleBracketed(args) => {
                    for argument in &args.args {
                        match argument {
                            GenericArgument::Type(carrier) => {
                                let Some(parts) = Self::carrier_components(carrier) else {
                                    return Err(SelectionError::UnsupportedTraitCarrier {
                                        line: argument.span().start().line,
                                        tokens: tokens(argument),
                                    });
                                };
                                contract.extend(parts);
                            }
                            GenericArgument::Lifetime(_) => {}
                            _ => {
                                return Err(SelectionError::UnsupportedTraitCarrier {
                                    line: argument.span().start().line,
                                    tokens: tokens(argument),
                                });
                            }
                        }
                    }
                }
                PathArguments::Parenthesized(_) => {
                    return Err(SelectionError::UnsupportedTraitOwner {
                        line: path.span().start().line,
                        tokens: tokens(path),
                    });
                }
            }
        }
        Ok(contract)
    }

    /// An impl method has a canonical owner for nominal paths, references, arrays, slices, and tuples.
    fn from_impl(item: ItemImpl) -> Result<Self, SelectionError> {
        use verus_syn::{GenericParam, ext::IdentExt as _};
        let Some(self_target) = Self::unwrap_self_target(&item.self_ty) else {
            return Err(SelectionError::UnsupportedImplOwner {
                line: item.self_ty.span().start().line,
                tokens: tokens(&item.self_ty),
            });
        };
        let impl_params = item
            .generics
            .params
            .iter()
            .filter_map(|param| match param {
                GenericParam::Type(ty) => Some(ty.ident.unraw().to_string()),
                GenericParam::Const(constant) => Some(constant.ident.unraw().to_string()),
                GenericParam::Lifetime(_) => None,
            })
            .collect();
        Ok(Self {
            impl_params,
            self_target,
            self_ty: *item.self_ty,
            trait_path: item.trait_.map(|(_, path, _)| path),
        })
    }

    /// A trait default method has the trait's nominal path as its owner.
    fn from_trait(item: &ItemTrait) -> Self {
        let self_path = Path::from(item.ident.clone());
        let self_ty = Type::Path(TypePath {
            qself: None,
            path: self_path.clone(),
        });
        Self {
            impl_params: BTreeSet::new(),
            self_target: SelfTarget::Path(self_path),
            self_ty,
            trait_path: None,
        }
    }

    /// Render the source identity from the actual owner syntax.
    fn identity(&self) -> String {
        let self_type = tokens(&self.self_ty);
        match &self.trait_path {
            Some(path) => format!("<{self_type} as {}>", tokens(path)),
            None => self_type,
        }
    }

    /// Project the owner-type prefix of a test contract before trait and method names.
    fn self_contract_components(&self) -> Result<Vec<String>, SelectionError> {
        match &self.self_target {
            SelfTarget::Path(path) => {
                let mut contract = path_components(path);
                for segment in &path.segments {
                    if let PathArguments::AngleBracketed(args) = &segment.arguments {
                        for argument in &args.args {
                            if let GenericArgument::Type(specialization) = argument {
                                contract.extend(Self::specialization_components(
                                    specialization,
                                    &self.impl_params,
                                )?);
                            }
                        }
                    }
                }
                Ok(contract)
            }
            SelfTarget::Array(elem) => {
                let mut contract = vec!["array".to_owned()];
                contract.extend(Self::specialization_components(elem, &self.impl_params)?);
                Ok(contract)
            }
            SelfTarget::Slice(elem) => {
                let mut contract = vec!["slice".to_owned()];
                contract.extend(Self::specialization_components(elem, &self.impl_params)?);
                Ok(contract)
            }
            SelfTarget::Tuple(elems) => {
                if elems.is_empty() {
                    return Ok(vec!["unit".to_owned()]);
                }
                let mut contract = vec![format!("tuple_{}", elems.len())];
                for elem in elems {
                    contract.extend(Self::specialization_components(elem, &self.impl_params)?);
                }
                Ok(contract)
            }
        }
    }

    /// Extract concrete nominal components from a generic specialization argument on `Self`.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unsupported specialization syntax has no test owner"
    )]
    fn specialization_components(
        ty: &Type,
        impl_params: &BTreeSet<String>,
    ) -> Result<Vec<String>, SelectionError> {
        use verus_syn::ext::IdentExt as _;
        match ty {
            Type::Path(carrier) if carrier.qself.is_none() => {
                if carrier
                    .path
                    .get_ident()
                    .is_some_and(|ident| impl_params.contains(&ident.unraw().to_string()))
                {
                    return Ok(Vec::new());
                }
                let mut parts = path_components(&carrier.path);
                for segment in &carrier.path.segments {
                    if let PathArguments::AngleBracketed(args) = &segment.arguments {
                        for argument in &args.args {
                            if let GenericArgument::Type(nested) = argument {
                                parts.extend(Self::specialization_components(nested, impl_params)?);
                            }
                        }
                    }
                }
                Ok(parts)
            }
            Type::Reference(reference) => {
                Self::specialization_components(&reference.elem, impl_params)
            }
            Type::Group(group) => Self::specialization_components(&group.elem, impl_params),
            Type::Paren(paren) => Self::specialization_components(&paren.elem, impl_params),
            Type::Array(array) => {
                let mut parts = vec!["array".to_owned()];
                parts.extend(Self::specialization_components(&array.elem, impl_params)?);
                Ok(parts)
            }
            Type::Slice(slice) => Self::specialization_components(&slice.elem, impl_params),
            Type::Tuple(tuple) => {
                if tuple.elems.is_empty() {
                    return Ok(vec!["unit".to_owned()]);
                }
                let mut parts = Vec::new();
                for element in &tuple.elems {
                    parts.extend(Self::specialization_components(element, impl_params)?);
                }
                Ok(parts)
            }
            _ => Err(SelectionError::UnsupportedImplSpecialization {
                line: ty.span().start().line,
                tokens: tokens(ty),
            }),
        }
    }

    /// Unwrap reference indirection on an impl target to its canonical owner target.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unsupported impl target syntax has no test owner"
    )]
    fn unwrap_self_target(ty: &Type) -> Option<SelfTarget> {
        match ty {
            Type::Path(path) if path.qself.is_none() => Some(SelfTarget::Path(path.path.clone())),
            Type::Reference(reference) => Self::unwrap_self_target(&reference.elem),
            Type::Group(group) => Self::unwrap_self_target(&group.elem),
            Type::Paren(paren) => Self::unwrap_self_target(&paren.elem),
            Type::Array(array) => Some(SelfTarget::Array(array.elem.clone())),
            Type::Slice(slice) => Some(SelfTarget::Slice(slice.elem.clone())),
            Type::Tuple(tuple) => Some(SelfTarget::Tuple(tuple.elems.iter().cloned().collect())),
            _ => None,
        }
    }
}

impl Index {
    /// Index an already parsed file, optionally populated with external test modules.
    pub(super) fn from_source(
        module: &[String],
        source: &str,
        parsed: verus_syn::File,
    ) -> Result<Self, SelectionError> {
        let mut index = Self::default();
        let attrs = attr_tokens(&parsed.attrs);
        let mut decl = parsed.clone();
        decl.items = residual(decl.items)?;
        index.declarations = decl.shebang.as_ref().map_or_else(
            || tokens(&decl),
            |shebang| format!("{shebang}\n{}", tokens(&decl)),
        );
        // Both parsers strip the byte-order mark and shebang before assigning spans.
        // Read raw tokens in those coordinates, then publish offsets in the original file.
        let without_bom = source.strip_prefix('\u{feff}').unwrap_or(source);
        let body = without_bom
            .strip_prefix(parsed.shebang.as_deref().unwrap_or_default())
            .ok_or(SelectionError::ShebangMismatch)?;
        index.items(module, parsed.items, false, &attrs, body)?;
        let prefix = source.len().abs_diff(body.len());
        if prefix != 0 {
            for function in index.functions.values_mut() {
                function.span = function
                    .span
                    .shift(prefix)
                    .ok_or(SelectionError::InvalidFunctionSpan)?;
            }
        }
        Ok(index)
    }

    /// Record one declaration with working-tree byte coordinates and ownership.
    #[expect(
        clippy::too_many_arguments,
        reason = "all inputs describe the source declaration and its lexical context"
    )]
    fn function(
        &mut self,
        module: &[String],
        owner: Option<&Owner>,
        attrs: &[Attribute],
        sig: &Signature,
        body: &verus_syn::Block,
        vis: &Visibility,
        span: Span,
        syntax: proc_macro2::TokenStream,
        context: &str,
        source: &str,
        verus: bool,
    ) -> Result<(), SelectionError> {
        let name = sig.ident.to_string().trim_start_matches("r#").to_owned();
        let mut path = module.to_vec();
        path.extend(owner.map(Owner::identity));
        path.push(name.clone());
        let raw_identity = path.join("::");
        let identity = FunctionIdentity::try_new(raw_identity.clone()).map_err(|err| {
            SelectionError::InvalidFunctionIdentity {
                identity: raw_identity.clone(),
                source: err,
            }
        })?;
        let range = span.byte_range();
        let function_span = FunctionSpan::new(range.start, range.end).ok_or_else(|| {
            SelectionError::InvalidSourceRange {
                identity: raw_identity.clone(),
            }
        })?;
        let raw = source
            .get(range)
            .ok_or_else(|| SelectionError::InvalidSourceRange {
                identity: raw_identity.clone(),
            })?;
        let text = syntax.to_string();
        let (uses_macro, uses_location_macro) = if text.contains('!') {
            classify_macros(syntax)
        } else {
            (false, false)
        };
        let mut calls = CallSites::default();
        calls.visit_signature(sig);
        calls.visit_block(body);
        let preserve_source = uses_macro || calls.implicit;
        let spelling = if preserve_source { raw } else { &text };
        let mut fingerprint = format!("{context} {spelling}");
        let fn_start = span.start();
        if uses_location_macro {
            write!(fingerprint, " {}:{}", fn_start.line, fn_start.column)?;
        }
        // Record call positions relative to the enclosing function so edits earlier in the file
        // do not falsely select unchanged functions below them while intra-function edits still do.
        for site in calls.positions {
            write!(
                fingerprint,
                " call@{}:{}",
                site.line.abs_diff(fn_start.line),
                site.column
            )?;
        }
        let value = Definition {
            module: module.to_vec(),
            contract: owner.map_or_else(
                || Ok(vec![name.clone()]),
                |associated| associated.contract(&name),
            )?,
            name,
            proc_macro: proc_macro_entry(attrs),
            span: function_span,
            fingerprint,
            public: super::visibility::owns_tests(vis, module)
                || owner.is_some_and(|associated| associated.trait_path.is_some()),
            verus,
        };
        if self.functions.insert(identity, value).is_some() {
            return Err(SelectionError::AmbiguousSourceDeclaration {
                identity: raw_identity,
            });
        }
        Ok(())
    }

    /// Index all active executable methods declared in one `impl` block.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only executable impl methods are indexed"
    )]
    fn impl_block(
        &mut self,
        module: &[String],
        mut item: ItemImpl,
        verus: bool,
        context: &str,
        source: &str,
    ) -> Result<(), SelectionError> {
        let mut methods = mem::take(&mut item.items)
            .into_iter()
            .filter_map(|member| match member {
                ImplItem::Fn(method) if executable(&method.sig) && !excluded(&method.attrs) => {
                    Some(method)
                }
                _ => None,
            })
            .peekable();
        if methods.peek().is_none() {
            return Ok(());
        }
        item.attrs.retain(|attr| !is_plain_doc_attr(attr));
        let header = format!("{context} {}", tokens(&item));
        let owner = Owner::from_impl(item)?;
        for function in methods {
            self.function(
                module,
                Some(&owner),
                &function.attrs,
                &function.sig,
                &function.block,
                &function.vis,
                function.span(),
                function.to_token_stream(),
                &header,
                source,
                verus,
            )?;
        }
        Ok(())
    }

    /// Descend through declaration containers and dispatch executable and test items.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unselected syntax stays outside executable discovery"
    )]
    fn items(
        &mut self,
        module: &[String],
        items: Vec<Item>,
        verus: bool,
        context: &str,
        source: &str,
    ) -> Result<(), SelectionError> {
        let unexpanded_macro = has_unexpanded_macro(&items);
        for declaration in items {
            match declaration {
                Item::Fn(function) if executable(&function.sig) && !excluded(&function.attrs) => {
                    self.function(
                        module,
                        None,
                        &function.attrs,
                        &function.sig,
                        &function.block,
                        &function.vis,
                        function.span(),
                        function.to_token_stream(),
                        context,
                        source,
                        verus,
                    )?;
                }
                Item::Macro(item) if is_verus_wrapper(&item) => {
                    let parsed = verus_syn::parse2::<verus_syn::File>(item.mac.tokens.clone())
                        .map_err(SelectionError::VerusMacroParse)?;
                    let header = format!(
                        "{} {} {}",
                        attr_tokens(&item.attrs),
                        tokens(&item.mac.path),
                        attr_tokens(&parsed.attrs)
                    );
                    self.items(
                        module,
                        parsed.items,
                        true,
                        &format!("{context} {header}"),
                        source,
                    )?;
                }
                Item::Macro(item) => check_unbound_verus_wrapper(&item, unexpanded_macro)?,
                Item::Mod(mut item) if item.content.is_some() => {
                    use verus_syn::ext::IdentExt as _;
                    item.ident = item.ident.unraw();
                    let name = item.ident.to_string();
                    let (_, body) = item
                        .content
                        .as_mut()
                        .ok_or(SelectionError::MissingModuleBody)?;
                    let contents = mem::take(body);
                    item.attrs.retain(|attr| !is_plain_doc_attr(attr));
                    let header = tokens(&item);
                    if is_test_module(&item) {
                        self.suite(module, &name, &[], &format!("{context} {header}"), contents)?;
                        continue;
                    }
                    if !excluded(&item.attrs) {
                        let mut nested = module.to_vec();
                        nested.push(name);
                        self.items(
                            &nested,
                            contents,
                            verus,
                            &format!("{context} {header}"),
                            source,
                        )?;
                    }
                }
                Item::Impl(item) if !excluded(&item.attrs) => {
                    self.impl_block(module, item, verus, context, source)?;
                }
                Item::Trait(item) if !excluded(&item.attrs) => {
                    self.trait_block(module, item, verus, context, source)?;
                }
                Item::Mod(external) if is_test_module(&external) => {
                    return Err(SelectionError::OutOfLineModule {
                        name: external.ident.to_string(),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Index source without expanding arbitrary user macros or executing build code.
    pub(super) fn parse(module: &[String], source: &str) -> Result<Self, SelectionError> {
        let parsed = parse_file(source)?;
        Self::from_source(module, source, parsed)
    }

    /// Record each named test module separately from the bodies of its child modules.
    fn suite(
        &mut self,
        module: &[String],
        class: &str,
        owner: &[String],
        header: &str,
        items: Vec<Item>,
    ) -> Result<(), SelectionError> {
        let mut direct = header.to_owned();
        let mut supplies_tests = items.is_empty() || class == "test_support";
        for item in items {
            if class == "test_support" {
                direct.push_str(&tokens(&item));
            } else if let Item::Mod(mut child) = item {
                let (_, body) =
                    child
                        .content
                        .as_mut()
                        .ok_or_else(|| SelectionError::OutOfLineTestModule {
                            name: child.ident.to_string(),
                        })?;
                let contents = mem::take(body);
                let mut nested = owner.to_vec();
                nested.push(child.ident.to_string().trim_start_matches("r#").to_owned());
                self.suite(
                    module,
                    class,
                    &nested,
                    &format!("{header} {}", tokens(&child)),
                    contents,
                )?;
            } else {
                supplies_tests = true;
                direct.push_str(&tokens(&item));
            }
        }
        if !supplies_tests {
            return Ok(());
        }
        let key = SuiteKey {
            module: module.to_vec(),
            class: class.to_owned(),
            owner: owner.to_vec(),
        };
        let label = key.label();
        if self.suites.insert(key, direct).is_some() {
            return Err(SelectionError::AmbiguousTestModule { label });
        }
        Ok(())
    }

    /// Index executable default methods declared inside one `trait` block.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "only executable trait default methods are indexed"
    )]
    fn trait_block(
        &mut self,
        module: &[String],
        mut item: ItemTrait,
        verus: bool,
        context: &str,
        source: &str,
    ) -> Result<(), SelectionError> {
        let mut methods = mem::take(&mut item.items)
            .into_iter()
            .filter_map(|member| match member {
                TraitItem::Fn(method)
                    if method.default.is_some()
                        && executable(&method.sig)
                        && !excluded(&method.attrs) =>
                {
                    Some(method)
                }
                _ => None,
            })
            .peekable();
        if methods.peek().is_none() {
            return Ok(());
        }
        item.attrs.retain(|attr| !is_plain_doc_attr(attr));
        let header = format!("{context} {}", tokens(&item));
        let owner = Owner::from_trait(&item);
        for method in methods {
            let Some(body) = method.default.as_ref() else {
                continue;
            };
            self.function(
                module,
                Some(&owner),
                &method.attrs,
                &method.sig,
                body,
                &item.vis,
                method.span(),
                method.to_token_stream(),
                &header,
                source,
                verus,
            )?;
        }
        Ok(())
    }
}

/// Rust passes the call expression's location to functions and methods marked `track_caller`.
#[derive(Default)]
struct CallSites {
    /// Desugared trait calls require the original source positions throughout a compound expression.
    implicit: bool,
    /// Exact locations for explicit calls and potential coercions of path expressions.
    positions: Vec<proc_macro2::LineColumn>,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "the syntax visitor only records call expressions"
)]
impl<'ast> Visit<'ast> for CallSites {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "expressions outside the selected forms use the default visitor"
    )]
    fn visit_expr(&mut self, i: &'ast verus_syn::Expr) {
        use verus_syn::Expr;
        match i {
            Expr::Call(call) => self.positions.push(call.func.span().start()),
            Expr::MethodCall(call) => self.positions.push(call.method.span().start()),
            Expr::Path(value) => self.positions.push(value.span().start()),
            Expr::Lit(_) => {}
            _ => self.implicit = true,
        }
        visit_expr(self, i);
    }
}

/// Pure macros whose expansion does not depend on the enclosing file line or column.
fn is_location_independent_macro(name: &str) -> bool {
    matches!(
        name,
        "Token"
            | "cfg"
            | "concat"
            | "env"
            | "format"
            | "format_args"
            | "format_ident"
            | "include_bytes"
            | "include_str"
            | "matches"
            | "option_env"
            | "parse_quote"
            | "parse_quote_spanned"
            | "quote"
            | "quote_spanned"
            | "stringify"
            | "vec"
            | "write"
            | "writeln"
    )
}

/// Rust keywords that can precede unary `!` on a parenthesized or block expression (`if !(x)`).
fn is_unary_not_keyword(name: &str) -> bool {
    matches!(
        name,
        "as" | "await"
            | "box"
            | "break"
            | "else"
            | "if"
            | "in"
            | "let"
            | "match"
            | "return"
            | "while"
            | "yield"
    )
}

/// Classify whether a token stream invokes any macro and whether any macro may inspect file line/column.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only macro invocation tokens require a match"
)]
fn classify_macros(stream: proc_macro2::TokenStream) -> (bool, bool) {
    use proc_macro2::TokenTree;
    let mut any_macro = false;
    let mut location_macro = false;
    let mut tokens = stream.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Group(group) => {
                let (nested_any, nested_loc) = classify_macros(group.stream());
                any_macro |= nested_any;
                location_macro |= nested_loc;
            }
            TokenTree::Ident(ident)
                if tokens
                    .next_if(|next| matches!(next, TokenTree::Punct(mark) if mark.as_char() == '!'))
                    .is_some()
                    && matches!(tokens.peek(), Some(TokenTree::Group(_))) =>
            {
                let name = ident.to_string();
                if is_unary_not_keyword(&name) {
                    if let Some(TokenTree::Group(group)) = tokens.next() {
                        let (nested_any, nested_loc) = classify_macros(group.stream());
                        any_macro |= nested_any;
                        location_macro |= nested_loc;
                    }
                    continue;
                }
                any_macro = true;
                if !is_location_independent_macro(&name) {
                    location_macro = true;
                }
                if let Some(TokenTree::Group(group)) = tokens.next() {
                    let (_, nested_loc) = classify_macros(group.stream());
                    location_macro |= nested_loc;
                }
            }
            _ => {}
        }
        if any_macro && location_macro {
            break;
        }
    }
    (any_macro, location_macro)
}

/// Produce a token-level representation retaining identifier and literal values.
fn tokens<T>(value: &T) -> String
where
    T: ToTokens,
{
    value.to_token_stream().to_string()
}

/// Return whether an attribute is a plain string doc comment (`//! ...` or `/// ...`).
fn is_plain_doc_attr(attr: &Attribute) -> bool {
    matches!(
        &attr.meta,
        verus_syn::Meta::NameValue(named)
            if named.path.is_ident("doc")
                && matches!(
                    &named.value,
                    verus_syn::Expr::Lit(literal)
                        if literal.attrs.is_empty()
                            && matches!(literal.lit, verus_syn::Lit::Str(_))
                )
    )
}

/// Render non-doc attributes in source order.
fn attr_tokens(attrs: &[Attribute]) -> String {
    attrs
        .iter()
        .filter(|attr| !is_plain_doc_attr(attr))
        .map(tokens)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Project a Rust path into lexical test-module names, omitting path-resolution keywords
/// and collapsing adjacent duplicate module/type segments (e.g. `syn::visit_mut::VisitMut`).
fn path_components(path: &Path) -> Vec<String> {
    let mut parts: Vec<String> = path
        .segments
        .iter()
        .map(|segment| snake(&segment.ident.to_string()))
        .filter(|segment| !matches!(segment.as_str(), "crate" | "super" | "self"))
        .collect();
    parts.dedup();
    parts
}

/// Split capitalized words and acronyms at the existing RTI identifier boundaries.
fn snake(name: &str) -> String {
    let letters: Vec<_> = name.trim_start_matches("r#").chars().collect();
    let mut word = String::new();
    let mut previous: Option<char> = None;
    for (position, &letter) in letters.iter().enumerate() {
        let next_lower = letters
            .get(position.wrapping_add(1))
            .is_some_and(char::is_ascii_lowercase);
        if letter.is_ascii_uppercase()
            && previous.is_some_and(|prev| {
                prev.is_ascii_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_ascii_uppercase() && next_lower)
            })
        {
            word.push('_');
        }
        word.push(letter.to_ascii_lowercase());
        previous = Some(letter);
    }
    word
}

/// Identify runtime functions, excluding proof and specification definitions.
const fn executable(sig: &Signature) -> bool {
    matches!(sig.mode, FnMode::Exec(_) | FnMode::Default)
}

/// Test-only definitions outside a named suite remain visible for declaration qualification.
fn test_only(attrs: &[Attribute]) -> bool {
    use verus_syn::ext::IdentExt as _;
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|last| last.ident.unraw() == "test")
            || configured_for_tests(attr)
    })
}

/// Whether an item is excluded from active `--all-features` host production discovery.
pub(super) fn excluded(attrs: &[Attribute]) -> bool {
    test_only(attrs)
        || inactive_under_all_features(attrs)
        || attrs.iter().any(configured_inactive_on_host)
}

/// Compiler-only procedural macro entry shims cannot execute under `cargo test --lib`.
fn proc_macro_entry(attrs: &[Attribute]) -> bool {
    use verus_syn::ext::IdentExt as _;
    attrs.iter().any(|attr| {
        attr.path().segments.last().is_some_and(|last| {
            matches!(
                last.ident.unraw().to_string().as_str(),
                "proc_macro" | "proc_macro_attribute" | "proc_macro_derive"
            )
        })
    })
}

/// Items gated by `#[cfg(not(feature = "..."))]` are inactive under `--all-features`.
fn inactive_under_all_features(attrs: &[Attribute]) -> bool {
    use verus_syn::Meta;
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr.parse_args::<Meta>().is_ok_and(|meta| match meta {
                Meta::List(list) if list.path.is_ident("not") => {
                    list.parse_args::<Meta>().is_ok_and(
                        |inner| matches!(inner, Meta::NameValue(nv) if nv.path.is_ident("feature")),
                    )
                }
                Meta::List(_) | Meta::NameValue(_) | Meta::Path(_) => false,
            })
    })
}

/// Detect whether this module invokes a non-Verus macro that prevents binding bare `verus!`.
fn has_unexpanded_macro(items: &[Item]) -> bool {
    use crate::foundation::is_known_verus_wrapper_path;
    items.iter().any(|item| {
        matches!(
            item,
            Item::Macro(mac) if mac.ident.is_none() && !is_known_verus_wrapper_path(&mac.mac.path)
        )
    })
}

/// Fail loudly rather than silently dropping a malformed or macro-shadowed Verus wrapper.
fn check_unbound_verus_wrapper(
    item: &verus_syn::ItemMacro,
    unexpanded_macro: bool,
) -> Result<(), SelectionError> {
    use crate::foundation::is_known_verus_wrapper_path;
    if !item.attrs.is_empty() || item.ident.is_some() {
        return Ok(());
    }
    if !is_known_verus_wrapper_path(&item.mac.path) {
        return Ok(());
    }
    let path = tokens(&item.mac.path);
    if let Err(error) = verus_syn::parse2::<verus_syn::File>(item.mac.tokens.clone()) {
        return Err(SelectionError::VerusMacroParse(error));
    }
    if unexpanded_macro {
        return Err(SelectionError::UnboundVerusWrapper { path });
    }
    Ok(())
}

/// Preserve the declarations the executable selector did not independently qualify.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "unhandled syntax stays in the declaration projection"
)]
fn residual(items: Vec<Item>) -> Result<Vec<Item>, SelectionError> {
    use crate::foundation::{covered_impl_header, is_verus_wrapper};
    let mut remaining = Vec::new();
    for mut item in items {
        match &mut item {
            Item::Fn(function) if executable(&function.sig) && !excluded(&function.attrs) => {
                continue;
            }
            Item::Impl(block) if !excluded(&block.attrs) => {
                let had_members = !block.items.is_empty();
                block.items.retain(
                    |member| !matches!(member, ImplItem::Fn(method) if executable(&method.sig) && !excluded(&method.attrs)),
                );
                if had_members && block.trait_.is_some() && covered_impl_header(block) {
                    continue;
                }
            }
            Item::Mod(module) if is_test_module(module) => continue,
            Item::Mod(module) if !excluded(&module.attrs) => {
                use verus_syn::ext::IdentExt as _;
                let original = module.ident.unraw();
                if module
                    .ident
                    .span()
                    .source_text()
                    .is_some_and(|text| original == text)
                {
                    module.ident = original;
                }
                if let Some((_, contents)) = &mut module.content {
                    *contents = residual(mem::take(contents))?;
                }
            }
            Item::Macro(mac) if is_verus_wrapper(mac) => {
                let mut file: verus_syn::File = verus_syn::parse2(mac.mac.tokens.clone())
                    .map_err(SelectionError::VerusParse)?;
                file.items = residual(file.items)?;
                if file.items.is_empty() && file.attrs.is_empty() && mac.attrs.is_empty() {
                    continue;
                }
                mac.mac.tokens = file.to_token_stream();
            }
            _ => {}
        }
        remaining.push(item);
    }
    Ok(remaining)
}

#[cfg(test)]
mod proptests;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod tests;
