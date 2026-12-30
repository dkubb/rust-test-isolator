//! Locate source files in the actual library and binary module graphs.

#[cfg(test)]
mod proptests;
#[cfg(test)]
pub(super) mod test_support;
#[cfg(test)]
mod tests;

use core::cmp::Ordering;
use std::path::{Path, PathBuf};

use serde_json::Value;
use verus_syn::{Expr, Item, Lit, Meta, Token, parse::ParseStream, punctuated::Punctuated};

use super::alloc::collections::BTreeSet;
use super::{
    ExternalTestTarget, ExternalTestTargets, PackageName, TargetKey, TargetName, WorkspaceError,
};
use crate::{foundation::is_verus_wrapper, parser::parse_file};

/// Three-valued evaluation of a `#[cfg(...)]` predicate against the host compilation target.
#[derive(Clone, Copy, Eq, PartialEq)]
enum CfgTruth {
    /// Predicate evaluates to `false` on the host target.
    False,
    /// Predicate evaluates to `true` on the host target.
    True,
    /// Predicate depends on features or custom cfgs not resolved to a host constant.
    Unknown,
}

impl CfgTruth {
    /// Convert a known host Boolean into its three-valued truth constant.
    const fn from_bool(value: bool) -> Self {
        if value { Self::True } else { Self::False }
    }

    /// Negate a three-valued predicate (`not(...)`).
    const fn invert(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }
}

/// A `cfg(...)` predicate, including Rust 1.88+ Boolean literals.
enum CfgPredicate {
    /// Boolean literal `true` or `false`.
    Bool(bool),
    /// Any other configuration predicate.
    Meta(Box<Meta>),
}

/// Classification explaining why a Rust source outside testable production targets is skipped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with driver diff-scope filtering"
)]
pub(crate) enum NonProductionReason {
    /// Cargo library or binary target disabled by features or `test = false`.
    IneligibleCargoTarget,
    /// Non-production Cargo target (integration test, example, benchmark, or build script).
    NonProductionCargoTarget,
    /// Source file under a standalone non-workspace Cargo package.
    NonWorkspaceCargoPackage,
}

impl NonProductionReason {
    /// Stable human-readable label recorded in run reports for skipped non-production files.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::IneligibleCargoTarget => "ineligible Cargo target",
            Self::NonProductionCargoTarget => "non-production Cargo target",
            Self::NonWorkspaceCargoPackage => "non-workspace Cargo package",
        }
    }
}

/// Whether a Cargo library or binary target can be built and tested under default features.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TargetEligibility {
    /// Requires at least one Cargo feature not enabled by `features.default`.
    InactiveFeatures,
    /// Active under default features and builds unit tests (`test != false`).
    Testable,
    /// Active under default features, but disables unit tests (`test = false`).
    TestsDisabled,
}

/// Physical source and its logical module path from a particular target root.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) struct ModuleFile {
    /// Directory containing this file's ordinary child modules.
    directory: PathBuf,
    /// Canonical source file location.
    file: PathBuf,
    /// Module in which this file begins.
    module: Vec<String>,
}

impl ModuleFile {
    /// Directory containing this file's ordinary child modules.
    #[must_use]
    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    /// Canonical source file location.
    #[must_use]
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }

    /// Module in which this file begins.
    #[must_use]
    pub(crate) fn module(&self) -> &[String] {
        &self.module
    }
}

/// Supported Cargo target kind for mutation and verification scoping.
#[verin::closed_set]
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum TargetKind {
    /// Binary crate target.
    #[verin(wire = "bin")]
    Bin,
    /// C-compatible dynamic library target.
    #[verin(wire = "cdylib")]
    Cdylib,
    /// Rust dynamic library target.
    #[verin(wire = "dylib")]
    Dylib,
    /// Default library crate target.
    #[verin(wire = "lib")]
    Lib,
    /// Procedural macro library target.
    #[verin(wire = "proc-macro")]
    ProcMacro,
    /// Rust static archive library target.
    #[verin(wire = "rlib")]
    Rlib,
    /// C-compatible static library target.
    #[verin(wire = "staticlib")]
    Staticlib,
}

/// A Cargo target that includes the source file, with its crate-relative module path.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::arbitrary_source_item_ordering,
    reason = "keep Target public identity fields grouped ahead of private provenance"
)]
#[expect(
    clippy::partial_pub_fields,
    reason = "the resolver owns source provenance and callers can read target identity"
)]
pub struct Target {
    /// Cargo target kind.
    pub kind: TargetKind,
    /// Name of the library or binary target.
    pub name: TargetName,
    /// Name accepted by Cargo's package selector.
    pub package: PackageName,
    /// Physical source and its child module directory.
    source: ModuleFile,
    /// File containing the production owners, for an external suite.
    owner: Option<ModuleFile>,
}

impl Target {
    /// Canonical `(package, kind, name)` identity for this Cargo target.
    #[must_use]
    #[inline]
    pub fn key(&self) -> TargetKey {
        TargetKey::new(self.package.clone(), self.kind, self.name.clone())
    }

    /// Lexical module path from this target's root.
    #[must_use]
    #[inline]
    pub fn module(&self) -> &[String] {
        self.source.module()
    }

    /// Absolute directory in which this source declares ordinary child modules.
    #[must_use]
    #[inline]
    pub fn module_dir(&self) -> &Path {
        &self.source.directory
    }

    /// Enclosing production file when this target points to an external test suite.
    #[must_use]
    pub(crate) const fn owner(&self) -> Option<&ModuleFile> {
        self.owner.as_ref()
    }

    /// Physical source provenance of this target.
    #[must_use]
    pub(crate) const fn source(&self) -> &ModuleFile {
        &self.source
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "Ord default max/min/clamp helpers delegate to cmp"
)]
impl Ord for Target {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        (
            self.kind,
            self.module(),
            &self.name,
            &self.package,
            &self.source,
            &self.owner,
        )
            .cmp(&(
                other.kind,
                other.module(),
                &other.name,
                &other.package,
                &other.source,
                &other.owner,
            ))
    }
}

#[expect(
    clippy::missing_trait_methods,
    reason = "PartialOrd default lt/le/gt/ge helpers delegate to partial_cmp"
)]
impl PartialOrd for Target {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Collect every production source file across testable workspace library and binary targets.
///
/// # Errors
///
/// Rejects unreadable sources and ambiguous or unresolved module declarations.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling driver and selection modules"
)]
pub(crate) fn all_production_targets_at<Read>(
    root: &Path,
    metadata: &Value,
    read: &Read,
) -> Result<Vec<Target>, WorkspaceError>
where
    Read: Fn(&Path) -> Result<Option<Vec<u8>>, WorkspaceError>,
{
    use std::io::ErrorKind;
    let canonical = match root.canonicalize() {
        Ok(existing) => existing,
        Err(error) if error.kind() == ErrorKind::NotFound && root.is_absolute() => root.to_owned(),
        Err(error) => return Err(WorkspaceError::Io(error)),
    };
    let reader = |absolute: &Path| {
        let relative = absolute.strip_prefix(&canonical)?;
        read(relative)
    };
    let mut found = BTreeSet::new();
    for package in workspace_member_packages(metadata)? {
        let default_features = default_package_features(package)?;
        let targets = package["targets"]
            .as_array()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "targets" })?;
        for target in targets {
            let Some(kind) = target_kind(target)? else {
                continue;
            };
            if target_eligibility(&default_features, target)? != TargetEligibility::Testable {
                let _: &str = field(target, "src_path")?;
                continue;
            }
            let (_, relative) = target_source_path(root, &canonical, target)?;
            let source = canonical.join(&relative);
            let target_directory = source
                .parent()
                .ok_or(WorkspaceError::TargetSourceNoDirectory)?;
            let mut modules = BTreeSet::new();
            let input = reader(&source)?.ok_or_else(|| WorkspaceError::MissingCargoSource {
                path: source.clone(),
            })?;
            find_file(
                &source,
                target_directory,
                &[],
                None,
                None,
                &mut Vec::new(),
                &mut modules,
                &reader,
                &input,
            )?;
            for (source_file, owner) in modules {
                if owner.is_none() {
                    found.insert(Target {
                        package: parse_package_name(package)?,
                        name: parse_target_name(target)?,
                        kind,
                        owner: None,
                        source: source_file,
                    });
                }
            }
        }
    }
    Ok(found.into_iter().collect())
}

/// Follow Cargo's module graph using only files in the captured working tree.
///
/// # Errors
///
/// Rejects unreadable sources and ambiguous or unresolved module declarations.
#[inline]
pub fn source_targets_at<Read>(
    root: &Path,
    path: &Path,
    metadata: &Value,
    read: &Read,
) -> Result<Vec<Target>, WorkspaceError>
where
    Read: Fn(&Path) -> Result<Option<Vec<u8>>, WorkspaceError>,
{
    use std::io::ErrorKind;
    let canonical = match root.canonicalize() {
        Ok(existing) => existing,
        Err(error) if error.kind() == ErrorKind::NotFound && root.is_absolute() => root.to_owned(),
        Err(error) => return Err(WorkspaceError::Io(error)),
    };
    let raw = workspace_relative(root, &canonical, path)?;
    let requested = normalize_relative(raw, false, path)?;
    source_targets_from(
        root,
        &canonical,
        &requested,
        path,
        metadata,
        &|_| Ok(()),
        read,
    )
}

/// Strip the caller or canonical checkout root from an absolute path without reading disk.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) fn workspace_relative<'input>(
    root: &Path,
    canonical: &Path,
    path: &'input Path,
) -> Result<&'input Path, WorkspaceError> {
    if !path.is_absolute() {
        return Ok(path);
    }
    path.strip_prefix(root)
        .or_else(|_| path.strip_prefix(canonical))
        .map_err(|source| WorkspaceError::SourceOutsideWorkspacePrefix {
            path: path.to_path_buf(),
            source,
        })
}

/// Normalize `.` components and optionally collapse `..` components while staying inside the workspace.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) fn normalize_relative(
    relative: &Path,
    allow_parent: bool,
    display: &Path,
) -> Result<PathBuf, WorkspaceError> {
    use std::path::Component;
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir if allow_parent => {
                if !normalized.pop() {
                    return Err(WorkspaceError::SourceOutsideWorkspace {
                        path: display.to_path_buf(),
                    });
                }
            }
            Component::ParentDir => {
                return Err(WorkspaceError::CapturedParentComponent {
                    path: display.to_path_buf(),
                });
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(WorkspaceError::SourceOutsideWorkspace {
                    path: display.to_path_buf(),
                });
            }
        }
    }
    Ok(normalized)
}

/// Metadata and the physical source files may use different spellings for the same checkout root.
pub(super) fn source_targets_from(
    root: &Path,
    canonical: &Path,
    requested: &Path,
    display: &Path,
    metadata: &Value,
    verify_declared: &impl Fn(&Path) -> Result<(), WorkspaceError>,
    read: &impl Fn(&Path) -> Result<Option<Vec<u8>>, WorkspaceError>,
) -> Result<Vec<Target>, WorkspaceError> {
    let wanted = canonical.join(requested);
    let reader = |absolute: &Path| {
        let relative = absolute.strip_prefix(canonical)?;
        read(relative)
    };
    let mut found = BTreeSet::new();
    let mut skipped_match = None;
    for package in workspace_member_packages(metadata)? {
        let default_features = default_package_features(package)?;
        let targets = package["targets"]
            .as_array()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "targets" })?;
        for target in targets {
            let Some(kind) = target_kind(target)? else {
                continue;
            };
            let eligibility = target_eligibility(&default_features, target)?;
            if eligibility != TargetEligibility::Testable {
                let _: &str = field(target, "src_path")?;
                if target_source_path(root, canonical, target)
                    .is_ok_and(|(_, relative)| canonical.join(relative) == wanted)
                {
                    skipped_match = Some((eligibility, field(target, "name")?));
                }
                continue;
            }
            let (raw_relative, relative) = target_source_path(root, canonical, target)?;
            verify_declared(raw_relative)?;
            let source = canonical.join(&relative);
            let target_directory = source
                .parent()
                .ok_or(WorkspaceError::TargetSourceNoDirectory)?;
            let mut modules = BTreeSet::new();
            let input = reader(&source)?.ok_or_else(|| WorkspaceError::MissingCargoSource {
                path: source.clone(),
            })?;
            find_file(
                &source,
                target_directory,
                &[],
                Some(&wanted),
                None,
                &mut Vec::new(),
                &mut modules,
                &reader,
                &input,
            )?;
            if modules.len() > 1 {
                return Err(WorkspaceError::MultipleModulePaths {
                    path: display.to_path_buf(),
                    target: field(target, "name")?.to_owned(),
                });
            }
            for (source_file, owner) in modules {
                found.insert(Target {
                    package: parse_package_name(package)?,
                    name: parse_target_name(target)?,
                    kind,
                    owner,
                    source: source_file,
                });
            }
        }
    }
    if found.is_empty() {
        return match skipped_match {
            Some((TargetEligibility::InactiveFeatures, name)) => {
                Err(WorkspaceError::TargetRequiresNonDefaultFeatures {
                    name: name.to_owned(),
                })
            }
            Some((TargetEligibility::TestsDisabled, name)) => {
                Err(WorkspaceError::TargetDisablesTests {
                    name: name.to_owned(),
                })
            }
            Some((TargetEligibility::Testable, _)) | None => Err(WorkspaceError::UnownedSource {
                path: display.to_path_buf(),
            }),
        };
    }
    Ok(found.into_iter().collect())
}

/// Return the workspace member packages from Cargo metadata, failing closed on malformed entries.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with driver metadata validation"
)]
pub(crate) fn workspace_member_packages(metadata: &Value) -> Result<Vec<&Value>, WorkspaceError> {
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or(WorkspaceError::InvalidMetadataField { field: "packages" })?;
    let members = metadata
        .get("workspace_members")
        .and_then(Value::as_array)
        .ok_or(WorkspaceError::InvalidMetadataField { field: "members" })?;
    let mut member_ids = BTreeSet::new();
    for entry in members {
        let id = entry
            .as_str()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "members" })?;
        member_ids.insert(id);
    }
    let mut selected = Vec::new();
    for package in packages {
        if package
            .get("id")
            .and_then(Value::as_str)
            .is_some_and(|id| member_ids.contains(id))
        {
            selected.push(package);
        }
    }
    Ok(selected)
}

/// Return normalized workspace-relative manifest paths for every workspace member package.
fn member_manifest_paths(
    root: &Path,
    canonical: &Path,
    metadata: &Value,
) -> Result<BTreeSet<PathBuf>, WorkspaceError> {
    let mut manifests = BTreeSet::new();
    for package in workspace_member_packages(metadata)? {
        let declared = Path::new(field(package, "manifest_path")?);
        let raw = workspace_relative(root, canonical, declared)?;
        let normalized = normalize_relative(raw, true, declared)?;
        manifests.insert(normalized);
    }
    Ok(manifests)
}

/// Whether `path` is a nested `Cargo.toml` belonging to a non-workspace package (for example `xtask/Cargo.toml`).
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with driver diff-scope filtering"
)]
pub(crate) fn is_non_workspace_manifest(
    root: &Path,
    path: &Path,
    metadata: &Value,
) -> Result<bool, WorkspaceError> {
    use std::io::ErrorKind;
    if path.file_name().is_none_or(|name| name != "Cargo.toml") {
        return Ok(false);
    }
    let canonical = match root.canonicalize() {
        Ok(existing) => existing,
        Err(error) if error.kind() == ErrorKind::NotFound && root.is_absolute() => root.to_owned(),
        Err(error) => return Err(WorkspaceError::Io(error)),
    };
    let raw = workspace_relative(root, &canonical, path)?;
    let normalized = normalize_relative(raw, true, path)?;
    if normalized == Path::new("Cargo.toml") {
        return Ok(false);
    }
    let manifests = member_manifest_paths(root, &canonical, metadata)?;
    if manifests.contains(&normalized) {
        return Ok(false);
    }
    for manifest in &manifests {
        let pkg_dir = manifest.parent().unwrap_or_else(|| Path::new(""));
        if !pkg_dir.as_os_str().is_empty() && normalized.starts_with(pkg_dir) {
            return Ok(false);
        }
        if normalized.starts_with(pkg_dir.join("src")) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Classify a Rust source path outside testable production targets as a skippable non-production file.
///
/// Returns `Ok(Some(reason))` for integration tests, examples, benchmarks, build scripts, ineligible
/// targets, or standalone non-workspace Cargo packages. Returns `Ok(None)` for genuinely orphaned
/// Rust sources inside a workspace member's production tree.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with driver diff-scope filtering"
)]
pub(crate) fn non_production_rust_reason<Read>(
    root: &Path,
    path: &Path,
    metadata: &Value,
    read: &Read,
) -> Result<Option<NonProductionReason>, WorkspaceError>
where
    Read: Fn(&Path) -> Result<Option<Vec<u8>>, WorkspaceError>,
{
    use std::io::ErrorKind;
    let canonical = match root.canonicalize() {
        Ok(existing) => existing,
        Err(error) if error.kind() == ErrorKind::NotFound && root.is_absolute() => root.to_owned(),
        Err(error) => return Err(WorkspaceError::Io(error)),
    };
    let raw = workspace_relative(root, &canonical, path)?;
    let requested = normalize_relative(raw, false, path)?;
    let manifests = member_manifest_paths(root, &canonical, metadata)?;

    for package in workspace_member_packages(metadata)? {
        let default_features = default_package_features(package)?;
        let declared_manifest = Path::new(field(package, "manifest_path")?);
        let raw_manifest = workspace_relative(root, &canonical, declared_manifest)?;
        let pkg_manifest = normalize_relative(raw_manifest, true, declared_manifest)?;
        let pkg_dir = pkg_manifest.parent().unwrap_or_else(|| Path::new(""));
        let targets = package["targets"]
            .as_array()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "targets" })?;
        for target in targets {
            let kind = target_kind(target)?;
            let (_, target_rel) = target_source_path(root, &canonical, target)?;
            if target_rel == requested {
                if kind.is_none() {
                    return Ok(Some(NonProductionReason::NonProductionCargoTarget));
                }
                if target_eligibility(&default_features, target)? != TargetEligibility::Testable {
                    return Ok(Some(NonProductionReason::IneligibleCargoTarget));
                }
            }
        }
        for aux_dir in ["tests", "examples", "benches"] {
            let candidate = if pkg_dir.as_os_str().is_empty() {
                PathBuf::from(aux_dir)
            } else {
                pkg_dir.join(aux_dir)
            };
            if requested.starts_with(&candidate) {
                return Ok(Some(NonProductionReason::NonProductionCargoTarget));
            }
        }
    }

    for ancestor in requested.ancestors().skip(1) {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        let nested_manifest = ancestor.join("Cargo.toml");
        if !manifests.contains(&nested_manifest) && read(&nested_manifest)?.is_some() {
            return Ok(Some(NonProductionReason::NonWorkspaceCargoPackage));
        }
    }

    Ok(None)
}

/// Discover active external `[[test]]` `"unit"` and `"property"` targets for a workspace package.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with driver target resolution"
)]
pub(crate) fn external_test_targets(
    metadata: &Value,
    package_name: &PackageName,
) -> Result<ExternalTestTargets, WorkspaceError> {
    let mut found = ExternalTestTargets::default();
    let Some(package) = workspace_member_packages(metadata)?
        .into_iter()
        .find(|pkg| pkg.get("name").and_then(Value::as_str) == Some(package_name.as_inner()))
    else {
        return Ok(found);
    };
    let default_features = default_package_features(package)?;
    let targets = package["targets"]
        .as_array()
        .ok_or(WorkspaceError::InvalidMetadataField { field: "targets" })?;
    for target in targets {
        let is_integration_test = target["kind"]
            .as_array()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "kind" })?
            .iter()
            .any(|kind| kind.as_str() == Some("test"));
        if !is_integration_test {
            continue;
        }
        if target_eligibility(&default_features, target)? != TargetEligibility::Testable {
            continue;
        }
        if let Ok(ext_target) = ExternalTestTarget::parse(field(target, "name")?) {
            found.insert(ext_target);
        }
    }
    Ok(found)
}

/// Return normalized workspace-relative root paths of testable library and binary targets in `package`.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with driver regression-path discovery"
)]
pub(crate) fn testable_target_sources(
    root: &Path,
    canonical: &Path,
    package: &Value,
) -> Result<Vec<PathBuf>, WorkspaceError> {
    let default_features = default_package_features(package)?;
    let targets = package["targets"]
        .as_array()
        .ok_or(WorkspaceError::InvalidMetadataField { field: "targets" })?;
    let mut sources = Vec::new();
    for target in targets {
        let Some(_) = target_kind(target)? else {
            continue;
        };
        if target_eligibility(&default_features, target)? != TargetEligibility::Testable {
            let _: &str = field(target, "src_path")?;
            continue;
        }
        let (_, relative) = target_source_path(root, canonical, target)?;
        sources.push(relative);
    }
    Ok(sources)
}

/// Parse a Cargo target's `kind` array, failing closed on malformed non-string entries.
fn target_kind(target: &Value) -> Result<Option<TargetKind>, WorkspaceError> {
    let kinds = target["kind"]
        .as_array()
        .ok_or(WorkspaceError::InvalidMetadataField { field: "kind" })?;
    let mut parsed = None;
    for entry in kinds {
        let raw = entry
            .as_str()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "kind" })?;
        if parsed.is_none() {
            parsed = TargetKind::parse(raw).ok();
        }
    }
    Ok(parsed)
}

/// Compute the transitive set of local package features enabled by `features.default`.
fn default_package_features(package: &Value) -> Result<BTreeSet<&str>, WorkspaceError> {
    let Some(raw) = package.get("features") else {
        return Ok(BTreeSet::new());
    };
    let table = raw
        .as_object()
        .ok_or(WorkspaceError::InvalidMetadataField { field: "features" })?;
    for entries in table.values() {
        let list = entries
            .as_array()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "features" })?;
        if list.iter().any(|entry| entry.as_str().is_none()) {
            return Err(WorkspaceError::InvalidMetadataField { field: "features" });
        }
    }
    let mut enabled = BTreeSet::new();
    let mut pending = Vec::new();
    if table.contains_key("default") {
        pending.push("default");
    }
    while let Some(name) = pending.pop() {
        if !enabled.insert(name) {
            continue;
        }
        if let Some(entries) = table.get(name).and_then(Value::as_array) {
            for dep in entries.iter().filter_map(Value::as_str) {
                let local = if table.contains_key(dep) {
                    Some(dep)
                } else {
                    dep.split_once('/')
                        .filter(|&(prefix, _)| !prefix.ends_with('?') && table.contains_key(prefix))
                        .map(|(prefix, _)| prefix)
                };
                if let Some(next) = local {
                    pending.push(next);
                }
            }
        }
    }
    Ok(enabled)
}

/// Classify whether a Cargo target is active under default features and builds unit tests.
fn target_eligibility(
    default_features: &BTreeSet<&str>,
    target: &Value,
) -> Result<TargetEligibility, WorkspaceError> {
    let active = match target.get("required-features") {
        None => true,
        Some(value) => {
            let features = value
                .as_array()
                .ok_or(WorkspaceError::InvalidMetadataField {
                    field: "required-features",
                })?;
            let mut satisfied = true;
            for entry in features {
                let feature = entry.as_str().ok_or(WorkspaceError::InvalidMetadataField {
                    field: "required-features",
                })?;
                if !default_features.contains(feature) {
                    satisfied = false;
                }
            }
            satisfied
        }
    };
    let testable = match target.get("test") {
        None => true,
        Some(value) => value
            .as_bool()
            .ok_or(WorkspaceError::InvalidMetadataField { field: "test" })?,
    };
    if !active {
        Ok(TargetEligibility::InactiveFeatures)
    } else if !testable {
        Ok(TargetEligibility::TestsDisabled)
    } else {
        Ok(TargetEligibility::Testable)
    }
}

/// Resolve a Cargo target's declared `src_path` to its raw and normalized workspace-relative paths.
fn target_source_path<'target>(
    root: &Path,
    canonical: &Path,
    target: &'target Value,
) -> Result<(&'target Path, PathBuf), WorkspaceError> {
    let declared = Path::new(field(target, "src_path")?);
    let raw_relative = declared
        .strip_prefix(root)
        .or_else(|_| declared.strip_prefix(canonical))
        .map_err(|error| WorkspaceError::TargetOutsideWorkspace {
            path: declared.to_path_buf(),
            source: Box::new(WorkspaceError::StripPrefix(error)),
        })?;
    let relative = normalize_relative(raw_relative, true, declared).map_err(|error| {
        WorkspaceError::TargetOutsideWorkspace {
            path: declared.to_path_buf(),
            source: Box::new(error),
        }
    })?;
    Ok((raw_relative, relative))
}

/// Compare a single-segment attribute name after stripping any `r#` prefix.
fn ident_is(path: &verus_syn::Path, expected: &str) -> bool {
    use verus_syn::ext::IdentExt as _;
    path.get_ident()
        .is_some_and(|ident| ident.unraw() == expected)
}

/// Parse the attributes emitted by `cfg_attr(predicate, attr1, ...)` after its predicate.
fn parse_cfg_attr_metas(input: ParseStream<'_>) -> verus_syn::Result<Punctuated<Meta, Token![,]>> {
    use proc_macro2::TokenTree;
    let mut saw_predicate = false;
    while !input.is_empty() && !input.peek(Token![,]) {
        drop(input.parse::<TokenTree>()?);
        saw_predicate = true;
    }
    if !saw_predicate {
        return Err(input.error("missing cfg_attr predicate"));
    }
    let _: Token![,] = input.parse()?;
    Punctuated::<Meta, Token![,]>::parse_terminated(input)
}

/// Whether Rust may use this attribute to assign a different module source path.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) fn module_path(meta: &Meta) -> bool {
    let Meta::List(list) = meta else {
        return ident_is(meta.path(), "path");
    };
    if !ident_is(&list.path, "cfg_attr") {
        return ident_is(&list.path, "path");
    }
    list.parse_args_with(parse_cfg_attr_metas)
        .map_or(true, |parts| parts.iter().any(module_path))
}

/// Read a required string field from Cargo metadata.
fn field<'record>(record: &'record Value, key: &str) -> Result<&'record str, WorkspaceError> {
    record[key]
        .as_str()
        .ok_or_else(|| WorkspaceError::MissingMetadataField {
            key: key.to_owned(),
        })
}

/// Parse a Cargo package's `name` field into a validated [`PackageName`].
fn parse_package_name(package: &Value) -> Result<PackageName, WorkspaceError> {
    let raw = field(package, "name")?;
    PackageName::try_new(raw.to_owned()).map_err(|source| WorkspaceError::InvalidPackageName {
        source,
        value: raw.to_owned(),
    })
}

/// Parse a Cargo target's `name` field into a validated [`TargetName`].
fn parse_target_name(target: &Value) -> Result<TargetName, WorkspaceError> {
    let raw = field(target, "name")?;
    TargetName::try_new(raw.to_owned()).map_err(|source| WorkspaceError::InvalidTargetName {
        source,
        value: raw.to_owned(),
    })
}

/// Search an external module while detecting recursive path declarations.
#[expect(
    clippy::too_many_arguments,
    reason = "the module graph carries its source bytes and snapshot reader"
)]
fn find_file(
    file: &Path,
    directory: &Path,
    module: &[String],
    wanted: Option<&Path>,
    test_owner: Option<&ModuleFile>,
    chain: &mut Vec<PathBuf>,
    modules: &mut BTreeSet<(ModuleFile, Option<ModuleFile>)>,
    read: &impl Fn(&Path) -> Result<Option<Vec<u8>>, WorkspaceError>,
    bytes: &[u8],
) -> Result<(), WorkspaceError> {
    use core::str::from_utf8;
    if chain.iter().any(|ancestor| ancestor == file) {
        return Err(WorkspaceError::RecursiveModule {
            path: file.to_path_buf(),
        });
    }
    let source = ModuleFile {
        file: file.to_owned(),
        directory: directory.to_owned(),
        module: module.to_vec(),
    };
    if wanted.map_or_else(|| test_owner.is_none(), |expected| source.file == expected) {
        modules.insert((source.clone(), test_owner.cloned()));
    }
    chain.push(source.file.clone());
    let input = from_utf8(bytes).map_err(|err| WorkspaceError::Utf8 {
        path: file.to_path_buf(),
        source: err,
    })?;
    let parsed = parse_file(input).map_err(|err| WorkspaceError::Parse {
        path: file.to_path_buf(),
        source: err,
    })?;
    visit_items(
        parsed.items,
        directory,
        file.parent()
            .ok_or(WorkspaceError::ModuleNoParentDirectory)?,
        module,
        wanted,
        &source,
        test_owner,
        chain,
        modules,
        read,
    )?;
    let _popped = chain.pop();
    Ok(())
}

/// Extract a literal `#[path = "..."]` module override while rejecting ambiguous or conditional paths.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) fn explicit_module_path(
    attrs: &[verus_syn::Attribute],
    name: &str,
) -> Result<Option<String>, WorkspaceError> {
    let mut custom = None;
    for attr in attrs {
        if ident_is(attr.path(), "path") {
            let Meta::NameValue(value) = &attr.meta else {
                return Err(WorkspaceError::InvalidModulePathAttribute);
            };
            let Expr::Lit(lit) = &value.value else {
                return Err(WorkspaceError::UnsupportedModulePathAttribute);
            };
            let Lit::Str(path) = &lit.lit else {
                return Err(WorkspaceError::ModulePathNotString);
            };
            if !lit.attrs.is_empty() || custom.replace(path.value()).is_some() {
                return Err(WorkspaceError::AmbiguousModulePath {
                    name: name.to_owned(),
                });
            }
        }
        if ident_is(attr.path(), "cfg_attr") && module_path(&attr.meta) {
            return Err(WorkspaceError::ConditionalModulePath {
                name: name.to_owned(),
            });
        }
    }
    Ok(custom)
}

/// Interpret a relative module path against its declaring file without consulting the live checkout.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) fn resolve_module_path(directory: &Path, path: &str) -> Result<PathBuf, WorkspaceError> {
    use std::path::Component;
    let mut resolved = directory.to_owned();
    let mut entered_child = false;
    for component in Path::new(path)
        .components()
        .filter(|component| *component != Component::CurDir)
    {
        if component == Component::ParentDir {
            if entered_child {
                return Err(WorkspaceError::ParentThroughChildDir {
                    path: path.to_owned(),
                });
            }
            if !resolved.pop() {
                return Err(WorkspaceError::ModulePathEscapesRoot);
            }
        } else {
            entered_child |= matches!(component, Component::Normal(_));
            resolved.push(component);
        }
    }
    Ok(resolved)
}

/// Resolve inline, external and explicitly named module paths.
#[expect(
    clippy::too_many_arguments,
    reason = "the traversal carries the source and attribute directories and the physical test owner"
)]
fn visit_items(
    items: Vec<Item>,
    directory: &Path,
    attribute_base: &Path,
    module: &[String],
    wanted: Option<&Path>,
    current: &ModuleFile,
    test_owner: Option<&ModuleFile>,
    chain: &mut Vec<PathBuf>,
    modules: &mut BTreeSet<(ModuleFile, Option<ModuleFile>)>,
    read: &impl Fn(&Path) -> Result<Option<Vec<u8>>, WorkspaceError>,
) -> Result<(), WorkspaceError> {
    use verus_syn::ext::IdentExt as _;
    for declaration in items {
        if let Item::Macro(mac) = &declaration {
            if !is_verus_wrapper(mac) {
                continue;
            }
            let nested: verus_syn::File = verus_syn::parse2(mac.mac.tokens.clone())
                .map_err(WorkspaceError::VerusModuleParse)?;
            visit_items(
                nested.items,
                directory,
                attribute_base,
                module,
                wanted,
                current,
                test_owner,
                chain,
                modules,
                read,
            )?;
            continue;
        }
        let Item::Mod(item) = declaration else {
            continue;
        };
        if wanted.is_none()
            && item
                .attrs
                .iter()
                .any(|attr| configured_for_verus_only(attr) || configured_inactive_on_host(attr))
        {
            continue;
        }
        let name = item.ident.unraw().to_string();
        let role = test_owner.or_else(|| is_test_module(&item).then_some(current));
        let mut nested = module.to_vec();
        nested.push(name.clone());
        let custom = explicit_module_path(&item.attrs, &name)?;
        let child_dir = directory.join(&name);
        if let Some((_, contents)) = item.content {
            let inline_dir = match custom {
                Some(path) => resolve_module_path(attribute_base, &path)?,
                None => child_dir,
            };
            visit_items(
                contents,
                &inline_dir,
                &inline_dir,
                &nested,
                wanted,
                current,
                role,
                chain,
                modules,
                read,
            )?;
        } else {
            let loaded = if let Some(path) = custom {
                let route = resolve_module_path(attribute_base, &path)?;
                let base = route
                    .parent()
                    .ok_or(WorkspaceError::ModuleFileNoDirectory)?
                    .to_owned();
                read(&route)?.map(|bytes| (route, base, bytes))
            } else {
                let flat = directory.join(format!("{name}.rs"));
                let index = child_dir.join("mod.rs");
                match (read(&flat)?, read(&index)?) {
                    (Some(_), Some(_)) => {
                        return Err(WorkspaceError::MultipleModuleSources {
                            module: nested.join("::"),
                        });
                    }
                    (Some(bytes), None) => Some((flat, child_dir, bytes)),
                    (None, Some(bytes)) => Some((index, child_dir, bytes)),
                    (None, None) => None,
                }
            };
            if let Some((file, base, bytes)) = loaded {
                find_file(
                    &file, &base, &nested, wanted, role, chain, modules, read, &bytes,
                )?;
            }
        }
    }
    Ok(())
}

/// Parse a `cfg(...)` predicate, including Rust 1.88+ Boolean literals.
fn parse_cfg_predicate(input: ParseStream<'_>) -> verus_syn::Result<CfgPredicate> {
    use verus_syn::LitBool;
    if input.peek(LitBool) {
        return Ok(CfgPredicate::Bool(input.parse::<LitBool>()?.value));
    }
    Ok(CfgPredicate::Meta(Box::new(input.parse()?)))
}

/// A condition that cannot hold when the Rust test configuration is disabled.
fn requires_test(predicate: &CfgPredicate) -> bool {
    let CfgPredicate::Meta(meta) = predicate else {
        return false;
    };
    if let Meta::Path(path) = meta.as_ref() {
        return ident_is(path, "test");
    }
    let Meta::List(list) = meta.as_ref() else {
        return false;
    };
    let Ok(parts) = list.parse_args_with(|input: ParseStream<'_>| {
        Punctuated::<CfgPredicate, Token![,]>::parse_terminated_with(input, parse_cfg_predicate)
    }) else {
        return false;
    };
    if ident_is(&list.path, "all") {
        return parts.iter().any(requires_test);
    }
    if ident_is(&list.path, "any") {
        let mut active = parts
            .iter()
            .filter(|part| !matches!(part, CfgPredicate::Bool(false)))
            .peekable();
        return active.peek().is_some() && active.all(requires_test);
    }
    false
}

/// A condition that cannot hold outside `cargo-verus` (`cfg(verus_keep_ghost)`).
fn requires_verus_keep_ghost(predicate: &CfgPredicate) -> bool {
    let CfgPredicate::Meta(meta) = predicate else {
        return false;
    };
    if let Meta::Path(path) = meta.as_ref() {
        return ident_is(path, "verus_keep_ghost");
    }
    let Meta::List(list) = meta.as_ref() else {
        return false;
    };
    let Ok(parts) = list.parse_args_with(|input: ParseStream<'_>| {
        Punctuated::<CfgPredicate, Token![,]>::parse_terminated_with(input, parse_cfg_predicate)
    }) else {
        return false;
    };
    if ident_is(&list.path, "all") {
        return parts.iter().any(requires_verus_keep_ghost);
    }
    if ident_is(&list.path, "any") {
        let mut active = parts
            .iter()
            .filter(|part| !matches!(part, CfgPredicate::Bool(false)))
            .peekable();
        return active.peek().is_some() && active.all(requires_verus_keep_ghost);
    }
    false
}

/// Whether a module declaration is compiled solely under `cargo-verus`.
fn configured_for_verus_only(attr: &verus_syn::Attribute) -> bool {
    ident_is(attr.path(), "cfg")
        && attr
            .parse_args_with(parse_cfg_predicate)
            .is_ok_and(|predicate| requires_verus_keep_ghost(&predicate))
}

/// Evaluate a `#[cfg(...)]` predicate against the current host compilation target.
fn eval_host_cfg(predicate: &CfgPredicate) -> CfgTruth {
    use std::env::consts::{ARCH, FAMILY, OS};
    let meta = match predicate {
        CfgPredicate::Bool(value) => return CfgTruth::from_bool(*value),
        CfgPredicate::Meta(meta) => meta.as_ref(),
    };
    match meta {
        Meta::Path(path) => {
            if ident_is(path, "unix") {
                CfgTruth::from_bool(cfg!(unix))
            } else if ident_is(path, "windows") {
                CfgTruth::from_bool(cfg!(windows))
            } else {
                CfgTruth::Unknown
            }
        }
        Meta::NameValue(pair) => {
            let Expr::Lit(lit) = &pair.value else {
                return CfgTruth::Unknown;
            };
            let Lit::Str(value) = &lit.lit else {
                return CfgTruth::Unknown;
            };
            let expected = value.value();
            if ident_is(&pair.path, "target_os") {
                CfgTruth::from_bool(expected == OS)
            } else if ident_is(&pair.path, "target_arch") {
                CfgTruth::from_bool(expected == ARCH)
            } else if ident_is(&pair.path, "target_family") {
                CfgTruth::from_bool(expected == FAMILY)
            } else if ident_is(&pair.path, "target_pointer_width") {
                let host_width = if cfg!(target_pointer_width = "64") {
                    "64"
                } else if cfg!(target_pointer_width = "32") {
                    "32"
                } else {
                    "16"
                };
                CfgTruth::from_bool(expected == host_width)
            } else if ident_is(&pair.path, "target_endian") {
                let host_endian = if cfg!(target_endian = "little") {
                    "little"
                } else {
                    "big"
                };
                CfgTruth::from_bool(expected == host_endian)
            } else {
                CfgTruth::Unknown
            }
        }
        Meta::List(list) => {
            if ident_is(&list.path, "not") {
                return list
                    .parse_args_with(parse_cfg_predicate)
                    .map_or(CfgTruth::Unknown, |inner| eval_host_cfg(&inner).invert());
            }
            let Ok(parts) = list.parse_args_with(|input: ParseStream<'_>| {
                Punctuated::<CfgPredicate, Token![,]>::parse_terminated_with(
                    input,
                    parse_cfg_predicate,
                )
            }) else {
                return CfgTruth::Unknown;
            };
            if ident_is(&list.path, "all") {
                let mut result = CfgTruth::True;
                for part in &parts {
                    match eval_host_cfg(part) {
                        CfgTruth::False => return CfgTruth::False,
                        CfgTruth::Unknown => result = CfgTruth::Unknown,
                        CfgTruth::True => {}
                    }
                }
                return result;
            }
            if ident_is(&list.path, "any") {
                let mut result = CfgTruth::False;
                for part in &parts {
                    match eval_host_cfg(part) {
                        CfgTruth::True => return CfgTruth::True,
                        CfgTruth::Unknown => result = CfgTruth::Unknown,
                        CfgTruth::False => {}
                    }
                }
                return result;
            }
            CfgTruth::Unknown
        }
    }
}

/// Whether an item's `#[cfg(...)]` predicate is provably false on the current host target.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with selection and foundation modules"
)]
pub(crate) fn configured_inactive_on_host(attr: &verus_syn::Attribute) -> bool {
    ident_is(attr.path(), "cfg")
        && attr
            .parse_args_with(parse_cfg_predicate)
            .is_ok_and(|predicate| eval_host_cfg(&predicate) == CfgTruth::False)
}

/// A declared Rust test condition applies equally to helpers and to named suite modules.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) fn configured_for_tests(attr: &verus_syn::Attribute) -> bool {
    ident_is(attr.path(), "cfg")
        && attr
            .parse_args_with(parse_cfg_predicate)
            .is_ok_and(|predicate| requires_test(&predicate))
}

/// Shared fixtures belong to the public owners of their enclosing production module.
#[expect(
    clippy::redundant_pub_crate,
    reason = "shared with the sibling selection module"
)]
pub(crate) fn is_test_module(module: &verus_syn::ItemMod) -> bool {
    use verus_syn::ext::IdentExt as _;
    matches!(
        module.ident.unraw().to_string().as_str(),
        "tests" | "proptests" | "test_support"
    ) && module.attrs.iter().any(configured_for_tests)
}
