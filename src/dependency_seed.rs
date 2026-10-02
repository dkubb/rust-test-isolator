//! Copies only relocatable Cargo dependency artifacts into a private target.
//!
//! Workspace units and build-script outputs are deliberately rebuilt. The
//! destination is published only after a complete copy; refusals leave it absent.

#![expect(
    clippy::implicit_return,
    clippy::question_mark_used,
    reason = "the filesystem boundary uses ordinary fallible expression tails"
)]
#![cfg_attr(
    not(test),
    expect(
        clippy::single_call_fn,
        reason = "small helpers name seed admission boundaries"
    )
)]
#![expect(
    clippy::else_if_without_else,
    reason = "unrelated rule characters, comments and artifacts need no action"
)]
#![expect(
    clippy::std_instead_of_alloc,
    reason = "this standalone filesystem helper keeps its collection import self-contained"
)]

#[cfg(test)]
use core::slice::from_ref;
use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::env::temp_dir;
use std::fs::{self, File, FileTimes};
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

/// The shared read and publication limit for Cargo/cache control bytes.
const MAX_CONTROL_BYTES: u64 = 8 * 1024 * 1024;

/// An admitted sixteen-digit lowercase Cargo filename hash.
#[derive(Debug, Eq, Ord, PartialEq, PartialOrd)]
struct UnitHash(u64);

/// Seeds a new private target with dependency-only Cargo artifacts.
///
/// Refuses links, special files, malformed depinfo, or an existing destination.
/// A refusal is an optimization miss, never a verification result.
#[expect(
    clippy::redundant_pub_crate,
    reason = "the private cache composition root consumes this helper"
)]
#[expect(
    clippy::return_and_then,
    reason = "ordered filesystem operations preserve their original errors"
)]
pub(crate) fn seed(
    source_target: &Path,
    destination_new: &Path,
    workspace: &Path,
    immutable: &[PathBuf],
) -> io::Result<()> {
    fs::symlink_metadata(source_target).and_then(|metadata| {
        if !metadata.is_dir() {
            return Err(invalid("the dependency seed must be a real directory"));
        }
        canonical_roots(source_target, destination_new, workspace).and_then(
            |(destination_parent, canonical_source, canonical_workspace)| {
                let mut retained = BTreeSet::new();
                inspect(
                    source_target,
                    workspace,
                    source_target,
                    immutable,
                    &mut retained,
                )?;
                let mut canonical_retained = BTreeSet::new();
                inspect(
                    source_target,
                    &canonical_workspace,
                    &canonical_source,
                    immutable,
                    &mut canonical_retained,
                )?;
                retained.retain(|hash| canonical_retained.contains(hash));
                if retained.is_empty() {
                    return Err(invalid("no relocatable dependency units"));
                }
                match fs::symlink_metadata(destination_new) {
                    Ok(_) => return Err(invalid("dependency destination already exists")),
                    Err(source) if source.kind() == io::ErrorKind::NotFound => (),
                    Err(source) => return Err(source),
                }
                tempfile::tempdir_in(destination_parent).and_then(|staging| {
                    copy_directory(source_target, staging.path(), &retained)
                        .and_then(|()| fs::rename(staging.path(), destination_new))
                })
            },
        )
    })
}

/// Resolves disjoint seed roots before inspecting workspace dependencies.
#[expect(
    clippy::return_and_then,
    reason = "ordered canonicalization delegates its original filesystem errors"
)]
fn canonical_roots<'destination>(
    source_target: &Path,
    destination_new: &'destination Path,
    workspace: &Path,
) -> io::Result<(&'destination Path, PathBuf, PathBuf)> {
    let destination_parent = destination_new
        .parent()
        .ok_or_else(|| invalid("destination has no parent"))?;
    let destination_name = destination_new
        .file_name()
        .ok_or_else(|| invalid("destination has no name"))?;
    fs::canonicalize(source_target)
        .and_then(|canonical_source| {
            fs::canonicalize(destination_parent)
                .map(|parent| (canonical_source, parent.join(destination_name)))
        })
        .and_then(|(canonical_source, canonical_destination)| {
            if canonical_destination.starts_with(&canonical_source)
                || canonical_source.starts_with(&canonical_destination)
            {
                return Err(invalid("dependency seed roots must be disjoint"));
            }
            fs::canonicalize(workspace).map(|canonical_workspace| {
                (destination_parent, canonical_source, canonical_workspace)
            })
        })
}

/// Bounds persisted Cargo and cache control files before decoding them.
#[expect(
    clippy::redundant_pub_crate,
    clippy::return_and_then,
    reason = "the cache consumes the same bounded control-file reader"
)]
pub(crate) fn read_control_file(path: &Path) -> io::Result<Vec<u8>> {
    File::open(path).and_then(|file| {
        let mut bytes = Vec::new();
        file.take(MAX_CONTROL_BYTES + 1)
            .read_to_end(&mut bytes)
            .and_then(|_length| bounded_control_bytes(bytes))
    })
}

/// Admits control bytes only when a subsequent bounded read can retain them.
#[expect(
    clippy::redundant_pub_crate,
    reason = "cache publication shares the reader's byte admission boundary"
)]
pub(crate) fn bounded_control_bytes(bytes: Vec<u8>) -> io::Result<Vec<u8>> {
    if u64::try_from(bytes.len()).is_ok_and(|length| length <= MAX_CONTROL_BYTES) {
        Ok(bytes)
    } else {
        Err(invalid("cache control input exceeds 8 MiB"))
    }
}

/// Constructs an optimization refusal without turning it into a task verdict.
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// The Cargo unit hash, independent of crate and package spelling.
fn unit_hash(name: &str) -> Option<UnitHash> {
    let stem = name.strip_suffix(".d").unwrap_or(name);
    let (_, hash) = stem.rsplit_once('-')?;
    if hash.len() != 16 {
        return None;
    }
    let value = u64::from_str_radix(hash, 16).ok()?;
    hash.bytes()
        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        .then_some(UnitHash(value))
}

/// Admits only unescaped names and one unambiguous rule delimiter.
///
/// rustc's space escaping aliases a trailing backslash and a list separator.
/// A colon in a source name also lets an embedded LF forge a phony rule.
/// Refusing both spellings and empty words makes the source split unambiguous.
fn rule_dependencies(line: &str) -> io::Result<&str> {
    if line.contains('\\') {
        return Err(invalid("unsupported depinfo escape"));
    }
    let (target, dependencies) = line
        .split_once(':')
        .ok_or_else(|| invalid("depinfo contains no rule delimiter"))?;
    if dependencies.contains(':') {
        return Err(invalid("unsupported depinfo colon"));
    }
    if target.is_empty() || target.contains(' ') {
        return Err(invalid("unsupported depinfo rule"));
    }
    if dependencies.is_empty() {
        return Ok(dependencies);
    }
    let words = dependencies
        .strip_prefix(' ')
        .ok_or_else(|| invalid("unsupported depinfo rule"))?;
    if words.split(' ').any(str::is_empty) {
        return Err(invalid("unsupported depinfo rule"));
    }
    Ok(words)
}

/// Marks units containing checkout sources or seed-relative baked paths.
fn needs_rebuild(
    document: &str,
    workspace: &Path,
    source_target: &Path,
    immutable: &[PathBuf],
) -> io::Result<bool> {
    let seed = source_target
        .to_str()
        .ok_or_else(|| invalid("non-Unicode seed path"))?;
    // rustc writes targets verbatim, so their seed prefix must not forge source rules.
    if seed
        .chars()
        .any(|character| character.is_whitespace() || matches!(character, ':' | '\\'))
    {
        return Err(invalid("unsupported seed path"));
    }
    if document
        .chars()
        .any(|character| character.is_whitespace() && !matches!(character, ' ' | '\n'))
    {
        return Err(invalid("unsupported depinfo whitespace"));
    }
    let mut saw_sources = false;
    let mut rebuild = false;
    for line in document.split('\n').filter(|line| !line.is_empty()) {
        if let Some(environment) = line.strip_prefix("# env-dep:") {
            if let Some((_, value)) = environment.split_once('=') {
                rebuild |= value.contains(seed);
            }
        } else if !line.starts_with('#') {
            for dependency in rule_dependencies(line)?
                .split(' ')
                .filter(|word| !word.is_empty())
            {
                saw_sources = true;
                let path = Path::new(dependency);
                if path.is_relative() {
                    rebuild = true;
                    continue;
                }
                let canonical = fs::canonicalize(path).ok();
                rebuild |= canonical.as_ref().is_none_or(|source| {
                    source.starts_with(workspace)
                        || source.starts_with(source_target)
                        || !immutable.iter().any(|root| source.starts_with(root))
                });
            }
        }
    }
    if !saw_sources {
        return Err(invalid("depinfo contains no rules"));
    }
    Ok(rebuild)
}

/// Resolves Cargo's immutable source roots from the captured Cargo home.
#[expect(
    clippy::redundant_pub_crate,
    reason = "the pipeline supplies captured Cargo home"
)]
pub(crate) fn immutable_roots(home: &Path) -> Vec<PathBuf> {
    [home.join("registry/src"), home.join("git/checkouts")]
        .into_iter()
        .filter_map(|root| fs::canonicalize(root).ok())
        .collect()
}

/// Traverses Cargo containers without entering generated output or runtime state.
#[expect(
    clippy::return_and_then,
    reason = "fallible traversal delegates iterator errors without race-dependent branches"
)]
fn artifact_files(root: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    fs::read_dir(root).and_then(|mut entries| {
        entries.try_for_each(|entry| entry.and_then(|item| artifact_entry(&item, files)))
    })
}

/// Admits one Cargo entry without following links or entering pruned directories.
#[expect(
    clippy::single_call_fn,
    clippy::return_and_then,
    reason = "the traversal owns entry admission and delegates metadata errors"
)]
#[expect(
    clippy::expect_used,
    reason = "directory entries reconstruct their traversed parent"
)]
fn artifact_entry(entry: &fs::DirEntry, files: &mut Vec<PathBuf>) -> io::Result<()> {
    let path = entry.path();
    let name = entry.file_name();
    if matches!(
        name.to_str(),
        Some("build" | "incremental" | "tmp" | "examples" | "nextest" | "mutants.out")
    ) {
        return Ok(());
    }
    fs::symlink_metadata(&path).and_then(|metadata| {
        let directory = path
            .parent()
            .expect("directory entries retain their traversed parent");
        let container = directory
            .file_name()
            .is_some_and(|component| component == "deps")
            || directory
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|component| component == ".fingerprint");
        if metadata.is_dir() {
            artifact_files(&path, files)
        } else if container {
            if !metadata.is_file() {
                return Err(invalid("admitted Cargo artifact is a link or special file"));
            }
            files.push(path);
            Ok(())
        } else {
            Ok(())
        }
    })
}

/// Reads Cargo's four-field dependency tuples without assuming unknown layouts.
#[expect(
    clippy::pattern_type_mismatch,
    reason = "the four Cargo tuple fields are borrowed; the paired ref-patterns lint forbids explicit ref bindings"
)]
fn fingerprint_dependencies(path: &Path) -> io::Result<Vec<u64>> {
    let json: serde_json::Value = serde_json::from_slice(&read_control_file(path)?)
        .map_err(|_error| invalid("malformed Cargo fingerprint JSON"))?;
    let dependencies = json
        .get("deps")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| invalid("missing Cargo dependency graph"))?;
    dependencies
        .iter()
        .map(|dependency| {
            let tuple = dependency
                .as_array()
                .ok_or_else(|| invalid("malformed Cargo dependency"))?;
            let [package, name, public, fingerprint] = tuple.as_slice() else {
                return Err(invalid("unknown Cargo dependency shape"));
            };
            if !package.is_u64() || !name.is_string() || !public.is_boolean() {
                return Err(invalid("unknown Cargo dependency shape"));
            }
            fingerprint
                .as_u64()
                .ok_or_else(|| invalid("unknown Cargo dependency shape"))
        })
        .collect()
}

/// Reads the unit fingerprint paired with Cargo's JSON dependency graph.
fn fingerprint_value(path: &Path) -> io::Result<u64> {
    let value = String::from_utf8(read_control_file(&path.with_extension(""))?)
        .map_err(|_source| invalid("non-Unicode Cargo unit fingerprint"))?;
    let hexadecimal = value.as_str();
    if hexadecimal.len() != 16
        || !hexadecimal
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(invalid("unknown Cargo fingerprint encoding"));
    }
    u64::from_str_radix(hexadecimal, 16)
        .map(u64::swap_bytes)
        .map_err(io::Error::other)
}

/// Rejects macros and reverse dependents by fingerprint, including renamed edges.
fn inspect(
    root: &Path,
    workspace: &Path,
    source_target: &Path,
    immutable: &[PathBuf],
    retained: &mut BTreeSet<UnitHash>,
) -> io::Result<()> {
    let mut files = Vec::new();
    artifact_files(root, &mut files)?;
    let mut units = BTreeMap::new();
    let mut tainted = BTreeSet::new();
    files.iter().try_for_each(|path| {
        inspect_unit(
            path,
            &files,
            workspace,
            source_target,
            immutable,
            &mut units,
            &mut tainted,
        )
    })?;
    let identities = units.values().map(|unit| unit.0).collect::<BTreeSet<_>>();
    // Each changing pass taints another known identity, bounding the closure.
    for _ in &identities {
        let before = tainted.len();
        for unit in units.values() {
            let identity = unit.0;
            let dependencies = &unit.1;
            if dependencies
                .iter()
                .any(|dependency| !identities.contains(dependency) || tainted.contains(dependency))
            {
                tainted.insert(identity);
            }
        }
        if before == tainted.len() {
            break;
        }
    }
    retained.extend(
        units
            .into_iter()
            .filter_map(|(hash, (identity, _))| (!tainted.contains(&identity)).then_some(hash)),
    );
    Ok(())
}

/// Admits one depinfo unit before adding its fingerprint and taint state.
fn inspect_unit(
    path: &Path,
    files: &[PathBuf],
    workspace: &Path,
    source_target: &Path,
    immutable: &[PathBuf],
    units: &mut BTreeMap<UnitHash, (u64, Vec<u64>)>,
    tainted: &mut BTreeSet<u64>,
) -> io::Result<()> {
    if path.extension().is_none_or(|extension| extension != "d")
        || path
            .parent()
            .and_then(Path::file_name)
            .is_none_or(|name| name != "deps")
    {
        return Ok(());
    }
    let stem = path
        .file_stem()
        .and_then(|component| component.to_str())
        .ok_or_else(|| invalid("non-Unicode depinfo name"))?;
    let Some(hash) = unit_hash(stem) else {
        return Ok(());
    };
    let fingerprints = files
        .iter()
        .filter(|file| {
            file.extension().is_some_and(|ext| ext == "json")
                && file
                    .parent()
                    .and_then(Path::file_name)
                    .and_then(|dir| dir.to_str())
                    .and_then(unit_hash)
                    .as_ref()
                    == Some(&hash)
        })
        .collect::<Vec<_>>();
    let [fingerprint] = *fingerprints.as_slice() else {
        return Err(invalid(
            "Cargo unit fingerprint binding is ambiguous or missing",
        ));
    };
    let dependencies = fingerprint_dependencies(fingerprint)?;
    let identity = fingerprint_value(fingerprint)?;
    let macro_artifact = files.iter().any(|file| {
        file.file_stem()
            .and_then(|artifact_stem| artifact_stem.to_str())
            .and_then(unit_hash)
            .as_ref()
            == Some(&hash)
            && file
                .extension()
                .is_some_and(|ext| matches!(ext.to_str(), Some("dylib" | "so" | "dll")))
    });
    if macro_artifact
        || read_control_file(path)
            .and_then(|bytes| {
                String::from_utf8(bytes).map_err(|_source| invalid("non-Unicode Cargo depinfo"))
            })
            .and_then(|document| needs_rebuild(&document, workspace, source_target, immutable))?
    {
        tainted.insert(identity);
    }
    if units.insert(hash, (identity, dependencies)).is_some() {
        return Err(invalid("duplicate Cargo unit hash"));
    }
    Ok(())
}

/// Admits only the retained unit's dependency and fingerprint payloads.
#[expect(
    clippy::expect_used,
    reason = "an admitted artifact filename has a parent, including the empty relative parent"
)]
fn excluded(relative: &Path, retained: &BTreeSet<UnitHash>) -> io::Result<bool> {
    let name = relative
        .file_name()
        .and_then(|component| component.to_str())
        .ok_or_else(|| invalid("non-Unicode artifact name"))?;
    if relative
        .extension()
        .is_some_and(|extension| matches!(extension.to_str(), Some("profraw" | "profdata")))
    {
        return Ok(true);
    }
    let parent = relative
        .parent()
        .expect("an admitted artifact filename has a parent");
    if parent
        .file_name()
        .is_some_and(|component| component == "deps")
    {
        return Ok(
            unit_hash(name.split_once('.').map_or(name, |(stem, _)| stem))
                .is_none_or(|hash| !retained.contains(&hash)),
        );
    }
    if parent
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|component| component == ".fingerprint")
    {
        return Ok(parent
            .file_name()
            .and_then(|component| component.to_str())
            .and_then(unit_hash)
            .is_none_or(|hash| !retained.contains(&hash)));
    }
    Ok(true)
}

/// Copies admitted artifacts with independent bytes and exact file times.
#[expect(
    clippy::return_and_then,
    reason = "the complete traversal precedes every copy and delegates its errors"
)]
fn copy_directory(
    source: &Path,
    destination: &Path,
    retained: &BTreeSet<UnitHash>,
) -> io::Result<()> {
    let mut files = Vec::new();
    artifact_files(source, &mut files).and_then(|()| {
        files
            .into_iter()
            .try_for_each(|path| copy_artifact(source, &path, destination, retained))
    })
}

/// Rechecks an admitted file before copying its payload and original times.
#[expect(
    clippy::expect_used,
    clippy::unwrap_in_result,
    reason = "artifact traversal yields descendants, and joining nonempty artifact paths preserves a parent"
)]
#[expect(
    clippy::return_and_then,
    reason = "ordered filesystem operations delegate their original errors"
)]
fn copy_artifact(
    source: &Path,
    source_path: &Path,
    destination: &Path,
    retained: &BTreeSet<UnitHash>,
) -> io::Result<()> {
    let relative_path = source_path
        .strip_prefix(source)
        .expect("artifact traversal constructs paths below the source root");
    excluded(relative_path, retained).and_then(|skip| {
        if skip {
            return Ok(());
        }
        fs::symlink_metadata(source_path).and_then(|metadata| {
            if !metadata.is_file() {
                return Err(invalid("artifact must remain an independent regular file"));
            }
            let destination_path = destination.join(relative_path);
            fs::create_dir_all(
                destination_path
                    .parent()
                    .expect("a joined artifact file path has a parent"),
            )
            .and_then(|()| fs::copy(source_path, &destination_path))
            .and_then(|_length| metadata.accessed())
            .and_then(|accessed| {
                metadata.modified().map(|modified| {
                    FileTimes::new()
                        .set_accessed(accessed)
                        .set_modified(modified)
                })
            })
            .and_then(|times| File::open(&destination_path).and_then(|file| file.set_times(times)))
        })
    })
}

/// Creates an owned immutable-source fixture without changing global Cargo environment.
#[cfg(test)]
#[expect(
    clippy::redundant_pub_crate,
    clippy::expect_used,
    reason = "caller seam contracts share an owned Cargo-layout fixture"
)]
pub(crate) fn fixture_unit(
    target: &Path,
    name: &str,
    hash: &str,
    dependencies: &[&str],
    dynamic: bool,
) -> tempfile::TempDir {
    const PACKAGE: u64 = 1;
    let parent = fs::canonicalize(temp_dir()).expect("canonical fixture parent");
    let source = tempfile::tempdir_in(parent).expect("owned fixture source");
    let source_file = source.path().join("lib.rs");
    fs::write(&source_file, b"pub fn value() -> u8 { 7 }").expect("source");
    fs::create_dir_all(target.join("debug/deps")).expect("deps");
    let fingerprint = target.join(format!("debug/.fingerprint/{name}-{hash}"));
    fs::create_dir_all(&fingerprint).expect("fingerprint");
    let deps = dependencies
        .iter()
        .map(|dependency| (PACKAGE, dependency, false, fixture_identity(dependency)))
        .collect::<Vec<_>>();
    fs::write(
        fingerprint.join(format!("lib-{name}.json")),
        format!(
            "{{\"deps\":{}}}",
            serde_json::to_string(&deps).expect("JSON")
        ),
    )
    .expect("fingerprint JSON");
    fs::write(
        fingerprint.join(format!("lib-{name}")),
        format!("{:016x}", fixture_identity(name).swap_bytes()),
    )
    .expect("unit fingerprint");
    fs::write(
        target.join(format!("debug/deps/{name}-{hash}.d")),
        fixture_depinfo("unit", &[source_file.display().to_string()]),
    )
    .expect("depinfo");
    fs::write(
        target.join(format!(
            "debug/deps/lib{name}-{hash}.{}",
            if dynamic { "dylib" } else { "rlib" }
        )),
        b"dependency",
    )
    .expect("artifact");
    source
}

/// Models rustc's escaped source lists and individual phony source records.
#[cfg(test)]
fn fixture_depinfo(target: &str, sources: &[String]) -> String {
    let names = sources
        .iter()
        .map(|source| source.replace(' ', "\\ "))
        .collect::<Vec<_>>();
    let dependencies = names.join(" ");
    let phony = names.join(":\n");
    format!("{target}.d: {dependencies}\n\n{target}.rlib: {dependencies}\n\n{phony}:\n")
}

/// Exercises control-byte admission through the public seed boundary.
#[cfg(test)]
#[expect(
    clippy::expect_used,
    reason = "the shared unit/property scenario fails loudly on fixture errors"
)]
fn fixture_control_boundary(length: usize, whitespace: u8) {
    const LIMIT: usize = 8 * 1024 * 1024;
    const JSON: &[u8] = br#"{"deps":[]}"#;
    let root = tempfile::tempdir().expect("root");
    let target = root.path().join("source");
    let immutable = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
    let fingerprint =
        target.join("debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json");
    let padding = length
        .checked_sub(JSON.len())
        .expect("boundary exceeds JSON length");
    let mut bytes = vec![whitespace; padding];
    bytes.extend_from_slice(JSON);
    fs::write(&fingerprint, &bytes).expect("boundary control input");
    let destination = root.path().join("destination");
    let result = seed(
        &target,
        &destination,
        root.path(),
        from_ref(&immutable.path().to_path_buf()),
    );

    if length <= LIMIT {
        result.expect("bounded control input must seed");
        assert_eq!(
            fs::read(
                destination
                    .join("debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json")
            )
            .expect("copied control input"),
            bytes
        );
    } else {
        let error = result.expect_err("oversized control input must refuse");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "cache control input exceeds 8 MiB");
        assert!(!destination.exists());
    }
    assert_eq!(
        fs::read(fingerprint).expect("preserved control input"),
        bytes
    );
}

/// Assigns distinct fingerprints to the small named fixture units.
#[cfg(test)]
#[expect(
    clippy::little_endian_bytes,
    reason = "the fixture names the byte order Cargo uses for unit fingerprints"
)]
fn fixture_identity(name: &str) -> u64 {
    let mut bytes: [u8; 8] = [0; 8];
    for (slot, byte) in bytes.iter_mut().zip(name.bytes()) {
        *slot = byte;
    }
    u64::from_le_bytes(bytes)
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    clippy::arbitrary_source_item_ordering,
    clippy::create_dir,
    reason = "inline contracts follow helper ownership and fail loudly on fixture setup errors"
)]
mod tests {
    use super::*;
    use core::time::Duration;
    use std::time::UNIX_EPOCH;

    mod bounded_control_bytes {
        use super::*;

        #[test]
        fn admits_the_control_byte_boundary_and_refuses_the_first_excess() {
            let maximum: usize = 8 * 1024 * 1024;
            for length in [0, maximum - 1, maximum] {
                assert_eq!(
                    bounded_control_bytes(vec![173; length]).expect("bounded control bytes"),
                    vec![173; length]
                );
            }
            let error = bounded_control_bytes(vec![173; maximum + 1])
                .expect_err("first byte beyond the bound");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "cache control input exceeds 8 MiB");
        }
    }

    mod read_control_file {
        use super::*;

        #[test]
        fn reads_complete_control_bytes_without_decoding() {
            let root = tempfile::tempdir().expect("root");
            let file = root.path().join("control");
            fs::write(&file, [0, 255]).expect("control");
            assert_eq!(read_control_file(&file).expect("bytes"), [0, 255]);
        }

        #[test]
        fn refuses_a_sparse_control_file_above_the_read_bound() {
            let root = tempfile::tempdir().expect("root");
            let file = root.path().join("control");
            File::create(&file)
                .expect("control")
                .set_len(8 * 1024 * 1024 + 1)
                .expect("oversized control");
            assert_eq!(
                read_control_file(&file)
                    .expect_err("bounded read")
                    .to_string(),
                "cache control input exceeds 8 MiB"
            );
        }
    }

    mod unit_hash {
        use super::*;
        #[test]
        fn reads_hash_independently_of_package_name() {
            assert_eq!(
                unit_hash("different-package-000000000000a123.d"),
                Some(UnitHash(0xa123))
            );
        }
        #[test]
        fn preserves_zero_and_the_largest_hash() {
            assert_eq!(unit_hash("unit-0000000000000000.d").expect("zero").0, 0);
            assert_eq!(
                unit_hash("unit-ffffffffffffffff.d").expect("maximum").0,
                u64::MAX
            );
        }

        #[test]
        fn refuses_unbound_names() {
            assert_eq!(unit_hash("unbound.d"), None);
        }

        #[test]
        fn admits_only_sixteen_lowercase_hexadecimal_digits() {
            assert_eq!(
                unit_hash("unit-0123456789abcdef.d"),
                Some(UnitHash(0x0123_4567_89ab_cdef))
            );
            for name in [
                "unit-0123456789abcde.d",
                "unit-0123456789abcdef0.d",
                "unit-0123456789abcdeF.d",
                "unit-0123456789abcdeg.d",
                "unit-+123456789abcdef.d",
            ] {
                assert_eq!(unit_hash(name), None);
            }
        }
    }
    mod immutable_roots {
        use super::*;
        #[test]
        fn resolves_existing_canonical_cargo_sources() {
            let home = tempfile::tempdir().expect("Cargo home");
            fs::create_dir_all(home.path().join("registry/src")).expect("registry");
            fs::create_dir_all(home.path().join("git/checkouts")).expect("checkouts");
            let roots = immutable_roots(home.path());
            assert_eq!(roots.len(), 2);
            for root in roots {
                assert_eq!(fs::canonicalize(&root).expect("canonical"), root);
            }
        }
    }
    mod seed {
        use super::*;
        #[cfg(unix)]
        use std::ffi::OsString;
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;

        #[test]
        fn excludes_signed_hashes_that_match_an_admitted_unit_value() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let plain = fixture_unit(&target, "plain", "0000000000000abc", &[], false);
            let signed = fixture_unit(&target, "signed", "+000000000000abc", &[], false);
            let destination = root.path().join("destination");
            let signed_artifact = "debug/deps/libsigned-+000000000000abc.rlib";

            seed(
                &target,
                &destination,
                root.path(),
                &[plain.path().to_path_buf(), signed.path().to_path_buf()],
            )
            .expect("the canonical unit remains eligible");

            assert_eq!(
                fs::read(destination.join("debug/deps/libplain-0000000000000abc.rlib"))
                    .expect("admitted payload"),
                b"dependency"
            );
            assert!(!destination.join(signed_artifact).exists());
            assert_eq!(
                fs::read(target.join(signed_artifact)).expect("preserved source"),
                b"dependency"
            );
        }

        #[test]
        fn retains_control_input_just_below_the_read_bound() {
            fixture_control_boundary(8 * 1024 * 1024 - 1, b' ');
        }

        #[test]
        fn retains_control_input_at_the_read_bound() {
            fixture_control_boundary(8 * 1024 * 1024, b' ');
        }

        #[test]
        fn refuses_control_input_first_beyond_the_read_bound() {
            fixture_control_boundary(8 * 1024 * 1024 + 1, b' ');
        }

        #[test]
        fn preserves_retained_hashes_when_the_inspection_root_is_missing() {
            let root = tempfile::tempdir().expect("root");
            let missing = root.path().join("missing");
            let mut retained = BTreeSet::from([UnitHash(0xf123)]);
            let error = inspect(&missing, root.path(), &missing, &[], &mut retained)
                .expect_err("missing inspection root");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert_eq!(retained, BTreeSet::from([UnitHash(0xf123)]));
            assert!(!missing.exists());
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        #[test]
        fn refuses_a_non_unicode_depinfo_filename_before_publication() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let deps = target.join("debug/deps");
            fs::create_dir_all(&deps).expect("deps");
            let invalid_name = deps.join(OsString::from_vec(vec![255, b'.', b'd']));
            fs::write(&invalid_name, b"unit: /registry/lib.rs").expect("depinfo");
            let destination = root.path().join("destination");
            let error = seed(&target, &destination, root.path(), &[]).expect_err("invalid name");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode depinfo name");
            assert_eq!(
                fs::read(invalid_name).expect("preserved depinfo"),
                b"unit: /registry/lib.rs"
            );
            assert!(!destination.exists());
        }

        #[cfg(unix)]
        #[test]
        fn refuses_non_unicode_names_before_admitting_any_unit_state() {
            let path = Path::new("debug/deps").join(OsString::from_vec(vec![255, b'.', b'd']));
            let mut units = BTreeMap::new();
            let mut tainted = BTreeSet::new();
            let error = inspect_unit(
                &path,
                &[],
                Path::new("/work"),
                Path::new("/seed"),
                &[],
                &mut units,
                &mut tainted,
            )
            .expect_err("non-Unicode depinfo name");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode depinfo name");
            assert!(units.is_empty());
            assert!(tainted.is_empty());
        }

        #[test]
        fn skips_macro_depinfo_decoding_while_excluding_the_macro() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let dynamic = fixture_unit(&target, "macro", "000000000000aaaa", &[], true);
            let plain = fixture_unit(&target, "plain", "000000000000bbbb", &[], false);
            let malformed = target.join("debug/deps/macro-000000000000aaaa.d");
            fs::write(&malformed, [255]).expect("macro depinfo");
            let mut retained = BTreeSet::new();
            inspect(
                &target,
                root.path(),
                &target,
                &[dynamic.path().to_path_buf(), plain.path().to_path_buf()],
                &mut retained,
            )
            .expect("macro depinfo is unused");
            assert_eq!(retained, BTreeSet::from([UnitHash(0xbbbb)]));
            assert_eq!(fs::read(malformed).expect("preserved macro depinfo"), [255]);
        }

        #[test]
        fn invalidates_macro_reverse_dependency_closure() {
            let target = tempfile::tempdir().expect("target");
            let macro_source =
                fixture_unit(target.path(), "macro_crate", "000000000000aaaa", &[], true);
            let consumer = fixture_unit(
                target.path(),
                "consumer",
                "000000000000bbbb",
                &["macro_crate"],
                false,
            );
            let indirect = fixture_unit(
                target.path(),
                "indirect",
                "000000000000cccc",
                &["consumer"],
                false,
            );
            let safe = fixture_unit(target.path(), "plain", "000000000000dddd", &[], false);
            let mut hashes = BTreeSet::new();
            inspect(
                target.path(),
                target.path(),
                target.path(),
                &[
                    macro_source.path().to_path_buf(),
                    consumer.path().to_path_buf(),
                    indirect.path().to_path_buf(),
                    safe.path().to_path_buf(),
                ],
                &mut hashes,
            )
            .expect("graph");
            assert_eq!(hashes, BTreeSet::from([UnitHash(0xdddd)]));
        }

        #[test]
        fn invalidates_the_full_reverse_closure_of_a_missing_dependency() {
            let target = tempfile::tempdir().expect("target");
            let origin = fixture_unit(
                target.path(),
                "origin",
                "000000000000cccc",
                &["absent"],
                false,
            );
            let middle = fixture_unit(
                target.path(),
                "middle",
                "000000000000bbbb",
                &["origin"],
                false,
            );
            let indirect = fixture_unit(
                target.path(),
                "indirect",
                "000000000000aaaa",
                &["middle"],
                false,
            );
            let mut retained = BTreeSet::new();

            inspect(
                target.path(),
                target.path(),
                target.path(),
                &[
                    origin.path().to_path_buf(),
                    middle.path().to_path_buf(),
                    indirect.path().to_path_buf(),
                ],
                &mut retained,
            )
            .expect("missing dependency invalidates its reverse closure");

            assert!(retained.is_empty());
        }

        #[test]
        fn retains_an_immutable_dependency_and_its_immutable_consumer() {
            let target = tempfile::tempdir().expect("target");
            let base = fixture_unit(target.path(), "base", "000000000000aaaa", &[], false);
            let plain = fixture_unit(target.path(), "plain", "000000000000bbbb", &["base"], false);
            let mut retained = BTreeSet::new();

            inspect(
                target.path(),
                target.path(),
                target.path(),
                &[base.path().to_path_buf(), plain.path().to_path_buf()],
                &mut retained,
            )
            .expect("inspection");

            assert_eq!(
                retained,
                BTreeSet::from([UnitHash(0xaaaa), UnitHash(0xbbbb)])
            );
        }

        #[test]
        fn resolves_renamed_macro_edges_despite_a_crate_name_collision() {
            let target = tempfile::tempdir().expect("target");
            let dynamic = fixture_unit(target.path(), "evil_macro", "000000000000aaaa", &[], true);
            let alias = fixture_unit(target.path(), "alias", "000000000000bbbb", &[], false);
            let consumer = fixture_unit(
                target.path(),
                "consumer",
                "000000000000cccc",
                &["evil_macro"],
                false,
            );
            let graph = target
                .path()
                .join("debug/.fingerprint/consumer-000000000000cccc/lib-consumer.json");
            let json = fs::read_to_string(&graph)
                .expect("graph")
                .replace("evil_macro", "alias");
            fs::write(graph, json).expect("renamed edge");
            let mut retained = BTreeSet::new();
            inspect(
                target.path(),
                target.path(),
                target.path(),
                &[
                    dynamic.path().to_path_buf(),
                    alias.path().to_path_buf(),
                    consumer.path().to_path_buf(),
                ],
                &mut retained,
            )
            .expect("inspection");
            assert_eq!(retained, BTreeSet::from([UnitHash(0xbbbb)]));
        }

        #[test]
        fn skips_hashed_depinfo_outside_deps_before_decoding_or_binding_it() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "plain", "000000000000abcd", &[], false);
            let unused = target
                .path()
                .join("debug/.fingerprint/plain-000000000000abcd/plain-000000000000abcd.d");
            fs::write(&unused, [255]).expect("unused malformed depinfo");
            let mut retained = BTreeSet::new();

            inspect(
                target.path(),
                target.path(),
                target.path(),
                &[source.path().to_path_buf()],
                &mut retained,
            )
            .expect("only depinfo under deps binds a unit");

            assert_eq!(retained, BTreeSet::from([UnitHash(0xabcd)]));
            assert_eq!(fs::read(unused).expect("preserved unused depinfo"), [255]);
        }

        #[test]
        fn skips_unhashed_workspace_depinfo_without_losing_eligible_units() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "plain", "000000000000abcd", &[], false);
            fs::write(
                target.path().join("debug/deps/ffi.d"),
                b"unit: /workspace/src/lib.rs",
            )
            .expect("unhashed depinfo");
            let mut retained = BTreeSet::new();
            inspect(
                target.path(),
                target.path(),
                target.path(),
                &[source.path().to_path_buf()],
                &mut retained,
            )
            .expect("inspection");
            assert_eq!(retained, BTreeSet::from([UnitHash(0xabcd)]));
        }
        #[test]
        fn refuses_missing_or_malformed_fingerprint_graphs() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "plain", "000000000000abcd", &[], false);
            fs::write(
                target
                    .path()
                    .join("debug/.fingerprint/plain-000000000000abcd/lib-plain.json"),
                b"{}",
            )
            .expect("bad JSON");
            assert_eq!(
                inspect(
                    target.path(),
                    target.path(),
                    target.path(),
                    &[source.path().to_path_buf()],
                    &mut BTreeSet::new()
                )
                .expect_err("missing graph refusal")
                .to_string(),
                "missing Cargo dependency graph"
            );
        }
        #[test]
        fn refuses_a_missing_json_binding_for_one_depinfo_hash() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "plain", "000000000000abcd", &[], false);
            let json = target
                .path()
                .join("debug/.fingerprint/plain-000000000000abcd/lib-plain.json");
            fs::remove_file(json).expect("missing binding");

            let error = inspect(
                target.path(),
                target.path(),
                target.path(),
                &[source.path().to_path_buf()],
                &mut BTreeSet::new(),
            )
            .expect_err("binding refusal");

            assert_eq!(
                error.to_string(),
                "Cargo unit fingerprint binding is ambiguous or missing"
            );
        }

        #[test]
        fn refuses_two_json_bindings_for_one_depinfo_hash() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "other", "000000000000abcd", &[], false);
            let json = target
                .path()
                .join("debug/.fingerprint/other-000000000000abcd/lib-other.json");
            fs::copy(&json, json.with_file_name("lib-other-other.json")).expect("second binding");

            let error = inspect(
                target.path(),
                target.path(),
                target.path(),
                &[source.path().to_path_buf()],
                &mut BTreeSet::new(),
            )
            .expect_err("binding refusal");

            assert_eq!(
                error.to_string(),
                "Cargo unit fingerprint binding is ambiguous or missing"
            );
        }

        #[test]
        fn refuses_duplicate_depinfo_hashes_across_layouts_with_one_fingerprint() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "plain", "000000000000abcd", &[], false);
            let nested_deps = target.path().join("triple/debug/deps");
            fs::create_dir_all(&nested_deps).expect("nested deps");
            fs::copy(
                target.path().join("debug/deps/plain-000000000000abcd.d"),
                nested_deps.join("plain-000000000000abcd.d"),
            )
            .expect("duplicate depinfo");
            assert_eq!(
                inspect(
                    target.path(),
                    target.path(),
                    target.path(),
                    &[source.path().to_path_buf()],
                    &mut BTreeSet::new()
                )
                .expect_err("duplicate hash refusal")
                .to_string(),
                "duplicate Cargo unit hash"
            );
        }

        #[test]
        fn retains_only_non_workspace_unit_hashes() {
            let root = tempfile::tempdir().expect("root");
            let deps = root.path().join("debug/deps");
            fs::create_dir_all(&deps).expect("deps");
            fs::write(
                deps.join("local-000000000000abcd.d"),
                b"unit: /workspace/src/lib.rs",
            )
            .expect("local");
            let immutable = fixture_unit(root.path(), "outside", "000000000000cdef", &[], false);
            let fp = root
                .path()
                .join("debug/.fingerprint/local-000000000000abcd");
            fs::create_dir_all(&fp).expect("local fingerprint");
            fs::write(fp.join("lib-local.json"), b"{\"deps\":[]}").expect("local JSON");
            fs::write(fp.join("lib-local"), "0100000000000000").expect("local fingerprint");
            let mut hashes = BTreeSet::new();
            inspect(
                root.path(),
                Path::new("/workspace"),
                root.path(),
                &[immutable.path().to_path_buf()],
                &mut hashes,
            )
            .expect("inspection");
            assert_eq!(hashes, BTreeSet::from([UnitHash(0xcdef)]));
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_non_unicode_seed_path_before_reading_rules() {
            let seed_path = PathBuf::from(OsString::from_vec(vec![255]));
            let error = needs_rebuild(
                "unit: /registry/lib.rs",
                Path::new("/work"),
                &seed_path,
                &[],
            )
            .expect_err("non-Unicode seed path");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode seed path");
        }

        #[test]
        fn rebuilds_only_environment_values_that_reference_the_seed() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "dependency", "000000000000abcd", &[], false);
            for (comment, expected) in [
                ("# ordinary comment", false),
                ("# env-dep:UNSET", false),
                ("# env-dep:EMPTY=", false),
                ("# env-dep:VALUE=/other/output", false),
                ("# env-dep:OUT_DIR=/seed/debug/build/out", true),
            ] {
                let document = format!(
                    "unit: {}\n\n{comment}\n",
                    source.path().join("lib.rs").display()
                );
                assert_eq!(
                    needs_rebuild(
                        &document,
                        Path::new("/work"),
                        Path::new("/seed"),
                        &[source.path().to_path_buf()]
                    )
                    .expect("ordinary rule and comment"),
                    expected,
                    "{comment}"
                );
            }
        }

        #[test]
        fn rebuilds_mutable_or_missing_sources_even_inside_an_admitted_root() {
            let root = tempfile::tempdir().expect("root");
            let canonical_root = fs::canonicalize(root.path()).expect("canonical root");
            let registry = canonical_root.join("registry");
            let workspace = registry.join("workspace");
            let target = registry.join("target");
            let mutable = canonical_root.join("mutable");
            for directory in [&registry, &workspace, &target, &mutable] {
                fs::create_dir_all(directory).expect("source directory");
                fs::write(directory.join("lib.rs"), b"source").expect("source file");
            }
            for (file, expected) in [
                (registry.join("lib.rs"), false),
                (workspace.join("lib.rs"), true),
                (target.join("lib.rs"), true),
                (mutable.join("lib.rs"), true),
                (registry.join("missing.rs"), true),
                (PathBuf::from("relative.rs"), true),
            ] {
                let document = format!("unit: {}", file.display());
                assert_eq!(
                    needs_rebuild(&document, &workspace, &target, from_ref(&registry))
                        .expect("source policy"),
                    expected,
                    "{}",
                    file.display()
                );
            }
        }

        #[test]
        fn refuses_escaped_workspace_paths() {
            assert_eq!(
                needs_rebuild(
                    "unit: /work\\ space/src/lib.rs",
                    Path::new("/work space"),
                    Path::new("/seed"),
                    &[]
                )
                .expect_err("escaped space refusal")
                .to_string(),
                "unsupported depinfo escape"
            );
        }
        #[test]
        fn marks_seed_environment_paths() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "dependency", "000000000000abcd", &[], false);
            assert!(
                needs_rebuild(
                    &format!(
                        "unit: {}\n# env-dep:OUT_DIR=/seed/debug/build/out",
                        source.path().join("lib.rs").display()
                    ),
                    Path::new("/work"),
                    Path::new("/seed"),
                    &[source.path().to_path_buf()]
                )
                .expect("fixture and contract must succeed")
            );
        }
        #[test]
        fn retains_registry_sources() {
            let target = tempfile::tempdir().expect("target");
            let source = fixture_unit(target.path(), "dependency", "000000000000abcd", &[], false);
            assert!(
                !needs_rebuild(
                    &format!("unit: {}\n", source.path().join("lib.rs").display()),
                    Path::new("/work"),
                    Path::new("/seed"),
                    &[source.path().to_path_buf()]
                )
                .expect("fixture and contract must succeed")
            );
        }
        #[test]
        fn refuses_missing_rules() {
            assert_eq!(
                needs_rebuild("# comment", Path::new("/work"), Path::new("/seed"), &[])
                    .expect_err("missing rules")
                    .to_string(),
                "depinfo contains no rules"
            );
        }

        #[test]
        fn refuses_unsupported_document_whitespace_without_trimming_paths() {
            for document in [
                "unit: /a\tlib.rs",
                "unit: /a\rlib.rs",
                "unit: /a\u{a0}lib.rs",
                "unit: /a\r\n",
            ] {
                assert_eq!(
                    needs_rebuild(document, Path::new("/work"), Path::new("/seed"), &[])
                        .expect_err("unsupported whitespace")
                        .to_string(),
                    "unsupported depinfo whitespace"
                );
            }
        }

        #[test]
        fn refuses_a_line_continuation_without_joining_source_path_bytes() {
            assert_eq!(
                needs_rebuild(
                    "unit: /a\\\n/b",
                    Path::new("/work"),
                    Path::new("/seed"),
                    &[]
                )
                .expect_err("unsupported continuation")
                .to_string(),
                "unsupported depinfo escape"
            );
        }

        #[test]
        fn reads_plain_rule_and_phony_delimiters() {
            assert_eq!(
                rule_dependencies("unit.d: /registry/cash$$/lib.rs").expect("rule"),
                "/registry/cash$$/lib.rs"
            );
            assert_eq!(
                rule_dependencies("/registry/cash$$/lib.rs:").expect("phony rule"),
                ""
            );
        }

        #[test]
        fn refuses_literal_colons_in_targets_or_sources() {
            for line in [
                "a:b: /registry/lib.rs",
                "unit: /registry/package:name/lib.rs",
                "/registry/package:name/lib.rs:",
            ] {
                assert_eq!(
                    rule_dependencies(line)
                        .expect_err("colon refusal")
                        .to_string(),
                    "unsupported depinfo colon"
                );
            }
        }

        #[test]
        fn refuses_backslashes_anywhere_in_a_rule() {
            for line in [
                "unit: /a\\ b/c /d",
                "unit: /a\\home/lib.rs",
                "unit: /a\\\\b/lib.rs",
                "/a\\:",
                "unit: /a\\",
            ] {
                assert_eq!(
                    rule_dependencies(line)
                        .expect_err("escape refusal")
                        .to_string(),
                    "unsupported depinfo escape"
                );
            }
        }

        #[test]
        fn refuses_missing_targets_and_unsupported_delimiters() {
            for line in [
                ": /registry/lib.rs",
                "unit name: /registry/lib.rs",
                "unit:/registry/lib.rs",
                "unit: ",
                "unit: /registry/lib.rs ",
                "unit:  /registry/lib.rs",
                "unit: /registry/lib.rs  /registry/second.rs",
            ] {
                assert_eq!(
                    rule_dependencies(line)
                        .expect_err("rule refusal")
                        .to_string(),
                    "unsupported depinfo rule"
                );
            }
        }

        #[test]
        fn refuses_a_line_without_a_rule_delimiter() {
            assert_eq!(
                rule_dependencies("/registry/lib.rs")
                    .expect_err("no delimiter")
                    .to_string(),
                "depinfo contains no rule delimiter"
            );
        }

        #[test]
        fn parses_only_cargo_dependency_tuples() {
            let root = tempfile::tempdir().expect("root");
            let file = root.path().join("unit.json");
            fs::write(&file, r#"{"deps":[[1,"dependency",false,2]]}"#).expect("JSON");
            assert_eq!(fingerprint_dependencies(&file).expect("graph"), [2]);
            fs::write(&file, r#"{"deps":[[1,"dependency"]]}"#).expect("bad JSON");
            assert_eq!(
                fingerprint_dependencies(&file)
                    .expect_err("unknown tuple")
                    .to_string(),
                "unknown Cargo dependency shape"
            );
        }

        #[test]
        fn preserves_files_when_a_dependency_control_file_is_missing() {
            let root = tempfile::tempdir().expect("root");
            let missing = root.path().join("missing.json");
            let preserved = root.path().join("preserved");
            fs::write(&preserved, b"original").expect("preserved file");
            let error = fingerprint_dependencies(&missing).expect_err("missing control file");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(!missing.exists());
            assert_eq!(fs::read(preserved).expect("preserved file"), b"original");
        }

        #[test]
        fn refuses_wrong_types_in_every_dependency_tuple_field_before_publication() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let source = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let graph =
                target.join("debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json");
            let destination = root.path().join("destination");
            for tuple in [
                r#"[null,"dependency",false,2]"#,
                "[1,null,false,2]",
                r#"[1,"dependency",null,2]"#,
                r#"[1,"dependency",false,null]"#,
            ] {
                let document = format!(r#"{{"deps":[{tuple}]}}"#);
                fs::write(&graph, &document).expect("wrong dependency field");
                let error = seed(
                    &target,
                    &destination,
                    root.path(),
                    &[source.path().to_path_buf()],
                )
                .expect_err("wrong field refused");
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.to_string(), "unknown Cargo dependency shape");
                assert!(!destination.exists());
                assert_eq!(
                    fs::read_to_string(&graph).expect("preserved graph"),
                    document
                );
            }
        }

        #[test]
        fn preserves_both_original_file_times_after_copying() {
            const SECONDS: u64 = 1_600_000_000;
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let artifact = source.join("debug/deps/libdependency-000000000000abcd.rlib");
            fs::create_dir_all(artifact.parent().expect("artifact parent")).expect("deps");
            fs::write(&artifact, b"payload").expect("payload");
            let old = UNIX_EPOCH
                .checked_add(Duration::from_secs(SECONDS))
                .expect("old time");
            File::open(&artifact)
                .expect("artifact")
                .set_times(FileTimes::new().set_accessed(old).set_modified(old))
                .expect("original times");
            let destination = root.path().join("destination");
            copy_artifact(
                &source,
                &artifact,
                &destination,
                &BTreeSet::from([UnitHash(0xabcd)]),
            )
            .expect("copy");
            let copied =
                fs::metadata(destination.join("debug/deps/libdependency-000000000000abcd.rlib"))
                    .expect("copied metadata");
            assert_eq!(copied.accessed().expect("copied access time"), old);
            assert_eq!(copied.modified().expect("copied modification time"), old);
        }

        #[test]
        fn decodes_cargo_little_endian_fingerprints() {
            let root = tempfile::tempdir().expect("root");
            let json = root.path().join("lib-unit.json");
            fs::write(json.with_extension(""), "19ee23b984b3ce6d").expect("fingerprint");
            assert_eq!(
                fingerprint_value(&json).expect("identity"),
                7_912_458_977_959_734_809
            );
        }

        #[test]
        fn refuses_missing_short_or_non_hexadecimal_fingerprints() {
            let root = tempfile::tempdir().expect("root");
            let json = root.path().join("lib-unit.json");
            assert_eq!(
                fingerprint_value(&json)
                    .expect_err("missing fingerprint")
                    .kind(),
                io::ErrorKind::NotFound
            );
            fs::write(json.with_extension(""), "01").expect("short");
            assert_eq!(
                fingerprint_value(&json)
                    .expect_err("short fingerprint")
                    .to_string(),
                "unknown Cargo fingerprint encoding"
            );
            fs::write(json.with_extension(""), "xxxxxxxxxxxxxxxx").expect("invalid");
            assert_eq!(
                fingerprint_value(&json)
                    .expect_err("non-hexadecimal fingerprint")
                    .to_string(),
                "unknown Cargo fingerprint encoding"
            );
        }

        #[test]
        fn refuses_noncanonical_fingerprint_encodings() {
            let root = tempfile::tempdir().expect("root");
            let json = root.path().join("lib-unit.json");
            for value in [
                " 0000000000000001",
                "+000000000000001",
                "00000000000000AB",
                "0000000000000001\n",
            ] {
                fs::write(json.with_extension(""), value).expect("encoding");
                assert_eq!(
                    fingerprint_value(&json)
                        .expect_err("noncanonical encoding")
                        .to_string(),
                    "unknown Cargo fingerprint encoding"
                );
            }
        }

        #[test]
        fn removes_unadmitted_artifact_hashes() {
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let destination = root.path().join("destination");
            fs::create_dir_all(source.join("debug/deps")).expect("deps");
            fs::create_dir(&destination).expect("destination");
            fs::write(
                source.join("debug/deps/liblocal-000000000000abcd.rlib"),
                b"stale",
            )
            .expect("local");
            copy_directory(&source, &destination, &BTreeSet::new()).expect("copy");
            assert!(
                !destination
                    .join("debug/deps/liblocal-000000000000abcd.rlib")
                    .exists()
            );
        }

        #[test]
        fn refuses_a_payload_that_is_no_longer_a_regular_file() {
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let artifact = source.join("debug/deps/libdependency-000000000000abcd.rlib");
            fs::create_dir_all(&artifact).expect("changed artifact");
            let destination = root.path().join("destination");
            let retained = BTreeSet::from([UnitHash(0xabcd)]);
            let error = copy_artifact(&source, &artifact, &destination, &retained)
                .expect_err("nonregular artifact");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                "artifact must remain an independent regular file"
            );
            assert!(artifact.is_dir());
            assert!(!destination.exists());
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_link_inside_a_fingerprint_container() {
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let container = source.join("debug/.fingerprint/dependency-000000000000abcd");
            fs::create_dir_all(&container).expect("fingerprint container");
            let link = container.join("lib-dependency");
            symlink("missing", &link).expect("link");
            let destination = root.path().join("destination");
            let error = seed(&source, &destination, root.path(), &[]).expect_err("link refused");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                "admitted Cargo artifact is a link or special file"
            );
            assert_eq!(
                fs::read_link(link).expect("preserved link"),
                Path::new("missing")
            );
            assert!(!destination.exists());
        }

        #[test]
        fn preserves_destination_when_the_copy_source_is_missing() {
            let root = tempfile::tempdir().expect("root");
            let missing = root.path().join("missing");
            let destination = root.path().join("destination");
            fs::write(&destination, b"preserved").expect("destination");
            let error = copy_directory(&missing, &destination, &BTreeSet::new())
                .expect_err("missing source");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert_eq!(
                fs::read(destination).expect("preserved destination"),
                b"preserved"
            );
        }

        #[test]
        fn matches_fingerprint_hash_instead_of_crate_name() {
            let hashes = BTreeSet::new();
            assert!(
                excluded(
                    Path::new("debug/.fingerprint/package-000000000000abcd/lib-package"),
                    &hashes
                )
                .expect("fixture and contract must succeed")
            );
        }

        #[test]
        fn refuses_an_artifact_path_without_a_filename() {
            let error = excluded(Path::new(""), &BTreeSet::new()).expect_err("missing name");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "non-Unicode artifact name");
        }
        #[test]
        fn preserves_nested_payload_names() {
            assert!(
                !excluded(
                    Path::new(
                        "llvm-cov-target/triple/debug/.fingerprint/payload-000000000000abcd/dep-lib-payload"
                    ),
                    &BTreeSet::from([UnitHash(0xabcd)])
                )
                .expect("fixture and contract must succeed")
            );
        }
        #[test]
        fn omits_root_reports() {
            for name in ["nextest", "mutants.out", "tmp", "a.profraw", "a.profdata"] {
                assert!(
                    excluded(Path::new(name), &BTreeSet::new())
                        .expect("fixture and contract must succeed")
                );
            }
        }
        #[test]
        fn omits_profiles_inside_admitted_dependency_containers() {
            let hashes = BTreeSet::from([UnitHash(0xabcd)]);
            assert!(
                excluded(
                    Path::new("debug/deps/profile-000000000000abcd.profraw"),
                    &hashes
                )
                .expect("profile")
            );
            assert!(
                excluded(
                    Path::new("debug/.fingerprint/package-000000000000abcd/lib-package.profdata"),
                    &hashes
                )
                .expect("profile")
            );
        }
        #[test]
        fn refuses_a_missing_artifact_root_without_changing_collected_paths() {
            let owner = tempfile::tempdir().expect("owner");
            let missing = owner.path().join("missing");
            let mut files = vec![PathBuf::from("preserved")];
            let error = artifact_files(&missing, &mut files).expect_err("missing root");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert_eq!(files, vec![PathBuf::from("preserved")]);
            assert!(!missing.exists());
        }

        #[test]
        fn preserves_a_file_used_as_the_artifact_root() {
            let owner = tempfile::tempdir().expect("owner");
            let root = owner.path().join("file");
            fs::write(&root, b"preserved bytes").expect("file root");
            let error = artifact_files(&root, &mut Vec::new()).expect_err("file root");
            assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
            assert_eq!(fs::read(root).expect("preserved file"), b"preserved bytes");
        }

        #[test]
        fn prunes_nested_generated_units_before_links() {
            let target = tempfile::tempdir().expect("target");
            let nested = target.path().join("llvm-cov-target/triple");
            let _source = fixture_unit(&nested, "dependency", "000000000000abcd", &[], false);
            let mut generated_sources = Vec::new();
            for name in [
                "build",
                "incremental",
                "tmp",
                "examples",
                "nextest",
                "mutants.out",
            ] {
                let generated = nested.join("debug").join(name).join("package/out");
                generated_sources.push(fixture_unit(
                    &generated,
                    "generated",
                    "000000000000cdef",
                    &[],
                    false,
                ));
                #[cfg(unix)]
                symlink("missing", generated.join("debug/deps/link")).expect("excluded link");
            }
            let mut files = Vec::new();
            artifact_files(target.path(), &mut files).expect("files");
            assert!(
                generated_sources
                    .iter()
                    .all(|source| source.path().exists())
            );
            let relative = files
                .into_iter()
                .map(|path| {
                    path.strip_prefix(target.path())
                        .expect("target child")
                        .to_path_buf()
                })
                .collect::<BTreeSet<_>>();
            assert_eq!(
                relative,
                BTreeSet::from([
                    PathBuf::from(
                        "llvm-cov-target/triple/debug/deps/dependency-000000000000abcd.d"
                    ),
                    PathBuf::from(
                        "llvm-cov-target/triple/debug/deps/libdependency-000000000000abcd.rlib"
                    ),
                    PathBuf::from(
                        "llvm-cov-target/triple/debug/.fingerprint/dependency-000000000000abcd/lib-dependency"
                    ),
                    PathBuf::from(
                        "llvm-cov-target/triple/debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json"
                    ),
                ])
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_link_inside_an_admitted_dependency_container() {
            let target = tempfile::tempdir().expect("target");
            fs::create_dir_all(target.path().join("debug/deps")).expect("deps");
            symlink("missing", target.path().join("debug/deps/link")).expect("admitted link");
            assert_eq!(
                artifact_files(target.path(), &mut Vec::new())
                    .expect_err("link refusal")
                    .to_string(),
                "admitted Cargo artifact is a link or special file"
            );
        }
        fn refuses_control(relative: &str, bytes: &[u8], expected: &str) {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let source = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            fs::write(target.join(relative), bytes).expect("corrupt control");
            let destination = root.path().join("destination");
            let error = seed(
                &target,
                &destination,
                root.path(),
                &[source.path().to_path_buf()],
            )
            .expect_err("control refusal");
            assert_eq!(error.to_string(), expected);
            assert!(!destination.exists());
        }

        #[test]
        fn refuses_missing_dependency_graphs_before_publishing_any_payload() {
            refuses_control(
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
                b"{}",
                "missing Cargo dependency graph",
            );
        }

        #[test]
        fn refuses_nontuple_dependencies_before_publishing_any_payload() {
            refuses_control(
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
                br#"{"deps":[false]}"#,
                "malformed Cargo dependency",
            );
        }

        #[test]
        fn refuses_short_dependency_tuples_before_publishing_any_payload() {
            refuses_control(
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
                br#"{"deps":[[1,"dependency",false]]}"#,
                "unknown Cargo dependency shape",
            );
        }

        #[test]
        fn refuses_non_unicode_depinfo_before_publishing_any_payload() {
            refuses_control(
                "debug/deps/dependency-000000000000abcd.d",
                &[255],
                "non-Unicode Cargo depinfo",
            );
        }

        #[cfg(unix)]
        #[test]
        fn refuses_a_raw_target_that_forges_an_immutable_source_rule() {
            let root = tempfile::tempdir().expect("root");
            let trusted = tempfile::tempdir().expect("immutable root");
            let trusted_file = trusted.path().join("lib.rs");
            fs::write(&trusted_file, b"trusted source").expect("trusted source");
            let target = PathBuf::from(format!(
                "{}/a: {}\n#tail/target",
                root.path().display(),
                trusted_file.display()
            ));
            let _fixture = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let mutable = root.path().join("mutable.rs");
            fs::write(&mutable, b"mutable source").expect("mutable source");
            let depinfo = target.join("debug/deps/dependency-000000000000abcd");
            fs::write(
                depinfo.with_extension("d"),
                fixture_depinfo(
                    &depinfo.display().to_string(),
                    &[mutable.display().to_string()],
                ),
            )
            .expect("raw producer target");
            let destination = root.path().join("destination");

            let error = seed(
                &target,
                &destination,
                root.path(),
                &[trusted.path().to_path_buf()],
            )
            .expect_err("unsupported seed path");

            assert_eq!(error.to_string(), "unsupported seed path");
            assert!(!destination.exists());
        }

        #[cfg(unix)]
        #[test]
        fn refuses_an_unsupported_canonical_seed_path_through_a_plain_alias() {
            let root = tempfile::tempdir().expect("root");
            let parent = root.path().join("source space");
            let target = parent.join("target");
            let immutable = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let alias = root.path().join("alias");
            symlink(&parent, &alias).expect("parent alias");
            let destination = root.path().join("destination");

            let error = seed(
                &alias.join("target"),
                &destination,
                root.path(),
                &[immutable.path().to_path_buf()],
            )
            .expect_err("canonical seed path refusal");

            assert_eq!(error.to_string(), "unsupported seed path");
            assert!(!destination.exists());
        }

        #[test]
        fn refuses_a_trailing_backslash_before_the_source_list_separator() {
            refuses_control(
                "debug/deps/dependency-000000000000abcd.d",
                b"unit.d: /registry/a-main.rs /registry/b-alias\\ /registry/c-next.rs\n\nunit.rlib: /registry/a-main.rs /registry/b-alias\\ /registry/c-next.rs\n\n/registry/a-main.rs:\n/registry/b-alias\\:\n/registry/c-next.rs:\n",
                "unsupported depinfo escape",
            );
        }

        #[test]
        fn refuses_a_source_lf_that_hides_a_mutable_source_in_a_comment() {
            refuses_control(
                "debug/deps/dependency-000000000000abcd.d",
                b"unit.d: /registry/a-main.rs /registry/b-alias:\n#x/lib.rs /workspace/mutable.rs\n\nunit.rlib: /registry/a-main.rs /registry/b-alias:\n#x/lib.rs /workspace/mutable.rs\n\n/registry/a-main.rs:\n/registry/b-alias:\n#x/lib.rs:\n/workspace/mutable.rs:\n",
                "unsupported depinfo colon",
            );
        }

        #[test]
        fn refuses_a_source_lf_that_forges_another_phony_rule() {
            refuses_control(
                "debug/deps/dependency-000000000000abcd.d",
                b"unit.d: /registry/a-main.rs /registry/b-alias:\n/registry/c-decoy: /registry/c-next.rs\n\nunit.rlib: /registry/a-main.rs /registry/b-alias:\n/registry/c-decoy: /registry/c-next.rs\n\n/registry/a-main.rs:\n/registry/b-alias:\n/registry/c-decoy::\n/registry/c-next.rs:\n",
                "unsupported depinfo colon",
            );
        }

        #[test]
        fn refuses_a_shared_target_and_source_lf_that_hides_every_source() {
            refuses_control(
                "debug/deps/dependency-000000000000abcd.d",
                b"/root/shared:\n#tail/target/unit.d: /root/shared:\n#tail/registry/lib.rs\n\n/root/shared:\n#tail/target/unit.rlib: /root/shared:\n#tail/registry/lib.rs\n\n/root/shared:\n#tail/registry/lib.rs:\n",
                "depinfo contains no rules",
            );
        }

        #[test]
        fn refuses_a_leading_lf_source_that_hides_a_mutable_source_in_a_comment() {
            refuses_control(
                "debug/deps/dependency-000000000000abcd.d",
                b"unit.d: /registry/lib.rs \n#t.rs /workspace/mutable.rs\n\nunit.rlib: /registry/lib.rs \n#t.rs /workspace/mutable.rs\n\n/registry/lib.rs:\n\n#t.rs:\n/workspace/mutable.rs:\n",
                "unsupported depinfo rule",
            );
        }

        #[test]
        fn refuses_non_unicode_unit_fingerprints_before_publishing_any_payload() {
            refuses_control(
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency",
                &[255],
                "non-Unicode Cargo unit fingerprint",
            );
        }

        #[test]
        fn refuses_noncanonical_unit_fingerprints_before_publishing_any_payload() {
            for value in [
                " 0000000000000001",
                "+000000000000001",
                "00000000000000AB",
                "0000000000000001\n",
                "xxxxxxxxxxxxxxxx",
            ] {
                refuses_control(
                    "debug/.fingerprint/dependency-000000000000abcd/lib-dependency",
                    value.as_bytes(),
                    "unknown Cargo fingerprint encoding",
                );
            }
        }

        #[test]
        fn refuses_a_dependency_name_with_the_wrong_json_type() {
            refuses_control(
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json",
                br#"{"deps":[[1,false,false,2]]}"#,
                "unknown Cargo dependency shape",
            );
        }
        use fixture_harness::workspace::REMOVED_VARIABLES;
        use std::process::Command;
        #[test]
        fn refuses_empty_seeds_without_creating_a_destination() {
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            fs::create_dir(&source).expect("source");
            let destination = root.path().join("destination");
            assert_eq!(
                seed(&source, &destination, root.path(), &[])
                    .expect_err("empty seed refusal")
                    .to_string(),
                "no relocatable dependency units"
            );
            assert!(!destination.exists());
        }

        #[expect(
            clippy::single_call_fn,
            reason = "separates native Cargo protocol assertions from fixture construction"
        )]
        fn assert_cargo_run_output(
            stdout: &str,
            target: &Path,
            copied_paths: Option<&BTreeSet<PathBuf>>,
        ) {
            let mut artifacts = Vec::new();
            let mut program_output = Vec::new();
            for line in stdout.lines() {
                if let Ok(message) = serde_json::from_str::<serde_json::Value>(line) {
                    if message.get("reason").and_then(serde_json::Value::as_str)
                        == Some("compiler-artifact")
                    {
                        artifacts.push(message);
                    }
                } else {
                    program_output.push(line);
                }
            }
            assert_eq!(program_output, [target.to_str().expect("Unicode target")]);
            if let Some(copied) = copied_paths {
                let artifact = |name| {
                    artifacts
                        .iter()
                        .find(|message| {
                            message
                                .get("target")
                                .and_then(|cargo_target| cargo_target.get("name"))
                                .and_then(serde_json::Value::as_str)
                                == Some(name)
                        })
                        .expect("native Cargo compiler artifact")
                };
                let plain_artifact = artifact("plain_witness");
                assert_eq!(
                    plain_artifact
                        .get("fresh")
                        .and_then(serde_json::Value::as_bool),
                    Some(true)
                );
                assert!(
                    plain_artifact
                        .get("filenames")
                        .and_then(serde_json::Value::as_array)
                        .expect("native Cargo artifact filenames")
                        .iter()
                        .any(|filename| {
                            copied.contains(
                                &fs::canonicalize(filename.as_str().expect("artifact filename"))
                                    .expect("canonical Cargo artifact"),
                            )
                        })
                );
                assert_eq!(
                    artifact("consumer_witness")
                        .get("fresh")
                        .and_then(serde_json::Value::as_bool),
                    Some(false)
                );
            }
        }

        #[test]
        #[expect(
            clippy::literal_string_with_formatting_args,
            reason = "the fixture writes literal Rust source containing its own format expression"
        )]
        fn real_cargo_macro_paths_rebind_after_seed_deletion() {
            let root = tempfile::tempdir().expect("workspace");
            let external = tempfile::tempdir().expect("external");
            let macro_crate = external.path().join("macro");
            let consumer = external.path().join("consumer");
            let plain = external.path().join("plain");
            for path in [&macro_crate, &consumer, &plain, root.path()] {
                fs::create_dir_all(path.join("src")).expect("sources");
            }
            fs::write(macro_crate.join("Cargo.toml"), "[package]\nname=\"path-macro-witness\"\nversion=\"0.0.0\"\nedition=\"2024\"\n[lib]\nproc-macro=true\n").expect("macro manifest");
            fs::write(macro_crate.join("src/lib.rs"), r#"#[proc_macro] pub fn target(_:proc_macro::TokenStream)->proc_macro::TokenStream { format!("{:?}", std::env::var("CARGO_TARGET_DIR").unwrap()).parse().unwrap() }"#).expect("macro source");
            fs::write(consumer.join("Cargo.toml"), "[package]\nname=\"consumer-witness\"\nversion=\"0.0.0\"\nedition=\"2024\"\n[dependencies]\npath-macro-witness={path=\"../macro\"}\n").expect("consumer manifest");
            fs::write(
                consumer.join("src/lib.rs"),
                "pub fn target() -> &'static str { path_macro_witness::target!() }",
            )
            .expect("consumer source");
            fs::write(
                plain.join("Cargo.toml"),
                "[package]\nname=\"plain-witness\"\nversion=\"0.0.0\"\nedition=\"2024\"\n",
            )
            .expect("plain manifest");
            fs::write(plain.join("src/lib.rs"), "pub fn value() -> u8 { 7 }")
                .expect("plain source");
            fs::write(root.path().join("Cargo.toml"), format!("[package]\nname=\"seed-witness\"\nversion=\"0.0.0\"\nedition=\"2024\"\n[dependencies]\nconsumer-witness={{path={consumer:?}}}\nplain-witness={{path={plain:?}}}\n")).expect("manifest");
            fs::write(
                root.path().join("rust-toolchain.toml"),
                include_str!("../rust-toolchain.toml"),
            )
            .expect("pinned fixture toolchain");
            fs::write(
                root.path().join("src/main.rs"),
                "fn main() { assert_eq!(plain_witness::value(), 7); println!(\"{}\", consumer_witness::target()); }",
            )
            .expect("main");
            let original = root.path().join("original");
            let cloned = root.path().join("cloned");
            for target in [&original, &cloned] {
                if target == &cloned {
                    seed(
                        &original,
                        &cloned,
                        root.path(),
                        &[fs::canonicalize(external.path()).expect("canonical source root")],
                    )
                    .expect("seed");
                    fs::remove_dir_all(&original).expect("delete seed");
                }
                let copied = if target == &cloned {
                    fs::read_dir(cloned.join("debug/deps"))
                        .expect("copied dependencies")
                        .map(|entry| {
                            fs::canonicalize(entry.expect("copied artifact").path())
                                .expect("canonical copied artifact")
                        })
                        .collect::<BTreeSet<_>>()
                } else {
                    BTreeSet::new()
                };
                let mut command = Command::new("cargo");
                for variable in REMOVED_VARIABLES {
                    command.env_remove(variable);
                }
                let output = command
                    .args(["run", "--quiet", "--message-format=json", "--manifest-path"])
                    .arg(root.path().join("Cargo.toml"))
                    .arg("--target-dir")
                    .arg(target)
                    .current_dir(root.path())
                    .env_remove("RUSTUP_TOOLCHAIN")
                    .env("CARGO_PROFILE_DEV_DEBUG", "0")
                    .env("CARGO_TARGET_DIR", target)
                    .output()
                    .expect("Cargo");
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let stdout = String::from_utf8(output.stdout).expect("Unicode Cargo output");
                assert_cargo_run_output(&stdout, target, (target == &cloned).then_some(&copied));
            }
        }
        #[test]
        fn refusal_never_publishes_a_partial_destination() {
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let destination = root.path().join("destination");
            let fixture = fixture_unit(&source, "dependency", "000000000000abcd", &[], false);
            fs::write(
                source.join("debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json"),
                b"malformed",
            )
            .expect("corrupt");
            assert_eq!(
                seed(
                    &source,
                    &destination,
                    root.path(),
                    &[fixture.path().to_path_buf()]
                )
                .expect_err("malformed JSON refusal")
                .to_string(),
                "malformed Cargo fingerprint JSON"
            );
            assert!(!destination.exists());
        }
        #[test]
        fn nested_cargo_layouts_keep_only_bound_artifacts() {
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let destination = root.path().join("destination");
            let nested = source.join("llvm-cov-target/triple");
            let fixture = fixture_unit(&nested, "dependency", "000000000000abcd", &[], false);
            fs::write(
                nested.join("debug/.fingerprint/dependency-000000000000abcd/dep-lib-dependency"),
                b"fingerprint payload",
            )
            .expect("Cargo payload");
            for name in [
                "debug/build/package/out/generated.rs",
                "debug/incremental/state",
                "tmp/state/marker",
                "debug/tool",
                "debug/stale.profraw",
                "debug/deps/profile-000000000000abcd.profraw",
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.profdata",
                "unknown-runtime-state/marker",
            ] {
                let path = nested.join(name);
                fs::create_dir_all(path.parent().expect("parent")).expect("parent dirs");
                fs::write(path, b"stale").expect("stale");
            }
            seed(
                &source,
                &destination,
                root.path(),
                &[fixture.path().to_path_buf()],
            )
            .expect("seed");
            assert!(
                destination
                    .join("llvm-cov-target/triple/debug/deps/libdependency-000000000000abcd.rlib")
                    .exists()
            );
            assert_eq!(
                fs::read(destination.join("llvm-cov-target/triple/debug/.fingerprint/dependency-000000000000abcd/dep-lib-dependency"))
                    .expect("retained Cargo payload"),
                b"fingerprint payload"
            );
            for name in [
                "debug/build",
                "debug/incremental",
                "tmp",
                "debug/tool",
                "debug/stale.profraw",
                "debug/deps/profile-000000000000abcd.profraw",
                "debug/.fingerprint/dependency-000000000000abcd/lib-dependency.profdata",
                "unknown-runtime-state/marker",
            ] {
                assert!(
                    !destination
                        .join("llvm-cov-target/triple")
                        .join(name)
                        .exists()
                );
            }
        }
        #[test]
        fn preserves_explicit_old_file_times() {
            let root = tempfile::tempdir().expect("fixture and contract must succeed");
            let source = root.path().join("source");
            let destination = root.path().join("destination");
            fs::create_dir_all(source.join("debug/deps"))
                .expect("fixture and contract must succeed");
            let immutable = fixture_unit(&source, "dependency", "000000000000abcd", &[], false);
            let file = source.join("debug/deps/libdependency-000000000000abcd.rlib");
            fs::write(&file, b"dependency").expect("fixture and contract must succeed");
            let old = UNIX_EPOCH + Duration::from_secs(123_456);
            File::open(&file)
                .expect("fixture and contract must succeed")
                .set_times(FileTimes::new().set_modified(old))
                .expect("fixture and contract must succeed");
            seed(
                &source,
                &destination,
                root.path(),
                &[immutable.path().to_path_buf()],
            )
            .expect("fixture and contract must succeed");
            assert_eq!(
                fs::metadata(destination.join("debug/deps/libdependency-000000000000abcd.rlib"))
                    .expect("fixture and contract must succeed")
                    .modified()
                    .expect("fixture and contract must succeed"),
                old
            );
        }
        #[test]
        fn isolates_destination_writes() {
            let root = tempfile::tempdir().expect("fixture and contract must succeed");
            let source = root.path().join("source");
            let destination = root.path().join("destination");
            fs::create_dir_all(source.join("debug/deps"))
                .expect("fixture and contract must succeed");
            let immutable = fixture_unit(&source, "dependency", "000000000000abcd", &[], false);
            fs::write(
                source.join("debug/deps/libdependency-000000000000abcd.rlib"),
                b"original",
            )
            .expect("fixture and contract must succeed");
            seed(
                &source,
                &destination,
                root.path(),
                &[immutable.path().to_path_buf()],
            )
            .expect("fixture and contract must succeed");
            fs::write(
                destination.join("debug/deps/libdependency-000000000000abcd.rlib"),
                b"changed",
            )
            .expect("fixture and contract must succeed");
            assert_eq!(
                fs::read(source.join("debug/deps/libdependency-000000000000abcd.rlib"))
                    .expect("fixture and contract must succeed"),
                b"original"
            );
        }
        #[test]
        fn refuses_an_existing_destination() {
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let immutable = fixture_unit(&source, "dependency", "000000000000abcd", &[], false);
            let destination = root.path().join("destination");
            fs::create_dir(&destination).expect("destination");
            fs::write(destination.join("preserved"), b"existing").expect("marker");
            assert_eq!(
                seed(
                    &source,
                    &destination,
                    root.path(),
                    &[immutable.path().to_path_buf()]
                )
                .expect_err("existing destination refusal")
                .to_string(),
                "dependency destination already exists"
            );
            assert_eq!(
                fs::read(destination.join("preserved")).expect("existing marker"),
                b"existing"
            );
        }

        #[cfg(unix)]
        #[test]
        fn preserves_a_dangling_destination_symlink() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let source = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let destination = root.path().join("destination");
            symlink("absent", &destination).expect("dangling destination");
            let error = seed(
                &target,
                &destination,
                root.path(),
                &[source.path().to_path_buf()],
            )
            .expect_err("existing destination refusal");
            assert_eq!(error.to_string(), "dependency destination already exists");
            assert_eq!(
                fs::read_link(destination).expect("preserved link"),
                Path::new("absent")
            );
        }

        #[test]
        fn preserves_a_file_used_as_the_destination_parent() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let source = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let parent = root.path().join("file-parent");
            fs::write(&parent, b"preserved parent").expect("file parent");
            let destination = parent.join("destination");

            let error = seed(
                &target,
                &destination,
                root.path(),
                &[source.path().to_path_buf()],
            )
            .expect_err("destination lookup refusal");

            assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
            assert_eq!(
                fs::read(&parent).expect("unchanged parent"),
                b"preserved parent"
            );
            assert!(!destination.exists());
        }
        #[test]
        fn preserves_a_missing_seed_root_error_without_publishing() {
            let root = tempfile::tempdir().expect("root");
            let destination = root.path().join("destination");
            let error = seed(&root.path().join("missing"), &destination, root.path(), &[])
                .expect_err("missing seed root");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert!(!destination.exists());
            assert_eq!(
                fs::read_dir(root.path()).expect("untouched root").count(),
                0
            );
        }

        #[cfg(unix)]
        #[test]
        fn preserves_a_staging_creation_error_without_publishing() {
            use std::os::unix::fs::PermissionsExt as _;
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let immutable = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let parent = root.path().join("readonly");
            fs::create_dir(&parent).expect("destination parent");
            let destination = parent.join("destination");
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o555))
                .expect("read-only parent");
            let result = seed(
                &target,
                &destination,
                root.path(),
                &[immutable.path().to_path_buf()],
            );
            fs::set_permissions(&parent, fs::Permissions::from_mode(0o700))
                .expect("cleanup permissions");

            assert_eq!(
                result.expect_err("staging creation refusal").kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(!destination.exists());
            assert_eq!(fs::read_dir(parent).expect("no staging entry").count(), 0);
            assert_eq!(
                fs::read(target.join("debug/deps/libdependency-000000000000abcd.rlib"))
                    .expect("preserved payload"),
                b"dependency"
            );
        }

        #[test]
        fn refuses_destinations_without_a_parent_or_file_name() {
            let source = tempfile::tempdir().expect("source");
            for (destination, cause) in [
                (Path::new("/"), "destination has no parent"),
                (Path::new("."), "destination has no name"),
                (Path::new(".."), "destination has no name"),
            ] {
                let error = seed(source.path(), destination, source.path(), &[])
                    .expect_err("invalid destination path");
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert_eq!(error.to_string(), cause);
                assert_eq!(
                    fs::read_dir(source.path())
                        .expect("preserved source")
                        .count(),
                    0
                );
            }
        }

        #[test]
        fn refuses_a_destination_that_contains_the_seed() {
            let root = tempfile::tempdir().expect("root");
            let destination = root.path().join("parent");
            let source = destination.join("source");
            fs::create_dir_all(&source).expect("source");
            fs::write(source.join("preserved"), b"original").expect("marker");

            let error = seed(&source, &destination, root.path(), &[])
                .expect_err("destination contains the source");

            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "dependency seed roots must be disjoint");
            assert_eq!(
                fs::read(source.join("preserved")).expect("preserved source"),
                b"original"
            );
        }

        #[test]
        fn preserves_canonicalization_errors_for_missing_source_or_destination_parent() {
            let root = tempfile::tempdir().expect("root");
            let missing = root.path().join("missing");
            let destination = root.path().join("destination");
            for (source, output) in [
                (missing.as_path(), destination),
                (root.path(), missing.join("destination")),
            ] {
                let error = canonical_roots(source, &output, root.path())
                    .expect_err("missing canonicalization input");
                assert_eq!(error.kind(), io::ErrorKind::NotFound);
                assert!(!output.exists());
            }
        }

        #[test]
        fn refuses_a_missing_workspace_before_inspecting_or_publishing() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            fs::create_dir(&target).expect("source");
            fs::write(target.join("preserved"), b"original").expect("marker");
            let destination = root.path().join("destination");
            let error = seed(&target, &destination, &root.path().join("missing"), &[])
                .expect_err("missing workspace");
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert_eq!(
                fs::read(target.join("preserved")).expect("preserved source"),
                b"original"
            );
            assert!(!destination.exists());
        }

        #[test]
        fn refuses_a_destination_inside_the_seed() {
            let root = tempfile::tempdir().expect("root");
            let error = seed(
                root.path(),
                &root.path().join("nested"),
                Path::new("/workspace"),
                &[],
            )
            .expect_err("overlapping roots");
            assert_eq!(error.to_string(), "dependency seed roots must be disjoint");
        }

        #[test]
        fn refuses_relative_workspace_sources_inside_an_immutable_root() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let _source = fixture_unit(&target, "workspace", "000000000000abcd", &[], false);
            fs::write(
                target.join("debug/deps/workspace-000000000000abcd.d"),
                b"unit: src/lib.rs\n",
            )
            .expect("relative workspace depinfo");
            let workspace = tempfile::tempdir().expect("separate workspace");
            let ambient =
                fs::canonicalize(env!("CARGO_MANIFEST_DIR")).expect("ambient source root");
            let destination = root.path().join("destination");
            let error = seed(&target, &destination, workspace.path(), from_ref(&ambient))
                .expect_err("relative workspace unit must rebuild");
            assert_eq!(error.to_string(), "no relocatable dependency units");
            assert!(!destination.exists());
        }

        fn refuses_source_alias(actual_name: &str, immutable_name: &str, expected: &str) {
            let root = tempfile::tempdir().expect("root");
            let workspace = tempfile::tempdir().expect("separate workspace");
            let canonical_root = fs::canonicalize(root.path()).expect("canonical root");
            let target = canonical_root.join("target");
            let _source = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let actual = canonical_root.join(actual_name);
            let immutable = canonical_root.join(immutable_name);
            for path in [&actual, &immutable] {
                fs::create_dir_all(path).expect("source root");
                fs::write(path.join("lib.rs"), b"source bytes").expect("source");
            }
            let actual_file = actual.join("lib.rs");
            fs::write(
                target.join("debug/deps/dependency-000000000000abcd.d"),
                format!(
                    "unit: {}\n\n{}:\n",
                    actual_file.display(),
                    actual_file.display()
                ),
            )
            .expect("producer depinfo");
            let destination = canonical_root.join("destination");
            assert_eq!(
                seed(&target, &destination, workspace.path(), &[immutable])
                    .expect_err("mutable alias must refuse")
                    .to_string(),
                expected
            );
            assert!(!destination.exists());
        }

        #[test]
        fn refuses_a_literal_backslash_source_alias_outside_the_immutable_root() {
            refuses_source_alias("source\\home", "sourcehome", "unsupported depinfo escape");
        }

        #[test]
        fn refuses_a_literal_double_dollar_source_alias_outside_the_immutable_root() {
            refuses_source_alias("cash$$home", "cash$home", "no relocatable dependency units");
        }

        #[test]
        fn refuses_canonical_workspace_sources_inside_an_immutable_root() {
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let _source = fixture_unit(&target, "workspace", "000000000000abcd", &[], false);
            let workspace = root.path().join("workspace");
            let sibling = root.path().join("sibling");
            fs::create_dir(&workspace).expect("workspace");
            fs::create_dir(&sibling).expect("sibling");
            fs::write(workspace.join("lib.rs"), b"mutable workspace").expect("workspace source");
            let alias = sibling.join("../workspace/lib.rs");
            fs::write(
                target.join("debug/deps/workspace-000000000000abcd.d"),
                format!("unit: {}\n", alias.display()),
            )
            .expect("aliased depinfo");
            let destination = root.path().join("destination");
            let error = seed(
                &target,
                &destination,
                &workspace,
                &[fs::canonicalize(root.path()).expect("immutable enclosing root")],
            )
            .expect_err("canonical workspace unit must rebuild");
            assert_eq!(error.to_string(), "no relocatable dependency units");
            assert!(!destination.exists());
        }

        #[cfg(unix)]
        #[test]
        fn withholds_destination_when_an_admitted_payload_cannot_be_copied() {
            use std::os::unix::fs::PermissionsExt as _;
            let root = tempfile::tempdir().expect("root");
            let target = root.path().join("source");
            let source = fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
            let artifact = target.join("debug/deps/libdependency-000000000000abcd.rlib");
            fs::set_permissions(&artifact, fs::Permissions::from_mode(0o0))
                .expect("unreadable payload");
            let destination = root.path().join("destination");
            let error = seed(
                &target,
                &destination,
                root.path(),
                &[source.path().to_path_buf()],
            )
            .expect_err("payload copy refusal");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(!destination.exists());
            assert_eq!(
                fs::read_dir(root.path()).expect("staging cleanup").count(),
                1
            );
        }
        #[cfg(unix)]
        #[test]
        fn preserves_read_only_dependency_times() {
            use std::os::unix::fs::PermissionsExt as _;
            let root = tempfile::tempdir().expect("root");
            let source = root.path().join("source");
            let destination = root.path().join("destination");
            fs::create_dir_all(source.join("debug/deps")).expect("source");
            let immutable = fixture_unit(&source, "dependency", "000000000000abcd", &[], false);
            let artifact = source.join("debug/deps/libdependency-000000000000abcd.rlib");
            fs::write(&artifact, b"readonly").expect("source bytes");
            let old = UNIX_EPOCH + Duration::from_secs(123_456);
            File::open(&artifact)
                .expect("open")
                .set_times(FileTimes::new().set_modified(old))
                .expect("old time");
            fs::set_permissions(&artifact, fs::Permissions::from_mode(0o444)).expect("permissions");
            seed(
                &source,
                &destination,
                root.path(),
                &[immutable.path().to_path_buf()],
            )
            .expect("copy readonly");
            assert_eq!(
                fs::metadata(destination.join("debug/deps/libdependency-000000000000abcd.rlib"))
                    .expect("copy metadata")
                    .modified()
                    .expect("copy time"),
                old
            );
        }
        #[cfg(unix)]
        #[test]
        fn refuses_a_symlinked_root() {
            let root = tempfile::tempdir().expect("fixture and contract must succeed");
            let link = root.path().join("link");
            symlink(root.path(), &link).expect("fixture and contract must succeed");
            let error = seed(
                &link,
                &root.path().join("destination"),
                Path::new("/workspace"),
                &[],
            )
            .expect_err("symlinked seed root");
            assert_eq!(
                error.to_string(),
                "the dependency seed must be a real directory"
            );
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::expect_used,
    clippy::inline_modules,
    reason = "generated contract fixtures fail loudly"
)]
mod proptests {
    mod bounded_control_bytes {
        use super::super::bounded_control_bytes;
        use proptest::prelude::*;
        use std::io::ErrorKind;
        const CONTROL_LIMIT: usize = 8 * 1024 * 1024;

        proptest! {
            #[test]
            fn admits_only_readable_control_lengths_and_preserves_every_generated_byte(
                length in prop::sample::select(vec![0, CONTROL_LIMIT - 1, CONTROL_LIMIT, CONTROL_LIMIT + 1]),
                byte in any::<u8>(),
            ) {
                let result = bounded_control_bytes(vec![byte; length]);
                if length <= CONTROL_LIMIT {
                    prop_assert_eq!(result.expect("bounded control bytes"), vec![byte; length]);
                } else {
                    let error = result.expect_err("oversized control bytes");
                    prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                    prop_assert_eq!(error.to_string(), "cache control input exceeds 8 MiB");
                }
            }

        }
    }

    mod read_control_file {
        use proptest::collection::vec;
        use proptest::prelude::*;
        use std::fs::{self, File};
        const MAX_EXTRA: u64 = 1024;

        proptest! {
            #[test]
            fn preserves_every_generated_control_byte(bytes in vec(any::<u8>(), 0..256)) {
                let root = tempfile::tempdir().expect("root");
                let file = root.path().join("control");
                fs::write(&file, &bytes).expect("control");
                prop_assert_eq!(super::super::read_control_file(&file).expect("bytes"), bytes);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]
            #[test]
            fn refuses_every_generated_oversized_control_file(extra in 1..=MAX_EXTRA) {
                const MAX_BYTES: u64 = 8 * 1024 * 1024;
                let root = tempfile::tempdir().expect("root");
                let file = root.path().join("control");
                File::create(&file)
                    .expect("control")
                    .set_len(MAX_BYTES.checked_add(extra).expect("bounded extra"))
                    .expect("oversized control");
                prop_assert_eq!(
                    super::super::read_control_file(&file)
                        .expect_err("bounded read").to_string(),
                    "cache control input exceeds 8 MiB"
                );
            }
        }
    }

    mod immutable_roots {
        use proptest::prelude::*;
        use std::fs;

        proptest! {
            #[test]
            fn canonicalizes_every_existing_source_root(name in "[a-z]{1,12}") {
                let root = tempfile::tempdir().expect("root");
                let home = root.path().join(name);
                let source = home.join("registry/src");
                fs::create_dir_all(&source).expect("source");
                prop_assert_eq!(
                    super::super::immutable_roots(&home),
                    vec![fs::canonicalize(source).expect("canonical source")]
                );
            }
        }
    }

    mod seed {
        use super::super::{
            copy_artifact, copy_directory, excluded, fixture_control_boundary, fixture_depinfo,
            needs_rebuild, rule_dependencies, seed,
        };
        use core::slice::from_ref;
        use proptest::collection::vec;
        use proptest::prelude::*;
        use std::collections::{BTreeMap, BTreeSet};
        #[cfg(unix)]
        use std::ffi::OsString;
        use std::fs;
        use std::io::{self, ErrorKind};
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        use std::path::{Path, PathBuf};
        const MAX_DEPTH: usize = 8;
        const FIELDS: usize = 4;
        const CONTROL_LIMIT: usize = 8 * 1024 * 1024;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]
            #[test]
            fn preserves_control_read_boundaries_for_every_generated_whitespace(
                whitespace in prop::sample::select(vec![b' ', b'\t', b'\r', b'\n']),
            ) {
                for length in [CONTROL_LIMIT - 1, CONTROL_LIMIT, CONTROL_LIMIT + 1] {
                    fixture_control_boundary(length, whitespace);
                }
            }
        }

        proptest! {
            #[test]
            fn preserves_every_missing_seed_root_error(name in "[a-z]{1,12}") {
                let root = tempfile::tempdir().expect("root");
                let destination = root.path().join("destination");
                let error = seed(&root.path().join(name), &destination, root.path(), &[]).expect_err("missing seed root");
                prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                prop_assert!(!destination.exists());
                prop_assert_eq!(fs::read_dir(root.path()).expect("untouched root").count(), 0);
            }

            #[test]
            fn refuses_every_non_directory_seed_without_changing_bytes(bytes in vec(any::<u8>(), 0..64)) {
                let root = tempfile::tempdir().expect("root");
                let source = root.path().join("source");
                let destination = root.path().join("destination");
                fs::write(&source, &bytes).expect("seed file");
                let error = seed(&source, &destination, root.path(), &[]).expect_err("non-directory seed");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "the dependency seed must be a real directory");
                prop_assert_eq!(fs::read(source).expect("preserved seed file"), bytes);
                prop_assert!(!destination.exists());
            }

            #[test]
            fn refuses_every_empty_seed_without_publishing(name in "[a-z]{1,12}") {
                let root = tempfile::tempdir().expect("root");
                let source = root.path().join(format!("seed-{name}"));
                fs::create_dir_all(&source).expect("empty seed");
                let destination = root.path().join("destination");
                let error = seed(&source, &destination, root.path(), &[]).expect_err("empty seed");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "no relocatable dependency units");
                prop_assert!(!destination.exists());
                prop_assert_eq!(fs::read_dir(source).expect("preserved seed").count(), 0);
            }

            #[cfg(unix)]
            #[test]
            fn refuses_every_unsupported_canonical_seed_path_through_a_plain_alias(
                name in "[a-z]{1,12}",
                separator in prop::sample::select(vec![' ', ':', '\\', '\n', '\r', '\t']),
            ) {
                let root = tempfile::tempdir().expect("root");
                let parent = root.path().join(format!("{name}{separator}source"));
                let target = parent.join("target");
                let immutable = super::super::fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                let alias = root.path().join("alias");
                symlink(&parent, &alias).expect("parent alias");
                let destination = root.path().join("destination");
                let error = seed(&alias.join("target"), &destination, root.path(), &[immutable.path().to_path_buf()]).expect_err("canonical seed refusal");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "unsupported seed path");
                prop_assert!(!destination.exists());
            }

            #[test]
            fn preserves_every_existing_destination(
                directory in any::<bool>(),
                bytes in vec(any::<u8>(), 0..64),
            ) {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join("source");
                let immutable = super::super::fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                let destination = root.path().join("destination");
                let marker = if directory {
                    fs::create_dir_all(&destination).expect("existing directory");
                    destination.join("preserved")
                } else { destination.clone() };
                fs::write(&marker, &bytes).expect("existing destination bytes");
                let error = seed(&target, &destination, root.path(), &[immutable.path().to_path_buf()]).expect_err("existing destination refusal");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "dependency destination already exists");
                prop_assert_eq!(fs::read(marker).expect("preserved destination bytes"), bytes);
            }

            #[test]
            fn preserves_every_file_used_as_the_destination_parent(bytes in vec(any::<u8>(), 0..64)) {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join("source");
                let immutable = super::super::fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                let parent = root.path().join("file-parent");
                fs::write(&parent, &bytes).expect("file parent");
                let destination = parent.join("destination");
                let error = seed(&target, &destination, root.path(), &[immutable.path().to_path_buf()]).expect_err("destination lookup refusal");
                prop_assert_eq!(error.kind(), ErrorKind::NotADirectory);
                prop_assert_eq!(fs::read(parent).expect("preserved parent"), bytes);
                prop_assert!(!destination.exists());
            }

            #[test]
            fn refuses_every_generated_destination_without_a_parent_or_name(
                name in "[a-z]{1,12}",
                case in prop::sample::select(vec![("/", "destination has no parent"), (".", "destination has no name"), ("..", "destination has no name")]),
            ) {
                let root = tempfile::tempdir().expect("root");
                let source = root.path().join(name);
                fs::create_dir_all(&source).expect("source");
                let error = seed(&source, Path::new(case.0), root.path(), &[]).expect_err("invalid destination path");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), case.1);
                prop_assert_eq!(fs::read_dir(source).expect("preserved source").count(), 0);
            }

            #[test]
            fn refuses_every_overlap_direction_without_changing_source_bytes(
                name in "[a-z]{1,12}",
                destination_inside in any::<bool>(),
                bytes in vec(any::<u8>(), 0..64),
            ) {
                let root = tempfile::tempdir().expect("root");
                let parent = root.path().join(name);
                let nested = parent.join("source");
                fs::create_dir_all(&nested).expect("nested source");
                let marker = nested.join("preserved");
                fs::write(&marker, &bytes).expect("marker");
                let (source, destination) = if destination_inside { (&parent, &nested) } else { (&nested, &parent) };
                let error = seed(source, destination, root.path(), &[]).expect_err("overlapping roots");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "dependency seed roots must be disjoint");
                prop_assert_eq!(fs::read(marker).expect("preserved source"), bytes);
            }

            #[test]
            fn excludes_every_transitive_macro_or_missing_dependency_closure(
                name in "[a-z]{1,12}",
                dynamic in any::<bool>(),
                retain_safe in any::<bool>(),
            ) {
                let target = tempfile::tempdir().expect("target");
                let unknown = if dynamic { Vec::new() } else { vec!["absent"] };
                let origin = super::super::fixture_unit(target.path(), "origin", "000000000000cccc", &unknown, dynamic);
                let middle = super::super::fixture_unit(target.path(), "middle", "000000000000bbbb", &["origin"], false);
                let indirect_name = format!("case_{name}");
                let indirect = super::super::fixture_unit(target.path(), &indirect_name, "000000000000aaaa", &["middle"], false);
                let safe = retain_safe.then(|| {
                    let plain = super::super::fixture_unit(target.path(), "plain", "000000000000dddd", &[], false);
                    let clean = super::super::fixture_unit(target.path(), "clean", "000000000000eeee", &["plain"], false);
                    (plain, clean)
                });
                if dynamic {
                    fs::write(target.path().join("debug/deps/origin-000000000000cccc.d"), [255]).expect("unused macro depinfo");
                }
                let mut immutable = [origin.path(), middle.path(), indirect.path()]
                    .map(Path::to_path_buf).to_vec();
                if let Some(sources) = safe.as_ref() {
                    immutable.extend([sources.0.path(), sources.1.path()].map(Path::to_path_buf));
                }
                let mut retained = BTreeSet::new();
                super::super::inspect(target.path(), target.path(), target.path(), &immutable, &mut retained)
                    .expect("complete graph");
                let expected = if retain_safe {
                    BTreeSet::from([
                        super::super::UnitHash(0xdddd), super::super::UnitHash(0xeeee),
                    ])
                } else {
                    BTreeSet::new()
                };
                prop_assert_eq!(retained, expected);
            }

            #[test]
            fn retains_a_reverse_dependency_closure_only_while_its_origin_is_immutable(
                name in "[a-z]{1,12}",
                origin_immutable in any::<bool>(),
            ) {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join("source");
                let origin = super::super::fixture_unit(&target, "origin", "000000000000cccc", &[], false);
                let middle = super::super::fixture_unit(&target, "middle", "000000000000bbbb", &["origin"], false);
                let indirect_name = format!("case_{name}");
                let indirect = super::super::fixture_unit(&target, &indirect_name, "000000000000aaaa", &["middle"], false);
                let plain = super::super::fixture_unit(&target, "plain", "000000000000dddd", &[], false);
                let mut immutable = [middle.path(), indirect.path(), plain.path()].map(Path::to_path_buf).to_vec();
                if origin_immutable {
                    immutable.push(origin.path().to_path_buf());
                }
                let destination = root.path().join("destination");

                seed(&target, &destination, root.path(), &immutable).expect("plain dependency remains eligible");

                prop_assert!(destination.join("debug/deps/libplain-000000000000dddd.rlib").is_file());
                for relative in [
                    String::from("debug/deps/liborigin-000000000000cccc.rlib"),
                    String::from("debug/deps/libmiddle-000000000000bbbb.rlib"),
                    format!("debug/deps/lib{indirect_name}-000000000000aaaa.rlib"),
                ] {
                    prop_assert_eq!(destination.join(&relative).exists(), origin_immutable);
                    prop_assert!(target.join(relative).is_file());
                }
            }

            #[test]
            fn preserves_hashes_on_every_missing_inspection_root(name in "[a-z]{1,12}") {
                let root = tempfile::tempdir().expect("root");
                let missing = root.path().join(name);
                let mut retained = BTreeSet::from([super::super::UnitHash(0xf123)]);
                let error = super::super::inspect(&missing, root.path(), &missing, &[], &mut retained)
                    .expect_err("missing inspection root");
                prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                prop_assert_eq!(retained, BTreeSet::from([super::super::UnitHash(0xf123)]));
                prop_assert!(!missing.exists());
            }

            #[test]
            fn refuses_every_malformed_inspection_control_before_publication(
                name in prop_oneof![Just(String::from("other")), "[a-z]{1,12}"],
                case in prop::sample::select(vec![
                    ("missing-value", ErrorKind::NotFound, ""),
                    ("invalid-value", ErrorKind::InvalidData, "unknown Cargo fingerprint encoding"),
                    ("missing-binding", ErrorKind::InvalidData, "Cargo unit fingerprint binding is ambiguous or missing"),
                    ("duplicate-binding", ErrorKind::InvalidData, "Cargo unit fingerprint binding is ambiguous or missing"),
                    ("invalid-utf8", ErrorKind::InvalidData, "non-Unicode Cargo depinfo"),
                    ("missing-rules", ErrorKind::InvalidData, "depinfo contains no rules"),
                ]),
            ) {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join("source");
                let source = super::super::fixture_unit(&target, &name, "000000000000abcd", &[], false);
                let graph = target.join(format!("debug/.fingerprint/{name}-000000000000abcd/lib-{name}.json"));
                let depinfo = target.join(format!("debug/deps/{name}-000000000000abcd.d"));
                match case.0 {
                    "missing-value" => fs::remove_file(graph.with_extension("")).expect("missing fingerprint"),
                    "invalid-value" => fs::write(graph.with_extension(""), b"not hexadecimal").expect("fingerprint"),
                    "missing-binding" => fs::remove_file(&graph).expect("missing graph"),
                    "duplicate-binding" => { fs::copy(&graph, graph.with_file_name(format!("lib-{name}-other.json"))).expect("second graph"); },
                    "invalid-utf8" => fs::write(&depinfo, [255]).expect("non-Unicode depinfo"),
                    _ => fs::write(&depinfo, b"# comment").expect("missing rules"),
                }
                let destination = root.path().join("destination");
                let error = seed(&target, &destination, root.path(), &[source.path().to_path_buf()])
                    .expect_err("malformed inspection control");
                prop_assert_eq!(error.kind(), case.1);
                if !case.2.is_empty() {
                    prop_assert_eq!(error.to_string(), case.2);
                }
                prop_assert!(!destination.exists());
            }

            #[test]
            fn skips_unhashed_and_non_dependency_rules_without_losing_safe_units(name in "[a-z]{1,12}") {
                let target = tempfile::tempdir().expect("target");
                let source = super::super::fixture_unit(target.path(), &name, "000000000000abcd", &[], false);
                let fingerprint = target.path().join(format!("debug/.fingerprint/{name}-000000000000abcd"));
                fs::write(target.path().join("debug/deps/unhashed.d"), b"malformed unused rule").expect("unhashed rule");
                fs::write(fingerprint.join(format!("{name}-000000000000abcd.d")), [255]).expect("non-deps rule");
                let mut retained = BTreeSet::new();
                super::super::inspect(target.path(), target.path(), target.path(), &[source.path().to_path_buf()], &mut retained)
                    .expect("unused rules are skipped");
                prop_assert_eq!(retained, BTreeSet::from([super::super::UnitHash(0xabcd)]));
            }

            #[test]
            fn refuses_duplicate_unit_hashes_in_every_nested_layout(depth in 1..MAX_DEPTH) {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join("source");
                let source = super::super::fixture_unit(&target, "plain", "000000000000abcd", &[], false);
                let mut nested = target.clone();
                for _ in 0..depth {
                    nested = nested.join("layout");
                }
                let deps = nested.join("debug/deps");
                fs::create_dir_all(&deps).expect("nested deps");
                fs::copy(target.join("debug/deps/plain-000000000000abcd.d"), deps.join("plain-000000000000abcd.d"))
                    .expect("duplicate depinfo");
                let destination = root.path().join("destination");
                let error = seed(&target, &destination, root.path(), &[source.path().to_path_buf()])
                    .expect_err("duplicate hash");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "duplicate Cargo unit hash");
                prop_assert!(!destination.exists());
            }

            #[cfg(unix)]
            #[test]
            fn refuses_every_non_unicode_depinfo_name(name in "[a-z]{1,12}") {
                let mut bytes = name.into_bytes();
                bytes.extend_from_slice(&[255, b'.', b'd']);
                let path = Path::new("debug/deps").join(OsString::from_vec(bytes));
                let mut units = BTreeMap::new();
                let mut tainted = BTreeSet::new();
                let error = super::super::inspect_unit(&path, &[], Path::new("/work"), Path::new("/seed"), &[], &mut units, &mut tainted)
                    .expect_err("non-Unicode depinfo name");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "non-Unicode depinfo name");
                prop_assert!(units.is_empty());
                prop_assert!(tainted.is_empty());
            }
        }

        proptest! {
            #[test]
            fn taints_every_generated_macro_consumer(name in "[a-z]{1,12}") {
                let root = tempfile::tempdir().expect("root");
                let macro_source = super::super::fixture_unit(root.path(), "macro", "000000000000aaaa", &[], true);
                let consumer = super::super::fixture_unit(root.path(), &name, "000000000000bbbb", &["macro"], false);
                let mut retained = BTreeSet::new();
                super::super::inspect(
                    root.path(), root.path(), root.path(),
                    &[macro_source.path().to_path_buf(), consumer.path().to_path_buf()], &mut retained
                ).expect("inspect");
                prop_assert!(retained.is_empty());
            }
        }

        proptest! {
            #[test]
            fn classifies_every_generated_source_by_its_mutability(
                name in "[a-z]{1,12}",
                case in prop::sample::select(vec![
                    ("registry", false), ("workspace", true), ("target", true),
                    ("mutable", true), ("missing", true),
                ]),
            ) {
                let root = tempfile::tempdir().expect("root");
                let canonical_root = fs::canonicalize(root.path()).expect("canonical root");
                let registry = canonical_root.join("registry");
                let workspace = registry.join("workspace");
                let target = registry.join("target");
                let directory = match case.0 {
                    "registry" | "missing" => registry.clone(),
                    "workspace" => workspace.clone(),
                    "target" => target.clone(),
                    _ => canonical_root.join("mutable"),
                };
                fs::create_dir_all(&directory).expect("source directory");
                let file = directory.join(format!("{name}.rs"));
                if case.0 != "missing" {
                    fs::write(&file, b"source").expect("source file");
                }
                let document = format!("unit: {}", file.display());
                prop_assert_eq!(
                    needs_rebuild(&document, &workspace, &target, from_ref(&registry)).expect("source policy"),
                    case.1
                );
            }

            #[test]
            fn interprets_only_seed_references_in_generated_environment_comments(
                name in "[a-z]{1,12}",
                comment in prop::sample::select(vec![
                    ("# comment", false), ("# env-dep:UNSET", false),
                    ("# env-dep:EMPTY=", false), ("# env-dep:VALUE=/other", false),
                    ("# env-dep:VALUE=/seed/output", true),
                ]),
            ) {
                let root = tempfile::tempdir().expect("root");
                let canonical_root = fs::canonicalize(root.path()).expect("canonical root");
                let file = canonical_root.join(format!("{name}.rs"));
                fs::write(&file, b"source").expect("source file");
                let document = format!("unit: {}\n\n{}\n", file.display(), comment.0);
                prop_assert_eq!(
                    needs_rebuild(&document, Path::new("/work"), Path::new("/seed"), from_ref(&canonical_root))
                        .expect("rule and comment"),
                    comment.1
                );
            }

            #[test]
            fn refuses_every_generated_rule_free_document(comment in "[a-z]{0,12}") {
                let error = needs_rebuild(&format!("\n# {comment}\n"), Path::new("/work"), Path::new("/seed"), &[])
                    .expect_err("missing rules");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "depinfo contains no rules");
            }

            #[test]
            fn refuses_every_unsupported_document_whitespace(
                name in "[a-z]{1,12}",
                separator in prop::sample::select(vec!['\t', '\r', '\u{a0}', '\u{2028}']),
            ) {
                let error = needs_rebuild(&format!("unit: /{name}{separator}lib.rs"), Path::new("/work"), Path::new("/seed"), &[])
                    .expect_err("unsupported whitespace");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "unsupported depinfo whitespace");
            }

            #[cfg(unix)]
            #[test]
            fn refuses_every_non_unicode_seed_path(name in "[a-z]{1,12}") {
                let mut bytes = name.into_bytes();
                bytes.push(255);
                let seed_path = PathBuf::from(OsString::from_vec(bytes));
                let error = needs_rebuild("unit: /registry/lib.rs", Path::new("/work"), &seed_path, &[])
                    .expect_err("non-Unicode seed path");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "non-Unicode seed path");
            }
        }

        proptest! {
            #[test]
            fn invalidates_every_relative_source_inside_an_ambient_immutable_root(dots in 0..MAX_DEPTH) {
                let workspace = tempfile::tempdir().expect("separate workspace");
                let ambient = fs::canonicalize(env!("CARGO_MANIFEST_DIR")).expect("ambient source root");
                let document = format!("unit: {}src/lib.rs", "./".repeat(dots));
                prop_assert!(needs_rebuild(
                    &document, workspace.path(), Path::new("/seed"), from_ref(&ambient)
                ).expect("valid depinfo"));
            }
        }

        proptest! {
            #[test]
            fn accepted_rules_under_supported_seed_paths_bind_every_original_name(
                names in vec(prop_oneof![
                    4 => "[a-z0-9_#$.-]{1,16}".prop_map(|name| format!("/registry/{name}/lib.rs")),
                    1 => "[a-z0-9 \\\\:#$\n./_-]{1,16}",
                    1 => Just("\n#t.rs".to_owned())
                ], 1..5),
                target in prop_oneof![
                    4 => "[a-z0-9 \\\\:#$\n./_-]{1,16}",
                    1 => "[a-z]{1,4}: /registry/[a-z]{1,4}/lib.rs\n#[a-z]{1,4}"
                ]
            ) {
                let sources = names;
                let seed = format!("/seed/{target}");
                let document = fixture_depinfo(&format!("{seed}/debug/deps/unit"), &sources);
                let actual = document.split('\n')
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(|line| {
                        rule_dependencies(line).map(|dependencies| {
                            dependencies
                                .split(' ')
                                .filter(|word| !word.is_empty())
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect::<io::Result<Vec<_>>>();
                // Test source binding only within the helper's supported seed-path domain.
                let accepted = needs_rebuild(
                    &document, Path::new("/workspace"), Path::new(&seed), &[]
                ).is_ok() && actual.as_ref().is_ok_and(|lists| {
                    lists.iter().any(|list| !list.is_empty())
                        && lists.iter().flatten().all(|word| Path::new(word).is_absolute())
                });

                prop_assert!(!accepted || actual.as_ref().is_ok_and(|lists| {
                    lists.iter().all(|list| list.is_empty() || *list == sources)
                }), "document {:?}, parsed {:?}, sources {:?}", document, actual, sources);
            }

            #[test]
            fn admits_every_unescaped_producer_list(
                names in vec("[a-z0-9_#$.-]{1,16}", 1..5)
            ) {
                let sources = names
                    .into_iter()
                    .map(|name| format!("/registry/{name}/lib.rs"))
                    .collect::<Vec<_>>();
                let document = fixture_depinfo("unit", &sources);
                let actual = document.split('\n')
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .map(|line| {
                        rule_dependencies(line).map(|dependencies| {
                            dependencies
                                .split(' ')
                                .filter(|word| !word.is_empty())
                                .map(str::to_owned)
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect::<io::Result<Vec<_>>>()
                    .expect("ordinary producer list");
                prop_assert!(needs_rebuild(
                    &document, Path::new("/workspace"), Path::new("/seed"), &[]
                ).is_ok());
                let source_count = sources.len();
                let mut expected = vec![sources.clone(), sources];
                expected.extend(vec![Vec::new(); source_count]);

                prop_assert_eq!(actual, expected);
            }

            #[test]
            fn refuses_every_generated_unsupported_rule_without_decoding_it(
                name in "[a-z]{1,12}",
                case in prop::sample::select(vec![
                    ("unit: /registry/escaped\\name", "unsupported depinfo escape"),
                    ("no-delimiter", "depinfo contains no rule delimiter"),
                    ("unit: /registry/colon:name", "unsupported depinfo colon"),
                    (": /registry/source", "unsupported depinfo rule"),
                    ("unit name: /registry/source", "unsupported depinfo rule"),
                    ("unit:/registry/source", "unsupported depinfo rule"),
                    ("unit: ", "unsupported depinfo rule"),
                    ("unit: /registry/source ", "unsupported depinfo rule"),
                    ("unit:  /registry/source", "unsupported depinfo rule"),
                ]),
            ) {
                let (rule, expected) = case;
                let document = format!("{name}{rule}");
                // Prefix only ordinary targets; an empty target must stay empty.
                let input = if rule.starts_with(':') { rule } else { document.as_str() };
                let error = rule_dependencies(input).expect_err("unsupported rule");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), expected);
            }
        }

        proptest! {
            #[test]
            fn preserves_every_dependency_fingerprint(identity in any::<u64>()) {
                let root = tempfile::tempdir().expect("root");
                let file = root.path().join("unit.json");
                fs::write(&file, format!(r#"{{"deps":[[1,"dependency",false,{identity}]]}}"#)).expect("JSON");
                prop_assert_eq!(super::super::fingerprint_dependencies(&file).expect("deps"), vec![identity]);
            }

            #[test]
            fn refuses_every_generated_missing_dependency_control_file(name in "[a-z]{1,12}") {
                let root = tempfile::tempdir().expect("root");
                let missing = root.path().join(format!("{name}.json"));
                let error = super::super::fingerprint_dependencies(&missing).expect_err("missing control file");
                prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                prop_assert!(!missing.exists());
            }

            #[test]
            fn refuses_every_unsupported_dependency_graph_without_changing_it(
                name in "[a-z]{1,12}",
                case in prop::sample::select(vec![
                    ("{", "malformed Cargo fingerprint JSON"),
                    ("{}", "missing Cargo dependency graph"),
                    (r#"{"deps":null}"#, "missing Cargo dependency graph"),
                    (r#"{"deps":[null]}"#, "malformed Cargo dependency"),
                    (r#"{"deps":[[]]}"#, "unknown Cargo dependency shape"),
                    (r#"{"deps":[[1,"dependency",false,2,3]]}"#, "unknown Cargo dependency shape"),
                ]),
            ) {
                let root = tempfile::tempdir().expect("root");
                let file = root.path().join(format!("{name}.json"));
                let (document, expected) = case;
                fs::write(&file, document).expect("unsupported graph");
                let error = super::super::fingerprint_dependencies(&file).expect_err("graph refused");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), expected);
                prop_assert_eq!(fs::read_to_string(file).expect("preserved graph"), document);
            }

            #[test]
            fn decodes_every_generated_unit_fingerprint(identity in any::<u64>()) {
                let root = tempfile::tempdir().expect("root");
                let json = root.path().join("lib-unit.json");
                fs::write(json.with_extension(""), format!("{:016x}", identity.swap_bytes())).expect("fingerprint");
                prop_assert_eq!(super::super::fingerprint_value(&json).expect("identity"), identity);
            }

            #[test]
            fn preserves_json_when_a_unit_fingerprint_is_missing(name in "[a-z]{1,12}") {
                let root = tempfile::tempdir().expect("root");
                let json = root.path().join(format!("{name}.json"));
                fs::write(&json, b"preserved").expect("JSON");
                let error = super::super::fingerprint_value(&json).expect_err("missing fingerprint");
                prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                prop_assert_eq!(fs::read(&json).expect("preserved JSON"), b"preserved");
                prop_assert!(!json.with_extension("").exists());
            }

            #[test]
            fn refuses_every_non_unicode_unit_fingerprint(byte in 0x80..=u8::MAX) {
                let root = tempfile::tempdir().expect("root");
                let json = root.path().join("lib-unit.json");
                fs::write(json.with_extension(""), [byte]).expect("fingerprint");
                let error = super::super::fingerprint_value(&json).expect_err("non-Unicode fingerprint");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "non-Unicode Cargo unit fingerprint");
                prop_assert_eq!(fs::read(json.with_extension("")).expect("preserved fingerprint"), [byte]);
            }

            #[test]
            fn refuses_every_generated_noncanonical_unit_fingerprint(value in prop_oneof![
                "[0-9a-f]{0,15}|[0-9a-f]{17,32}",
                "[0-9a-f]{15}[A-F]",
                "[0-9a-f]{15}[G-Zg-z]",
            ]) {
                let root = tempfile::tempdir().expect("root");
                let json = root.path().join("lib-unit.json");
                fs::write(json.with_extension(""), &value).expect("fingerprint");
                let error = super::super::fingerprint_value(&json).expect_err("noncanonical fingerprint");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "unknown Cargo fingerprint encoding");
                prop_assert_eq!(fs::read_to_string(json.with_extension("")).expect("preserved fingerprint"), value);
            }

            #[test]
            fn admits_every_sixteen_digit_lowercase_unit_hash(identity in any::<u64>()) {
                let hash = format!("{identity:016x}");
                let name = format!("package-{hash}.d");
                prop_assert_eq!(super::super::unit_hash(&name), Some(super::super::UnitHash(identity)));
            }

            #[test]
            fn refuses_signed_unit_hashes(suffix in "[0-9a-f]{15}") {
                let name = format!("package-+{suffix}.d");
                prop_assert_eq!(super::super::unit_hash(&name), None);
            }

            #[test]
            fn refuses_fifteen_and_seventeen_digit_unit_hashes(hash in "[0-9a-f]{15}|[0-9a-f]{17}") {
                let name = format!("package-{hash}.d");
                prop_assert_eq!(super::super::unit_hash(&name), None);
            }

            #[test]
            fn refuses_every_uppercase_hexadecimal_unit_hash(prefix in "[0-9a-f]{15}", upper in "[A-F]") {
                let name = format!("package-{prefix}{upper}.d");
                prop_assert_eq!(super::super::unit_hash(&name), None);
            }

            #[test]
            fn refuses_every_nonhexadecimal_unit_hash(prefix in "[0-9a-f]{15}", invalid in "[G-Zg-z]") {
                let name = format!("package-{prefix}{invalid}.d");
                prop_assert_eq!(super::super::unit_hash(&name), None);
            }

            #[test]
            fn refuses_every_unit_name_without_a_hash_delimiter(name in "[a-z0-9_]{1,32}") {
                let filename = format!("{name}.d");
                prop_assert_eq!(super::super::unit_hash(&filename), None);
            }

            #[test]
            fn omits_every_unretained_payload_without_creating_a_destination(
                identity in any::<u64>(), bytes in vec(any::<u8>(), 0..64),
            ) {
                let root = tempfile::tempdir().expect("root");
                let source = root.path().join("source");
                let destination = root.path().join("destination");
                let artifact = source.join(format!("debug/deps/libdependency-{identity:016x}.rlib"));
                fs::create_dir_all(artifact.parent().expect("artifact parent")).expect("deps");
                fs::write(&artifact, &bytes).expect("payload");
                copy_directory(&source, &destination, &BTreeSet::new()).expect("omitted payload");
                prop_assert!(!destination.exists());
                prop_assert_eq!(fs::read(artifact).expect("original payload"), bytes);
            }

            #[test]
            fn refuses_every_changed_payload_directory(identity in any::<u64>()) {
                let root = tempfile::tempdir().expect("root");
                let source = root.path().join("source");
                let artifact = source.join(format!("debug/deps/libdependency-{identity:016x}.rlib"));
                fs::create_dir_all(&artifact).expect("changed artifact");
                let destination = root.path().join("destination");
                let retained = BTreeSet::from([super::super::UnitHash(identity)]);
                let error = copy_artifact(&source, &artifact, &destination, &retained)
                    .expect_err("nonregular artifact");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "artifact must remain an independent regular file");
                prop_assert!(artifact.is_dir());
                prop_assert!(!destination.exists());
            }

            #[test]
            fn preserves_every_destination_when_the_copy_source_is_missing(bytes in vec(any::<u8>(), 0..64)) {
                let root = tempfile::tempdir().expect("root");
                let missing = root.path().join("missing");
                let destination = root.path().join("destination");
                fs::write(&destination, &bytes).expect("destination");
                let error = copy_directory(&missing, &destination, &BTreeSet::new())
                    .expect_err("missing source");
                prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                prop_assert_eq!(fs::read(destination).expect("preserved destination"), bytes);
            }

            #[test]
            fn excludes_profiles_and_names_outside_cargo_containers(
                name in "[a-z]{1,12}",
                extension in prop::sample::select(vec!["profraw", "profdata"]),
            ) {
                let retained = BTreeSet::from([super::super::UnitHash(0xabcd)]);
                for path in [
                    PathBuf::from(format!("debug/deps/{name}-000000000000abcd.{extension}")),
                    PathBuf::from(format!("debug/.fingerprint/{name}-000000000000abcd/report.{extension}")),
                    PathBuf::from(name),
                ] {
                    prop_assert!(excluded(&path, &retained).expect("classification"));
                }
            }

            #[cfg(unix)]
            #[test]
            fn refuses_every_non_unicode_artifact_name(byte in 0x80..=u8::MAX) {
                let name = OsString::from_vec(vec![b'a', byte]);
                let error = excluded(&PathBuf::from(name), &BTreeSet::new())
                    .expect_err("non-Unicode name");
                prop_assert_eq!(error.kind(), ErrorKind::InvalidData);
                prop_assert_eq!(error.to_string(), "non-Unicode artifact name");
            }

            #[test]
            fn admits_only_retained_hashes_in_both_container_families(
                identity in any::<u64>(),
                keep in any::<bool>(),
            ) {
                let hash = format!("{identity:016x}");
                let retained = if keep {
                    BTreeSet::from([super::super::UnitHash(identity)])
                } else {
                    BTreeSet::new()
                };
                for path in [
                    PathBuf::from(format!("llvm-cov-target/triple/debug/deps/libdependency-{hash}.rlib")),
                    PathBuf::from(format!("llvm-cov-target/triple/debug/.fingerprint/dependency-{hash}/lib-dependency")),
                ] {
                    prop_assert_eq!(excluded(&path, &retained).expect("classification"), !keep);
                }
            }

            #[test]
            fn ignores_generated_cargo_units_under_every_pruned_directory(
                depth in 0..MAX_DEPTH,
                name in prop::sample::select(vec!["build", "incremental", "tmp", "examples", "nextest", "mutants.out"])
            ) {
                let root = tempfile::tempdir().expect("root");
                let mut nested = root.path().to_path_buf();
                for _ in 0..depth {
                    nested = nested.join("layout");
                }
                let generated = nested.join(name).join("package/out");
                let _source = super::super::fixture_unit(&generated, "generated", "000000000000abcd", &[], false);
                let report = root.path().join("report.txt");
                fs::write(&report, b"outside Cargo containers").expect("unrelated report");
                let mut files = Vec::new();
                super::super::artifact_files(root.path(), &mut files).expect("walk");
                prop_assert!(files.is_empty());
                prop_assert_eq!(fs::read(report).expect("preserved report"), b"outside Cargo containers");
            }

            #[test]
            fn refuses_every_generated_missing_artifact_root(name in "[a-z]{1,12}") {
                let owner = tempfile::tempdir().expect("owner");
                let missing = owner.path().join(name);
                let mut files = vec![PathBuf::from("preserved")];
                let error = super::super::artifact_files(&missing, &mut files).expect_err("missing root");
                prop_assert_eq!(error.kind(), ErrorKind::NotFound);
                prop_assert_eq!(files, vec![PathBuf::from("preserved")]);
                prop_assert!(!missing.exists());
            }

            #[cfg(unix)]
            #[test]
            fn refuses_links_inside_both_admitted_container_families(
                fingerprint in any::<bool>(),
                name in "[a-z]{1,12}",
            ) {
                let root = tempfile::tempdir().expect("root");
                let container = if fingerprint {
                    root.path().join("debug/.fingerprint/dependency-000000000000abcd")
                } else {
                    root.path().join("debug/deps")
                };
                fs::create_dir_all(&container).expect("container");
                let link = container.join(format!("link-{name}"));
                symlink("missing", &link).expect("link");
                let error = super::super::artifact_files(root.path(), &mut Vec::new())
                    .expect_err("link refused");
                prop_assert_eq!(error.to_string(), "admitted Cargo artifact is a link or special file");
                prop_assert_eq!(fs::read_link(link).expect("preserved link"), PathBuf::from("missing"));
            }
        }
        proptest! {
            #[cfg(unix)]
            #[test]
            fn refuses_every_unsupported_seed_path_before_publishing(
                prefix in "[a-z0-9_#$.-]{1,8}",
                separator in prop::sample::select(vec![' ', ':', '\\', '\n', '\r', '\t', '\u{a0}', '\u{2028}']),
                suffix in "[a-z0-9_#$.-]{1,8}"
            ) {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join(format!("{prefix}{separator}{suffix}"));
                let source = super::super::fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                let destination = root.path().join("destination");

                let error = seed(&target, &destination, root.path(), &[source.path().to_path_buf()])
                    .expect_err("seed path refusal");

                prop_assert_eq!(error.to_string(), "unsupported seed path");
                prop_assert!(!destination.exists());
            }

            #[test]
            fn refuses_every_wrong_dependency_field(field in 0..FIELDS) {
                let root = tempfile::tempdir().expect("root");
                let target = root.path().join("source");
                let source = super::super::fixture_unit(&target, "dependency", "000000000000abcd", &[], false);
                let mut tuple = ["1", r#""dependency""#, "false", "2"];
                *tuple.get_mut(field).expect("one of four tuple fields") = "null";
                fs::write(
                    target.join("debug/.fingerprint/dependency-000000000000abcd/lib-dependency.json"),
                    format!(r#"{{"deps":[[{}]]}}"#, tuple.join(","))
                ).expect("wrong dependency field");
                let destination = root.path().join("destination");
                prop_assert_eq!(
                    seed(&target, &destination, root.path(), &[source.path().to_path_buf()])
                        .expect_err("control refusal").to_string(),
                    "unknown Cargo dependency shape"
                );
                prop_assert!(!destination.exists());
            }

            #[test]
            fn preserves_bytes_with_independent_destination_writes(bytes in vec(any::<u8>(), 0..100)) {
                let root = tempfile::tempdir().expect("root");
                let source = root.path().join("source");
                let destination = root.path().join("destination");
                fs::create_dir_all(source.join("debug/deps")).expect("source");
                let immutable = super::super::fixture_unit(&source, "dependency", "000000000000abcd", &[], false);
                let artifact = "debug/deps/libdependency-000000000000abcd.rlib";
                fs::write(source.join(artifact), &bytes).expect("seed bytes");
                seed(&source, &destination, root.path(), &[immutable.path().to_path_buf()]).expect("copy");
                prop_assert_eq!(&fs::read(destination.join(artifact)).expect("copy bytes"), &bytes);
                fs::write(destination.join(artifact), b"changed").expect("private write");
                prop_assert_eq!(fs::read(source.join(artifact)).expect("seed survives"), bytes);
            }
        }
    }
}
