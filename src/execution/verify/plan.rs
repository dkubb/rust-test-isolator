//! Validated Verus module-scope planning and AST soundness classification.

use super::{Campaign, Challenge};
use crate::foundation::{is_known_verus_wrapper_path, is_verus_wrapper};
use crate::mutation::{Candidate, MutantId, MutationCampaign};
use crate::parser::parse_file;
use crate::workspace::graph::{
    explicit_module_path, resolve_module_path, workspace_member_packages,
};
use crate::workspace::{PackageName, TargetKind, TargetName, source_targets};
use core::ops::Range;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::{fs, io};
use verin::Predicate;
use verus_syn::ext::IdentExt as _;
use verus_syn::punctuated::Punctuated;
use verus_syn::spanned::Spanned as _;
use verus_syn::visit::Visit;
use verus_syn::{
    Attribute, Block, ExprMacro, FnMode, ImplItem, Item, ItemMod, Macro, Meta, Signature,
    StmtMacro, Token, TraitItem,
};

/// Body-local Verus solver hints that cannot affect callers outside the function body.
const ALLOWED_VERIFIER_HINTS: &[&str] = &[
    "rlimit",
    "spinoff_prover",
    "loop_isolation",
    "exec_allows_no_decreases_clause",
    "nonlinear",
    "bit_vector",
    "integer_ring",
    "prune_unless_axioms_used",
];

/// Benign Rust attributes that cannot alter Verus verification visibility or caller obligations.
const ALLOWED_RUST_ATTRS: &[&str] = &[
    "doc",
    "allow",
    "expect",
    "warn",
    "deny",
    "forbid",
    "must_use",
    "inline",
    "cold",
    "track_caller",
    "deprecated",
    "cfg",
];

/// Error returned when a Verus module or function selector segment is not a valid Rust identifier.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, thiserror::Error)]
#[error("invalid Verus identifier segment")]
pub(super) struct BadIdentSegment;

/// Pure predicate confirming one non-raw Rust identifier segment (allowing unraw keywords like `type`).
#[derive(Clone, Copy, Debug)]
pub(super) struct ValidIdentSegment;

#[expect(
    clippy::missing_trait_methods,
    reason = "verin::Predicate supplies default internal helper methods"
)]
impl Predicate<str> for ValidIdentSegment {
    type Error = BadIdentSegment;

    #[inline]
    fn check(value: &str) -> Result<(), Self::Error> {
        if is_valid_ident_segment(value) {
            Ok(())
        } else {
            Err(BadIdentSegment)
        }
    }
}

/// Validated non-raw Rust identifier segment for Verus module paths and function selectors.
#[verin::domain(non_empty, predicate(ValidIdentSegment), error_copy)]
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) struct IdentSegment(String);

/// Confirm `segment` is an exact non-raw Rust identifier (or unraw keyword such as `type`)
/// without whitespace, control characters, wildcards, punctuation, or path keywords.
fn is_valid_ident_segment(segment: &str) -> bool {
    use verus_syn::parse::Parser as _;

    if segment.is_empty()
        || segment.starts_with("r#")
        || matches!(segment, "_" | "self" | "Self" | "super" | "crate")
        || segment.starts_with('\u{feff}')
        || segment
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || segment.contains('/')
    {
        return false;
    }
    verus_syn::Ident::parse_any
        .parse_str(segment)
        .is_ok_and(|ident| ident == segment)
}

/// Validated crate-relative Verus module path (empty segments represent the crate root).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(super) struct ModulePath(Vec<IdentSegment>);

impl ModulePath {
    /// Validate and construct a crate-relative module path from individual identifier segments.
    /// An empty segment list represents the crate root module.
    pub(super) fn try_new(segments: Vec<String>) -> Result<Self, IdentSegmentError> {
        let validated = segments
            .into_iter()
            .map(IdentSegment::try_new)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self(validated))
    }

    /// Append one validated child module segment.
    pub(super) fn child(&self, segment: IdentSegment) -> Self {
        let mut next = self.0.clone();
        next.push(segment);
        Self(next)
    }

    /// Format non-root module segments as a `::`-joined Verus `--verify-only-module` argument.
    /// Returns `None` for the crate root module.
    pub(super) fn joined(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        let parts: Vec<&str> = self
            .0
            .iter()
            .map(|segment| segment.as_inner().as_str())
            .collect();
        Some(parts.join("::"))
    }
}

/// Selector strategy derived from the unmutated Verus AST for one candidate span.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, tag = "kind", rename_all = "snake_case")]
pub(super) enum ScopeStrategy {
    /// Executable body inside `module` eligible for module-level verification.
    Module {
        /// Validated module path from crate root.
        module: ModulePath,
        /// When true (e.g. `const fn`), a scoped pass must be rechecked at full crate scope.
        recheck_crate_on_pass: bool,
    },
    /// Must verify the whole crate (contract/signature/spec/proof/broadcast/attr/nested-item/unknown).
    Crate,
}

/// Validated Verus verification scope metadata for one candidate mutant.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    /// Sound selector strategy for this candidate.
    strategy: ScopeStrategy,
}

impl Scope {
    /// Construct a fail-closed crate-scope strategy.
    const fn crate_only() -> Self {
        Self {
            strategy: ScopeStrategy::Crate,
        }
    }

    /// Borrow the resolved strategy for this candidate.
    const fn strategy(&self) -> &ScopeStrategy {
        &self.strategy
    }
}

/// Constructive Verus verification scope passed to `cargo-verus focus -- ...`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum VerifyScope {
    /// Verify one validated module (crate root when `module.joined().is_none()`).
    Module {
        /// Validated crate-relative module path.
        module: ModulePath,
    },
    /// Verify the entire crate with no `--verify-*` flags.
    Crate,
}

impl VerifyScope {
    /// Return whether Verus partial-verification summaries are permitted for this scope.
    pub(super) const fn allows_partial_summary(&self) -> bool {
        !matches!(*self, Self::Crate)
    }

    /// Widen a failing or zero-verified narrow scope (`Module -> Crate -> None`).
    #[expect(
        clippy::rest_pattern_accessible_field,
        reason = "widening any module scope drops its module path"
    )]
    pub(super) const fn next_fallback(&self) -> Option<Self> {
        match *self {
            Self::Module { .. } => Some(Self::Crate),
            Self::Crate => None,
        }
    }

    /// Serialize this scope for structured journal and proof receipt telemetry.
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow VerifyScope fields cleanly without ref patterns"
    )]
    pub(super) fn as_json(&self) -> Value {
        match self {
            Self::Module { module } => json!({
                "kind": "module",
                "module": module.joined(),
            }),
            Self::Crate => json!({
                "kind": "crate",
            }),
        }
    }
}

/// Action returned after a non-zero scoped Verus attempt completes.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum FailedAttempt {
    /// Retry verification at the next wider fail-closed scope.
    Retry(VerifyScope),
    /// Confirmed physical type error recorded a structural kill receipt.
    StructureRejected,
}

/// Result of resolving Verus scopes across a campaign, including any fail-closed fallback diagnostic.
#[derive(Debug)]
pub(super) struct ScopeResolution {
    /// Diagnostic reason when scope resolution fell back to crate scope.
    fallback_reason: Option<String>,
    /// Resolved scope per Verus-verified candidate ID.
    scopes: BTreeMap<MutantId, Scope>,
}

impl ScopeResolution {
    /// Borrow any diagnostic reason emitted when scope resolution fell back.
    pub(super) fn fallback_reason(&self) -> Option<&str> {
        self.fallback_reason.as_deref()
    }

    /// Borrow resolved scopes indexed by candidate ID.
    pub(super) const fn scopes(&self) -> &BTreeMap<MutantId, Scope> {
        &self.scopes
    }
}

/// Return the initial `(VerifyScope, recheck_crate_on_pass)` for one mutant from its resolved scope.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow ScopeStrategy fields cleanly without ref patterns"
)]
pub(super) fn initial_mutant_scope(scope: Option<&Scope>) -> (VerifyScope, bool) {
    match scope.map(Scope::strategy) {
        Some(ScopeStrategy::Module {
            module,
            recheck_crate_on_pass,
        }) => (
            VerifyScope::Module {
                module: module.clone(),
            },
            *recheck_crate_on_pass,
        ),
        Some(ScopeStrategy::Crate) | None => (VerifyScope::Crate, false),
    }
}

/// Detect exact Verus `error:` diagnostics indicating that `--verify-only-module` or
/// `--verify-function` failed to resolve cleanly (missing or ambiguous selector).
pub(super) fn is_selector_mismatch(stdout: &str, stderr: &str) -> bool {
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim_start)
        .any(|line| {
            line.starts_with("error: could not find function ")
                || line.starts_with("error: could not find module ")
                || line.starts_with("error: more than one match found for --verify-function")
                || line.starts_with("error: no match found for --verify-function")
                || line.starts_with("error: cannot use --verify-function without")
        })
}

/// Strip a raw identifier prefix (`r#`) so Verus selector names match Rust source spellings.
fn unraw_ident(ident: &verus_syn::Ident) -> String {
    ident.unraw().to_string()
}

/// Return whether `outer` completely encloses `target`.
const fn range_contains(outer: &Range<usize>, target: &Range<usize>) -> bool {
    outer.start <= target.start && target.end <= outer.end
}

/// Return whether `item` overlaps `target`, treating empty insertion spans as point containment.
const fn range_overlaps(item: &Range<usize>, target: &Range<usize>) -> bool {
    if target.start == target.end {
        range_contains(item, target)
    } else {
        item.start < target.end && target.start < item.end
    }
}

/// Check whether one attribute is in the explicit allowlist of benign Rust attributes or
/// body-local Verus solver hints. Everything else fails closed to crate scope.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "match borrowed slice of String segments cleanly without ref patterns"
)]
fn is_allowed_scope_attr(attr: &Attribute) -> bool {
    if attr.path().leading_colon.is_some() {
        return false;
    }
    let segments: Vec<_> = attr
        .path()
        .segments
        .iter()
        .map(|seg| unraw_ident(&seg.ident))
        .collect();
    match segments.as_slice() {
        [name] if ALLOWED_RUST_ATTRS.contains(&name.as_str()) => true,
        [prefix, name] if prefix == "verifier" => ALLOWED_VERIFIER_HINTS.contains(&name.as_str()),
        [prefix] if prefix == "verifier" => {
            let Ok(nested) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            !nested.is_empty()
                && nested.iter().all(|meta| {
                    let path = meta.path();
                    path.leading_colon.is_none()
                        && path.segments.len() == 1
                        && path.segments.first().is_some_and(|seg| {
                            ALLOWED_VERIFIER_HINTS.contains(&unraw_ident(&seg.ident).as_str())
                        })
                })
        }
        _ => false,
    }
}

/// Return whether every attribute in `attrs` is allowed under narrow verification scoping.
fn attrs_allow_narrow_scope(attrs: &[Attribute]) -> bool {
    attrs.iter().all(is_allowed_scope_attr)
}

/// Return whether every attribute on a `mod` declaration allows narrow scoping, permitting
/// unqualified literal `#[path = "..."]` module-file overrides alongside the standard allowlist.
fn mod_attrs_allow_narrow_scope(attrs: &[Attribute], mod_name: &str) -> bool {
    if explicit_module_path(attrs, mod_name).is_err() {
        return false;
    }
    attrs.iter().all(|attr| {
        let is_plain_path = attr.path().leading_colon.is_none()
            && attr.path().segments.len() == 1
            && attr
                .path()
                .segments
                .first()
                .is_some_and(|seg| unraw_ident(&seg.ident) == "path");
        is_plain_path || is_allowed_scope_attr(attr)
    })
}

/// Return whether a function declaration is an executable Verus function eligible for narrow
/// body-only scoping (not `spec`, `proof`, `broadcast`, or bearing non-allowlisted attributes).
fn is_exec_body_eligible(attrs: &[Attribute], sig: &Signature) -> bool {
    matches!(sig.mode, FnMode::Default | FnMode::Exec(_))
        && sig.broadcast.is_none()
        && attrs_allow_narrow_scope(attrs)
}

/// Compute the full source byte range of a macro invocation (`path!(...)`), falling back to
/// its delimiter span when `bind_verus_wrappers` rewrote the macro path to call-site span `0..0`.
fn macro_byte_range(mac: &Macro) -> Range<usize> {
    let delim = mac.delimiter.span().join().byte_range();
    let path = mac.path.span().byte_range();
    if path.end > path.start && path.start <= delim.start {
        path.start..delim.end
    } else {
        delim
    }
}

/// Compute the source byte range of `item`, using `macro_byte_range` for `Item::Macro`
/// because `bind_verus_wrappers` rewrites macro path tokens to call-site spans.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow Item::Macro cleanly without ref patterns"
)]
fn item_byte_range(item: &Item) -> Range<usize> {
    if let Item::Macro(item_macro) = item {
        macro_byte_range(&item_macro.mac)
    } else {
        item.span().byte_range()
    }
}

/// Visitor that checks whether any nested `Item` or macro invocation (`Expr::Macro`,
/// `Stmt::Macro`) inside an executable body overlaps `target`.
struct NestedItemFinder<'ctx> {
    /// Enclosing validated module path.
    module: &'ctx ModulePath,
    /// Whether an enclosing function is `const fn`.
    outer_const: bool,
    /// Resolved strategy if a nested item or macro overlaps `target`.
    result: Option<ScopeStrategy>,
    /// Candidate byte range in stripped-source coordinates.
    target: &'ctx Range<usize>,
}

#[expect(
    clippy::missing_trait_methods,
    reason = "only nested items and macro invocations inside an executable body need inspection"
)]
impl<'ast> Visit<'ast> for NestedItemFinder<'_> {
    #[expect(
        clippy::pattern_type_mismatch,
        reason = "borrow Item::Fn cleanly without ref patterns"
    )]
    fn visit_item(&mut self, i: &'ast Item) {
        if self.result.is_some() {
            return;
        }
        let item_range = item_byte_range(i);
        if !range_overlaps(&item_range, self.target) {
            return;
        }
        if range_contains(&item_range, self.target)
            && let Item::Fn(inner) = i
        {
            let block_range = inner.block.span().byte_range();
            if is_exec_body_eligible(&inner.attrs, &inner.sig)
                && range_contains(&block_range, self.target)
            {
                let inner_const = self.outer_const || inner.sig.constness.is_some();
                let mut nested = NestedItemFinder {
                    module: self.module,
                    outer_const: inner_const,
                    result: None,
                    target: self.target,
                };
                nested.visit_block(&inner.block);
                self.result = Some(nested.result.unwrap_or_else(|| ScopeStrategy::Module {
                    module: self.module.clone(),
                    recheck_crate_on_pass: inner_const,
                }));
                return;
            }
        }
        self.result = Some(ScopeStrategy::Crate);
    }

    fn visit_expr_macro(&mut self, i: &'ast ExprMacro) {
        if self.result.is_some() {
            return;
        }
        if range_overlaps(&macro_byte_range(&i.mac), self.target) {
            self.result = Some(ScopeStrategy::Crate);
        }
    }

    fn visit_stmt_macro(&mut self, i: &'ast StmtMacro) {
        if self.result.is_some() {
            return;
        }
        if range_overlaps(&macro_byte_range(&i.mac), self.target) {
            self.result = Some(ScopeStrategy::Crate);
        }
    }
}

/// Classify a candidate inside one Verus executable function body, checking allowlisted
/// attributes and nested-item/macro overlaps.
fn classify_exec_body(
    module: &ModulePath,
    attrs: &[Attribute],
    sig: &Signature,
    block: &Block,
    target: &Range<usize>,
) -> Scope {
    let block_range = block.span().byte_range();
    if !is_exec_body_eligible(attrs, sig) || !range_contains(&block_range, target) {
        return Scope::crate_only();
    }
    let const_fn = sig.constness.is_some();
    let mut finder = NestedItemFinder {
        module,
        outer_const: const_fn,
        result: None,
        target,
    };
    finder.visit_block(block);
    if let Some(nested_strategy) = finder.result {
        return Scope {
            strategy: nested_strategy,
        };
    }
    Scope {
        strategy: ScopeStrategy::Module {
            module: module.clone(),
            recheck_crate_on_pass: const_fn,
        },
    }
}

/// Locate the innermost Verus item enclosing `target` inside `items`.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow AST item variants cleanly without ref patterns"
)]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "all non-scoped AST items fail closed to crate scope"
)]
fn find_in_items(
    module: &ModulePath,
    items: &[Item],
    target: &Range<usize>,
    in_verus: bool,
) -> Option<Scope> {
    for item in items {
        let item_range = item_byte_range(item);
        if !range_contains(&item_range, target) {
            continue;
        }
        match item {
            Item::Mod(module_item) => {
                let name = unraw_ident(&module_item.ident);
                if !mod_attrs_allow_narrow_scope(&module_item.attrs, &name) {
                    return Some(Scope::crate_only());
                }
                if let Some((_, content)) = module_item.content.as_ref() {
                    let Ok(seg) = IdentSegment::try_new(name) else {
                        return Some(Scope::crate_only());
                    };
                    let child_module = module.child(seg);
                    return Some(
                        find_in_items(&child_module, content, target, in_verus)
                            .unwrap_or_else(Scope::crate_only),
                    );
                }
            }
            Item::Macro(item_macro) if is_verus_wrapper(item_macro) => {
                if !attrs_allow_narrow_scope(&item_macro.attrs) {
                    return Some(Scope::crate_only());
                }
                if let Ok(inner) =
                    verus_syn::parse2::<verus_syn::File>(item_macro.mac.tokens.clone())
                {
                    if !attrs_allow_narrow_scope(&inner.attrs) {
                        return Some(Scope::crate_only());
                    }
                    return Some(
                        find_in_items(module, &inner.items, target, true)
                            .unwrap_or_else(Scope::crate_only),
                    );
                }
            }
            Item::Fn(func) if in_verus => {
                return Some(classify_exec_body(
                    module,
                    &func.attrs,
                    &func.sig,
                    &func.block,
                    target,
                ));
            }
            Item::Impl(item_impl) if in_verus => {
                if !attrs_allow_narrow_scope(&item_impl.attrs) {
                    return Some(Scope::crate_only());
                }
                for member in &item_impl.items {
                    if let ImplItem::Fn(method) = member
                        && range_contains(&method.span().byte_range(), target)
                    {
                        return Some(classify_exec_body(
                            module,
                            &method.attrs,
                            &method.sig,
                            &method.block,
                            target,
                        ));
                    }
                }
                return Some(Scope::crate_only());
            }
            Item::Trait(item_trait) if in_verus => {
                if !attrs_allow_narrow_scope(&item_trait.attrs) {
                    return Some(Scope::crate_only());
                }
                for member in &item_trait.items {
                    if let TraitItem::Fn(method) = member
                        && range_contains(&method.span().byte_range(), target)
                    {
                        let Some(block) = &method.default else {
                            return Some(Scope::crate_only());
                        };
                        return Some(classify_exec_body(
                            module,
                            &method.attrs,
                            &method.sig,
                            block,
                            target,
                        ));
                    }
                }
                return Some(Scope::crate_only());
            }
            _ => return Some(Scope::crate_only()),
        }
    }
    None
}

/// Extract the sound Verus verification scope for `span` inside `source` at `module_path`.
/// Strips UTF-8 BOM and shebang before span comparison, matching `selection::index`.
pub(super) fn extract_scope(module_path: &ModulePath, source: &str, span: Range<usize>) -> Scope {
    let Ok(parsed) = parse_file(source) else {
        return Scope::crate_only();
    };
    if !attrs_allow_narrow_scope(&parsed.attrs) {
        return Scope::crate_only();
    }
    let without_bom = source.strip_prefix('\u{feff}').unwrap_or(source);
    let body = parsed
        .shebang
        .as_deref()
        .and_then(|shebang| without_bom.strip_prefix(shebang))
        .unwrap_or(without_bom);
    let prefix = source.len().abs_diff(body.len());
    let (Some(start), Some(end)) = (span.start.checked_sub(prefix), span.end.checked_sub(prefix))
    else {
        return Scope::crate_only();
    };
    if end < start {
        return Scope::crate_only();
    }
    let target = start..end;
    find_in_items(module_path, &parsed.items, &target, false).unwrap_or_else(Scope::crate_only)
}

/// Reconstruct the unmutated source bytes from `text` by reversing only the active `candidate`.
/// Handles empty replacements and length-changing substitutions cleanly.
pub(super) fn restore_original(text: &str, candidate: &Candidate) -> Option<String> {
    let end = candidate.start.checked_add(candidate.replacement.len())?;
    let bytes = text.as_bytes();
    if bytes.get(candidate.start..end) != Some(candidate.replacement.as_bytes()) {
        return None;
    }
    let before = text.get(..candidate.start)?;
    let after = text.get(end..)?;
    let mut restored = String::with_capacity(
        before
            .len()
            .wrapping_add(candidate.original.len())
            .wrapping_add(after.len()),
    );
    restored.push_str(before);
    restored.push_str(&candidate.original);
    restored.push_str(after);
    Some(restored)
}

/// Read an ancestor file in baseline form, reversing `active_mutant` when it mutates that file.
fn read_baseline_file(
    root: &Path,
    file: &Path,
    active_mutant: Option<&Candidate>,
) -> Option<String> {
    let disk_text = fs::read_to_string(file).ok()?;
    let Some(active) = active_mutant else {
        return Some(disk_text);
    };
    let active_path = root.join(active.file.as_path());
    let same_file = file == active_path
        || fs::canonicalize(file)
            .ok()
            .zip(fs::canonicalize(&active_path).ok())
            .is_some_and(|(lhs, rhs)| lhs == rhs);
    if same_file {
        restore_original(&disk_text, active)
    } else {
        Some(disk_text)
    }
}

/// Locate the physical root source file of `(package, kind, name)` in Cargo metadata.
fn target_root_src_path(
    project: &Value,
    package: &PackageName,
    kind: TargetKind,
    name: &TargetName,
) -> Option<PathBuf> {
    let packages = workspace_member_packages(project).ok()?;
    let pkg = packages
        .into_iter()
        .find(|entry| entry.get("name").and_then(Value::as_str) == Some(package.as_inner()))?;
    let targets = pkg.get("targets")?.as_array()?;
    for target in targets {
        let target_name = target.get("name").and_then(Value::as_str)?;
        let kinds = target.get("kind").and_then(Value::as_array)?;
        let matched_kind = kinds
            .iter()
            .filter_map(Value::as_str)
            .any(|raw| TargetKind::parse(raw) == Ok(kind));
        if matched_kind && target_name == name.as_inner() {
            return target
                .get("src_path")
                .and_then(Value::as_str)
                .map(PathBuf::from);
        }
    }
    None
}

/// Validate one matching `Item::Mod` declaration and recursively check its remaining path `tail`.
fn check_single_ancestor_mod(
    root: &Path,
    module_item: &ItemMod,
    directory: &Path,
    attribute_base: &Path,
    head: &str,
    tail: &[String],
    active_mutant: Option<&Candidate>,
) -> bool {
    if !mod_attrs_allow_narrow_scope(&module_item.attrs, head) {
        return false;
    }
    let Ok(custom) = explicit_module_path(&module_item.attrs, head) else {
        return false;
    };
    let child_dir = directory.join(head);
    if let Some(content) = module_item.content.as_ref().map(|entry| entry.1.as_slice()) {
        let Ok(inline_dir) = custom.map_or_else(
            || Ok(child_dir),
            |path| resolve_module_path(attribute_base, &path),
        ) else {
            return false;
        };
        return check_ancestor_chain(root, content, &inline_dir, &inline_dir, tail, active_mutant);
    }
    if tail.is_empty() {
        return true;
    }
    let (next_file, next_dir) = if let Some(path) = custom {
        let Ok(route) = resolve_module_path(attribute_base, &path) else {
            return false;
        };
        let Some(base) = route.parent().map(Path::to_path_buf) else {
            return false;
        };
        (route, base)
    } else {
        let flat = directory.join(format!("{head}.rs"));
        let index = child_dir.join("mod.rs");
        match (flat.is_file(), index.is_file()) {
            (true, false) => (flat, child_dir),
            (false, true) => (index, child_dir),
            _ => return false,
        }
    };
    let Some(next_attr_base) = next_file.parent() else {
        return false;
    };
    let Some(source) = read_baseline_file(root, &next_file, active_mutant) else {
        return false;
    };
    let Ok(parsed) = parse_file(&source) else {
        return false;
    };
    attrs_allow_narrow_scope(&parsed.attrs)
        && check_ancestor_chain(
            root,
            &parsed.items,
            &next_dir,
            next_attr_base,
            tail,
            active_mutant,
        )
}

/// Scan every item (and nested `verus!` wrapper) at the current module level for `mod <head>`,
/// failing closed on unparseable `verus!` blocks, disallowed enclosing wrappers, or any invalid
/// matching `Item::Mod`.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "borrow AST item variants cleanly without ref patterns"
)]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only mod declarations and verus! wrappers affect external module ancestors"
)]
fn scan_ancestor_mods(
    root: &Path,
    items: &[Item],
    directory: &Path,
    attribute_base: &Path,
    head: &str,
    tail: &[String],
    active_mutant: Option<&Candidate>,
) -> Option<usize> {
    let mut matches: usize = 0;
    for item in items {
        match item {
            Item::Macro(item_macro)
                if item_macro.ident.is_none()
                    && is_known_verus_wrapper_path(&item_macro.mac.path) =>
            {
                let inner =
                    verus_syn::parse2::<verus_syn::File>(item_macro.mac.tokens.clone()).ok()?;
                let wrapper_allowed = attrs_allow_narrow_scope(&item_macro.attrs)
                    && attrs_allow_narrow_scope(&inner.attrs);
                let nested = scan_ancestor_mods(
                    root,
                    &inner.items,
                    directory,
                    attribute_base,
                    head,
                    tail,
                    active_mutant,
                )?;
                if nested > 0 && !wrapper_allowed {
                    return None;
                }
                matches = matches.checked_add(nested)?;
            }
            Item::Mod(module_item) if unraw_ident(&module_item.ident) == head => {
                if !check_single_ancestor_mod(
                    root,
                    module_item,
                    directory,
                    attribute_base,
                    head,
                    tail,
                    active_mutant,
                ) {
                    return None;
                }
                matches = matches.checked_add(1)?;
            }
            _ => {}
        }
    }
    Some(matches)
}

/// Recursively validate every ancestor `mod` declaration along `segments`, requiring a unique
/// matching `Item::Mod` at each level so no earlier cfg-gated stub can mask a disallowed sibling.
fn check_ancestor_chain(
    root: &Path,
    items: &[Item],
    directory: &Path,
    attribute_base: &Path,
    segments: &[String],
    active_mutant: Option<&Candidate>,
) -> bool {
    let Some((head, tail)) = segments.split_first() else {
        return true;
    };
    scan_ancestor_mods(
        root,
        items,
        directory,
        attribute_base,
        head,
        tail,
        active_mutant,
    ) == Some(1)
}

/// Confirm every ancestor file and `mod` declaration leading to `module_segments` satisfies
/// the fail-closed attribute allowlist.
fn ancestors_allow_narrow_scope(
    root: &Path,
    project: &Value,
    package: &PackageName,
    kind: TargetKind,
    name: &TargetName,
    module_segments: &[String],
    active_mutant: Option<&Candidate>,
) -> bool {
    if module_segments.is_empty() {
        return true;
    }
    let Some(root_file) = target_root_src_path(project, package, kind, name) else {
        return false;
    };
    let Some(root_dir) = root_file.parent() else {
        return false;
    };
    let Some(source) = read_baseline_file(root, &root_file, active_mutant) else {
        return false;
    };
    let Ok(parsed) = parse_file(&source) else {
        return false;
    };
    attrs_allow_narrow_scope(&parsed.attrs)
        && check_ancestor_chain(
            root,
            &parsed.items,
            root_dir,
            root_dir,
            module_segments,
            active_mutant,
        )
}

/// Typed diagnostic reasons why `cargo metadata` failed during Verus scope planning.
#[derive(Debug, thiserror::Error)]
enum MetadataError {
    /// `cargo metadata` exited with a non-zero status.
    #[error("cargo metadata exited with {0}")]
    Exit(ExitStatus),
    /// `cargo metadata` stdout was not valid JSON.
    #[error("cargo metadata JSON parse failed: {0}")]
    Json(#[source] serde_json::Error),
    /// Spawning `cargo metadata` failed.
    #[error("cargo metadata spawn failed: {0}")]
    Spawn(#[source] io::Error),
}

/// Invoke `cargo metadata --locked --no-deps --format-version 1` and parse its JSON payload.
fn load_cargo_metadata(cargo: &OsStr, root: &Path) -> Result<Value, MetadataError> {
    let output = Command::new(cargo)
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()
        .map_err(MetadataError::Spawn)?;
    if !output.status.success() {
        return Err(MetadataError::Exit(output.status));
    }
    serde_json::from_slice(&output.stdout).map_err(MetadataError::Json)
}

/// Cache key identifying one Cargo target and source file during scope resolution.
type FileCacheKey = (PackageName, TargetKind, TargetName, PathBuf);

/// Resolve Verus scopes for every Verus-verified `Exec` candidate in `campaign`, reusing Cargo
/// metadata and per-file source reads across sibling mutants.
pub(super) fn resolve_scopes(
    campaign: &Campaign,
    cargo: &OsStr,
    active_mutant: Option<&Candidate>,
) -> ScopeResolution {
    let verus_items: Vec<&Challenge> = campaign
        .selected
        .iter()
        .filter(|item| item.candidate.campaign == MutationCampaign::Exec && item.verus_verified)
        .collect();
    if verus_items.is_empty() {
        return ScopeResolution {
            fallback_reason: None,
            scopes: BTreeMap::new(),
        };
    }
    let project = match load_cargo_metadata(cargo, &campaign.root) {
        Ok(value) => value,
        Err(err) => {
            return ScopeResolution {
                fallback_reason: Some(err.to_string()),
                scopes: BTreeMap::new(),
            };
        }
    };
    let mut file_cache: BTreeMap<FileCacheKey, Option<(ModulePath, String)>> = BTreeMap::new();
    let mut scopes = BTreeMap::new();
    for item in verus_items {
        let file = item.candidate.file.as_path();
        let key = (
            item.candidate.package.clone(),
            item.target_kind,
            item.target_name.clone(),
            file.to_path_buf(),
        );
        let resolved = file_cache.entry(key).or_insert_with(|| {
            let disk_text = fs::read_to_string(campaign.root.join(file)).ok()?;
            let baseline_text = match active_mutant {
                Some(active) if active.file.as_path() == file => {
                    restore_original(&disk_text, active)?
                }
                _ => disk_text,
            };
            let targets = source_targets(&campaign.root, file, &project).ok()?;
            let mut matching = targets.into_iter().filter(|entry| {
                entry.package == item.candidate.package
                    && entry.kind == item.target_kind
                    && entry.name == item.target_name
            });
            let target = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            if !ancestors_allow_narrow_scope(
                &campaign.root,
                &project,
                &item.candidate.package,
                item.target_kind,
                &item.target_name,
                target.module(),
                active_mutant,
            ) {
                return None;
            }
            let module = ModulePath::try_new(target.module().to_vec()).ok()?;
            Some((module, baseline_text))
        });
        let scope = resolved.as_ref().map_or_else(Scope::crate_only, |entry| {
            extract_scope(&entry.0, &entry.1, item.candidate.start..item.candidate.end)
        });
        let _prev = scopes.insert(item.candidate.id.clone(), scope);
    }
    ScopeResolution {
        fallback_reason: None,
        scopes,
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::expect_used,
        reason = "deterministic fixture setup must succeed in tests"
    )]
    //! Focused single-rule soundness tests for Verus module-scope planning.

    /// Construct the crate-root `ModulePath` in tests.
    fn root_path() -> super::ModulePath {
        super::ModulePath::try_new(Vec::new()).expect("empty root module path is valid")
    }

    mod valid_ident_segment {
        //! Constructive Rust identifier segment predicate validation and deserialization.

        mod predicate {
            //! `verin::Predicate<str>` implementation for `ValidIdentSegment`.

            mod check {
                //! Validate unraw Rust identifier segments for `&str`.

                mod str {
                    //! Admit valid unraw Rust identifiers and reject invalid syntax or keywords.
                    use super::super::super::super::super::{
                        BadIdentSegment, IdentSegment, ValidIdentSegment,
                    };
                    use verin::Predicate as _;

                    #[test]
                    fn validates_rust_identifier_segments_and_deserialization() {
                        for valid in ["alpha", "type", "sub_1", "caf\u{e9}"] {
                            assert_eq!(ValidIdentSegment::check(valid), Ok(()));
                            let seg = IdentSegment::try_new(valid.to_owned()).expect("valid ident");
                            assert_eq!(seg.as_inner(), valid);
                            let json = serde_json::to_string(&seg).expect("serialize");
                            assert_eq!(
                                serde_json::from_str::<IdentSegment>(&json).expect("deserialize"),
                                seg
                            );
                        }
                        for bad in [
                            "",
                            "*",
                            "a:b",
                            "a::b",
                            "--flag",
                            "1x",
                            "a\0b",
                            "a b",
                            "r#type",
                            "_",
                            "self",
                            "Self",
                            "super",
                            "crate",
                            "\u{feff}ok",
                            "a/b",
                        ] {
                            assert_eq!(ValidIdentSegment::check(bad), Err(BadIdentSegment));
                            let _err = IdentSegment::try_new(bad.to_owned())
                                .expect_err("invalid segment must be rejected");
                            let bad_json = serde_json::to_string(bad).expect("json string");
                            let _de = serde_json::from_str::<IdentSegment>(&bad_json)
                                .expect_err("deserialization must reject invalid segment");
                        }
                    }
                }
            }
        }
    }

    mod scope_resolution {
        //! Accessors on `ScopeResolution` expose fallback diagnostics and resolved scope maps.

        mod fallback_reason {
            //! Returns `Some(&str)` when a diagnostic is present and `None` otherwise.
            use super::super::super::ScopeResolution;
            use std::collections::BTreeMap;

            #[test]
            fn returns_borrowed_diagnostic_or_none() {
                let clean = ScopeResolution {
                    fallback_reason: None,
                    scopes: BTreeMap::new(),
                };
                assert_eq!(clean.fallback_reason(), None);
                let degraded = ScopeResolution {
                    fallback_reason: Some("metadata failed".to_owned()),
                    scopes: BTreeMap::new(),
                };
                assert_eq!(degraded.fallback_reason(), Some("metadata failed"));
            }
        }

        mod scopes {
            //! Exposes resolved mutant scopes by `MutantId`.
            use super::super::super::{Scope, ScopeResolution};
            use crate::mutation::MutantId;
            use std::collections::BTreeMap;

            #[test]
            fn returns_resolved_scope_map() {
                let id = MutantId::try_new("M1".to_owned()).expect("id");
                let mut map = BTreeMap::new();
                let _prev = map.insert(id.clone(), Scope::crate_only());
                let resolution = ScopeResolution {
                    fallback_reason: None,
                    scopes: map,
                };
                assert_eq!(resolution.scopes().get(&id), Some(&Scope::crate_only()));
            }
        }
    }

    mod nested_item_finder {
        //! Direct `verus_syn::visit::Visit` witness tests for `NestedItemFinder`.

        mod visit {
            //! Each visitor callback fails closed on overlapping items and macro invocations.

            mod visit_item {
                //! Overlapping nested items resolve to `Module` (eligible fn) or `Crate`.
                use super::super::super::super::{NestedItemFinder, ScopeStrategy};
                use super::super::super::root_path;
                use verus_syn::Block;
                use verus_syn::visit::Visit as _;

                #[test]
                fn classifies_nested_item_overlaps() {
                    let src = "{ fn inner() -> u8 { 11 } const K: u8 = 22; 0 }";
                    let block = verus_syn::parse_str::<Block>(src).expect("parse block");
                    let module = root_path();
                    let inner_pos = src.find("11").expect("11");
                    let target_inner = inner_pos..inner_pos.checked_add(2).expect("end");
                    let mut finder = NestedItemFinder {
                        module: &module,
                        outer_const: false,
                        result: None,
                        target: &target_inner,
                    };
                    finder.visit_block(&block);
                    assert_eq!(
                        finder.result,
                        Some(ScopeStrategy::Module {
                            module: root_path(),
                            recheck_crate_on_pass: false,
                        })
                    );
                    let const_pos = src.find("22").expect("22");
                    let target_const = const_pos..const_pos.checked_add(2).expect("end");
                    let mut const_finder = NestedItemFinder {
                        module: &module,
                        outer_const: false,
                        result: None,
                        target: &target_const,
                    };
                    const_finder.visit_block(&block);
                    assert_eq!(const_finder.result, Some(ScopeStrategy::Crate));
                }
            }

            mod visit_expr_macro {
                //! Overlapping expression macros force `ScopeStrategy::Crate`; non-overlapping spans leave `None`.
                use super::super::super::super::{NestedItemFinder, ScopeStrategy};
                use super::super::super::root_path;
                use verus_syn::Block;
                use verus_syn::visit::Visit as _;

                #[test]
                fn fails_closed_on_overlapping_expr_macro() {
                    let src = "{ let _ = some_mac!(17); 0 }";
                    let block = verus_syn::parse_str::<Block>(src).expect("parse block");
                    let module = root_path();
                    let pos = src.find("17").expect("17");
                    let target = pos..pos.checked_add(2).expect("end");
                    let mut finder = NestedItemFinder {
                        module: &module,
                        outer_const: false,
                        result: None,
                        target: &target,
                    };
                    finder.visit_block(&block);
                    assert_eq!(finder.result, Some(ScopeStrategy::Crate));
                    let miss_pos = src.find('0').expect("0");
                    let miss_target = miss_pos..miss_pos.checked_add(1).expect("end");
                    let mut miss_finder = NestedItemFinder {
                        module: &module,
                        outer_const: false,
                        result: None,
                        target: &miss_target,
                    };
                    miss_finder.visit_block(&block);
                    assert_eq!(miss_finder.result, None);
                }
            }

            mod visit_stmt_macro {
                //! Overlapping statement macros force `ScopeStrategy::Crate`; non-overlapping spans leave `None`.
                use super::super::super::super::{NestedItemFinder, ScopeStrategy};
                use super::super::super::root_path;
                use verus_syn::Block;
                use verus_syn::visit::Visit as _;

                #[test]
                fn fails_closed_on_overlapping_stmt_macro() {
                    let src = "{ stmt_mac!(19); 0 }";
                    let block = verus_syn::parse_str::<Block>(src).expect("parse block");
                    let module = root_path();
                    let pos = src.find("19").expect("19");
                    let target = pos..pos.checked_add(2).expect("end");
                    let mut finder = NestedItemFinder {
                        module: &module,
                        outer_const: false,
                        result: None,
                        target: &target,
                    };
                    finder.visit_block(&block);
                    assert_eq!(finder.result, Some(ScopeStrategy::Crate));
                    let miss_pos = src.find('0').expect("0");
                    let miss_target = miss_pos..miss_pos.checked_add(1).expect("end");
                    let mut miss_finder = NestedItemFinder {
                        module: &module,
                        outer_const: false,
                        result: None,
                        target: &miss_target,
                    };
                    miss_finder.visit_block(&block);
                    assert_eq!(miss_finder.result, None);
                }
            }
        }
    }

    mod module_path {
        //! Constructive validation and deserialization of `ModulePath`.

        mod try_new {
            //! Accept valid segments and reject malformed Rust identifier segments.
            use super::super::super::ModulePath;

            #[test]
            fn validates_segments_and_deserialization() {
                let root = ModulePath::try_new(Vec::new()).expect("root");
                assert_eq!(root.joined(), None);
                let path = ModulePath::try_new(vec!["a".to_owned(), "b".to_owned()])
                    .expect("valid segments");
                assert_eq!(path.joined().as_deref(), Some("a::b"));
                for bad in [
                    vec![String::new()],
                    vec!["a::b".to_owned()],
                    vec!["a b".to_owned()],
                    vec!["--flag".to_owned()],
                    vec!["1x".to_owned()],
                    vec!["*".to_owned()],
                ] {
                    let _err = ModulePath::try_new(bad).expect_err("invalid segment");
                }
                for bad_json in [r#"[""]"#, r#"["*"]"#, r#"["--flag"]"#, r#"["1x"]"#] {
                    let _err = serde_json::from_str::<ModulePath>(bad_json)
                        .expect_err("deserialization rejects invalid segment");
                }
                assert_eq!(
                    serde_json::from_str::<ModulePath>(r#"["sub"]"#).expect("valid json"),
                    ModulePath::try_new(vec!["sub".to_owned()]).expect("valid")
                );
            }
        }

        mod child {
            //! Appends a validated child segment cleanly.
            use super::super::super::IdentSegment;
            use super::super::root_path;

            #[test]
            fn appends_validated_segment() {
                let sub = root_path().child(IdentSegment::try_new("sub".to_owned()).expect("seg"));
                assert_eq!(sub.joined().as_deref(), Some("sub"));
            }
        }

        mod joined {
            //! Formats empty as `None` and non-empty segments joined by `::`.
            use super::super::super::ModulePath;
            use super::super::root_path;

            #[test]
            fn joins_non_empty_segments() {
                assert_eq!(root_path().joined(), None);
                assert_eq!(
                    ModulePath::try_new(vec!["x".to_owned(), "y".to_owned()])
                        .expect("valid")
                        .joined()
                        .as_deref(),
                    Some("x::y")
                );
            }
        }
    }

    mod verify_scope {
        //! Constructive `VerifyScope` widening, partial summary rules, and telemetry JSON.

        mod allows_partial_summary {
            //! Crate forbids partial summaries; Module permits them.
            use super::super::super::VerifyScope;
            use super::super::root_path;

            #[test]
            fn rejects_partial_only_at_crate_scope() {
                assert!(
                    VerifyScope::Module {
                        module: root_path(),
                    }
                    .allows_partial_summary()
                );
                assert!(!VerifyScope::Crate.allows_partial_summary());
            }
        }

        mod next_fallback {
            //! Widening ascends Module -> Crate -> None.
            use super::super::super::{ModulePath, VerifyScope};

            #[test]
            fn widens_module_to_crate_then_none() {
                let module_scope = VerifyScope::Module {
                    module: ModulePath::try_new(vec!["a".to_owned()]).expect("valid"),
                };
                assert_eq!(module_scope.next_fallback(), Some(VerifyScope::Crate));
                assert_eq!(VerifyScope::Crate.next_fallback(), None);
            }
        }

        mod as_json {
            //! Structured JSON identifies kind and optional module path.
            use super::super::super::{ModulePath, VerifyScope};
            use super::super::root_path;
            use serde_json::json;

            #[test]
            fn formats_module_and_crate_telemetry() {
                assert_eq!(VerifyScope::Crate.as_json(), json!({"kind": "crate"}));
                assert_eq!(
                    VerifyScope::Module {
                        module: root_path(),
                    }
                    .as_json(),
                    json!({"kind": "module", "module": null})
                );
                assert_eq!(
                    VerifyScope::Module {
                        module: ModulePath::try_new(vec!["sub".to_owned()]).expect("valid"),
                    }
                    .as_json(),
                    json!({"kind": "module", "module": "sub"})
                );
            }
        }
    }

    mod initial_mutant_scope {
        //! Map resolved `ScopeStrategy` to `(VerifyScope, recheck_crate_on_pass)`.
        use super::super::{ModulePath, Scope, ScopeStrategy, VerifyScope, initial_mutant_scope};

        #[test]
        fn maps_module_crate_and_missing_entries() {
            assert_eq!(initial_mutant_scope(None), (VerifyScope::Crate, false));
            assert_eq!(
                initial_mutant_scope(Some(&Scope::crate_only())),
                (VerifyScope::Crate, false)
            );
            let sub = ModulePath::try_new(vec!["sub".to_owned()]).expect("valid");
            assert_eq!(
                initial_mutant_scope(Some(&Scope {
                    strategy: ScopeStrategy::Module {
                        module: sub.clone(),
                        recheck_crate_on_pass: true,
                    },
                })),
                (VerifyScope::Module { module: sub }, true)
            );
        }
    }

    mod is_selector_mismatch {
        //! Detect exact Verus `error:` partial-selector diagnostics without false positives.
        use super::super::is_selector_mismatch;

        #[test]
        fn detects_all_verus_selector_mismatch_lines() {
            for msg in [
                "error: could not find function foo specified by --verify-function",
                "error: could not find module bar specified by --verify-module or --verify-only-module",
                "error: more than one match found for --verify-function f",
                "error: no match found for --verify-function f",
                "error: cannot use --verify-function without --verify-module",
            ] {
                assert!(is_selector_mismatch(msg, ""));
                assert!(is_selector_mismatch("", msg));
            }
            for non_error in [
                "note: could not find function foo",
                "verification results:: 0 verified, 1 errors",
                "error: postcondition not satisfied",
            ] {
                assert!(!is_selector_mismatch(non_error, ""));
                assert!(!is_selector_mismatch("", non_error));
            }
        }
    }

    mod restore_original {
        //! Reconstruct baseline bytes for equal, empty, and length-changing replacements.
        use super::super::restore_original;
        use crate::mutation::{Candidate, MutantId, MutationCampaign};
        use crate::workspace::{PackageName, SourcePath};

        #[test]
        fn restores_equal_empty_and_length_changing_replacements() {
            let make = |start, end, original: &str, replacement: &str| Candidate {
                id: MutantId::try_new("M1".to_owned()).expect("id"),
                campaign: MutationCampaign::Exec,
                package: PackageName::try_new("pkg".to_owned()).expect("pkg"),
                file: SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                function: None,
                start,
                end,
                original: original.to_owned(),
                replacement: replacement.to_owned(),
            };
            assert_eq!(
                restore_original("let ;", &make(4, 10, " + 100", "")).as_deref(),
                Some("let  + 100;")
            );
            assert_eq!(
                restore_original("let 9999;", &make(4, 5, "1", "9999")).as_deref(),
                Some("let 1;")
            );
            assert_eq!(restore_original("let 0;", &make(4, 5, "1", "9999")), None);
            assert_eq!(
                restore_original("x", &make(usize::MAX, usize::MAX, "x", "y")),
                None
            );
        }
    }

    mod extract_scope {
        //! Focused single-rule soundness tests for Verus AST scope extraction.
        use super::super::{ModulePath, Scope, ScopeStrategy, extract_scope};
        use super::root_path;
        use core::ops::Range;

        fn span_of(source: &str, needle: &str) -> Range<usize> {
            let start = source.find(needle).expect("needle present in fixture");
            start..start.checked_add(needle.len()).expect("bounded")
        }

        #[test]
        fn narrows_only_verus_exec_bodies_and_marks_const_fn_for_recheck() {
            let src = concat!(
                "\u{feff}#!/usr/bin/env rust-script\n",
                "#![expect(clippy::pub_use)]\n",
                "use vstd::prelude::*;\n",
                "verus! {\n",
                "#[inline]\n",
                "#[verifier::rlimit(5)]\n",
                "#[verifier(spinoff_prover, nonlinear)]\n",
                "pub fn pure_exec(x: u8) -> (r: u8)\n",
                "    requires x < 10,\n",
                "    ensures r == x + 1,\n",
                "{\n",
                "    x + 1\n",
                "}\n",
                "pub const fn const_exec(x: u8) -> (r: u8) ensures r == x { x + 0 }\n",
                "pub spec fn my_spec(x: int) -> int { x + 2 }\n",
                "pub proof fn my_proof() { assert(1 + 1 == 2); }\n",
                "pub broadcast proof fn my_bcast() ensures 2 + 2 == 4 {}\n",
                "}\n",
                "pub fn outside_verus() -> u8 { 66 }\n",
            );
            assert_eq!(
                extract_scope(&root_path(), src, span_of(src, "    x + 1")),
                Scope {
                    strategy: ScopeStrategy::Module {
                        module: root_path(),
                        recheck_crate_on_pass: false,
                    },
                }
            );
            assert_eq!(
                extract_scope(&root_path(), src, span_of(src, "x + 0")),
                Scope {
                    strategy: ScopeStrategy::Module {
                        module: root_path(),
                        recheck_crate_on_pass: true,
                    },
                }
            );
            for crate_only in [
                "x < 10",
                "r == x + 1",
                "x + 2",
                "1 + 1 == 2",
                "2 + 2 == 4",
                "66",
            ] {
                assert_eq!(
                    extract_scope(&root_path(), src, span_of(src, crate_only)).strategy,
                    ScopeStrategy::Crate,
                    "`{crate_only}` must require Crate scope"
                );
            }
        }

        #[test]
        fn fails_closed_on_non_allowlisted_attributes_at_every_level() {
            for attr_src in [
                "use vstd::prelude::*;\nverus! {\n#[vstd::contrib::auto_spec]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[contrib::auto_spec]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[auto_spec]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[verifier::allow_in_spec]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[verifier::broadcast_forall]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[verifier(external_body)]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[verifier(rlimit(5), external_body)]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[other::rlimit(5)]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[other(rlimit(5))]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[cfg_attr(feature = \"a\", inline)]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[unknown_proc_macro]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[::inline]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[verifier::external]\npub mod m { pub fn f(x: u8) -> u8 { x + 1 } }\n}\n",
                "#![custom_file_attr]\nuse vstd::prelude::*;\nverus! {\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#![custom_inner_attr]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[verifier()]\npub fn f(x: u8) -> u8 { x + 1 }\n}\n",
                "use vstd::prelude::*;\nverus! {\nstruct S;\n#[verifier::external]\nimpl S { pub fn f(x: u8) -> u8 { x + 1 } }\n}\n",
                "use vstd::prelude::*;\nverus! {\n#[verifier::external]\ntrait T { fn f(x: u8) -> u8 { x + 1 } }\n}\n",
            ] {
                assert_eq!(
                    extract_scope(&root_path(), attr_src, span_of(attr_src, "x + 1")).strategy,
                    ScopeStrategy::Crate,
                    "source must fail closed to Crate:\n{attr_src}"
                );
            }
        }

        #[test]
        fn fails_closed_when_whole_body_mutant_overlaps_nested_items_or_macros() {
            let src = concat!(
                "use vstd::prelude::*;\n",
                "verus! {\n",
                "pub fn outer_with_nested() -> u8 {\n",
                "    let pre = 11;\n",
                "    fn inner_exec(x: u8) -> u8 requires x < 9 { 88 }\n",
                "    const C: u8 = 55;\n",
                "    inner_exec(pre) + C\n",
                "}\n",
                "pub fn outer_with_macro() -> u8 {\n",
                "    macro_rules! m { () => { 1 }; }\n",
                "    m!()\n",
                "}\n",
                "pub fn outer_with_expr_macro() -> u8 {\n",
                "    let before = 17;\n",
                "    let v = vstd::open_local_invariant!(inv => inner => { 91 });\n",
                "    before + v\n",
                "}\n",
                "pub const fn const_outer() -> u8 {\n",
                "    fn inner_in_const() -> u8 { 33 }\n",
                "    inner_in_const()\n",
                "}\n",
                "}\n",
            );
            let sub = ModulePath::try_new(vec!["m".to_owned()]).expect("valid");
            let inner_start = src.find("fn inner_exec").expect("inner start");
            let inner_end = src
                .find("{ 88 }")
                .expect("inner end")
                .checked_add("{ 88 }".len())
                .expect("bounded");
            for outer_span in [
                span_of(src, "11"),
                span_of(src, "inner_exec(pre) + C"),
                inner_start.checked_sub(1).expect("before")..inner_start,
                inner_end..inner_end.checked_add(1).expect("after"),
                span_of(src, "17"),
            ] {
                assert_eq!(
                    extract_scope(&sub, src, outer_span).strategy,
                    ScopeStrategy::Module {
                        module: sub.clone(),
                        recheck_crate_on_pass: false,
                    }
                );
            }
            // Edit inside nested `inner_exec` body -> Module; edit in its `requires` -> Crate.
            assert_eq!(
                extract_scope(&sub, src, span_of(src, "88")).strategy,
                ScopeStrategy::Module {
                    module: sub.clone(),
                    recheck_crate_on_pass: false,
                }
            );
            assert_eq!(
                extract_scope(&sub, src, span_of(src, "x < 9")).strategy,
                ScopeStrategy::Crate
            );
            // Edit inside expression macro `vstd::open_local_invariant!(...)` -> Crate!
            assert_eq!(
                extract_scope(&sub, src, span_of(src, "91")).strategy,
                ScopeStrategy::Crate
            );
            // Edit inside nested `inner_in_const` -> Module with recheck_crate_on_pass = true.
            assert_eq!(
                extract_scope(&sub, src, span_of(src, "33")).strategy,
                ScopeStrategy::Module {
                    module: sub.clone(),
                    recheck_crate_on_pass: true,
                }
            );
            // Whole-body replacement overlapping nested `fn`/`const` -> Crate!
            let outer_body_start = src.find("    fn inner_exec").expect("outer body start");
            let outer_body_end = src
                .find("inner_exec(pre) + C")
                .expect("outer body end")
                .checked_add("inner_exec(pre) + C".len())
                .expect("bounded");
            assert_eq!(
                extract_scope(&sub, src, outer_body_start..outer_body_end).strategy,
                ScopeStrategy::Crate
            );
            // Whole-body replacement overlapping nested `macro_rules!` or `const` -> Crate!
            let macro_body_start = src.find("    macro_rules!").expect("macro start");
            let macro_body_end = src
                .find("m!()")
                .expect("macro end")
                .checked_add(4)
                .expect("bounded");
            assert_eq!(
                extract_scope(&sub, src, macro_body_start..macro_body_end).strategy,
                ScopeStrategy::Crate
            );
            assert_eq!(
                extract_scope(&sub, src, span_of(src, "55")).strategy,
                ScopeStrategy::Crate
            );
        }

        #[test]
        fn handles_empty_boundary_and_outside_verus_spans() {
            let src = "use vstd::prelude::*;\nverus! { pub fn eof() -> u8 { 9 } }";
            let pos = src.find('9').expect("9");
            let expected = ScopeStrategy::Module {
                module: root_path(),
                recheck_crate_on_pass: false,
            };
            assert_eq!(
                extract_scope(&root_path(), src, pos..pos).strategy,
                expected
            );
            assert_eq!(
                extract_scope(&root_path(), src, pos..pos.checked_add(1).expect("1")).strategy,
                expected
            );
            assert_eq!(
                extract_scope(
                    &root_path(),
                    src,
                    Range {
                        start: pos.checked_add(1).expect("1"),
                        end: pos,
                    },
                )
                .strategy,
                ScopeStrategy::Crate
            );
            assert_eq!(
                extract_scope(&root_path(), "fn broken(", 0..2).strategy,
                ScopeStrategy::Crate
            );
            let outside = "struct S; impl S { fn a() -> u8 { 1 } } trait T { fn b() -> u8 { 2 } } other_macro! { pub fn fake() -> u8 { 77 } }";
            for needle in ["1", "2", "77"] {
                assert_eq!(
                    extract_scope(&root_path(), outside, span_of(outside, needle)).strategy,
                    ScopeStrategy::Crate
                );
            }
        }
    }

    mod resolve_scopes {
        //! Resolve Verus module scopes with ancestor attribute checks and explicit fallback reasons.
        use super::super::{ModulePath, Scope, ScopeStrategy, resolve_scopes};
        use super::root_path;
        use crate::checkout::GitTreeId;
        use crate::execution::{Campaign, Challenge};
        use crate::mutation::{Candidate, MutantId, MutationCampaign};
        use crate::test_support::write_test_executable;
        use crate::workspace::{PackageName, SourcePath, TargetKind, TargetName};
        use std::env;
        use std::ffi::OsStr;
        use std::fs;
        use std::path::Path;

        fn make_fixture_challenge(
            id: &str,
            file: &str,
            src: &str,
            needle: &str,
            repl: &str,
        ) -> Challenge {
            let start = src.find(needle).expect("needle");
            Challenge {
                candidate: Candidate {
                    id: MutantId::try_new(id.to_owned()).expect("id"),
                    campaign: MutationCampaign::Exec,
                    package: PackageName::try_new("fx".to_owned()).expect("pkg"),
                    file: SourcePath::try_new(file.to_owned()).expect("path"),
                    function: None,
                    start,
                    end: start.checked_add(needle.len()).expect("end"),
                    original: needle.to_owned(),
                    replacement: repl.to_owned(),
                },
                external_property_prefixes: Vec::new(),
                external_property_target: None,
                external_unit_prefixes: Vec::new(),
                external_unit_target: None,
                target_kind: TargetKind::Lib,
                target_name: TargetName::try_new("fx".to_owned()).expect("target"),
                unit_prefixes: Vec::new(),
                property_prefixes: Vec::new(),
                verus_verified: true,
            }
        }

        /// Build a multi-file fixture with allowlisted, `cfg_attr`, and `external` child modules.
        fn make_multi_file_fixture(dir: &Path) -> (Campaign, Candidate, MutantId, &'static str) {
            fs::create_dir_all(dir.join("src")).expect("src dir");
            fs::write(
                dir.join("Cargo.toml"),
                "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"fx\"\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"fx\"\npath = \"src/bin.rs\"\n\n[[bin]]\nname = \"alt\"\npath = \"src/alt.rs\"\n",
            )
            .expect("manifest");
            fs::write(
                dir.join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"fx\"\nversion = \"0.1.0\"\n",
            )
            .expect("lock");
            let original_src = concat!(
                "pub mod other;\n",
                "#[cfg_attr(feature = \"a\", verifier::external)]\n",
                "pub mod gated;\n",
                "#[verifier::external]\n",
                "pub mod ext;\n",
                "::vstd::prelude::verus! {\n",
                "pub fn alpha(x: u8) -> u8 { x + 1 }\n",
                "}\n",
            );
            let child_src =
                "use vstd::prelude::*;\nverus! {\npub fn beta(x: u8) -> u8 { x + 2 }\n}\n";
            for (rel, body) in [
                ("src/lib.rs", original_src),
                ("src/other.rs", child_src),
                ("src/gated.rs", child_src),
                ("src/ext.rs", child_src),
                ("src/bin.rs", "fn main() {}\n"),
                ("src/alt.rs", "fn main() {}\n"),
                ("src/unowned.rs", original_src),
            ] {
                fs::write(dir.join(rel), body).expect("fixture source");
            }
            let m1 = make_fixture_challenge("M1", "src/lib.rs", original_src, "x + 1", "1");
            let m2 = make_fixture_challenge("M2", "src/other.rs", child_src, "+ 2", "- 2");
            let m_gated =
                make_fixture_challenge("M-gated", "src/gated.rs", child_src, "+ 2", "- 2");
            let m_ext = make_fixture_challenge("M-ext", "src/ext.rs", child_src, "+ 2", "- 2");
            let mut wrong_kind =
                make_fixture_challenge("M-kind", "src/lib.rs", original_src, "x + 1", "1");
            wrong_kind.target_kind = TargetKind::Bin;
            let mut wrong_name =
                make_fixture_challenge("M-name", "src/lib.rs", original_src, "x + 1", "1");
            wrong_name.target_name = TargetName::try_new("alt".to_owned()).expect("alt");
            let mut rust_only =
                make_fixture_challenge("M-rust", "src/lib.rs", original_src, "x + 1", "1");
            rust_only.candidate.campaign = MutationCampaign::Rust;
            let mut unverified =
                make_fixture_challenge("M-unver", "src/lib.rs", original_src, "x + 1", "1");
            unverified.verus_verified = false;
            let unowned =
                make_fixture_challenge("M-unowned", "src/unowned.rs", original_src, "x + 1", "1");
            let m1_cand = m1.candidate.clone();
            let m2_id = m2.candidate.id.clone();
            let campaign = Campaign {
                tree: GitTreeId::try_new("1".repeat(40)).expect("tree"),
                root: dir.to_path_buf(),
                output: dir.join("out"),
                selected: vec![
                    m1, m2, m_gated, m_ext, wrong_kind, wrong_name, rust_only, unverified, unowned,
                ],
            };
            fs::create_dir_all(&campaign.output).expect("out dir");
            (campaign, m1_cand, m2_id, original_src)
        }

        #[test]
        fn resolves_multi_file_targets_and_enforces_ancestor_mod_attributes() {
            let dir = tempfile::tempdir().expect("fixture dir");
            let (campaign, m1_cand, m2_id, original_src) = make_multi_file_fixture(dir.path());
            let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let resolved = resolve_scopes(&campaign, cargo.as_os_str(), None);
            assert_eq!(resolved.fallback_reason(), None);
            let root_scope = Scope {
                strategy: ScopeStrategy::Module {
                    module: root_path(),
                    recheck_crate_on_pass: false,
                },
            };
            let other_scope = Scope {
                strategy: ScopeStrategy::Module {
                    module: ModulePath::try_new(vec!["other".to_owned()]).expect("valid"),
                    recheck_crate_on_pass: false,
                },
            };
            assert_eq!(resolved.scopes().get(&m1_cand.id), Some(&root_scope));
            assert_eq!(resolved.scopes().get(&m2_id), Some(&other_scope));
            for id_str in ["M-gated", "M-ext", "M-kind", "M-name", "M-unowned"] {
                let id = MutantId::try_new(id_str.to_owned()).expect("id");
                assert_eq!(
                    resolved.scopes().get(&id),
                    Some(&Scope::crate_only()),
                    "{id_str} must fail closed to Crate"
                );
            }
            for id_str in ["M-rust", "M-unver"] {
                let id = MutantId::try_new(id_str.to_owned()).expect("id");
                assert!(!resolved.scopes().contains_key(&id));
            }
            // Mutate src/lib.rs with length-changing substitution and verify active restore.
            fs::write(
                dir.path().join("src/lib.rs"),
                original_src.replacen("x + 1", "1", 1),
            )
            .expect("mutated");
            let active = resolve_scopes(&campaign, cargo.as_os_str(), Some(&m1_cand));
            assert_eq!(active.fallback_reason(), None);
            assert_eq!(active.scopes().get(&m1_cand.id), Some(&root_scope));
            assert_eq!(active.scopes().get(&m2_id), Some(&other_scope));
        }

        #[test]
        fn reports_fallback_reason_when_cargo_metadata_fails() {
            let dir = tempfile::tempdir().expect("fixture dir");
            let campaign = Campaign {
                tree: GitTreeId::try_new("1".repeat(40)).expect("tree"),
                root: dir.path().to_path_buf(),
                output: dir.path().join("out"),
                selected: vec![make_fixture_challenge("M1", "src/lib.rs", "x", "x", "y")],
            };
            let failed = resolve_scopes(&campaign, OsStr::new("/nonexistent/cargo"), None);
            assert!(failed.scopes().is_empty());
            assert!(
                failed
                    .fallback_reason()
                    .is_some_and(|msg| msg.contains("cargo metadata spawn failed"))
            );
            let bad_cargo = dir.path().join("bad-cargo");
            write_test_executable(
                &bad_cargo,
                "#!/bin/sh\nprintf '{\"packages\":[]}\\n'\nexit 1\n",
            )
            .expect("write bad cargo");
            let exited = resolve_scopes(&campaign, bad_cargo.as_os_str(), None);
            assert!(exited.scopes().is_empty());
            assert!(
                exited
                    .fallback_reason()
                    .is_some_and(|msg| msg.contains("cargo metadata exited with"))
            );
            let empty = Campaign {
                selected: Vec::new(),
                ..campaign
            };
            let none = resolve_scopes(&empty, OsStr::new("/nonexistent/cargo"), None);
            assert!(none.scopes().is_empty() && none.fallback_reason().is_none());
        }

        #[test]
        fn fails_closed_when_source_file_is_mounted_at_multiple_paths() {
            let dir = tempfile::tempdir().expect("multi-path dir");
            fs::create_dir_all(dir.path().join("src")).expect("src dir");
            fs::write(
                dir.path().join("Cargo.toml"),
                "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"fx\"\npath = \"src/lib.rs\"\n",
            )
            .expect("manifest");
            fs::write(
                dir.path().join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"fx\"\nversion = \"0.1.0\"\n",
            )
            .expect("lock");
            fs::write(
                dir.path().join("src/lib.rs"),
                "#[path = \"shared.rs\"]\npub mod first;\n#[path = \"shared.rs\"]\npub mod second;\n",
            )
            .expect("lib");
            let shared_src =
                "use vstd::prelude::*;\nverus! {\npub fn shared(x: u8) -> u8 { x + 1 }\n}\n";
            fs::write(dir.path().join("src/shared.rs"), shared_src).expect("shared");
            let item =
                make_fixture_challenge("M-shared", "src/shared.rs", shared_src, "x + 1", "1");
            let id = item.candidate.id.clone();
            let campaign = Campaign {
                tree: GitTreeId::try_new("4".repeat(40)).expect("tree"),
                root: dir.path().to_path_buf(),
                output: dir.path().join("out"),
                selected: vec![item],
            };
            let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let resolved = resolve_scopes(&campaign, cargo.as_os_str(), None);
            assert_eq!(resolved.scopes().get(&id), Some(&Scope::crate_only()));
        }

        #[test]
        fn fails_closed_on_duplicate_cfg_gated_ancestor_mod_declarations() {
            let dir = tempfile::tempdir().expect("dup mod dir");
            fs::create_dir_all(dir.path().join("src")).expect("src dir");
            fs::write(
                dir.path().join("Cargo.toml"),
                "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"fx\"\npath = \"src/lib.rs\"\n",
            )
            .expect("manifest");
            fs::write(
                dir.path().join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"fx\"\nversion = \"0.1.0\"\n",
            )
            .expect("lock");
            fs::write(
                dir.path().join("src/lib.rs"),
                concat!(
                    "#[cfg(not(feature = \"a\"))]\n",
                    "pub mod dup;\n",
                    "#[cfg(feature = \"a\")]\n",
                    "#[verifier::external]\n",
                    "pub mod dup;\n",
                    "#[cfg(any())]\n",
                    "mod masked {}\n",
                    "#[cfg_attr(all(), verifier::external)]\n",
                    "mod masked;\n",
                ),
            )
            .expect("lib");
            let child_src =
                "use vstd::prelude::*;\nverus! {\npub fn inner(x: u8) -> u8 { x + 1 }\n}\n";
            fs::write(dir.path().join("src/dup.rs"), child_src).expect("dup");
            fs::write(dir.path().join("src/masked.rs"), child_src).expect("masked");
            let dup = make_fixture_challenge("M-dup", "src/dup.rs", child_src, "x + 1", "1");
            let masked =
                make_fixture_challenge("M-masked", "src/masked.rs", child_src, "x + 1", "1");
            let dup_id = dup.candidate.id.clone();
            let masked_id = masked.candidate.id.clone();
            let campaign = Campaign {
                tree: GitTreeId::try_new("5".repeat(40)).expect("tree"),
                root: dir.path().to_path_buf(),
                output: dir.path().join("out"),
                selected: vec![dup, masked],
            };
            let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let resolved = resolve_scopes(&campaign, cargo.as_os_str(), None);
            assert_eq!(resolved.scopes().get(&dup_id), Some(&Scope::crate_only()));
            assert_eq!(
                resolved.scopes().get(&masked_id),
                Some(&Scope::crate_only())
            );
        }

        #[test]
        fn fails_closed_on_attributed_verus_wrapper_and_allowlisted_duplicate_mods() {
            let dir = tempfile::tempdir().expect("wrapped dup mod dir");
            fs::create_dir_all(dir.path().join("src")).expect("src dir");
            fs::write(
                dir.path().join("Cargo.toml"),
                "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"fx\"\npath = \"src/lib.rs\"\n",
            )
            .expect("manifest");
            fs::write(
                dir.path().join("Cargo.lock"),
                "version = 4\n\n[[package]]\nname = \"fx\"\nversion = \"0.1.0\"\n",
            )
            .expect("lock");
            fs::write(
                dir.path().join("src/lib.rs"),
                concat!(
                    "#[cfg(any())]\n",
                    "::vstd::prelude::verus! { mod wrapped {} }\n",
                    "mod wrapped;\n",
                    "#[cfg(not(feature = \"a\"))]\n",
                    "pub mod both_ok;\n",
                    "#[cfg(feature = \"a\")]\n",
                    "pub mod both_ok;\n",
                ),
            )
            .expect("lib");
            let child_src =
                "use vstd::prelude::*;\nverus! {\npub fn inner(x: u8) -> u8 { x + 1 }\n}\n";
            fs::write(dir.path().join("src/wrapped.rs"), child_src).expect("wrapped");
            fs::write(dir.path().join("src/both_ok.rs"), child_src).expect("both_ok");
            let wrapped =
                make_fixture_challenge("M-wrapped", "src/wrapped.rs", child_src, "x + 1", "1");
            let both_ok =
                make_fixture_challenge("M-both-ok", "src/both_ok.rs", child_src, "x + 1", "1");
            let wrapped_id = wrapped.candidate.id.clone();
            let both_ok_id = both_ok.candidate.id.clone();
            let campaign = Campaign {
                tree: GitTreeId::try_new("6".repeat(40)).expect("tree"),
                root: dir.path().to_path_buf(),
                output: dir.path().join("out"),
                selected: vec![wrapped, both_ok],
            };
            let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let resolved = resolve_scopes(&campaign, cargo.as_os_str(), None);
            assert_eq!(
                resolved.scopes().get(&wrapped_id),
                Some(&Scope::crate_only())
            );
            assert_eq!(
                resolved.scopes().get(&both_ok_id),
                Some(&Scope::crate_only())
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    #![expect(
        clippy::expect_used,
        reason = "generated valid identifiers and fixtures must construct cleanly"
    )]
    //! Property checks for Verus module-scope planning.

    /// Construct the crate-root `ModulePath` in property tests.
    fn root_path() -> super::ModulePath {
        super::ModulePath::try_new(Vec::new()).expect("empty root module path is valid")
    }

    mod valid_ident_segment {
        //! Generated valid segments pass `ValidIdentSegment::check`; malformed tokens fail.

        mod predicate {
            //! `verin::Predicate<str>` properties for `ValidIdentSegment`.

            mod check {
                //! Validate generated `&str` identifier segments.

                mod str {
                    //! Prefix-guarded generated identifiers pass; invalid tokens fail predicate and serde.
                    use super::super::super::super::super::{
                        BadIdentSegment, IdentSegment, ValidIdentSegment,
                    };
                    use crate::discovery::test_support::cases;
                    use verin::Predicate as _;
                    proptest::proptest! {
                        #![proptest_config(cases(4))]
                        #[test]
                        fn round_trips_valid_and_rejects_malformed(
                            suffix in "[a-z0-9_]{1,6}",
                            bad in "[0-9\\*:\\-][a-z0-9_\\*:\\-]{0,5}",
                        ) {
                            let valid = format!("id_{suffix}");
                            assert_eq!(ValidIdentSegment::check(&valid), Ok(()));
                            let seg = IdentSegment::try_new(valid.clone()).expect("valid");
                            assert_eq!(seg.as_inner(), &valid);
                            let json = serde_json::to_string(&seg).expect("serialize");
                            assert_eq!(serde_json::from_str::<IdentSegment>(&json).expect("deserialize"), seg);
                            assert_eq!(ValidIdentSegment::check(&bad), Err(BadIdentSegment));
                            let bad_json = serde_json::to_string(&bad).expect("bad json");
                            let _err = serde_json::from_str::<IdentSegment>(&bad_json)
                                .expect_err("malformed segment must fail deserialization");
                        }
                    }
                }
            }
        }
    }

    mod scope_resolution {
        //! Parameterized properties on `ScopeResolution` accessors.

        mod fallback_reason {
            //! Returns the exact generated diagnostic string.
            use super::super::super::ScopeResolution;
            use crate::discovery::test_support::cases;
            use std::collections::BTreeMap;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn exposes_generated_reason(reason in "[a-z0-9 _:-]{1,16}") {
                    let res = ScopeResolution {
                        fallback_reason: Some(reason.clone()),
                        scopes: BTreeMap::new(),
                    };
                    assert_eq!(res.fallback_reason(), Some(reason.as_str()));
                }
            }
        }

        mod scopes {
            //! Preserves any generated mutant entry in the returned map.
            use super::super::super::{Scope, ScopeResolution};
            use crate::discovery::test_support::cases;
            use crate::mutation::MutantId;
            use std::collections::BTreeMap;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn exposes_generated_entry(suffix in "[a-z0-9]{1,6}") {
                    let id = MutantId::try_new(format!("m-{suffix}")).expect("id");
                    let mut map = BTreeMap::new();
                    let _prev = map.insert(id.clone(), Scope::crate_only());
                    let res = ScopeResolution {
                        fallback_reason: None,
                        scopes: map,
                    };
                    assert_eq!(res.scopes().get(&id), Some(&Scope::crate_only()));
                }
            }
        }
    }

    mod nested_item_finder {
        //! Parameterized properties on `NestedItemFinder` visitor callbacks.

        mod visit {
            //! Generated overlapping nested items and macros widen cleanly.

            mod visit_item {
                //! Generated nested const items overlapping `target` resolve to `Crate`.
                use super::super::super::super::{NestedItemFinder, ScopeStrategy};
                use super::super::super::root_path;
                use crate::discovery::test_support::cases;
                use verus_syn::Block;
                use verus_syn::visit::Visit as _;
                proptest::proptest! {
                    #![proptest_config(cases(4))]
                    #[test]
                    fn fails_closed_on_generated_nested_const(suffix in "[A-Z0-9_]{1,5}") {
                        let src = format!("{{ const C_{suffix}: u8 = 7; 0 }}");
                        let block = verus_syn::parse_str::<Block>(&src).expect("parse block");
                        let pos = src.find('7').expect("7");
                        let target = pos..pos.checked_add(1).expect("end");
                        let module = root_path();
                        let mut finder = NestedItemFinder {
                            module: &module,
                            outer_const: false,
                            result: None,
                            target: &target,
                        };
                        finder.visit_block(&block);
                        assert_eq!(finder.result, Some(ScopeStrategy::Crate));
                    }
                }
            }

            mod visit_expr_macro {
                //! Generated overlapping expression macros resolve to `Crate`; non-overlapping spans leave `None`.
                use super::super::super::super::{NestedItemFinder, ScopeStrategy};
                use super::super::super::root_path;
                use crate::discovery::test_support::cases;
                use verus_syn::Block;
                use verus_syn::visit::Visit as _;
                proptest::proptest! {
                    #![proptest_config(cases(4))]
                    #[test]
                    fn fails_closed_on_generated_expr_macro(suffix in "[a-z0-9_]{1,5}") {
                        let src = format!("{{ let _ = mac_{suffix}!(9); 0 }}");
                        let block = verus_syn::parse_str::<Block>(&src).expect("parse block");
                        let pos = src.rfind('9').expect("9");
                        let target = pos..pos.checked_add(1).expect("end");
                        let module = root_path();
                        let mut finder = NestedItemFinder {
                            module: &module,
                            outer_const: false,
                            result: None,
                            target: &target,
                        };
                        finder.visit_block(&block);
                        assert_eq!(finder.result, Some(ScopeStrategy::Crate));
                        let miss_pos = src.rfind('0').expect("0");
                        let miss_target = miss_pos..miss_pos.checked_add(1).expect("end");
                        let mut miss_finder = NestedItemFinder {
                            module: &module,
                            outer_const: false,
                            result: None,
                            target: &miss_target,
                        };
                        miss_finder.visit_block(&block);
                        assert_eq!(miss_finder.result, None);
                    }
                }
            }

            mod visit_stmt_macro {
                //! Generated overlapping statement macros resolve to `Crate`; non-overlapping spans leave `None`.
                use super::super::super::super::{NestedItemFinder, ScopeStrategy};
                use super::super::super::root_path;
                use crate::discovery::test_support::cases;
                use verus_syn::Block;
                use verus_syn::visit::Visit as _;
                proptest::proptest! {
                    #![proptest_config(cases(4))]
                    #[test]
                    fn fails_closed_on_generated_stmt_macro(suffix in "[a-z0-9_]{1,5}") {
                        let src = format!("{{ mac_{suffix}!(9); 0 }}");
                        let block = verus_syn::parse_str::<Block>(&src).expect("parse block");
                        let pos = src.rfind('9').expect("9");
                        let target = pos..pos.checked_add(1).expect("end");
                        let module = root_path();
                        let mut finder = NestedItemFinder {
                            module: &module,
                            outer_const: false,
                            result: None,
                            target: &target,
                        };
                        finder.visit_block(&block);
                        assert_eq!(finder.result, Some(ScopeStrategy::Crate));
                        let miss_pos = src.rfind('0').expect("0");
                        let miss_target = miss_pos..miss_pos.checked_add(1).expect("end");
                        let mut miss_finder = NestedItemFinder {
                            module: &module,
                            outer_const: false,
                            result: None,
                            target: &miss_target,
                        };
                        miss_finder.visit_block(&block);
                        assert_eq!(miss_finder.result, None);
                    }
                }
            }
        }
    }

    mod module_path {
        //! Parameterized properties on constructive `ModulePath`.

        mod try_new {
            //! Any valid identifier segments construct and round-trip through serde.
            use super::super::super::ModulePath;
            use crate::discovery::test_support::cases;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn accepts_generated_segments(first in "[a-z0-9_]{1,5}", second in "[a-z0-9_]{1,5}") {
                    let seg_a = format!("m_{first}");
                    let seg_b = format!("m_{second}");
                    let path = ModulePath::try_new(vec![seg_a.clone(), seg_b.clone()]).expect("valid");
                    assert_eq!(path.joined().as_deref(), Some(format!("{seg_a}::{seg_b}").as_str()));
                    let json = serde_json::to_string(&path).expect("serialize");
                    assert_eq!(serde_json::from_str::<ModulePath>(&json).expect("deserialize"), path);
                }
            }
        }

        mod child {
            //! Appending a valid generated identifier extends the joined path.
            use super::super::super::IdentSegment;
            use super::super::root_path;
            use crate::discovery::test_support::cases;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn extends_generated_child(suffix in "[a-z0-9_]{1,6}") {
                    let name = format!("m_{suffix}");
                    let path = root_path().child(IdentSegment::try_new(name.clone()).expect("seg"));
                    assert_eq!(path.joined(), Some(name));
                }
            }
        }

        mod joined {
            //! Joining two generated segments places `::` between them.
            use super::super::super::ModulePath;
            use crate::discovery::test_support::cases;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn joins_generated_pair(first in "[a-z0-9_]{1,5}", second in "[a-z0-9_]{1,5}") {
                    let seg_a = format!("m_{first}");
                    let seg_b = format!("m_{second}");
                    let path = ModulePath::try_new(vec![seg_a.clone(), seg_b.clone()]).expect("valid");
                    assert_eq!(path.joined(), Some(format!("{seg_a}::{seg_b}")));
                }
            }
        }
    }

    mod verify_scope {
        //! Parameterized properties on constructive `VerifyScope` helpers.

        mod allows_partial_summary {
            //! Module scopes permit partial summaries; Crate forbids them.
            use super::super::super::{ModulePath, VerifyScope};
            use crate::discovery::test_support::cases;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn permits_partial_on_generated_modules(suffix in "[a-z0-9_]{1,6}") {
                    let module = ModulePath::try_new(vec![format!("m_{suffix}")]).expect("valid");
                    assert!(VerifyScope::Module { module }.allows_partial_summary());
                    assert!(!VerifyScope::Crate.allows_partial_summary());
                }
            }
        }

        mod next_fallback {
            //! Any generated Module widens directly to Crate.
            use super::super::super::{ModulePath, VerifyScope};
            use crate::discovery::test_support::cases;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn widens_generated_module_to_crate(suffix in "[a-z0-9_]{1,6}") {
                    let scope = VerifyScope::Module {
                        module: ModulePath::try_new(vec![format!("m_{suffix}")]).expect("valid"),
                    };
                    assert_eq!(scope.next_fallback(), Some(VerifyScope::Crate));
                }
            }
        }

        mod as_json {
            //! Telemetry JSON includes the generated module name.
            use super::super::super::{ModulePath, VerifyScope};
            use crate::discovery::test_support::cases;
            use serde_json::json;
            proptest::proptest! {
                #![proptest_config(cases(4))]
                #[test]
                fn formats_generated_module(suffix in "[a-z0-9_]{1,6}") {
                    let name = format!("m_{suffix}");
                    let scope = VerifyScope::Module {
                        module: ModulePath::try_new(vec![name.clone()]).expect("valid"),
                    };
                    assert_eq!(scope.as_json(), json!({"kind": "module", "module": name}));
                }
            }
        }
    }

    mod initial_mutant_scope {
        //! Strategy mapping preserves generated module paths and recheck flags.
        use super::super::{ModulePath, Scope, ScopeStrategy, VerifyScope, initial_mutant_scope};
        use crate::discovery::test_support::cases;
        use proptest::bool::ANY;
        proptest::proptest! {
            #![proptest_config(cases(4))]
            #[test]
            fn preserves_generated_module(suffix in "[a-z0-9_]{1,6}", recheck in ANY) {
                let module = ModulePath::try_new(vec![format!("m_{suffix}")]).expect("valid");
                let scope = Scope {
                    strategy: ScopeStrategy::Module {
                        module: module.clone(),
                        recheck_crate_on_pass: recheck,
                    },
                };
                assert_eq!(
                    initial_mutant_scope(Some(&scope)),
                    (VerifyScope::Module { module }, recheck)
                );
            }
        }
    }

    mod is_selector_mismatch {
        //! Generated missing module names are detected as selector mismatches.
        use super::super::is_selector_mismatch;
        use crate::discovery::test_support::cases;
        proptest::proptest! {
            #![proptest_config(cases(4))]
            #[test]
            fn classifies_generated_names(suffix in "[a-z0-9_]{1,6}") {
                let name = format!("m_{suffix}");
                assert!(is_selector_mismatch(
                    "",
                    &format!("error: could not find module {name} specified by --verify-module")
                ));
                assert!(!is_selector_mismatch("", &format!("note: could not find module {name}")));
            }
        }
    }

    mod restore_original {
        //! Round-tripping any generated ASCII replacement restores the exact original string.
        use super::super::restore_original;
        use crate::discovery::test_support::cases;
        use crate::mutation::{Candidate, MutantId, MutationCampaign};
        use crate::workspace::{PackageName, SourcePath};
        proptest::proptest! {
            #![proptest_config(cases(4))]
            #[test]
            fn restores_generated_substitutions(
                prefix in "[a-z]{0,8}",
                orig in "[a-z]{1,6}",
                repl in "[0-9]{0,6}",
                suffix in "[a-z]{0,8}",
            ) {
                let original_doc = format!("{prefix}{orig}{suffix}");
                let mutated_doc = format!("{prefix}{repl}{suffix}");
                let candidate = Candidate {
                    id: MutantId::try_new("M1".to_owned()).expect("id"),
                    campaign: MutationCampaign::Exec,
                    package: PackageName::try_new("pkg".to_owned()).expect("pkg"),
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                    function: None,
                    start: prefix.len(),
                    end: prefix.len().checked_add(orig.len()).expect("bounded"),
                    original: orig,
                    replacement: repl,
                };
                assert_eq!(restore_original(&mutated_doc, &candidate), Some(original_doc));
            }
        }
    }

    mod extract_scope {
        //! Generated Verus functions extract to `ScopeStrategy::Module`.
        use super::super::{Scope, ScopeStrategy, extract_scope};
        use super::root_path;
        use crate::discovery::test_support::cases;
        use proptest::bool::ANY;
        proptest::proptest! {
            #![proptest_config(cases(4))]
            #[test]
            fn extracts_generated_verus_bodies(
                suffix in "[a-z0-9_]{1,6}",
                const_fn in ANY,
            ) {
                let name = format!("fn_{suffix}");
                let kw = if const_fn { "const " } else { "" };
                let src = format!(
                    "use vstd::prelude::*;\nverus! {{\npub {kw}fn {name}(x: u8) -> u8 {{ x + 1 }}\n}}\n"
                );
                let start = src.find("x + 1").expect("body");
                let end = start.checked_add(5).expect("end");
                assert_eq!(
                    extract_scope(&root_path(), &src, start..end),
                    Scope {
                        strategy: ScopeStrategy::Module {
                            module: root_path(),
                            recheck_crate_on_pass: const_fn,
                        },
                    }
                );
            }
        }
    }

    mod resolve_scopes {
        //! Generated Verus functions resolve end-to-end through `resolve_scopes`.
        use super::super::{Scope, ScopeStrategy, resolve_scopes};
        use super::root_path;
        use crate::checkout::GitTreeId;
        use crate::discovery::test_support::cases;
        use crate::execution::{Campaign, Challenge};
        use crate::mutation::{Candidate, MutantId, MutationCampaign};
        use crate::workspace::{PackageName, SourcePath, TargetKind, TargetName};
        use std::env;
        use std::fs;
        proptest::proptest! {
            #![proptest_config(cases(2))]
            #[test]
            fn resolves_generated_verus_modules(suffix in "[a-z0-9_]{1,6}") {
                let name = format!("fn_{suffix}");
                let dir = tempfile::tempdir().expect("fixture dir");
                fs::create_dir_all(dir.path().join("src")).expect("src");
                fs::write(
                    dir.path().join("Cargo.toml"),
                    "[package]\nname = \"fx\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nname = \"fx\"\npath = \"src/lib.rs\"\n",
                ).expect("manifest");
                fs::write(
                    dir.path().join("Cargo.lock"),
                    "version = 4\n\n[[package]]\nname = \"fx\"\nversion = \"0.1.0\"\n",
                ).expect("lock");
                let src = format!(
                    "use vstd::prelude::*;\nverus! {{\npub fn {name}(x: u8) -> u8 {{ x + 1 }}\n}}\n"
                );
                fs::write(dir.path().join("src/lib.rs"), &src).expect("src");
                let start = src.find("x + 1").expect("body");
                let candidate = Candidate {
                    id: MutantId::try_new("M1".to_owned()).expect("id"),
                    campaign: MutationCampaign::Exec,
                    package: PackageName::try_new("fx".to_owned()).expect("pkg"),
                    file: SourcePath::try_new("src/lib.rs".to_owned()).expect("path"),
                    function: None,
                    start,
                    end: start.checked_add(5).expect("end"),
                    original: "x + 1".to_owned(),
                    replacement: "x - 1".to_owned(),
                };
                let challenge = Challenge {
                    candidate: candidate.clone(),
                    external_property_prefixes: Vec::new(),
                    external_property_target: None,
                    external_unit_prefixes: Vec::new(),
                    external_unit_target: None,
                    target_kind: TargetKind::Lib,
                    target_name: TargetName::try_new("fx".to_owned()).expect("target"),
                    unit_prefixes: Vec::new(),
                    property_prefixes: Vec::new(),
                    verus_verified: true,
                };
                let campaign = Campaign {
                    tree: GitTreeId::try_new("3".repeat(40)).expect("tree"),
                    root: dir.path().to_path_buf(),
                    output: dir.path().join("out"),
                    selected: vec![challenge],
                };
                let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
                let resolved = resolve_scopes(&campaign, cargo.as_os_str(), None);
                assert_eq!(
                    resolved.scopes().get(&candidate.id),
                    Some(&Scope {
                        strategy: ScopeStrategy::Module {
                            module: root_path(),
                            recheck_crate_on_pass: false,
                        },
                    })
                );
            }
        }
    }
}
